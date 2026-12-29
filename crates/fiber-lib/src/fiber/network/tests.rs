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

#[cfg(unix)]
#[test]
fn configure_p2p_tcp_socket_sets_reuse_address_only_for_listen() {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
    use std::os::fd::{FromRawFd, IntoRawFd};
    use tentacle::service::{TcpSocket, TransformerContext};

    fn new_test_tcp_socket(domain: socket2::Domain) -> TcpSocket {
        let raw = socket2::Socket::new(domain, socket2::Type::STREAM, Some(socket2::Protocol::TCP))
            .expect("create socket2 TCP socket")
            .into_raw_fd();
        // SAFETY: `raw` is a freshly created, owned TCP socket fd transferred from `socket2::Socket`.
        unsafe { TcpSocket::from_raw_fd(raw) }
    }

    let v4_addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8228));
    let v6_addr = SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 8228, 0, 0));

    let v4_listen = configure_p2p_tcp_socket(
        new_test_tcp_socket(socket2::Domain::IPV4),
        TransformerContext::new_listen(v4_addr),
    )
    .expect("configure v4 listen socket");
    assert!(socket2::SockRef::from(&v4_listen)
        .reuse_address()
        .expect("read v4 listen SO_REUSEADDR"));

    let v6_listen = configure_p2p_tcp_socket(
        new_test_tcp_socket(socket2::Domain::IPV6),
        TransformerContext::new_listen(v6_addr),
    )
    .expect("configure v6 listen socket");
    assert!(socket2::SockRef::from(&v6_listen)
        .reuse_address()
        .expect("read v6 listen SO_REUSEADDR"));

    let v4_dial = configure_p2p_tcp_socket(
        new_test_tcp_socket(socket2::Domain::IPV4),
        TransformerContext::new_dial(v4_addr),
    )
    .expect("configure v4 dial socket");
    assert!(!socket2::SockRef::from(&v4_dial)
        .reuse_address()
        .expect("read v4 dial SO_REUSEADDR"));

    let v6_dial = configure_p2p_tcp_socket(
        new_test_tcp_socket(socket2::Domain::IPV6),
        TransformerContext::new_dial(v6_addr),
    )
    .expect("configure v6 dial socket");
    assert!(!socket2::SockRef::from(&v6_dial)
        .reuse_address()
        .expect("read v6 dial SO_REUSEADDR"));
}

#[cfg(unix)]
#[tokio::test]
async fn p2p_tentacle_listener_rebinds_after_shutdown_and_rejects_concurrent_bind() {
    use std::io::ErrorKind;
    use tentacle::context::ServiceContext;
    use tentacle::error::TransportErrorKind;
    use tentacle::service::{ServiceError, ServiceEvent, TargetProtocol};
    use tentacle::traits::ServiceHandle;
    use tokio::sync::Notify;

    struct NotifyOnAcceptHandle {
        accepted: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl ServiceHandle for NotifyOnAcceptHandle {
        async fn handle_error(&mut self, _context: &mut ServiceContext, _error: ServiceError) {}
        async fn handle_event(&mut self, _context: &mut ServiceContext, event: ServiceEvent) {
            if matches!(event, ServiceEvent::SessionOpen { .. }) {
                self.accepted.notify_one();
            }
        }
    }

    fn build_service(
        accepted: Arc<Notify>,
    ) -> tentacle::service::Service<NotifyOnAcceptHandle, SecioKeyPair> {
        configure_p2p_service_builder(
            ServiceBuilder::default()
                .handshake_type(SecioKeyPair::secp256k1_generated().into())
                .forever(true),
        )
        .build(NotifyOnAcceptHandle { accepted })
    }

    for bind_addr_str in ["/ip4/127.0.0.1/tcp/0", "/ip4/127.0.0.1/tcp/0/ws"] {
        let bind_addr = MultiAddr::from_str(bind_addr_str).expect("valid multiaddr");

        let accepted = Arc::new(Notify::new());
        let mut service1 = build_service(Arc::clone(&accepted));
        let listened_addr = service1
            .listen(bind_addr)
            .await
            .expect("initial tentacle listen");
        let control1 = service1.control().clone();
        let task1 = tokio::spawn(async move {
            service1.run().await;
        });

        // Establish a real Tentacle session over TCP or /ws and keep the client alive across
        // server shutdown so the server initiates active close and leaves TIME_WAIT / FIN_WAIT2
        // on the bound port.
        let mut client_service = build_service(Arc::new(Notify::new()));
        let client_control = client_service.control().clone();
        client_service
            .dial(listened_addr.clone(), TargetProtocol::All)
            .await
            .expect("dial tentacle listener");
        let client_task = tokio::spawn(async move {
            client_service.run().await;
        });

        tokio::time::timeout(Duration::from_secs(5), accepted.notified())
            .await
            .unwrap_or_else(|_| panic!("tentacle did not accept {bind_addr_str} session"));

        // Concurrent listen on the exact same address while service1 is active must fail with AddrInUse.
        let mut concurrent_service = build_service(Arc::new(Notify::new()));
        let concurrent_err = concurrent_service
            .listen(listened_addr.clone())
            .await
            .expect_err("concurrent listen on active address must fail");
        match concurrent_err {
            TransportErrorKind::Io(err) => {
                assert_eq!(
                    err.kind(),
                    ErrorKind::AddrInUse,
                    "expected AddrInUse for {bind_addr_str}, got {err:?}"
                );
            }
            other => panic!("expected Io(AddrInUse) for {bind_addr_str}, got {other:?}"),
        }

        // Shut down service1 while the client service is still running so the server performs
        // active close (leaving the bound port in TIME_WAIT / FIN_WAIT2).
        control1.shutdown().await.expect("shutdown first service");
        task1.await.expect("first service task exited");

        // Immediately rebind a fresh Tentacle service to the exact same SocketAddr.
        let mut service2 = build_service(Arc::new(Notify::new()));
        let rebound_addr = service2
            .listen(listened_addr.clone())
            .await
            .unwrap_or_else(|err| {
                panic!("expected immediate rebind on {listened_addr} to succeed, got {err:?}")
            });
        assert_eq!(rebound_addr, listened_addr);

        let control2 = service2.control().clone();
        let task2 = tokio::spawn(async move {
            service2.run().await;
        });
        client_control
            .shutdown()
            .await
            .expect("shutdown client service");
        client_task.await.expect("client service task exited");
        control2.shutdown().await.expect("shutdown second service");
        task2.await.expect("second service task exited");
    }
}
