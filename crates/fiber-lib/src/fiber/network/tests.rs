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
async fn get_payment_recovers_exact_persisted_attempt_preimage_before_actor_wakeup() {
    use ckb_types::core::TransactionBuilder;

    use crate::{
        fiber::payment::SendPaymentDataBuilder,
        fiber::tests::create_test_channel_state_with_tlc,
        fiber_types::{
            HashAlgorithm, OutboundTlcStatus, PaymentHopData, RemoveTlcFulfill, RemoveTlcReason,
            TLCId, TlcStatus,
        },
        tests::NetworkNode,
    };

    let node = NetworkNode::new_with_node_name("get-payment-persisted-fulfill").await;
    let store = node.store.clone();
    let core = FiberActorCore::new(
        mpsc::channel(1).0,
        node.chain_actor.clone(),
        store.clone(),
        None,
        node.network_graph.clone(),
        node.chain_client.clone(),
    );
    let preimage = Hash256::from([43; 32]);
    let payment_hash = HashAlgorithm::CkbHash.hash(preimage.as_ref()).into();
    let funding_tx = TransactionBuilder::default().build().data();
    let request = SendPaymentDataBuilder::new(node.pubkey, 1_000, payment_hash)
        .max_fee_amount(Some(0))
        .build()
        .unwrap();
    let mut session = PaymentSession::new_session(&store, request, 1);
    session.set_inflight_status();
    let mut attempt = session.new_attempt(
        7,
        node.pubkey,
        node.pubkey,
        vec![PaymentHopData {
            amount: 1_000,
            expiry: u64::MAX,
            hash_algorithm: HashAlgorithm::CkbHash,
            funding_tx_hash: funding_tx.calc_tx_hash().into(),
            next_hop: Some(node.pubkey),
            ..Default::default()
        }],
    );
    attempt.set_inflight_status();
    session.append_attempt(attempt.clone());
    store.insert_attempt(attempt);
    store.insert_payment_session(session);

    let channel_id = Hash256::from([44; 32]);
    let mut channel = create_test_channel_state_with_tlc(channel_id, 0, 1_000, payment_hash, None);
    channel.funding_tx = Some(funding_tx);
    let mut tlc = channel.tlc_state.received_tlcs.tlcs.pop().unwrap();
    tlc.tlc_id = TLCId::Offered(0);
    tlc.status = TlcStatus::Outbound(OutboundTlcStatus::RemoteRemoved);
    tlc.attempt_id = Some(7);
    tlc.removed_reason = Some(RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
        payment_preimage: preimage,
    }));
    channel.tlc_state.offered_tlcs.tlcs.push(tlc);
    store.insert_channel_actor_state_for_test(channel);

    let response = core.on_get_payment(&payment_hash.into()).unwrap();
    assert_eq!(response.status, PaymentStatus::Inflight);
    assert_eq!(response.payment_preimage, Some(preimage));
    assert_eq!(
        store.get_payment_session(payment_hash).unwrap().status,
        PaymentStatus::Inflight,
        "the read-side recovery must not rewrite payment state"
    );

    let response = ractor::call_t!(
        node.network_actor,
        |reply| NetworkActorMessage::new_command(FiberActorCommand::GetPayment(
            payment_hash.into(),
            reply
        )),
        5_000
    )
    .unwrap()
    .unwrap();
    assert_eq!(response.payment_preimage, Some(preimage));
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if store.get_payment_session(payment_hash).unwrap().status == PaymentStatus::Success {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("get_payment must wake fulfillment reconciliation");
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

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn hosted_tenant_activity_ignores_applied_removed_tlcs_and_settled_closed_channels() {
    use fiber_types::{
        ChannelState, CloseFlags, CommitmentNumbers, HashAlgorithm, InboundTlcStatus, TLCId,
        TlcInfo, TlcStatus,
    };

    use crate::store::sample::StoreSample;

    let mut channel = ChannelActorState::samples(7)
        .into_iter()
        .next()
        .expect("sample channel");
    channel.state = ChannelState::ChannelReady;
    channel.tlc_state.offered_tlcs.tlcs.clear();
    channel.tlc_state.received_tlcs.tlcs.clear();

    let make_tlc =
        |id: u64, removed_confirmed_at: Option<u64>, applied_flags: AppliedFlags| TlcInfo {
            status: TlcStatus::Inbound(InboundTlcStatus::Committed),
            tlc_id: TLCId::Received(id),
            amount: 1_000,
            payment_hash: Hash256::from([id as u8; 32]),
            total_amount: None,
            payment_secret: None,
            attempt_id: None,
            expiry: 1_000_000,
            hash_algorithm: HashAlgorithm::CkbHash,
            onion_packet: None,
            shared_secret: [0u8; 32],
            is_trampoline_hop: false,
            created_at: CommitmentNumbers::default(),
            removed_reason: None,
            forwarding_tlc: None,
            removed_confirmed_at,
            applied_flags,
            upstream_tlc_key: None,
        };

    // 1. Confirmed AND applied failed/cancelled TLCs awaiting next commitment cleanup are idle.
    channel.tlc_state.received_tlcs.tlcs.push(make_tlc(
        1,
        Some(12345),
        AppliedFlags::ADD | AppliedFlags::REMOVE,
    ));
    assert_eq!(count_active_hosted_tlcs(&channel), 0);

    // 2. Confirmed removal that has not been applied yet is still active.
    channel
        .tlc_state
        .received_tlcs
        .tlcs
        .push(make_tlc(2, Some(12345), AppliedFlags::ADD));
    assert_eq!(count_active_hosted_tlcs(&channel), 1);

    // 3. Live uncommitted/active TLC is still active.
    channel
        .tlc_state
        .received_tlcs
        .tlcs
        .push(make_tlc(3, None, AppliedFlags::ADD));
    assert_eq!(count_active_hosted_tlcs(&channel), 2);

    // 4. Force-closed channel awaiting on-chain settlement remains busy.
    channel.state = ChannelState::Closed(
        CloseFlags::UNCOOPERATIVE_LOCAL | CloseFlags::WAITING_ONCHAIN_SETTLEMENT,
    );
    assert_eq!(count_active_hosted_tlcs(&channel), 2);

    // 5. Finalized force-closed channel (WAITING_ONCHAIN_SETTLEMENT cleared, settlement record
    //    deleted) with a retained on-chain-settled TLC (`removed_confirmed_at = None`) is idle.
    channel.tlc_state.received_tlcs.tlcs.clear();
    channel.tlc_state.received_tlcs.tlcs.push(make_tlc(
        4,
        None,
        AppliedFlags::ADD | AppliedFlags::REMOVE,
    ));
    channel.state = ChannelState::Closed(CloseFlags::UNCOOPERATIVE_LOCAL);
    assert_eq!(count_active_hosted_tlcs(&channel), 0);

    // 6. Cooperatively closed channel is idle.
    channel.state = ChannelState::Closed(CloseFlags::COOPERATIVE);
    assert_eq!(count_active_hosted_tlcs(&channel), 0);

    // 7. Retained confirmed/applied removal with undelivered `session.remove_effects` keeps the
    //    hosted tenant active until result delivery finishes.
    channel.state = ChannelState::ChannelReady;
    channel.tlc_state.received_tlcs.tlcs.clear();
    let pending_delivery_tlc = make_tlc(5, Some(1), AppliedFlags::REMOVE);
    channel
        .tlc_state
        .received_tlcs
        .tlcs
        .push(pending_delivery_tlc.clone());
    assert_eq!(count_active_hosted_tlcs(&channel), 0);
    channel
        .session
        .remove_effects
        .push((pending_delivery_tlc, None));
    assert_eq!(count_active_hosted_tlcs(&channel), 1);
}

#[test]
fn to_be_accepted_channels_new_with_config_uses_funding_timeout_for_ordinary_offers() {
    let config = FiberConfig::default();
    let pending = ToBeAcceptedChannels::new_with_config(&config);
    assert_eq!(
        pending.ttl_ms,
        config
            .funding_timeout_seconds
            .saturating_mul(1_000)
            .max(1_000),
        "ordinary manual-accept offers must use funding_timeout_seconds instead of external_funding_timeout_seconds"
    );
    assert!(
        pending.ttl_ms
            > config
                .external_funding_timeout_seconds
                .saturating_mul(1_000),
        "default ordinary offer TTL must outlive the shorter 5-minute external funding timeout"
    );
}

#[cfg(all(not(target_arch = "wasm32"), feature = "watchtower"))]
#[test]
fn pending_channel_offer_expired_leaves_active_watchtower_channel_intact() {
    use fiber_types::{ChannelFeatures, NodeId, SettlementData, SettlementKey, WatchChannelKeys};

    use crate::lsp_config::WatchtowerQuotas;
    use crate::signing::SigningEvents;
    use crate::watchtower::WatchtowerStore;

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let store = crate::store::open_store(temp_dir.path()).expect("open store");
    let node_id = NodeId::local();
    let active_channel_id = Hash256::from([0xAB; 32]);
    let peer_a = Privkey::from_slice(&[1u8; 32]).pubkey();
    let peer_b = Privkey::from_slice(&[2u8; 32]).pubkey();
    let keys = WatchChannelKeys {
        local_funding: peer_a,
        remote_funding: peer_b,
        local_settlement: SettlementKey::External(peer_a),
        remote_settlement: peer_b,
    };
    store.insert_watch_channel(
        node_id.clone(),
        active_channel_id,
        None,
        keys,
        SettlementData {
            local_amount: 1000,
            remote_amount: 1000,
            tlcs: vec![],
        },
        ChannelFeatures::V2,
    );

    let events = SigningEvents::default();
    crate::event_handler::forward_event_to_watchtower_store(
        &events,
        NetworkServiceEvent::PendingChannelOfferExpired(active_channel_id),
        &store,
        node_id.clone(),
        &WatchtowerQuotas::default(),
    );

    assert!(
        store
            .get_watch_channels_with_nodes()
            .into_iter()
            .any(|(owner, data)| owner == node_id && data.channel_id == active_channel_id),
        "PendingChannelOfferExpired must not remove an active watched channel"
    );
}

fn test_pub_nonce(peer: Pubkey) -> musig2::PubNonce {
    let compressed = peer.serialize();
    let mut bytes = [0u8; 66];
    bytes[..33].copy_from_slice(&compressed);
    bytes[33..].copy_from_slice(&compressed);
    musig2::PubNonce::from_bytes(&bytes).expect("valid test pub nonce")
}

#[test]
fn to_be_accepted_channels_prune_expired_frees_stale_slots() {
    let mut pending = ToBeAcceptedChannels {
        total_number_limit: 2,
        total_bytes_limit: 1024 * 1024,
        ttl_ms: 10_000,
        map: HashMap::default(),
    };
    let peer = Privkey::from_slice(&[31u8; 32]).pubkey();
    let stale_id = Hash256::from([1u8; 32]);
    let fresh_id = Hash256::from([2u8; 32]);
    let dummy_open = OpenChannelV2 {
        chain_hash: get_chain_hash(),
        channel_id: stale_id,
        funding_udt_type_script: None,
        funding_amount: 100_000_000_000,
        shutdown_script: Script::default(),
        reserved_ckb_amount: 0,
        funding_fee_rate: 1_000,
        commitment_fee_rate: 1_000,
        commitment_delay_epoch: 10,
        max_tlc_value_in_flight: 100_000_000_000,
        max_tlc_number_in_flight: 16,
        funding_pubkey: peer,
        tlc_basepoint: peer,
        first_per_commitment_point: peer,
        second_per_commitment_point: peer,
        channel_announcement_nonce: None,
        initial_commitment_nonce: test_pub_nonce(peer),
        channel_flags: crate::fiber::types::ChannelFlags::empty(),
        channel_features: 1,
    };
    pending.map.insert(
        stale_id,
        (
            peer,
            PendingOpenChannel {
                open_channel: dummy_open.clone(),
                created_at: 1_000,
            },
        ),
    );
    pending.map.insert(
        fresh_id,
        (
            peer,
            PendingOpenChannel {
                open_channel: dummy_open,
                created_at: 8_000,
            },
        ),
    );

    let expired = pending.prune_expired(12_000);
    assert_eq!(expired, vec![stale_id]);
    assert!(!pending.map.contains_key(&stale_id));
    assert!(pending.map.contains_key(&fresh_id));
}

#[test]
fn matches_cooperative_close_tx_detects_signed_closing_tx_hash() {
    use crate::store::sample::StoreSample;
    let mut channel = ChannelActorState::samples(11)
        .into_iter()
        .next()
        .expect("sample channel");
    channel.session.closing = None;
    let peer = Privkey::from_slice(&[33u8; 32]).pubkey();
    let tx = ckb_types::core::TransactionBuilder::default().build();
    let expected_hash = tx.hash();
    let other_hash = Byte32::from_slice(&[9u8; 32]).unwrap();
    assert!(!matches_cooperative_close_tx(&channel, &expected_hash));

    channel.session.closing = Some(crate::fiber_types::ClosingSessionV2 {
        peer_wait_started_at: 0,
        superseded_by_force_close: false,
        own: crate::fiber_types::SigningNonceV2 {
            seed: [0u8; 32],
            channel_id: channel.id,
            owner: peer,
            number: 0,
            purpose: crate::fiber_types::NoncePurposeV2::Closing,
            public_nonce: test_pub_nonce(peer),
            context: None,
            signature: None,
        },
        shutdown: crate::fiber_types::gen::fiber::ShutdownV2::default(),
        remote_shutdown: None,
        transaction: Some(tx.data()),
        response: None,
        remote_response: None,
    });
    assert!(matches_cooperative_close_tx(&channel, &expected_hash));
    assert!(!matches_cooperative_close_tx(&channel, &other_hash));
}

#[test]
fn onchain_upstream_relay_already_handled_accepts_closed_upstream_channel() {
    use crate::store::sample::StoreSample;
    let mut upstream = ChannelActorState::samples(13)
        .into_iter()
        .next()
        .expect("sample channel");
    upstream.tlc_state.offered_tlcs.tlcs.clear();
    upstream.tlc_state.received_tlcs.tlcs.clear();
    let reason = RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(
        TlcErr::new(TlcErrorCode::PermanentChannelFailure),
        &[0u8; 32],
    ));
    upstream.state = ChannelState::ChannelReady;
    assert!(!onchain_upstream_relay_already_handled(
        &upstream, 1, &reason, false,
    ));

    upstream.state = ChannelState::Closed(
        CloseFlags::UNCOOPERATIVE_LOCAL | CloseFlags::WAITING_ONCHAIN_SETTLEMENT,
    );
    assert!(onchain_upstream_relay_already_handled(
        &upstream, 1, &reason, false,
    ));

    // A force-closed upstream channel awaiting on-chain settlement must NOT discard a
    // fulfillment relay until an on-chain outcome is recorded or settlement finishes.
    let fulfill = RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
        payment_preimage: Hash256::from([0xAA; 32]),
    });
    assert!(!onchain_upstream_relay_already_handled(
        &upstream, 1, &fulfill, false,
    ));
    assert!(onchain_upstream_relay_already_handled(
        &upstream, 1, &fulfill, true,
    ));
    upstream.state = ChannelState::Closed(CloseFlags::UNCOOPERATIVE_LOCAL);
    assert!(onchain_upstream_relay_already_handled(
        &upstream, 1, &fulfill, false,
    ));
}

#[cfg(not(target_arch = "wasm32"))]
struct RecordingActor<M>(std::marker::PhantomData<fn(M)>);

#[cfg(not(target_arch = "wasm32"))]
#[async_trait::async_trait]
impl<M: Send + 'static> Actor for RecordingActor<M> {
    type Msg = M;
    type State = mpsc::UnboundedSender<M>;
    type Arguments = mpsc::UnboundedSender<M>;

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        tx: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        Ok(tx)
    }

    async fn handle(
        &self,
        _myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        let _ = state.send(message);
        Ok(())
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn make_valid_open_channel_v2(channel_id: Hash256, peer: Pubkey) -> OpenChannelV2 {
    OpenChannelV2 {
        chain_hash: get_chain_hash(),
        channel_id,
        funding_udt_type_script: None,
        funding_amount: 100_000_000_000,
        shutdown_script: Script::default(),
        reserved_ckb_amount: 10_000_000_000,
        funding_fee_rate: crate::fiber::channel::DEFAULT_FEE_RATE,
        commitment_fee_rate: crate::fiber::channel::DEFAULT_COMMITMENT_FEE_RATE,
        commitment_delay_epoch: EpochNumberWithFraction::new(
            crate::fiber::config::DEFAULT_COMMITMENT_DELAY_EPOCHS,
            0,
            1,
        )
        .full_value(),
        max_tlc_value_in_flight: 100_000_000_000,
        max_tlc_number_in_flight: 16,
        funding_pubkey: peer,
        tlc_basepoint: peer,
        first_per_commitment_point: peer,
        second_per_commitment_point: peer,
        channel_announcement_nonce: None,
        initial_commitment_nonce: test_pub_nonce(peer),
        channel_flags: crate::fiber::types::ChannelFlags::empty(),
        channel_features: 1,
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[tokio::test]
async fn on_open_channel_checks_admission_before_evicting_and_emits_offer_expired() {
    use crate::tests::NetworkNode;

    let node = NetworkNode::new_with_node_name("open-channel-evict-admission").await;
    let (net_tx, mut net_rx) = mpsc::unbounded_channel::<NetworkActorMessage>();
    let (net_actor, _net_handle) = Actor::spawn(
        None,
        RecordingActor::<NetworkActorMessage>(std::marker::PhantomData),
        net_tx,
    )
    .await
    .expect("spawn recording network actor");

    let config = FiberConfig {
        auto_accept_channel_ckb_funding_amount: Some(0),
        pending_channels_number_limit: Some(4), // unaccepted_limit = 2
        to_be_accepted_channels_number_limit: Some(4),
        to_be_accepted_channels_bytes_limit: Some(1024 * 1024),
        ..Default::default()
    };

    let core = FiberActorCore::new(
        mpsc::channel(1).0,
        node.chain_actor.clone(),
        node.store.clone(),
        None,
        node.network_graph.clone(),
        node.chain_client.clone(),
    );
    let mut state = core.build_actor_state(
        &config,
        FiberActorStateArgs {
            private_key: Privkey::from_slice(&[51u8; 32]),
            entropy: [51u8; 32],
            default_shutdown_script: Script::default(),
            network: FiberActorRef::from_network(&net_actor),
            peer_channel_index: PeerChannelIndex::default(),
            features: FeatureVector::default(),
        },
    );

    let peer_a = Privkey::from_slice(&[61u8; 32]).pubkey();
    let peer_b = Privkey::from_slice(&[62u8; 32]).pubkey();
    let peer_c = Privkey::from_slice(&[63u8; 32]).pubkey();
    let mut peer_features = FeatureVector::default();
    peer_features.set_channel_v2_optional();
    state
        .p2p_peer_features
        .insert(peer_a, peer_features.clone());
    state
        .p2p_peer_features
        .insert(peer_b, peer_features.clone());
    state.p2p_peer_features.insert(peer_c, peer_features);

    // Fill unaccepted queue (limit 2) with two offers from peer_a.
    let now_ms = now_timestamp_as_millis_u64();
    let offer_a1 = Hash256::from([1u8; 32]);
    let offer_a2 = Hash256::from([2u8; 32]);
    state
        .on_open_channel_msg(peer_a, make_valid_open_channel_v2(offer_a1, peer_a))
        .await
        .expect("offer_a1 must be accepted");
    // Ensure deterministic ordering so offer_a1 is strictly older than offer_a2 (but not expired).
    state
        .to_be_accepted_channels
        .map
        .get_mut(&offer_a1)
        .expect("offer_a1 inserted")
        .1
        .created_at = now_ms.saturating_sub(2_000);
    state
        .on_open_channel_msg(peer_a, make_valid_open_channel_v2(offer_a2, peer_a))
        .await
        .expect("offer_a2 must be accepted");
    state
        .to_be_accepted_channels
        .map
        .get_mut(&offer_a2)
        .expect("offer_a2 inserted")
        .1
        .created_at = now_ms.saturating_sub(1_000);
    state
        .orphaned_inbound_offers
        .insert(offer_a1, now_ms.saturating_sub(2_000));
    while net_rx.try_recv().is_ok() {}

    // Case 1: Global pending channel limit fails even after projected eviction
    // (3 opening channels + 1 remaining unaccepted + 1 incoming = 5 > global limit 4).
    for i in 0u8..3 {
        let opening_id = Hash256::from([100u8 + i; 32]);
        state.peer_channel_index.add_channel(peer_c, opening_id);
        state.peer_channel_index.mark_channel_opening(opening_id);
    }
    let offer_b_rejected_global = Hash256::from([3u8; 32]);
    let err = state
        .on_open_channel_msg(
            peer_b,
            make_valid_open_channel_v2(offer_b_rejected_global, peer_b),
        )
        .await
        .expect_err("must reject when global pending limit exceeded even after eviction");
    assert!(matches!(
        err,
        ProcessingChannelError::ToBeAcceptedChannelsExceedLimit(_)
    ));
    assert!(
        state.to_be_accepted_channels.map.contains_key(&offer_a1),
        "existing offer must not be evicted when replacement fails global pending limit"
    );
    assert!(
        state.store.get_channel_open_record(&offer_a1).is_some(),
        "existing offer record must remain in store when replacement is rejected"
    );
    assert!(state.orphaned_inbound_offers.contains_key(&offer_a1));
    tokio::task::yield_now().await;
    while let Ok(msg) = net_rx.try_recv() {
        assert!(
            !matches!(
                msg,
                NetworkActorMessage::Fiber(FiberActorMessage::Notification(
                    NetworkServiceEvent::PendingChannelOfferExpired(_)
                        | NetworkServiceEvent::ChannelAbandon(_)
                ))
            ),
            "rejected replacement must not emit offer expiry or abandon notification"
        );
    }

    // Clear extra opening channels so global limit passes, then fail incoming peer's byte limit.
    for i in 0u8..3 {
        let opening_id = Hash256::from([100u8 + i; 32]);
        state
            .peer_channel_index
            .remove_channel(&peer_c, &opening_id);
    }
    state.to_be_accepted_channels.total_bytes_limit = 1;
    let offer_b_rejected_bytes = Hash256::from([4u8; 32]);
    let err = state
        .on_open_channel_msg(
            peer_b,
            make_valid_open_channel_v2(offer_b_rejected_bytes, peer_b),
        )
        .await
        .expect_err("must reject when incoming offer exceeds peer byte limit");
    assert!(matches!(
        err,
        ProcessingChannelError::ToBeAcceptedChannelsExceedLimit(_)
    ));
    assert!(
        state.to_be_accepted_channels.map.contains_key(&offer_a1),
        "existing offer must not be evicted when replacement fails byte limit"
    );
    assert!(state.store.get_channel_open_record(&offer_a1).is_some());
    assert!(state.orphaned_inbound_offers.contains_key(&offer_a1));
    tokio::task::yield_now().await;
    while let Ok(msg) = net_rx.try_recv() {
        assert!(!matches!(
            msg,
            NetworkActorMessage::Fiber(FiberActorMessage::Notification(
                NetworkServiceEvent::PendingChannelOfferExpired(_)
                    | NetworkServiceEvent::ChannelAbandon(_)
            ))
        ));
    }

    // Case 3: Restore byte limit so admission succeeds; oldest offer from peer_a is evicted
    // and emits PendingChannelOfferExpired (never ChannelAbandon).
    state.to_be_accepted_channels.total_bytes_limit = 1024 * 1024;
    let offer_b_accepted = Hash256::from([5u8; 32]);
    state
        .on_open_channel_msg(peer_b, make_valid_open_channel_v2(offer_b_accepted, peer_b))
        .await
        .expect("offer_b_accepted must be accepted");
    assert!(!state.to_be_accepted_channels.map.contains_key(&offer_a1));
    assert!(state.to_be_accepted_channels.map.contains_key(&offer_a2));
    assert!(state
        .to_be_accepted_channels
        .map
        .contains_key(&offer_b_accepted));
    assert!(state.store.get_channel_open_record(&offer_a1).is_none());
    assert!(!state.orphaned_inbound_offers.contains_key(&offer_a1));

    tokio::task::yield_now().await;
    let mut saw_offer_expired = false;
    let mut saw_channel_abandon = false;
    while let Ok(msg) = net_rx.try_recv() {
        match msg {
            NetworkActorMessage::Fiber(FiberActorMessage::Notification(
                NetworkServiceEvent::PendingChannelOfferExpired(id),
            )) if id == offer_a1 => {
                saw_offer_expired = true;
            }
            NetworkActorMessage::Fiber(FiberActorMessage::Notification(
                NetworkServiceEvent::ChannelAbandon(id),
            )) if id == offer_a1 => {
                saw_channel_abandon = true;
            }
            _ => {}
        }
    }
    assert!(
        saw_offer_expired,
        "capacity eviction must emit PendingChannelOfferExpired"
    );
    assert!(
        !saw_channel_abandon,
        "capacity eviction must never emit ChannelAbandon"
    );
}

#[cfg(not(target_arch = "wasm32"))]
#[tokio::test]
async fn retry_hold_tlc_sets_excludes_quarantined_stale_channel() {
    use crate::{
        fiber::tests::create_test_channel_state_with_tlc,
        fiber::types::HoldTlc,
        invoice::{CkbInvoice, Currency, InvoiceBuilder},
        tests::NetworkNode,
    };

    let node = NetworkNode::new_with_node_name("retry-hold-stale-channel").await;
    let (fiber_tx, mut fiber_rx) = mpsc::unbounded_channel::<FiberActorMessage>();
    let (fiber_actor, _fiber_handle) = Actor::spawn(
        None,
        RecordingActor::<FiberActorMessage>(std::marker::PhantomData),
        fiber_tx,
    )
    .await
    .expect("spawn recording fiber actor");
    let myself = FiberActorRef::from_fiber(&fiber_actor);

    let core = FiberActorCore::new(
        mpsc::channel(1).0,
        node.chain_actor.clone(),
        node.store.clone(),
        None,
        node.network_graph.clone(),
        node.chain_client.clone(),
    );

    let make_invoice = |payment_hash: Hash256| -> CkbInvoice {
        InvoiceBuilder::new(Currency::Fibb)
            .amount(Some(1000))
            .payment_hash(payment_hash)
            .expiry_time(Duration::from_secs(3600))
            .build()
            .expect("build invoice")
    };

    // 1. Open manual hold invoice with TLC on a quarantined Stale channel:
    // retry_hold_tlc_sets must NOT send SettleHoldTlcSet / SettleReceivedHoldTlcSet / TimeoutHoldTlc.
    let open_hash = Hash256::from([71u8; 32]);
    let ch_stale_open = Hash256::from([72u8; 32]);
    let mut st_open = create_test_channel_state_with_tlc(ch_stale_open, 0, 1000, open_hash, None);
    st_open.core.state = ChannelState::Stale;
    node.store
        .insert_invoice(make_invoice(open_hash), None)
        .unwrap();
    node.store
        .insert_channel_actor_state_for_test(st_open.clone());
    node.store.insert_payment_hold_tlc(
        open_hash,
        HoldTlc {
            channel_id: ch_stale_open,
            tlc_id: 0,
            hold_expire_at: now_timestamp_as_millis_u64() + 60_000,
        },
    );

    // 2. Received manual hold invoice without preimage on a Stale channel:
    // retry_hold_tlc_sets must expire it via reconcile_received_invoice_expiry.
    let recv_hash = Hash256::from([73u8; 32]);
    let ch_stale_recv = Hash256::from([74u8; 32]);
    let mut st_recv = create_test_channel_state_with_tlc(ch_stale_recv, 0, 1000, recv_hash, None);
    st_recv.core.state = ChannelState::Stale;
    node.store
        .insert_invoice(make_invoice(recv_hash), None)
        .unwrap();
    node.store
        .update_invoice_status(&recv_hash, CkbInvoiceStatus::Received)
        .unwrap();
    node.store.insert_channel_actor_state_for_test(st_recv);
    node.store.insert_payment_hold_tlc(
        recv_hash,
        HoldTlc {
            channel_id: ch_stale_recv,
            tlc_id: 0,
            hold_expire_at: now_timestamp_as_millis_u64() + 60_000,
        },
    );

    core.retry_hold_tlc_sets(&myself, true);
    tokio::task::yield_now().await;

    while let Ok(msg) = fiber_rx.try_recv() {
        match msg {
            FiberActorMessage::Command(FiberActorCommand::SettleHoldTlcSet(hash))
            | FiberActorMessage::Command(FiberActorCommand::SettleReceivedHoldTlcSet(hash))
            | FiberActorMessage::Command(FiberActorCommand::TimeoutHoldTlc(hash, _, _)) => {
                assert_ne!(
                    hash, open_hash,
                    "retry_hold_tlc_sets must not schedule settlement or timeout for Open invoice on Stale channel"
                );
            }
            _ => {}
        }
    }
    assert_eq!(
        node.store.get_invoice_status(&open_hash),
        Some(CkbInvoiceStatus::Open)
    );
    assert_eq!(
        node.store.get_invoice_status(&recv_hash),
        Some(CkbInvoiceStatus::Expired)
    );

    // 3. rebuild_missing_hold_tlc_rows must also skip quarantined Stale channels.
    node.store
        .remove_payment_hold_tlc(&open_hash, &ch_stale_open, 0);
    let state = core.build_actor_state(
        &FiberConfig::default(),
        FiberActorStateArgs {
            private_key: Privkey::from_slice(&[75u8; 32]),
            entropy: [75u8; 32],
            default_shutdown_script: Script::default(),
            network: myself,
            peer_channel_index: PeerChannelIndex::default(),
            features: FeatureVector::default(),
        },
    );
    state.rebuild_missing_hold_tlc_rows(&[st_open]);
    assert!(
        node.store.get_payment_hold_tlcs(open_hash).is_empty(),
        "rebuild_missing_hold_tlc_rows must not recreate hold rows for Stale channels"
    );
}

#[cfg(not(target_arch = "wasm32"))]
#[tokio::test]
async fn retry_hold_tlc_sets_replays_paid_mpp_selected_hold_without_arming_timeout() {
    use crate::{
        fiber::{tests::create_test_channel_state_with_tlc, types::HoldTlc},
        fiber_types::HashAlgorithm,
        invoice::{CkbInvoice, CkbInvoiceStatus, Currency, InvoiceBuilder},
        tests::NetworkNode,
    };

    let node = NetworkNode::new_with_node_name("retry-paid-mpp-hold").await;
    let (fiber_tx, mut fiber_rx) = mpsc::unbounded_channel::<FiberActorMessage>();
    let (fiber_actor, _fiber_handle) = Actor::spawn(
        None,
        RecordingActor::<FiberActorMessage>(std::marker::PhantomData),
        fiber_tx,
    )
    .await
    .expect("spawn recording fiber actor");
    let myself = FiberActorRef::from_fiber(&fiber_actor);
    let core = FiberActorCore::new(
        mpsc::channel(1).0,
        node.chain_actor.clone(),
        node.store.clone(),
        None,
        node.network_graph.clone(),
        node.chain_client.clone(),
    );

    let preimage = Hash256::from([81u8; 32]);
    let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage.as_ref()).into();
    let invoice: CkbInvoice = InvoiceBuilder::new(Currency::Fibb)
        .amount(Some(1000))
        .payment_hash(payment_hash)
        .payment_secret(Hash256::from([83u8; 32]))
        .allow_mpp(true)
        .expiry_time(Duration::from_secs(3600))
        .build()
        .expect("build mpp invoice");
    node.store
        .insert_invoice(invoice, Some(preimage))
        .expect("insert invoice");
    node.store
        .update_invoice_status(&payment_hash, CkbInvoiceStatus::Received)
        .expect("mark Received");
    node.store
        .update_invoice_status(&payment_hash, CkbInvoiceStatus::Paid)
        .expect("mark Paid");

    let ch_b = Hash256::from([82u8; 32]);
    let st_b = create_test_channel_state_with_tlc(ch_b, 1, 500, payment_hash, Some(1000));
    node.store.insert_channel_actor_state_for_test(st_b);
    node.store.insert_payment_hold_tlc(
        payment_hash,
        HoldTlc {
            channel_id: ch_b,
            tlc_id: 1,
            // Already past the original hold deadline to prove retry_hold_tlc_sets does not
            // emit TimeoutHoldTlc for a Paid MPP selected fulfill.
            hold_expire_at: now_timestamp_as_millis_u64().saturating_sub(1_000),
        },
    );

    core.retry_hold_tlc_sets(&myself, true);
    tokio::task::yield_now().await;

    let mut saw_settle_received = false;
    while let Ok(msg) = fiber_rx.try_recv() {
        match msg {
            FiberActorMessage::Command(FiberActorCommand::SettleReceivedHoldTlcSet(hash))
                if hash == payment_hash =>
            {
                saw_settle_received = true;
            }
            FiberActorMessage::Command(FiberActorCommand::TimeoutHoldTlc(hash, _, _))
                if hash == payment_hash =>
            {
                panic!(
                    "retry_hold_tlc_sets must not emit TimeoutHoldTlc for a Paid MPP selected hold"
                );
            }
            _ => {}
        }
    }
    assert!(
        saw_settle_received,
        "retry_hold_tlc_sets must dispatch SettleReceivedHoldTlcSet for a Paid MPP selected hold"
    );
}

#[cfg(not(target_arch = "wasm32"))]
#[tokio::test]
async fn restore_persisted_offline_channels_failed_open_record_cleans_up_tenant_opening() {
    use crate::{
        fiber::channel::TenantChannelOpening, store::sample::StoreSample, tests::NetworkNode,
    };
    use ckb_types::core::TransactionBuilder;

    let node = NetworkNode::new_with_node_name("restore-failed-open-cleanup").await;
    let (fiber_tx, mut fiber_rx) = mpsc::unbounded_channel::<FiberActorMessage>();
    let (fiber_actor, _fiber_handle) = Actor::spawn(
        None,
        RecordingActor::<FiberActorMessage>(std::marker::PhantomData),
        fiber_tx,
    )
    .await
    .expect("spawn recording fiber actor");
    let (chain_tx, mut chain_rx) = mpsc::unbounded_channel::<CkbChainMessage>();
    let (chain_actor, _chain_handle) = Actor::spawn(
        None,
        RecordingActor::<CkbChainMessage>(std::marker::PhantomData),
        chain_tx,
    )
    .await
    .expect("spawn recording chain actor");

    let mut channel_state = ChannelActorState::samples(29)
        .into_iter()
        .next()
        .expect("sample channel");
    let channel_id = channel_state.get_id();
    let funding_tx = TransactionBuilder::default().build().data();
    let expected_funding_tx_hash: Hash256 = funding_tx.calc_tx_hash().into();
    channel_state.state =
        ChannelState::NegotiatingFunding(fiber_types::NegotiatingFundingFlags::THEIR_INIT_SENT);
    channel_state.funding_tx = Some(funding_tx);
    node.store.insert_channel_actor_state(channel_state.clone());

    let mut open_record =
        ChannelOpenRecord::new(channel_id, channel_state.remote_pubkey, 100_000_000_000);
    open_record.fail("funding aborted before Closed(FUNDING_ABORTED) persisted".to_string());
    node.store.insert_channel_open_record(open_record);

    node.store.put_tenant_channel_opening(TenantChannelOpening {
        channel_id,
        command: OpenChannelWithExternalFundingCommand {
            pubkey: channel_state.remote_pubkey,
            funding_amount: 100_000_000_000,
            public: false,
            shutdown_script: Script::default(),
            funding_lock_script: Script::default(),
            funding_lock_script_cell_deps: vec![],
            funding_udt_type_script: None,
            commitment_fee_rate: None,
            commitment_delay_epoch: None,
            funding_fee_rate: None,
            tlc_expiry_delta: None,
            tlc_min_value: None,
            tlc_fee_proportional_millionths: None,
            max_tlc_value_in_flight: None,
            max_tlc_number_in_flight: None,
            external_channel_signer: None,
        },
        result: None,
        terminated: false,
    });

    let core = FiberActorCore::new(
        mpsc::channel(1).0,
        chain_actor,
        node.store.clone(),
        None,
        node.network_graph.clone(),
        node.chain_client.clone(),
    );
    let mut state = core.build_actor_state(
        &FiberConfig::default(),
        FiberActorStateArgs {
            private_key: Privkey::from_slice(&[81u8; 32]),
            entropy: [81u8; 32],
            default_shutdown_script: Script::default(),
            network: FiberActorRef::from_fiber(&fiber_actor),
            peer_channel_index: PeerChannelIndex::default(),
            features: FeatureVector::default(),
        },
    );

    // build_actor_state populates pending_external_funding_replies from unterminated tenant openings.
    assert!(state
        .pending_external_funding_replies
        .contains_key(&channel_id));
    assert_eq!(state.hosted_tenant_activity().pending_channel_operations, 1);

    let (tenant_reply_tx, tenant_reply_rx) = tokio::sync::oneshot::channel();
    state
        .pending_tenant_opening_replies
        .entry(channel_id)
        .or_default()
        .push(tenant_reply_tx.into());

    state.restore_persisted_offline_channels().await;

    assert!(
        node.store.get_channel_actor_state(&channel_id).is_none(),
        "failed open record recovery must delete non-closed channel actor state"
    );
    assert!(
        node.store.get_tenant_channel_opening(&channel_id).is_none(),
        "failed open record recovery must delete unterminated tenant_channel_opening"
    );
    assert!(state.pending_external_funding_replies.is_empty());
    assert!(state.pending_tenant_opening_replies.is_empty());
    assert_eq!(
        state.hosted_tenant_activity().pending_channel_operations,
        0,
        "hosted tenant must be able to idle-evict after failed open record cleanup"
    );
    assert!(
        tenant_reply_rx.await.expect("reply sent").is_err(),
        "pending tenant opening reply must receive an error"
    );

    tokio::task::yield_now().await;
    let mut saw_funding_aborted = false;
    while let Ok(msg) = fiber_rx.try_recv() {
        if matches!(
            msg,
            FiberActorMessage::Notification(NetworkServiceEvent::ChannelFundingAborted(id))
                if id == channel_id
        ) {
            saw_funding_aborted = true;
        }
    }
    assert!(
        saw_funding_aborted,
        "failed open record recovery must emit ChannelFundingAborted"
    );

    let mut saw_remove_funding_tx = false;
    while let Ok(msg) = chain_rx.try_recv() {
        if matches!(msg, CkbChainMessage::RemoveFundingTx(hash) if hash == expected_funding_tx_hash)
        {
            saw_remove_funding_tx = true;
        }
    }
    assert!(
        saw_remove_funding_tx,
        "failed open record recovery must remove funding tx tracking from chain actor"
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
