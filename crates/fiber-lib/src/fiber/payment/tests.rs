use ckb_types::packed::OutPoint;
use fiber_types::{
    AttemptStatus, Hash256, PaymentHopData, PaymentSession, PaymentStatus, Privkey,
    RemoveTlcReason, TlcErr, TlcErrPacket, TlcErrorCode,
};
use ractor::{Actor, ActorProcessingErr, ActorRef};

use crate::fiber::{
    channel::ChannelActorStateStore, graph::NetworkGraphStateStore, network::TestFiberMessageKind,
    FiberActorEvent, FiberActorRef,
};
use crate::tests::test_utils::{
    create_n_nodes_network, create_nodes_with_established_channel, NetworkNode, MIN_RESERVED_CKB,
};

use super::{
    PaymentActor, PaymentActorArguments, PaymentActorMessage, PaymentActorState, PaymentSessionExt,
    PaymentTlcRemoveContext, SendPaymentDataBuilder,
};

struct RetryMailbox;

fn routing_state(session: &PaymentSession) -> PaymentActorState {
    PaymentActorState::new(PaymentActorArguments {
        session_key: session.session_key(),
        init_command: PaymentActorMessage::TlcUpdated,
    })
}

fn two_part_payment(
    payer: &NetworkNode,
    payee: &NetworkNode,
) -> (PaymentActor<crate::store::Store>, PaymentSession) {
    let actor = PaymentActor::new(
        payer.store.clone(),
        payer.network_graph.clone(),
        FiberActorRef::from_network(&payer.network_actor),
    );
    let request =
        SendPaymentDataBuilder::new(payee.pubkey, 150_000_000_000, crate::gen_rand_sha256_hash())
            .max_fee_amount(Some(100_000_000))
            .allow_mpp(true)
            .max_parts(Some(2))
            .build()
            .unwrap();
    (actor, PaymentSession::new_session(&payer.store, request, 6))
}

#[tokio::test]
async fn test_full_tlc_slot_does_not_reuse_pending_sibling_capacity() {
    let funding = (MIN_RESERVED_CKB + 100_000_000_000, MIN_RESERVED_CKB);
    let (nodes, _) = create_n_nodes_network(&[((0, 1), funding); 2], 2).await;
    let [payer, payee] = nodes.try_into().expect("two nodes");
    let (actor, mut session) = two_part_payment(&payer, &payee);
    let mut state = routing_state(&session);
    let [pending, refused] = actor
        .build_payment_routes(&mut session, &state)
        .await
        .unwrap()
        .try_into()
        .expect("two parts");
    // Only the second Add has replied. The first still occupies its planned
    // capacity, even though the graph has not tracked the Add success yet.
    state.pending_add_results.insert(pending.id);
    session.append_attempt(pending);
    session.append_attempt(refused.clone());
    let error = TlcErr::new_channel_fail(
        TlcErrorCode::TlcNumberExceedLimit,
        payer.pubkey,
        refused.first_hop_channel_outpoint().unwrap().clone(),
        None,
    );
    assert!(
        !actor
            .can_retry_full_channel(&mut state, &session, &refused, &error, Some(0))
            .await
    );
}

#[tokio::test]
async fn test_full_tlc_slot_retries_must_fit_on_the_remaining_channels() {
    use crate::fiber::channel::ProcessingChannelError;

    let funding = (MIN_RESERVED_CKB + 100_000_000_000, MIN_RESERVED_CKB);
    let (nodes, _) = create_n_nodes_network(&[((0, 1), funding); 3], 2).await;
    let [payer, payee] = nodes.try_into().expect("two nodes");
    let (actor, mut session) = two_part_payment(&payer, &payee);
    let mut state = routing_state(&session);
    let parts = actor
        .build_payment_routes(&mut session, &state)
        .await
        .unwrap();
    assert_eq!(parts.len(), 2);
    for part in &parts {
        state.pending_add_results.insert(part.id);
        payer.store.insert_attempt(part.clone());
    }
    payer.store.insert_payment_session(session);

    // Deliver both refusals before the first retry runs. Either shard fits
    // on the spare 1,000 CKB channel, but together they need 1,500 CKB.
    let (mailbox, task) = Actor::spawn(None, RetryMailbox, ()).await.unwrap();
    for part in parts {
        let error = TlcErr::new_channel_fail(
            TlcErrorCode::TlcNumberExceedLimit,
            payer.pubkey,
            part.first_hop_channel_outpoint().unwrap().clone(),
            None,
        );
        actor
            .handle_add_tlc_result_event(
                mailbox.clone(),
                &mut state,
                Some(part.id),
                Err((ProcessingChannelError::TlcNumberExceedLimit, error)),
            )
            .await;
    }
    mailbox.stop(None);
    task.await.unwrap();

    let session = payer.store.get_payment_session(state.session_key).unwrap();
    assert_eq!(session.status, PaymentStatus::Failed);
    assert_eq!(
        session.last_error_code,
        Some(TlcErrorCode::TlcNumberExceedLimit)
    );
    assert_eq!(state.retry_send_payment_count, 1);
}

#[tokio::test]
async fn test_restart_replaces_failed_mpp_part_with_original_first_hop_offline() {
    use crate::invoice::{Currency, InvoiceBuilder};
    use crate::tests::test_utils::{
        create_n_nodes_network, establish_channel_between_nodes, ChannelParameters,
        MIN_RESERVED_CKB,
    };
    use crate::{fiber::PaymentStatus, gen_rand_sha256_hash};
    use fiber_types::PaymentSession;

    // The only route at the time of the failed attempt is A -> B -> C.
    let funding = (100_000_000_000, MIN_RESERVED_CKB);
    let (nodes, channels) = create_n_nodes_network(
        &[((0, 1), funding), ((1, 2), funding), ((0, 3), funding)],
        4,
    )
    .await;
    let [mut a, mut b, mut c, mut d] = nodes.try_into().expect("four nodes");
    let preimage = gen_rand_sha256_hash();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_preimage(preimage)
        .payee_pub_key(c.pubkey.into())
        .allow_mpp(true)
        .payment_secret(gen_rand_sha256_hash())
        .build_with_sign(|hash| secp256k1::SECP256K1.sign_ecdsa_recoverable(hash, &c.private_key.0))
        .unwrap();
    c.insert_invoice(invoice.clone(), Some(preimage));
    let request = super::SendPaymentCommand {
        invoice: Some(invoice.to_string()),
        max_parts: Some(4),
        ..Default::default()
    }
    .build_send_payment_data(Currency::Fibd)
    .unwrap();
    let hash = request.payment_hash;
    let mut session = PaymentSession::new_session(&a.store, request, 12);
    let actor = PaymentActor::new(
        a.store.clone(),
        a.network_graph.clone(),
        FiberActorRef::from_network(&a.network_actor),
    );
    let state = routing_state(&session);
    let mut attempt = actor
        .build_payment_routes(&mut session, &state)
        .await
        .unwrap()
        .pop()
        .unwrap();
    session.append_attempt(attempt.clone());
    assert_eq!(
        attempt.first_hop_channel_outpoint(),
        a.get_channel_outpoint(&channels[0]).as_ref()
    );
    let (_, direct_tx) = establish_channel_between_nodes(
        &mut a,
        &mut c,
        ChannelParameters::new(funding.0, funding.1),
    )
    .await;

    // Crash after persisting the exhausted part but before allocating its replacement.
    attempt.tried_times = attempt.try_limit + 1;
    attempt.set_failed_status("temporary first-hop failure", true);
    assert_eq!(attempt.status, AttemptStatus::Failed);
    a.store.insert_payment_session(session);
    a.store.insert_attempt(attempt);
    assert!(a.get_payment_session(hash).unwrap().allow_more_attempts());
    let unrelated = a.get_channel_outpoint(&channels[2]).unwrap();
    b.stop().await;
    c.stop().await;
    a.restart().await;

    // A -> D comes back first. It cannot reach C and must not fail the session.
    a.connect_to(&mut d).await;
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while a
            .network_graph
            .read()
            .await
            .get_channel(&unrelated)
            .is_none()
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("unrelated channel reestablished");
    assert_eq!(
        a.get_payment_session(hash).unwrap().status,
        PaymentStatus::Created
    );
    assert_eq!(a.store.get_attempts(hash).len(), 1);
    c.start().await;
    a.connect_to(&mut c).await;
    let finished = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        a.wait_until_payment_finished(hash),
    )
    .await;
    let current = a.get_payment_session(hash).unwrap();
    assert!(
        finished.is_ok(),
        "recovered payment did not finish: status {:?}, attempts {:?}",
        current.status,
        current
            .attempts()
            .map(|attempt| (attempt.id, attempt.status))
            .collect::<Vec<_>>()
    );
    let attempts = a.store.get_attempts(hash);
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0].status, AttemptStatus::Failed);
    assert!(attempts[1].is_success());
    assert_eq!(
        attempts[1].first_hop_channel_outpoint().unwrap().tx_hash(),
        direct_tx.into()
    );
}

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

struct DropAdmissionReply;

#[async_trait::async_trait]
impl Actor for DropAdmissionReply {
    type Msg = crate::fiber::NetworkActorMessage;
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
        // Drop the reply without reporting acceptance or rejection.
        Ok(())
    }
}

#[tokio::test]
async fn test_review_lost_admission_returns_trackable_payment() {
    use crate::fiber::{NetworkActorMessage, PaymentStatus};

    let (a, b, _) = create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    let request = super::SendPaymentCommand {
        target_pubkey: Some(b.pubkey),
        amount: Some(1000),
        keysend: Some(true),
        ..Default::default()
    }
    .build_send_payment_data(crate::invoice::Currency::Fibd)
    .unwrap();
    let hash = request.payment_hash;
    let (network, network_task) = Actor::spawn(None, DropAdmissionReply, ()).await.unwrap();
    let actor = PaymentActor::new(
        a.store.clone(),
        a.network_graph.clone(),
        FiberActorRef::from_network(&network),
    );
    let mut state = PaymentActorState::new(PaymentActorArguments {
        session_key: hash.into(),
        init_command: PaymentActorMessage::TlcUpdated,
    });
    let (myself, task) = Actor::spawn(None, RetryMailbox, ()).await.unwrap();
    let response = actor
        .send_payment_with_payment_data(myself, &mut state, request)
        .await;
    task.await.unwrap();
    network.stop(None);
    network_task.await.unwrap();
    let response =
        response.expect("a retained payment must return a trackable response, not an RPC failure");
    assert_eq!(response.payment_hash, hash);
    assert_eq!(response.status, PaymentStatus::Created);
    let attempts = a.store.get_attempts(hash);
    assert_eq!(attempts.len(), 1);
    let id = attempts[0].id;
    a.network_actor
        .send_message(NetworkActorMessage::new_event(
            FiberActorEvent::RetrySendPayment(hash.into(), Some(id)),
        ))
        .unwrap();
    a.wait_until_success(hash).await;
    a.wait_until_payment_finished(hash).await;
    a.wait_until_no_inflight_payments().await;
    assert_eq!(a.store.get_attempts(hash).len(), 1);
    assert_eq!(a.store.get_attempt(hash, id).unwrap().tried_times, 1);
}

#[tokio::test]
async fn test_review_rerouted_lost_admission_recovers_on_current_channel() {
    use crate::fiber::{NetworkActorMessage, PaymentStatus};

    let (a, b, channel_id) =
        create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    let request = super::SendPaymentCommand {
        target_pubkey: Some(b.pubkey),
        amount: Some(1000),
        keysend: Some(true),
        ..Default::default()
    }
    .build_send_payment_data(crate::invoice::Currency::Fibd)
    .unwrap();
    let hash = request.payment_hash;
    let (network, network_task) = Actor::spawn(None, DropAdmissionReply, ()).await.unwrap();
    let actor = PaymentActor::new(
        a.store.clone(),
        a.network_graph.clone(),
        FiberActorRef::from_network(&network),
    );
    let mut state = PaymentActorState::new(PaymentActorArguments {
        session_key: hash.into(),
        init_command: PaymentActorMessage::TlcUpdated,
    });
    let (myself, task) = Actor::spawn(None, RetryMailbox, ()).await.unwrap();
    let response = actor
        .send_payment_with_payment_data(myself, &mut state, request)
        .await;
    task.await.unwrap();
    network.stop(None);
    network_task.await.unwrap();
    let response =
        response.expect("a retained payment must return a trackable response, not an RPC failure");
    assert_eq!(response.payment_hash, hash);
    assert_eq!(response.status, PaymentStatus::Created);
    let attempts = a.store.get_attempts(hash);
    assert_eq!(attempts.len(), 1);
    let id = attempts[0].id;
    let current_outpoint = attempts[0].first_hop_channel_outpoint().unwrap().clone();
    let mut attempt = attempts[0].clone();
    let mut hops = attempt.route_hops.clone();
    hops[0].funding_tx_hash = fiber_types::Hash256::from([77; 32]);
    attempt.update_route(hops);
    let old_outpoint = attempt.first_hop_channel_outpoint().unwrap().clone();
    attempt.status = AttemptStatus::Retrying;
    attempt.last_error = Some("rebuild route after failure".to_owned());
    a.store.insert_attempt(attempt);
    let mut session = a.store.get_payment_session(hash).unwrap();
    let (network, network_task) = Actor::spawn(None, DropAdmissionReply, ()).await.unwrap();
    let actor = PaymentActor::new(
        a.store.clone(),
        a.network_graph.clone(),
        FiberActorRef::from_network(&network),
    );
    let mut state = PaymentActorState::new(PaymentActorArguments {
        session_key: hash.into(),
        init_command: PaymentActorMessage::TlcUpdated,
    });
    let (myself, task) = Actor::spawn(None, RetryMailbox, ()).await.unwrap();
    let result = actor
        .retry_payment_attempt(myself, &mut state, &mut session, Some(id))
        .await;
    task.await.unwrap();
    network.stop(None);
    network_task.await.unwrap();
    assert!(matches!(
        result,
        Err(crate::Error::PaymentAdmissionInterrupted(_))
    ));
    let retained = a.store.get_attempt(hash, id).unwrap();
    assert!(retained.is_retrying());
    assert_eq!(
        retained.first_hop_channel_outpoint(),
        Some(&current_outpoint)
    );
    assert!(a
        .store
        .get_pending_attempts_by_channel_outpoint(&old_outpoint)
        .is_empty());
    assert_eq!(
        a.store
            .get_pending_attempts_by_channel_outpoint(&current_outpoint)
            .len(),
        1
    );
    // Only B becomes ready. No old-channel event or direct retry rescues the payment.
    a.network_actor
        .send_message(NetworkActorMessage::new_event(
            FiberActorEvent::ChannelReady(channel_id, b.pubkey, current_outpoint),
        ))
        .unwrap();
    a.wait_until_success(hash).await;
    a.wait_until_payment_finished(hash).await;
    a.wait_until_no_inflight_payments().await;
    assert_eq!(a.store.get_attempts(hash).len(), 1);
    assert_eq!(a.store.get_attempt(hash, id).unwrap().tried_times, 1);
}

#[tokio::test]
async fn test_lost_admission_reply_does_not_fail_or_retry_attempt() {
    use crate::fiber::PaymentStatus;

    let (a, b, _) = create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    let hash = a
        .send_payment_keysend(&b, 1000, false)
        .await
        .unwrap()
        .payment_hash;
    a.wait_until_payment_finished(hash).await;
    a.wait_until_no_inflight_payments().await;
    let mut attempt = a.store.get_attempts(hash).pop().unwrap();
    attempt.status = AttemptStatus::Created;
    attempt.preimage = None;
    let tried_times = attempt.tried_times;
    a.store.insert_attempt(attempt.clone());
    let mut session = a.store.get_payment_session(hash).unwrap();
    session.status = PaymentStatus::Created;
    a.store.insert_payment_session(session.clone());
    let (network, network_task) = Actor::spawn(None, DropAdmissionReply, ()).await.unwrap();
    let actor = PaymentActor::new(
        a.store.clone(),
        a.network_graph.clone(),
        FiberActorRef::from_network(&network),
    );
    let mut state = PaymentActorState::new(PaymentActorArguments {
        session_key: hash.into(),
        init_command: PaymentActorMessage::TlcUpdated,
    });
    let (myself, task) = Actor::spawn(None, RetryMailbox, ()).await.unwrap();
    let result = actor
        .send_attempt(myself, &mut state, &mut session, &mut attempt)
        .await;
    assert!(matches!(
        result,
        Err(crate::Error::PaymentAdmissionInterrupted(_))
    ));
    let preserved = a.store.get_attempt(hash, attempt.id).unwrap();
    assert_eq!(preserved.status, AttemptStatus::Created);
    assert_eq!(preserved.tried_times, tried_times);
    assert_eq!(state.retry_send_payment_count, 0);
    assert_eq!(
        a.store.get_persisted_payment_status(hash),
        Some(PaymentStatus::Created)
    );
    task.await.unwrap();
    network.stop(None);
    network_task.await.unwrap();
}

#[tokio::test]
async fn test_review_retry_lost_admission_preserves_attempt() {
    use crate::fiber::PaymentStatus;
    let (a, b, _) = create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    let hash = a
        .send_payment_keysend(&b, 1000, false)
        .await
        .unwrap()
        .payment_hash;
    a.wait_until_payment_finished(hash).await;
    a.wait_until_no_inflight_payments().await;
    for mpp in [false, true] {
        let mut attempt = a.store.get_attempts(hash).pop().unwrap();
        attempt.status = AttemptStatus::Retrying;
        attempt.preimage = None;
        attempt.last_error = None;
        a.store.insert_attempt(attempt.clone());
        let mut session = a.store.get_payment_session(hash).unwrap();
        session.status = PaymentStatus::Created;
        session.request.keysend = !mpp;
        session.request.allow_mpp = mpp;
        session.request.max_parts = Some(3);
        a.store.insert_payment_session(session.clone());
        let (network, network_task) = Actor::spawn(None, DropAdmissionReply, ()).await.unwrap();
        let actor = PaymentActor::new(
            a.store.clone(),
            a.network_graph.clone(),
            FiberActorRef::from_network(&network),
        );
        let mut state = PaymentActorState::new(PaymentActorArguments {
            session_key: hash.into(),
            init_command: PaymentActorMessage::TlcUpdated,
        });
        let (myself, task) = Actor::spawn(None, RetryMailbox, ()).await.unwrap();
        let result = actor
            .retry_payment_attempt(myself, &mut state, &mut session, Some(attempt.id))
            .await;
        task.await.unwrap();
        network.stop(None);
        network_task.await.unwrap();
        let preserved = a.store.get_attempt(hash, attempt.id).unwrap();
        assert_eq!(
            preserved.status,
            AttemptStatus::Retrying,
            "lost retry admission must not fail the attempt (mpp={mpp})"
        );
        assert!(matches!(
            result,
            Err(crate::Error::PaymentAdmissionInterrupted(_))
        ));
        assert_eq!(preserved.tried_times, attempt.tried_times);
        assert_eq!(state.retry_send_payment_count, 0);
        assert_eq!(a.store.get_attempts(hash).len(), 1);
        assert_eq!(
            a.store.get_persisted_payment_status(hash),
            Some(PaymentStatus::Created)
        );
    }
}

#[tokio::test]
async fn test_retry_exhaustion_does_not_publish_failed_while_tlc_is_inflight() {
    assert_retry_decision_with_inflight_tlc(true, false).await;
}

#[tokio::test]
async fn test_full_part_capacity_waits_without_stopping_payment() {
    assert_retry_decision_with_inflight_tlc(false, false).await;
}

#[tokio::test]
async fn test_reserved_retry_at_budget_limit_is_not_stopped_before_dispatch() {
    assert_retry_decision_with_inflight_tlc(false, true).await;
}

async fn assert_retry_decision_with_inflight_tlc(exhausted: bool, reserved_retry: bool) {
    use super::SendPaymentCommand;
    use crate::{fiber::PaymentStatus, gen_rand_sha256_hash};
    let (a, b, _) = create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    let invoice = b.build_basic_invoice(1000, gen_rand_sha256_hash());
    let hash = *invoice.payment_hash();
    b.insert_invoice(invoice.clone(), None);
    a.send_payment(SendPaymentCommand {
        invoice: Some(invoice.to_string()),
        ..Default::default()
    })
    .await
    .unwrap();
    a.wait_until_inflight(hash).await;
    let mut session = a.store.get_payment_session(hash).unwrap();
    session.request.amount = if reserved_retry { 1000 } else { 2000 };
    session.request.max_parts = Some(1);
    session.try_limit = if exhausted { 0 } else { 100 };
    if reserved_retry {
        let mut attempt = a.store.get_attempts(hash).pop().unwrap();
        attempt.status = AttemptStatus::Retrying;
        attempt.tried_times = 2;
        session.try_limit = 2;
        a.store.insert_attempt(attempt);
    }
    a.store.insert_payment_session(session.clone());
    let actor = PaymentActor::new(
        a.store.clone(),
        a.network_graph.clone(),
        FiberActorRef::from_network(&a.network_actor),
    );
    if reserved_retry {
        actor.advance_payment_result(&PaymentActorState::new(PaymentActorArguments {
            session_key: hash.into(),
            init_command: PaymentActorMessage::TlcUpdated,
        }));
    }
    let decision = actor.payment_need_more_retry(&mut session);
    if reserved_retry {
        let recovered = a.store.get_payment_session(hash).unwrap();
        assert!(
            recovered.can_retry(),
            "tried_times includes the reserved next send, not just sends already executed"
        );
        assert!(!recovered.status.is_final());
        assert!(matches!(decision, Ok(false)));
        return;
    }
    assert_eq!(
        a.store
            .get_payment_session(hash)
            .unwrap()
            .effective_status(&a.store),
        PaymentStatus::Inflight,
        "a retry decision must not publish final failure while an issued TLC can still fulfill"
    );
    if !exhausted {
        assert!(
            matches!(decision, Ok(false)),
            "full part capacity is a wait, not a terminal error"
        );
    }
}

#[tokio::test]
async fn test_success_exits_without_failing_unissued_attempts_or_rewriting_session() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    let (a, b, _) = create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    let hash = a
        .send_payment_keysend(&b, 1000, false)
        .await
        .unwrap()
        .payment_hash;
    a.wait_until_payment_finished(hash).await;
    a.wait_until_no_inflight_payments().await;
    let settled = a.store.get_attempts(hash).pop().unwrap();
    let outpoint = settled.first_hop_channel_outpoint().unwrap().clone();
    // Recovery can leave planned or retryable attempts that never reached a channel.
    for (id, status) in [(2, AttemptStatus::Created), (3, AttemptStatus::Retrying)] {
        let mut unissued = settled.clone();
        unissued.id = id;
        unissued.status = status;
        unissued.preimage = None;
        a.store.insert_attempt(unissued);
    }
    let session = a.store.get_payment_session(hash).unwrap();
    assert!(!session.has_pending_payment_work(&a.store));
    assert_eq!(
        a.store
            .get_pending_attempts_by_channel_outpoint(&outpoint)
            .len(),
        2
    );

    let writes = Arc::new(AtomicUsize::new(0));
    let mut store = a.store.clone();
    let observed = writes.clone();
    store.set_watcher(Arc::new(move |_| {
        observed.fetch_add(1, Ordering::SeqCst);
    }));
    let actor = PaymentActor::new(
        store,
        a.network_graph.clone(),
        FiberActorRef::from_network(&a.network_actor),
    );
    let (mailbox, task) = Actor::spawn(None, RetryMailbox, ()).await.unwrap();
    let mut state = PaymentActorState::new(PaymentActorArguments {
        session_key: hash.into(),
        init_command: PaymentActorMessage::TlcUpdated,
    });
    actor
        .handle_command(mailbox, &mut state, PaymentActorMessage::TlcUpdated)
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        a.store.get_attempt(hash, 2).unwrap().status,
        AttemptStatus::Created
    );
    assert_eq!(
        a.store.get_attempt(hash, 3).unwrap().status,
        AttemptStatus::Retrying
    );
    assert!(a
        .store
        .get_pending_attempts_by_channel_outpoint(&outpoint)
        .is_empty());
    assert_eq!(
        writes.load(Ordering::SeqCst),
        0,
        "an unchanged success must not publish duplicate store updates"
    );
}

#[tokio::test]
async fn test_retrying_add_respects_live_owner_but_not_closed_failure_queue() {
    let (mut a, mut b, id) =
        create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    a.hold_next_fiber_messages(b.pubkey, id, TestFiberMessageKind::CommitmentSigned, 1)
        .await;
    let hash = a
        .send_payment_keysend(&b, 1000, false)
        .await
        .unwrap()
        .payment_hash;
    a.wait_for_held_fiber_messages(1).await;
    let mut attempt = a.store.get_attempts(hash).pop().unwrap();
    b.stop().await;
    a.stop().await;
    let actor = PaymentActor::new(
        a.store.clone(),
        a.network_graph.clone(),
        FiberActorRef::from_network(&a.network_actor),
    );
    let mut source = a.get_channel_actor_state(id);
    let mut tlc = source.tlc_state.offered_tlcs.tlcs[0].clone();
    source.tlc_state.offered_tlcs.tlcs.clear();
    source
        .retryable_tlc_operations
        .push_back(fiber_types::RetryableTlcOperation::AddTlc(
            fiber_types::AddTlcCommand {
                upstream_tlc_key: tlc.upstream_tlc_key,
                amount: tlc.amount,
                payment_hash: tlc.payment_hash,
                attempt_id: tlc.attempt_id,
                expiry: tlc.expiry,
                hash_algorithm: tlc.hash_algorithm,
                onion_packet: tlc.onion_packet.clone(),
                shared_secret: tlc.shared_secret,
                previous_tlc: None,
                is_trampoline_hop: tlc.is_trampoline_hop,
            },
        ));
    a.store.insert_channel_actor_state(source.clone());
    attempt.status = AttemptStatus::Retrying;
    attempt.tried_times = 1;
    assert!(actor.channel_owns_attempt(&attempt));
    source.state = fiber_types::ChannelState::Closed(fiber_types::CloseFlags::COOPERATIVE);
    a.store.insert_channel_actor_state(source.clone());
    assert!(
        !actor.channel_owns_attempt(&attempt),
        "a closed failure notification cannot execute the retry"
    );
    attempt.status = AttemptStatus::Created;
    assert!(
        actor.channel_owns_attempt(&attempt),
        "Created must still wait for the durable failure handoff"
    );
    attempt.status = AttemptStatus::Retrying;
    tlc.applied_flags.insert(fiber_types::AppliedFlags::REMOVE);
    source
        .session
        .remove_effects
        .push((tlc, Some(attempt.tried_times)));
    a.store.insert_channel_actor_state(source.clone());
    assert!(
        actor.channel_owns_attempt(&attempt),
        "the current execution's outbox must prevent a duplicate retry"
    );
    source.session.remove_effects[0].1 = Some(attempt.tried_times - 1);
    a.store.insert_channel_actor_state(source.clone());
    assert!(
        !actor.channel_owns_attempt(&attempt),
        "an older failed execution must not prevent retrying"
    );
    source.session.remove_effects[0].1 = None;
    a.store.insert_channel_actor_state(source.clone());
    assert!(
        actor.channel_owns_attempt(&attempt),
        "an unbound result must be resolved before retrying"
    );
    source.session.remove_effects[0].0.upstream_tlc_key = Some(fiber_types::UpstreamTlcKey {
        incoming_channel_id: fiber_types::Hash256::from([81; 32]),
        incoming_tlc_id: 7,
    });
    a.store.insert_channel_actor_state(source.clone());
    assert!(
        !actor.channel_owns_attempt(&attempt),
        "same hash and attempt ID in another hosted session must not own this execution"
    );
    let other_session = source.session.remove_effects[0].0.upstream_tlc_key;
    for operation in &mut source.retryable_tlc_operations {
        if let fiber_types::RetryableTlcOperation::AddTlc(command) = operation {
            command.upstream_tlc_key = other_session;
        }
    }
    a.store.insert_channel_actor_state(source.clone());
    assert!(
        !super::attempt_has_channel_work(&attempt, &a.store),
        "another hosted session's queued Add and outbox must not delay this payment"
    );
    source.retryable_tlc_operations.clear();
    source.session.remove_effects.clear();
    a.store.insert_channel_actor_state(source);
    attempt.last_error = Some("persisted failure awaiting retry".to_owned());
    a.store.insert_attempt(attempt.clone());
    let (mailbox, task) = Actor::spawn(None, RetryMailbox, ()).await.unwrap();
    let mut state = PaymentActorState::new(PaymentActorArguments {
        session_key: hash.into(),
        init_command: PaymentActorMessage::RetrySendPayment(None),
    });
    actor.register_payment_retry(mailbox.clone(), &mut state, Some(attempt.id));
    // The stopped transport is intentional: a duplicate startup claim must do no network work.
    actor
        .handle_command(
            mailbox.clone(),
            &mut state,
            PaymentActorMessage::ResumeAfterClosedChannel(attempt.id),
        )
        .await
        .unwrap();
    assert_eq!(
        a.store.get_attempt(hash, attempt.id).unwrap().status,
        AttemptStatus::Retrying,
        "startup must not dispatch again while a live callback's retry is scheduled"
    );
    mailbox.stop(None);
    task.await.unwrap();
}

#[tokio::test]
async fn test_non_retryable_mpp_failure_with_active_sibling_persists_terminal_and_blocks_recovery()
{
    let mut node = NetworkNode::new_with_node_name("mpp-non-retryable-sibling").await;
    let target = Privkey::from(&[11; 32]).pubkey();
    let payment_hash = crate::gen_rand_sha256_hash();
    let request = SendPaymentDataBuilder::new(target, 1_000, payment_hash)
        .max_fee_amount(Some(100))
        .allow_mpp(true)
        .max_parts(Some(2))
        .build()
        .unwrap();
    let session_key = request.session_key();
    let mut session = PaymentSession::new_session(&node.store, request, 6);
    session.set_inflight_status();

    let mut shard1 = session.new_attempt(
        1,
        node.pubkey,
        target,
        vec![PaymentHopData {
            amount: 500,
            ..Default::default()
        }],
    );
    shard1.set_inflight_status();
    let mut shard2 = session.new_attempt(
        2,
        node.pubkey,
        target,
        vec![PaymentHopData {
            amount: 500,
            ..Default::default()
        }],
    );
    shard2.set_inflight_status();
    session.append_attempt(shard1.clone());
    session.append_attempt(shard2.clone());
    node.store.insert_payment_session(session.clone());
    node.store.insert_attempt(shard1.clone());
    node.store.insert_attempt(shard2);

    let actor = PaymentActor::new(
        node.store.clone(),
        node.network_graph.clone(),
        FiberActorRef::from_network(&node.network_actor),
    );
    actor.set_attempt_fail_with_error(
        &mut session,
        &mut shard1,
        Some(TlcErrorCode::IncorrectOrUnknownPaymentDetails),
        "incorrect payment details",
        false,
    );

    let persisted = node.store.get_payment_session(session_key).unwrap();
    assert_eq!(persisted.status, PaymentStatus::Failed);
    assert_eq!(
        persisted.last_error_code,
        Some(TlcErrorCode::IncorrectOrUnknownPaymentDetails)
    );
    assert!(
        !super::can_recover_failed_mpp_part(&persisted, &node.store),
        "non-retryable failure must not be resurrected by startup MPP recovery"
    );
    node.stop().await;
}

#[tokio::test]
async fn test_mpp_attempt_exhaustion_schedules_resplit_and_guards_check_payment_status() {
    let mut node = NetworkNode::new_with_node_name("mpp-exhausted-resplit").await;
    let target = Privkey::from(&[12; 32]).pubkey();
    let payment_hash = crate::gen_rand_sha256_hash();
    let request = SendPaymentDataBuilder::new(target, 1_000, payment_hash)
        .max_fee_amount(Some(100))
        .allow_mpp(true)
        .max_parts(Some(2))
        .build()
        .unwrap();
    let session_key = request.session_key();
    let mut session = PaymentSession::new_session(&node.store, request, 6);
    session.set_inflight_status();

    let channel_outpoint = OutPoint::new(crate::gen_rand_sha256_hash().into(), 0);
    let funding_tx_hash: Hash256 = channel_outpoint.tx_hash().into();
    let mut shard1 = session.new_attempt(
        1,
        node.pubkey,
        target,
        vec![
            PaymentHopData {
                amount: 500,
                next_hop: Some(target),
                funding_tx_hash,
                ..Default::default()
            },
            PaymentHopData {
                amount: 500,
                ..Default::default()
            },
        ],
    );
    shard1.set_inflight_status();
    shard1.tried_times = shard1.try_limit + 1;
    session.append_attempt(shard1.clone());
    node.store.insert_payment_session(session);
    node.store.insert_attempt(shard1.clone());

    let actor = PaymentActor::new(
        node.store.clone(),
        node.network_graph.clone(),
        FiberActorRef::from_network(&node.network_actor),
    );
    let (mailbox, mailbox_task) = Actor::spawn(None, RetryMailbox, ()).await.unwrap();
    let mut state = PaymentActorState::new(PaymentActorArguments {
        session_key,
        init_command: PaymentActorMessage::TlcUpdated,
    });

    actor
        .handle_add_tlc_result_event(
            mailbox.clone(),
            &mut state,
            Some(shard1.id),
            Err((
                crate::fiber::channel::ProcessingChannelError::InvalidState(
                    "temporary channel failure".to_owned(),
                ),
                TlcErr::new_channel_fail(
                    TlcErrorCode::TemporaryChannelFailure,
                    node.pubkey,
                    channel_outpoint,
                    None,
                ),
            )),
        )
        .await;

    let updated_attempt = node.store.get_attempt(session_key, shard1.id).unwrap();
    assert_eq!(updated_attempt.status, AttemptStatus::Failed);
    let updated_session = node.store.get_payment_session(session_key).unwrap();
    assert_ne!(
        updated_session.status,
        PaymentStatus::Failed,
        "session with remaining MPP retry budget must not be marked Failed"
    );
    assert!(
        state.pending_resplit_retries > 0,
        "exhausted MPP shard on retryable error must arm pending_resplit_retries"
    );

    actor.handle_check_payment_status(mailbox.clone(), &mut state);
    tokio::task::yield_now().await;
    assert_eq!(
        mailbox.get_status(),
        ractor::ActorStatus::Running,
        "periodic status check must not stop the actor while a resplit retry is armed"
    );

    mailbox.stop(None);
    mailbox_task.await.unwrap();
    node.stop().await;
}

#[tokio::test]
async fn test_replayed_remove_tlc_fail_decouples_terminal_from_mpp_resplit() {
    let mut node = NetworkNode::new_with_node_name("mpp-replay-remove-tlc").await;
    let target = Privkey::from(&[13; 32]).pubkey();
    let channel_id = crate::gen_rand_sha256_hash();
    let channel_outpoint = OutPoint::new(crate::gen_rand_sha256_hash().into(), 0);
    let funding_tx_hash: Hash256 = channel_outpoint.tx_hash().into();

    // Case 1: Retryable MPP failure replay returns Ok(true) once and keeps session non-final.
    let retryable_hash = crate::gen_rand_sha256_hash();
    let request = SendPaymentDataBuilder::new(target, 1_000, retryable_hash)
        .max_fee_amount(Some(100))
        .allow_mpp(true)
        .max_parts(Some(2))
        .build()
        .unwrap();
    let session_key = request.session_key();
    let mut session = PaymentSession::new_session(&node.store, request, 6);
    session.set_inflight_status();
    let mut attempt = session.new_attempt(
        1,
        node.pubkey,
        target,
        vec![
            PaymentHopData {
                amount: 500,
                next_hop: Some(target),
                funding_tx_hash,
                ..Default::default()
            },
            PaymentHopData {
                amount: 500,
                ..Default::default()
            },
        ],
    );
    attempt.tried_times = attempt.try_limit + 1;
    attempt.set_failed_status("temporary channel failure", true);
    session.append_attempt(attempt.clone());
    node.store.insert_payment_session(session);
    node.store.insert_attempt(attempt.clone());

    let actor = PaymentActor::new(
        node.store.clone(),
        node.network_graph.clone(),
        FiberActorRef::from_network(&node.network_actor),
    );
    let mut state = PaymentActorState::new(PaymentActorArguments {
        session_key,
        init_command: PaymentActorMessage::TlcUpdated,
    });
    let completion = PaymentTlcRemoveContext {
        channel_id,
        channel_outpoint: channel_outpoint.clone(),
        tlc_id: fiber_types::TLCId::Offered(1),
        tried_times: attempt.tried_times,
    };
    let temp_err = TlcErr::new_channel_fail(
        TlcErrorCode::TemporaryChannelFailure,
        node.pubkey,
        channel_outpoint.clone(),
        None,
    );
    let retry = actor
        .handle_remove_tlc_event(
            &mut state,
            Some(attempt.id),
            RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(temp_err.clone(), &[0; 32])),
            Some(&temp_err),
            Some(&completion),
        )
        .await
        .unwrap();
    assert!(
        retry,
        "replayed retryable MPP failure with remaining budget must schedule resplit"
    );
    assert_ne!(
        node.store.get_payment_session(session_key).unwrap().status,
        PaymentStatus::Failed
    );
    let duplicate_retry = actor
        .handle_remove_tlc_event(
            &mut state,
            Some(attempt.id),
            RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(temp_err.clone(), &[0; 32])),
            Some(&temp_err),
            Some(&completion),
        )
        .await
        .unwrap();
    assert!(
        !duplicate_retry,
        "duplicate replay of the same on-chain removal must be deduplicated"
    );

    // Case 2: Non-retryable replay persists terminal Failed with error code.
    let terminal_hash = crate::gen_rand_sha256_hash();
    let request = SendPaymentDataBuilder::new(target, 1_000, terminal_hash)
        .max_fee_amount(Some(100))
        .allow_mpp(true)
        .max_parts(Some(2))
        .build()
        .unwrap();
    let terminal_key = request.session_key();
    let mut session = PaymentSession::new_session(&node.store, request, 6);
    session.set_inflight_status();
    let mut attempt = session.new_attempt(
        1,
        node.pubkey,
        target,
        vec![
            PaymentHopData {
                amount: 500,
                next_hop: Some(target),
                funding_tx_hash,
                ..Default::default()
            },
            PaymentHopData {
                amount: 500,
                ..Default::default()
            },
        ],
    );
    attempt.tried_times = 1;
    attempt.set_failed_status("incorrect payment details", false);
    session.append_attempt(attempt.clone());
    node.store.insert_payment_session(session);
    node.store.insert_attempt(attempt.clone());

    let mut terminal_state = PaymentActorState::new(PaymentActorArguments {
        session_key: terminal_key,
        init_command: PaymentActorMessage::TlcUpdated,
    });
    let terminal_completion = PaymentTlcRemoveContext {
        channel_id,
        channel_outpoint,
        tlc_id: fiber_types::TLCId::Offered(2),
        tried_times: attempt.tried_times,
    };
    let terminal_err = TlcErr::new(TlcErrorCode::IncorrectOrUnknownPaymentDetails);
    let retry = actor
        .handle_remove_tlc_event(
            &mut terminal_state,
            Some(attempt.id),
            RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(terminal_err.clone(), &[0; 32])),
            Some(&terminal_err),
            Some(&terminal_completion),
        )
        .await
        .unwrap();
    assert!(!retry);
    let persisted = node.store.get_payment_session(terminal_key).unwrap();
    assert_eq!(persisted.status, PaymentStatus::Failed);
    assert_eq!(
        persisted.last_error_code,
        Some(TlcErrorCode::IncorrectOrUnknownPaymentDetails)
    );
    node.stop().await;
}

#[tokio::test]
async fn test_recover_failed_mpp_masks_offline_public_local_channel_until_online() {
    let funding = (100_000_000_000, MIN_RESERVED_CKB);
    let (nodes, channels) = create_n_nodes_network(
        &[((0, 1), funding), ((1, 2), funding), ((0, 3), funding)],
        4,
    )
    .await;
    let [mut a, mut b, mut c, mut d] = nodes.try_into().expect("four nodes");
    let ad_funding_tx = a.get_channel_funding_tx(&channels[2]).unwrap();

    let preimage = crate::gen_rand_sha256_hash();
    let invoice = crate::invoice::InvoiceBuilder::new(crate::invoice::Currency::Fibd)
        .amount(Some(1_000))
        .payment_preimage(preimage)
        .payee_pub_key(c.pubkey.into())
        .allow_mpp(true)
        .payment_secret(crate::gen_rand_sha256_hash())
        .build_with_sign(|hash| secp256k1::SECP256K1.sign_ecdsa_recoverable(hash, &c.private_key.0))
        .unwrap();
    c.insert_invoice(invoice.clone(), Some(preimage));

    let request = super::SendPaymentCommand {
        invoice: Some(invoice.to_string()),
        max_parts: Some(2),
        ..Default::default()
    }
    .build_send_payment_data(crate::invoice::Currency::Fibd)
    .unwrap();
    let payment_hash = request.payment_hash;
    let session_key = request.session_key();
    let mut session = PaymentSession::new_session(&a.store, request, 12);
    session.set_inflight_status();
    let mut failed_shard = session.new_attempt(
        1,
        a.pubkey,
        c.pubkey,
        vec![PaymentHopData {
            amount: 500,
            ..Default::default()
        }],
    );
    failed_shard.tried_times = failed_shard.try_limit + 1;
    failed_shard.set_failed_status("previous hop failed", true);
    let mut retrying_shard = session.new_attempt(
        2,
        a.pubkey,
        c.pubkey,
        vec![
            PaymentHopData {
                amount: 500,
                next_hop: Some(d.pubkey),
                funding_tx_hash: ad_funding_tx,
                ..Default::default()
            },
            PaymentHopData {
                amount: 500,
                ..Default::default()
            },
        ],
    );
    retrying_shard.tried_times = 1;
    retrying_shard.set_failed_status("previous hop busy", true);
    assert_eq!(retrying_shard.status, AttemptStatus::Retrying);
    let tried_before = retrying_shard.tried_times;
    session.append_attempt(failed_shard.clone());
    session.append_attempt(retrying_shard.clone());
    a.store.insert_payment_session(session);
    a.store.insert_attempt(failed_shard);
    a.store.insert_attempt(retrying_shard.clone());

    // Stop peer B and restart A so `recover_persisted_payments` marks public local channel
    // A-B offline in `NetworkGraph` and enters boot mode.
    b.stop().await;
    a.restart().await;
    a.connect_to(&mut d).await;

    // Deliver `FiberActorEvent::RetrySendPayment(session_key, Some(retrying_shard.id))`
    // through `a.network_actor` (the exact event `ChannelReady(A-D)` emits). While A-B is
    // still offline during boot, it must skip offline public channel A-B and defer cleanly
    // without failing the session or consuming extra `tried_times`.
    a.network_actor
        .send_message(crate::fiber::NetworkActorMessage::new_event(
            FiberActorEvent::RetrySendPayment(session_key, Some(retrying_shard.id)),
        ))
        .expect("send RetrySendPayment");

    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    let deferred = a.store.get_payment_session(session_key).unwrap();
    assert_ne!(
        deferred.status,
        PaymentStatus::Failed,
        "deferring with offline public channel must not terminally fail the session"
    );
    assert_eq!(
        a.store
            .get_attempt(session_key, retrying_shard.id)
            .unwrap()
            .tried_times,
        tried_before,
        "deferring Retrying during boot must not consume extra retry budget"
    );
    assert_eq!(
        deferred.attempts_count(),
        2,
        "offline public channel must not be selected for a new attempt"
    );

    // Bring B back online and reconnect A <-> B <-> C; `OwnedChannelUpdateEvent::Up(A-B)`
    // clears `offline_owned_channels`, completes boot, and completes the payment.
    b.start().await;
    b.connect_to(&mut c).await;
    a.connect_to(&mut b).await;
    a.wait_until_success(payment_hash).await;

    a.stop().await;
    b.stop().await;
    c.stop().await;
    d.stop().await;
}

#[tokio::test]
async fn test_complete_closed_local_add_failed_mpp_shard_recovery_and_terminal_skip() {
    use fiber_types::{AddTlcCommand, PeeledPaymentOnionPacket};

    let (nodes, channels) =
        create_n_nodes_network(&[((0, 1), (100_000_000_000, MIN_RESERVED_CKB))], 2).await;
    let [mut a, mut b] = nodes.try_into().expect("two nodes");
    let channel_id = channels[0];
    let channel_outpoint = a.get_channel_outpoint(&channel_id).unwrap();
    let funding_tx_hash: Hash256 = channel_outpoint.tx_hash().into();

    let actor = PaymentActor::new(
        a.store.clone(),
        a.network_graph.clone(),
        FiberActorRef::from_network(&a.network_actor),
    );
    let (mailbox, mailbox_task) = Actor::spawn(None, RetryMailbox, ()).await.unwrap();

    // Case 1: Recoverable non-final MPP session with persisted AttemptStatus::Failed shard.
    let recoverable_hash = crate::gen_rand_sha256_hash();
    let request = SendPaymentDataBuilder::new(b.pubkey, 1_000, recoverable_hash)
        .max_fee_amount(Some(100))
        .allow_mpp(true)
        .max_parts(Some(2))
        .build()
        .unwrap();
    let session_key = request.session_key();
    let mut session = PaymentSession::new_session(&a.store, request, 12);
    session.set_inflight_status();
    let mut failed_attempt = session.new_attempt(
        1,
        a.pubkey,
        b.pubkey,
        vec![
            PaymentHopData {
                amount: 500,
                next_hop: Some(b.pubkey),
                funding_tx_hash,
                ..Default::default()
            },
            PaymentHopData {
                amount: 500,
                ..Default::default()
            },
        ],
    );
    let (peeled, _) = PeeledPaymentOnionPacket::create_with_session_key_fn(
        || Privkey::from(&[21; 32]),
        failed_attempt.route_hops.clone(),
        Some(failed_attempt.hash.as_ref().to_vec()),
        &secp256k1::Secp256k1::signing_only(),
    )
    .expect("valid onion packet");
    failed_attempt.session_key = [21; 32];
    failed_attempt.tried_times = failed_attempt.try_limit + 1;
    failed_attempt.set_failed_status("first hop failed before close", true);
    assert_eq!(failed_attempt.status, AttemptStatus::Failed);
    session.append_attempt(failed_attempt.clone());
    a.store.insert_payment_session(session);
    a.store.insert_attempt(failed_attempt.clone());

    let command = AddTlcCommand {
        amount: 500,
        payment_hash: recoverable_hash,
        expiry: 100,
        hash_algorithm: fiber_types::HashAlgorithm::Sha256,
        onion_packet: peeled.next,
        shared_secret: peeled.shared_secret,
        previous_tlc: None,
        attempt_id: Some(failed_attempt.id),
        upstream_tlc_key: None,
        is_trampoline_hop: false,
    };
    let mut state = PaymentActorState::new(PaymentActorArguments {
        session_key,
        init_command: PaymentActorMessage::TlcUpdated,
    });
    actor
        .complete_closed_local_add(
            mailbox.clone(),
            &mut state,
            channel_id,
            channel_outpoint.clone(),
            &command,
        )
        .await
        .expect("closed add for failed MPP shard should succeed");
    assert!(
        super::can_recover_failed_mpp_part(
            &a.store.get_payment_session(session_key).unwrap(),
            &a.store
        ),
        "recoverable failed MPP shard must be eligible for deferred recovery on PaymentTlcUpdated"
    );
    {
        let mut graph = a.network_graph.write().await;
        let ch = graph
            .channels
            .get_mut(&channel_outpoint)
            .expect("channel in graph");
        assert!(
            ch.update_of_node1.as_ref().is_none_or(|u| !u.enabled)
                && ch.update_of_node2.as_ref().is_none_or(|u| !u.enabled),
            "closed channel must be marked failed in NetworkGraph"
        );
        // Re-enable before Case 2 so we can assert Case 2 does not mark the channel failed.
        if let Some(u) = ch.update_of_node1.as_mut() {
            u.enabled = true;
        }
        if let Some(u) = ch.update_of_node2.as_mut() {
            u.enabled = true;
        }
    }

    // Case 2: Terminal/exhausted MPP session must skip the closed-channel graph-failure
    // recovery branch and leave the channel enabled.
    let exhausted_hash = crate::gen_rand_sha256_hash();
    let request = SendPaymentDataBuilder::new(b.pubkey, 1_000, exhausted_hash)
        .max_fee_amount(Some(100))
        .allow_mpp(true)
        .max_parts(Some(2))
        .build()
        .unwrap();
    let exhausted_key = request.session_key();
    let mut session = PaymentSession::new_session(&a.store, request, 1);
    session.set_failed_status("already terminal");
    let mut exhausted_attempt = session.new_attempt(
        1,
        a.pubkey,
        b.pubkey,
        vec![
            PaymentHopData {
                amount: 500,
                next_hop: Some(b.pubkey),
                funding_tx_hash,
                ..Default::default()
            },
            PaymentHopData {
                amount: 500,
                ..Default::default()
            },
        ],
    );
    let (peeled, _) = PeeledPaymentOnionPacket::create_with_session_key_fn(
        || Privkey::from(&[22; 32]),
        exhausted_attempt.route_hops.clone(),
        Some(exhausted_attempt.hash.as_ref().to_vec()),
        &secp256k1::Secp256k1::signing_only(),
    )
    .expect("valid onion packet");
    exhausted_attempt.session_key = [22; 32];
    exhausted_attempt.tried_times = 1;
    exhausted_attempt.set_failed_status("terminal failure", false);
    session.append_attempt(exhausted_attempt.clone());
    a.store.insert_payment_session(session);
    a.store.insert_attempt(exhausted_attempt.clone());

    let command = AddTlcCommand {
        amount: 500,
        payment_hash: exhausted_hash,
        expiry: 100,
        hash_algorithm: fiber_types::HashAlgorithm::Sha256,
        onion_packet: peeled.next,
        shared_secret: peeled.shared_secret,
        previous_tlc: None,
        attempt_id: Some(exhausted_attempt.id),
        upstream_tlc_key: None,
        is_trampoline_hop: false,
    };
    let mut exhausted_state = PaymentActorState::new(PaymentActorArguments {
        session_key: exhausted_key,
        init_command: PaymentActorMessage::TlcUpdated,
    });
    actor
        .complete_closed_local_add(
            mailbox.clone(),
            &mut exhausted_state,
            channel_id,
            channel_outpoint.clone(),
            &command,
        )
        .await
        .expect("closed add for terminal MPP shard should succeed");
    assert!(
        !super::can_recover_failed_mpp_part(
            &a.store.get_payment_session(exhausted_key).unwrap(),
            &a.store
        ),
        "terminal/exhausted MPP session must not be eligible for recovery"
    );
    {
        let graph = a.network_graph.read().await;
        let ch = graph
            .channels
            .get(&channel_outpoint)
            .expect("channel in graph");
        assert!(
            ch.update_of_node1.as_ref().is_some_and(|u| u.enabled)
                || ch.update_of_node2.as_ref().is_some_and(|u| u.enabled),
            "terminal/exhausted MPP session must skip closed-channel recovery branch"
        );
    }

    mailbox.stop(None);
    mailbox_task.await.unwrap();
    a.stop().await;
    b.stop().await;
}

#[tokio::test]
async fn test_new_channel_ready_recovers_persisted_failed_mpp_part() {
    use crate::invoice::{Currency, InvoiceBuilder};
    use crate::tests::test_utils::{establish_channel_between_nodes, ChannelParameters};

    let funding = (100_000_000_000, MIN_RESERVED_CKB);
    let (nodes, channels) =
        create_n_nodes_network(&[((0, 1), funding), ((1, 2), funding)], 3).await;
    let [mut a, mut b, mut c] = nodes.try_into().expect("three nodes");

    let preimage = crate::gen_rand_sha256_hash();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_preimage(preimage)
        .payee_pub_key(c.pubkey.into())
        .allow_mpp(true)
        .payment_secret(crate::gen_rand_sha256_hash())
        .build_with_sign(|hash| secp256k1::SECP256K1.sign_ecdsa_recoverable(hash, &c.private_key.0))
        .unwrap();
    c.insert_invoice(invoice.clone(), Some(preimage));

    let request = super::SendPaymentCommand {
        invoice: Some(invoice.to_string()),
        max_parts: Some(2),
        ..Default::default()
    }
    .build_send_payment_data(Currency::Fibd)
    .unwrap();
    let hash = request.payment_hash;
    let mut session = PaymentSession::new_session(&a.store, request, 6);
    let actor = PaymentActor::new(
        a.store.clone(),
        a.network_graph.clone(),
        FiberActorRef::from_network(&a.network_actor),
    );
    let state = routing_state(&session);
    let mut attempt = actor
        .build_payment_routes(&mut session, &state)
        .await
        .unwrap()
        .pop()
        .unwrap();
    session.append_attempt(attempt.clone());
    attempt.tried_times = attempt.try_limit + 1;
    attempt.set_failed_status("first hop failed before restart", true);
    session.set_inflight_status();
    a.store.insert_payment_session(session);
    a.store.insert_attempt(attempt);

    // Keep original first-hop B offline across A's restart, then open a brand-new channel A -> C.
    b.stop().await;
    a.restart().await;
    a.connect_to(&mut c).await;
    let (_, _new_tx) = establish_channel_between_nodes(
        &mut a,
        &mut c,
        ChannelParameters::new(funding.0, funding.1),
    )
    .await;

    let _ = channels;
    a.wait_until_success(hash).await;
    a.stop().await;
    c.stop().await;
}

#[tokio::test]
async fn test_closed_local_add_payment_tlc_updated_triggers_mpp_recovery() {
    use crate::fiber::{FiberActorCommand, NetworkActorMessage};
    use crate::invoice::{Currency, InvoiceBuilder};
    use fiber_types::{AddTlcCommand, ChannelState, CloseFlags, PeeledPaymentOnionPacket};

    // Network: A -- B (will be marked Closed), A -- C (healthy alternate route).
    let funding = (100_000_000_000, MIN_RESERVED_CKB);
    let (nodes, channels) =
        create_n_nodes_network(&[((0, 1), funding), ((0, 2), funding)], 3).await;
    let [mut a, mut b, mut c] = nodes.try_into().expect("three nodes");
    let closed_channel_id = channels[0];
    let closed_outpoint = a.get_channel_outpoint(&closed_channel_id).unwrap();
    let closed_funding_tx: Hash256 = closed_outpoint.tx_hash().into();

    let preimage = crate::gen_rand_sha256_hash();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1_000))
        .payment_preimage(preimage)
        .payee_pub_key(c.pubkey.into())
        .allow_mpp(true)
        .payment_secret(crate::gen_rand_sha256_hash())
        .build_with_sign(|hash| secp256k1::SECP256K1.sign_ecdsa_recoverable(hash, &c.private_key.0))
        .unwrap();
    c.insert_invoice(invoice.clone(), Some(preimage));

    let request = super::SendPaymentCommand {
        invoice: Some(invoice.to_string()),
        max_parts: Some(2),
        ..Default::default()
    }
    .build_send_payment_data(Currency::Fibd)
    .unwrap();
    let hash = request.payment_hash;
    let session_key = request.session_key();
    let mut session = PaymentSession::new_session(&a.store, request, 6);
    session.set_inflight_status();
    let mut failed_attempt = session.new_attempt(
        1,
        a.pubkey,
        c.pubkey,
        vec![
            PaymentHopData {
                amount: 1_000,
                next_hop: Some(b.pubkey),
                funding_tx_hash: closed_funding_tx,
                ..Default::default()
            },
            PaymentHopData {
                amount: 1_000,
                ..Default::default()
            },
        ],
    );
    let (peeled, _) = PeeledPaymentOnionPacket::create_with_session_key_fn(
        || Privkey::from(&[23; 32]),
        failed_attempt.route_hops.clone(),
        Some(failed_attempt.hash.as_ref().to_vec()),
        &secp256k1::Secp256k1::signing_only(),
    )
    .expect("valid onion packet");
    failed_attempt.session_key = [23; 32];
    failed_attempt.tried_times = failed_attempt.try_limit + 1;
    failed_attempt.set_failed_status("first hop failed before close", true);
    session.append_attempt(failed_attempt.clone());
    a.store.insert_payment_session(session);
    a.store.insert_attempt(failed_attempt.clone());

    let command = AddTlcCommand {
        amount: 1_000,
        payment_hash: hash,
        expiry: 100,
        hash_algorithm: fiber_types::HashAlgorithm::Sha256,
        onion_packet: peeled.next,
        shared_secret: peeled.shared_secret,
        previous_tlc: None,
        attempt_id: Some(failed_attempt.id),
        upstream_tlc_key: None,
        is_trampoline_hop: false,
    };

    // Mark channel A-B closed in store with the queued AddTlc so FiberActor accepts
    // CompleteClosedLocalAdd, just as a closed ChannelActor does before draining.
    let mut closed_state = a.get_channel_actor_state(closed_channel_id);
    closed_state.state = ChannelState::Closed(CloseFlags::COOPERATIVE);
    closed_state
        .retryable_tlc_operations
        .push_back(fiber_types::RetryableTlcOperation::AddTlc(command.clone()));
    a.store.insert_channel_actor_state(closed_state.clone());

    // CompleteClosedLocalAdd schedules replacement MPP routing through PaymentActor so A pays C.
    let reply = ractor::call!(a.network_actor, |reply| {
        NetworkActorMessage::new_command(FiberActorCommand::CompleteClosedLocalAdd {
            channel_id: closed_channel_id,
            command: Box::new(command),
            reply,
        })
    })
    .expect("RPC call to CompleteClosedLocalAdd");
    reply.expect("CompleteClosedLocalAdd should succeed");

    // Persist the drained queue before emitting PaymentTlcUpdated (mirroring ChannelActor).
    closed_state.retryable_tlc_operations.clear();
    a.store.insert_channel_actor_state(closed_state);

    a.network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::PaymentTlcUpdated(session_key),
        ))
        .expect("send PaymentTlcUpdated");

    a.wait_until_success(hash).await;
    a.stop().await;
    b.stop().await;
    c.stop().await;
}

/// Counts onion dispatches and drops their replies, so none is ever admitted.
struct CountDispatches(std::sync::Arc<std::sync::atomic::AtomicUsize>);

#[async_trait::async_trait]
impl Actor for CountDispatches {
    type Msg = crate::fiber::NetworkActorMessage;
    type State = ();
    type Arguments = ();

    async fn pre_start(&self, _: ActorRef<Self::Msg>, _: ()) -> Result<(), ActorProcessingErr> {
        Ok(())
    }

    async fn handle(
        &self,
        _: ActorRef<Self::Msg>,
        message: Self::Msg,
        _: &mut (),
    ) -> Result<(), ActorProcessingErr> {
        if format!("{message:?}").contains("SendPaymentOnionPacket") {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(())
    }
}

/// Deliver a due retry to a payment created 10 seconds ago with the given timeout.
/// Returns the number of dispatches and the resulting persisted session.
async fn deliver_due_retry(
    timeout: Option<u64>,
    add_result_pending: bool,
) -> (usize, fiber_types::PaymentSession) {
    use crate::fiber::PaymentStatus;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    let (a, b, _) = create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    let hash = a
        .send_payment_keysend(&b, 1000, false)
        .await
        .unwrap()
        .payment_hash;
    a.wait_until_payment_finished(hash).await;
    a.wait_until_no_inflight_payments().await;
    let mut attempt = a.store.get_attempts(hash).pop().unwrap();
    attempt.status = AttemptStatus::Retrying;
    attempt.preimage = None;
    attempt.last_error = None;
    let attempt_id = attempt.id;
    let mut queued = attempt.clone();
    queued.id = attempt_id + 1;
    queued.status = AttemptStatus::Created;
    a.store.insert_attempt(attempt);
    let mut session = a.store.get_payment_session(hash).unwrap();
    session.status = PaymentStatus::Created;
    session.request.timeout = timeout;
    if add_result_pending {
        // Another part of the same payment is still queued in its channel's mailbox.
        session.request.keysend = false;
        session.request.allow_mpp = true;
        session.request.amount *= 2;
        a.store.insert_attempt(queued.clone());
    }
    session.created_at = crate::now_timestamp_as_millis_u64() - 10_000;
    a.store.insert_payment_session(session);

    let dispatches = Arc::new(AtomicUsize::new(0));
    let (network, network_task) = Actor::spawn(None, CountDispatches(dispatches.clone()), ())
        .await
        .unwrap();
    let actor = PaymentActor::new(
        a.store.clone(),
        a.network_graph.clone(),
        FiberActorRef::from_network(&network),
    );
    let mut state = PaymentActorState::new(PaymentActorArguments {
        session_key: hash.into(),
        init_command: PaymentActorMessage::TlcUpdated,
    });
    if add_result_pending {
        state.pending_add_results.insert(queued.id);
    }
    let (myself, task) = Actor::spawn(None, RetryMailbox, ()).await.unwrap();
    actor
        .handle_command(
            myself.clone(),
            &mut state,
            PaymentActorMessage::RetrySendPayment(Some(attempt_id)),
        )
        .await
        .unwrap();
    myself.stop(None);
    task.await.unwrap();
    network.stop(None);
    network_task.await.unwrap();
    (
        dispatches.load(Ordering::SeqCst),
        a.store.get_payment_session(hash).unwrap(),
    )
}

#[tokio::test]
async fn test_retry_due_after_timeout_is_not_dispatched() {
    use crate::fiber::PaymentStatus;

    let (dispatches, session) = deliver_due_retry(Some(5), false).await;
    assert_eq!(dispatches, 0, "a retry was sent after the deadline");
    assert_eq!(session.status, PaymentStatus::Failed);
    assert_eq!(
        session.last_error,
        Some(super::payment_timed_out().to_string())
    );
}

#[tokio::test]
async fn test_retry_is_dispatched_without_timeout_or_before_it() {
    for timeout in [None, Some(3600), Some(u64::MAX)] {
        let (dispatches, session) = deliver_due_retry(timeout, false).await;
        assert_eq!(dispatches, 1, "timeout {timeout:?} must not block a retry");
        assert!(!session.status.is_final());
    }
}

#[tokio::test]
async fn test_timeout_does_not_report_failure_while_an_add_is_queued() {
    let (dispatches, session) = deliver_due_retry(Some(5), true).await;
    assert_eq!(dispatches, 0, "a retry was sent after the deadline");
    assert!(
        !session.status.is_final(),
        "a queued Add can still be sent, so the payment is not over"
    );
}

#[tokio::test]
async fn test_timeout_keeps_issued_tlc_inflight_until_it_settles() {
    use super::SendPaymentCommand;
    use crate::{
        fiber::PaymentStatus, gen_rand_sha256_hash, tests::test_utils::wait_until_timeout,
    };

    let (a, b, _) = create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    let preimage = gen_rand_sha256_hash();
    let invoice = b.build_basic_invoice(1000, preimage);
    let hash = *invoice.payment_hash();
    b.insert_invoice(invoice.clone(), None);
    a.send_payment(SendPaymentCommand {
        invoice: Some(invoice.to_string()),
        timeout: Some(20),
        ..Default::default()
    })
    .await
    .unwrap();
    a.wait_until_inflight(hash).await;
    assert_eq!(
        a.store.get_payment_session(hash).unwrap().status,
        PaymentStatus::Inflight
    );

    // Only the deadline timer can record this: no channel event is due, and the
    // periodic status check first runs after 60 seconds.
    wait_until_timeout(45_000, || {
        a.store.get_persisted_payment_status(hash) == Some(PaymentStatus::Failed)
    })
    .await;
    let session = a.store.get_payment_session(hash).unwrap();
    assert_eq!(
        session.last_error,
        Some(super::payment_timed_out().to_string())
    );
    assert_eq!(
        session.effective_status(&a.store),
        PaymentStatus::Inflight,
        "callers must not be told to pay again while the TLC can still settle"
    );

    b.settle_invoice(&hash, preimage).await.unwrap();
    a.wait_until_success(hash).await;
}

#[tokio::test]
async fn test_timeout_survives_payer_restart() {
    use super::SendPaymentCommand;
    use crate::{
        fiber::PaymentStatus, gen_rand_sha256_hash, tests::test_utils::wait_until_timeout,
    };

    let (mut a, b, _) =
        create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    let invoice = b.build_basic_invoice(1000, gen_rand_sha256_hash());
    let hash = *invoice.payment_hash();
    b.insert_invoice(invoice.clone(), None);
    a.send_payment(SendPaymentCommand {
        invoice: Some(invoice.to_string()),
        timeout: Some(25),
        ..Default::default()
    })
    .await
    .unwrap();
    a.wait_until_inflight(hash).await;
    let deadline = a.store.get_payment_session(hash).unwrap().deadline();

    a.restart().await;
    let recovered = a.store.get_payment_session(hash).unwrap();
    assert_eq!(recovered.deadline(), deadline);
    assert_eq!(recovered.status, PaymentStatus::Inflight);
    wait_until_timeout(50_000, || {
        a.store.get_persisted_payment_status(hash) == Some(PaymentStatus::Failed)
    })
    .await;
    assert_eq!(
        a.store
            .get_payment_session(hash)
            .unwrap()
            .effective_status(&a.store),
        PaymentStatus::Inflight
    );
}

#[tokio::test]
async fn test_timed_out_payment_can_be_sent_again() {
    use super::SendPaymentCommand;
    use crate::fiber::PaymentStatus;

    let (a, b, _) = create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    let (invoice, _) = b.gen_basic_invoice(1000);
    let hash = *invoice.payment_hash();
    let command = |timeout| SendPaymentCommand {
        invoice: Some(invoice.to_string()),
        timeout: Some(timeout),
        ..Default::default()
    };
    let error = a.send_payment(command(0)).await.unwrap_err();
    assert_eq!(error, super::payment_timed_out().to_string());
    assert!(a.store.get_attempts(hash).is_empty());
    assert_eq!(
        a.store.get_persisted_payment_status(hash),
        Some(PaymentStatus::Failed)
    );

    // The new session gets its own deadline, including one that never arrives.
    a.send_payment(command(u64::MAX)).await.unwrap();
    a.wait_until_success(hash).await;
}

/// A route search can outlive the deadline, after every earlier check has passed.
#[tokio::test]
async fn test_attempt_built_before_timeout_is_not_dispatched_after_it() {
    use crate::fiber::PaymentStatus;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    let (a, b, _) = create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    let hash = a
        .send_payment_keysend(&b, 1000, false)
        .await
        .unwrap()
        .payment_hash;
    a.wait_until_payment_finished(hash).await;
    a.wait_until_no_inflight_payments().await;
    let mut attempt = a.store.get_attempts(hash).pop().unwrap();
    attempt.status = AttemptStatus::Created;
    attempt.preimage = None;
    a.store.insert_attempt(attempt.clone());
    let mut session = a.store.get_payment_session(hash).unwrap();
    session.status = PaymentStatus::Created;
    session.request.timeout = Some(5);
    session.created_at = crate::now_timestamp_as_millis_u64() - 10_000;
    a.store.insert_payment_session(session.clone());

    let dispatches = Arc::new(AtomicUsize::new(0));
    let (network, network_task) = Actor::spawn(None, CountDispatches(dispatches.clone()), ())
        .await
        .unwrap();
    let actor = PaymentActor::new(
        a.store.clone(),
        a.network_graph.clone(),
        FiberActorRef::from_network(&network),
    );
    let mut state = PaymentActorState::new(PaymentActorArguments {
        session_key: hash.into(),
        init_command: PaymentActorMessage::TlcUpdated,
    });
    let (myself, task) = Actor::spawn(None, RetryMailbox, ()).await.unwrap();
    let result = actor
        .send_attempt(myself.clone(), &mut state, &mut session, &mut attempt)
        .await;
    myself.stop(None);
    task.await.unwrap();
    network.stop(None);
    network_task.await.unwrap();

    assert!(result.is_err());
    assert_eq!(dispatches.load(Ordering::SeqCst), 0);
    assert!(state.pending_add_results.is_empty());
    assert_eq!(
        a.store.get_attempt(hash, attempt.id).unwrap().status,
        AttemptStatus::Failed
    );
    // Only the attempt failed. The payment follows once no Add is queued.
    let status = || a.store.get_payment_session(hash).unwrap().status;
    assert_eq!(status(), PaymentStatus::Created);
    state.pending_add_results.insert(attempt.id + 1);
    actor.advance_payment_result(&state);
    assert_eq!(status(), PaymentStatus::Created);
    state.pending_add_results.clear();
    actor.advance_payment_result(&state);
    assert_eq!(status(), PaymentStatus::Failed);
    assert_eq!(
        a.store.get_payment_session(hash).unwrap().last_error,
        Some(super::payment_timed_out().to_string())
    );
}

/// A resent payment must start even though its old session expired without any attempt,
/// as after a crash before the first one was stored.
#[tokio::test]
async fn test_expired_session_without_attempts_can_be_sent_again() {
    use super::SendPaymentCommand;

    let (a, b, _) = create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    for _ in 0..3 {
        let (invoice, _) = b.gen_basic_invoice(1000);
        let hash = *invoice.payment_hash();
        let request = SendPaymentDataBuilder::new(b.pubkey, 1000, hash)
            .timeout(Some(5))
            .max_fee_amount(Some(100))
            .build()
            .unwrap();
        let mut expired = PaymentSession::new_session(&a.store, request, 5);
        expired.created_at = crate::now_timestamp_as_millis_u64() - 10_000;
        a.store.insert_payment_session(expired);

        a.send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            ..Default::default()
        })
        .await
        .expect("the expired session must not block or drop the new payment");
        a.wait_until_success(hash).await;
    }
}

/// Let the deadline pass during a route search while another part's Add is queued.
async fn cross_deadline_during_route_search(retry_failed_part: bool) {
    use std::{
        future::{poll_fn, Future},
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        task::Poll,
    };

    let (a, b, _) = create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    let hash = a
        .send_payment_keysend(&b, 1000, false)
        .await
        .unwrap()
        .payment_hash;
    a.wait_until_payment_finished(hash).await;
    a.wait_until_no_inflight_payments().await;
    let mut queued = a.store.get_attempts(hash).pop().unwrap();
    queued.status = AttemptStatus::Created;
    queued.preimage = None;
    a.store.insert_attempt(queued.clone());
    let mut session = a.store.get_payment_session(hash).unwrap();
    session.status = PaymentStatus::Created;
    session.request.keysend = false;
    session.request.allow_mpp = true;
    session.request.max_parts = Some(4);
    session.try_limit = 100;
    let retry_id = if retry_failed_part {
        let mut retrying = queued.clone();
        retrying.id += 1;
        retrying.status = AttemptStatus::Retrying;
        retrying.last_error = Some("temporary failure".to_owned());
        a.store.insert_attempt(retrying.clone());
        session.request.amount = 2000;
        Some(retrying.id)
    } else {
        // More than the channel holds, so planning the remaining parts fails.
        session.request.amount = 1_000_000_000_000;
        None
    };
    session.request.timeout = Some(10);
    session.created_at = crate::now_timestamp_as_millis_u64() - 5_000;
    a.store.insert_payment_session(session.clone());
    let attempts_before = a.store.get_attempts(hash).len();

    let dispatches = Arc::new(AtomicUsize::new(0));
    let (network, network_task) = Actor::spawn(None, CountDispatches(dispatches.clone()), ())
        .await
        .unwrap();
    let actor = PaymentActor::new(
        a.store.clone(),
        a.network_graph.clone(),
        FiberActorRef::from_network(&network),
    );
    let mut state = PaymentActorState::new(PaymentActorArguments {
        session_key: hash.into(),
        init_command: PaymentActorMessage::TlcUpdated,
    });
    state.pending_add_results.insert(queued.id);
    let (myself, task) = Actor::spawn(None, RetryMailbox, ()).await.unwrap();

    // The graph lock is fair: the actor refreshes the graph and passes its deadline check,
    // then its route search waits here until the deadline is over.
    let held = a.network_graph.write().await;
    let retry = actor.handle_command(
        myself.clone(),
        &mut state,
        PaymentActorMessage::RetrySendPayment(retry_id),
    );
    let block_search = async {
        let mut next = Box::pin(a.network_graph.write());
        poll_fn(|cx| {
            assert!(next.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        drop(held);
        let blocked = next.await;
        assert!(!session.is_timed_out(), "the search must start in time");
        while !session.is_timed_out() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        drop(blocked);
    };
    let (result, ()) = tokio::join!(retry, block_search);
    result.unwrap();

    assert_eq!(dispatches.load(Ordering::SeqCst), 0);
    assert_eq!(
        a.store.get_attempts(hash).len(),
        attempts_before,
        "no replacement part may be planned after the deadline"
    );
    let stored = a.store.get_payment_session(hash).unwrap();
    assert_ne!(
        stored.effective_status(&a.store),
        PaymentStatus::Failed,
        "the queued Add can still be sent, so the payment is not over"
    );

    // Once that Add has its result, the timeout decides.
    state.pending_add_results.clear();
    actor
        .handle_command(myself.clone(), &mut state, PaymentActorMessage::TlcUpdated)
        .await
        .unwrap();
    let stored = a.store.get_payment_session(hash).unwrap();
    assert_eq!(stored.status, PaymentStatus::Failed);
    assert_eq!(
        stored.last_error,
        Some(super::payment_timed_out().to_string())
    );
    myself.stop(None);
    task.await.unwrap();
    network.stop(None);
    network_task.await.unwrap();
}

#[tokio::test]
async fn test_mpp_retry_crossing_timeout_keeps_queued_part_pending() {
    cross_deadline_during_route_search(true).await;
}

#[tokio::test]
async fn test_mpp_planning_crossing_timeout_keeps_queued_part_pending() {
    cross_deadline_during_route_search(false).await;
}

/// Nothing else would wake an idle payment at its deadline, so its actor must stay.
#[tokio::test]
async fn test_status_check_keeps_idle_payment_until_timeout() {
    let mut node = NetworkNode::new_with_node_name("idle-payment-timeout").await;
    let actor = PaymentActor::new(
        node.store.clone(),
        node.network_graph.clone(),
        FiberActorRef::from_network(&node.network_actor),
    );
    for (timeout, keeps_running) in [(Some(3600), true), (None, false)] {
        let target = Privkey::from(&[14; 32]).pubkey();
        let request = SendPaymentDataBuilder::new(target, 1000, crate::gen_rand_sha256_hash())
            .timeout(timeout)
            .max_fee_amount(Some(100))
            .build()
            .unwrap();
        let session_key = request.session_key();
        let session = PaymentSession::new_session(&node.store, request, 5);
        node.store.insert_payment_session(session);
        let mut state = PaymentActorState::new(PaymentActorArguments {
            session_key,
            init_command: PaymentActorMessage::TlcUpdated,
        });
        let (mailbox, mut task) = Actor::spawn(None, RetryMailbox, ()).await.unwrap();
        actor
            .handle_command(
                mailbox.clone(),
                &mut state,
                PaymentActorMessage::CheckPaymentStatus,
            )
            .await
            .unwrap();
        let stopped = tokio::time::timeout(std::time::Duration::from_secs(1), &mut task)
            .await
            .is_ok();
        assert_eq!(!stopped, keeps_running, "timeout {timeout:?}");
        if !stopped {
            mailbox.stop(None);
            task.await.unwrap();
        }
    }
    node.stop().await;
}

/// Reports the first message it receives.
#[cfg(not(target_arch = "wasm32"))]
struct FirstMessage;

#[cfg(not(target_arch = "wasm32"))]
#[async_trait::async_trait]
impl Actor for FirstMessage {
    type Msg = PaymentActorMessage;
    type State = Option<tokio::sync::oneshot::Sender<String>>;
    type Arguments = tokio::sync::oneshot::Sender<String>;

    async fn pre_start(
        &self,
        _: ActorRef<Self::Msg>,
        first: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        Ok(Some(first))
    }

    async fn handle(
        &self,
        _: ActorRef<Self::Msg>,
        message: Self::Msg,
        first: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        if let Some(first) = first.take() {
            let _ = first.send(message.as_ref().to_owned());
        }
        Ok(())
    }
}

/// The timer of an expired session is due at once. If it were handled first, the actor
/// would stop and drop the command it was started for.
#[cfg(not(target_arch = "wasm32"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_start_command_is_queued_before_an_expired_deadline() {
    let mut node = NetworkNode::new_with_node_name("expired-start-order").await;
    let target = Privkey::from(&[15; 32]).pubkey();
    let request = SendPaymentDataBuilder::new(target, 1000, crate::gen_rand_sha256_hash())
        .timeout(Some(5))
        .max_fee_amount(Some(100))
        .build()
        .unwrap();
    let session_key = request.session_key();
    let mut session = PaymentSession::new_session(&node.store, request, 5);
    session.created_at = crate::now_timestamp_as_millis_u64() - 10_000;
    node.store.insert_payment_session(session.clone());
    // Startup looks up the channel of every attempt before it queues the command.
    // Many attempts give a timer armed too early ample time to fire first.
    for id in 1..=500 {
        let hop = PaymentHopData {
            amount: 1,
            next_hop: Some(target),
            funding_tx_hash: crate::gen_rand_sha256_hash(),
            ..Default::default()
        };
        let attempt = session.new_attempt(id, node.pubkey, target, vec![hop.clone(), hop]);
        node.store.insert_attempt(attempt);
    }

    let actor = PaymentActor::new(
        node.store.clone(),
        node.network_graph.clone(),
        FiberActorRef::from_network(&node.network_actor),
    );
    let mut state = PaymentActorState::new(PaymentActorArguments {
        session_key,
        init_command: PaymentActorMessage::RetrySendPayment(None),
    });
    let (send, first) = tokio::sync::oneshot::channel();
    let (mailbox, task) = Actor::spawn(None, FirstMessage, send).await.unwrap();
    actor.post_start(mailbox.clone(), &mut state).await.unwrap();
    assert_eq!(first.await.unwrap(), "RetrySendPayment");
    mailbox.stop(None);
    task.await.unwrap();
    node.stop().await;
}

async fn assert_startup_replay_v2_remove_effect_recovers_mpp_after_delayed_reconnect(
    persist_attempt_failed: bool,
) {
    use crate::invoice::{Currency, InvoiceBuilder};
    use fiber_types::{
        AddTlcCommand, AppliedFlags, OutboundTlcStatus, PeeledPaymentOnionPacket, TlcStatus,
    };

    // Network: A -- B -- C (failed route, B goes offline), A -- C (healthy alternate route).
    let funding = (100_000_000_000, MIN_RESERVED_CKB);
    let (nodes, channels) = create_n_nodes_network(
        &[((0, 1), funding), ((1, 2), funding), ((0, 2), funding)],
        3,
    )
    .await;
    let [mut a, mut b, mut c] = nodes.try_into().expect("three nodes");
    let ab_channel_id = channels[0];
    let bc_channel_id = channels[1];
    let ab_outpoint = a.get_channel_outpoint(&ab_channel_id).unwrap();
    let bc_outpoint = b.get_channel_outpoint(&bc_channel_id).unwrap();
    let ab_funding_tx: Hash256 = ab_outpoint.tx_hash().into();
    let bc_funding_tx: Hash256 = bc_outpoint.tx_hash().into();

    let preimage = crate::gen_rand_sha256_hash();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1_000))
        .payment_preimage(preimage)
        .payee_pub_key(c.pubkey.into())
        .allow_mpp(true)
        .payment_secret(crate::gen_rand_sha256_hash())
        .build_with_sign(|hash| secp256k1::SECP256K1.sign_ecdsa_recoverable(hash, &c.private_key.0))
        .unwrap();
    c.insert_invoice(invoice.clone(), Some(preimage));

    let request = super::SendPaymentCommand {
        invoice: Some(invoice.to_string()),
        max_parts: Some(2),
        ..Default::default()
    }
    .build_send_payment_data(Currency::Fibd)
    .unwrap();
    let hash = request.payment_hash;
    let session_key = request.session_key();
    let mut session = PaymentSession::new_session(&a.store, request, 6);
    session.set_inflight_status();
    let mut attempt = session.new_attempt(
        1,
        a.pubkey,
        c.pubkey,
        vec![
            PaymentHopData {
                amount: 1_000,
                next_hop: Some(b.pubkey),
                funding_tx_hash: ab_funding_tx,
                ..Default::default()
            },
            PaymentHopData {
                amount: 1_000,
                next_hop: Some(c.pubkey),
                funding_tx_hash: bc_funding_tx,
                ..Default::default()
            },
            PaymentHopData {
                amount: 1_000,
                ..Default::default()
            },
        ],
    );
    let secp = secp256k1::Secp256k1::new();
    let (peeled, chosen_session_key) = PeeledPaymentOnionPacket::create_with_session_key_fn(
        || Privkey::from(&[24; 32]),
        attempt.route_hops.clone(),
        Some(attempt.hash.as_ref().to_vec()),
        &secp,
    )
    .expect("valid onion packet");
    attempt
        .session_key
        .copy_from_slice(chosen_session_key.as_ref());
    attempt.tried_times = attempt.try_limit + 1;
    if persist_attempt_failed {
        attempt.set_failed_status("TemporaryChannelFailure", true);
    } else {
        attempt.status = AttemptStatus::Inflight;
    }
    session.append_attempt(attempt.clone());
    a.store.insert_payment_session(session);
    a.store.insert_attempt(attempt.clone());

    let b_peeled = peeled
        .next
        .clone()
        .unwrap()
        .peel(&b.private_key, Some(attempt.hash.as_ref()), &secp)
        .expect("B peels onion");
    let temp_err = TlcErr::new_channel_fail(
        TlcErrorCode::TemporaryChannelFailure,
        b.pubkey,
        bc_outpoint,
        None,
    );
    let err_packet = TlcErrPacket::new(temp_err, &b_peeled.shared_secret);

    let command = AddTlcCommand {
        amount: 1_000,
        payment_hash: hash,
        expiry: 100,
        hash_algorithm: fiber_types::HashAlgorithm::Sha256,
        onion_packet: peeled.next,
        shared_secret: peeled.shared_secret,
        previous_tlc: None,
        attempt_id: Some(attempt.id),
        upstream_tlc_key: None,
        is_trampoline_hop: false,
    };
    let mut ab_state = a.get_channel_actor_state(ab_channel_id);
    let tlc = fiber_types::TlcInfo {
        status: TlcStatus::Outbound(OutboundTlcStatus::RemoveAckConfirmed),
        tlc_id: fiber_types::TLCId::Offered(0),
        upstream_tlc_key: command.upstream_tlc_key,
        attempt_id: command.attempt_id,
        amount: command.amount,
        payment_hash: command.payment_hash,
        expiry: command.expiry,
        hash_algorithm: command.hash_algorithm,
        created_at: ab_state.get_current_commitment_numbers(),
        removed_reason: Some(RemoveTlcReason::RemoveTlcFail(err_packet)),
        onion_packet: command.onion_packet,
        shared_secret: command.shared_secret,
        is_trampoline_hop: command.is_trampoline_hop,
        forwarding_tlc: None,
        removed_confirmed_at: None,
        applied_flags: AppliedFlags::ADD | AppliedFlags::REMOVE,
        total_amount: None,
        payment_secret: None,
    };
    ab_state
        .session
        .remove_effects
        .push((tlc, Some(attempt.tried_times)));
    a.store.insert_channel_actor_state(ab_state);

    // Stop B and restart A; healthy peer C reconnects 200ms later (well after the 20ms
    // ScheduledRetry would have fired and killed the session without boot_ready).
    b.stop().await;
    a.restart().await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_ne!(
        a.store.get_payment_session(session_key).unwrap().status,
        PaymentStatus::Failed,
        "startup RelayV2RemoveEffect replay must not fail MPP session before peers reconnect"
    );
    a.connect_to(&mut c).await;
    a.wait_until_success(hash).await;
    a.stop().await;
    c.stop().await;
}

#[tokio::test]
async fn test_startup_replay_v2_remove_effect_failed_attempt_recovers_mpp_after_delayed_reconnect()
{
    assert_startup_replay_v2_remove_effect_recovers_mpp_after_delayed_reconnect(true).await;
}

#[tokio::test]
async fn test_startup_replay_v2_remove_effect_inflight_attempt_recovers_mpp_after_delayed_reconnect(
) {
    assert_startup_replay_v2_remove_effect_recovers_mpp_after_delayed_reconnect(false).await;
}

#[tokio::test]
async fn test_boot_deferred_payment_guards_check_payment_status() {
    let mut node = NetworkNode::new_with_node_name("boot-defer-check-status").await;
    let target = Privkey::from(&[21; 32]).pubkey();
    let hash = crate::gen_rand_sha256_hash();
    let request = SendPaymentDataBuilder::new(target, 1_000, hash)
        .max_fee_amount(Some(100))
        .build()
        .unwrap();
    let session_key = request.session_key();
    let mut session = PaymentSession::new_session(&node.store, request, 6);
    session.set_inflight_status();
    node.store.insert_payment_session(session);

    let pending_outpoint = OutPoint::new(crate::gen_rand_sha256_hash().into(), 0);
    assert!(node
        .network_graph
        .write()
        .await
        .begin_boot(std::collections::HashSet::from([pending_outpoint])));

    let actor = PaymentActor::new(
        node.store.clone(),
        node.network_graph.clone(),
        FiberActorRef::from_network(&node.network_actor),
    );
    let (mailbox, mailbox_task) = Actor::spawn(None, RetryMailbox, ()).await.unwrap();
    let mut state = PaymentActorState::new(PaymentActorArguments {
        session_key,
        init_command: PaymentActorMessage::TlcUpdated,
    });

    actor
        .resume_payment_session(mailbox.clone(), &mut state, None)
        .await
        .expect("retry path during boot should defer instead of failing");
    assert!(state.boot_deferred_attempts.contains(&None));
    assert_eq!(state.pending_resplit_retries, 0);

    actor.handle_check_payment_status(mailbox.clone(), &mut state);
    tokio::task::yield_now().await;
    assert_eq!(
        mailbox.get_status(),
        ractor::ActorStatus::Running,
        "periodic status check must not evict a boot-deferred PaymentActor before wakeup"
    );

    mailbox.stop(None);
    mailbox_task.await.unwrap();
    node.stop().await;
}

#[tokio::test]
async fn test_send_payment_fails_fast_during_boot_when_no_route() {
    let mut node = NetworkNode::new_with_node_name("boot-send-payment-fail-fast").await;
    let target = Privkey::from(&[22; 32]).pubkey();
    let hash = crate::gen_rand_sha256_hash();
    let request = SendPaymentDataBuilder::new(target, 1_000, hash)
        .max_fee_amount(Some(100))
        .build()
        .unwrap();
    let session_key = request.session_key();
    let pending_outpoint = OutPoint::new(crate::gen_rand_sha256_hash().into(), 0);
    assert!(node
        .network_graph
        .write()
        .await
        .begin_boot(std::collections::HashSet::from([pending_outpoint])));

    let actor = PaymentActor::new(
        node.store.clone(),
        node.network_graph.clone(),
        FiberActorRef::from_network(&node.network_actor),
    );
    let (mailbox, mailbox_task) = Actor::spawn(None, RetryMailbox, ()).await.unwrap();
    let mut state = PaymentActorState::new(PaymentActorArguments {
        session_key,
        init_command: PaymentActorMessage::TlcUpdated,
    });

    let err = actor
        .send_payment_with_payment_data(mailbox.clone(), &mut state, request)
        .await
        .expect_err("fresh send_payment RPC must fail fast during boot when no route exists");
    assert!(
        state.boot_deferred_attempts.is_empty(),
        "fresh send_payment RPC must not defer into boot_deferred_attempts: {err:?}"
    );
    assert_eq!(
        node.store.get_payment_session(session_key).unwrap().status,
        PaymentStatus::Failed
    );

    mailbox.stop(None);
    mailbox_task.await.unwrap();
    node.stop().await;
}

#[tokio::test]
async fn test_fresh_send_payment_scheduled_retry_does_not_defer_during_boot() {
    let mut node = NetworkNode::new_with_node_name("boot-fresh-retry-no-defer").await;
    let target = Privkey::from(&[23; 32]).pubkey();
    let hash = crate::gen_rand_sha256_hash();
    let request = SendPaymentDataBuilder::new(target, 1_000, hash)
        .max_fee_amount(Some(100))
        .build()
        .unwrap();
    let session_key = request.session_key();
    let mut session = PaymentSession::new_session(&node.store, request.clone(), 6);
    session.set_inflight_status();
    let channel_outpoint = OutPoint::new(crate::gen_rand_sha256_hash().into(), 0);
    let funding_tx_hash: Hash256 = channel_outpoint.tx_hash().into();
    let mut attempt = session.new_attempt(
        1,
        node.pubkey,
        target,
        vec![
            PaymentHopData {
                amount: 1_000,
                next_hop: Some(target),
                funding_tx_hash,
                ..Default::default()
            },
            PaymentHopData {
                amount: 1_000,
                ..Default::default()
            },
        ],
    );
    attempt.status = AttemptStatus::Retrying;
    attempt.last_error = Some("temporary channel failure".to_string());
    session.append_attempt(attempt.clone());
    node.store.insert_payment_session(session);
    node.store.insert_attempt(attempt.clone());

    let pending_outpoint = OutPoint::new(crate::gen_rand_sha256_hash().into(), 0);
    assert!(node
        .network_graph
        .write()
        .await
        .begin_boot(std::collections::HashSet::from([pending_outpoint])));

    let actor = PaymentActor::new(
        node.store.clone(),
        node.network_graph.clone(),
        FiberActorRef::from_network(&node.network_actor),
    );
    let (mailbox, mailbox_task) = Actor::spawn(None, RetryMailbox, ()).await.unwrap();
    let (reply_tx, _reply_rx) = ractor::concurrency::oneshot();
    let mut state = PaymentActorState::new(PaymentActorArguments {
        session_key,
        init_command: PaymentActorMessage::SendPayment(request, reply_tx.into()),
    });
    assert!(
        !state.allow_boot_defer,
        "PaymentActor spawned for fresh SendPayment must disable boot deferral"
    );

    let err = actor
        .resume_payment_session(mailbox.clone(), &mut state, Some(attempt.id))
        .await
        .expect_err("fresh SendPayment retry must fail fast instead of deferring during boot");
    assert!(
        state.boot_deferred_attempts.is_empty(),
        "fresh SendPayment retry must not defer into boot_deferred_attempts: {err:?}"
    );
    assert_eq!(
        node.store
            .get_attempt(session_key, attempt.id)
            .unwrap()
            .status,
        AttemptStatus::Failed
    );

    mailbox.stop(None);
    mailbox_task.await.unwrap();
    node.stop().await;
}

#[tokio::test]
async fn test_trampoline_recovery_does_not_defer_when_expiry_within_boot_timeout() {
    let mut node = NetworkNode::new_with_node_name("boot-trampoline-tight-expiry").await;
    let target = Privkey::from(&[24; 32]).pubkey();
    let hash = crate::gen_rand_sha256_hash();
    let mut request = SendPaymentDataBuilder::new(target, 1_000, hash)
        .max_fee_amount(Some(100))
        .build()
        .unwrap();
    // Leave less than BOOT_READY_TIMEOUT of headroom above final_tlc_expiry_delta.
    let tight_max_expiry = crate::now_timestamp_as_millis_u64()
        .saturating_add(request.final_tlc_expiry_delta)
        .saturating_add(1_000);
    request.trampoline_context = Some(fiber_types::TrampolineContext {
        max_outgoing_tlc_expiry: Some(tight_max_expiry),
        ..Default::default()
    });
    let session_key = request.session_key();
    let mut session = PaymentSession::new_session(&node.store, request, 6);
    session.set_inflight_status();
    node.store.insert_payment_session(session);

    let pending_outpoint = OutPoint::new(crate::gen_rand_sha256_hash().into(), 0);
    assert!(node
        .network_graph
        .write()
        .await
        .begin_boot(std::collections::HashSet::from([pending_outpoint])));

    let actor = PaymentActor::new(
        node.store.clone(),
        node.network_graph.clone(),
        FiberActorRef::from_network(&node.network_actor),
    );
    let (mailbox, mailbox_task) = Actor::spawn(None, RetryMailbox, ()).await.unwrap();
    let mut state = PaymentActorState::new(PaymentActorArguments {
        session_key,
        init_command: PaymentActorMessage::TlcUpdated,
    });

    let err = actor
        .resume_payment_session(mailbox.clone(), &mut state, None)
        .await
        .expect_err(
            "trampoline recovery with tight expiry must not defer past max_outgoing_tlc_expiry",
        );
    assert!(
        state.boot_deferred_attempts.is_empty(),
        "tight-expiry trampoline forward must not defer: {err:?}"
    );
    assert_eq!(
        node.store.get_payment_session(session_key).unwrap().status,
        PaymentStatus::Failed
    );

    mailbox.stop(None);
    mailbox_task.await.unwrap();
    node.stop().await;
}

#[tokio::test]
async fn test_mpp_retry_at_budget_limit_defers_intact_during_boot() {
    let mut node = NetworkNode::new_with_node_name("boot-mpp-budget-limit").await;
    let target = Privkey::from(&[25; 32]).pubkey();
    let hash = crate::gen_rand_sha256_hash();
    let request = SendPaymentDataBuilder::new(target, 1_000, hash)
        .max_fee_amount(Some(100))
        .allow_mpp(true)
        .max_parts(Some(2))
        .build()
        .unwrap();
    let session_key = request.session_key();
    // Session budget is already at try_limit (retry_times() == 3 == try_limit).
    let mut session = PaymentSession::new_session(&node.store, request, 3);
    session.set_inflight_status();
    let channel_outpoint = OutPoint::new(crate::gen_rand_sha256_hash().into(), 0);
    let funding_tx_hash: Hash256 = channel_outpoint.tx_hash().into();
    let mut attempt = session.new_attempt(
        1,
        node.pubkey,
        target,
        vec![
            PaymentHopData {
                amount: 1_000,
                next_hop: Some(target),
                funding_tx_hash,
                ..Default::default()
            },
            PaymentHopData {
                amount: 1_000,
                ..Default::default()
            },
        ],
    );
    attempt.status = AttemptStatus::Retrying;
    attempt.last_error = Some("temporary channel failure".to_string());
    attempt.tried_times = 3;
    session.append_attempt(attempt.clone());
    node.store.insert_payment_session(session);
    node.store.insert_attempt(attempt.clone());

    let pending_outpoint = OutPoint::new(crate::gen_rand_sha256_hash().into(), 0);
    assert!(node
        .network_graph
        .write()
        .await
        .begin_boot(std::collections::HashSet::from([pending_outpoint])));

    let actor = PaymentActor::new(
        node.store.clone(),
        node.network_graph.clone(),
        FiberActorRef::from_network(&node.network_actor),
    );
    let (mailbox, mailbox_task) = Actor::spawn(None, RetryMailbox, ()).await.unwrap();
    let mut state = PaymentActorState::new(PaymentActorArguments {
        session_key,
        init_command: PaymentActorMessage::TlcUpdated,
    });

    actor
        .resume_payment_session(mailbox.clone(), &mut state, Some(attempt.id))
        .await
        .expect("MPP retrying attempt at budget limit must defer intact during boot");
    assert!(state.boot_deferred_attempts.contains(&Some(attempt.id)));
    assert_eq!(
        node.store
            .get_attempt(session_key, attempt.id)
            .unwrap()
            .status,
        AttemptStatus::Retrying,
        "retrying attempt at budget limit must not be marked Failed before boot completes"
    );
    assert_ne!(
        node.store.get_payment_session(session_key).unwrap().status,
        PaymentStatus::Failed
    );

    mailbox.stop(None);
    mailbox_task.await.unwrap();
    node.stop().await;
}
