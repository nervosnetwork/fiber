use fiber_types::AttemptStatus;
use ractor::{Actor, ActorProcessingErr, ActorRef};

use crate::fiber::{
    channel::ChannelActorStateStore, graph::NetworkGraphStateStore, network::TestFiberMessageKind,
    FiberActorEvent, FiberActorRef,
};
use crate::tests::test_utils::create_nodes_with_established_channel;

use super::{
    PaymentActor, PaymentActorArguments, PaymentActorMessage, PaymentActorState, PaymentSessionExt,
};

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
async fn test_retryable_attempt_limit_does_not_fail_mpp_session() {
    use crate::fiber::PaymentStatus;
    use crate::gen_rand_sha256_hash;
    use crate::invoice::{Currency, InvoiceBuilder};
    use ckb_types::packed::OutPoint;
    use fiber_types::{
        Attempt, AttemptStatus, PaymentSession, RemoveTlcReason, SessionRoute, SessionRouteNode,
        TLCId, TlcErr, TlcErrPacket, TlcErrorCode,
    };

    let (a, b, channel_id) =
        create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    let hash = gen_rand_sha256_hash();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_hash(hash)
        .allow_mpp(true)
        .payment_secret(gen_rand_sha256_hash())
        .build_with_sign(|hash| secp256k1::SECP256K1.sign_ecdsa_recoverable(hash, &b.private_key.0))
        .unwrap();
    let request = super::SendPaymentCommand {
        target_pubkey: Some(b.pubkey),
        invoice: Some(invoice.to_string()),
        max_parts: Some(4),
        allow_self_payment: false,
        ..Default::default()
    }
    .build_send_payment_data(Currency::Fibd)
    .unwrap();
    let mut session = PaymentSession::new_session(&a.store, request, 12);
    assert!(session.allow_mpp());
    assert_eq!(session.max_parts(), 4);
    assert_eq!(session.try_limit, 12);
    a.store.insert_payment_session(session.clone());

    let shared_secret = [7u8; 32];
    let mut attempt = Attempt {
        id: 1,
        payment_hash: hash,
        hash,
        try_limit: 3,
        tried_times: 4, // Exceeds attempt.try_limit (3), while session.try_limit is 12.
        status: AttemptStatus::Inflight,
        route: SessionRoute {
            nodes: vec![
                SessionRouteNode {
                    pubkey: a.pubkey,
                    amount: 500,
                    channel_outpoint: OutPoint::default(),
                },
                SessionRouteNode {
                    pubkey: b.pubkey,
                    amount: 500,
                    channel_outpoint: OutPoint::default(),
                },
            ],
        },
        route_hops: vec![],
        session_key: shared_secret,
        preimage: None,
        created_at: 0,
        last_updated_at: 0,
        last_error: None,
        upstream_tlc_key: None,
    };
    a.store.insert_attempt(attempt.clone());
    session.append_attempt(attempt.clone());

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

    // Retryable on-chain removal completion when a single attempt exhausts attempt.try_limit
    // must mark the attempt Failed, keep the MPP session non-final, and return retry=true so
    // the session schedules a new attempt/re-split.
    let retryable_err = TlcErr::new_channel_fail(
        TlcErrorCode::TemporaryChannelFailure,
        a.pubkey,
        OutPoint::default(),
        None,
    );
    let reason =
        RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(retryable_err.clone(), &shared_secret));
    let completion = super::PaymentTlcRemoveContext {
        channel_id,
        tlc_id: TLCId::Offered(0),
        channel_outpoint: OutPoint::default(),
        tried_times: 4,
    };
    let should_retry = actor
        .handle_remove_tlc_event(
            &mut state,
            Some(attempt.id),
            reason.clone(),
            Some(&retryable_err),
            Some(&completion),
        )
        .await
        .unwrap();
    assert!(
        should_retry,
        "MPP session with remaining try_limit must still schedule retry/re-split"
    );
    assert_eq!(
        a.store.get_attempt(hash, attempt.id).unwrap().status,
        AttemptStatus::Failed
    );
    assert_eq!(
        a.store.get_payment_session(hash).unwrap().status,
        PaymentStatus::Created
    );

    // Replaying the same completion before a replacement shard starts must be idempotent:
    // it must not fail the persisted MPP session or schedule a duplicate timer in-process.
    let replay_should_retry = actor
        .handle_remove_tlc_event(
            &mut state,
            Some(attempt.id),
            reason.clone(),
            Some(&retryable_err),
            Some(&completion),
        )
        .await
        .unwrap();
    assert!(
        !replay_should_retry,
        "in-process replay must not schedule a duplicate retry timer"
    );
    assert_eq!(
        a.store.get_attempt(hash, attempt.id).unwrap().tried_times,
        4,
        "replay must not increment tried_times"
    );
    assert_eq!(
        a.store.get_payment_session(hash).unwrap().status,
        PaymentStatus::Created,
        "replaying a retryable removal completion must not fail the MPP session"
    );

    // Replaying the same completion after a restart (fresh PaymentActorState) must keep the
    // session non-final and re-arm the replacement shard retry.
    let mut restarted_state = PaymentActorState::new(PaymentActorArguments {
        session_key: hash.into(),
        init_command: PaymentActorMessage::TlcUpdated,
    });
    let restart_replay_should_retry = actor
        .handle_remove_tlc_event(
            &mut restarted_state,
            Some(attempt.id),
            reason,
            Some(&retryable_err),
            Some(&completion),
        )
        .await
        .unwrap();
    assert!(
        restart_replay_should_retry,
        "post-restart replay must re-arm replacement shard retry"
    );
    assert_eq!(
        a.store.get_payment_session(hash).unwrap().status,
        PaymentStatus::Created,
        "post-restart replay must not fail the MPP session"
    );

    // Control: a non-retryable failure MUST terminate the session even if a sibling shard is
    // still Inflight, preventing shard resurrection via allow_more_attempts().
    let mut sibling = attempt.clone();
    sibling.id = 2;
    sibling.status = AttemptStatus::Inflight;
    a.store.insert_attempt(sibling.clone());
    session.append_attempt(sibling);
    actor.set_attempt_fail_with_error(
        &mut session,
        &mut attempt,
        Some(TlcErrorCode::InvoiceCancelled),
        "fatal invoice error",
        false,
    );
    assert_eq!(session.status, PaymentStatus::Failed);
    assert!(
        !session.allow_more_attempts(),
        "terminally failed MPP session must not allow replacement shards"
    );

    // Control 2: for a non-MPP session, when attempt.try_limit < session.try_limit and the attempt
    // exhausts its own try_limit on a retryable error, the session MUST terminate immediately as
    // Failed (cannot re-split) and preserve the attempt's last_error.
    let non_mpp_hash = gen_rand_sha256_hash();
    let non_mpp_invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_hash(non_mpp_hash)
        .allow_mpp(false)
        .payment_secret(gen_rand_sha256_hash())
        .build_with_sign(|h| secp256k1::SECP256K1.sign_ecdsa_recoverable(h, &b.private_key.0))
        .unwrap();
    let non_mpp_request = super::SendPaymentCommand {
        target_pubkey: Some(b.pubkey),
        invoice: Some(non_mpp_invoice.to_string()),
        allow_self_payment: false,
        ..Default::default()
    }
    .build_send_payment_data(Currency::Fibd)
    .unwrap();
    let mut non_mpp_session = PaymentSession::new_session(&a.store, non_mpp_request, 10);
    assert!(!non_mpp_session.allow_mpp());
    a.store.insert_payment_session(non_mpp_session.clone());
    let mut non_mpp_attempt = attempt.clone();
    non_mpp_attempt.id = 1;
    non_mpp_attempt.payment_hash = non_mpp_hash;
    non_mpp_attempt.hash = non_mpp_hash;
    non_mpp_attempt.status = AttemptStatus::Inflight;
    non_mpp_attempt.try_limit = 2;
    non_mpp_attempt.tried_times = 3;
    non_mpp_attempt.last_error = None;
    a.store.insert_attempt(non_mpp_attempt.clone());
    non_mpp_session.append_attempt(non_mpp_attempt.clone());

    actor.set_attempt_fail_with_error(
        &mut non_mpp_session,
        &mut non_mpp_attempt,
        None,
        "non-mpp attempt limit reached",
        true,
    );
    assert_eq!(non_mpp_attempt.status, AttemptStatus::Failed);
    assert_eq!(non_mpp_session.status, PaymentStatus::Failed);
    assert_eq!(
        non_mpp_attempt.last_error.as_deref(),
        Some("non-mpp attempt limit reached")
    );

    network.stop(None);
    network_task.await.unwrap();
}

#[tokio::test]
async fn test_restart_recovers_mpp_replacement_shard_on_open_channel() {
    use crate::fiber::channel::ProcessingChannelError;
    use crate::fiber::PaymentStatus;
    use crate::gen_rand_sha256_hash;
    use crate::invoice::{Currency, InvoiceBuilder};
    use ckb_types::packed::OutPoint;
    use fiber_types::{
        Attempt, AttemptStatus, HashAlgorithm, PaymentSession, SessionRoute, SessionRouteNode,
        TlcErr, TlcErrorCode,
    };

    let (mut payer, mut payee, channel_id) =
        create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    let channel_outpoint = payer
        .get_channel_actor_state(channel_id)
        .get_funding_transaction_outpoint()
        .expect("established channel has funding outpoint");

    let preimage = gen_rand_sha256_hash();
    let payment_hash = HashAlgorithm::CkbHash.hash(preimage).into();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_hash(payment_hash)
        .allow_mpp(true)
        .payment_secret(gen_rand_sha256_hash())
        .build_with_sign(|hash| {
            secp256k1::SECP256K1.sign_ecdsa_recoverable(hash, &payee.private_key.0)
        })
        .unwrap();
    payee.insert_invoice(invoice.clone(), Some(preimage));

    let request = super::SendPaymentCommand {
        target_pubkey: Some(payee.pubkey),
        invoice: Some(invoice.to_string()),
        max_parts: Some(4),
        allow_self_payment: false,
        ..Default::default()
    }
    .build_send_payment_data(Currency::Fibd)
    .unwrap();
    let mut session = PaymentSession::new_session(&payer.store, request, 12);
    payer.store.insert_payment_session(session.clone());

    let attempt = Attempt {
        id: 1,
        payment_hash,
        hash: payment_hash,
        try_limit: 3,
        tried_times: 4, // Exceeds attempt.try_limit (3) while session.try_limit is 12.
        status: AttemptStatus::Inflight,
        route: SessionRoute {
            nodes: vec![
                SessionRouteNode {
                    pubkey: payer.pubkey,
                    amount: 1000,
                    channel_outpoint,
                },
                SessionRouteNode {
                    pubkey: payee.pubkey,
                    amount: 1000,
                    channel_outpoint: OutPoint::default(),
                },
            ],
        },
        route_hops: vec![],
        session_key: [9u8; 32],
        preimage: None,
        created_at: 0,
        last_updated_at: 0,
        last_error: None,
        upstream_tlc_key: None,
    };
    payer.store.insert_attempt(attempt.clone());
    session.append_attempt(attempt.clone());

    // Drive `handle_add_tlc_result_event` with a retryable failure so attempt 1 becomes Failed
    // while the MPP session stays Created, then drop the mailbox before its 20ms timer fires
    // (simulating a crash at that exact boundary).
    let (mailbox, mailbox_task) = Actor::spawn(None, RetryMailbox, ()).await.unwrap();
    let actor = PaymentActor::new(
        payer.store.clone(),
        payer.network_graph.clone(),
        FiberActorRef::from_network(&payer.network_actor),
    );
    let mut state = PaymentActorState::new(PaymentActorArguments {
        session_key: payment_hash.into(),
        init_command: PaymentActorMessage::TlcUpdated,
    });
    let retryable_err = TlcErr::new_node_fail(TlcErrorCode::TemporaryNodeFailure, payer.pubkey);
    actor
        .handle_add_tlc_result_event(
            mailbox.clone(),
            &mut state,
            Some(attempt.id),
            Err((
                ProcessingChannelError::InvalidState("simulated retryable add failure".to_owned()),
                retryable_err,
            )),
        )
        .await;
    mailbox.stop(None);
    mailbox_task.await.unwrap();

    assert_eq!(
        payer.store.get_attempt(payment_hash, 1).unwrap().status,
        AttemptStatus::Failed
    );
    assert_eq!(
        payer
            .store
            .get_payment_session(payment_hash)
            .unwrap()
            .status,
        PaymentStatus::Created
    );
    assert_eq!(payer.store.get_attempts(payment_hash).len(), 1);

    // Restart payer on the open first-hop channel: startup PaymentTlcUpdated must schedule
    // and send a replacement shard instead of leaving the session stuck in Created.
    payer.stop().await;
    payer.start().await;
    payer.connect_to(&mut payee).await;

    payer.wait_until_success(payment_hash).await;
    payer.wait_until_no_inflight_payments().await;
    let attempts = payer.store.get_attempts(payment_hash);
    assert!(
        attempts
            .iter()
            .any(|a| a.id > 1 && a.status == AttemptStatus::Success),
        "expected a replacement shard (id > 1) to be scheduled and succeed after restart, got {attempts:?}"
    );
}

#[tokio::test]
async fn test_late_replay_of_failed_mpp_attempt_does_not_fail_covered_session() {
    use crate::fiber::PaymentStatus;
    use crate::gen_rand_sha256_hash;
    use crate::invoice::{Currency, InvoiceBuilder};
    use ckb_types::packed::OutPoint;
    use fiber_types::{
        Attempt, AttemptStatus, HashAlgorithm, PaymentSession, RemoveTlcReason, SessionRoute,
        SessionRouteNode, TLCId, TlcErr, TlcErrPacket, TlcErrorCode,
    };

    let (payer, payee, channel_id) =
        create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    let channel_outpoint = payer
        .get_channel_actor_state(channel_id)
        .get_funding_transaction_outpoint()
        .expect("established channel has funding outpoint");

    let preimage = gen_rand_sha256_hash();
    let payment_hash = HashAlgorithm::CkbHash.hash(preimage).into();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_hash(payment_hash)
        .allow_mpp(true)
        .payment_secret(gen_rand_sha256_hash())
        .build_with_sign(|hash| {
            secp256k1::SECP256K1.sign_ecdsa_recoverable(hash, &payee.private_key.0)
        })
        .unwrap();
    payee.insert_invoice(invoice.clone(), Some(preimage));

    let request = super::SendPaymentCommand {
        target_pubkey: Some(payee.pubkey),
        invoice: Some(invoice.to_string()),
        max_parts: Some(2),
        allow_self_payment: false,
        ..Default::default()
    }
    .build_send_payment_data(Currency::Fibd)
    .unwrap();
    let mut session = PaymentSession::new_session(&payer.store, request, 6);
    assert!(session.allow_mpp());
    assert_eq!(session.try_limit, 6);
    payer.store.insert_payment_session(session.clone());

    let shared_secret = [11u8; 32];
    let failed_route = SessionRoute {
        nodes: vec![
            SessionRouteNode {
                pubkey: payer.pubkey,
                amount: 1000,
                channel_outpoint: OutPoint::default(),
            },
            SessionRouteNode {
                pubkey: payee.pubkey,
                amount: 1000,
                channel_outpoint: OutPoint::default(),
            },
        ],
    };
    let live_route = SessionRoute {
        nodes: vec![
            SessionRouteNode {
                pubkey: payer.pubkey,
                amount: 1000,
                channel_outpoint: channel_outpoint.clone(),
            },
            SessionRouteNode {
                pubkey: payee.pubkey,
                amount: 1000,
                channel_outpoint: OutPoint::default(),
            },
        ],
    };
    let attempt1 = Attempt {
        id: 1,
        payment_hash,
        hash: payment_hash,
        try_limit: 3,
        tried_times: 4,
        status: AttemptStatus::Inflight,
        route: failed_route,
        route_hops: vec![],
        session_key: shared_secret,
        preimage: None,
        created_at: 0,
        last_updated_at: 0,
        last_error: None,
        upstream_tlc_key: None,
    };
    payer.store.insert_attempt(attempt1.clone());
    session.append_attempt(attempt1.clone());

    let actor = PaymentActor::new(
        payer.store.clone(),
        payer.network_graph.clone(),
        FiberActorRef::from_network(&payer.network_actor),
    );
    let mut state = PaymentActorState::new(PaymentActorArguments {
        session_key: payment_hash.into(),
        init_command: PaymentActorMessage::TlcUpdated,
    });

    let retryable_err = TlcErr::new_channel_fail(
        TlcErrorCode::TemporaryChannelFailure,
        payer.pubkey,
        OutPoint::default(),
        None,
    );
    let reason =
        RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(retryable_err.clone(), &shared_secret));
    let completion = super::PaymentTlcRemoveContext {
        channel_id,
        tlc_id: TLCId::Offered(0),
        channel_outpoint: OutPoint::default(),
        tried_times: 4,
    };

    // First processing of attempt 1's retryable failure leaves the MPP session Created.
    let first_retry = actor
        .handle_remove_tlc_event(
            &mut state,
            Some(attempt1.id),
            reason.clone(),
            Some(&retryable_err),
            Some(&completion),
        )
        .await
        .unwrap();
    assert!(first_retry);
    assert_eq!(
        payer.store.get_attempt(payment_hash, 1).unwrap().status,
        AttemptStatus::Failed
    );
    assert_eq!(
        payer
            .store
            .get_payment_session(payment_hash)
            .unwrap()
            .status,
        PaymentStatus::Created
    );

    // Insert replacement attempt 2 covering the full amount (remain_amount() == 0).
    // First check retry_times() < try_limit (4 + 1 = 5 < 6): a post-restart replay of attempt 1
    // must return Ok(false) (no redundant resplit timer) and keep the session Created.
    let mut attempt2 = Attempt {
        id: 2,
        payment_hash,
        hash: payment_hash,
        try_limit: 3,
        tried_times: 1,
        status: AttemptStatus::Retrying,
        route: live_route,
        route_hops: vec![],
        session_key: [12u8; 32],
        preimage: None,
        created_at: 0,
        last_updated_at: 0,
        last_error: Some("transient failure".to_owned()),
        upstream_tlc_key: None,
    };
    payer.store.insert_attempt(attempt2.clone());
    let reloaded = payer
        .store
        .get_payment_session(payment_hash)
        .unwrap()
        .init_attempts(&payer.store);
    assert_eq!(reloaded.remain_amount(), 0);
    assert_eq!(reloaded.retry_times(), 5);

    let mut restarted_under_limit = PaymentActorState::new(PaymentActorArguments {
        session_key: payment_hash.into(),
        init_command: PaymentActorMessage::TlcUpdated,
    });
    let replay_under_limit = actor
        .handle_remove_tlc_event(
            &mut restarted_under_limit,
            Some(attempt1.id),
            reason.clone(),
            Some(&retryable_err),
            Some(&completion),
        )
        .await
        .unwrap();
    assert!(
        !replay_under_limit,
        "covered MPP session must not arm a redundant resplit on post-restart replay"
    );
    assert_eq!(
        payer
            .store
            .get_payment_session(payment_hash)
            .unwrap()
            .status,
        PaymentStatus::Created
    );

    // Advance attempt 2 to tried_times = 2 so session.retry_times() == 6 == try_limit while
    // remain_amount() == 0 and attempt 2 is Retrying.
    attempt2.tried_times = 2;
    payer.store.insert_attempt(attempt2.clone());
    let reloaded = payer
        .store
        .get_payment_session(payment_hash)
        .unwrap()
        .init_attempts(&payer.store);
    assert_eq!(reloaded.remain_amount(), 0);
    assert_eq!(reloaded.retry_times(), reloaded.try_limit);

    // In-process late replay of attempt 1's completion must return Ok(false) and keep Created.
    let in_process_replay = actor
        .handle_remove_tlc_event(
            &mut state,
            Some(attempt1.id),
            reason.clone(),
            Some(&retryable_err),
            Some(&completion),
        )
        .await
        .unwrap();
    assert!(!in_process_replay);
    let persisted = payer.store.get_payment_session(payment_hash).unwrap();
    assert_eq!(persisted.status, PaymentStatus::Created);
    assert!(persisted.can_retry());

    // Post-restart late replay (fresh PaymentActorState with empty processed_onchain_removals)
    // must also return Ok(false) and keep Created.
    let mut restarted_at_limit = PaymentActorState::new(PaymentActorArguments {
        session_key: payment_hash.into(),
        init_command: PaymentActorMessage::TlcUpdated,
    });
    let restart_replay = actor
        .handle_remove_tlc_event(
            &mut restarted_at_limit,
            Some(attempt1.id),
            reason,
            Some(&retryable_err),
            Some(&completion),
        )
        .await
        .unwrap();
    assert!(!restart_replay);
    let persisted = payer.store.get_payment_session(payment_hash).unwrap();
    assert_eq!(persisted.status, PaymentStatus::Created);
    assert!(persisted.can_retry());

    // Verify attempt 2 is not dropped by resume_payment_session and actually completes the payment.
    let (mailbox, mailbox_task) = Actor::spawn(None, RetryMailbox, ()).await.unwrap();
    actor
        .resume_payment_session(mailbox.clone(), &mut restarted_at_limit, Some(attempt2.id))
        .await
        .unwrap();
    mailbox.stop(None);
    mailbox_task.await.unwrap();

    payer.wait_until_success(payment_hash).await;
    payer.wait_until_no_inflight_payments().await;
    assert_eq!(
        payer.store.get_attempt(payment_hash, 2).unwrap().status,
        AttemptStatus::Success
    );
}

#[tokio::test]
async fn test_replay_of_non_retryable_mpp_failure_fails_covered_session() {
    use crate::fiber::PaymentStatus;
    use crate::gen_rand_sha256_hash;
    use crate::invoice::{Currency, InvoiceBuilder};
    use ckb_types::packed::OutPoint;
    use fiber_types::{
        Attempt, AttemptStatus, PaymentSession, RemoveTlcReason, SessionRoute, SessionRouteNode,
        TLCId, TlcErr, TlcErrPacket, TlcErrorCode,
    };

    let (a, b, channel_id) =
        create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    let hash = gen_rand_sha256_hash();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_hash(hash)
        .allow_mpp(true)
        .payment_secret(gen_rand_sha256_hash())
        .build_with_sign(|h| secp256k1::SECP256K1.sign_ecdsa_recoverable(h, &b.private_key.0))
        .unwrap();
    let request = super::SendPaymentCommand {
        target_pubkey: Some(b.pubkey),
        invoice: Some(invoice.to_string()),
        max_parts: Some(2),
        allow_self_payment: false,
        ..Default::default()
    }
    .build_send_payment_data(Currency::Fibd)
    .unwrap();
    let session = PaymentSession::new_session(&a.store, request, 6);
    a.store.insert_payment_session(session);

    let shared_secret = [13u8; 32];
    let route = SessionRoute {
        nodes: vec![
            SessionRouteNode {
                pubkey: a.pubkey,
                amount: 1000,
                channel_outpoint: OutPoint::default(),
            },
            SessionRouteNode {
                pubkey: b.pubkey,
                amount: 1000,
                channel_outpoint: OutPoint::default(),
            },
        ],
    };
    let attempt1 = Attempt {
        id: 1,
        payment_hash: hash,
        hash,
        try_limit: 3,
        tried_times: 4,
        status: AttemptStatus::Failed,
        route: route.clone(),
        route_hops: vec![],
        session_key: shared_secret,
        preimage: None,
        created_at: 0,
        last_updated_at: 0,
        last_error: Some("invoice cancelled".to_owned()),
        upstream_tlc_key: None,
    };
    let attempt2 = Attempt {
        id: 2,
        payment_hash: hash,
        hash,
        try_limit: 3,
        tried_times: 2,
        status: AttemptStatus::Retrying,
        route,
        route_hops: vec![],
        session_key: [14u8; 32],
        preimage: None,
        created_at: 0,
        last_updated_at: 0,
        last_error: Some("retry".to_owned()),
        upstream_tlc_key: None,
    };
    a.store.insert_attempt(attempt1.clone());
    a.store.insert_attempt(attempt2);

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

    let fatal_err = TlcErr::new(TlcErrorCode::InvoiceCancelled);
    let reason =
        RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(fatal_err.clone(), &shared_secret));
    let completion = super::PaymentTlcRemoveContext {
        channel_id,
        tlc_id: TLCId::Offered(0),
        channel_outpoint: OutPoint::default(),
        tried_times: 4,
    };

    let should_retry = actor
        .handle_remove_tlc_event(
            &mut state,
            Some(attempt1.id),
            reason,
            Some(&fatal_err),
            Some(&completion),
        )
        .await
        .unwrap();
    assert!(!should_retry);
    let persisted = a.store.get_payment_session(hash).unwrap();
    assert_eq!(persisted.status, PaymentStatus::Failed);
    assert_eq!(
        persisted.last_error_code,
        Some(TlcErrorCode::InvoiceCancelled)
    );

    network.stop(None);
    network_task.await.unwrap();
}

#[tokio::test]
async fn test_partial_coverage_exhausted_mpp_failure_persists_failed_on_first_and_replay() {
    use crate::fiber::PaymentStatus;
    use crate::gen_rand_sha256_hash;
    use crate::invoice::{Currency, InvoiceBuilder};
    use ckb_types::packed::OutPoint;
    use fiber_types::{
        Attempt, AttemptStatus, PaymentSession, RemoveTlcReason, SessionRoute, SessionRouteNode,
        TLCId, TlcErr, TlcErrPacket, TlcErrorCode,
    };

    let (a, b, channel_id) =
        create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    let hash = gen_rand_sha256_hash();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_hash(hash)
        .allow_mpp(true)
        .payment_secret(gen_rand_sha256_hash())
        .build_with_sign(|h| secp256k1::SECP256K1.sign_ecdsa_recoverable(h, &b.private_key.0))
        .unwrap();
    let request = super::SendPaymentCommand {
        target_pubkey: Some(b.pubkey),
        invoice: Some(invoice.to_string()),
        max_parts: Some(2),
        allow_self_payment: false,
        ..Default::default()
    }
    .build_send_payment_data(Currency::Fibd)
    .unwrap();
    let session = PaymentSession::new_session(&a.store, request, 6);
    a.store.insert_payment_session(session);

    let shared_secret = [15u8; 32];
    let half_route = SessionRoute {
        nodes: vec![
            SessionRouteNode {
                pubkey: a.pubkey,
                amount: 500,
                channel_outpoint: OutPoint::default(),
            },
            SessionRouteNode {
                pubkey: b.pubkey,
                amount: 500,
                channel_outpoint: OutPoint::default(),
            },
        ],
    };
    let attempt1 = Attempt {
        id: 1,
        payment_hash: hash,
        hash,
        try_limit: 3,
        tried_times: 4,
        status: AttemptStatus::Inflight,
        route: half_route.clone(),
        route_hops: vec![],
        session_key: shared_secret,
        preimage: None,
        created_at: 0,
        last_updated_at: 0,
        last_error: None,
        upstream_tlc_key: None,
    };
    let attempt2 = Attempt {
        id: 2,
        payment_hash: hash,
        hash,
        try_limit: 3,
        tried_times: 2,
        status: AttemptStatus::Inflight,
        route: half_route,
        route_hops: vec![],
        session_key: [16u8; 32],
        preimage: None,
        created_at: 0,
        last_updated_at: 0,
        last_error: None,
        upstream_tlc_key: None,
    };
    a.store.insert_attempt(attempt1.clone());
    a.store.insert_attempt(attempt2);

    // Before attempt 1 fails, both shards are Inflight so remain_amount() == 0.
    let pre = a
        .store
        .get_payment_session(hash)
        .unwrap()
        .init_attempts(&a.store);
    assert_eq!(pre.remain_amount(), 0);
    assert_eq!(pre.retry_times(), 6);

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

    let retryable_err = TlcErr::new_channel_fail(
        TlcErrorCode::TemporaryChannelFailure,
        a.pubkey,
        OutPoint::default(),
        None,
    );
    let reason =
        RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(retryable_err.clone(), &shared_secret));
    let completion = super::PaymentTlcRemoveContext {
        channel_id,
        tlc_id: TLCId::Offered(0),
        channel_outpoint: OutPoint::default(),
        tried_times: 4,
    };

    // First processing (already_processed == false): attempt 1 fails, leaving 500 uncovered at
    // retry_times() == try_limit, so persisted status must become Failed while effective_status
    // remains Inflight due to sibling attempt 2.
    let first_retry = actor
        .handle_remove_tlc_event(
            &mut state,
            Some(attempt1.id),
            reason.clone(),
            Some(&retryable_err),
            Some(&completion),
        )
        .await
        .unwrap();
    assert!(!first_retry);
    assert_eq!(
        a.store.get_persisted_payment_status(hash),
        Some(PaymentStatus::Failed)
    );
    let persisted = a.store.get_payment_session(hash).unwrap();
    assert_eq!(
        persisted.last_error_code,
        Some(TlcErrorCode::TemporaryChannelFailure)
    );
    assert_eq!(
        persisted.effective_status(&a.store),
        PaymentStatus::Inflight
    );

    // In-process and post-restart replays must remain idempotent.
    let replay_in_process = actor
        .handle_remove_tlc_event(
            &mut state,
            Some(attempt1.id),
            reason.clone(),
            Some(&retryable_err),
            Some(&completion),
        )
        .await
        .unwrap();
    assert!(!replay_in_process);

    let mut restarted_state = PaymentActorState::new(PaymentActorArguments {
        session_key: hash.into(),
        init_command: PaymentActorMessage::TlcUpdated,
    });
    let replay_after_restart = actor
        .handle_remove_tlc_event(
            &mut restarted_state,
            Some(attempt1.id),
            reason,
            Some(&retryable_err),
            Some(&completion),
        )
        .await
        .unwrap();
    assert!(!replay_after_restart);
    assert_eq!(
        a.store.get_persisted_payment_status(hash),
        Some(PaymentStatus::Failed)
    );
    assert_eq!(
        a.store
            .get_payment_session(hash)
            .unwrap()
            .effective_status(&a.store),
        PaymentStatus::Inflight
    );

    network.stop(None);
    network_task.await.unwrap();
}

#[tokio::test]
async fn test_restart_recovers_mpp_replacement_shard_when_failed_channel_stays_offline() {
    use crate::fiber::channel::ProcessingChannelError;
    use crate::fiber::PaymentStatus;
    use crate::gen_rand_sha256_hash;
    use crate::invoice::{Currency, InvoiceBuilder};
    use crate::tests::{
        establish_channel_between_nodes, wait_for_network_graph_update, ChannelParameters,
        NetworkNode,
    };
    use ckb_types::packed::OutPoint;
    use fiber_types::{
        Attempt, AttemptStatus, HashAlgorithm, PaymentSession, SessionRoute, SessionRouteNode,
        TlcErr, TlcErrorCode,
    };
    use ractor::{Actor, ActorProcessingErr, ActorRef};

    struct RetryMailbox;
    #[ractor::async_trait]
    impl Actor for RetryMailbox {
        type Msg = PaymentActorMessage;
        type State = ();
        type Arguments = ();
        async fn pre_start(
            &self,
            _myself: ActorRef<Self::Msg>,
            _args: Self::Arguments,
        ) -> Result<Self::State, ActorProcessingErr> {
            Ok(())
        }
    }

    let mut payer = NetworkNode::new().await;
    let mut peer_offline = NetworkNode::new().await;
    let mut peer_unrelated = NetworkNode::new().await;
    let mut payee = NetworkNode::new().await;

    payer.connect_to(&mut peer_offline).await;
    payer.connect_to(&mut peer_unrelated).await;
    payer.connect_to(&mut payee).await;

    let (ch1_id, _) = establish_channel_between_nodes(
        &mut payer,
        &mut peer_offline,
        ChannelParameters {
            public: true,
            node_a_funding_amount: 100_000_000_000,
            node_b_funding_amount: 11_800_000_000,
            ..Default::default()
        },
    )
    .await;
    let (_ch_unrelated_id, _) = establish_channel_between_nodes(
        &mut payer,
        &mut peer_unrelated,
        ChannelParameters {
            public: true,
            node_a_funding_amount: 100_000_000_000,
            node_b_funding_amount: 11_800_000_000,
            ..Default::default()
        },
    )
    .await;
    let (ch2_id, _) = establish_channel_between_nodes(
        &mut payer,
        &mut payee,
        ChannelParameters {
            public: true,
            node_a_funding_amount: 100_000_000_000,
            node_b_funding_amount: 11_800_000_000,
            ..Default::default()
        },
    )
    .await;
    wait_for_network_graph_update(&payer, 3).await;

    let ch1_outpoint = payer
        .get_channel_actor_state(ch1_id)
        .get_funding_transaction_outpoint()
        .expect("ch1 has funding outpoint");
    let ch2_outpoint = payer
        .get_channel_actor_state(ch2_id)
        .get_funding_transaction_outpoint()
        .expect("ch2 has funding outpoint");

    let preimage = gen_rand_sha256_hash();
    let payment_hash = HashAlgorithm::CkbHash.hash(preimage).into();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_hash(payment_hash)
        .allow_mpp(true)
        .payment_secret(gen_rand_sha256_hash())
        .build_with_sign(|hash| {
            secp256k1::SECP256K1.sign_ecdsa_recoverable(hash, &payee.private_key.0)
        })
        .unwrap();
    payee.insert_invoice(invoice.clone(), Some(preimage));

    let request = super::SendPaymentCommand {
        target_pubkey: Some(payee.pubkey),
        invoice: Some(invoice.to_string()),
        max_parts: Some(4),
        allow_self_payment: false,
        ..Default::default()
    }
    .build_send_payment_data(Currency::Fibd)
    .unwrap();
    let mut session = PaymentSession::new_session(&payer.store, request, 12);
    payer.store.insert_payment_session(session.clone());

    let attempt = Attempt {
        id: 1,
        payment_hash,
        hash: payment_hash,
        try_limit: 3,
        tried_times: 4,
        status: AttemptStatus::Inflight,
        route: SessionRoute {
            nodes: vec![
                SessionRouteNode {
                    pubkey: payer.pubkey,
                    amount: 1000,
                    channel_outpoint: ch1_outpoint,
                },
                SessionRouteNode {
                    pubkey: payee.pubkey,
                    amount: 1000,
                    channel_outpoint: OutPoint::default(),
                },
            ],
        },
        route_hops: vec![],
        session_key: [13u8; 32],
        preimage: None,
        created_at: 0,
        last_updated_at: 0,
        last_error: None,
        upstream_tlc_key: None,
    };
    payer.store.insert_attempt(attempt.clone());
    session.append_attempt(attempt.clone());

    // Fail attempt 1 on ch1 so the MPP session stays Created with a persisted Failed shard,
    // then drop the mailbox before its 20ms replacement-shard timer fires.
    let (mailbox, mailbox_task) = Actor::spawn(None, RetryMailbox, ()).await.unwrap();
    let actor = PaymentActor::new(
        payer.store.clone(),
        payer.network_graph.clone(),
        FiberActorRef::from_network(&payer.network_actor),
    );
    let mut state = PaymentActorState::new(PaymentActorArguments {
        session_key: payment_hash.into(),
        init_command: PaymentActorMessage::TlcUpdated,
    });
    let retryable_err = TlcErr::new_node_fail(TlcErrorCode::TemporaryNodeFailure, payer.pubkey);
    actor
        .handle_add_tlc_result_event(
            mailbox.clone(),
            &mut state,
            Some(attempt.id),
            Err((
                ProcessingChannelError::InvalidState("simulated retryable add failure".to_owned()),
                retryable_err,
            )),
        )
        .await;
    mailbox.stop(None);
    mailbox_task.await.unwrap();

    assert_eq!(
        payer.store.get_attempt(payment_hash, 1).unwrap().status,
        AttemptStatus::Failed
    );
    assert_eq!(
        payer
            .store
            .get_payment_session(payment_hash)
            .unwrap()
            .status,
        PaymentStatus::Created
    );

    // Keep peer_offline stopped across payer restart, and keep payee offline while
    // peer_unrelated reconnects FIRST to verify an unrelated ChannelReady does NOT
    // prematurely drain recovery or fail the payment; then start and connect healthy payee (ch2).
    peer_offline.stop().await;
    payee.stop().await;
    payer.stop().await;
    payer.start().await;
    payer.connect_to(&mut peer_unrelated).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(
        payer
            .store
            .get_payment_session(payment_hash)
            .unwrap()
            .status,
        PaymentStatus::Created,
        "unrelated ChannelReady must not prematurely fail recovering MPP session"
    );

    payee.start().await;
    payer.connect_to(&mut payee).await;

    payer.wait_until_success(payment_hash).await;
    payer.wait_until_no_inflight_payments().await;
    let attempts = payer.store.get_attempts(payment_hash);
    let succeeded_total: u128 = attempts
        .iter()
        .filter(|a| a.status == AttemptStatus::Success)
        .filter_map(|a| a.route.nodes.last().map(|n| n.amount))
        .sum();
    assert_eq!(
        succeeded_total, 1000,
        "expected total succeeded amount to equal invoice amount without overpayment, got {attempts:?}"
    );
    assert!(
        attempts.iter().any(|a| {
            a.id > 1
                && a.status == AttemptStatus::Success
                && a.first_hop_channel_outpoint_eq(&ch2_outpoint)
        }),
        "expected replacement shard to failover over healthy ch2 while ch1 stays offline, got {attempts:?}"
    );
}
