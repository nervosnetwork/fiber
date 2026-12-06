use ractor::{Actor, ActorProcessingErr, ActorRef};

use super::*;
use crate::tests::test_utils::NetworkNode;

struct RetryMailbox;

#[async_trait::async_trait]
impl Actor for RetryMailbox {
    type Msg = PaymentActorMessage;
    type State = ();
    type Arguments = ();

    async fn pre_start(&self, _: ActorRef<Self::Msg>, _: ()) -> Result<(), ActorProcessingErr> {
        Ok(())
    }

    async fn handle(
        &self,
        _: ActorRef<Self::Msg>,
        _: Self::Msg,
        _: &mut (),
    ) -> Result<(), ActorProcessingErr> {
        Ok(())
    }
}

#[tokio::test]
async fn trampoline_mpp_capacity_probe_preserves_no_path_as_temporary() {
    let mut node = NetworkNode::new_with_node_name("trampoline-mpp-no-path").await;
    let target = Privkey::from(&[2; 32]).pubkey();
    let payment_hash = crate::gen_rand_sha256_hash();
    let request = SendPaymentDataBuilder::new(target, 1_000, payment_hash)
        .max_fee_amount(Some(100))
        .max_parts(Some(2))
        .allow_mpp(true)
        .trampoline_context(Some(TrampolineContext::default()))
        .build()
        .unwrap();
    let session_key = request.session_key();
    node.store
        .insert_payment_session(PaymentSession::new_session(&node.store, request, 2));

    let actor = PaymentActor::new(
        node.store.clone(),
        node.network_graph.clone(),
        FiberActorRef::from_network(&node.network_actor),
    );
    let mut state = PaymentActorState::new(PaymentActorArguments {
        session_key,
        init_command: PaymentActorMessage::TlcUpdated,
    });
    let (mailbox, mailbox_task) = Actor::spawn(None, RetryMailbox, ()).await.unwrap();
    let result = actor
        .resume_payment_session(mailbox.clone(), &mut state, None)
        .await;
    assert!(matches!(
        result,
        Err(Error::NetworkGraphError(PathFindError::NoPathFound))
    ));
    let failed = node.store.get_payment_session(session_key).unwrap();
    assert_eq!(failed.status, PaymentStatus::Failed);
    assert_eq!(
        failed.last_error_code,
        Some(TlcErrorCode::TemporaryNodeFailure)
    );

    mailbox.stop(None);
    mailbox_task.await.unwrap();
    node.stop().await;
}

#[tokio::test]
async fn trampoline_route_configuration_error_clears_stale_temporary_code() {
    let mut node = NetworkNode::new_with_node_name("trampoline-invalid-route").await;
    let target = Privkey::from(&[3; 32]).pubkey();
    let payment_hash = crate::gen_rand_sha256_hash();
    let mut request = SendPaymentDataBuilder::new(target, 1_000, payment_hash)
        .max_fee_amount(Some(100))
        .max_parts(Some(2))
        .allow_mpp(true)
        .trampoline_context(Some(TrampolineContext::default()))
        .build()
        .unwrap();
    // Simulate a persisted session whose prior failed attempt was temporary,
    // but whose current routing configuration is now invalid.
    request.tlc_expiry_limit = 0;
    let session_key = request.session_key();
    let mut session = PaymentSession::new_session(&node.store, request, 2);
    session.last_error_code = Some(TlcErrorCode::TemporaryNodeFailure);
    node.store.insert_payment_session(session);

    let actor = PaymentActor::new(
        node.store.clone(),
        node.network_graph.clone(),
        FiberActorRef::from_network(&node.network_actor),
    );
    let mut state = PaymentActorState::new(PaymentActorArguments {
        session_key,
        init_command: PaymentActorMessage::TlcUpdated,
    });
    let (mailbox, mailbox_task) = Actor::spawn(None, RetryMailbox, ()).await.unwrap();
    let result = actor
        .resume_payment_session(mailbox.clone(), &mut state, None)
        .await;
    assert!(matches!(
        result,
        Err(Error::NetworkGraphError(PathFindError::Overflow(_)))
    ));
    let failed = node.store.get_payment_session(session_key).unwrap();
    assert_eq!(failed.status, PaymentStatus::Failed);
    assert_eq!(failed.last_error_code, None);

    mailbox.stop(None);
    mailbox_task.await.unwrap();
    node.stop().await;
}

#[tokio::test]
async fn send_payment_does_not_persist_unindexed_created_session_before_first_attempt() {
    let mut node = NetworkNode::new_with_node_name("defer-created-session").await;
    let target = Privkey::from(&[4; 32]).pubkey();
    let payment_hash = crate::gen_rand_sha256_hash();
    let request = SendPaymentDataBuilder::new(target, 1_000, payment_hash)
        .max_fee_amount(Some(100))
        .build()
        .unwrap();
    let session_key = request.session_key();

    let actor = PaymentActor::new(
        node.store.clone(),
        node.network_graph.clone(),
        FiberActorRef::from_network(&node.network_actor),
    );
    let (mailbox, mailbox_task) = Actor::spawn(None, RetryMailbox, ()).await.unwrap();

    // Hold the network graph write lock to pause `send_payment_with_payment_data`
    // inside `update_graph()`, matching a crash after entering dispatch but before
    // any attempt or channel wake-up index is written.
    let graph_guard = node.network_graph.write().await;
    let dispatch_actor = PaymentActor::new(
        node.store.clone(),
        node.network_graph.clone(),
        FiberActorRef::from_network(&node.network_actor),
    );
    let dispatch_mailbox = mailbox.clone();
    let dispatch_request = request.clone();
    let mut handle = tokio::spawn(async move {
        let mut state = PaymentActorState::new(PaymentActorArguments {
            session_key,
            init_command: PaymentActorMessage::TlcUpdated,
        });
        dispatch_actor
            .send_payment_with_payment_data(dispatch_mailbox, &mut state, dispatch_request)
            .await
    });

    // Yield until the spawned task has progressed past admission checks and is
    // parked awaiting the graph lock.
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    assert!(
        !handle.is_finished(),
        "send_payment_with_payment_data should still be blocked in update_graph()"
    );
    assert!(
        node.store.get_payment_session(session_key).is_none(),
        "must not persist an unindexed Created payment session before the first attempt"
    );
    assert!(!node
        .store
        .reconcile_attempts_channel_index()
        .contains(&session_key));

    // Abort the in-flight dispatch to simulate a crash during graph refresh.
    handle.abort();
    let _ = (&mut handle).await;
    drop(graph_guard);

    assert!(node.store.get_payment_session(session_key).is_none());

    // A subsequent retry for the same payment_hash must not be rejected as an
    // already-existing Created session; it proceeds to route building and fails
    // cleanly with NoPathFound.
    let mut retry_state = PaymentActorState::new(PaymentActorArguments {
        session_key,
        init_command: PaymentActorMessage::TlcUpdated,
    });
    let retry_err = actor
        .send_payment_with_payment_data(mailbox.clone(), &mut retry_state, request.clone())
        .await
        .expect_err("expected route building failure on retry after pre-attempt abort");
    assert!(
        !retry_err.message.contains("Payment session already exists"),
        "retry must not be rejected as an existing Created session: {}",
        retry_err.message
    );
    assert_eq!(
        node.store.get_payment_session(session_key).unwrap().status,
        PaymentStatus::Failed
    );

    // Verify atomic session + attempt + channel index persistence makes the
    // session immediately recoverable via reconcile_attempts_channel_index().
    let source = node.network_graph.read().await.get_source_pubkey();
    let atomic_hash = crate::gen_rand_sha256_hash();
    let atomic_request = SendPaymentDataBuilder::new(target, 1_000, atomic_hash)
        .max_fee_amount(Some(100))
        .build()
        .unwrap();
    let atomic_key = atomic_request.session_key();
    let atomic_session = PaymentSession::new_session(&node.store, atomic_request, 3);
    let attempt = atomic_session.new_attempt(
        1,
        source,
        target,
        vec![PaymentHopData {
            amount: 1_000,
            expiry: 1_000,
            next_hop: Some(target),
            funding_tx_hash: crate::gen_rand_sha256_hash(),
            hash_algorithm: HashAlgorithm::Sha256,
            custom_records: None,
            payment_preimage: None,
        }],
    );
    node.store
        .insert_payment_session_and_attempt(atomic_session, attempt);
    assert_eq!(
        node.store.get_payment_session(atomic_key).unwrap().status,
        PaymentStatus::Created
    );
    assert!(node.store.get_attempt(atomic_key, 1).is_some());
    assert!(
        node.store
            .reconcile_attempts_channel_index()
            .contains(&atomic_key),
        "atomically persisted Created session must be indexed for restart recovery"
    );

    mailbox.stop(None);
    mailbox_task.await.unwrap();
    node.stop().await;
}
