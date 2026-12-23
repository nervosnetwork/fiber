use super::*;
use crate::tests::TestCommand;

#[cfg(not(target_arch = "wasm32"))]
#[tokio::test]
async fn get_payment_stored_preimage_respects_status_and_namespace() {
    use crate::{
        fiber::payment::SendPaymentDataBuilder, fiber_types::HashAlgorithm, store::NodeNamespace,
        tests::NetworkNode,
    };

    let node = NetworkNode::new_with_node_name("get-payment-preimage").await;
    let store = node.store.namespaced(NodeNamespace::hosted_tenant("payer"));
    let other_store = node.store.namespaced(NodeNamespace::hosted_tenant("other"));
    let core = FiberActorCore::new(
        mpsc::channel(1).0,
        node.chain_actor.clone(),
        store.clone(),
        None,
        node.network_graph.clone(),
        node.chain_client.clone(),
    );
    let preimage = Hash256::from([42; 32]);
    let payment_hash = HashAlgorithm::CkbHash.hash(preimage.as_ref()).into();
    let request = SendPaymentDataBuilder::new(node.pubkey, 1_000, payment_hash)
        .max_fee_amount(Some(0))
        .build()
        .unwrap();
    let mut session = PaymentSession::new_session(&store, request, 1);
    session.set_inflight_status();

    other_store.insert_preimage(payment_hash, preimage);
    store.insert_preimage(payment_hash, preimage);
    assert!(core.on_get_payment(&payment_hash.into()).is_err());
    store.remove_preimage(&payment_hash);
    store.insert_payment_session(session.clone());
    let response = core.on_get_payment(&payment_hash.into()).unwrap();
    assert_eq!(response.status, PaymentStatus::Inflight);
    assert_eq!(response.payment_preimage, None);

    store.insert_preimage(payment_hash, preimage);
    let response = core.on_get_payment(&payment_hash.into()).unwrap();
    assert_eq!(response.status, PaymentStatus::Inflight);
    // An unassociated secret is not proof that this payment execution was fulfilled.
    assert_eq!(response.payment_preimage, None);
    assert_eq!(response.last_updated_at, session.last_updated_at);
    assert_eq!(
        store.get_payment_session(payment_hash).unwrap().status,
        PaymentStatus::Inflight
    );

    session.set_failed_status("payment failed");
    store.insert_payment_session(session.clone());
    let response = core.on_get_payment(&payment_hash.into()).unwrap();
    assert_eq!(response.status, PaymentStatus::Failed);
    assert_eq!(response.payment_preimage, None);

    // Completed attempts retain their preimage after channel storage is cleaned up.
    let mut attempt = session.new_attempt(1, node.pubkey, node.pubkey, Vec::new());
    attempt.set_success_status();
    attempt.preimage = Some(preimage);
    store.insert_attempt(attempt);
    session.set_success_status();
    store.insert_payment_session(session);
    store.remove_preimage(&payment_hash);
    let response = core.on_get_payment(&payment_hash.into()).unwrap();
    assert_eq!(response.status, PaymentStatus::Success);
    assert_eq!(response.payment_preimage, Some(preimage));
}

#[cfg(not(target_arch = "wasm32"))]
#[tokio::test]
async fn waiting_local_force_close_distinguishes_cooperative_close() {
    use crate::tests::create_nodes_with_established_channel;
    use ckb_types::packed::Transaction;
    use fiber_types::{ClosingSessionV2, PackedClosingSignedV2, PackedShutdownV2};

    let (_node_a, node_b, channel_id) =
        create_nodes_with_established_channel(100000000000, 100000000000, false).await;
    let mut state = node_b.get_channel_actor_state(channel_id);

    assert!(!is_waiting_local_force_close_confirmation(&state));

    state.state = ChannelState::ShuttingDown(ShuttingDownFlags::WAITING_COMMITMENT_CONFIRMATION);
    state.session.closing = None;
    assert!(is_waiting_local_force_close_confirmation(&state));

    state.session.closing = Some(ClosingSessionV2 {
        peer_wait_started_at: 0,
        superseded_by_force_close: false,
        own: state.session.own.clone(),
        shutdown: PackedShutdownV2::default(),
        remote_shutdown: None,
        transaction: Some(Transaction::default()),
        response: Some(PackedClosingSignedV2::default()),
        remote_response: Some(PackedClosingSignedV2::default()),
    });
    assert!(!is_waiting_local_force_close_confirmation(&state));

    state
        .session
        .closing
        .as_mut()
        .expect("closing session")
        .superseded_by_force_close = true;
    assert!(is_waiting_local_force_close_confirmation(&state));
}

fn expect_admitted(admission: InboundFiberAdmission) -> FiberIngressPermit {
    match admission {
        InboundFiberAdmission::Admitted(permit) => permit,
        other => panic!("expected admitted Fiber message, got {other:?}"),
    }
}

fn test_peer_message_policy(
    max_entries: usize,
    max_in_flight_messages: u32,
    max_in_flight_bytes: u64,
) -> Arc<StdMutex<PeerMessagePolicy>> {
    Arc::new(StdMutex::new(PeerMessagePolicy::with_limits(
        max_entries,
        max_in_flight_messages,
        max_in_flight_bytes,
    )))
}

#[test]
fn fiber_ingress_permit_releases_after_malformed_message() {
    let peer = Privkey::from_slice(&[11u8; 32]).pubkey();
    let policy = test_peer_message_policy(8, 1, 100);

    let permit = expect_admitted(admit_inbound_fiber_message(&policy, &peer, 1, 0));
    assert!(FiberMessage::from_molecule_slice(&[0xff]).is_err());
    drop(permit);
    assert_eq!(
        policy.lock().expect("peer message policy lock").in_flight(),
        (0, 0)
    );
}

#[test]
fn fiber_ingress_permit_releases_when_actor_send_drops_message() {
    let peer = Privkey::from_slice(&[15u8; 32]).pubkey();
    let policy = test_peer_message_policy(8, 1, 100);
    let permit = expect_admitted(admit_inbound_fiber_message(&policy, &peer, 1, 0));
    let message = NetworkActorMessage::new_event(PublicNetworkEvent::FiberMessage(
        peer,
        FiberMessage::init(Init {
            features: FeatureVector::default(),
            chain_hash: get_chain_hash(),
        }),
        Some(permit),
    ));

    drop(message);
    assert_eq!(
        policy.lock().expect("peer message policy lock").in_flight(),
        (0, 0)
    );
}

#[test]
fn channel_ready_retry_debounce_coalesces_pending_trailing_scan() {
    let outpoint = OutPoint::default();
    let mut last_scans = HashMap::from([(outpoint.clone(), 1_000)]);
    let mut pending_trailing_scans = HashSet::new();

    let first_decision = decide_channel_ready_retry_scan(
        &mut last_scans,
        &mut pending_trailing_scans,
        outpoint.clone(),
        2_000,
    );

    assert_eq!(
        first_decision,
        ChannelReadyRetryScanDecision::ScheduleTrailing(Duration::from_millis(59_000))
    );
    assert!(pending_trailing_scans.contains(&outpoint));

    let second_decision = decide_channel_ready_retry_scan(
        &mut last_scans,
        &mut pending_trailing_scans,
        outpoint,
        3_000,
    );

    assert_eq!(
        second_decision,
        ChannelReadyRetryScanDecision::AlreadyScheduled
    );
    assert_eq!(last_scans.get(&OutPoint::default()), Some(&1_000));
}

#[test]
fn completed_force_closed_channel_does_not_need_offline_reconciliation() {
    let waiting = ChannelState::Closed(
        CloseFlags::UNCOOPERATIVE_REMOTE | CloseFlags::WAITING_ONCHAIN_SETTLEMENT,
    );
    assert!(should_reconcile_closed_channel_without_live_actor(waiting));

    let completed = ChannelState::Closed(CloseFlags::UNCOOPERATIVE_REMOTE);
    assert!(!should_reconcile_closed_channel_without_live_actor(
        completed
    ));
}

#[test]
fn network_message_envelope_separates_public_runtime_from_fiber_core() {
    assert!(matches!(
        NetworkActorMessage::new_command(PublicNetworkCommand::MaintainConnections),
        NetworkActorMessage::PublicCommand(PublicNetworkCommand::MaintainConnections)
    ));
    assert!(matches!(
        NetworkActorMessage::new_command(FiberActorCommand::CheckChannels),
        NetworkActorMessage::Fiber(FiberActorMessage::Command(FiberActorCommand::CheckChannels))
    ));

    let peer = Privkey::from_slice(&[23u8; 32]).pubkey();
    assert!(matches!(
        NetworkActorMessage::new_event(PublicNetworkEvent::FiberMessage(
            peer,
            FiberMessage::init(Init {
                features: FeatureVector::default(),
                chain_hash: get_chain_hash(),
            }),
            None,
        )),
        NetworkActorMessage::PublicEvent(PublicNetworkEvent::FiberMessage(..))
    ));
    assert!(matches!(
        NetworkActorMessage::new_event(FiberActorEvent::RetryPendingPaymentsForChannel(
            OutPoint::default(),
        )),
        NetworkActorMessage::Fiber(FiberActorMessage::Event(
            FiberActorEvent::RetryPendingPaymentsForChannel(..)
        ))
    ));
}

#[test]
fn public_messages_cannot_be_derived_as_fiber_messages() {
    let message = NetworkActorMessage::new_command(PublicNetworkCommand::MaintainConnections);
    assert!(FiberActorMessage::try_from(message).is_err());

    let message = NetworkActorMessage::new_event(PublicNetworkEvent::GossipMessageUpdates(
        GossipMessageUpdates::new(Vec::new()),
    ));
    assert!(FiberActorMessage::try_from(message).is_err());
}

#[test]
fn shutdown_settlement_tracker_enforces_single_flight_and_releases_on_drop_or_panic() {
    let tracker = ShutdownSettlementCheckTracker::default();
    let ch1 = Hash256::from([1u8; 32]);
    let ch2 = Hash256::from([2u8; 32]);

    // First acquisition succeeds; overlapping acquisition for same channel is rejected.
    let guard1 = tracker
        .try_acquire(ch1)
        .expect("first acquire for ch1 should succeed");
    assert!(
        tracker.try_acquire(ch1).is_none(),
        "overlapping check for ch1 must be skipped"
    );

    // Independent channel can still proceed concurrently.
    let guard2 = tracker
        .try_acquire(ch2)
        .expect("acquire for independent ch2 should succeed");
    drop(guard2);

    // Dropping the guard releases ch1 for subsequent ticks.
    drop(guard1);
    assert!(
        tracker.try_acquire(ch1).is_some(),
        "ch1 must be re-acquirable after guard drop"
    );

    // Even a panic while holding the guard releases ch1 via Drop.
    let tracker_clone = tracker.clone();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _guard = tracker_clone
            .try_acquire(ch1)
            .expect("acquire before panic");
        panic!("simulated task panic");
    }));
    assert!(result.is_err());
    assert!(
        tracker.try_acquire(ch1).is_some(),
        "ch1 must be released even when a check task panics"
    );
}

/// Test-only state carried by `FiberActorState`.
#[derive(Default)]
pub(crate) struct TestState {
    pub(crate) message_hold: Option<TestFiberMessageHold>,
    pub(crate) held_messages: VecDeque<FiberMessageWithTarget>,
    pub(crate) trampoline_settlement_paused: bool,
}

impl<S, C> NetworkActor<S, C>
where
    S: NetworkActorStateStore
        + ChannelActorStateStore
        + ChannelOpenRecordStore
        + NetworkGraphStateStore
        + GossipMessageStore
        + PreimageStore
        + InvoiceStore
        + Clone
        + Send
        + Sync
        + 'static,
    C: CkbChainClient + Clone + Send + Sync + 'static,
{
    pub(crate) fn handle_test_command(state: &mut FiberActorState<S, C>, command: TestCommand) {
        match command {
            TestCommand::InstallChannelActor(channel_id, actor, reply) => {
                state.channels.insert(channel_id, actor);
                let _ = reply.send(());
            }
            TestCommand::SetMessageHold(hold, reply) => {
                state.test_state.message_hold = Some(hold);
                let _ = reply.send(());
            }
            TestCommand::TakeHeldMessages(reply) => {
                state.test_state.message_hold = None;
                let messages = state.test_state.held_messages.drain(..).collect();
                let _ = reply.send(messages);
            }
            TestCommand::HeldMessageCount(reply) => {
                let _ = reply.send(state.test_state.held_messages.len());
            }
            TestCommand::SetTrampolineSettlementPaused(paused, reply) => {
                state.test_state.trampoline_settlement_paused = paused;
                let _ = reply.send(());
            }
            TestCommand::GetPaymentActor(hash, reply) => {
                let _ = reply.send(state.inflight_payments.get(&hash).cloned());
            }
            TestCommand::SetPaymentActor(hash, actor, reply) => {
                assert!(state.inflight_payments.insert(hash, actor).is_none());
                let _ = reply.send(());
            }
            // Routed to the async command handler instead.
            TestCommand::ReleaseHeldMessages(_) => {}
        }
    }

    pub(crate) async fn release_held_messages(
        state: &mut FiberActorState<S, C>,
        reply: RpcReplyPort<Result<(), String>>,
    ) {
        state.test_state.message_hold = None;
        while let Some(FiberMessageWithTarget { target, message }) =
            state.test_state.held_messages.pop_front()
        {
            if let Err(error) = Box::pin(state.send_fiber_message(&target, message)).await {
                let remaining = state.test_state.held_messages.len();
                let noun = if remaining == 1 {
                    "message"
                } else {
                    "messages"
                };
                let _ = reply.send(Err(format!(
                    "failed to release held Fiber message: {error}; \
                     {remaining} unattempted {noun} remains queued"
                )));
                return;
            }
        }
        let _ = reply.send(Ok(()));
    }
}

/// Hold an outbound Fiber message when the test asked for it. Returns true when held.
pub(crate) fn hold_fiber_message<S, C>(
    state: &mut FiberActorState<S, C>,
    message: &FiberMessageWithTarget,
) -> bool {
    let Some(hold) = state.test_state.message_hold.as_ref() else {
        return false;
    };
    if !hold.matches(message) {
        return false;
    }
    let remaining = hold.remaining.get() - 1;
    match NonZeroUsize::new(remaining) {
        Some(remaining) => {
            state
                .test_state
                .message_hold
                .as_mut()
                .expect("matching test hold")
                .remaining = remaining;
        }
        None => state.test_state.message_hold = None,
    }
    state.test_state.held_messages.push_back(message.clone());
    true
}

#[cfg(not(target_arch = "wasm32"))]
#[tokio::test]
async fn settle_invoice_excludes_inflight_fail_before_releasing_preimage() {
    use crate::{
        fiber::types::HoldTlc,
        gen_rand_sha256_hash,
        invoice::InvoiceBuilder,
        tests::{create_nodes_with_established_channel, NetworkNode},
    };
    use fiber_types::{
        AppliedFlags, CommitmentNumbers, HashAlgorithm, InboundTlcStatus, TlcInfo, TlcStatus,
    };

    let (_node_a, node_b, ch1) =
        create_nodes_with_established_channel(100_000_000_000, 100_000_000_000, false).await;
    let (_node_c, node_d, ch2) =
        create_nodes_with_established_channel(100_000_000_000, 100_000_000_000, false).await;

    let node = NetworkNode::new_with_node_name("settle-invoice-inflight-fail").await;
    let store = node.store.clone();
    let core = FiberActorCore::new(
        mpsc::channel(1).0,
        node.chain_actor.clone(),
        store.clone(),
        None,
        node.network_graph.clone(),
        node.chain_client.clone(),
    );
    let myself = FiberActorRef::from_network(&node.network_actor);
    let config = FiberConfig::default();
    let mut actor_state = core.build_actor_state(
        &config,
        FiberActorStateArgs {
            private_key: Privkey::from_slice(&[7u8; 32]),
            entropy: [9u8; 32],
            default_shutdown_script: Script::default(),
            network: myself.clone(),
            peer_channel_index: PeerChannelIndex::default(),
            features: FeatureVector::default(),
        },
    );

    let preimage = gen_rand_sha256_hash();
    let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
    let invoice = InvoiceBuilder::new(Currency::Fibb)
        .amount(Some(1000))
        .payment_hash(payment_hash)
        .hash_algorithm(HashAlgorithm::CkbHash)
        .allow_mpp(true)
        .payment_secret(gen_rand_sha256_hash())
        .build_with_sign(|hash| {
            let sk = secp256k1::SecretKey::from_slice(&[1u8; 32]).unwrap();
            secp256k1::Secp256k1::new().sign_ecdsa_recoverable(hash, &sk)
        })
        .unwrap();
    store.insert_invoice(invoice, None).unwrap();
    store
        .update_invoice_status(&payment_hash, CkbInvoiceStatus::Received)
        .unwrap();

    let future_expiry = now_timestamp_as_millis_u64() + 10_000_000_000;
    for (ch_id, mut ch_state, tlc_id, amount) in [
        (ch1, node_b.get_channel_actor_state(ch1), 1u64, 400u128),
        (ch2, node_d.get_channel_actor_state(ch2), 2u64, 600u128),
    ] {
        ch_state.tlc_state.received_tlcs.tlcs.push(TlcInfo {
            status: TlcStatus::Inbound(InboundTlcStatus::Committed),
            tlc_id: TLCId::Received(tlc_id),
            amount,
            payment_hash,
            expiry: future_expiry,
            hash_algorithm: HashAlgorithm::CkbHash,
            onion_packet: None,
            shared_secret: [42u8; 32],
            created_at: CommitmentNumbers::default(),
            removed_reason: None,
            forwarding_tlc: None,
            removed_confirmed_at: None,
            applied_flags: AppliedFlags::ADD,
            total_amount: Some(1000),
            payment_secret: None,
            attempt_id: None,
            is_trampoline_hop: false,
            upstream_tlc_key: None,
        });
        store.insert_channel_actor_state_for_test(ch_state);
        store.insert_payment_hold_tlc(
            payment_hash,
            HoldTlc {
                channel_id: ch_id,
                tlc_id,
                hold_expire_at: future_expiry,
            },
        );
    }

    // Mark the 600-unit shard as having an in-flight fail awaiting channel acknowledgement.
    // Persisted store state still shows both shards live, so without pending_remove_tlcs
    // exclusion `settle_invoice` would falsely release the preimage for only 400 remaining.
    actor_state
        .pending_remove_tlcs
        .insert((ch2, 2), PendingRemoveTlcKind::Fail);

    let err = core
        .settle_invoice(&myself, &actor_state, payment_hash, preimage)
        .expect_err("in-flight fail leaving insufficient value must reject settle_invoice");
    assert!(matches!(err, SettleInvoiceError::InvoiceAlreadyExpired));
    assert_eq!(
        store.get_preimage(&payment_hash),
        None,
        "preimage must remain absent when remaining value is insufficient"
    );
    assert_eq!(
        store.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Expired)
    );

    // Control: when the in-flight operation is a Fulfill (not Fail), settle_invoice succeeds.
    let ok_preimage = gen_rand_sha256_hash();
    let ok_hash: Hash256 = HashAlgorithm::CkbHash.hash(ok_preimage).into();
    let ok_invoice = InvoiceBuilder::new(Currency::Fibb)
        .amount(Some(1000))
        .payment_hash(ok_hash)
        .hash_algorithm(HashAlgorithm::CkbHash)
        .allow_mpp(false)
        .build_with_sign(|hash| {
            let sk = secp256k1::SecretKey::from_slice(&[1u8; 32]).unwrap();
            secp256k1::Secp256k1::new().sign_ecdsa_recoverable(hash, &sk)
        })
        .unwrap();
    store.insert_invoice(ok_invoice, None).unwrap();
    store
        .update_invoice_status(&ok_hash, CkbInvoiceStatus::Received)
        .unwrap();
    let mut ok_ch_state = store.get_channel_actor_state(&ch1).unwrap();
    ok_ch_state.tlc_state.received_tlcs.tlcs.push(TlcInfo {
        status: TlcStatus::Inbound(InboundTlcStatus::Committed),
        tlc_id: TLCId::Received(3),
        amount: 1000,
        payment_hash: ok_hash,
        expiry: future_expiry,
        hash_algorithm: HashAlgorithm::CkbHash,
        onion_packet: None,
        shared_secret: [42u8; 32],
        created_at: CommitmentNumbers::default(),
        removed_reason: None,
        forwarding_tlc: None,
        removed_confirmed_at: None,
        applied_flags: AppliedFlags::ADD,
        total_amount: None,
        payment_secret: None,
        attempt_id: None,
        is_trampoline_hop: false,
        upstream_tlc_key: None,
    });
    store.insert_channel_actor_state_for_test(ok_ch_state);
    store.insert_payment_hold_tlc(
        ok_hash,
        HoldTlc {
            channel_id: ch1,
            tlc_id: 3,
            hold_expire_at: future_expiry,
        },
    );
    actor_state
        .pending_remove_tlcs
        .insert((ch1, 3), PendingRemoveTlcKind::Fulfill);

    core.settle_invoice(&myself, &actor_state, ok_hash, ok_preimage)
        .expect("in-flight fulfill must not be excluded as a failure");
    assert_eq!(store.get_preimage(&ok_hash), Some(ok_preimage));
}

#[cfg(not(target_arch = "wasm32"))]
#[tokio::test]
async fn settle_invoice_respects_configured_watchtower_check_interval_seconds() {
    use crate::{
        gen_rand_sha256_hash,
        invoice::InvoiceBuilder,
        tests::{create_nodes_with_established_channel, NetworkNode},
    };
    use fiber_types::{
        AppliedFlags, CloseFlags, CommitmentNumbers, HashAlgorithm, InboundTlcStatus, TlcInfo,
        TlcStatus,
    };

    let (_node_a, node_b, ch1) =
        create_nodes_with_established_channel(100_000_000_000, 100_000_000_000, false).await;

    let node = NetworkNode::new_with_node_name("settle-watchtower-interval").await;
    let store = node.store.clone();
    let core = FiberActorCore::new(
        mpsc::channel(1).0,
        node.chain_actor.clone(),
        store.clone(),
        None,
        node.network_graph.clone(),
        node.chain_client.clone(),
    );
    let myself = FiberActorRef::from_network(&node.network_actor);
    let config = FiberConfig {
        watchtower_check_interval_seconds: Some(600),
        ..Default::default()
    };
    let actor_state = core.build_actor_state(
        &config,
        FiberActorStateArgs {
            private_key: Privkey::from_slice(&[7u8; 32]),
            entropy: [9u8; 32],
            default_shutdown_script: Script::default(),
            network: myself.clone(),
            peer_channel_index: PeerChannelIndex::default(),
            features: FeatureVector::default(),
        },
    );

    let preimage = gen_rand_sha256_hash();
    let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
    let invoice = InvoiceBuilder::new(Currency::Fibb)
        .amount(Some(1000))
        .payment_hash(payment_hash)
        .hash_algorithm(HashAlgorithm::CkbHash)
        .allow_mpp(false)
        .build_with_sign(|hash| {
            let sk = secp256k1::SecretKey::from_slice(&[1u8; 32]).unwrap();
            secp256k1::Secp256k1::new().sign_ecdsa_recoverable(hash, &sk)
        })
        .unwrap();
    store.insert_invoice(invoice, None).unwrap();
    store
        .update_invoice_status(&payment_hash, CkbInvoiceStatus::Received)
        .unwrap();

    // Force-closed channel with an already-mature TLC expiring in 7 minutes:
    // claimable under the default 60s interval, but unclaimable under a 600s interval.
    let mut ch_state = node_b.get_channel_actor_state(ch1);
    ch_state.state = ChannelState::Closed(CloseFlags::WAITING_ONCHAIN_SETTLEMENT);
    ch_state.tlc_state.received_tlcs.tlcs.push(TlcInfo {
        status: TlcStatus::Inbound(InboundTlcStatus::Committed),
        tlc_id: TLCId::Received(1),
        amount: 1000,
        payment_hash,
        expiry: now_timestamp_as_millis_u64() + 7 * 60 * 1000,
        hash_algorithm: HashAlgorithm::CkbHash,
        onion_packet: None,
        shared_secret: [42u8; 32],
        created_at: CommitmentNumbers::default(),
        removed_reason: None,
        forwarding_tlc: None,
        removed_confirmed_at: None,
        applied_flags: AppliedFlags::ADD,
        total_amount: None,
        payment_secret: None,
        attempt_id: None,
        is_trampoline_hop: false,
        upstream_tlc_key: None,
    });
    store.insert_channel_actor_state_for_test(ch_state);

    let err = core
        .settle_invoice(&myself, &actor_state, payment_hash, preimage)
        .expect_err("7m left must be rejected when watchtower_check_interval_seconds=600");
    assert!(matches!(err, SettleInvoiceError::InvoiceAlreadyExpired));
    assert_eq!(store.get_preimage(&payment_hash), None);
    assert_eq!(
        store.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Expired)
    );
}

#[tokio::test]
async fn test_runtime_sweep_releases_sibling_holds_of_expired_received_mpp_invoice() {
    use crate::fiber::types::HoldTlc;
    use crate::gen_rand_sha256_hash;
    use crate::invoice::{CkbInvoiceStatus, Currency, InvoiceBuilder};
    use crate::tests::create_nodes_with_established_channel;
    use ckb_types::packed::Script;
    use fiber_types::{
        AppliedFlags, CommitmentNumbers, HashAlgorithm, InboundTlcStatus, TLCId, TlcInfo, TlcStatus,
    };
    use std::sync::{Arc, Mutex};

    struct CaptureActor;
    #[ractor::async_trait]
    impl Actor for CaptureActor {
        type Msg = NetworkActorMessage;
        type State = (
            Arc<Mutex<Vec<NetworkActorMessage>>>,
            Arc<tokio::sync::Notify>,
        );
        type Arguments = (
            Arc<Mutex<Vec<NetworkActorMessage>>>,
            Arc<tokio::sync::Notify>,
        );

        async fn pre_start(
            &self,
            _myself: ActorRef<Self::Msg>,
            args: Self::Arguments,
        ) -> Result<Self::State, ActorProcessingErr> {
            Ok(args)
        }

        async fn handle(
            &self,
            _myself: ActorRef<Self::Msg>,
            message: Self::Msg,
            state: &mut Self::State,
        ) -> Result<(), ActorProcessingErr> {
            state.0.lock().unwrap().push(message);
            state.1.notify_one();
            Ok(())
        }
    }

    let (node, node_b, ch2) =
        create_nodes_with_established_channel(100_000_000_000, 100_000_000_000, false).await;
    let store = node.store.clone();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let notify = Arc::new(tokio::sync::Notify::new());
    let (capture_ref, capture_task) =
        Actor::spawn(None, CaptureActor, (captured.clone(), notify.clone()))
            .await
            .unwrap();
    let myself = FiberActorRef::from_network(&capture_ref);
    let core = FiberActorCore::new(
        mpsc::channel(1).0,
        node.chain_actor.clone(),
        store.clone(),
        None,
        node.network_graph.clone(),
        node.chain_client.clone(),
    );
    let config = FiberConfig::default();
    let actor_state = core.build_actor_state(
        &config,
        FiberActorStateArgs {
            private_key: Privkey::from_slice(&[7u8; 32]),
            entropy: [9u8; 32],
            default_shutdown_script: Script::default(),
            network: myself.clone(),
            peer_channel_index: PeerChannelIndex::default(),
            features: FeatureVector::default(),
        },
    );

    let preimage = gen_rand_sha256_hash();
    let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
    let invoice = InvoiceBuilder::new(Currency::Fibb)
        .amount(Some(1000))
        .payment_hash(payment_hash)
        .hash_algorithm(HashAlgorithm::CkbHash)
        .allow_mpp(true)
        .payment_secret(gen_rand_sha256_hash())
        .expiry_time(std::time::Duration::from_secs(3600))
        .build_with_sign(|hash| {
            let sk = secp256k1::SecretKey::from_slice(&[1u8; 32]).unwrap();
            secp256k1::Secp256k1::new().sign_ecdsa_recoverable(hash, &sk)
        })
        .unwrap();
    store.insert_invoice(invoice, None).unwrap();
    store
        .update_invoice_status(&payment_hash, CkbInvoiceStatus::Received)
        .unwrap();

    // Only one partial shard (500 < 1000) remains on open ch2 with hold_expire_at 1 hour away.
    let one_hour_later = now_timestamp_as_millis_u64() + 3_600_000;
    let mut ch2_state = node_b.get_channel_actor_state(ch2);
    ch2_state.tlc_state.received_tlcs.tlcs.push(TlcInfo {
        status: TlcStatus::Inbound(InboundTlcStatus::Committed),
        tlc_id: TLCId::Received(2),
        amount: 500,
        payment_hash,
        expiry: one_hour_later + 3_600_000,
        hash_algorithm: HashAlgorithm::CkbHash,
        onion_packet: None,
        shared_secret: [42u8; 32],
        created_at: CommitmentNumbers::default(),
        removed_reason: None,
        forwarding_tlc: None,
        removed_confirmed_at: None,
        applied_flags: AppliedFlags::ADD,
        total_amount: Some(1000),
        payment_secret: None,
        attempt_id: None,
        is_trampoline_hop: false,
        upstream_tlc_key: None,
    });
    store.insert_channel_actor_state_for_test(ch2_state);
    store.insert_payment_hold_tlc(
        payment_hash,
        HoldTlc {
            channel_id: ch2,
            tlc_id: 2,
            hold_expire_at: one_hour_later,
        },
    );

    // First runtime sweep transitions Received -> Expired and immediately dispatches
    // SettleHoldTlcSet to release the remaining healthy sibling shard.
    core.retry_hold_tlc_sets(&myself, &actor_state, false);
    tokio::time::timeout(std::time::Duration::from_secs(2), notify.notified())
        .await
        .expect("expected SettleHoldTlcSet notification on first runtime sweep");
    assert_eq!(
        store.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Expired)
    );
    {
        let msgs = captured.lock().unwrap();
        assert_eq!(msgs.len(), 1);
        assert!(
            matches!(
                msgs[0],
                NetworkActorMessage::Fiber(FiberActorMessage::Command(
                    FiberActorCommand::SettleHoldTlcSet(hash)
                )) if hash == payment_hash
            ),
            "expected exactly SettleHoldTlcSet({payment_hash:?}), got {msgs:?}"
        );
    }

    // Subsequent runtime sweep on an already-Expired invoice must also keep retrying
    // SettleHoldTlcSet (e.g. if the channel was temporarily offline on the first sweep).
    captured.lock().unwrap().clear();
    core.retry_hold_tlc_sets(&myself, &actor_state, false);
    tokio::time::timeout(std::time::Duration::from_secs(2), notify.notified())
        .await
        .expect("expected SettleHoldTlcSet notification on second runtime sweep");
    {
        let msgs = captured.lock().unwrap();
        assert_eq!(msgs.len(), 1);
        assert!(
            matches!(
                msgs[0],
                NetworkActorMessage::Fiber(FiberActorMessage::Command(
                    FiberActorCommand::SettleHoldTlcSet(hash)
                )) if hash == payment_hash
            ),
            "expected exactly SettleHoldTlcSet({payment_hash:?}), got {msgs:?}"
        );
    }

    capture_ref.stop(None);
    capture_task.await.unwrap();
}
