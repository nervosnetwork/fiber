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
fn mpp_recovery_scan_coalesces_up_events_without_losing_trailing_retry() {
    let mut last_scan = None;
    let mut trailing_scheduled = false;

    assert_eq!(
        decide_mpp_recovery_scan(&mut last_scan, &mut trailing_scheduled, 1_000),
        ChannelReadyRetryScanDecision::ScanNow
    );
    assert_eq!(last_scan, Some(1_000));

    assert_eq!(
        decide_mpp_recovery_scan(&mut last_scan, &mut trailing_scheduled, 2_000),
        ChannelReadyRetryScanDecision::ScheduleTrailing(Duration::from_millis(9_000))
    );
    assert_eq!(
        decide_mpp_recovery_scan(&mut last_scan, &mut trailing_scheduled, 3_000),
        ChannelReadyRetryScanDecision::AlreadyScheduled
    );
    assert_eq!(last_scan, Some(1_000));

    assert_eq!(
        decide_mpp_recovery_scan(&mut last_scan, &mut trailing_scheduled, 11_000),
        ChannelReadyRetryScanDecision::AlreadyScheduled
    );
    assert_eq!(last_scan, Some(1_000));

    trailing_scheduled = false;
    assert_eq!(
        decide_mpp_recovery_scan(&mut last_scan, &mut trailing_scheduled, 11_000),
        ChannelReadyRetryScanDecision::ScanNow
    );
}

#[cfg(not(target_arch = "wasm32"))]
#[tokio::test]
async fn repeated_unrelated_channel_up_does_not_repeat_mpp_pathfinding() {
    use crate::fiber::graph::ChannelInfo;
    use crate::fiber::payment::SendPaymentDataBuilder;
    use crate::gen_rand_sha256_hash;
    use crate::tests::test_utils::{create_n_nodes_network, MIN_RESERVED_CKB};
    use fiber_types::PaymentHopData;

    let funding = (100_000_000_000, MIN_RESERVED_CKB);
    let (nodes, channels) =
        create_n_nodes_network(&[((0, 1), funding), ((0, 2), funding)], 4).await;
    let [mut payer, mut first_hop, mut unrelated, mut payee] =
        nodes.try_into().expect("four nodes");
    let unrelated_channel = ChannelInfo::try_from(&payer.get_channel_actor_state(channels[1]))
        .expect("ready unrelated channel");
    let payment_hash = gen_rand_sha256_hash();
    let request = SendPaymentDataBuilder::new(payee.pubkey, 1_000, payment_hash)
        .max_fee_amount(Some(100))
        .allow_mpp(true)
        .max_parts(Some(2))
        .build()
        .expect("MPP request");
    let mut session = PaymentSession::new_session(&payer.store, request, 12);
    session.set_inflight_status();
    let mut attempt = session.new_attempt(
        1,
        payer.pubkey,
        payee.pubkey,
        vec![
            PaymentHopData {
                amount: 500,
                next_hop: Some(first_hop.pubkey),
                funding_tx_hash: payer
                    .get_channel_funding_tx(&channels[0])
                    .expect("first-hop funding tx"),
                ..Default::default()
            },
            PaymentHopData {
                amount: 500,
                ..Default::default()
            },
        ],
    );
    attempt.tried_times = attempt.try_limit + 1;
    attempt.set_failed_status("first hop was unavailable", true);
    payer.store.insert_payment_session(session);
    payer.store.insert_attempt(attempt);
    assert!(can_recover_failed_mpp_part(
        &payer.store.get_payment_session(payment_hash).unwrap(),
        &payer.store
    ));
    assert!(payer
        .store
        .get_payment_hashes_with_channel_index()
        .contains(&payment_hash));
    first_hop.stop().await;
    unrelated.stop().await;
    payee.stop().await;
    payer.restart().await;
    assert!(payer
        .store
        .get_payment_hashes_with_channel_index()
        .contains(&payment_hash));

    let up = || {
        NetworkActorMessage::Fiber(FiberActorMessage::Event(
            FiberActorEvent::OwnedChannelUpdateEvent(OwnedChannelUpdateEvent::Up(
                unrelated_channel.clone(),
            )),
        ))
    };
    let baseline = payer
        .get_payment_find_path_count(payment_hash)
        .await
        .unwrap_or(0);
    payer.network_actor.send_message(up()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if payer
                .get_payment_find_path_count(payment_hash)
                .await
                .unwrap_or(0)
                > baseline
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("first recovery searched for a route");
    let first_scan_count = payer
        .get_payment_find_path_count(payment_hash)
        .await
        .expect("first pathfind count");
    for _ in 0..3 {
        payer.network_actor.send_message(up()).unwrap();
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        payer.get_payment_find_path_count(payment_hash).await,
        Some(first_scan_count),
        "repeated unrelated Up must not repeat MPP pathfinding immediately"
    );

    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            if payer.get_payment_find_path_count(payment_hash).await == Some(first_scan_count + 1) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("one trailing recovery scan after the debounce interval");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        payer.get_payment_find_path_count(payment_hash).await,
        Some(first_scan_count + 1),
        "three repeated Up events must schedule only one trailing scan"
    );
    payer.stop().await;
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

#[cfg(unix)]
#[test]
fn configure_listen_tcp_socket_sets_reuse_address_only_for_listen() {
    use socket2::{Domain, Protocol as SocketProtocol, SockRef, Socket, Type};
    use std::net::SocketAddr;
    use std::os::unix::io::{FromRawFd, IntoRawFd};
    use tentacle::service::{TcpSocket, TransformerContext};

    let addr: SocketAddr = "127.0.0.1:8228".parse().expect("valid socket addr");

    let listen_raw = Socket::new(Domain::IPV4, Type::STREAM, Some(SocketProtocol::TCP))
        .expect("create listen socket")
        .into_raw_fd();
    // SAFETY: `listen_raw` is a newly created owned TCP socket fd.
    let listen_socket = unsafe { TcpSocket::from_raw_fd(listen_raw) };
    let listen_socket =
        configure_listen_tcp_socket(listen_socket, TransformerContext::new_listen(addr))
            .expect("configure listen socket");
    assert!(
        SockRef::from(&listen_socket)
            .reuse_address()
            .expect("read reuse_address"),
        "listening sockets must enable SO_REUSEADDR on Unix"
    );

    let dial_raw = Socket::new(Domain::IPV4, Type::STREAM, Some(SocketProtocol::TCP))
        .expect("create dial socket")
        .into_raw_fd();
    // SAFETY: `dial_raw` is a newly created owned TCP socket fd.
    let dial_socket = unsafe { TcpSocket::from_raw_fd(dial_raw) };
    let dial_socket = configure_listen_tcp_socket(dial_socket, TransformerContext::new_dial(addr))
        .expect("configure dial socket");
    assert!(
        !SockRef::from(&dial_socket)
            .reuse_address()
            .expect("read reuse_address"),
        "dial sockets must not enable SO_REUSEADDR"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn tentacle_service_rebinds_port_with_time_wait_connection() {
    use tentacle::error::TransportErrorKind;
    use tokio::io::AsyncReadExt;

    async fn create_time_wait_port() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral listener");
        let addr = listener.local_addr().expect("listener local addr");
        let (client_res, accept_res) =
            tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
        let mut client = client_res.expect("connect to listener");
        let (server, _) = accept_res.expect("accept connection");

        // Close the server side first (active close) so the kernel leaves the
        // local (127.0.0.1:port, ...) socket entry in TIME_WAIT after the peer
        // acknowledges the FIN.
        drop(server);
        let mut buf = [0u8; 1];
        assert_eq!(client.read(&mut buf).await.expect("read EOF"), 0);
        drop(client);
        drop(listener);
        addr.port()
    }

    for suffix in ["", "/ws"] {
        let port = create_time_wait_port().await;
        let listen_addr: Multiaddr = format!("/ip4/127.0.0.1/tcp/{port}{suffix}")
            .parse()
            .expect("valid listen multiaddr");

        // Confirm the unconfigured Tentacle 0.7.8 builder hits AddrInUse on the TIME_WAIT port.
        let mut unconfigured = ServiceBuilder::<SecioKeyPair>::default().build(());
        let err = unconfigured
            .listen(listen_addr.clone())
            .await
            .expect_err("default tentacle builder without SO_REUSEADDR should hit AddrInUse");
        assert!(
            matches!(&err, TransportErrorKind::Io(io_err) if io_err.kind() == std::io::ErrorKind::AddrInUse),
            "expected AddrInUse without reuse_address, got {err:?}"
        );

        // Confirm Fiber's configured builder immediately rebinds the same TIME_WAIT port.
        let mut configured =
            configure_tentacle_service_builder(ServiceBuilder::<SecioKeyPair>::default()).build(());
        let bound = configured
            .listen(listen_addr.clone())
            .await
            .expect("configured tentacle builder must rebind port with TIME_WAIT connection");
        assert_eq!(bound, listen_addr);
    }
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

#[test]
fn jit_retry_backoff_grows_then_stays_at_five_seconds() {
    assert_eq!(jit_retry_backoff(None), (50, 100));
    assert_eq!(jit_retry_backoff(Some(100)), (100, 200));
    assert_eq!(jit_retry_backoff(Some(4_000)), (4_000, 5_000));
    assert_eq!(jit_retry_backoff(Some(5_000)), (5_000, 5_000));
}

#[cfg(not(target_arch = "wasm32"))]
#[tokio::test]
async fn jit_upstream_still_held_rejects_closed_and_queued_remove_channels() {
    use crate::fiber::payment::SendPaymentDataBuilder;
    use crate::tests::create_nodes_with_established_channel;
    use fiber_types::{
        CommitmentNumbers, HashAlgorithm, InboundTlcStatus, RemoveTlcReason, TlcErr, TlcInfo,
        TlcStatus, TrampolineContext,
    };

    let (_node_a, mut node_b, channel_id) =
        create_nodes_with_established_channel(100_000_000_000, 100_000_000_000, false).await;

    let dummy_target = Privkey::from_slice(&[99u8; 32]).pubkey();
    let base_state = node_b.get_channel_actor_state(channel_id);

    for (tag, mutate_channel) in [
        (
            "closed",
            Box::new(|s: &mut ChannelActorState, _tlc_id: u64| {
                s.state = ChannelState::Closed(CloseFlags::UNCOOPERATIVE_LOCAL);
            }) as Box<dyn FnOnce(&mut ChannelActorState, u64) + Send>,
        ),
        (
            "queued_remove",
            Box::new(|s: &mut ChannelActorState, tlc_id: u64| {
                s.retryable_tlc_operations
                    .push_back(RetryableTlcOperation::RemoveTlc(
                        TLCId::Received(tlc_id),
                        RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(
                            TlcErr::new(TlcErrorCode::TemporaryNodeFailure),
                            &[0u8; 32],
                        )),
                    ));
            }),
        ),
    ] {
        let preimage = Hash256::from([if tag == "closed" { 9u8 } else { 10u8 }; 32]);
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage.as_ref()).into();
        let tlc_id = 0u64;

        let mut channel_state = base_state.clone();
        channel_state.tlc_state.add_received_tlc(TlcInfo {
            upstream_tlc_key: None,
            status: TlcStatus::Inbound(InboundTlcStatus::Committed),
            tlc_id: TLCId::Received(tlc_id),
            amount: 1_000,
            payment_hash,
            total_amount: None,
            payment_secret: None,
            attempt_id: None,
            expiry: u64::MAX,
            hash_algorithm: HashAlgorithm::CkbHash,
            onion_packet: None,
            shared_secret: [0u8; 32],
            is_trampoline_hop: false,
            created_at: CommitmentNumbers::new(),
            removed_reason: None,
            forwarding_tlc: None,
            removed_confirmed_at: None,
            applied_flags: AppliedFlags::empty(),
        });
        mutate_channel(&mut channel_state, tlc_id);
        node_b.store.insert_channel_actor_state(channel_state);

        let mut request = SendPaymentDataBuilder::new(dummy_target, 1_000, payment_hash)
            .max_fee_amount(Some(0))
            .build()
            .unwrap();
        request.trampoline_context = Some(TrampolineContext {
            remaining_trampoline_onion: Vec::new(),
            previous_tlcs: vec![PrevTlcInfo {
                prev_channel_id: channel_id,
                prev_tlc_id: tlc_id,
                shared_secret: Some([0u8; 32]),
                forwarding_fee: 0,
            }],
            hash_algorithm: HashAlgorithm::CkbHash,
            max_outgoing_tlc_expiry: Some(u64::MAX),
        });
        let mut session = PaymentSession::new_session(&node_b.store, request, 1);
        session.set_inflight_status();
        node_b.store.insert_payment_session(session);

        node_b
            .network_actor
            .send_message(NetworkActorMessage::new_command(
                FiberActorCommand::MaybeOpenJitChannel(payment_hash, dummy_target),
            ))
            .expect("send MaybeOpenJitChannel");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let saved = node_b.store.get_payment_session(payment_hash).unwrap();
            if saved.status == PaymentStatus::Failed {
                assert_eq!(
                    saved.last_error.as_deref(),
                    Some("upstream TLC is no longer held"),
                    "case {tag}: expected upstream-gone failure"
                );
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "case {tag}: payment did not fail when upstream TLC was no longer held"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    let _ = &mut node_b;
}

#[cfg(not(target_arch = "wasm32"))]
mod retry_hold_tlc_sets_tests {
    use super::*;
    use crate::fiber::channel::{ChannelCommand, ChannelCommandWithId};
    use crate::fiber::config::{DEFAULT_FINAL_TLC_EXPIRY_DELTA, DEFAULT_TLC_EXPIRY_DELTA};
    use crate::fiber::types::{
        BasicMppPaymentData, HashAlgorithm, HoldTlc, PaymentCustomRecords,
        PeeledPaymentOnionPacket, RemoveTlcReason,
    };
    use crate::gen_rand_sha256_hash;
    use crate::invoice::{CkbInvoiceStatus, Currency, InvoiceBuilder, InvoiceStore};
    use crate::tests::{
        create_nodes_with_established_channel, wait_until_timeout, NetworkNode, MIN_RESERVED_CKB,
    };
    use fiber_types::{AddTlcCommand, PaymentHopData, RemoveTlcFulfill, TLCId, TlcErrorCode};
    use secp256k1::SECP256K1;

    struct RecordingFiberActor {
        tx: mpsc::UnboundedSender<FiberActorMessage>,
    }

    #[async_trait::async_trait]
    impl Actor for RecordingFiberActor {
        type Msg = FiberActorMessage;
        type State = ();
        type Arguments = ();

        async fn pre_start(
            &self,
            _myself: ActorRef<Self::Msg>,
            _args: Self::Arguments,
        ) -> Result<Self::State, ActorProcessingErr> {
            Ok(())
        }

        async fn handle(
            &self,
            _myself: ActorRef<Self::Msg>,
            message: Self::Msg,
            _state: &mut Self::State,
        ) -> Result<(), ActorProcessingErr> {
            let _ = self.tx.send(message);
            Ok(())
        }
    }

    async fn spawn_recording_fiber_ref() -> (
        ActorRef<FiberActorMessage>,
        FiberActorRef,
        mpsc::UnboundedReceiver<FiberActorMessage>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (actor_ref, _handle) = Actor::spawn(None, RecordingFiberActor { tx }, ())
            .await
            .expect("spawn recording fiber actor");
        let fiber_ref = FiberActorRef::from_fiber(&actor_ref);
        (actor_ref, fiber_ref, rx)
    }

    async fn send_partial_mpp_tlc(
        payer: &mut NetworkNode,
        payee: &NetworkNode,
        channel_id: Hash256,
        payment_hash: Hash256,
        payment_secret: Hash256,
        part_amount: u128,
        total_amount: u128,
    ) -> (u64, [u8; 32]) {
        let hash_algorithm = HashAlgorithm::CkbHash;
        let tlc_expiry = now_timestamp_as_millis_u64()
            + DEFAULT_FINAL_TLC_EXPIRY_DELTA
            + DEFAULT_TLC_EXPIRY_DELTA;
        let mut custom_records = PaymentCustomRecords::default();
        BasicMppPaymentData::new(payment_secret, total_amount).write(&mut custom_records);
        let hops_infos = vec![
            PaymentHopData {
                amount: part_amount,
                expiry: tlc_expiry,
                next_hop: Some(payee.pubkey),
                hash_algorithm,
                custom_records: Some(custom_records.clone()),
                ..Default::default()
            },
            PaymentHopData {
                amount: part_amount,
                expiry: tlc_expiry,
                hash_algorithm,
                custom_records: Some(custom_records),
                ..Default::default()
            },
        ];
        let packet = PeeledPaymentOnionPacket::create(
            payer.get_private_key().clone(),
            hops_infos,
            Some(payment_hash.as_ref().to_vec()),
            SECP256K1,
        )
        .expect("create peeled packet");
        let shared_secret = packet.shared_secret;
        let add_tlc_result = ractor::call!(payer.network_actor, |rpc_reply| {
            NetworkActorMessage::new_command(FiberActorCommand::ControlFiberChannel(
                ChannelCommandWithId {
                    channel_id,
                    command: ChannelCommand::AddTlc(
                        AddTlcCommand {
                            upstream_tlc_key: None,
                            amount: part_amount,
                            hash_algorithm,
                            payment_hash,
                            expiry: tlc_expiry,
                            onion_packet: packet.next,
                            shared_secret,
                            is_trampoline_hop: false,
                            previous_tlc: None,
                            attempt_id: None,
                        },
                        rpc_reply,
                    ),
                },
            ))
        })
        .expect("payer network actor alive")
        .expect("add_tlc succeeded");
        (add_tlc_result.tlc_id, shared_secret)
    }

    fn build_open_mpp_invoice(
        payee: &NetworkNode,
        total_amount: u128,
    ) -> (Hash256, Hash256, Hash256, crate::invoice::CkbInvoice) {
        let preimage = gen_rand_sha256_hash();
        let payment_secret = gen_rand_sha256_hash();
        let invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(total_amount))
            .payment_preimage(preimage)
            .payee_pub_key(payee.pubkey.into())
            .allow_mpp(true)
            .payment_secret(payment_secret)
            .build()
            .expect("build MPP invoice");
        let payment_hash = *invoice.payment_hash();
        (preimage, payment_hash, payment_secret, invoice)
    }

    /// Catches restoring `continue;` inside `if self.store.get_preimage(&payment_hash).is_some()`.
    #[tokio::test]
    async fn expired_open_mpp_partial_hold_tlc_times_out_after_payee_restart() {
        let total_amount = 20_000_000_000u128;
        let part_amount = 10_000_000_000u128;
        let (mut payer, mut payee, channel_id) = create_nodes_with_established_channel(
            MIN_RESERVED_CKB + total_amount,
            MIN_RESERVED_CKB,
            true,
        )
        .await;

        let (preimage, payment_hash, payment_secret, invoice) =
            build_open_mpp_invoice(&payee, total_amount);
        payee.insert_invoice(invoice, Some(preimage));

        let (tlc_id, _shared_secret) = send_partial_mpp_tlc(
            &mut payer,
            &payee,
            channel_id,
            payment_hash,
            payment_secret,
            part_amount,
            total_amount,
        )
        .await;

        wait_until_timeout(5_000, || {
            payee.store.get_payment_hold_tlcs(payment_hash).len() == 1
        })
        .await;
        assert_eq!(
            payee.get_invoice_status(&payment_hash),
            Some(CkbInvoiceStatus::Open)
        );

        let held_tlc = payee.store.get_payment_hold_tlcs(payment_hash)[0].clone();
        payee.stop().await;

        // Simulate payee staying offline past hold_expire_at.
        tokio::time::sleep(Duration::from_secs(1)).await;
        payee.store.insert_payment_hold_tlc(
            payment_hash,
            HoldTlc {
                hold_expire_at: now_timestamp_as_millis_u64().saturating_sub(1_000),
                ..held_tlc
            },
        );

        payee.start().await;

        wait_until_timeout(10_000, || {
            payer
                .get_tlc(channel_id, TLCId::Offered(tlc_id))
                .and_then(|tlc| tlc.removed_reason)
                .is_some()
        })
        .await;

        let removed_reason = payer
            .get_tlc(channel_id, TLCId::Offered(tlc_id))
            .expect("offered TLC exists")
            .removed_reason
            .expect("TLC removed");
        match removed_reason {
            RemoveTlcReason::RemoveTlcFail(packet) => {
                let err = packet
                    .decode(payer.get_private_key().as_ref(), vec![payee.pubkey])
                    .expect("decode HoldTlcTimeout error");
                assert_eq!(err.error.error_code(), TlcErrorCode::HoldTlcTimeout);
            }
            other => panic!("expected HoldTlcTimeout failure, got {other:?}"),
        }
        assert!(
            payee.store.get_payment_hold_tlcs(payment_hash).is_empty(),
            "timed-out partial MPP hold TLC must be removed from store"
        );
        assert_eq!(
            payee.get_invoice_status(&payment_hash),
            Some(CkbInvoiceStatus::Open),
            "invoice must remain Open after partial MPP HoldTlcTimeout"
        );

        payer.stop().await;
        payee.stop().await;
    }

    /// Catches removing the `else if rearm_timeouts` branch or passing `false` at startup.
    #[tokio::test]
    async fn unexpired_open_mpp_partial_hold_tlc_rearms_timeout_on_startup() {
        let total_amount = 20_000_000_000u128;
        let part_amount = 10_000_000_000u128;
        let (mut payer, mut payee, channel_id) = create_nodes_with_established_channel(
            MIN_RESERVED_CKB + total_amount,
            MIN_RESERVED_CKB,
            true,
        )
        .await;

        let (preimage, payment_hash, payment_secret, invoice) =
            build_open_mpp_invoice(&payee, total_amount);
        payee.insert_invoice(invoice, Some(preimage));

        let (tlc_id, _shared_secret) = send_partial_mpp_tlc(
            &mut payer,
            &payee,
            channel_id,
            payment_hash,
            payment_secret,
            part_amount,
            total_amount,
        )
        .await;

        wait_until_timeout(5_000, || {
            payee.store.get_payment_hold_tlcs(payment_hash).len() == 1
        })
        .await;
        let held_tlc = payee.store.get_payment_hold_tlcs(payment_hash)[0].clone();
        payee.stop().await;

        // Allow tentacle shutdown to settle before restarting.
        tokio::time::sleep(Duration::from_secs(1)).await;
        // Set hold_expire_at in the future (1_000ms) — unexpired on startup, yet strictly
        // shorter than CHECK_CHANNELS_INTERVAL (3s) so only startup re-arming can fire it in time.
        let hold_expire_at = now_timestamp_as_millis_u64() + 1_000;
        payee.store.insert_payment_hold_tlc(
            payment_hash,
            HoldTlc {
                hold_expire_at,
                ..held_tlc
            },
        );

        let restart_started = tokio::time::Instant::now();
        payee.start().await;
        assert!(
            now_timestamp_as_millis_u64() < hold_expire_at,
            "payee restart must complete before hold_expire_at to exercise rearm_timeouts"
        );

        let deadline = restart_started + Duration::from_millis(2_600);
        tokio::time::timeout_at(deadline, async {
            loop {
                if payer
                    .get_tlc(channel_id, TLCId::Offered(tlc_id))
                    .and_then(|tlc| tlc.removed_reason)
                    .is_some()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("re-armed startup timeout must fire before CHECK_CHANNELS_INTERVAL");

        let removed_reason = payer
            .get_tlc(channel_id, TLCId::Offered(tlc_id))
            .expect("offered TLC exists")
            .removed_reason
            .expect("TLC removed");
        match removed_reason {
            RemoveTlcReason::RemoveTlcFail(packet) => {
                let err = packet
                    .decode(payer.get_private_key().as_ref(), vec![payee.pubkey])
                    .expect("decode HoldTlcTimeout error");
                assert_eq!(err.error.error_code(), TlcErrorCode::HoldTlcTimeout);
            }
            other => panic!("expected HoldTlcTimeout failure, got {other:?}"),
        }
        assert!(payee.store.get_payment_hold_tlcs(payment_hash).is_empty());
        assert_eq!(
            payee.get_invoice_status(&payment_hash),
            Some(CkbInvoiceStatus::Open)
        );

        // Also verify directly that `rearm_timeouts = false` (CheckChannels path) does NOT
        // schedule a duplicate timer for an unexpired hold TLC.
        let core = FiberActorCore::new(
            mpsc::channel(1).0,
            payee.chain_actor.clone(),
            payee.store.clone(),
            None,
            payee.network_graph.clone(),
            payee.chain_client.clone(),
        );
        let (actor_ref, fiber_ref, mut rx) = spawn_recording_fiber_ref().await;
        payee.store.insert_payment_hold_tlc(
            payment_hash,
            HoldTlc {
                channel_id,
                tlc_id: 99,
                hold_expire_at: now_timestamp_as_millis_u64() + 100,
            },
        );
        core.retry_hold_tlc_sets(&fiber_ref, false);
        let first = tokio::time::timeout(Duration::from_millis(500), rx.recv())
            .await
            .expect("expected SettleReceivedHoldTlcSet")
            .expect("channel open");
        assert!(matches!(
            first,
            FiberActorMessage::Command(FiberActorCommand::SettleReceivedHoldTlcSet(hash))
                if hash == payment_hash
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(250), rx.recv())
                .await
                .is_err(),
            "rearm_timeouts = false must not schedule a TimeoutHoldTlc timer"
        );
        actor_ref.stop(None);

        payer.stop().await;
        payee.stop().await;
    }

    /// Catches reordering `TimeoutHoldTlc` before `SettleReceivedHoldTlcSet` or removing the
    /// `Received` guard in `timeout_hold_tlc`.
    #[tokio::test]
    async fn expired_open_mpp_complete_hold_set_settles_instead_of_timing_out() {
        let total_amount = 20_000_000_000u128;
        let part_amount = 10_000_000_000u128;
        let (mut payer, mut payee, channel_id) = create_nodes_with_established_channel(
            MIN_RESERVED_CKB + total_amount,
            MIN_RESERVED_CKB,
            true,
        )
        .await;

        let (preimage, payment_hash, payment_secret, invoice) =
            build_open_mpp_invoice(&payee, total_amount);
        payee.insert_invoice(invoice, Some(preimage));

        let (tlc_id, _shared_secret) = send_partial_mpp_tlc(
            &mut payer,
            &payee,
            channel_id,
            payment_hash,
            payment_secret,
            part_amount,
            total_amount,
        )
        .await;

        wait_until_timeout(5_000, || {
            payee.store.get_payment_hold_tlcs(payment_hash).len() == 1
        })
        .await;
        let held_tlc = payee.store.get_payment_hold_tlcs(payment_hash)[0].clone();
        payee.stop().await;

        // Simulate a complete full-amount held TLC set persisted on disk while the invoice is
        // still Open and hold_expire_at has already elapsed before restart.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let mut channel_state = payee.get_channel_actor_state(channel_id);
        let received_tlc = channel_state
            .tlc_state
            .get_mut(&TLCId::Received(held_tlc.tlc_id))
            .expect("received TLC exists in channel state");
        received_tlc.amount = total_amount;
        payee.store.insert_channel_actor_state(channel_state);
        payee.store.insert_payment_hold_tlc(
            payment_hash,
            HoldTlc {
                hold_expire_at: now_timestamp_as_millis_u64().saturating_sub(1_000),
                ..held_tlc
            },
        );
        assert_eq!(
            payee.get_invoice_status(&payment_hash),
            Some(CkbInvoiceStatus::Open)
        );

        payee.start().await;

        wait_until_timeout(10_000, || {
            payer
                .get_tlc(channel_id, TLCId::Offered(tlc_id))
                .and_then(|tlc| tlc.removed_reason)
                .is_some()
        })
        .await;

        let removed_reason = payer
            .get_tlc(channel_id, TLCId::Offered(tlc_id))
            .expect("offered TLC exists")
            .removed_reason
            .expect("TLC removed");
        assert_eq!(
            removed_reason,
            RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
                payment_preimage: preimage,
            }),
            "complete expired Open MPP hold set must fulfill rather than time out"
        );
        assert!(matches!(
            payee.get_invoice_status(&payment_hash),
            Some(CkbInvoiceStatus::Received | CkbInvoiceStatus::Paid)
        ));

        payer.stop().await;
        payee.stop().await;
    }

    /// Catches removing the `CkbInvoiceStatus::Received` skip in `retry_hold_tlc_sets`.
    #[tokio::test]
    async fn expired_received_invoice_settles_and_does_not_send_timeout_hold_tlc() {
        let node = NetworkNode::new_with_node_name("retry-hold-received-skip").await;
        let core = FiberActorCore::new(
            mpsc::channel(1).0,
            node.chain_actor.clone(),
            node.store.clone(),
            None,
            node.network_graph.clone(),
            node.chain_client.clone(),
        );
        let (preimage, payment_hash, _payment_secret, invoice) =
            build_open_mpp_invoice(&node, 20_000_000_000);
        node.insert_invoice(invoice, Some(preimage));
        node.store
            .update_invoice_status(&payment_hash, CkbInvoiceStatus::Received)
            .expect("mark invoice Received");
        let channel_id = gen_rand_sha256_hash();
        node.store.insert_payment_hold_tlc(
            payment_hash,
            HoldTlc {
                channel_id,
                tlc_id: 7,
                hold_expire_at: now_timestamp_as_millis_u64().saturating_sub(1_000),
            },
        );

        let (actor_ref, fiber_ref, mut rx) = spawn_recording_fiber_ref().await;
        core.retry_hold_tlc_sets(&fiber_ref, true);

        let first = tokio::time::timeout(Duration::from_millis(500), rx.recv())
            .await
            .expect("expected SettleReceivedHoldTlcSet")
            .expect("channel open");
        assert!(matches!(
            first,
            FiberActorMessage::Command(FiberActorCommand::SettleReceivedHoldTlcSet(hash))
                if hash == payment_hash
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(150), rx.recv())
                .await
                .is_err(),
            "Received invoice must not dispatch TimeoutHoldTlc"
        );
        actor_ref.stop(None);
    }

    /// Catches sharing the JIT rejection probe budget with ordinary Trampoline forwards.
    #[test]
    fn jit_rejection_probe_budget_isolated_from_trampoline_forwards() {
        let peer = crate::gen_rand_fiber_public_key();
        let now_ms = 100_000u64;
        let mut trampoline_bucket: HashMap<Pubkey, VecDeque<u64>> = HashMap::new();
        let mut jit_bucket: HashMap<Pubkey, VecDeque<u64>> = HashMap::new();

        for _ in 0..20 {
            FiberActorState::<crate::store::Store, crate::ckb::tests::test_utils::MockCkbChainClient>::record_probe_bucket_failure(
                &mut jit_bucket,
                peer,
                now_ms,
            );
        }

        assert!(FiberActorState::<
            crate::store::Store,
            crate::ckb::tests::test_utils::MockCkbChainClient,
        >::probe_bucket_rate_limited(
            &mut jit_bucket, &peer, now_ms,
        ));
        assert!(!FiberActorState::<
            crate::store::Store,
            crate::ckb::tests::test_utils::MockCkbChainClient,
        >::probe_bucket_rate_limited(
            &mut trampoline_bucket, &peer, now_ms,
        ));
    }
}
