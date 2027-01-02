#![allow(clippy::needless_range_loop)]
use crate::fiber::channel::*;
use crate::fiber::config::DEFAULT_FINAL_TLC_EXPIRY_DELTA;
use crate::fiber::config::DEFAULT_TLC_EXPIRY_DELTA;
use crate::fiber::config::DEFAULT_TLC_FEE_PROPORTIONAL_MILLIONTHS;
use crate::fiber::config::MAX_PAYMENT_TLC_EXPIRY_LIMIT;
use crate::fiber::config::MIN_TLC_EXPIRY_DELTA;
use crate::fiber::graph::NetworkGraphStateStore;
use crate::fiber::network::*;
#[cfg(not(target_arch = "wasm32"))]
use crate::fiber::onchain_tlc_reconcile::OnChainTlcSettlement;
use crate::fiber::payment::*;
use crate::fiber::types::*;
#[cfg(not(target_arch = "wasm32"))]
use crate::fiber::ChannelConnectivityState;
use crate::fiber::FiberActorCommand;
use crate::fiber::NetworkActorMessage;
use crate::fiber::{
    AddTlcCommand, ChannelState, CloseFlags, Hash256, PaymentHopData, PaymentStatus,
    PeeledPaymentOnionPacket, SendPaymentData, ShuttingDownFlags, TLCId, TlcErrorCode,
};
use crate::gen_rand_channel_outpoint;
use crate::gen_rand_fiber_public_key;
use crate::gen_rand_secp256k1_keypair_tuple;
use crate::gen_rand_sha256_hash;
use crate::invoice::CkbInvoice;
use crate::invoice::CkbInvoiceStatus;
use crate::invoice::Currency;
use crate::invoice::InvoiceBuilder;
#[cfg(not(target_arch = "wasm32"))]
use crate::invoice::PreimageStore;
use crate::now_timestamp_as_millis_u64;
#[cfg(not(target_arch = "wasm32"))]
use crate::rpc::invoice::NewInvoiceParams;
#[cfg(not(target_arch = "wasm32"))]
use crate::rpc::payment::{GetPaymentCommandResult, SendPaymentWithRouterParams};
use crate::tasks::cancel_tasks_and_wait_for_completion;
use crate::test_utils::init_tracing;
use crate::tests::test_utils::*;
use crate::tests::TestChannelCommand;
use crate::tests::TestCommand;
#[cfg(feature = "watchtower")]
use crate::watchtower::WatchtowerStore;
use crate::NetworkServiceEvent;
use bech32::{encode, u5, Variant};
#[cfg(not(target_arch = "wasm32"))]
use ckb_sdk::core::TransactionBuilder;
use ckb_types::packed::Script;
use ckb_types::{core::tx_pool::TxStatus, packed::OutPoint};
#[cfg(not(target_arch = "wasm32"))]
use fiber_json_types::RouterHop as JsonRouterHop;
use fiber_sphinx::OnionSharedSecretIter;
#[cfg(not(target_arch = "wasm32"))]
use fiber_types::Hash256 as InternalHash256;
use fiber_types::HashAlgorithm;
use fiber_types::HopHint;
#[cfg(not(target_arch = "wasm32"))]
use fiber_types::OutboundTlcStatus;
use fiber_types::RemoveTlcFulfill;
use fiber_types::RouterHop;
use fiber_types::SessionRoute;
use fiber_types::TlcErrPacket;
#[cfg(not(target_arch = "wasm32"))]
use fiber_types::TlcInfo;
use fiber_types::SIGNATURE_U5_SIZE;
use fiber_types::{Attempt, AttemptStatus, PrevTlcInfo, TrampolineContext};
use ractor::call;
use secp256k1::{PublicKey, SecretKey, SECP256K1};
use std::collections::{HashMap, HashSet};
use std::panic;
use std::time::{Duration, SystemTime};
use tracing::{debug, error, info};

// Hold the normal stop event outside NetworkActor so the late-update race is deterministic.
struct StoppedPayerMailbox;

#[async_trait::async_trait]
impl ractor::Actor for StoppedPayerMailbox {
    type Msg = PaymentActorMessage;
    type State = ();
    type Arguments = ();
    async fn pre_start(
        &self,
        _: ractor::ActorRef<Self::Msg>,
        _: (),
    ) -> Result<(), ractor::ActorProcessingErr> {
        Ok(())
    }
    async fn handle(
        &self,
        _: ractor::ActorRef<Self::Msg>,
        _: Self::Msg,
        _: &mut (),
    ) -> Result<(), ractor::ActorProcessingErr> {
        Ok(())
    }
}

#[tokio::test]
async fn test_review_late_update_preserves_trampoline_error_packet() {
    let (payer, relay, channel_id) =
        create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    let invoice = relay.build_basic_invoice(1000, gen_rand_sha256_hash());
    let hash = *invoice.payment_hash();
    relay.insert_invoice(invoice.clone(), None);
    payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
    wait_for_tlc_sync(&payer, &relay, channel_id, 1).await;
    let incoming = relay
        .get_channel_actor_state(channel_id)
        .tlc_state
        .received_tlcs
        .tlcs
        .iter()
        .find(|tlc| tlc.payment_hash == hash)
        .unwrap()
        .clone();
    // Keep the upstream removal in the channel state until the packet is inspected.
    let upstream_channel = payer.get_channel_actor(channel_id).await.unwrap();
    let release = ractor::call!(upstream_channel, |reply| ChannelActorMessage::Command(
        ChannelCommand::Test(TestChannelCommand::Pause(reply))
    ))
    .unwrap();
    let mut request = SendPaymentCommand {
        target_pubkey: Some(payer.pubkey),
        amount: Some(1000),
        keysend: Some(true),
        ..Default::default()
    }
    .build_send_payment_data(Currency::Fibd)
    .unwrap();
    request.payment_hash = hash;
    request.trampoline_context = Some(TrampolineContext {
        previous_tlcs: vec![PrevTlcInfo {
            prev_channel_id: channel_id,
            prev_tlc_id: incoming.id(),
            forwarding_fee: 0,
            shared_secret: Some(incoming.shared_secret),
        }],
        hash_algorithm: incoming.hash_algorithm,
        ..Default::default()
    });
    let mut session = fiber_types::PaymentSession::new_session(&relay.store, request, 1);
    let code = TlcErrorCode::PermanentChannelFailure;
    session.set_failed_status("downstream failure");
    session.last_error_code = Some(code);
    relay.store.insert_payment_session(session);
    let packet = TlcErrPacket::new(
        TlcErr::new_channel_fail(code, payer.pubkey, gen_rand_channel_outpoint(), None),
        &[9; 32],
    );
    let expected = TlcErrPacket::new_trampoline_failed(
        code,
        relay.pubkey,
        packet.onion_packet.clone(),
        &incoming.shared_secret,
    );
    let (old, task) = ractor::Actor::spawn(None, StoppedPayerMailbox, ())
        .await
        .unwrap();
    old.stop(None);
    task.await.unwrap();
    ractor::call!(relay.network_actor, |reply| {
        NetworkActorMessage::new_command(FiberActorCommand::Test(TestCommand::SetPaymentActor(
            hash.into(),
            old.clone(),
            reply,
        )))
    })
    .unwrap();
    let wakeups = || {
        [
            NetworkActorMessage::new_command(FiberActorCommand::PaymentTlcUpdated(hash.into())),
            NetworkActorMessage::new_event(FiberActorEvent::RetrySendPayment(hash.into(), Some(1))),
            NetworkActorMessage::new_event(FiberActorEvent::ResumePaymentAfterClosedChannel(
                hash.into(),
                1,
            )),
        ]
    };
    for message in wakeups() {
        relay.network_actor.send_message(message).unwrap();
        let current = ractor::call!(relay.network_actor, |reply| {
            NetworkActorMessage::new_command(FiberActorCommand::Test(TestCommand::GetPaymentActor(
                hash.into(),
                reply,
            )))
        })
        .unwrap();
        assert_eq!(
            current.map(|actor| actor.get_id()),
            Some(old.get_id()),
            "a final payment must retain its pending normal stop, not spawn a replacement"
        );
    }
    relay
        .network_actor
        .send_message(NetworkActorMessage::new_event(
            FiberActorEvent::PaymentActorStopped(hash.into(), old.get_id(), Some(packet)),
        ))
        .unwrap();
    wait_until(|| {
        relay
            .get_tlc(channel_id, incoming.tlc_id)
            .is_some_and(|tlc| tlc.removed_reason.is_some())
    })
    .await;
    assert_eq!(
        relay
            .get_tlc(channel_id, incoming.tlc_id)
            .unwrap()
            .removed_reason,
        Some(RemoveTlcReason::RemoveTlcFail(expected))
    );
    relay.wait_until_no_inflight_payments().await;
    for message in wakeups() {
        relay.network_actor.send_message(message).unwrap();
        let current = ractor::call!(relay.network_actor, |reply| {
            NetworkActorMessage::new_command(FiberActorCommand::Test(TestCommand::GetPaymentActor(
                hash.into(),
                reply,
            )))
        })
        .unwrap();
        assert!(
            current.is_none(),
            "a wake-up must not resurrect a completed payment"
        );
    }
    let _ = release.send(());
}

#[tokio::test]
async fn test_review_payment_actor_panic_does_not_loop() {
    let (payer, payee, _) =
        create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    let preimage = gen_rand_sha256_hash();
    let invoice = payee.build_basic_invoice(1000, preimage);
    let hash = *invoice.payment_hash();
    payee.insert_invoice(invoice.clone(), None);
    payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
    wait_until_timeout(5000, || payee.store.get_payment_hold_tlcs(hash).len() == 1).await;
    let old = ractor::call_t!(
        payer.network_actor,
        |reply| {
            NetworkActorMessage::new_command(FiberActorCommand::Test(TestCommand::GetPaymentActor(
                hash.into(),
                reply,
            )))
        },
        5000
    )
    .unwrap()
    .unwrap();
    old.send_message(PaymentActorMessage::TestPanic).unwrap();
    wait_until_timeout(5000, || old.get_status() == ractor::ActorStatus::Stopped).await;
    payer
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::PaymentTlcUpdated(hash.into()),
        ))
        .unwrap();
    let replacement = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let actor = ractor::call_t!(
                payer.network_actor,
                |reply| {
                    NetworkActorMessage::new_command(FiberActorCommand::Test(
                        TestCommand::GetPaymentActor(hash.into(), reply),
                    ))
                },
                1000
            )
            .unwrap();
            if let Some(actor) = actor.filter(|actor| actor.get_id() != old.get_id()) {
                break actor;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a dead payer reference must be retired, not retried every 10ms forever");
    assert_ne!(replacement.get_id(), old.get_id());
    payer
        .network_actor
        .send_message(NetworkActorMessage::new_event(
            FiberActorEvent::PaymentActorStopped(hash.into(), old.get_id(), None),
        ))
        .unwrap();
    let current = ractor::call_t!(
        payer.network_actor,
        |reply| {
            NetworkActorMessage::new_command(FiberActorCommand::Test(TestCommand::GetPaymentActor(
                hash.into(),
                reply,
            )))
        },
        5000
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        current.get_id(),
        replacement.get_id(),
        "a late stop must not remove the replacement payer"
    );
    payee.settle_invoice(&hash, preimage).await.unwrap();
    payer.wait_until_payment_finished(hash).await;
    payer.wait_until_no_inflight_payments().await;
}

#[tokio::test]
async fn test_payment_waits_for_durable_channel_admission() {
    assert_durable_channel_admission(false).await;
}

#[tokio::test]
async fn test_queued_payment_admission_is_durable_before_send_returns() {
    assert_durable_channel_admission(true).await;
}

async fn assert_durable_channel_admission(queued: bool) {
    use std::sync::atomic::{AtomicBool, Ordering};

    let (payer, payee, id) =
        create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    let channel = payer.get_channel_actor(id).await.unwrap();
    let mut preceding = None;
    if queued {
        payer
            .hold_next_fiber_messages(payee.pubkey, id, TestFiberMessageKind::CommitmentSigned, 1)
            .await;
        let preimage = gen_rand_sha256_hash();
        let invoice = payee.build_basic_invoice(1000, preimage);
        let hash = *invoice.payment_hash();
        payee.insert_invoice(invoice.clone(), None);
        payer
            .send_payment(SendPaymentCommand {
                invoice: Some(invoice.to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        preceding = Some((hash, preimage));
        payer.wait_for_held_fiber_messages(1).await;
    }
    let release = ractor::call_t!(
        channel,
        |reply| ChannelActorMessage::Command(ChannelCommand::Test(TestChannelCommand::Pause(
            reply
        ))),
        5000
    )
    .unwrap();
    let preimage = gen_rand_sha256_hash();
    let invoice = payee.build_basic_invoice(1000, preimage);
    let hash = *invoice.payment_hash();
    payee.insert_invoice(invoice.clone(), None);
    let returned = AtomicBool::new(false);
    let send = async {
        let response = payer
            .send_payment(SendPaymentCommand {
                invoice: Some(invoice.to_string()),
                ..Default::default()
            })
            .await;
        returned.store(true, Ordering::SeqCst);
        response
    };
    let inspect_mailbox = async {
        wait_until_timeout(5000, || payer.store.get_attempts(hash).len() == 1).await;
        // NetworkActor must remain responsive while ChannelActor is paused.
        let count = ractor::call_t!(
            payer.network_actor,
            |reply| {
                NetworkActorMessage::new_command(FiberActorCommand::GetInflightPaymentCount(reply))
            },
            1000
        )
        .unwrap();
        assert_eq!(count.unwrap(), if queued { 2 } else { 1 });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !returned.load(Ordering::SeqCst),
            "mailbox delivery is not a durable admission"
        );
        let attempt = payer.store.get_attempts(hash).pop().unwrap();
        assert_eq!(attempt.status, AttemptStatus::Created);
        assert!(!payer
            .get_channel_actor_state(id)
            .owns_payment_attempt(&attempt));
        release.send(()).unwrap();
    };
    let (response, ()) = tokio::join!(send, inspect_mailbox);
    response.unwrap();
    let attempt = payer.store.get_attempts(hash).pop().unwrap();
    let persisted = payer.get_channel_actor_state(id);
    assert!(persisted.owns_payment_attempt(&attempt));
    if queued {
        assert_eq!(attempt.status, AttemptStatus::Created);
        assert!(persisted.retryable_tlc_operations.iter().any(|op| {
            matches!(op, fiber_types::RetryableTlcOperation::AddTlc(add) if add.payment_hash == hash)
        }));
        payer.release_held_fiber_messages().await;
    }
    wait_until_timeout(5000, || payee.store.get_payment_hold_tlcs(hash).len() == 1).await;
    if let Some((hash, preimage)) = preceding {
        wait_until_timeout(5000, || payee.store.get_payment_hold_tlcs(hash).len() == 1).await;
        payee.settle_invoice(&hash, preimage).await.unwrap();
        payer.wait_until_payment_finished(hash).await;
    }
    payee.settle_invoice(&hash, preimage).await.unwrap();
    payer.wait_until_payment_finished(hash).await;
    payer.wait_until_no_inflight_payments().await;
    assert_eq!(payer.store.get_attempts(hash).len(), 1);
    assert_eq!(payer.store.get_attempts(hash)[0].tried_times, 1);
}

#[tokio::test]
async fn test_restart_recovers_unadmitted_created_attempt() {
    assert_unadmitted_created_attempt(false).await;
}

#[tokio::test]
async fn test_restart_does_not_retry_stopped_created_attempt() {
    assert_unadmitted_created_attempt(true).await;
}

async fn assert_unadmitted_created_attempt(stopped: bool) {
    init_tracing();
    let (mut payer, mut payee, _) =
        create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    let old_hash = payer
        .send_payment_keysend(&payee, 1000, false)
        .await
        .unwrap()
        .payment_hash;
    payer.wait_until_payment_finished(old_hash).await;
    payer.wait_until_no_inflight_payments().await;
    payer.stop().await;
    let preimage = gen_rand_sha256_hash();
    let invoice = payee.build_basic_invoice(1000, preimage);
    let hash = *invoice.payment_hash();
    payee.insert_invoice(invoice.clone(), None);
    // Reproduce a crash before the channel accepted a planned attempt.
    let mut session = payer.store.get_payment_session(old_hash).unwrap();
    let mut attempt = session.cached_attempts[0].clone();
    session.request.payment_hash = hash;
    session.request.invoice = Some(invoice.to_string());
    session.request.keysend = false;
    session.request.preimage = None;
    session.status = if stopped {
        PaymentStatus::Failed
    } else {
        PaymentStatus::Inflight
    };
    session.last_error = None;
    session.cached_attempts.clear();
    attempt.payment_hash = hash;
    attempt.hash = hash;
    attempt.status = AttemptStatus::Created;
    attempt.preimage = None;
    for hop in &mut attempt.route_hops {
        hop.payment_preimage = None;
        hop.hash_algorithm = session.request.hash_algorithm();
    }
    payer.store.insert_attempt(attempt.clone());
    payer.store.insert_payment_session(session);
    assert_eq!(
        payer
            .get_payment_session(hash)
            .unwrap()
            .effective_status(&payer.store),
        if stopped {
            PaymentStatus::Failed
        } else {
            PaymentStatus::Created
        }
    );
    payer.start().await;
    if stopped {
        payer.wait_until_failed(hash).await;
        payer.wait_until_no_inflight_payments().await;
        assert!(payee.store.get_payment_hold_tlcs(hash).is_empty());
        assert_eq!(
            payer.store.get_attempts(hash)[0].status,
            AttemptStatus::Created
        );
    } else {
        payer.connect_to(&mut payee).await;
        wait_until_timeout(5000, || payee.store.get_payment_hold_tlcs(hash).len() == 1).await;
        payee.settle_invoice(&hash, preimage).await.unwrap();
        payer.wait_until_payment_finished(hash).await;
        payer.wait_until_no_inflight_payments().await;
    }
    assert_eq!(payer.store.get_attempts(hash).len(), 1);
    assert_eq!(
        payer.store.get_attempts(hash)[0].tried_times,
        attempt.tried_times
    );
}

#[tokio::test]
async fn test_stopped_payment_recovers_after_last_channel_ack_before_index_cleanup() {
    use ckb_types::prelude::Entity;
    use fiber_store::backend::StorageBackend;
    use fiber_types::schema::ATTEMPT_CHANNEL_INDEX_PREFIX;
    let (mut payer, payee, _) =
        create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    let invoice = payee.build_basic_invoice(1000, gen_rand_sha256_hash());
    let hash = *invoice.payment_hash();
    payee.insert_invoice(invoice.clone(), None);
    payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
    wait_until_timeout(5000, || payee.store.get_payment_hold_tlcs(hash).len() == 1).await;
    payee.cancel_invoice(&hash);
    payer.wait_until_failed(hash).await;
    payer.wait_until_no_inflight_payments().await;
    payer.stop().await;
    let mut session = payer.store.get_payment_session(hash).unwrap();
    assert!(!session.has_outstanding_channel_work(&payer.store));
    // Replay a crash after channel delivery completed but before final
    // result notification and recovery-index cleanup.
    session.status = PaymentStatus::Failed;
    payer.store.insert_payment_session(session);
    let attempt = payer.store.get_attempts(hash).pop().unwrap();
    payer.store.put(
        [
            &[ATTEMPT_CHANNEL_INDEX_PREFIX],
            attempt.first_hop_channel_outpoint().unwrap().as_slice(),
            hash.as_ref(),
            &attempt.id.to_le_bytes(),
        ]
        .concat(),
        [],
    );
    payer.start().await;
    payer.wait_until_failed(hash).await;
    payer.wait_until_no_inflight_payments().await;
    assert!(payer
        .store
        .get_payment_hashes_with_channel_index()
        .is_empty());
    assert_eq!(
        payer.store.get_attempts(hash)[0].tried_times,
        attempt.tried_times
    );
}

#[tokio::test]
async fn test_legacy_failed_payment_with_live_tlc_recovers_without_dispatch() {
    use fiber_store::backend::StorageBackend;
    let (mut payer, mut payee, _) =
        create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    let preimage = gen_rand_sha256_hash();
    let invoice = payee.build_basic_invoice(1000, preimage);
    let hash = *invoice.payment_hash();
    payee.insert_invoice(invoice.clone(), None);
    payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
    payer.wait_until_inflight(hash).await;
    wait_until_timeout(5000, || payee.store.get_payment_hold_tlcs(hash).len() == 1).await;
    let attempts = payer.store.get_attempts(hash);
    payer.stop().await;
    let mut legacy = payer.store.get_payment_session(hash).unwrap();
    legacy.set_failed_status("old stop-before-final-outcome behavior");
    payer.store.insert_payment_session(legacy);
    assert_eq!(
        payer
            .store
            .get_payment_session(hash)
            .unwrap()
            .effective_status(&payer.store),
        PaymentStatus::Inflight
    );
    assert!(payer
        .store
        .get_payment_sessions_with_status(PaymentStatus::Inflight)
        .iter()
        .any(|session| session.payment_hash() == hash));
    payer.start().await;
    let key = [
        &[fiber_types::schema::PAYMENT_SESSION_PREFIX],
        hash.as_ref(),
    ]
    .concat();
    wait_until_timeout(5000, || {
        let session: PaymentSession =
            bincode::deserialize(&payer.store.get(&key).unwrap()).unwrap();
        !session.can_retry()
    })
    .await;
    payer.connect_to(&mut payee).await;
    payer.retry_send_payment(hash, Some(attempts[0].id)).await;
    payee.settle_invoice(&hash, preimage).await.unwrap();
    payer.wait_until_payment_finished(hash).await;
    payer.wait_until_no_inflight_payments().await;
    let final_attempts = payer.store.get_attempts(hash);
    assert_eq!(final_attempts.len(), attempts.len());
    assert_eq!(final_attempts[0].tried_times, attempts[0].tried_times);
}

#[tokio::test]
async fn test_startup_does_not_read_completed_payment_history() {
    use fiber_store::backend::StorageBackend;
    use fiber_types::schema::{ATTEMPT_PREFIX, PAYMENT_SESSION_PREFIX};

    let (mut payer, payee, _) =
        create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    let hash = payer
        .send_payment_keysend(&payee, 1000, false)
        .await
        .unwrap()
        .payment_hash;
    payer.wait_until_payment_finished(hash).await;
    payer.wait_until_no_inflight_payments().await;
    let attempt = payer.store.get_attempts(hash).pop().unwrap();
    payer.stop().await;

    // Unreadable sentinels make any scan of completed sessions or attempts fail.
    // Their wake-up indexes have already been cleared by normal completion.
    payer
        .store
        .put([&[PAYMENT_SESSION_PREFIX], hash.as_ref()].concat(), []);
    payer.store.put(
        [&[ATTEMPT_PREFIX], hash.as_ref(), &attempt.id.to_le_bytes()].concat(),
        [],
    );
    tokio::time::timeout(Duration::from_secs(5), payer.start())
        .await
        .expect("startup must not load completed payment history");
    assert_eq!(payer.get_inflight_payment_count().await, 0);
}

#[tokio::test]
async fn test_startup_recovers_trampoline_success_without_attempt_index() {
    assert_startup_recovers_trampoline_result_without_attempt_index(true).await;
}

#[tokio::test]
async fn test_startup_recovers_trampoline_failure_without_attempt_index() {
    assert_startup_recovers_trampoline_result_without_attempt_index(false).await;
}

async fn assert_startup_recovers_trampoline_result_without_attempt_index(success: bool) {
    init_tracing();
    let (mut upstream, mut relay, channel) =
        create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    let relay_balance = relay.get_local_balance_from_channel(channel);
    let preimage = gen_rand_sha256_hash();
    let invoice = relay.build_basic_invoice(1000, preimage);
    let hash = *invoice.payment_hash();
    relay.insert_invoice(invoice.clone(), None);
    upstream
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
    wait_until_timeout(5000, || {
        relay
            .get_channel_actor_state(channel)
            .tlc_state
            .received_tlcs
            .tlcs
            .iter()
            .any(|tlc| {
                tlc.payment_hash == hash
                    && tlc.inbound_status() == fiber_types::InboundTlcStatus::Committed
            })
    })
    .await;
    relay.stop().await;
    let tlc = relay
        .get_channel_actor_state(channel)
        .tlc_state
        .received_tlcs
        .tlcs
        .iter()
        .find(|tlc| tlc.payment_hash == hash)
        .unwrap()
        .clone();

    // Model the crash after downstream completion/index cleanup but before
    // delivering the result to the still-pending upstream TLC.
    let target = gen_rand_fiber_public_key();
    let request = SendPaymentDataBuilder::new(target, 1000, hash)
        .max_fee_amount(Some(1000))
        .trampoline_context(Some(TrampolineContext {
            previous_tlcs: vec![PrevTlcInfo::new_with_shared_secret(
                channel,
                tlc.id(),
                0,
                tlc.shared_secret,
            )],
            hash_algorithm: tlc.hash_algorithm,
            ..Default::default()
        }))
        .build()
        .unwrap();
    let mut session = fiber_types::PaymentSession::new_session(&relay.store, request, 1);
    if success {
        let mut attempt = session.new_attempt(
            1,
            relay.pubkey,
            target,
            vec![PaymentHopData {
                amount: 1000,
                ..Default::default()
            }],
        );
        attempt.set_success_status();
        attempt.preimage = Some(preimage);
        relay.store.insert_attempt(attempt);
        session.set_success_status();
    } else {
        session.set_failed_status("downstream route failed");
    }
    relay.store.insert_payment_session(session);
    relay.store.clear_attempts_channel_index(hash);
    assert!(relay
        .store
        .get_payment_hashes_with_channel_index()
        .is_empty());
    relay.start().await;
    upstream.connect_to(&mut relay).await;
    if success {
        upstream.wait_until_success(hash).await;
        upstream.wait_until_payment_finished(hash).await;
    } else {
        upstream.wait_until_failed(hash).await;
    }
    upstream.wait_until_no_inflight_payments().await;
    // TLCs may already be garbage collected after reestablishment; assert the
    // durable outcome and balance instead of sampling a removal in progress.
    wait_until_timeout(5000, || {
        relay.get_local_balance_from_channel(channel)
            == relay_balance + if success { 1000 } else { 0 }
    })
    .await;
}

#[tokio::test]
async fn test_payer_preimage_succeeds_before_tlc_finishes_after_restart() {
    init_tracing();
    let (mut payer, mut payee, channel) =
        create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    let preimage = gen_rand_sha256_hash();
    let invoice = payee.build_basic_invoice(1000, preimage);
    let hash = *invoice.payment_hash();
    payee.insert_invoice(invoice.clone(), None);
    payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
    wait_until_timeout(5000, || {
        payee.store.get_payment_hold_tlcs(hash).len() == 1
            && payee
                .get_channel_actor_state(channel)
                .tlc_state
                .received_tlcs
                .tlcs
                .iter()
                .any(|tlc| tlc.inbound_status() == fiber_types::InboundTlcStatus::Committed)
    })
    .await;
    payee
        .hold_next_fiber_messages(
            payer.pubkey,
            channel,
            TestFiberMessageKind::CommitmentOrAck,
            16,
        )
        .await;
    payee.settle_invoice(&hash, preimage).await.unwrap();
    payee.wait_for_held_fiber_messages(1).await;
    tokio::time::timeout(Duration::from_secs(5), payer.wait_until_success(hash))
        .await
        .expect("the valid preimage establishes success before the held commitment");
    let session = payer.get_payment_session(hash).unwrap();
    assert_eq!(session.payment_preimage(), Some(preimage));
    assert!(session.attempts().any(|attempt| attempt.is_inflight()));
    assert!(session.has_pending_payment_work(&payer.store));
    assert_eq!(payer.get_inflight_payment_count().await, 1);

    payer.stop().await;
    // Replay the crash window after channel persistence but before the payer observed its proof.
    let mut unobserved_attempt = session.attempts().next().unwrap().clone();
    unobserved_attempt.preimage = None;
    payer.store.insert_attempt(unobserved_attempt);
    let mut unobserved_session = session;
    unobserved_session.status = PaymentStatus::Inflight;
    payer.store.insert_payment_session(unobserved_session);
    // Messages held on the old connection are lost. Reestablishment replays its own intents.
    payee.discard_held_fiber_messages().await;
    payer.start().await;
    tokio::time::timeout(Duration::from_secs(5), payer.wait_until_success(hash))
        .await
        .expect("startup must recover the channel proof before resuming old work");
    assert_eq!(
        payer.get_payment_result(hash).await.status,
        PaymentStatus::Success
    );
    payer.connect_to(&mut payee).await;
    tokio::time::timeout(
        Duration::from_secs(15),
        payer.wait_until_payment_finished(hash),
    )
    .await
    .expect("the existing TLC must finish after reestablishment");
    payer.wait_until_no_inflight_payments().await;
    assert_eq!(payer.get_payment_session(hash).unwrap().attempts_count(), 1);
}

#[cfg(feature = "watchtower")]
fn insert_onchain_preimage<S: WatchtowerStore + ChannelActorStateStore>(
    store: &S,
    channel_id: &Hash256,
    payment_hash: Hash256,
    preimage: Hash256,
) {
    let channel_state = store
        .get_channel_actor_state(channel_id)
        .expect("channel state exists");
    let tlc = channel_state
        .tlc_state
        .all_tlcs()
        .find(|tlc| tlc.payment_hash == payment_hash)
        .expect("TLC with payment hash exists");
    store.insert_watch_preimage(fiber_types::NodeId::local(), payment_hash, preimage);
    store.insert_onchain_tlc_settlement(
        &fiber_types::NodeId::local(),
        channel_id,
        tlc.tlc_id,
        OnChainTlcSettlement {
            payment_hash,
            hash_algorithm: tlc.hash_algorithm,
            preimage: Some(preimage),
            tx_hash: gen_rand_sha256_hash(),
            tlc_index: 0,
        },
    );
}

struct RemoveTlcFailEventFixture {
    node: NetworkNode,
    _peers: Vec<NetworkNode>,
    payment_hash: Hash256,
    attempt_id: u64,
    shared_secrets: Vec<[u8; 32]>,
    node_b: Pubkey,
    node_c: Pubkey,
    channel_ab: OutPoint,
    channel_bc: OutPoint,
    channel_cd: OutPoint,
}

async fn setup_remove_tlc_fail_event_fixture() -> RemoveTlcFailEventFixture {
    let (nodes, _channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((2, 3), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        4,
    )
    .await;
    let [node, node_b, node_c, node_d] = nodes.try_into().expect("4 nodes");
    let node_a = node.get_public_key();
    let node_b_pubkey = node_b.get_public_key();
    let node_c_pubkey = node_c.get_public_key();
    let node_d_pubkey = node_d.get_public_key();
    let amount = 700;
    let hold_preimage = gen_rand_sha256_hash();
    let hold_invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(amount))
        .payment_preimage(hold_preimage)
        .payee_pub_key(node_d_pubkey.into())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_d.private_key.0))
        .expect("build hold invoice");
    node_d.insert_invoice(hold_invoice.clone(), None);

    let payment_hash = *hold_invoice.payment_hash();
    let payment = node
        .send_payment(SendPaymentCommand {
            amount: Some(amount),
            max_fee_rate: Some(1000),
            invoice: Some(hold_invoice.to_string()),
            ..Default::default()
        })
        .await
        .expect("send payment to hold invoice");
    assert_eq!(payment.payment_hash, payment_hash);
    node.wait_until_inflight(payment_hash).await;

    let session = node
        .get_payment_session(payment_hash)
        .expect("payment session exists");
    let attempts = session.attempts().cloned().collect::<Vec<_>>();
    assert_eq!(attempts.len(), 1);
    let attempt = attempts.into_iter().next().expect("payment attempt exists");
    assert!(attempt.is_inflight());
    let attempt_id = attempt.id;

    let route_nodes = &attempt.route.nodes;
    assert_eq!(
        route_nodes
            .iter()
            .map(|node| node.pubkey)
            .collect::<Vec<_>>(),
        vec![node_a, node_b_pubkey, node_c_pubkey, node_d_pubkey]
    );
    let hops_pubkeys: Vec<PublicKey> = attempt
        .hops_public_keys()
        .iter()
        .map(|key| PublicKey::from_slice(&key.0).expect("valid pubkey"))
        .collect();
    let shared_secrets = OnionSharedSecretIter::new(
        hops_pubkeys.iter(),
        SecretKey::from_slice(&attempt.session_key).unwrap(),
        SECP256K1,
    )
    .collect::<Result<Vec<_>, _>>()
    .expect("valid shared secrets");

    let channel_ab = route_nodes[0].channel_outpoint.clone();
    let channel_bc = route_nodes[1].channel_outpoint.clone();
    let channel_cd = route_nodes[2].channel_outpoint.clone();

    RemoveTlcFailEventFixture {
        node,
        _peers: vec![node_b, node_c, node_d],
        payment_hash,
        attempt_id,
        shared_secrets,
        node_b: node_b_pubkey,
        node_c: node_c_pubkey,
        channel_ab,
        channel_bc,
        channel_cd,
    }
}

async fn send_remove_tlc_fail_event(fixture: &RemoveTlcFailEventFixture, packet: TlcErrPacket) {
    fixture
        .node
        .network_actor
        .send_message(NetworkActorMessage::new_event(
            FiberActorEvent::TlcRemoveReceived(
                fixture.payment_hash.into(),
                Some(fixture.attempt_id),
                RemoveTlcReason::RemoveTlcFail(packet),
                None,
            ),
        ))
        .expect("network actor alive");

    wait_until_timeout(10_000, || {
        fixture
            .node
            .get_payment_session(fixture.payment_hash)
            .is_some_and(|session| {
                session
                    .attempts()
                    .any(|attempt| attempt.id == fixture.attempt_id && attempt.last_error.is_some())
            })
    })
    .await;
}

fn failed_history_outpoints(fixture: &RemoveTlcFailEventFixture) -> HashSet<OutPoint> {
    fixture
        .node
        .store
        .get_payment_history_results()
        .into_iter()
        .filter_map(|(outpoint, _direction, result)| (result.fail_time != 0).then_some(outpoint))
        .collect()
}

fn test_payment_session(request: SendPaymentData, now: u64) -> PaymentSession {
    PaymentSession {
        request,
        last_error: None,
        last_error_code: None,
        try_limit: 3,
        status: PaymentStatus::Created,
        created_at: now,
        last_updated_at: now,
        cached_attempts: vec![],
    }
}

fn test_attempt(
    id: u64,
    payment_hash: Hash256,
    source: Pubkey,
    target: Pubkey,
    route_hops: Vec<PaymentHopData>,
    now: u64,
) -> Attempt {
    Attempt {
        upstream_tlc_key: None,
        id,
        hash: payment_hash,
        try_limit: 3,
        tried_times: 1,
        payment_hash,
        route: SessionRoute::new(source, target, &route_hops),
        route_hops,
        session_key: [0; 32],
        preimage: None,
        created_at: now,
        last_updated_at: now,
        last_error: None,
        status: AttemptStatus::Created,
    }
}

#[test]
fn test_sender_side_trampoline_retry_does_not_reuse_visible_route_amount() {
    init_tracing();

    let final_amount = 1000;
    let amount_to_trampoline = 1200;
    let source = gen_rand_fiber_public_key();
    let trampoline = gen_rand_fiber_public_key();
    let target = gen_rand_fiber_public_key();
    let payment_hash = gen_rand_sha256_hash();
    let request = SendPaymentDataBuilder::new(target, final_amount, payment_hash)
        .max_fee_amount(Some(amount_to_trampoline - final_amount))
        .trampoline_hops(Some(vec![trampoline]))
        .build()
        .expect("valid trampoline payment request");

    let now = now_timestamp_as_millis_u64();
    let route_hops = vec![
        PaymentHopData {
            amount: amount_to_trampoline,
            expiry: now + DEFAULT_FINAL_TLC_EXPIRY_DELTA,
            hash_algorithm: HashAlgorithm::CkbHash,
            funding_tx_hash: gen_rand_sha256_hash(),
            next_hop: Some(trampoline),
            ..Default::default()
        },
        PaymentHopData {
            amount: amount_to_trampoline,
            expiry: now + DEFAULT_FINAL_TLC_EXPIRY_DELTA,
            hash_algorithm: HashAlgorithm::CkbHash,
            ..Default::default()
        },
    ];
    let mut attempt = Attempt {
        upstream_tlc_key: None,
        id: 1,
        hash: payment_hash,
        try_limit: 3,
        tried_times: 1,
        payment_hash,
        route: SessionRoute::new(source, target, &route_hops),
        route_hops,
        session_key: [0; 32],
        preimage: None,
        created_at: now,
        last_updated_at: now,
        last_error: Some("temporary trampoline failure".to_string()),
        status: AttemptStatus::Retrying,
    };
    assert_eq!(attempt.route.receiver_amount(), amount_to_trampoline);

    let mut session = PaymentSession {
        request,
        last_error: None,
        last_error_code: None,
        try_limit: 3,
        status: PaymentStatus::Created,
        created_at: now,
        last_updated_at: now,
        cached_attempts: vec![attempt.clone()],
    };
    assert_eq!(attempt.route.receiver_amount(), amount_to_trampoline);
    assert_eq!(session.remain_amount(), 0);
    assert_eq!(
        session
            .remain_amount()
            .checked_add(attempt.route.receiver_amount()),
        Some(amount_to_trampoline)
    );
    assert_eq!(session.retry_amount(&attempt), Some(final_amount));
    assert_eq!(session.remain_fee_amount(), Some(0));
    assert_eq!(
        session.retry_fee_amount(&attempt),
        session.request.max_fee_amount
    );

    attempt.set_success_status();
    session.cached_attempts = vec![attempt];
    assert_eq!(session.calc_payment_status(), PaymentStatus::Success);
}

#[test]
fn test_retry_fee_budget_keeps_other_attempts_reserved() {
    let source = gen_rand_fiber_public_key();
    let target = gen_rand_fiber_public_key();
    let payment_hash = gen_rand_sha256_hash();
    let now = now_timestamp_as_millis_u64();
    let request = SendPaymentDataBuilder::new(target, 1000, payment_hash)
        .max_fee_amount(Some(100))
        .allow_mpp(true)
        .max_parts(Some(4))
        .build()
        .unwrap();
    let mut retry = test_attempt(
        1,
        payment_hash,
        source,
        target,
        vec![
            PaymentHopData {
                amount: 400,
                next_hop: Some(target),
                ..Default::default()
            },
            PaymentHopData {
                amount: 350,
                ..Default::default()
            },
        ],
        now,
    );
    retry.status = AttemptStatus::Retrying;
    retry.route.nodes[0].amount = 400;
    let mut other = retry.clone();
    other.id = 2;
    other.route.nodes[0].amount = 660;
    other.route.nodes.last_mut().unwrap().amount = 650;
    let mut session = test_payment_session(request, now);
    for status in [AttemptStatus::Inflight, AttemptStatus::Success] {
        other.status = status;
        session.cached_attempts = vec![retry.clone(), other.clone()];
        assert_eq!(session.remain_fee_amount(), Some(40));
        assert_eq!(session.retry_fee_amount(&retry), Some(90));
        assert_eq!(session.cached_attempts.len(), 2);
    }
}

#[test]
fn test_sender_side_trampoline_with_mpp_invoice_stays_single_attempt() {
    init_tracing();

    let final_amount = 1000;
    let amount_to_trampoline = 1200;
    let source = gen_rand_fiber_public_key();
    let trampoline = gen_rand_fiber_public_key();
    let target = gen_rand_fiber_public_key();
    let payment_hash = gen_rand_sha256_hash();
    let request = SendPaymentDataBuilder::new(target, final_amount, payment_hash)
        .max_fee_amount(Some(amount_to_trampoline - final_amount))
        .allow_mpp(true)
        .max_parts(Some(4))
        .trampoline_hops(Some(vec![trampoline]))
        .build()
        .expect("valid sender-side trampoline MPP payment request");

    assert!(request.allow_mpp());
    assert!(request.use_trampoline_routing());

    let now = now_timestamp_as_millis_u64();
    let route_hops = vec![
        PaymentHopData {
            amount: amount_to_trampoline,
            expiry: now + DEFAULT_FINAL_TLC_EXPIRY_DELTA,
            hash_algorithm: HashAlgorithm::CkbHash,
            funding_tx_hash: gen_rand_sha256_hash(),
            next_hop: Some(trampoline),
            ..Default::default()
        },
        PaymentHopData {
            amount: amount_to_trampoline,
            expiry: now + DEFAULT_FINAL_TLC_EXPIRY_DELTA,
            hash_algorithm: HashAlgorithm::CkbHash,
            ..Default::default()
        },
    ];
    let attempt = test_attempt(1, payment_hash, source, target, route_hops, now);
    let mut session = test_payment_session(request, now);

    assert_eq!(session.max_parts(), 1);
    assert!(session.allow_more_attempts());

    session.append_attempt(attempt.clone());

    assert_eq!(session.attempts_count(), 1);
    assert_eq!(session.remain_amount(), 0);
    assert_eq!(session.retry_amount(&attempt), Some(final_amount));
    assert!(!session.allow_more_attempts());
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn test_retry_preserves_settled_mpp_attempts() {
    init_tracing();
    let (store, _dir) = generate_store();
    let now = now_timestamp_as_millis_u64();
    let source = gen_rand_fiber_public_key();
    let target = gen_rand_fiber_public_key();
    let payment_hash = gen_rand_sha256_hash();
    let invoice_amount = 1_000;
    let settled_amount = 300;

    let payment_data = SendPaymentDataBuilder::new(target, invoice_amount, payment_hash)
        .max_fee_amount(Some(50))
        .allow_mpp(true)
        .max_parts(Some(4))
        .build()
        .expect("valid payment data");

    let route_hops = |amount: u128| {
        vec![PaymentHopData {
            amount,
            expiry: now + 100_000,
            hash_algorithm: HashAlgorithm::CkbHash,
            funding_tx_hash: gen_rand_sha256_hash(),
            ..Default::default()
        }]
    };

    // Generation 1: one MPP part settled, the rest failed and exhausted the
    // session retry budget.
    let mut settled = test_attempt(
        1,
        payment_hash,
        source,
        target,
        route_hops(settled_amount),
        now,
    );
    settled.preimage = Some(gen_rand_sha256_hash());
    settled.set_success_status();

    let mut failed = Vec::new();
    for id in 2..=4 {
        let mut attempt = test_attempt(id, payment_hash, source, target, route_hops(250), now);
        attempt.tried_times = 4;
        attempt.set_failed_status("malicious recipient failed remaining part", false);
        failed.push(attempt);
    }

    let mut session = test_payment_session(payment_data.clone(), now);
    session.try_limit = 12;
    session.cached_attempts.push(settled.clone());
    for attempt in &failed {
        session.cached_attempts.push(attempt.clone());
    }
    assert_eq!(session.remain_amount(), invoice_amount - settled_amount);
    session.set_failed_status("Can not send payment with limited attempts");
    store.insert_payment_session(session);
    store.insert_attempt(settled);
    for attempt in failed {
        store.insert_attempt(attempt);
    }

    // Retry cleanup must keep the settled part, otherwise the rebuilt session
    // forgets that 300 of 1000 was already delivered and re-dispatches the full
    // invoice amount.
    store.delete_unsettled_attempts(payment_hash);

    let rebuilt = PaymentSession::new_session(&store, payment_data, 12);
    assert_eq!(rebuilt.attempts_count(), 1);
    assert_eq!(rebuilt.remain_amount(), invoice_amount - settled_amount);

    let attempts = store.get_attempts(payment_hash);
    assert_eq!(attempts.len(), 1);
    assert!(attempts[0].is_success());
    assert_eq!(attempts[0].route.receiver_amount(), settled_amount);
}

#[test]
fn test_trampoline_context_mpp_counts_each_shard_receiver_amount() {
    init_tracing();

    let total_amount = 1000;
    let first_shard_amount = 400;
    let second_shard_amount = 600;
    let source = gen_rand_fiber_public_key();
    let middle = gen_rand_fiber_public_key();
    let target = gen_rand_fiber_public_key();
    let payment_hash = gen_rand_sha256_hash();
    let trampoline_context = TrampolineContext {
        remaining_trampoline_onion: vec![1, 2, 3],
        previous_tlcs: vec![PrevTlcInfo::new_with_shared_secret(
            gen_rand_sha256_hash(),
            1,
            0,
            [0; 32],
        )],
        hash_algorithm: HashAlgorithm::CkbHash,
        max_outgoing_tlc_expiry: None,
    };
    let request = SendPaymentDataBuilder::new(target, total_amount, payment_hash)
        .max_fee_amount(Some(200))
        .allow_mpp(true)
        .max_parts(Some(2))
        .trampoline_context(Some(trampoline_context))
        .build()
        .expect("valid trampoline forwarding MPP payment request");

    assert!(request.allow_mpp());
    assert!(!request.use_trampoline_routing());
    assert!(request.trampoline_context.is_some());

    let now = now_timestamp_as_millis_u64();
    let first_attempt = test_attempt(
        1,
        payment_hash,
        source,
        target,
        vec![
            PaymentHopData {
                amount: first_shard_amount + 10,
                expiry: now + DEFAULT_FINAL_TLC_EXPIRY_DELTA,
                hash_algorithm: HashAlgorithm::CkbHash,
                funding_tx_hash: gen_rand_sha256_hash(),
                next_hop: Some(middle),
                ..Default::default()
            },
            PaymentHopData {
                amount: first_shard_amount,
                expiry: now + DEFAULT_FINAL_TLC_EXPIRY_DELTA,
                hash_algorithm: HashAlgorithm::CkbHash,
                ..Default::default()
            },
        ],
        now,
    );
    let second_attempt = test_attempt(
        2,
        payment_hash,
        source,
        target,
        vec![
            PaymentHopData {
                amount: second_shard_amount + 20,
                expiry: now + DEFAULT_FINAL_TLC_EXPIRY_DELTA,
                hash_algorithm: HashAlgorithm::CkbHash,
                funding_tx_hash: gen_rand_sha256_hash(),
                next_hop: Some(middle),
                ..Default::default()
            },
            PaymentHopData {
                amount: second_shard_amount,
                expiry: now + DEFAULT_FINAL_TLC_EXPIRY_DELTA,
                hash_algorithm: HashAlgorithm::CkbHash,
                ..Default::default()
            },
        ],
        now,
    );

    let mut session = test_payment_session(request, now);
    assert_eq!(session.max_parts(), 2);
    assert_eq!(first_attempt.route.receiver_amount(), first_shard_amount);

    session.append_attempt(first_attempt.clone());
    assert_eq!(session.remain_amount(), second_shard_amount);
    assert_eq!(session.retry_amount(&first_attempt), Some(total_amount));
    assert!(session.allow_more_attempts());

    assert_eq!(second_attempt.route.receiver_amount(), second_shard_amount);
    session.append_attempt(second_attempt);
    assert_eq!(session.remain_amount(), 0);
    assert!(!session.allow_more_attempts());
}

#[tokio::test]
async fn test_remove_tlc_fail_event_decode_fallback_does_not_record_history() {
    init_tracing();

    let fixture = setup_remove_tlc_fail_event_fixture().await;
    let packet = TlcErrPacket {
        onion_packet: vec![1, 2, 3],
    };

    send_remove_tlc_fail_event(&fixture, packet).await;

    let session = fixture
        .node
        .get_payment_session(fixture.payment_hash)
        .expect("payment session exists");
    // This injected notification does not complete the real first-hop TLC.
    // Preserve the decode-failure diagnostics without publishing final failure.
    assert_eq!(
        session.effective_status(&fixture.node.store),
        PaymentStatus::Inflight
    );
    assert!(!session.can_retry());
    assert!(session.has_outstanding_channel_work(&fixture.node.store));
    assert_eq!(
        session.last_error_code,
        Some(TlcErrorCode::InvalidOnionError)
    );
    assert!(failed_history_outpoints(&fixture).is_empty());
}

#[tokio::test]
async fn test_remove_tlc_fail_event_rejects_forged_attribution() {
    init_tracing();

    let fixture = setup_remove_tlc_fail_event_fixture().await;
    let forged_error = TlcErr::new_channel_fail(
        TlcErrorCode::PermanentChannelFailure,
        fixture.node_c,
        fixture.channel_cd.clone(),
        None,
    );
    let packet = TlcErrPacket::new(forged_error, &fixture.shared_secrets[0]);

    send_remove_tlc_fail_event(&fixture, packet).await;

    let failed_outpoints = failed_history_outpoints(&fixture);
    assert!(failed_outpoints.contains(&fixture.channel_ab));
    assert!(!failed_outpoints.contains(&fixture.channel_bc));
    assert!(!failed_outpoints.contains(&fixture.channel_cd));
}

#[tokio::test]
async fn test_remove_tlc_fail_event_records_authenticated_downstream_channel_failure() {
    init_tracing();

    let fixture = setup_remove_tlc_fail_event_fixture().await;
    let channel_error = TlcErr::new_channel_fail(
        TlcErrorCode::PermanentChannelFailure,
        fixture.node_c,
        fixture.channel_cd.clone(),
        None,
    );
    let packet = TlcErrPacket::new(channel_error, &fixture.shared_secrets[1])
        .backward(&fixture.shared_secrets[0])
        .expect("backward encrypted error");

    send_remove_tlc_fail_event(&fixture, packet).await;

    let failed_outpoints = failed_history_outpoints(&fixture);
    assert!(!failed_outpoints.contains(&fixture.channel_ab));
    assert!(!failed_outpoints.contains(&fixture.channel_bc));
    assert!(failed_outpoints.contains(&fixture.channel_cd));
}

#[tokio::test]
async fn test_remove_tlc_fail_event_first_hop_incorrect_tlc_expiry_records_reporting_channel() {
    init_tracing();

    let fixture = setup_remove_tlc_fail_event_fixture().await;
    let channel_error = TlcErr::new_channel_fail(
        TlcErrorCode::IncorrectTlcExpiry,
        fixture.node_b,
        fixture.channel_ab.clone(),
        None,
    );
    let packet = TlcErrPacket::new(channel_error, &fixture.shared_secrets[0]);

    send_remove_tlc_fail_event(&fixture, packet).await;

    let failed_outpoints = failed_history_outpoints(&fixture);
    assert!(failed_outpoints.contains(&fixture.channel_ab));
    assert!(!failed_outpoints.contains(&fixture.channel_bc));
    assert!(!failed_outpoints.contains(&fixture.channel_cd));
}

#[tokio::test]
async fn test_remove_tlc_fail_event_incorrect_tlc_expiry_records_reporting_channel() {
    init_tracing();

    let fixture = setup_remove_tlc_fail_event_fixture().await;
    let channel_error = TlcErr::new_channel_fail(
        TlcErrorCode::IncorrectTlcExpiry,
        fixture.node_c,
        fixture.channel_bc.clone(),
        None,
    );
    let packet = TlcErrPacket::new(channel_error, &fixture.shared_secrets[1])
        .backward(&fixture.shared_secrets[0])
        .expect("backward encrypted error");

    send_remove_tlc_fail_event(&fixture, packet).await;

    let failed_outpoints = failed_history_outpoints(&fixture);
    assert!(!failed_outpoints.contains(&fixture.channel_ab));
    assert!(failed_outpoints.contains(&fixture.channel_bc));
    assert!(!failed_outpoints.contains(&fixture.channel_cd));
}

#[tokio::test]
async fn test_send_payment_custom_records() {
    let (nodes, _channels) = create_n_nodes_network(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB)),
            ((0, 1), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB)),
        ],
        2,
    )
    .await;
    let [mut node_0, node_1] = nodes.try_into().expect("2 nodes");
    let source_node = &mut node_0;
    let target_pubkey = node_1.pubkey;

    let data: HashMap<_, _> = vec![
        (1, "hello".to_string().into_bytes()),
        (2, "world".to_string().into_bytes()),
    ]
    .into_iter()
    .collect();
    let custom_records = PaymentCustomRecords { data };
    let res = source_node
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(target_pubkey),
            amount: Some(10000000000),
            keysend: Some(true),
            custom_records: Some(custom_records.clone()),
            ..Default::default()
        })
        .await;

    eprintln!("res: {:?}", res);
    let payment_hash = res.unwrap().payment_hash;
    source_node.wait_until_final_status(payment_hash).await;

    assert_eq!(
        source_node.get_payment_status(payment_hash).await,
        PaymentStatus::Success
    );
    let got_custom_records = node_1
        .get_payment_custom_records(&payment_hash)
        .expect("custom records");
    assert_eq!(got_custom_records, custom_records);

    source_node.wait_until_no_inflight_payments().await;
}

#[tokio::test]
async fn test_send_payment_custom_records_with_limit_error() {
    let (nodes, _channels) = create_n_nodes_network(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB)),
            ((0, 1), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB)),
        ],
        2,
    )
    .await;
    let [mut node_0, node_1] = nodes.try_into().expect("2 nodes");
    let source_node = &mut node_0;
    let target_pubkey = node_1.pubkey;

    let long_value = "a".repeat(MAX_CUSTOM_RECORDS_SIZE + 1);
    let data: HashMap<_, _> = vec![(1, long_value.into_bytes())].into_iter().collect();
    let custom_records = PaymentCustomRecords { data };
    let res = source_node
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(target_pubkey),
            amount: Some(10000000000),
            keysend: Some(true),
            custom_records: Some(custom_records.clone()),
            ..Default::default()
        })
        .await;

    let err = res.unwrap_err().to_string();
    assert!(err.contains("custom_records encoded size"));

    // normal case
    let long_value = "a".repeat(1024);
    let data: HashMap<_, _> = vec![(1, long_value.into_bytes())].into_iter().collect();
    let custom_records = PaymentCustomRecords { data };
    let res = source_node
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(target_pubkey),
            amount: Some(10000000000),
            keysend: Some(true),
            custom_records: Some(custom_records.clone()),
            ..Default::default()
        })
        .await
        .unwrap();

    let payment_hash = res.payment_hash;
    source_node.wait_until_success(payment_hash).await;
    let got_custom_records = node_1
        .get_payment_custom_records(&payment_hash)
        .expect("custom records");
    assert_eq!(got_custom_records, custom_records);
    source_node.wait_until_no_inflight_payments().await;
}

#[tokio::test]
async fn test_send_payment_with_router_custom_records() {
    let (nodes, _channels) = create_n_nodes_network(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB)),
            ((1, 2), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB)),
        ],
        3,
    )
    .await;
    let [node_0, node_1, node_2] = nodes.try_into().expect("3 nodes");

    let router = node_0
        .build_router(BuildRouterCommand {
            amount: Some(60000000),
            hops_info: vec![
                HopRequire {
                    pubkey: node_1.pubkey,
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: node_2.pubkey,
                    channel_outpoint: None,
                },
            ],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await
        .expect("build router")
        .router_hops;

    let data: HashMap<_, _> = vec![
        (1, "hello".to_string().into_bytes()),
        (2, "world".to_string().into_bytes()),
    ]
    .into_iter()
    .collect();
    let custom_records = PaymentCustomRecords { data };
    let payment_hash = node_0
        .send_payment_with_router(SendPaymentWithRouterCommand {
            router: router.clone(),
            keysend: Some(true),
            custom_records: Some(custom_records.clone()),
            ..Default::default()
        })
        .await
        .expect("send payment with router")
        .payment_hash;
    node_0.wait_until_success(payment_hash).await;

    // The records must reach the final hop, not just be accepted by the command.
    let got_custom_records = node_2
        .get_payment_custom_records(&payment_hash)
        .expect("custom records should be delivered to the final hop");
    assert_eq!(got_custom_records, custom_records);

    node_0.wait_until_no_inflight_payments().await;

    // Router payments are subject to the same size limit as `send_payment`.
    let long_value = "a".repeat(MAX_CUSTOM_RECORDS_SIZE + 1);
    let data: HashMap<_, _> = vec![(1, long_value.into_bytes())].into_iter().collect();
    let err = node_0
        .send_payment_with_router(SendPaymentWithRouterCommand {
            router,
            keysend: Some(true),
            custom_records: Some(PaymentCustomRecords { data }),
            ..Default::default()
        })
        .await
        .expect_err("oversized custom records should be rejected");
    assert!(
        err.contains("custom_records encoded size"),
        "unexpected error: {err}"
    );
    assert_eq!(node_0.get_inflight_payment_count().await, 0);
}

#[tokio::test]
async fn test_receive_payment_rejects_oversized_custom_records() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB)),
            ((0, 1), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB)),
        ],
        2,
    )
    .await;
    let [node_0, mut node_1] = nodes.try_into().expect("2 nodes");

    let amount = 1000;
    let hash_algorithm = HashAlgorithm::Sha256;
    let payment_preimage = gen_rand_sha256_hash();
    let payment_hash: Hash256 = hash_algorithm.hash(payment_preimage).into();
    let expiry = now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA;
    let custom_records = PaymentCustomRecords {
        data: vec![(1, vec![1; MAX_CUSTOM_RECORDS_SIZE + 1])]
            .into_iter()
            .collect(),
    };

    let hops_infos = vec![
        PaymentHopData {
            amount,
            expiry,
            next_hop: Some(node_1.pubkey),
            hash_algorithm,
            ..Default::default()
        },
        PaymentHopData {
            amount,
            expiry,
            payment_preimage: Some(payment_preimage),
            hash_algorithm,
            custom_records: Some(custom_records),
            ..Default::default()
        },
    ];

    let packet = PeeledPaymentOnionPacket::create(
        node_0.get_private_key().clone(),
        hops_infos,
        Some(payment_hash.as_ref().to_vec()),
        SECP256K1,
    )
    .expect("create peeled packet");

    let add_tlc_result = ractor::call!(node_0.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::ControlFiberChannel(
            ChannelCommandWithId {
                channel_id: channels[0],
                command: ChannelCommand::AddTlc(
                    AddTlcCommand {
                        upstream_tlc_key: None,
                        amount,
                        hash_algorithm,
                        payment_hash,
                        expiry,
                        onion_packet: packet.next.clone(),
                        shared_secret: packet.shared_secret,
                        is_trampoline_hop: false,
                        previous_tlc: None,
                        attempt_id: None,
                    },
                    rpc_reply,
                ),
            },
        ))
    })
    .expect("node alive");
    assert!(add_tlc_result.is_ok());

    let target_pubkey = node_1.pubkey;
    node_1
        .expect_event(|event| match event {
            NetworkServiceEvent::DebugEvent(DebugEvent::AddTlcFailed(
                pubkey,
                failed_payment_hash,
                err,
            )) => {
                pubkey == &target_pubkey
                    && failed_payment_hash == &payment_hash
                    && err.error_code == TlcErrorCode::IncorrectOrUnknownPaymentDetails
            }
            _ => false,
        })
        .await;
    assert!(node_1.get_payment_custom_records(&payment_hash).is_none());
}

// This test will send two payments from node_0 to node_1, the first payment will run
// with dry_run, the second payment will run without dry_run. Both payments will be successful.
// But only one payment balance will be deducted from node_0.
#[tokio::test]
async fn test_send_payment_for_direct_channel_and_dry_run() {
    init_tracing();

    // from https://github.com/nervosnetwork/fiber/issues/359

    let (nodes, channels) = create_n_nodes_network(
        &[((0, 1), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB))],
        2,
    )
    .await;
    let [node_0, node_1] = nodes.try_into().expect("2 nodes");
    let channel = channels[0];
    let source_node = &node_0;

    let res = source_node
        .send_payment_keysend(&node_1, 10000000000, true)
        .await;

    eprintln!("res: {:?}", res);
    assert!(res.is_ok());

    let res = source_node
        .send_payment_keysend(&node_1, 10000000000, false)
        .await;

    eprintln!("res: {:?}", res);
    assert!(res.is_ok());
    let payment_hash = res.unwrap().payment_hash;
    source_node.wait_until_payment_finished(payment_hash).await;

    let node_0_balance = source_node.get_local_balance_from_channel(channel);
    let node_1_balance = node_1.get_local_balance_from_channel(channel);

    // A -> B: 10000000000 use the first channel
    assert_eq!(node_0_balance, 0);
    assert_eq!(node_1_balance, 10000000000);
    source_node.wait_until_no_inflight_payments().await;
}

#[tokio::test]
async fn test_send_payment_prefer_newer_channels() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB)),
            ((0, 1), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB)),
        ],
        2,
    )
    .await;
    let [mut node_0, node_1] = nodes.try_into().expect("2 nodes");
    let source_node = &mut node_0;
    let target_pubkey = node_1.pubkey;

    let res = source_node
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(target_pubkey),
            amount: Some(10000000000),
            keysend: Some(true),
            ..Default::default()
        })
        .await;

    eprintln!("res: {:?}", res);
    assert!(res.is_ok());
    let payment_hash = res.unwrap().payment_hash;
    source_node.wait_until_payment_finished(payment_hash).await;

    // We are using the second (newer) channel, so the first channel's balances are unchanged.
    let node_0_balance = source_node.get_local_balance_from_channel(channels[0]);
    let node_1_balance = node_1.get_local_balance_from_channel(channels[0]);
    assert_eq!(node_0_balance, 10000000000);
    assert_eq!(node_1_balance, 0);

    // We are using the second (newer) channel, so the second channel's balances are changed.
    let node_0_balance = source_node.get_local_balance_from_channel(channels[1]);
    let node_1_balance = node_1.get_local_balance_from_channel(channels[1]);
    assert_eq!(node_0_balance, 0);
    assert_eq!(node_1_balance, 10000000000);
    source_node.wait_until_no_inflight_payments().await;
}

#[tokio::test]
async fn test_send_payment_keysend_without_max_fee() {
    init_tracing();

    let (nodes, _channels) = create_n_nodes_network(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB)),
            ((1, 2), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB)),
        ],
        3,
    )
    .await;
    let [mut node_0, _node_1, node_2] = nodes.try_into().expect("2 nodes");
    let source_node = &mut node_0;
    let target_pubkey = node_2.pubkey;

    let res = source_node
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(target_pubkey),
            amount: Some(10000000),
            keysend: Some(true),
            dry_run: true,
            ..Default::default()
        })
        .await
        .unwrap();

    eprintln!("res: {:?}", res);

    assert_eq!(res.fee, 10000);

    let res = source_node
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(target_pubkey),
            amount: Some(10000000),
            keysend: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    let payment_hash = res.payment_hash;
    source_node.wait_until_payment_finished(payment_hash).await;
    let payment = source_node.get_payment_result(payment_hash).await;

    eprintln!("payment info: {:?}", payment);
}

#[tokio::test]
async fn test_send_payment_prefer_channels_with_larger_balance() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            // These two channels have the same overall capacity, but the second channel has more balance for node_0.
            (
                (0, 1),
                (MIN_RESERVED_CKB + 5000000000, MIN_RESERVED_CKB + 5000000000),
            ),
            ((0, 1), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB)),
        ],
        2,
    )
    .await;
    let [mut node_0, node_1] = nodes.try_into().expect("2 nodes");
    let source_node = &mut node_0;
    let target_pubkey = node_1.pubkey;

    let res = source_node
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(target_pubkey),
            amount: Some(5000000000),
            keysend: Some(true),
            ..Default::default()
        })
        .await;

    eprintln!("res: {:?}", res);
    assert!(res.is_ok());
    let payment_hash = res.unwrap().payment_hash;
    source_node.wait_until_payment_finished(payment_hash).await;

    // We are using the second channel (with larger balance), so the first channel's balances are unchanged.
    let node_0_balance = source_node.get_local_balance_from_channel(channels[0]);
    let node_1_balance = node_1.get_local_balance_from_channel(channels[0]);
    assert_eq!(node_0_balance, 5000000000);
    assert_eq!(node_1_balance, 5000000000);

    // We are using the second channel (with larger balance), so the second channel's balances are changed.
    let node_0_balance = source_node.get_local_balance_from_channel(channels[1]);
    let node_1_balance = node_1.get_local_balance_from_channel(channels[1]);
    assert_eq!(node_0_balance, 5000000000);
    assert_eq!(node_1_balance, 5000000000);
    source_node.wait_until_no_inflight_payments().await;
}

#[tokio::test]
async fn test_send_payment_with_tool_large_fee_and_amount() {
    init_tracing();

    let (nodes, _channels) =
        create_n_nodes_network(&[((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT))], 2).await;
    let [node_0, node_1] = nodes.try_into().expect("2 nodes");
    let target_pubkey = node_1.pubkey;

    let res = node_0
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(target_pubkey),
            amount: Some(1),
            max_fee_amount: Some(u128::MAX),
            keysend: Some(true),
            ..Default::default()
        })
        .await;

    // will succeed because of default max_fee_rate is 0.5%
    assert!(res.is_ok());
    let payment_hash = res.unwrap().payment_hash;
    node_0.wait_until_success(payment_hash).await;
}

#[tokio::test]
async fn test_send_payment_fee_rate() {
    init_tracing();
    let [mut node_0, mut node_1, mut node_2] = NetworkNode::new_n_interconnected_nodes().await;

    let (_new_channel_id, funding_tx_hash_0) = establish_channel_between_nodes(
        &mut node_0,
        &mut node_1,
        ChannelParameters {
            public: true,
            node_a_funding_amount: MIN_RESERVED_CKB + 1_000_000_000,
            node_b_funding_amount: MIN_RESERVED_CKB,
            a_tlc_fee_proportional_millionths: Some(1_000_000),
            b_tlc_fee_proportional_millionths: Some(2_000_000),
            ..Default::default()
        },
    )
    .await;
    let funding_tx_0 = node_0
        .get_transaction_view_from_hash(funding_tx_hash_0)
        .await
        .expect("get funding tx");
    node_2.submit_tx(funding_tx_0).await;

    let (_new_channel_id, funding_tx_hash_1) = establish_channel_between_nodes(
        &mut node_1,
        &mut node_2,
        ChannelParameters {
            public: true,
            node_a_funding_amount: MIN_RESERVED_CKB + 1_000_000_000,
            node_b_funding_amount: MIN_RESERVED_CKB,
            a_tlc_fee_proportional_millionths: Some(3_000_000),
            b_tlc_fee_proportional_millionths: Some(4_000_000),
            ..Default::default()
        },
    )
    .await;
    let funding_tx_1 = node_1
        .get_transaction_view_from_hash(funding_tx_hash_1)
        .await
        .expect("get funding tx");
    node_0.submit_tx(funding_tx_1).await;

    let res = node_0
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(node_2.pubkey),
            amount: Some(10_000_000),
            keysend: Some(true),
            // use a high max fee rate to make sure payment success
            max_fee_rate: Some(5000),
            ..Default::default()
        })
        .await;
    assert!(res.is_ok(), "Send payment failed: {:?}", res);
    let res = res.unwrap();
    assert!(res.fee > 0);
    let nodes = &res.routers[0].nodes;
    assert_eq!(nodes.len(), 3);
    assert_eq!(nodes[2].amount, 10_000_000);
    assert_eq!(nodes[1].amount, 10_000_000);
    // The fee is 10_000_000 * 3_000_000 (fee rate) / 1_000_000 = 30_000_000
    assert_eq!(nodes[0].amount, 40_000_000);
    let payment_hash = res.payment_hash;
    node_0.wait_until_success(payment_hash).await;
    node_0.wait_until_no_inflight_payments().await;

    let res = node_2
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(node_0.pubkey),
            amount: Some(1_000_000),
            keysend: Some(true),
            // use a high max fee rate to make sure payment success
            max_fee_rate: Some(5000),
            ..Default::default()
        })
        .await;
    assert!(res.is_ok(), "Send payment failed: {:?}", res);
    let res = res.unwrap();
    assert!(res.fee > 0);
    let nodes = &res.routers[0].nodes;
    assert_eq!(nodes.len(), 3);
    assert_eq!(nodes[2].amount, 1_000_000);
    assert_eq!(nodes[1].amount, 1_000_000);
    // The fee is 1_000_000 * 2_000_000 (fee rate) / 1_000_000 = 2_000_000
    assert_eq!(nodes[0].amount, 3_000_000);

    let payment_hash = res.payment_hash;
    node_2.wait_until_success(payment_hash).await;
    node_2.wait_until_no_inflight_payments().await;
}

#[tokio::test]
async fn test_send_payment_over_private_channel() {
    async fn test(amount_to_send: u128, is_payment_ok: bool) {
        let (nodes, _channels) = create_n_nodes_network(
            &[((1, 2), (MIN_RESERVED_CKB + 20000000000, MIN_RESERVED_CKB))],
            3,
        )
        .await;
        let [mut node1, mut node2, node3] = nodes.try_into().expect("3 nodes");

        let (_new_channel_id, _funding_tx) = establish_channel_between_nodes(
            &mut node1,
            &mut node2,
            ChannelParameters {
                public: false,
                node_a_funding_amount: MIN_RESERVED_CKB + 20000000000,
                node_b_funding_amount: MIN_RESERVED_CKB,
                ..Default::default()
            },
        )
        .await;

        let source_node = &mut node1;
        let target_pubkey = node3.pubkey;

        let res = source_node
            .send_payment(SendPaymentCommand {
                target_pubkey: Some(target_pubkey),
                amount: Some(amount_to_send),
                keysend: Some(true),
                ..Default::default()
            })
            .await;

        eprintln!("res: {:?}", res);
        if is_payment_ok {
            assert!(res.is_ok());
            source_node
                .wait_until_success(res.unwrap().payment_hash)
                .await;
        } else {
            assert!(res.is_err());
        }
        source_node.wait_until_no_inflight_payments().await;
    }

    test(10000000000, true).await;
    test(30000000000, false).await;
}

#[tokio::test]
async fn test_send_payment_for_pay_self() {
    init_tracing();

    // from https://github.com/nervosnetwork/fiber/issues/362

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB)),
            ((1, 2), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB)),
            ((2, 0), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB)),
        ],
        3,
    )
    .await;
    let [node_0, node_1, node_2] = nodes.try_into().expect("3 nodes");

    let node_1_channel0_balance = node_1.get_local_balance_from_channel(channels[0]);
    let node_1_channel1_balance = node_1.get_local_balance_from_channel(channels[1]);
    let node_2_channel1_balance = node_2.get_local_balance_from_channel(channels[1]);
    let node_2_channel2_balance = node_2.get_local_balance_from_channel(channels[2]);

    // now node_0 -> node_2 will be ok only with node_1, so the fee is larger than 0
    let res = node_0.send_payment_keysend(&node_2, 60000000, true).await;

    assert!(res.unwrap().fee > 0);

    // node_0 -> node_0 will be ok for dry_run if `allow_self_payment` is true
    let res = node_0.send_payment_keysend_to_self(60000000, false).await;

    eprintln!("res: {:?}", res);
    assert!(res.is_ok());

    let res = res.unwrap();
    let payment_hash = res.payment_hash;
    node_0.wait_until_payment_finished(payment_hash).await;
    node_0
        .assert_payment_status(payment_hash, PaymentStatus::Success, Some(1))
        .await;

    let node_0_balance1 = node_0.get_local_balance_from_channel(channels[0]);
    let node_0_balance2 = node_0.get_local_balance_from_channel(channels[2]);

    assert_eq!(node_0_balance1, 10000000000 - 60000000 - res.fee);
    assert_eq!(node_0_balance2, 60000000);

    eprintln!(
        "node1 left: {:?}, right: {:?}",
        node_1.get_local_balance_from_channel(channels[0]),
        node_1.get_local_balance_from_channel(channels[1])
    );

    let node_1_new_channel0_balance = node_1.get_local_balance_from_channel(channels[0]);
    let node_1_new_channel1_balance = node_1.get_local_balance_from_channel(channels[1]);
    let node_2_new_channel1_balance = node_2.get_local_balance_from_channel(channels[1]);
    let node_2_new_channel2_balance = node_2.get_local_balance_from_channel(channels[2]);

    let node1_fee = (node_1_new_channel0_balance - node_1_channel0_balance)
        - (node_1_channel1_balance - node_1_new_channel1_balance);
    assert!(node1_fee > 0);

    let node2_fee = (node_2_new_channel1_balance - node_2_channel1_balance)
        - (node_2_channel2_balance - node_2_new_channel2_balance);
    assert!(node2_fee > 0);
    assert_eq!(node1_fee + node2_fee, res.fee);

    // node_0 -> node_2 will be ok with direct channel2,
    // since after payself this channel now have enough balance, so the fee is 0
    let res = node_0.send_payment_keysend(&node_2, 60000000, true).await;

    eprintln!("res: {:?}", res);
    assert_eq!(res.unwrap().fee, 0);
    node_0.wait_until_no_inflight_payments().await;
}

#[tokio::test]
async fn test_send_payment_for_pay_self_with_two_nodes() {
    init_tracing();

    // from https://github.com/nervosnetwork/fiber/issues/355

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB)),
            ((1, 0), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB)),
        ],
        2,
    )
    .await;
    let [node_0, node_1] = nodes.try_into().expect("2 nodes");

    let node_1_channel0_balance = node_1.get_local_balance_from_channel(channels[0]);
    let node_1_channel1_balance = node_1.get_local_balance_from_channel(channels[1]);

    // node_0 -> node_0 will be ok for dry_run if `allow_self_payment` is true
    let res = node_0.send_payment_keysend_to_self(60000000, false).await;

    eprintln!("res: {:?}", res);
    assert!(res.is_ok());

    let res = res.unwrap();
    let payment_hash = res.payment_hash;
    node_0.wait_until_payment_finished(payment_hash).await;
    node_0
        .assert_payment_status(payment_hash, PaymentStatus::Success, Some(1))
        .await;

    let node_0_balance1 = node_0.get_local_balance_from_channel(channels[0]);
    let node_0_balance2 = node_0.get_local_balance_from_channel(channels[1]);

    assert_eq!(node_0_balance1, 10000000000 - 60000000 - res.fee);
    assert_eq!(node_0_balance2, 60000000);

    let new_node_1_channel0_balance = node_1.get_local_balance_from_channel(channels[0]);
    let new_node_1_channel1_balance = node_1.get_local_balance_from_channel(channels[1]);

    let node1_fee = (new_node_1_channel0_balance - node_1_channel0_balance)
        - (node_1_channel1_balance - new_node_1_channel1_balance);
    eprintln!("fee: {:?}", res.fee);
    assert_eq!(node1_fee, res.fee);
    node_0.wait_until_no_inflight_payments().await;
}

#[cfg(not(target_arch = "wasm32"))]
#[tokio::test]
async fn test_send_payment_for_pay_self_with_invoice() {
    init_tracing();
    let (nodes, channels) = create_n_nodes_network_with_params(
        &[
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: MIN_RESERVED_CKB + 10000000000,
                    node_b_funding_amount: MIN_RESERVED_CKB,
                    ..Default::default()
                },
            ),
            (
                (1, 2),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: MIN_RESERVED_CKB + 10000000000,
                    node_b_funding_amount: MIN_RESERVED_CKB,
                    ..Default::default()
                },
            ),
            (
                (2, 0),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: MIN_RESERVED_CKB + 10000000000,
                    node_b_funding_amount: MIN_RESERVED_CKB,
                    ..Default::default()
                },
            ),
        ],
        3,
        Some(gen_rpc_config()),
    )
    .await;
    let [node_0, _node_1, _node_2] = nodes.try_into().expect("3 nodes");

    let old_node_0_balance1 = node_0.get_local_balance_from_channel(channels[0]);
    let old_node_0_balance2 = node_0.get_local_balance_from_channel(channels[2]);

    let invoice = node_0
        .gen_invoice(NewInvoiceParams {
            amount: 100,
            description: Some("test invoice".to_string()),
            expiry: None,
            ..Default::default()
        })
        .await;

    // node_0 -> node_0 will be ok for pay_self with invoice
    let res = node_0
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.invoice_address),
            allow_self_payment: true,
            max_fee_rate: Some(1000),
            ..Default::default()
        })
        .await;

    assert!(res.is_ok());

    let res = res.unwrap();
    let payment_hash = res.payment_hash;
    node_0.wait_until_payment_finished(payment_hash).await;
    let node_0_sent = old_node_0_balance1 - node_0.get_local_balance_from_channel(channels[0]);
    let node_0_received = node_0.get_local_balance_from_channel(channels[2]) - old_node_0_balance2;
    let fee = res.fee;
    assert_eq!(
        node_0_sent,
        node_0_received + fee,
        "node_0 balance should be changed by fee only"
    );
    node_0.wait_until_no_inflight_payments().await;
}

#[cfg(not(target_arch = "wasm32"))]
#[tokio::test]
async fn test_send_payment_with_normal_invoice_workflow() {
    init_tracing();
    let (nodes, _channels) = create_n_nodes_network_with_params(
        &[(
            (0, 1),
            ChannelParameters {
                public: true,
                node_a_funding_amount: HUGE_CKB_AMOUNT,
                node_b_funding_amount: HUGE_CKB_AMOUNT,
                ..Default::default()
            },
        )],
        2,
        Some(gen_rpc_config()),
    )
    .await;
    let [node_0, node_1] = nodes.try_into().expect("2 nodes");

    let invoice = node_1
        .gen_invoice(NewInvoiceParams {
            amount: 1000,
            description: Some("test invoice".to_string()),
            final_expiry_delta: Some(2048),
            ..Default::default()
        })
        .await;

    // node_0 -> node_1 will be ok for normal invoice
    let res = node_0
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.invoice_address),
            ..Default::default()
        })
        .await;

    assert!(res.is_ok());

    let res = res.unwrap();
    let payment_hash = res.payment_hash;
    node_0.wait_until_success(payment_hash).await;
    node_0.wait_until_no_inflight_payments().await;
}

#[cfg(not(target_arch = "wasm32"))]
#[tokio::test]
async fn test_send_payment_with_more_capacity_for_payself() {
    init_tracing();

    // from https://github.com/nervosnetwork/fiber/issues/362

    let (nodes, channels) = create_n_nodes_network(
        &[
            (
                (0, 1),
                (
                    MIN_RESERVED_CKB + 10000000000,
                    MIN_RESERVED_CKB + 10000000000,
                ),
            ),
            (
                (1, 2),
                (
                    MIN_RESERVED_CKB + 10000000000,
                    MIN_RESERVED_CKB + 10000000000,
                ),
            ),
            (
                (2, 0),
                (
                    MIN_RESERVED_CKB + 10000000000,
                    MIN_RESERVED_CKB + 10000000000,
                ),
            ),
        ],
        3,
    )
    .await;
    let [node_0, node_1, node_2] = nodes.try_into().expect("3 nodes");

    let node_1_channel0_balance = node_1.get_local_balance_from_channel(channels[0]);
    let node_1_channel1_balance = node_1.get_local_balance_from_channel(channels[1]);
    let node_2_channel1_balance = node_2.get_local_balance_from_channel(channels[1]);
    let node_2_channel2_balance = node_2.get_local_balance_from_channel(channels[2]);

    // node_0 -> node_0 will be ok if `allow_self_payment` is true
    let res = node_0.send_payment_keysend_to_self(60000000, false).await;

    eprintln!("res: {:?}", res);
    assert!(res.is_ok());

    // sleep for a while
    let res = res.unwrap();
    let payment_hash = res.payment_hash;
    node_0.wait_until_payment_finished(payment_hash).await;
    node_0
        .assert_payment_status(payment_hash, PaymentStatus::Success, Some(1))
        .await;

    let node_0_balance1 = node_0.get_local_balance_from_channel(channels[0]);
    let node_0_balance2 = node_0.get_local_balance_from_channel(channels[2]);

    eprintln!("fee: {:?}", res.fee);
    // for node0 pay to self, only the fee will be deducted
    assert!(node_0_balance1 + node_0_balance2 == 10000000000 + 10000000000 - res.fee);

    eprintln!(
        "node1 left: {:?}, right: {:?}",
        node_1.get_local_balance_from_channel(channels[0]),
        node_1.get_local_balance_from_channel(channels[1])
    );

    let node_1_new_channel0_balance = node_1.get_local_balance_from_channel(channels[0]);
    let node_1_new_channel1_balance = node_1.get_local_balance_from_channel(channels[1]);
    let node_2_new_channel1_balance = node_2.get_local_balance_from_channel(channels[1]);
    let node_2_new_channel2_balance = node_2.get_local_balance_from_channel(channels[2]);

    // we may route to self from
    //     node0 -> node1 -> node2 -> node0
    // or  node0 -> node2 -> node1 -> node0
    // so the assertion need to be more complex
    let node1_fee = if node_1_new_channel0_balance > node_1_channel0_balance {
        (node_1_new_channel0_balance - node_1_channel0_balance)
            - (node_1_channel1_balance - node_1_new_channel1_balance)
    } else {
        (node_1_new_channel1_balance - node_1_channel1_balance)
            - (node_1_channel0_balance - node_1_new_channel0_balance)
    };
    assert!(node1_fee > 0);

    let node2_fee = if node_2_new_channel1_balance > node_2_channel1_balance {
        (node_2_new_channel1_balance - node_2_channel1_balance)
            - (node_2_channel2_balance - node_2_new_channel2_balance)
    } else {
        (node_2_new_channel2_balance - node_2_channel2_balance)
            - (node_2_channel1_balance - node_2_new_channel1_balance)
    };
    assert_eq!(node1_fee + node2_fee, res.fee);
    node_0.wait_until_no_inflight_payments().await;
}

#[cfg(not(target_arch = "wasm32"))]
#[tokio::test]
async fn test_send_payment_with_private_channel_hints() {
    async fn test(amount_to_send: u128, is_payment_ok: bool) {
        let (nodes, _channels) = create_n_nodes_network(
            &[((0, 1), (MIN_RESERVED_CKB + 40000000000, MIN_RESERVED_CKB))],
            3,
        )
        .await;
        let [mut node1, mut node2, mut node3] = nodes.try_into().expect("3 nodes");

        let (_new_channel_id, funding_tx_hash) = establish_channel_between_nodes(
            &mut node2,
            &mut node3,
            ChannelParameters {
                public: false,
                node_a_funding_amount: MIN_RESERVED_CKB + 20000000000,
                node_b_funding_amount: MIN_RESERVED_CKB,
                ..Default::default()
            },
        )
        .await;
        let funding_tx = node2
            .get_transaction_view_from_hash(funding_tx_hash)
            .await
            .expect("get funding tx");

        let outpoint = funding_tx.output_pts_iter().next().unwrap();

        let source_node = &mut node1;
        let target_pubkey = node3.pubkey;

        let res = source_node
            .send_payment(SendPaymentCommand {
                target_pubkey: Some(target_pubkey),
                amount: Some(amount_to_send),
                keysend: Some(true),
                hop_hints: Some(vec![HopHint {
                    pubkey: node2.pubkey,
                    channel_outpoint: outpoint,
                    fee_rate: DEFAULT_TLC_FEE_PROPORTIONAL_MILLIONTHS as u64,
                    tlc_expiry_delta: DEFAULT_TLC_EXPIRY_DELTA,
                }]),
                ..Default::default()
            })
            .await;

        assert!(res.is_ok(), "Send payment failed: {:?}", res);
        let res = res.unwrap();
        let payment_hash = res.payment_hash;
        if is_payment_ok {
            source_node.wait_until_success(payment_hash).await;
        } else {
            source_node.wait_until_failed(payment_hash).await;
        }

        source_node.wait_until_no_inflight_payments().await;
    }

    test(10000000000, true).await;
    test(30000000000, false).await;
}

#[test]
fn test_send_payment_rejects_hop_hints_when_invoice_disallows() {
    let (private_key, public_key) = gen_rand_secp256k1_keypair_tuple();
    let preimage = gen_rand_sha256_hash();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_preimage(preimage)
        .payee_pub_key(public_key)
        .allow_trampoline_routing(false)
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &private_key))
        .expect("build invoice");

    let hop_hint = HopHint {
        pubkey: gen_rand_fiber_public_key(),
        channel_outpoint: OutPoint::default(),
        fee_rate: DEFAULT_TLC_FEE_PROPORTIONAL_MILLIONTHS as u64,
        tlc_expiry_delta: DEFAULT_TLC_EXPIRY_DELTA,
    };

    let err = SendPaymentData::new(
        SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            hop_hints: Some(vec![hop_hint]),
            ..Default::default()
        },
        Currency::Fibd,
    )
    .unwrap_err();

    assert!(
        err.contains("invoice does not support hop hints"),
        "unexpected error: {err}"
    );
}

#[test]
fn test_send_payment_rejects_unsigned_invoice_by_default() {
    let payee_pubkey = gen_rand_fiber_public_key();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_preimage(gen_rand_sha256_hash())
        .payee_pub_key(payee_pubkey.into())
        .build()
        .expect("build unsigned invoice");

    let err = SendPaymentData::new(
        SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            ..Default::default()
        },
        Currency::Fibd,
    )
    .unwrap_err();

    assert!(
        err.contains("invoice is not signed"),
        "unexpected error: {err}"
    );
}

#[test]
fn test_payment_builders_check_invoice_network() {
    let (private_key, public_key) = gen_rand_secp256k1_keypair_tuple();
    for expected_currency in [Currency::Fibb, Currency::Fibt, Currency::Fibd] {
        for invoice_currency in [Currency::Fibb, Currency::Fibt, Currency::Fibd] {
            let invoice = InvoiceBuilder::new(invoice_currency)
                .amount(Some(1000))
                .payment_preimage(gen_rand_sha256_hash())
                .payee_pub_key(public_key)
                .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &private_key))
                .expect("build signed invoice");
            let command = SendPaymentCommand {
                invoice: Some(invoice.to_string()),
                ..Default::default()
            };
            let router_command = SendPaymentWithRouterCommand {
                invoice: Some(invoice.to_string()),
                router: vec![RouterHop {
                    target: public_key.into(),
                    channel_outpoint: gen_rand_channel_outpoint(),
                    amount_received: 1000,
                    incoming_tlc_expiry: DEFAULT_FINAL_TLC_EXPIRY_DELTA,
                }],
                ..Default::default()
            };
            for result in [
                command.build_send_payment_data(expected_currency),
                router_command
                    .build_send_payment_data(gen_rand_fiber_public_key(), expected_currency),
            ] {
                if invoice_currency == expected_currency {
                    assert!(result.is_ok(), "matching currency rejected: {result:?}");
                } else {
                    let crate::Error::InvalidParameter(err) =
                        result.expect_err("foreign-network invoice must be rejected")
                    else {
                        panic!("expected invalid parameter error");
                    };
                    assert!(err.contains("invoice currency"), "unexpected error: {err}");
                    assert!(err.contains(&expected_currency.to_string()), "{err}");
                    assert!(err.contains(&invoice_currency.to_string()), "{err}");
                }
            }
        }
    }
}

async fn check_invoice_network_at_payment_entrypoint(with_router: bool) {
    init_tracing();
    let (nodes, channels) =
        create_n_nodes_network(&[((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT))], 2).await;
    let [payer, payee] = nodes.try_into().expect("2 nodes");
    assert_eq!(payer.fiber_config.currency(), Currency::Fibd);
    let amount = 100_000_000;
    let router = payer
        .build_router(BuildRouterCommand {
            amount: Some(amount),
            hops_info: vec![HopRequire {
                pubkey: payee.pubkey,
                channel_outpoint: None,
            }],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await
        .expect("build router")
        .router_hops;

    for currency in [Currency::Fibt, Currency::Fibb, Currency::Fibd] {
        for dry_run in [false, true] {
            let preimage = gen_rand_sha256_hash();
            let invoice = InvoiceBuilder::new(currency)
                .amount(Some(amount))
                .payment_preimage(preimage)
                .payee_pub_key(payee.pubkey.into())
                .build_with_sign(|hash| {
                    SECP256K1.sign_ecdsa_recoverable(hash, &payee.get_private_key().0)
                })
                .expect("build signed invoice");
            // A valid signature for the foreign network is essential to reproduce #1691.
            assert!(invoice.to_string().parse::<CkbInvoice>().is_ok());
            let payment_hash = *invoice.payment_hash();
            payee.insert_invoice(invoice.clone(), Some(preimage));
            let payer_balance = payer.get_local_balance_from_channel(channels[0]);
            let payee_balance = payee.get_local_balance_from_channel(channels[0]);

            let result = if with_router {
                payer
                    .send_payment_with_router(SendPaymentWithRouterCommand {
                        invoice: Some(invoice.to_string()),
                        router: router.clone(),
                        dry_run,
                        ..Default::default()
                    })
                    .await
            } else {
                payer
                    .send_payment(SendPaymentCommand {
                        invoice: Some(invoice.to_string()),
                        dry_run,
                        ..Default::default()
                    })
                    .await
            };

            if currency != Currency::Fibd {
                let err = result.expect_err("foreign-network invoice must be rejected");
                assert!(err.contains("invoice currency"), "unexpected error: {err}");
                assert!(err.contains("fibd"), "missing expected currency: {err}");
                assert!(
                    err.contains(&currency.to_string()),
                    "missing currency: {err}"
                );
            } else {
                let response = result.expect("matching-network invoice must be accepted");
                assert_eq!(response.payment_hash, payment_hash);
                if !dry_run {
                    payer.wait_until_payment_finished(payment_hash).await;
                    payer.wait_until_no_inflight_payments().await;
                    continue;
                }
            }

            assert!(payer.get_payment_session(payment_hash).is_none());
            assert_eq!(payer.get_inflight_payment_count().await, 0);
            assert_eq!(
                payer.get_local_balance_from_channel(channels[0]),
                payer_balance
            );
            assert_eq!(
                payee.get_local_balance_from_channel(channels[0]),
                payee_balance
            );
        }
    }
}

#[tokio::test]
async fn test_send_payment_checks_invoice_network() {
    check_invoice_network_at_payment_entrypoint(false).await;
}

#[tokio::test]
async fn test_send_payment_with_router_checks_invoice_network() {
    check_invoice_network_at_payment_entrypoint(true).await;
}

#[test]
fn test_send_payment_with_router_rejects_unsigned_invoice() {
    let payee_pubkey = gen_rand_fiber_public_key();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_preimage(gen_rand_sha256_hash())
        .payee_pub_key(payee_pubkey.into())
        .build()
        .expect("build unsigned invoice");
    let router = vec![RouterHop {
        target: payee_pubkey,
        channel_outpoint: gen_rand_channel_outpoint(),
        amount_received: 1000,
        incoming_tlc_expiry: DEFAULT_TLC_EXPIRY_DELTA,
    }];

    let err = SendPaymentWithRouterCommand {
        invoice: Some(invoice.to_string()),
        router,
        ..Default::default()
    }
    .build_send_payment_data(gen_rand_fiber_public_key(), Currency::Fibd)
    .unwrap_err();

    let crate::Error::InvalidParameter(message) = err else {
        panic!("unexpected error: {err}");
    };
    assert!(
        message.contains("invoice is not signed"),
        "unexpected error: {message}"
    );
}

#[tokio::test]
async fn test_send_payment_with_too_large_hop_hint_fee_rate() {
    init_tracing();
    let (nodes, _channels) =
        create_n_nodes_network(&[((0, 1), (u64::MAX as u128 / 3, MIN_RESERVED_CKB))], 3).await;
    let [mut node1, mut node2, mut node3] = nodes.try_into().expect("3 nodes");

    let (_new_channel_id, funding_tx_hash) = establish_channel_between_nodes(
        &mut node2,
        &mut node3,
        ChannelParameters {
            public: false,
            node_a_funding_amount: u64::MAX as u128 / 3,
            node_b_funding_amount: MIN_RESERVED_CKB,
            ..Default::default()
        },
    )
    .await;
    let funding_tx = node2
        .get_transaction_view_from_hash(funding_tx_hash)
        .await
        .expect("get funding tx");

    let outpoint = funding_tx.output_pts_iter().next().unwrap();

    let source_node = &mut node1;
    let target_pubkey = node3.pubkey;

    let res = source_node
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(target_pubkey),
            amount: Some((u64::MAX / 4) as u128),
            keysend: Some(true),
            hop_hints: Some(vec![HopHint {
                pubkey: node2.pubkey,
                channel_outpoint: outpoint,
                fee_rate: u64::MAX, // too large fee rate
                tlc_expiry_delta: DEFAULT_TLC_EXPIRY_DELTA,
            }]),
            ..Default::default()
        })
        .await;

    assert!(res.is_err(), "Expect send payment failed: {:?}", res);
    assert!(res.unwrap_err().to_string().contains("no path found"));
    assert_eq!(source_node.get_inflight_payment_count().await, 0);
}

#[tokio::test]
async fn test_send_payment_hophint_for_middle_channels_does_not_work() {
    let (nodes, _channels) = create_n_nodes_network(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 40000000000, MIN_RESERVED_CKB)),
            ((2, 3), (MIN_RESERVED_CKB + 40000000000, MIN_RESERVED_CKB)),
        ],
        4,
    )
    .await;
    let [node1, mut node2, mut node3, node4] = nodes.try_into().expect("4 nodes");

    // create a private channel between node2 and node3
    let (_new_channel_id, funding_tx_hash) = establish_channel_between_nodes(
        &mut node2,
        &mut node3,
        ChannelParameters {
            public: false,
            node_a_funding_amount: MIN_RESERVED_CKB + 20000000000,
            node_b_funding_amount: MIN_RESERVED_CKB,
            ..Default::default()
        },
    )
    .await;
    let funding_tx = node2
        .get_transaction_view_from_hash(funding_tx_hash)
        .await
        .expect("get funding tx");

    let private_channel_outpoint = funding_tx.output_pts_iter().next().unwrap();

    let res = node1
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(node4.pubkey),
            amount: Some(10000000000),
            keysend: Some(true),
            hop_hints: Some(vec![HopHint {
                pubkey: node2.pubkey,
                channel_outpoint: private_channel_outpoint.clone(),
                fee_rate: DEFAULT_TLC_FEE_PROPORTIONAL_MILLIONTHS as u64,
                tlc_expiry_delta: DEFAULT_TLC_EXPIRY_DELTA,
            }]),
            ..Default::default()
        })
        .await;

    assert!(res.is_ok(), "Send payment failed: {:?}", res);
    let res = res.unwrap();

    // the router is wrong with node1 -> node2 -> node4
    // the second channel is private_channel_outpoint
    assert_eq!(
        res.routers[0].nodes[1].channel_outpoint,
        private_channel_outpoint
    );
    let payment_hash = res.payment_hash;

    // this router will not payment succeeded
    wait_until_async_timeout(|| async {
        node1.get_payment_status(payment_hash).await == PaymentStatus::Failed
    })
    .await;
    let res = node1.get_payment_result(payment_hash).await;
    eprintln!("res: {:?}", res);
    assert!(res.failed_error.unwrap().contains("InvalidOnionError"));
    node1.wait_until_no_inflight_payments().await;
}

#[tokio::test]
async fn test_send_payment_hophint_for_mixed_channels_with_udt() {
    let (nodes, _channels) = create_n_nodes_network_with_params(
        &[
            (
                (0, 1),
                ChannelParameters {
                    node_a_funding_amount: HUGE_CKB_AMOUNT,
                    node_b_funding_amount: HUGE_CKB_AMOUNT,
                    public: true,
                    ..Default::default()
                },
            ),
            (
                (1, 2),
                ChannelParameters {
                    node_a_funding_amount: HUGE_CKB_AMOUNT,
                    node_b_funding_amount: HUGE_CKB_AMOUNT,
                    public: true,
                    ..Default::default()
                },
            ),
            (
                (2, 3),
                ChannelParameters {
                    node_a_funding_amount: HUGE_CKB_AMOUNT,
                    node_b_funding_amount: HUGE_CKB_AMOUNT,
                    public: true, // not a private channel
                    funding_udt_type_script: Some(Script::default()), // a UDT channel
                    ..Default::default()
                },
            ),
        ],
        4,
        None,
    )
    .await;
    let [node1, _node2, node3, node4] = nodes.try_into().expect("4 nodes");

    let channel_outpoint = node3.get_channel_outpoint(&_channels[2]).unwrap();

    let res = node1
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(node4.pubkey),
            amount: Some(10000000000),
            keysend: Some(true),
            // hop hints will be ignored because of find_path can get channel_info
            hop_hints: Some(vec![HopHint {
                pubkey: node3.pubkey,
                channel_outpoint,
                fee_rate: DEFAULT_TLC_FEE_PROPORTIONAL_MILLIONTHS as u64,
                tlc_expiry_delta: DEFAULT_TLC_EXPIRY_DELTA,
            }]),
            ..Default::default()
        })
        .await;

    assert!(res.is_err());
    assert_eq!(node1.get_inflight_payment_count().await, 0);
}

#[tokio::test]
async fn test_send_payment_with_private_channel_hints_fallback() {
    init_tracing();

    let (nodes, _channels) = create_n_nodes_network(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 40000000000, MIN_RESERVED_CKB)),
            ((1, 2), (MIN_RESERVED_CKB + 40000000000, MIN_RESERVED_CKB)),
        ],
        3,
    )
    .await;
    let [mut node1, mut node2, mut node3] = nodes.try_into().expect("3 nodes");

    let (_new_channel_id, _funding_tx_hash) = establish_channel_between_nodes(
        &mut node2,
        &mut node3,
        ChannelParameters {
            public: false,
            node_a_funding_amount: MIN_RESERVED_CKB + 20000000000,
            node_b_funding_amount: MIN_RESERVED_CKB,
            ..Default::default()
        },
    )
    .await;

    let outpoint = node2.get_channel_outpoint(&_new_channel_id).unwrap();
    let channel1_outpoint = node1.get_channel_outpoint(&_channels[0]).unwrap();
    let channel2_outpoint = node2.get_channel_outpoint(&_channels[1]).unwrap();

    debug!("channel1 outpoint: {:?}", channel1_outpoint);
    debug!("channel2 outpoint: {:?}", channel2_outpoint);
    debug!("private_channel outpoint: {:?}", outpoint);

    let source_node = &mut node1;
    let target_pubkey = node3.pubkey;

    let res = source_node
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(target_pubkey),
            amount: Some(30000000000),
            keysend: Some(true),
            allow_self_payment: true,
            custom_records: None,
            hop_hints: Some(vec![HopHint {
                pubkey: node2.pubkey,
                channel_outpoint: outpoint,
                fee_rate: DEFAULT_TLC_FEE_PROPORTIONAL_MILLIONTHS as u64,
                tlc_expiry_delta: DEFAULT_TLC_EXPIRY_DELTA,
            }]),
            ..Default::default()
        })
        .await;

    assert!(res.is_ok(), "Send payment failed: {:?}", res);
    let res = res.unwrap();
    let payment_hash = res.payment_hash;

    // the actual capacity of private channel is not enough for this payment
    // will first use the private channel, then send payment retry will fallback to public channel
    source_node.wait_until_success(payment_hash).await;
    source_node
        .assert_payment_status(payment_hash, PaymentStatus::Success, Some(2))
        .await;
    source_node.wait_until_no_inflight_payments().await;
}

#[tokio::test]
async fn test_send_payment_payself_with_private_channel_cycle() {
    init_tracing();

    let (nodes, _channels) = create_n_nodes_network(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 40000000000, MIN_RESERVED_CKB)),
            ((1, 2), (MIN_RESERVED_CKB + 40000000000, MIN_RESERVED_CKB)),
        ],
        3,
    )
    .await;
    let [mut node1, _node2, mut node3] = nodes.try_into().expect("3 nodes");

    let (_new_channel_id, funding_tx_hash) = establish_channel_between_nodes(
        &mut node3,
        &mut node1,
        ChannelParameters {
            public: false,
            node_a_funding_amount: MIN_RESERVED_CKB + 20000000000,
            node_b_funding_amount: MIN_RESERVED_CKB,
            ..Default::default()
        },
    )
    .await;
    let _funding_tx = node3
        .get_transaction_view_from_hash(funding_tx_hash)
        .await
        .expect("get funding tx");

    let source_node = &mut node1;

    let res = source_node
        .send_payment_keysend_to_self(30000000000, false)
        .await;

    assert!(res.is_err());
    assert_eq!(source_node.get_inflight_payment_count().await, 0);

    let res = source_node
        .send_payment_keysend_to_self(10000000000, false)
        .await;

    assert!(res.is_ok(), "Send payment failed: {:?}", res);
    assert_eq!(source_node.get_inflight_payment_count().await, 1);
}

#[tokio::test]
async fn test_send_payment_with_private_multiple_channel_hints_fallback() {
    init_tracing();
    let (nodes, _channels) = create_n_nodes_network(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 40000000000, MIN_RESERVED_CKB)),
            ((1, 2), (MIN_RESERVED_CKB + 40000000000, MIN_RESERVED_CKB)),
        ],
        3,
    )
    .await;
    let [mut node1, mut node2, mut node3] = nodes.try_into().expect("3 nodes");

    async fn create_channel(
        node2: &mut NetworkNode,
        node3: &mut NetworkNode,
        amount: u128,
    ) -> OutPoint {
        let (_new_channel_id, funding_tx_hash) = establish_channel_between_nodes(
            node2,
            node3,
            ChannelParameters {
                public: false,
                node_a_funding_amount: MIN_RESERVED_CKB + amount,
                node_b_funding_amount: MIN_RESERVED_CKB,
                ..Default::default()
            },
        )
        .await;
        node2
            .get_transaction_view_from_hash(funding_tx_hash)
            .await
            .expect("get funding tx")
            .output_pts_iter()
            .next()
            .unwrap()
    }

    let outpoint1 = create_channel(&mut node2, &mut node3, 20000000000).await;
    let outpoint2 = create_channel(&mut node2, &mut node3, 40000000000).await;

    let source_node = &mut node1;
    let target_pubkey = node3.pubkey;

    let res = source_node
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(target_pubkey),
            amount: Some(30000000000),
            keysend: Some(true),
            hop_hints: Some(vec![
                HopHint {
                    pubkey: node2.pubkey,
                    channel_outpoint: outpoint1,
                    fee_rate: DEFAULT_TLC_FEE_PROPORTIONAL_MILLIONTHS as u64,
                    tlc_expiry_delta: DEFAULT_TLC_EXPIRY_DELTA,
                },
                HopHint {
                    pubkey: node2.pubkey,
                    channel_outpoint: outpoint2,
                    fee_rate: DEFAULT_TLC_FEE_PROPORTIONAL_MILLIONTHS as u64,
                    tlc_expiry_delta: DEFAULT_TLC_EXPIRY_DELTA,
                },
            ]),
            ..Default::default()
        })
        .await
        .unwrap();

    let payment_hash = res.payment_hash;
    source_node.wait_until_success(payment_hash).await;
    let payment_session = source_node.get_payment_session(payment_hash).unwrap();
    assert_eq!(payment_session.retry_times(), 2);
    source_node.wait_until_no_inflight_payments().await;
}

#[tokio::test]
async fn test_send_payment_build_router_basic() {
    init_tracing();

    let (nodes, _channels) = create_n_nodes_network(
        &[
            (
                (0, 1),
                (
                    MIN_RESERVED_CKB + 10000000000,
                    MIN_RESERVED_CKB + 10000000000,
                ),
            ),
            (
                (1, 2),
                (
                    MIN_RESERVED_CKB + 10000000000,
                    MIN_RESERVED_CKB + 10000000000,
                ),
            ),
        ],
        3,
    )
    .await;
    let [node_0, node_1, node_2] = nodes.try_into().expect("3 nodes");

    let router = node_0
        .build_router(BuildRouterCommand {
            amount: None,
            hops_info: vec![HopRequire {
                pubkey: node_1.pubkey,
                channel_outpoint: None,
            }],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await
        .unwrap();
    eprintln!("result: {:?}", router);
    let router_nodes: Vec<_> = router.router_hops.iter().map(|x| x.target).collect();
    eprintln!("router_nodes: {:?}", router_nodes);
    let amounts: Vec<_> = router
        .router_hops
        .iter()
        .map(|x| x.amount_received)
        .collect();
    assert_eq!(router_nodes, vec![node_1.pubkey]);
    assert_eq!(amounts, vec![1]);

    let payment = node_0.send_payment_keysend(&node_2, 1, true).await;
    eprintln!("payment: {:?}", payment);

    let router = node_0
        .build_router(BuildRouterCommand {
            amount: None,
            hops_info: vec![
                HopRequire {
                    pubkey: node_1.pubkey,
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: node_2.pubkey,
                    channel_outpoint: None,
                },
            ],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await
        .unwrap();
    eprintln!("result: {:?}", router);
    let router_nodes: Vec<_> = router.router_hops.iter().map(|x| x.target).collect();
    eprintln!("router_nodes: {:?}", router_nodes);
    let amounts: Vec<_> = router
        .router_hops
        .iter()
        .map(|x| x.amount_received)
        .collect();
    assert_eq!(router_nodes, vec![node_1.pubkey, node_2.pubkey]);
    assert_eq!(amounts, vec![2, 1]);

    let router = node_0
        .build_router(BuildRouterCommand {
            amount: None,
            hops_info: vec![
                HopRequire {
                    pubkey: node_1.pubkey,
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: node_2.pubkey,
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: gen_rand_fiber_public_key(),
                    channel_outpoint: None,
                },
            ],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await;
    assert!(router.is_err());

    let router = node_0
        .build_router(BuildRouterCommand {
            amount: None,
            hops_info: vec![
                HopRequire {
                    pubkey: gen_rand_fiber_public_key(),
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: node_2.pubkey,
                    channel_outpoint: None,
                },
            ],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await;
    assert!(router.is_err());
    assert_eq!(node_0.get_inflight_payment_count().await, 0);
}

#[tokio::test]
async fn test_send_payment_build_router_multiple_channels() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            (
                (0, 1),
                (
                    MIN_RESERVED_CKB + 10000000000,
                    MIN_RESERVED_CKB + 10000000000,
                ),
            ),
            (
                (1, 2),
                (
                    MIN_RESERVED_CKB + 10000000000,
                    MIN_RESERVED_CKB + 10000000000,
                ),
            ),
            (
                (1, 2),
                (
                    MIN_RESERVED_CKB + 10000000000,
                    MIN_RESERVED_CKB + 10000000000,
                ),
            ),
        ],
        3,
    )
    .await;
    let [node_0, node_1, node_2] = nodes.try_into().expect("3 nodes");
    eprintln!("node_0: {:?}", node_0.pubkey);
    eprintln!("node_1: {:?}", node_1.pubkey);
    eprintln!("node_2: {:?}", node_2.pubkey);

    let router = node_0
        .build_router(BuildRouterCommand {
            amount: None,
            hops_info: vec![
                HopRequire {
                    pubkey: node_1.pubkey,
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: node_2.pubkey,
                    channel_outpoint: None,
                },
            ],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await
        .unwrap();
    eprintln!("result: {:?}", router);
    let amounts: Vec<_> = router
        .router_hops
        .iter()
        .map(|x| x.amount_received)
        .collect();
    assert_eq!(amounts, vec![2, 1]);

    let channel_2_funding_tx = node_0.get_channel_funding_tx(&channels[2]).unwrap();
    assert_eq!(
        channel_2_funding_tx,
        router.router_hops[1].channel_outpoint.tx_hash().into(),
    );

    let channel_1_funding_tx = node_0.get_channel_funding_tx(&channels[1]).unwrap();
    let channel_1_outpoint = OutPoint::new(channel_1_funding_tx.into(), 0);
    let router = node_0
        .build_router(BuildRouterCommand {
            amount: None,
            hops_info: vec![
                HopRequire {
                    pubkey: node_1.pubkey,
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: node_2.pubkey,
                    channel_outpoint: Some(channel_1_outpoint),
                },
            ],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await
        .unwrap();
    eprintln!("result: {:?}", router);
    let amounts: Vec<_> = router
        .router_hops
        .iter()
        .map(|x| x.amount_received)
        .collect();
    assert_eq!(amounts, vec![2, 1]);

    assert_eq!(
        channel_1_funding_tx,
        router.router_hops[1].channel_outpoint.tx_hash().into(),
    );
}

#[tokio::test]
async fn test_send_payment_build_router_pay_self() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            (
                (0, 1),
                (
                    MIN_RESERVED_CKB + 10000000000,
                    MIN_RESERVED_CKB + 10000000000,
                ),
            ),
            (
                (1, 2),
                (
                    MIN_RESERVED_CKB + 10000000000,
                    MIN_RESERVED_CKB + 10000000000,
                ),
            ),
            (
                (1, 2),
                (
                    MIN_RESERVED_CKB + 10000000000,
                    MIN_RESERVED_CKB + 10000000000,
                ),
            ),
            (
                (2, 0),
                (
                    MIN_RESERVED_CKB + 10000000000,
                    MIN_RESERVED_CKB + 10000000000,
                ),
            ),
        ],
        3,
    )
    .await;
    let [node_0, node_1, node_2] = nodes.try_into().expect("3 nodes");
    eprintln!("node_0: {:?}", node_0.pubkey);
    eprintln!("node_1: {:?}", node_1.pubkey);
    eprintln!("node_2: {:?}", node_2.pubkey);

    let router = node_0
        .build_router(BuildRouterCommand {
            amount: None,
            hops_info: vec![
                HopRequire {
                    pubkey: node_1.pubkey,
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: node_2.pubkey,
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: node_0.pubkey,
                    channel_outpoint: None,
                },
            ],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await
        .unwrap();
    eprintln!("result: {:?}", router);
    let amounts: Vec<_> = router
        .router_hops
        .iter()
        .map(|x| x.amount_received)
        .collect();
    eprintln!("amounts: {:?}", amounts);
    assert_eq!(amounts, vec![3, 2, 1]);

    let router_nodes: Vec<_> = router.router_hops.iter().map(|x| x.target).collect();
    eprintln!("router_nodes: {:?}", router_nodes);
    assert_eq!(
        router_nodes,
        vec![node_1.pubkey, node_2.pubkey, node_0.pubkey]
    );

    let channel_1_funding_tx = node_0.get_channel_funding_tx(&channels[0]).unwrap();
    let channel_2_funding_tx = node_0.get_channel_funding_tx(&channels[2]).unwrap();
    let channel_3_funding_tx = node_0.get_channel_funding_tx(&channels[3]).unwrap();
    assert_eq!(
        vec![
            channel_1_funding_tx,
            channel_2_funding_tx,
            channel_3_funding_tx
        ],
        router
            .router_hops
            .iter()
            .map(|x| x.channel_outpoint.tx_hash().into())
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn test_send_payment_build_router_amount_range() {
    init_tracing();

    let (nodes, _channels) = create_n_nodes_network(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 1000, MIN_RESERVED_CKB + 1000)),
            ((1, 2), (MIN_RESERVED_CKB + 1000, MIN_RESERVED_CKB + 1000)),
            ((2, 3), (MIN_RESERVED_CKB + 1000, MIN_RESERVED_CKB + 1000)),
        ],
        4,
    )
    .await;
    let [node_0, node_1, node_2, _] = nodes.try_into().expect("3 nodes");

    let router = node_0
        .build_router(BuildRouterCommand {
            amount: Some(0), // too small
            hops_info: vec![HopRequire {
                pubkey: node_1.pubkey,
                channel_outpoint: None,
            }],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await;

    assert!(router.is_err());

    let router = node_0
        .build_router(BuildRouterCommand {
            amount: Some(1001), // too large
            hops_info: vec![HopRequire {
                pubkey: node_1.pubkey,
                channel_outpoint: None,
            }],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await;

    assert!(router.is_err());

    let router = node_0
        .build_router(BuildRouterCommand {
            amount: Some(1000), // add 1 as fee is too large for channel balance
            hops_info: vec![
                HopRequire {
                    pubkey: node_1.pubkey,
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: node_2.pubkey,
                    channel_outpoint: None,
                },
            ],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await;

    assert!(router.is_err());

    let router = node_0
        .build_router(BuildRouterCommand {
            amount: Some(999), // add 1 as fee is ok for channel balance
            hops_info: vec![
                HopRequire {
                    pubkey: node_1.pubkey,
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: node_2.pubkey,
                    channel_outpoint: None,
                },
            ],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await;

    assert!(router.is_ok());
    let amounts: Vec<_> = router
        .unwrap()
        .router_hops
        .iter()
        .map(|x| x.amount_received)
        .collect();

    assert_eq!(amounts, vec![1000, 999]);
}

#[tokio::test]
async fn test_send_payment_with_route_to_self_with_specified_router() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            (
                (0, 1),
                (
                    MIN_RESERVED_CKB + 10000000000,
                    MIN_RESERVED_CKB + 10000000000,
                ),
            ),
            (
                (1, 2),
                (
                    MIN_RESERVED_CKB + 10000000000,
                    MIN_RESERVED_CKB + 10000000000,
                ),
            ),
            (
                (2, 0),
                (
                    MIN_RESERVED_CKB + 10000000000,
                    MIN_RESERVED_CKB + 10000000000,
                ),
            ),
        ],
        3,
    )
    .await;
    let [node_0, node_1, node_2] = nodes.try_into().expect("3 nodes");
    eprintln!("node_0: {:?}", node_0.pubkey);
    eprintln!("node_1: {:?}", node_1.pubkey);
    eprintln!("node_2: {:?}", node_2.pubkey);

    let node_1_channel0_balance = node_1.get_local_balance_from_channel(channels[0]);
    let node_1_channel1_balance = node_1.get_local_balance_from_channel(channels[1]);
    let node_2_channel1_balance = node_2.get_local_balance_from_channel(channels[1]);
    let node_2_channel2_balance = node_2.get_local_balance_from_channel(channels[2]);

    let router = node_0
        .build_router(BuildRouterCommand {
            amount: Some(60000000),
            hops_info: vec![
                HopRequire {
                    pubkey: node_2.pubkey,
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: node_1.pubkey,
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: node_0.pubkey,
                    channel_outpoint: None,
                },
            ],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await
        .unwrap();

    eprintln!("result: {:?}", router);

    // pay to self with router will be OK
    let res = node_0
        .send_payment_with_router(SendPaymentWithRouterCommand {
            router: router.router_hops,
            keysend: Some(true),
            ..Default::default()
        })
        .await;

    eprintln!("res: {:?}", res);
    assert!(res.is_ok());

    let res = res.unwrap();
    let payment_hash = res.payment_hash;
    node_0.wait_until_payment_finished(payment_hash).await;
    node_0
        .assert_payment_status(payment_hash, PaymentStatus::Success, Some(1))
        .await;

    let node_0_balance1 = node_0.get_local_balance_from_channel(channels[0]);
    let node_0_balance2 = node_0.get_local_balance_from_channel(channels[2]);

    eprintln!("fee: {:?}", res.fee);
    // for node0 pay to self, only the fee will be deducted
    assert!(node_0_balance1 + node_0_balance2 == 10000000000 + 10000000000 - res.fee);

    eprintln!(
        "node1 left: {:?}, right: {:?}",
        node_1.get_local_balance_from_channel(channels[0]),
        node_1.get_local_balance_from_channel(channels[1])
    );

    let node_1_new_channel0_balance = node_1.get_local_balance_from_channel(channels[0]);
    let node_1_new_channel1_balance = node_1.get_local_balance_from_channel(channels[1]);
    let node_2_new_channel1_balance = node_2.get_local_balance_from_channel(channels[1]);
    let node_2_new_channel2_balance = node_2.get_local_balance_from_channel(channels[2]);

    // node0 can only route to self from
    // node0 -> node2 -> node1 -> node0
    let node1_fee = (node_1_new_channel1_balance - node_1_channel1_balance)
        - (node_1_channel0_balance - node_1_new_channel0_balance);

    assert!(node1_fee > 0);

    let node2_fee = (node_2_new_channel2_balance - node_2_channel2_balance)
        - (node_2_channel1_balance - node_2_new_channel1_balance);

    assert_eq!(node1_fee + node2_fee, res.fee);
}

#[tokio::test]
async fn test_send_payment_with_route_with_invalid_parameters() {
    init_tracing();

    let (nodes, _channels) = create_n_nodes_network(
        &[
            (
                (0, 1),
                (
                    MIN_RESERVED_CKB + 10000000000,
                    MIN_RESERVED_CKB + 10000000000,
                ),
            ),
            (
                (1, 2),
                (
                    MIN_RESERVED_CKB + 10000000000,
                    MIN_RESERVED_CKB + 10000000000,
                ),
            ),
            (
                (2, 3),
                (
                    MIN_RESERVED_CKB + 10000000000,
                    MIN_RESERVED_CKB + 10000000000,
                ),
            ),
        ],
        4,
    )
    .await;
    let [node_0, node_1, node_2, node_3] = nodes.try_into().expect("3 nodes");

    let router = node_0
        .build_router(BuildRouterCommand {
            amount: Some(60000000),
            hops_info: vec![
                HopRequire {
                    pubkey: node_1.pubkey,
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: node_2.pubkey,
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: node_3.pubkey,
                    channel_outpoint: None,
                },
            ],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await
        .unwrap()
        .router_hops;

    // pay to node_3 with router will be OK
    let res = node_0
        .send_payment_with_router(SendPaymentWithRouterCommand {
            router: router.clone(),
            keysend: Some(true),
            ..Default::default()
        })
        .await;

    assert!(res.is_ok());
    node_0.wait_until_success(res.unwrap().payment_hash).await;
    node_0.wait_until_no_inflight_payments().await;

    // now we change the fee of the first channel
    let mut copy_router = router.clone();
    copy_router[1].amount_received = copy_router[0].amount_received;
    // pay to node_3 with router will be failed
    let res = node_0
        .send_payment_with_router(SendPaymentWithRouterCommand {
            router: copy_router,
            keysend: Some(true),
            ..Default::default()
        })
        .await;

    let err = res.expect_err("invalid router amount should be rejected before sending TLC");
    assert!(
        err.contains("route hop amount_received is too small for forwarding fee"),
        "unexpected error: {err}"
    );

    // ================================================================
    // now we change the expiry delta in the middle hop
    let mut copy_router = router.clone();
    copy_router[1].incoming_tlc_expiry = copy_router[0].incoming_tlc_expiry;
    // pay to node_3 with router will be failed
    let res = node_0
        .send_payment_with_router(SendPaymentWithRouterCommand {
            router: copy_router,
            keysend: Some(true),
            ..Default::default()
        })
        .await;

    let err = res.expect_err("invalid router expiry should be rejected before sending TLC");
    assert!(
        err.contains("route hop incoming_tlc_expiry is too small"),
        "unexpected error: {err}"
    );
    assert_eq!(node_0.get_inflight_payment_count().await, 0);
}

#[cfg(not(target_arch = "wasm32"))]
#[tokio::test]
async fn test_send_payment_with_router_rpc_rejects_overflowing_onion_expiry() {
    init_tracing();

    let (nodes, _channels) = create_n_nodes_network_with_params(
        &[
            (
                (0, 1),
                ChannelParameters::new(
                    MIN_RESERVED_CKB + 10000000000,
                    MIN_RESERVED_CKB + 10000000000,
                ),
            ),
            (
                (1, 2),
                ChannelParameters::new(
                    MIN_RESERVED_CKB + 10000000000,
                    MIN_RESERVED_CKB + 10000000000,
                ),
            ),
        ],
        3,
        Some(gen_rpc_config()),
    )
    .await;
    let [node_0, node_1, node_2] = nodes.try_into().expect("3 nodes");

    node_0
        .with_network_graph_mut(|graph| graph.set_fixed_rand_expiry_delta(0))
        .await;
    let router = node_0
        .build_router(BuildRouterCommand {
            amount: Some(60000000),
            hops_info: vec![
                HopRequire {
                    pubkey: node_1.pubkey,
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: node_2.pubkey,
                    channel_outpoint: None,
                },
            ],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await
        .unwrap()
        .router_hops;

    let overflow_margin = DEFAULT_TLC_EXPIRY_DELTA / 2;
    let overflowing_incoming_expiry = u64::MAX
        .checked_sub(now_timestamp_as_millis_u64())
        .and_then(|expiry| expiry.checked_sub(overflow_margin))
        .expect("current timestamp leaves room below u64::MAX");
    let mut router = router;
    router
        .get_mut(1)
        .expect("A -> B -> C route has a forwarding hop")
        .incoming_tlc_expiry = overflowing_incoming_expiry;
    let router = router.into_iter().map(JsonRouterHop::from).collect();

    let err = node_0
        .send_rpc_request::<_, GetPaymentCommandResult>(
            "send_payment_with_router",
            SendPaymentWithRouterParams {
                payment_hash: None,
                router,
                invoice: None,
                custom_records: None,
                keysend: Some(true),
                udt_type_script: None,
                dry_run: None,
            },
        )
        .await
        .expect_err("overflowing explicit router expiry should be rejected before sending TLC");
    assert!(
        err.to_string().contains("route hop incoming_tlc_expiry"),
        "unexpected error: {err:?}"
    );
    assert_eq!(node_0.get_inflight_payment_count().await, 0);
}

#[tokio::test]
async fn test_send_payment_with_route_will_not_consider_prob() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 90000, HUGE_CKB_AMOUNT)),
            ((1, 2), (MIN_RESERVED_CKB + 10000, HUGE_CKB_AMOUNT)),
        ],
        3,
    )
    .await;
    let [mut node_0, mut node_1, mut node_2] = nodes.try_into().expect("3 nodes");

    let payment = node_0
        .send_payment_keysend(&node_2, 9000, false)
        .await
        .unwrap();
    node_0.wait_until_success(payment.payment_hash).await;

    let payment = node_0.send_payment_keysend(&node_2, 9000, false).await;
    node_0
        .wait_until_failed(payment.unwrap().payment_hash)
        .await;

    let router = node_0
        .build_router(BuildRouterCommand {
            amount: Some(9000),
            hops_info: vec![
                HopRequire {
                    pubkey: node_1.pubkey,
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: node_2.pubkey,
                    channel_outpoint: None,
                },
            ],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await;

    // we don't consider the probability evaluated result
    assert!(router.is_ok());
    eprintln!("result: {:?}", router);

    // if we specify a channel, we will not consider the probability evaluated result
    // as it's user's responsibility to ensure the channel is available
    let channel_0_funding_tx = node_0.get_channel_funding_tx(&channels[0]).unwrap();
    let channel_0_outpoint = OutPoint::new(channel_0_funding_tx.into(), 0);
    let router = node_0
        .build_router(BuildRouterCommand {
            amount: Some(9000),
            hops_info: vec![
                HopRequire {
                    pubkey: node_1.pubkey,
                    channel_outpoint: Some(channel_0_outpoint.clone()),
                },
                HopRequire {
                    pubkey: node_2.pubkey,
                    channel_outpoint: None,
                },
            ],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await;
    eprintln!("result: {:?}", router);
    assert!(router.is_ok());

    let router = router.unwrap();
    let res = node_0
        .send_payment_with_router(SendPaymentWithRouterCommand {
            router: router.router_hops,
            keysend: Some(true),
            ..Default::default()
        })
        .await;

    assert!(res.is_ok());
    let payment_hash = res.unwrap().payment_hash;
    node_0.wait_until_failed(payment_hash).await;

    // now we build another router from node_1 to node_2, so the capacity
    // will be enough for the payment in this network, build_router will find correct path
    let (channel_id, funding_tx_hash) = establish_channel_between_nodes(
        &mut node_1,
        &mut node_2,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    let funding_tx = node_1
        .get_transaction_view_from_hash(funding_tx_hash)
        .await
        .expect("get funding tx");

    // all the other nodes submit_tx
    let res = node_0.submit_tx(funding_tx.clone()).await;
    assert!(matches!(res, TxStatus::Committed(..)));
    node_0.add_channel_tx(channel_id, funding_tx_hash);

    wait_for_network_graph_update(&node_0, 3).await;

    let router = node_0
        .build_router(BuildRouterCommand {
            amount: Some(9000),
            hops_info: vec![
                HopRequire {
                    pubkey: node_1.pubkey,
                    channel_outpoint: Some(channel_0_outpoint),
                },
                HopRequire {
                    pubkey: node_2.pubkey,
                    channel_outpoint: None,
                },
            ],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await;
    eprintln!("result: {:?}", router);
    assert!(router.is_ok());

    let router = router.unwrap();
    let res = node_0
        .send_payment_with_router(SendPaymentWithRouterCommand {
            router: router.router_hops,
            keysend: Some(true),
            ..Default::default()
        })
        .await;

    assert!(res.is_ok());
    let payment_hash = res.unwrap().payment_hash;
    node_0.wait_until_success(payment_hash).await;
    node_0.wait_until_no_inflight_payments().await;
}

#[tokio::test]
async fn test_send_payment_with_router_with_multiple_channels() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            // there are 3 channels from node1 -> node2
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((2, 3), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        4,
    )
    .await;
    let [node_0, node_1, node_2, node_3] = nodes.try_into().expect("4 nodes");

    let channel_3_funding_tx = node_0.get_channel_funding_tx(&channels[3]).unwrap();

    let router = node_0
        .build_router(BuildRouterCommand {
            amount: Some(60000000),
            hops_info: vec![
                HopRequire {
                    pubkey: node_1.pubkey,
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: node_2.pubkey,
                    channel_outpoint: Some(OutPoint::new(channel_3_funding_tx.into(), 0)),
                },
                HopRequire {
                    pubkey: node_3.pubkey,
                    channel_outpoint: None,
                },
            ],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await
        .unwrap();

    eprintln!("result: {:?}", router);

    // pay to self with router will be OK
    let res = node_0
        .send_payment_with_router(SendPaymentWithRouterCommand {
            router: router.router_hops,
            keysend: Some(true),
            ..Default::default()
        })
        .await;

    assert!(res.is_ok());
    let payment_hash = res.unwrap().payment_hash;

    let payment_session = node_0
        .get_payment_session(payment_hash)
        .expect("get payment");
    eprintln!("payment_session: {:?}", &payment_session);
    let used_channels: Vec<Hash256> = payment_session
        .attempts()
        .next()
        .unwrap()
        .route
        .nodes
        .iter()
        .map(|x| x.channel_outpoint.tx_hash().into())
        .collect();
    eprintln!("used_channels: {:?}", used_channels);
    assert_eq!(used_channels.len(), 4);
    assert_eq!(used_channels[1], channel_3_funding_tx);

    // try channel_2
    let channel_2_funding_tx = node_0.get_channel_funding_tx(&channels[2]).unwrap();
    eprintln!("channel_2_funding_tx: {:?}", channel_2_funding_tx);

    let router = node_0
        .build_router(BuildRouterCommand {
            amount: Some(60000000),
            hops_info: vec![
                HopRequire {
                    pubkey: node_1.pubkey,
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: node_2.pubkey,
                    channel_outpoint: Some(OutPoint::new(channel_2_funding_tx.into(), 0)),
                },
                HopRequire {
                    pubkey: node_3.pubkey,
                    channel_outpoint: None,
                },
            ],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await
        .unwrap();

    eprintln!("result: {:?}", router);

    // pay to self with router will be OK
    let res = node_0
        .send_payment_with_router(SendPaymentWithRouterCommand {
            router: router.router_hops,
            keysend: Some(true),
            ..Default::default()
        })
        .await;

    eprintln!("res: {:?}", res);
    assert!(res.is_ok());
    let payment_hash = res.unwrap().payment_hash;
    eprintln!("payment_hash: {:?}", payment_hash);
    let payment_session = node_0.get_payment_session(payment_hash).unwrap();
    eprintln!("payment_session: {:?}", &payment_session);
    let used_channels: Vec<Hash256> = payment_session
        .attempts()
        .next()
        .unwrap()
        .route
        .nodes
        .iter()
        .map(|x| x.channel_outpoint.tx_hash().into())
        .collect();
    eprintln!("used_channels: {:?}", used_channels);
    assert_eq!(used_channels.len(), 4);
    assert_eq!(used_channels[1], channel_2_funding_tx);

    let wrong_channel_hash = Hash256::from([0u8; 32]);
    // if we specify a wrong funding_tx, the payment will fail
    let router = node_0
        .build_router(BuildRouterCommand {
            amount: Some(60000000),
            hops_info: vec![
                HopRequire {
                    pubkey: node_1.pubkey,
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: node_2.pubkey,
                    channel_outpoint: Some(OutPoint::new(wrong_channel_hash.into(), 0)),
                },
                HopRequire {
                    pubkey: node_2.pubkey,
                    channel_outpoint: None,
                },
            ],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await;

    assert!(router
        .unwrap_err()
        .to_string()
        .contains("PathFind error: no path found"));
}

#[tokio::test]
async fn test_send_payment_two_nodes_with_router_and_multiple_channels() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, MIN_RESERVED_CKB)),
            ((0, 1), (HUGE_CKB_AMOUNT, MIN_RESERVED_CKB)),
            ((1, 0), (HUGE_CKB_AMOUNT, MIN_RESERVED_CKB)),
            ((1, 0), (HUGE_CKB_AMOUNT, MIN_RESERVED_CKB)),
        ],
        2,
    )
    .await;
    let [node_0, node_1] = nodes.try_into().expect("2 nodes");

    let channel_1_funding_tx = node_0.get_channel_funding_tx(&channels[1]).unwrap();
    let channel_3_funding_tx = node_0.get_channel_funding_tx(&channels[3]).unwrap();
    let old_balance = node_0.get_local_balance_from_channel(channels[1]);
    let old_node1_balance = node_1.get_local_balance_from_channel(channels[3]);

    let router = node_0
        .build_router(BuildRouterCommand {
            amount: Some(60000000),
            hops_info: vec![
                HopRequire {
                    pubkey: node_1.pubkey,
                    channel_outpoint: Some(OutPoint::new(channel_1_funding_tx.into(), 0)),
                },
                HopRequire {
                    pubkey: node_0.pubkey,
                    channel_outpoint: Some(OutPoint::new(channel_3_funding_tx.into(), 0)),
                },
            ],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await
        .unwrap();

    // pay to self with router will be OK
    let res = node_0
        .send_payment_with_router(SendPaymentWithRouterCommand {
            router: router.router_hops,
            keysend: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();

    let payment_hash = res.payment_hash;
    let payment_session = node_0
        .get_payment_session(payment_hash)
        .expect("get payment");

    let used_channels: Vec<Hash256> = payment_session
        .attempts()
        .next()
        .unwrap()
        .route
        .nodes
        .iter()
        .map(|x| x.channel_outpoint.tx_hash().into())
        .collect();

    assert_eq!(used_channels.len(), 3);
    assert_eq!(used_channels[0], channel_1_funding_tx);
    assert_eq!(used_channels[1], channel_3_funding_tx);

    node_0.wait_until_payment_finished(payment_hash).await;
    node_0.wait_until_no_inflight_payments().await;

    let balance = node_0.get_local_balance_from_channel(channels[1]);
    assert_eq!(balance, old_balance - 60000000 - res.fee);

    let node_1_balance = node_1.get_local_balance_from_channel(channels[1]);
    assert_eq!(node_1_balance, 60000000 + res.fee);

    let balance = node_0.get_local_balance_from_channel(channels[3]);
    assert_eq!(balance, 60000000);

    let node_1_balance = node_1.get_local_balance_from_channel(channels[3]);
    assert_eq!(node_1_balance, old_node1_balance - 60000000);
}

#[tokio::test]
async fn test_send_payment_send_with_wrong_hop() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            (
                (0, 1),
                (
                    MIN_RESERVED_CKB + 10000000000,
                    MIN_RESERVED_CKB + 10000000000,
                ),
            ),
            (
                (1, 2),
                (
                    MIN_RESERVED_CKB + 10000000000,
                    MIN_RESERVED_CKB + 10000000000,
                ),
            ),
            (
                (2, 3),
                (
                    MIN_RESERVED_CKB + 10000000000,
                    MIN_RESERVED_CKB + 10000000000,
                ),
            ),
            (
                (3, 0),
                (
                    MIN_RESERVED_CKB + 10000000000,
                    MIN_RESERVED_CKB + 10000000000,
                ),
            ),
        ],
        4,
    )
    .await;
    let [node_0, node_1, _node_2, node_3] = nodes.try_into().expect("3 nodes");

    let channel_3_funding_tx = node_3.get_channel_funding_tx(&channels[3]).unwrap();

    // can not build a invalid router from node3 -> node_1
    let router = node_3
        .build_router(BuildRouterCommand {
            amount: Some(60000000),
            hops_info: vec![HopRequire {
                pubkey: node_1.pubkey,
                channel_outpoint: Some(OutPoint::new(channel_3_funding_tx.into(), 0)),
            }],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await;

    assert!(router.is_err());

    // build a router from node3 -> node_0
    let router = node_3
        .build_router(BuildRouterCommand {
            amount: Some(60000000),
            hops_info: vec![HopRequire {
                pubkey: node_0.pubkey,
                channel_outpoint: Some(OutPoint::new(channel_3_funding_tx.into(), 0)),
            }],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await
        .unwrap();

    // pay the above router with node_3 will be ok
    let res = node_3
        .send_payment_with_router(SendPaymentWithRouterCommand {
            router: router.router_hops.clone(),
            keysend: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();

    node_3.wait_until_success(res.payment_hash).await;
    node_3.wait_until_no_inflight_payments().await;

    // pay the above router with node_1 will failed
    let res = node_1
        .send_payment_with_router(SendPaymentWithRouterCommand {
            router: router.router_hops,
            keysend: Some(true),
            ..Default::default()
        })
        .await;

    assert!(res.is_err());
    assert!(res
        .unwrap_err()
        .to_string()
        .contains("Failed to build route, PathFind error: no path found"));
    assert_eq!(node_1.get_inflight_payment_count().await, 0);
}

#[tokio::test]
async fn test_network_send_payment_randomly_send_each_other() {
    init_tracing();

    let node_a_funding_amount = 100000000000;
    let node_b_funding_amount = 100000000000;

    let (node_a, node_b, new_channel_id) =
        create_nodes_with_established_channel(node_a_funding_amount, node_b_funding_amount, true)
            .await;
    let node_a_old_balance = node_a.get_local_balance_from_channel(new_channel_id);
    let node_b_old_balance = node_b.get_local_balance_from_channel(new_channel_id);

    let mut node_a_sent = 0;
    let mut node_b_sent = 0;
    let mut all_sent = vec![];
    for _i in 1..8 {
        let rand_wait_time = rand::random::<u64>() % 100;
        tokio::time::sleep(tokio::time::Duration::from_millis(rand_wait_time)).await;

        let rand_num = rand::random::<u64>() % 2;
        let amount = rand::random::<u128>() % 10000 + 1;
        eprintln!("generated amount: {}", amount);
        let (source, target) = if rand_num == 0 {
            (&node_a, &node_b)
        } else {
            (&node_b, &node_a)
        };

        let res = source
            .send_payment_keysend(target, amount, false)
            .await
            .expect("send payment success");

        if rand_num == 0 {
            all_sent.push((true, amount, res.payment_hash, res.status));
        } else {
            all_sent.push((false, amount, res.payment_hash, res.status));
        }
    }

    // wait for all payments to be settled
    for (a_send, _, payment_hash, _) in all_sent.iter() {
        let sender = if *a_send { &node_a } else { &node_b };
        sender.wait_until_payment_finished(*payment_hash).await;
    }

    for (a_sent, amount, payment_hash, create_status) in all_sent {
        let node = if a_sent { &node_a } else { &node_b };
        let res = node.get_payment_result(payment_hash).await;
        if res.status == PaymentStatus::Success {
            assert!(matches!(
                create_status,
                PaymentStatus::Created | PaymentStatus::Inflight
            ));
            eprintln!(
                "{} payment_hash: {:?} success with amount: {} create_status: {:?}",
                if a_sent { "a -> b" } else { "b -> a" },
                payment_hash,
                amount,
                create_status
            );
            if a_sent {
                node_a_sent += amount;
            } else {
                node_b_sent += amount;
            }
        }
    }

    eprintln!(
        "node_a_old_balance: {}, node_b_old_balance: {}",
        node_a_old_balance, node_b_old_balance
    );
    eprintln!("node_a_sent: {}, node_b_sent: {}", node_a_sent, node_b_sent);
    let new_node_a_balance = node_a.get_local_balance_from_channel(new_channel_id);
    let new_node_b_balance = node_b.get_local_balance_from_channel(new_channel_id);

    eprintln!(
        "new_node_a_balance: {}, new_node_b_balance: {}",
        new_node_a_balance, new_node_b_balance
    );

    assert_eq!(
        node_a_old_balance + node_b_old_balance,
        new_node_a_balance + new_node_b_balance
    );
    assert_eq!(
        new_node_a_balance,
        node_a_old_balance - node_a_sent + node_b_sent
    );
    assert_eq!(
        new_node_b_balance,
        node_b_old_balance - node_b_sent + node_a_sent
    );
}

#[tokio::test]
async fn test_network_three_nodes_two_channels_send_each_other() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        3,
    )
    .await;
    let [node_a, node_b, node_c] = nodes.try_into().expect("3 nodes");

    let node_b_old_balance_channel_0 = node_b.get_local_balance_from_channel(channels[0]);
    let node_b_old_balance_channel_1 = node_b.get_local_balance_from_channel(channels[1]);

    let amount_a_to_c = 60000;
    let res = node_a
        .send_payment_keysend(&node_c, amount_a_to_c, false)
        .await
        .unwrap();
    let payment_hash1 = res.payment_hash;
    let fee1 = res.fee;
    eprintln!("payment_hash1: {:?}", payment_hash1);

    let amount_c_to_a = 50000;
    let res = node_c
        .send_payment_keysend(&node_a, amount_c_to_a, false)
        .await
        .unwrap();

    let payment_hash2 = res.payment_hash;
    let fee2 = res.fee;
    eprintln!("payment_hash2: {:?}", payment_hash2);

    node_a.wait_until_payment_finished(payment_hash1).await;
    node_c.wait_until_payment_finished(payment_hash2).await;

    let new_node_b_balance_channel_0 = node_b.get_local_balance_from_channel(channels[0]);
    let new_node_b_balance_channel_1 = node_b.get_local_balance_from_channel(channels[1]);

    let node_b_fee = new_node_b_balance_channel_0 + new_node_b_balance_channel_1
        - node_b_old_balance_channel_0
        - node_b_old_balance_channel_1;

    eprintln!("node_b_fee: {}", node_b_fee);
    eprintln!("fee1: {}, fee2: {}", fee1, fee2);
    assert_eq!(node_b_fee, fee1 + fee2);
}

#[tokio::test]
async fn test_network_three_nodes_send_each_other() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((2, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 0), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        3,
    )
    .await;
    let [node_a, node_b, node_c] = nodes.try_into().expect("3 nodes");

    // Wait for the channel announcement to be broadcasted
    let node_b_old_balance_channel_0 = node_b.get_local_balance_from_channel(channels[0]);
    let node_b_old_balance_channel_1 = node_b.get_local_balance_from_channel(channels[1]);
    let node_b_old_balance_channel_2 = node_b.get_local_balance_from_channel(channels[2]);
    let node_b_old_balance_channel_3 = node_b.get_local_balance_from_channel(channels[3]);

    eprintln!(
        "node_b_old_balance_channel_0: {}, node_b_old_balance_channel_1: {}",
        node_b_old_balance_channel_0, node_b_old_balance_channel_1
    );
    eprintln!(
        "node_b_old_balance_channel_2: {}, node_b_old_balance_channel_3: {}",
        node_b_old_balance_channel_2, node_b_old_balance_channel_3
    );

    let amount_a_to_c = 60000;
    let res = node_a
        .send_payment_keysend(&node_c, amount_a_to_c, false)
        .await
        .expect("send payment ok");
    let payment_hash1 = res.payment_hash;
    let fee1 = res.fee;
    eprintln!("payment_hash1: {:?}", payment_hash1);

    let amount_c_to_a = 60000;
    let res = node_c
        .send_payment_keysend(&node_a, amount_c_to_a, false)
        .await
        .expect("send payment ok");

    let payment_hash2 = res.payment_hash;
    let fee2 = res.fee;
    eprintln!("payment_hash2: {:?}", payment_hash2);

    node_a.wait_until_payment_finished(payment_hash1).await;
    node_c.wait_until_payment_finished(payment_hash2).await;

    let new_node_b_balance_channel_0 = node_b.get_local_balance_from_channel(channels[0]);
    let new_node_b_balance_channel_1 = node_b.get_local_balance_from_channel(channels[1]);
    let new_node_b_balance_channel_2 = node_b.get_local_balance_from_channel(channels[2]);
    let new_node_b_balance_channel_3 = node_b.get_local_balance_from_channel(channels[3]);

    let node_b_fee = new_node_b_balance_channel_0
        + new_node_b_balance_channel_1
        + new_node_b_balance_channel_2
        + new_node_b_balance_channel_3
        - node_b_old_balance_channel_0
        - node_b_old_balance_channel_1
        - node_b_old_balance_channel_2
        - node_b_old_balance_channel_3;

    eprintln!("node_b_fee: {}", node_b_fee);
    assert_eq!(node_b_fee, fee1 + fee2);
}

#[tokio::test]
async fn test_send_payment_bench_test() {
    init_tracing();

    let (nodes, _channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((2, 3), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        4,
    )
    .await;
    let [node_0, node_1, node_2, node_3] = nodes.try_into().expect("3 nodes");

    let mut all_sent = HashSet::new();

    for i in 1..=15 {
        assert!(node_0.get_triggered_unexpected_events().await.is_empty());
        assert!(node_1.get_triggered_unexpected_events().await.is_empty());
        assert!(node_2.get_triggered_unexpected_events().await.is_empty());
        assert!(node_3.get_triggered_unexpected_events().await.is_empty());

        if let Ok(payment) = node_0.send_payment_keysend(&node_3, 100, false).await {
            eprintln!("payment: {:?}", payment);
            all_sent.insert(payment.payment_hash);
            info!("send: {} payment_hash: {:?} sent", i, payment.payment_hash);
        }
    }

    let time = std::time::Instant::now();
    loop {
        tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;
        for payment_hash in all_sent.clone().iter() {
            node_0.wait_until_final_status(*payment_hash).await;
            let status = node_0.get_payment_status(*payment_hash).await;
            eprintln!("got payment: {:?} status: {:?}", payment_hash, status);
            if status == PaymentStatus::Success {
                eprintln!("payment_hash: {:?} success", payment_hash);
                all_sent.remove(payment_hash);
                info!(
                    "payment_hash: {:?} success, left: {:?}",
                    payment_hash,
                    all_sent.len()
                );
            }
        }

        if all_sent.is_empty() {
            break;
        }
        if time.elapsed().as_secs() >= 300 {
            panic!("timeout, not all payments are settled");
        }
    }
}

#[tokio::test]
async fn test_send_payment_three_nodes_wait_succ_bench_test() {
    init_tracing();

    let (nodes, _channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        3,
    )
    .await;
    let [node_0, _node_1, node_2] = nodes.try_into().expect("3 nodes");

    let mut all_sent = vec![];

    for i in 1..=10 {
        let payment = node_0
            .send_payment_keysend(&node_2, 1000, false)
            .await
            .unwrap();
        all_sent.push(payment.payment_hash);
        eprintln!(
            "send: {} payment_hash: {:?} sentxx",
            i, payment.payment_hash
        );

        node_0.wait_until_success(payment.payment_hash).await;
    }
}

#[tokio::test]
async fn test_send_payment_three_nodes_send_each_other_bench_test() {
    init_tracing();

    let (nodes, _channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        3,
    )
    .await;
    let [node_0, _node_1, node_2] = nodes.try_into().expect("3 nodes");

    let mut all_sent = vec![];

    for i in 1..=5 {
        let payment1 = node_0
            .send_payment_keysend(&node_2, 1000, false)
            .await
            .unwrap();
        all_sent.push(payment1.payment_hash);
        eprintln!("send: {} payment_hash: {:?} sent", i, payment1.payment_hash);

        let payment2 = node_2
            .send_payment_keysend(&node_0, 1000, false)
            .await
            .unwrap();
        all_sent.push(payment2.payment_hash);
        eprintln!("send: {} payment_hash: {:?} sent", i, payment2.payment_hash);

        node_0.wait_until_success(payment1.payment_hash).await;
        node_2.wait_until_success(payment2.payment_hash).await;
    }
}

#[tokio::test]
async fn test_send_payment_three_nodes_send_each_other_no_wait() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        3,
    )
    .await;

    let mut all_sent = vec![];
    let node_0_balance = nodes[0].get_local_balance_from_channel(channels[0]);
    let node_2_balance = nodes[2].get_local_balance_from_channel(channels[1]);

    let amount = 100000;
    let mut node_0_sent_fee = 0;
    let mut node_0_sent_amount = 0;
    let mut node_2_sent_fee = 0;
    let mut node_2_sent_amount = 0;
    for _i in 0..4 {
        for _k in 0..3 {
            let payment1 = nodes[0]
                .send_payment_keysend(&nodes[2], amount, false)
                .await
                .unwrap();
            eprintln!(
                "send: {} payment_hash: {:?} sent, fee: {:?}",
                _i, payment1.payment_hash, payment1.fee
            );
            node_0_sent_fee += payment1.fee;
            node_0_sent_amount += amount;
            all_sent.push((0, payment1.payment_hash));
        }

        let payment2 = nodes[2]
            .send_payment_keysend(&nodes[0], amount, false)
            .await
            .unwrap();
        all_sent.push((2, payment2.payment_hash));
        eprintln!(
            "send: {} payment_hash: {:?} sent, fee: {:?}",
            _i, payment2.payment_hash, payment2.fee
        );
        node_2_sent_fee += payment2.fee;
        node_2_sent_amount += amount;
    }

    loop {
        for (node_index, payment_hash) in all_sent.clone().iter() {
            let node = &nodes[*node_index];
            node.wait_until_payment_finished(*payment_hash).await;
            all_sent.retain(|x| x.1 != *payment_hash);
        }
        if all_sent.is_empty() {
            break;
        }
    }
    let new_node_0_balance = nodes[0].get_local_balance_from_channel(channels[0]);
    let new_node_2_balance = nodes[2].get_local_balance_from_channel(channels[1]);
    eprintln!(
        "node_0_balance: {}, new_node_0_balance: {}, node_0_sent_amount: {}, node_0_sent_fee: {}",
        node_0_balance, new_node_0_balance, node_0_sent_amount, node_0_sent_fee,
    );
    eprintln!(
        "node_2_balance: {}, new_node_2_balance: {}, node_2_sent_amount: {}, node_2_sent_fee: {}",
        node_2_balance, new_node_2_balance, node_2_sent_amount, node_2_sent_fee
    );
    assert_eq!(
        new_node_0_balance,
        node_0_balance - node_0_sent_fee - 8 * amount
    );
    assert_eq!(
        new_node_2_balance,
        node_2_balance - node_2_sent_fee + 8 * amount
    );
}

#[tokio::test]
async fn test_send_payment_three_nodes_bench_test() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        3,
    )
    .await;

    let mut all_sent = HashSet::new();
    let mut node_2_got_fee = 0;
    let mut node1_got_amount = 0;
    let mut node_1_sent_fee = 0;
    let mut node3_got_amount = 0;
    let mut node_3_sent_fee = 0;
    let mut node_2_ch1_sent_amount = 0;
    let mut node_2_ch2_sent_amount = 0;

    let old_node_1_amount = nodes[0].get_local_balance_from_channel(channels[0]);
    let old_node_2_chnnale1_amount = nodes[1].get_local_balance_from_channel(channels[0]);
    let old_node_2_chnnale2_amount = nodes[1].get_local_balance_from_channel(channels[1]);
    let old_node_3_amount = nodes[2].get_local_balance_from_channel(channels[1]);

    for i in 1..=4 {
        let payment1 = nodes[0]
            .send_payment_keysend(&nodes[2], 1000, false)
            .await
            .unwrap();
        all_sent.insert((1, payment1.payment_hash, payment1.fee));
        eprintln!("send: {} payment_hash: {:?} sent", i, payment1.payment_hash);
        node_1_sent_fee += payment1.fee;
        node_2_got_fee += payment1.fee;

        let payment2 = nodes[1]
            .send_payment_keysend(&nodes[2], 1000, false)
            .await
            .unwrap();
        all_sent.insert((2, payment2.payment_hash, payment2.fee));
        eprintln!("send: {} payment_hash: {:?} sent", i, payment2.payment_hash);
        node_2_ch1_sent_amount += 1000;
        node1_got_amount += 1000;

        let payment3 = nodes[1]
            .send_payment_keysend(&nodes[0], 1000, false)
            .await
            .unwrap();
        all_sent.insert((2, payment3.payment_hash, payment3.fee));
        eprintln!("send: {} payment_hash: {:?} sent", i, payment3.payment_hash);
        node_2_ch2_sent_amount += 1000;
        node3_got_amount += 1000;

        let payment4 = nodes[2]
            .send_payment_keysend(&nodes[0], 1000, false)
            .await
            .unwrap();
        all_sent.insert((3, payment4.payment_hash, payment4.fee));
        eprintln!("send: {} payment_hash: {:?} sent", i, payment4.payment_hash);
        assert!(payment4.fee > 0);
        node_3_sent_fee += payment4.fee;
        node_2_got_fee += payment4.fee;
    }

    loop {
        for (node_index, payment_hash, fee) in all_sent.clone().iter() {
            nodes[*node_index - 1]
                .wait_until_payment_finished(*payment_hash)
                .await;
            all_sent.remove(&(*node_index, *payment_hash, *fee));
        }
        let res = nodes[0].node_info().await;
        eprintln!("node1 node_info: {:?}", res);
        let res = nodes[1].node_info().await;
        eprintln!("node2 node_info: {:?}", res);
        let res = nodes[2].node_info().await;
        eprintln!("node3 node_info: {:?}", res);
        if all_sent.is_empty() {
            break;
        }
    }

    eprintln!("node_2_got_fee: {}", node_2_got_fee);
    eprintln!("node1_got_amount: {}", node1_got_amount);
    eprintln!("node3_got_amount: {}", node3_got_amount);

    // node1: sent 4 fee to node2, got 4000 from node2
    // node3: sent 4 fee to node2, got 4000 from node2
    // node2: got 8 from node1 and node3, sent 8000 to node1 and node3

    let node_1_amount = nodes[0].get_local_balance_from_channel(channels[0]);
    let node_2_chnnale1_amount = nodes[1].get_local_balance_from_channel(channels[0]);
    let node_2_chnnale2_amount = nodes[1].get_local_balance_from_channel(channels[1]);
    let node_3_amount = nodes[2].get_local_balance_from_channel(channels[1]);

    let node_1_amount_diff = node_1_amount - old_node_1_amount;
    let node_2_chnnale1_amount_diff = old_node_2_chnnale1_amount - node_2_chnnale1_amount;
    let node_2_chnnale2_amount_diff = old_node_2_chnnale2_amount - node_2_chnnale2_amount;
    let node_3_amount_diff = node_3_amount - old_node_3_amount;

    assert_eq!(node_1_amount_diff, node1_got_amount - node_1_sent_fee);
    // got 3996

    assert_eq!(
        node_2_chnnale1_amount_diff,
        node_2_ch1_sent_amount - node_1_sent_fee
    );
    // sent 3996

    assert_eq!(
        node_2_chnnale2_amount_diff,
        node_2_ch2_sent_amount - node_3_sent_fee
    );
    // sent 3996

    assert_eq!(node_3_amount_diff, node3_got_amount - node_3_sent_fee);
    // got 3996
}

#[tokio::test]
async fn test_send_payment_middle_hop_stopped() {
    init_tracing();

    let (nodes, _channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((2, 3), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((0, 4), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((4, 3), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        5,
    )
    .await;
    let [node_0, _node_1, _node_2, node_3, mut node_4] = nodes.try_into().expect("5 nodes");

    // dry run node_0 -> node_3 will select  0 -> 4 -> 3
    let res = node_0
        .send_payment_keysend(&node_3, 1000, true)
        .await
        .unwrap();
    eprintln!("res: {:?}", res);
    assert_eq!(res.fee, 1);

    // node_4 stopped
    node_4.stop().await;
    tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;

    // when node_4 stopped, node 0 learned that channel 0 -> 4 was not available
    // so it will try another path 0 -> 1 -> 2 -> 3
    let res = node_0
        .send_payment_keysend(&node_3, 1000, false)
        .await
        .unwrap();
    eprintln!("res: {:?}", res);
    assert_eq!(res.fee, 3);

    node_0.wait_until_payment_finished(res.payment_hash).await;

    node_0.wait_until_no_inflight_payments().await;
}

#[tokio::test]
async fn test_send_payment_middle_hop_stopped_retry_longer_path() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((2, 3), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((0, 4), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((4, 5), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((5, 6), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((6, 3), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        7,
    )
    .await;
    let [node_0, _node_1, mut node_2, mut node_3, _node_4, _node_5, _node_6] =
        nodes.try_into().expect("7 nodes");

    // dry run node_0 -> node_3 will select  0 -> 1 -> 2 -> 3
    let res = node_0
        .send_payment_keysend(&node_3, 1000, true)
        .await
        .unwrap();
    eprintln!("res: {:?}", res);
    assert_eq!(res.fee, 3);
    node_0.expect_router_used_channel(&res, channels[1]).await;

    // node_2 stopped
    node_2.stop().await;
    tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;

    let res = node_0
        .send_payment_keysend(&node_3, 1000, true)
        .await
        .unwrap();
    eprintln!("res: {:?}", res);
    // when node_2 stopped, the first try path is still 0 -> 1 -> 2 -> 3
    // so the fee is 3
    assert_eq!(res.fee, 3);
    node_0.expect_router_used_channel(&res, channels[1]).await;

    let res = node_0
        .send_payment_keysend(&node_3, 1000, false)
        .await
        .unwrap();
    eprintln!("res: {:?}", res);
    assert_eq!(res.fee, 3);

    node_0.wait_until_payment_finished(res.payment_hash).await;

    let payment = node_0.get_payment_result(res.payment_hash).await;
    eprintln!("payment: {:?}", payment);

    // payment success with a longer path 0 -> 4 -> 5 -> 6 -> 3
    assert_eq!(payment.fee, 5);
    node_0
        .expect_payment_used_channel(res.payment_hash, channels[5])
        .await;

    // node_3 stopped, payment will fail
    node_3.stop().await;
    let res = node_0
        .send_payment_keysend(&node_3, 1000, false)
        .await
        .unwrap();

    eprintln!("res: {:?}", res);
    assert_eq!(res.fee, 5);

    node_0.wait_until_failed(res.payment_hash).await;
    node_0.wait_until_no_inflight_payments().await;
}

#[tokio::test]
async fn test_send_payment_max_value_in_flight_in_first_hop() {
    // https://github.com/nervosnetwork/fiber/issues/450

    init_tracing();

    let nodes = NetworkNode::new_interconnected_nodes(2, None).await;
    let [mut node_0, mut node_1] = nodes.try_into().expect("2 nodes");
    let (_channel_id, _funding_tx_hash) = {
        establish_channel_between_nodes(
            &mut node_0,
            &mut node_1,
            ChannelParameters {
                public: true,
                node_a_funding_amount: HUGE_CKB_AMOUNT,
                node_b_funding_amount: HUGE_CKB_AMOUNT,
                b_max_tlc_value_in_flight: Some(100000000),
                ..Default::default()
            },
        )
        .await
    };

    let res = node_0
        .send_payment_keysend(&node_1, 100000000 + 1, false)
        .await
        .unwrap();
    eprintln!("res: {:?}", res);
    assert_eq!(res.fee, 0);

    let payment_hash = res.payment_hash;
    node_0.wait_until_failed(payment_hash).await;

    // now we can not send payment with amount 100000000 + 1 with dry_run
    // since there is already payment history data
    let res = node_0
        .send_payment_keysend(&node_1, 100000000 + 1, true)
        .await;
    eprintln!("res: {:?}", res);
    assert!(res.unwrap_err().to_string().contains("no path found"));

    // if we build a nother channel with higher max_value_in_flight
    // we can send payment with amount 100000000 + 1 with this new channel
    let (channel_id, _funding_tx_hash) = {
        establish_channel_between_nodes(
            &mut node_0,
            &mut node_1,
            ChannelParameters {
                public: true,
                node_a_funding_amount: HUGE_CKB_AMOUNT,
                node_b_funding_amount: HUGE_CKB_AMOUNT,
                b_max_tlc_value_in_flight: Some(100000000 + 2),
                ..Default::default()
            },
        )
        .await
    };

    let res = node_0
        .send_payment_keysend(&node_1, 100000000 + 1, false)
        .await
        .unwrap();

    let payment_hash = res.payment_hash;
    node_0.wait_until_payment_finished(payment_hash).await;
    node_0
        .expect_payment_used_channel(payment_hash, channel_id)
        .await;
    node_0.wait_until_no_inflight_payments().await;
}

#[tokio::test]
async fn test_send_payment_with_router_to_offline_channel_fails_fast() {
    init_tracing();

    let (nodes, _channels) =
        create_n_nodes_network(&[((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT))], 2).await;
    let [node_0, mut node_1] = nodes.try_into().expect("2 nodes");

    let router = node_0
        .build_router(BuildRouterCommand {
            amount: Some(1000),
            hops_info: vec![HopRequire {
                pubkey: node_1.pubkey,
                channel_outpoint: None,
            }],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await
        .expect("build direct router");

    node_1.stop().await;
    tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;

    let error = node_0
        .send_payment_with_router(SendPaymentWithRouterCommand {
            router: router.router_hops,
            keysend: Some(true),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(error.contains("Failed to build route, PathFind error: no path found"));
    assert_eq!(node_0.get_inflight_payment_count().await, 0);
}

#[tokio::test]
async fn test_send_payment_target_hop_stopped() {
    init_tracing();

    let (nodes, _channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((2, 3), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((3, 4), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        5,
    )
    .await;
    let [node_0, _node_1, _node_2, _node_3, mut node_4] = nodes.try_into().expect("5 nodes");

    // dry run node_0 -> node_4 will select  0 -> 1 -> 2 -> 3 -> 4
    let res = node_0
        .send_payment_keysend(&node_4, 1000, true)
        .await
        .unwrap();
    eprintln!("res: {:?}", res);
    assert_eq!(res.fee, 5);

    // node_4 stopped
    node_4.stop().await;
    tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;

    let res = node_0
        .send_payment_keysend(&node_4, 1000, false)
        .await
        .unwrap();
    eprintln!("res: {:?}", res);
    // when node_4 stopped, the first try path is still 0 -> 1 -> 2 -> 3 -> 4
    // so the fee is 5
    assert_eq!(res.fee, 5);

    node_0.wait_until_failed(res.payment_hash).await;
}

#[tokio::test]
async fn test_send_payment_middle_hop_balance_is_not_enough() {
    // https://github.com/nervosnetwork/fiber/issues/286
    init_tracing();

    let (nodes, _channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((2, 3), (MIN_RESERVED_CKB, HUGE_CKB_AMOUNT)),
        ],
        4,
    )
    .await;
    let [node_0, _node_1, _node_2, node_3] = nodes.try_into().expect("3 nodes");

    let res = node_0
        .send_payment_keysend(&node_3, 1000, false)
        .await
        .unwrap();
    eprintln!("res: {:?}", res);

    // path is still 0 -> 1 -> 2 -> 3,
    // 2 -> 3 don't have enough balance
    node_0.wait_until_failed(res.payment_hash).await;
    let result = node_0.get_payment_result(res.payment_hash).await;
    eprintln!("debug result: {:?}", result);
    assert!(result
        .failed_error
        .expect("got error")
        .contains("Failed to build route"));
}

#[tokio::test]
async fn test_send_payment_middle_hop_update_fee_send_payment_failed() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((2, 3), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        4,
    )
    .await;
    let [node_0, _node_1, node_2, node_3] = nodes.try_into().expect("4 nodes");

    // node_2 update fee rate to a higher one, so the payment will fail
    let res = node_0
        .send_payment_keysend(&node_3, 1000, false)
        .await
        .unwrap();
    eprintln!("res: {:?}", res);
    let payment_hash = res.payment_hash;

    node_2
        .update_channel_with_command(
            channels[2],
            UpdateCommand {
                enabled: None,
                tlc_expiry_delta: None,
                tlc_minimum_value: None,
                tlc_fee_proportional_millionths: Some(100000),
            },
        )
        .await;

    node_0.wait_until_failed(payment_hash).await;
}

#[tokio::test]
async fn test_send_payment_middle_hop_update_fee_multiple_payments() {
    // https://github.com/nervosnetwork/fiber/issues/480
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((2, 3), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        4,
    )
    .await;

    let mut all_sent = HashSet::new();

    for _i in 0..5 {
        let res = nodes[0]
            .send_payment_keysend(&nodes[3], 1000, false)
            .await
            .unwrap();
        all_sent.insert(res.payment_hash);
    }

    nodes[2]
        .update_channel_with_command(
            channels[2],
            UpdateCommand {
                enabled: None,
                tlc_expiry_delta: None,
                tlc_minimum_value: None,
                tlc_fee_proportional_millionths: Some(100000),
            },
        )
        .await;

    loop {
        for i in 0..4 {
            assert!(nodes[i].get_triggered_unexpected_events().await.is_empty());
        }

        for payment_hash in all_sent.clone().iter() {
            nodes[0].wait_until_final_status(*payment_hash).await;
            let status = nodes[0].get_payment_status(*payment_hash).await;
            //eprintln!("got payment: {:?} status: {:?}", payment_hash, status);
            if status == PaymentStatus::Failed || status == PaymentStatus::Success {
                eprintln!("payment_hash: {:?} got status : {:?}", payment_hash, status);
                all_sent.remove(payment_hash);
            }
        }
        if all_sent.is_empty() {
            break;
        }
    }
}

#[tokio::test]
async fn test_send_payment_middle_hop_update_fee_should_recovery() {
    // a variant test from
    // https://github.com/nervosnetwork/fiber/issues/480
    // in this test, we will make sure the payment should recovery after the fee is updated by the middle hop
    // there are two channels between node_1 and node_2, they are with the same fee rate
    // path finding will pick the channel with latest time, so channels[2] will be picked
    // but we will update the fee rate of channels[2] to a higher one
    // so the payment will fail, but after the payment failed, the path finding should pick the channels[1] in the next try
    // in the end, all the payments should success
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((2, 3), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        4,
    )
    .await;
    let mut all_sent = HashSet::new();

    let tx_count = 6;
    for _i in 0..tx_count {
        let res = nodes[0]
            .send_payment_keysend(&nodes[3], 1000, false)
            .await
            .unwrap();
        all_sent.insert(res.payment_hash);
    }

    nodes[1]
        .update_channel_with_command(
            channels[2],
            UpdateCommand {
                enabled: None,
                tlc_expiry_delta: None,
                tlc_minimum_value: None,
                tlc_fee_proportional_millionths: Some(100000),
            },
        )
        .await;

    tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;

    let mut succ_count = 0;
    loop {
        for i in 0..4 {
            assert!(nodes[i].get_triggered_unexpected_events().await.is_empty());
        }

        for payment_hash in all_sent.clone().iter() {
            nodes[0].wait_until_final_status(*payment_hash).await;
            let status = nodes[0].get_payment_status(*payment_hash).await;
            if status == PaymentStatus::Success || status == PaymentStatus::Failed {
                eprintln!("payment_hash: {:?} got status : {:?}", payment_hash, status);
                all_sent.remove(payment_hash);
                if status == PaymentStatus::Success {
                    succ_count += 1;
                }
            }
        }
        if all_sent.is_empty() {
            break;
        }
    }

    assert_eq!(succ_count, tx_count);
    // Payment success can precede the final V2 remove acknowledgement.
    wait_until_timeout(10_000, || {
        nodes[0]
            .get_channel_actor_state(channels[0])
            .get_offered_tlc_balance()
            .unwrap()
            == 0
    })
    .await;
    let channel_state = nodes[0].get_channel_actor_state(channels[0]);
    assert!(channel_state.is_ready());
    assert_eq!(channel_state.get_offered_tlc_balance().unwrap(), 0);
}

async fn run_complex_network_with_params(
    funding_amount: u128,
    payment_amount_gen: impl Fn() -> u128,
) -> Vec<(Hash256, PaymentStatus)> {
    init_tracing();

    let nodes_num = 6;
    let (nodes, _channels) = create_n_nodes_network(
        &[
            ((0, 1), (funding_amount, funding_amount)),
            ((1, 2), (funding_amount, funding_amount)),
            ((3, 4), (funding_amount, funding_amount)),
            ((4, 5), (funding_amount, funding_amount)),
            ((0, 3), (funding_amount, funding_amount)),
            ((1, 4), (funding_amount, funding_amount)),
            ((2, 5), (funding_amount, funding_amount)),
        ],
        nodes_num,
    )
    .await;

    let mut all_sent = HashSet::new();
    for _k in 0..2 {
        for i in 0..nodes_num {
            let payment_amount = payment_amount_gen();
            let res = nodes[i]
                .send_payment_keysend_to_self(payment_amount, false)
                .await;
            if let Ok(res) = res {
                let payment_hash = res.payment_hash;
                all_sent.insert((i, payment_hash));
            }
        }
    }

    let mut result = vec![];
    loop {
        for i in 0..nodes_num {
            let unexpected_events = nodes[i].get_triggered_unexpected_events().await;
            if !unexpected_events.is_empty() {
                eprintln!("node_{} got unexpected events: {:?}", i, unexpected_events);
                unreachable!("unexpected events");
            }
        }

        for (i, payment_hash) in all_sent.clone().into_iter() {
            nodes[i].wait_until_final_status(payment_hash).await;
            let status = nodes[i].get_payment_status(payment_hash).await;
            eprintln!("payment_hash: {:?} got status : {:?}", payment_hash, status);
            if matches!(status, PaymentStatus::Success | PaymentStatus::Failed) {
                result.push((payment_hash, status));
                all_sent.remove(&(i, payment_hash));
            }
        }
        if all_sent.is_empty() {
            break;
        }
    }

    // make sure all the channels are still workable with small accounts
    for i in 0..nodes_num {
        if let Ok(res) = nodes[i].send_payment_keysend_to_self(500, false).await {
            nodes[i].wait_until_success(res.payment_hash).await;
        }

        nodes[i].wait_until_no_inflight_payments().await;
    }

    result
}

#[tokio::test]
async fn test_send_payment_self_with_two_nodes() {
    init_tracing();

    let funding_amount = HUGE_CKB_AMOUNT;
    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (funding_amount, funding_amount)),
            ((1, 0), (funding_amount, funding_amount)),
        ],
        2,
    )
    .await;

    let old_balance0 = nodes[0].get_local_balance_from_channel(channels[0]);
    let old_balance1 = nodes[0].get_local_balance_from_channel(channels[1]);
    let res = nodes[0].send_payment_keysend_to_self(1000, false).await;
    assert!(res.is_ok());

    let payment_hash = res.unwrap().payment_hash;
    nodes[0].wait_until_payment_finished(payment_hash).await;
    let balance0 = nodes[0].get_local_balance_from_channel(channels[0]);
    let balance1 = nodes[0].get_local_balance_from_channel(channels[1]);

    eprintln!("old_balance: {}, new_balance: {}", old_balance0, balance0);
    eprintln!("old_balance1: {}, new_balance1: {}", old_balance1, balance1);
    let fee = old_balance0 + old_balance1 - balance0 - balance1;
    assert_eq!(fee, 1);

    // single edge network payself will fail
    let (nodes, _channels) =
        create_n_nodes_network(&[((0, 1), (funding_amount, funding_amount))], 2).await;
    let res = nodes[0].send_payment_keysend_to_self(1000, false).await;
    assert!(res.is_err());
    assert_eq!(nodes[0].get_inflight_payment_count().await, 0);
}

#[tokio::test]
async fn test_send_payment_self_with_mixed_channel() {
    // #678, payself with mixed channel got wrong
    init_tracing();

    let funding_amount = HUGE_CKB_AMOUNT;
    let (nodes, _channels) = create_n_nodes_network_with_params(
        &[
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: funding_amount,
                    node_b_funding_amount: funding_amount,
                    ..Default::default()
                },
            ),
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: funding_amount,
                    node_b_funding_amount: funding_amount,
                    funding_udt_type_script: Some(Script::default()),
                    ..Default::default()
                },
            ),
        ],
        2,
        None,
    )
    .await;

    let res = nodes[0].send_payment_keysend_to_self(1000, false).await;
    assert!(res.is_err());

    let (nodes, _channels) = create_n_nodes_network_with_params(
        &[
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: funding_amount,
                    node_b_funding_amount: funding_amount,
                    ..Default::default()
                },
            ),
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: funding_amount,
                    node_b_funding_amount: funding_amount,
                    funding_udt_type_script: Some(Script::default()),
                    ..Default::default()
                },
            ),
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: funding_amount,
                    node_b_funding_amount: funding_amount,
                    ..Default::default()
                },
            ),
        ],
        2,
        None,
    )
    .await;

    let res = nodes[0].send_payment_keysend_to_self(1000, false).await;
    assert!(res.is_ok());
    nodes[0].wait_until_success(res.unwrap().payment_hash).await;

    // all UDT channels
    let (nodes, _channels) = create_n_nodes_network_with_params(
        &[
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: funding_amount,
                    node_b_funding_amount: funding_amount,
                    funding_udt_type_script: Some(Script::default()),
                    ..Default::default()
                },
            ),
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: funding_amount,
                    node_b_funding_amount: funding_amount,
                    funding_udt_type_script: Some(Script::default()),
                    ..Default::default()
                },
            ),
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: funding_amount,
                    node_b_funding_amount: funding_amount,
                    funding_udt_type_script: Some(Script::default()),
                    ..Default::default()
                },
            ),
        ],
        2,
        None,
    )
    .await;

    let _res = nodes[0]
        .assert_send_payment_success(SendPaymentCommand {
            target_pubkey: Some(nodes[0].pubkey),
            amount: Some(1000),
            keysend: Some(true),
            allow_self_payment: true,
            udt_type_script: Some(Script::default()),
            ..Default::default()
        })
        .await;
    nodes[0].wait_until_no_inflight_payments().await;
}

#[tokio::test]
async fn test_send_payment_with_invalid_tlc_expiry() {
    init_tracing();

    let funding_amount = HUGE_CKB_AMOUNT;
    let (nodes, _channels) = create_n_nodes_network_with_params(
        &[(
            (0, 1),
            ChannelParameters {
                public: true,
                node_a_funding_amount: funding_amount,
                node_b_funding_amount: funding_amount,
                ..Default::default()
            },
        )],
        2,
        None,
    )
    .await;

    let res = nodes[0]
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(nodes[1].pubkey),
            amount: Some(1000),
            keysend: Some(true),
            tlc_expiry_limit: Some(10), // too small than MIN_TLC_EXPIRY_DELTA
            ..Default::default()
        })
        .await;
    assert!(res
        .unwrap_err()
        .to_string()
        .contains("tlc_expiry_limit is too small"));

    let res = nodes[0]
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(nodes[1].pubkey),
            amount: Some(1000),
            keysend: Some(true),
            tlc_expiry_limit: Some(MIN_TLC_EXPIRY_DELTA + 1), // still too small
            ..Default::default()
        })
        .await;
    assert!(res
        .unwrap_err()
        .to_string()
        .contains("tlc_expiry_limit is too small"));

    let res = nodes[0]
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(nodes[1].pubkey),
            amount: Some(1000),
            keysend: Some(true),
            tlc_expiry_limit: Some(DEFAULT_FINAL_TLC_EXPIRY_DELTA + DEFAULT_TLC_EXPIRY_DELTA),
            ..Default::default()
        })
        .await;
    assert!(res.is_ok());
    nodes[0].wait_until_success(res.unwrap().payment_hash).await;
    nodes[0].wait_until_no_inflight_payments().await;
}

#[tokio::test]
async fn test_send_payself_with_invalid_tlc_expiry() {
    init_tracing();

    let funding_amount = HUGE_CKB_AMOUNT;
    let (nodes, _channels) = create_n_nodes_network_with_params(
        &[
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: funding_amount,
                    node_b_funding_amount: funding_amount,
                    b_tlc_expiry_delta: Some(DEFAULT_TLC_EXPIRY_DELTA + 1), // a too large value
                    ..Default::default()
                },
            ),
            (
                (1, 0),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: funding_amount,
                    node_b_funding_amount: funding_amount,
                    a_tlc_expiry_delta: Some(DEFAULT_TLC_EXPIRY_DELTA + 1), // a too large value
                    ..Default::default()
                },
            ),
        ],
        2,
        None,
    )
    .await;

    // no tlc_expiry_limit will also fail
    let res = nodes[0]
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(nodes[0].pubkey),
            amount: Some(1000),
            keysend: Some(true),
            allow_self_payment: true,
            ..Default::default()
        })
        .await;
    assert!(res.is_err());

    let res = nodes[0]
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(nodes[0].pubkey),
            amount: Some(1000),
            keysend: Some(true),
            allow_self_payment: true,
            tlc_expiry_limit: Some(DEFAULT_FINAL_TLC_EXPIRY_DELTA),
            ..Default::default()
        })
        .await;

    assert!(res.unwrap_err().to_string().contains("no path found"));
    assert_eq!(nodes[0].get_inflight_payment_count().await, 0);
}

#[tokio::test]
async fn test_send_payself_with_single_limit_tlc_expiry() {
    init_tracing();

    let funding_amount = HUGE_CKB_AMOUNT;
    let (nodes, _channels) = create_n_nodes_network_with_params(
        &[
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: funding_amount,
                    node_b_funding_amount: funding_amount,
                    ..Default::default()
                },
            ),
            (
                (1, 0),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: funding_amount,
                    node_b_funding_amount: funding_amount,
                    a_tlc_expiry_delta: Some(DEFAULT_TLC_EXPIRY_DELTA + 1), // a large value
                    ..Default::default()
                },
            ),
        ],
        2,
        None,
    )
    .await;

    let res = nodes[0]
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(nodes[0].pubkey),
            amount: Some(1000),
            keysend: Some(true),
            allow_self_payment: true,
            tlc_expiry_limit: Some(MAX_PAYMENT_TLC_EXPIRY_LIMIT),
            ..Default::default()
        })
        .await;
    assert!(res.is_ok());
    assert_eq!(nodes[0].get_inflight_payment_count().await, 1);
}

#[tokio::test]
async fn test_send_payself_with_small_min_tlc_value() {
    init_tracing();

    let funding_amount = HUGE_CKB_AMOUNT;
    let (nodes, _channels) = create_n_nodes_network_with_params(
        &[
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: funding_amount,
                    node_b_funding_amount: funding_amount,
                    b_tlc_min_value: Some(100), // a small value
                    ..Default::default()
                },
            ),
            (
                (1, 0),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: funding_amount,
                    node_b_funding_amount: funding_amount,
                    a_tlc_min_value: Some(100), // a small value
                    ..Default::default()
                },
            ),
        ],
        2,
        None,
    )
    .await;

    // too small amount will fail
    let res = nodes[0]
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(nodes[0].pubkey),
            amount: Some(99),
            keysend: Some(true),
            allow_self_payment: true,
            ..Default::default()
        })
        .await;

    assert!(res.unwrap_err().to_string().contains("no path found"));
    assert_eq!(nodes[0].get_inflight_payment_count().await, 0);

    let res = nodes[0]
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(nodes[0].pubkey),
            amount: Some(100),
            keysend: Some(true),
            allow_self_payment: true,
            ..Default::default()
        })
        .await;

    assert!(res.is_ok());
    assert_eq!(nodes[0].get_inflight_payment_count().await, 1);
}

#[tokio::test]
async fn test_send_payment_with_middle_hop_with_min_tlc_value() {
    init_tracing();

    let funding_amount = HUGE_CKB_AMOUNT;
    let (nodes, _channels) = create_n_nodes_network_with_params(
        &[
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: funding_amount,
                    node_b_funding_amount: funding_amount,
                    a_tlc_min_value: Some(100),
                    ..Default::default()
                },
            ),
            (
                (1, 2),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: funding_amount,
                    node_b_funding_amount: funding_amount,
                    a_tlc_min_value: Some(50),
                    ..Default::default()
                },
            ),
        ],
        3,
        None,
    )
    .await;

    // too small amount will fail
    let res = nodes[0]
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(nodes[2].pubkey),
            amount: Some(40),
            keysend: Some(true),
            dry_run: true,
            ..Default::default()
        })
        .await;
    assert!(res.is_err());

    // too small amount will fail
    let res = nodes[0]
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(nodes[2].pubkey),
            amount: Some(60),
            keysend: Some(true),
            dry_run: true,
            ..Default::default()
        })
        .await;
    assert!(res.is_err());

    // normal amount will success
    let res = nodes[0]
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(nodes[2].pubkey),
            amount: Some(110),
            keysend: Some(true),
            dry_run: true,
            ..Default::default()
        })
        .await;
    assert!(res.is_ok());
    assert_eq!(nodes[0].get_inflight_payment_count().await, 0);
}

#[tokio::test]
async fn test_send_payment_complex_network_payself_all_succeed() {
    // from issue 475
    // channel amount is enough, so all payments should success
    let res = run_complex_network_with_params(MIN_RESERVED_CKB + 100000000, || 1000).await;
    let failed_count = res
        .iter()
        .filter(|(_, status)| *status == PaymentStatus::Failed)
        .count();

    assert_eq!(failed_count, 0);
}

#[tokio::test]
async fn test_send_payment_complex_network_payself_amount_exceeded() {
    // variant from issue 475
    // the channel amount is not enough, so payments maybe be failed
    let ckb_unit = 100_000_000;
    let res = run_complex_network_with_params(MIN_RESERVED_CKB + 1000 * ckb_unit, || {
        (400_u128 + (rand::random::<u64>() % 100) as u128) * ckb_unit
    })
    .await;

    // some may failed and some may success
    let failed_count = res
        .iter()
        .filter(|(_, status)| *status == PaymentStatus::Failed)
        .count();
    assert!(failed_count > 0);
    let succ_count = res
        .iter()
        .filter(|(_, status)| *status == PaymentStatus::Success)
        .count();
    assert!(succ_count > 0);
}

#[tokio::test]
async fn test_send_payment_with_one_node_stop() {
    // make sure part of the payments will fail, since the node is stopped
    // TLC forwarding will fail and proper error will be returned
    // There is also a probability that RemoveTlc can not be passed backwardly,
    // since the node is stopped, so the payment will be Inflight state.
    init_tracing();

    let (mut nodes, _channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((2, 3), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        4,
    )
    .await;

    let mut all_sent = HashSet::new();
    for i in 0..10 {
        let res = nodes[0].send_payment_keysend(&nodes[3], 1000, false).await;
        if let Ok(send_payment_res) = res {
            if i > 5 {
                all_sent.insert(send_payment_res.payment_hash);
            }
        }

        if i == 5 {
            let _ = nodes[3].stop().await;
        }
    }

    let mut failed_count = 0;
    let mut check_count = 0;
    while check_count < 100 {
        for payment_hash in all_sent.clone().iter() {
            let res = nodes[0].get_payment_result(*payment_hash).await;
            eprintln!("payment_hash: {:?} status: {:?}", payment_hash, res.status);
            if res.status == PaymentStatus::Failed {
                failed_count += 1;
                all_sent.remove(payment_hash);
            }
        }
        check_count += 1;
        tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
        if all_sent.is_empty() {
            break;
        }
    }
    assert!(failed_count >= 4);
}

#[tokio::test]
async fn test_send_payment_shutdown_with_force() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((2, 3), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        4,
    )
    .await;

    let [node_0, _node_1, node_2, node_3] = nodes.try_into().expect("4 nodes");

    let mut all_sent = HashSet::new();
    for i in 0..10 {
        let res = node_0.send_payment_keysend(&node_3, 1000, false).await;
        if let Ok(send_payment_res) = res {
            if i > 5 {
                all_sent.insert(send_payment_res.payment_hash);
            }
        }

        if i == 5 {
            let _ = node_3.send_shutdown(channels[2], true).await;
            tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
            node_3
                .send_channel_shutdown_tx_confirmed_event(node_2.pubkey, channels[2], true)
                .await;
            tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
            let channel_actor_state = node_3.get_channel_actor_state(channels[2]);
            assert!(matches!(
                channel_actor_state.state,
                ChannelState::Closed(flags) if flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL)
            ));
        }
    }

    // make sure the later payments will fail
    // because network actor will find out the inactive channels and shutdown channel forcefully
    let mut wait_time = 0;
    while wait_time < PEER_CHANNEL_RESPONSE_TIMEOUT + 3 {
        let channel_state = node_2.get_channel_actor_state(channels[2]);
        if matches!(
            channel_state.state,
            ChannelState::Closed(flags) if flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL)
        ) {
            break;
        } else {
            assert!(matches!(
                channel_state.state,
                ChannelState::ChannelReady | ChannelState::ShuttingDown(_)
            ));
            tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;
            wait_time += 1000;
        }
    }
}

#[tokio::test]
async fn test_send_payment_shutdown_channel_actor_may_already_stopped() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((2, 3), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        4,
    )
    .await;

    for i in 0..2 {
        let _ = nodes[i].send_shutdown(channels[i], true).await;

        // send multiple shutdown transaction confirmed events
        for _k in 0..5 {
            nodes[i]
                .send_channel_shutdown_tx_confirmed_event(nodes[i + 1].pubkey, channels[i], true)
                .await;
        }
        let channel_actor_state = nodes[i].get_channel_actor_state(channels[i]);
        assert!(matches!(
            channel_actor_state.state,
            ChannelState::Closed(flags) if flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL)
        ));
    }

    tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;
}

#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_payer_confirmed_onchain_timeout_completes() {
    assert_confirmed_payer_timeout(false, false, false).await;
}

#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_payer_confirmed_onchain_timeout_completes_after_restart() {
    assert_confirmed_payer_timeout(false, true, false).await;
}

#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_trampoline_confirmed_onchain_timeout_fails_upstream() {
    assert_confirmed_payer_timeout(true, false, false).await;
}

#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_trampoline_confirmed_onchain_timeout_fails_upstream_after_restart() {
    assert_confirmed_payer_timeout(true, true, false).await;
}

#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_payer_confirmed_onchain_timeout_completes_without_live_channel() {
    assert_confirmed_payer_timeout(false, false, true).await;
}

#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_trampoline_confirmed_onchain_timeout_fails_upstream_without_live_channel() {
    assert_confirmed_payer_timeout(true, false, true).await;
}

#[cfg(feature = "watchtower")]
async fn assert_confirmed_payer_timeout(trampoline: bool, restart: bool, no_live: bool) {
    init_tracing();
    let links = if trampoline {
        vec![
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ]
    } else {
        vec![((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT))]
    };
    let (mut nodes, channels) =
        create_n_nodes_network(&links, if trampoline { 3 } else { 2 }).await;
    let payer = usize::from(trampoline);
    let recipient = payer + 1;
    if trampoline {
        wait_until_node_supports_trampoline_routing(&nodes[0], &nodes[1]).await;
    }
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_preimage(gen_rand_sha256_hash())
        .payee_pub_key(nodes[recipient].pubkey.into())
        .allow_trampoline_routing(true)
        .build_with_sign(|hash| {
            SECP256K1.sign_ecdsa_recoverable(hash, &nodes[recipient].private_key.0)
        })
        .unwrap();
    let hash = *invoice.payment_hash();
    nodes[recipient].insert_invoice(invoice.clone(), None);
    nodes[0]
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            trampoline_hops: trampoline.then(|| vec![nodes[1].pubkey]),
            ..Default::default()
        })
        .await
        .unwrap();
    let channel = channels[payer];
    wait_until_timeout(5000, || {
        nodes[payer]
            .get_channel_actor_state(channel)
            .tlc_state
            .offered_tlcs
            .tlcs
            .iter()
            .any(|tlc| {
                tlc.payment_hash == hash && tlc.outbound_status() == OutboundTlcStatus::Committed
            })
    })
    .await;
    nodes[payer].send_shutdown(channel, true).await.unwrap();
    wait_until_timeout(5000, || {
        matches!(nodes[payer].get_channel_actor_state(channel).state,
        ChannelState::Closed(flags) if flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT))
    })
    .await;
    let mut closed = nodes[payer].get_channel_actor_state(channel);
    let tlc = closed
        .tlc_state
        .offered_tlcs
        .tlcs
        .iter_mut()
        .find(|tlc| tlc.payment_hash == hash)
        .unwrap();
    tlc.expiry = now_timestamp_as_millis_u64().saturating_sub(1);
    let tlc_id = tlc.tlc_id;
    let algorithm = tlc.hash_algorithm;
    nodes[payer]
        .update_channel_actor_state(
            closed,
            Some(ReloadParams {
                notify_changes: false,
            }),
        )
        .await;
    let actor = nodes[payer].get_channel_actor(channel).await.unwrap();
    actor
        .send_message(ChannelActorMessage::Event(
            ChannelEvent::MaintainChannelTlcs,
        ))
        .unwrap();
    ractor::call_t!(
        actor,
        |reply| ChannelActorMessage::Command(ChannelCommand::TestBarrier(reply)),
        5000
    )
    .unwrap();
    assert!(
        nodes[payer]
            .get_tlc(channel, tlc_id)
            .unwrap()
            .removed_reason
            .is_none(),
        "expiry without a confirmed chain outcome must stay pending"
    );
    assert_eq!(
        nodes[payer].get_payment_session(hash).unwrap().status,
        PaymentStatus::Inflight
    );
    if no_live {
        actor
            .send_message(ChannelActorMessage::Event(ChannelEvent::Stop(
                StopReason::Closed,
            )))
            .unwrap();
        wait_until_timeout(5000, || actor.get_status() == ractor::ActorStatus::Stopped).await;
        nodes[payer].node_info().await;
        assert!(nodes[payer].get_channel_actor(channel).await.is_none());
    }
    if restart {
        nodes[payer].stop().await;
    }
    nodes[payer].store.insert_onchain_tlc_settlement(
        &fiber_types::NodeId::local(),
        &channel,
        tlc_id,
        OnChainTlcSettlement {
            payment_hash: hash,
            hash_algorithm: algorithm,
            preimage: None,
            tx_hash: gen_rand_sha256_hash(),
            tlc_index: 0,
        },
    );
    if restart {
        nodes[payer].start().await;
        if trampoline {
            let (left, right) = nodes.split_at_mut(1);
            left[0].connect_to(&mut right[0]).await;
        }
    }
    if no_live {
        nodes[payer]
            .network_actor
            .send_message(NetworkActorMessage::new_command(
                FiberActorCommand::CheckChannels,
            ))
            .unwrap();
    } else {
        nodes[payer]
            .network_actor
            .send_message(NetworkActorMessage::new_command(
                FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                    channel_id: channel,
                    command: ChannelCommand::NotifyEvent(ChannelEvent::MaintainChannelTlcs),
                }),
            ))
            .unwrap();
    }
    wait_until_timeout(5000, || {
        nodes[payer].get_tlc(channel, tlc_id).is_some_and(|tlc| {
            tlc.applied_flags
                .contains(fiber_types::AppliedFlags::REMOVE)
        })
    })
    .await;
    nodes[payer].wait_until_failed(hash).await;
    nodes[payer].wait_until_no_inflight_payments().await;
    nodes[0].wait_until_failed(hash).await;
    // The confirmed timeout remains replayable, but cannot create new attempts.
    let attempts = nodes[payer].store.get_attempts(hash);
    assert_eq!(attempts.len(), 1);
    nodes[payer]
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::CheckChannels,
        ))
        .unwrap();
    nodes[payer].node_info().await;
    assert_eq!(nodes[payer].get_inflight_payment_count().await, 0);
    assert_eq!(
        nodes[payer].store.get_attempts(hash)[0].tried_times,
        attempts[0].tried_times
    );
}

#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_closed_channel_upstream_settlement_does_not_depend_on_check_channels() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        3,
    )
    .await;
    let [node_0, node_1, node_2] = nodes.try_into().expect("3 nodes");

    let hold_preimage = gen_rand_sha256_hash();
    let hold_invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_preimage(hold_preimage)
        .payee_pub_key(node_2.pubkey.into())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_2.private_key.0))
        .expect("build hold invoice");
    node_2.insert_invoice(hold_invoice.clone(), None);

    let payment_hash = *hold_invoice.payment_hash();
    let payment = node_0
        .send_payment(SendPaymentCommand {
            amount: Some(1000),
            max_fee_rate: Some(1000),
            invoice: Some(hold_invoice.to_string()),
            ..Default::default()
        })
        .await
        .expect("send payment to hold invoice");
    assert_eq!(payment.payment_hash, payment_hash);
    node_0.wait_until_inflight(payment_hash).await;

    wait_until(|| {
        node_1
            .get_channel_actor_state(channels[1])
            .tlc_state
            .offered_tlcs
            .tlcs
            .iter()
            .any(|tlc| tlc.payment_hash == payment_hash)
    })
    .await;

    let mut closed_downstream_state = node_1.get_channel_actor_state(channels[1]);
    let downstream_tlc = closed_downstream_state
        .tlc_state
        .offered_tlcs
        .tlcs
        .iter()
        .find(|tlc| tlc.payment_hash == payment_hash)
        .cloned()
        .expect("downstream tlc exists");
    let (previous_channel_id, previous_tlc_id) = downstream_tlc
        .forwarding_tlc
        .expect("downstream tlc should track the upstream forwarding tlc");
    assert_eq!(previous_channel_id, channels[0]);

    node_1
        .send_shutdown(channels[1], true)
        .await
        .expect("force shutdown downstream channel");

    wait_until(|| {
        matches!(
            node_1.get_channel_actor_state(channels[1]).state,
            ChannelState::Closed(flags)
                if flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL)
                    && flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT)
        )
    })
    .await;

    closed_downstream_state = node_1.get_channel_actor_state(channels[1]);
    closed_downstream_state
        .tlc_state
        .get_mut(&TLCId::Offered(downstream_tlc.id()))
        .expect("closed downstream tlc exists")
        .expiry = now_timestamp_as_millis_u64().saturating_sub(1);
    node_1
        .update_channel_actor_state(
            closed_downstream_state,
            Some(ReloadParams {
                notify_changes: false,
            }),
        )
        .await;

    node_1.store.insert_onchain_tlc_settlement(
        &fiber_types::NodeId::local(),
        &channels[1],
        TLCId::Offered(downstream_tlc.id()),
        OnChainTlcSettlement {
            payment_hash,
            hash_algorithm: HashAlgorithm::CkbHash,
            preimage: None,
            tx_hash: gen_rand_sha256_hash(),
            tlc_index: 0,
        },
    );

    node_1
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: channels[1],
                command: ChannelCommand::NotifyEvent(ChannelEvent::MaintainChannelTlcs),
            }),
        ))
        .expect("network actor alive");

    tokio::time::timeout(
        Duration::from_millis(800),
        node_0.wait_until_failed(payment_hash),
    )
    .await
    .expect("closed channel actor should fail the upstream payment without CheckChannels");

    assert_eq!(
        node_0.get_payment_status(payment_hash).await,
        PaymentStatus::Failed
    );
    assert!(matches!(
        node_1
            .get_tlc(channels[0], TLCId::Received(previous_tlc_id))
            .and_then(|tlc| tlc.removed_reason),
        Some(RemoveTlcReason::RemoveTlcFail(..))
    ));
}

// When the downstream force-closed channel reveals a preimage on-chain, the watchtower stores it
// in the watch-preimage table. The forwarding node must read that preimage and fulfill (not fail)
// the upstream TLC so the payment succeeds. The success path keys off the on-chain preimage marker
// only and must not depend on the `WithoutPreimage` on-chain fail marker.
#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_closed_channel_upstream_fulfillment_from_onchain_preimage() {
    assert_closed_channel_upstream_fulfillment(false).await;
}

#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_closed_channel_upstream_fulfillment_after_uncommitted_peer_fulfill() {
    assert_closed_channel_upstream_fulfillment(true).await;
}

#[cfg(feature = "watchtower")]
async fn assert_closed_channel_upstream_fulfillment(uncommitted_peer_fulfill: bool) {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        3,
    )
    .await;
    let [node_0, node_1, node_2] = nodes.try_into().expect("3 nodes");

    // Use a hold invoice so node_2 keeps the downstream TLC pending until we force-close, leaving an
    // offered TLC on node_1's downstream channel that can only be resolved on-chain.
    let hold_preimage = gen_rand_sha256_hash();
    let hold_invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_preimage(hold_preimage)
        .payee_pub_key(node_2.pubkey.into())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_2.private_key.0))
        .expect("build hold invoice");
    node_2.insert_invoice(hold_invoice.clone(), None);

    let payment_hash = *hold_invoice.payment_hash();
    let payment = node_0
        .send_payment(SendPaymentCommand {
            amount: Some(1000),
            max_fee_rate: Some(1000),
            invoice: Some(hold_invoice.to_string()),
            ..Default::default()
        })
        .await
        .expect("send payment to hold invoice");
    assert_eq!(payment.payment_hash, payment_hash);
    node_0.wait_until_inflight(payment_hash).await;

    wait_until(|| {
        node_1
            .get_channel_actor_state(channels[1])
            .tlc_state
            .offered_tlcs
            .tlcs
            .iter()
            .any(|tlc| tlc.payment_hash == payment_hash)
    })
    .await;

    let closed_downstream_state = node_1.get_channel_actor_state(channels[1]);
    let downstream_tlc = closed_downstream_state
        .tlc_state
        .offered_tlcs
        .tlcs
        .iter()
        .find(|tlc| tlc.payment_hash == payment_hash)
        .cloned()
        .expect("downstream tlc exists");
    let (previous_channel_id, previous_tlc_id) = downstream_tlc
        .forwarding_tlc
        .expect("downstream tlc should track the upstream forwarding tlc");
    assert_eq!(previous_channel_id, channels[0]);

    node_1
        .send_shutdown(channels[1], true)
        .await
        .expect("force shutdown downstream channel");

    wait_until(|| {
        matches!(
            node_1.get_channel_actor_state(channels[1]).state,
            ChannelState::Closed(flags)
                if flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL)
                    && flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT)
        )
    })
    .await;

    if uncommitted_peer_fulfill {
        // Restore the state left by a peer fulfill received before the close confirmed,
        // without relying on the mock chain's immediate confirmation timing.
        let mut state = node_1.get_channel_actor_state(channels[1]);
        state.tlc_state.set_offered_tlc_removed(
            downstream_tlc.id(),
            RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
                payment_preimage: hold_preimage,
            }),
        );
        assert!(state
            .tlc_state
            .get(&downstream_tlc.tlc_id)
            .unwrap()
            .removed_confirmed_at
            .is_none());
        node_1
            .update_channel_actor_state(
                state,
                Some(ReloadParams {
                    notify_changes: false,
                }),
            )
            .await;
    }

    // Simulate watchtower on-chain preimage discovery: only the preimage is stored, NOT the
    // `WithoutPreimage` (no-preimage) marker. The two are mutually exclusive; writing the settled
    // marker here would instead trip the fail path and drop the preimage.
    insert_onchain_preimage(&node_1.store, &channels[1], payment_hash, hold_preimage);

    node_1
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: channels[1],
                command: ChannelCommand::NotifyEvent(ChannelEvent::MaintainChannelTlcs),
            }),
        ))
        .expect("network actor alive");

    // node_0 (the payer) only reaches Success once it receives a RemoveTlcFulfill on channels[0]
    // from node_1, which proves the forwarding node fulfilled (not failed) the upstream TLC using
    // the on-chain preimage.
    wait_until_timeout(30_000, || {
        node_0
            .get_payment_session(payment_hash)
            .is_some_and(|session| session.status == PaymentStatus::Success)
    })
    .await;

    assert_eq!(
        node_0.get_payment_status(payment_hash).await,
        PaymentStatus::Success
    );
    // The upstream TLC must never be failed; once the fulfill handshake confirms, the TLC is pruned
    // from state, so a remaining record (if any) must carry the fulfill reason.
    assert!(matches!(
        node_1
            .get_tlc(channels[0], TLCId::Received(previous_tlc_id))
            .and_then(|tlc| tlc.removed_reason),
        None | Some(RemoveTlcReason::RemoveTlcFulfill(..))
    ));
}

// When the payer's own channel is force-closed and the downstream hop claims the offered TLC
// on-chain by revealing the preimage, the payer's watchtower stores it. The payer must read that
// preimage, mark its offered TLC fulfilled in channel state, and drive the payment session to
// Success (rather than letting it linger until it fails).
#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_payer_payment_success_from_onchain_preimage() {
    check_payer_onchain_execution(false).await;
}

#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_hosted_onchain_fulfill_does_not_complete_same_hash_public_session() {
    check_payer_onchain_execution(true).await;
}

#[cfg(feature = "watchtower")]
async fn check_payer_onchain_execution(hosted: bool) {
    init_tracing();

    let (nodes, channels) =
        create_n_nodes_network(&[((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT))], 2).await;
    let [node_0, node_1] = nodes.try_into().expect("2 nodes");

    // Hold invoice keeps the TLC pending so the payer's offered TLC can only be resolved on-chain.
    let hold_preimage = gen_rand_sha256_hash();
    let hold_invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_preimage(hold_preimage)
        .payee_pub_key(node_1.pubkey.into())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_1.private_key.0))
        .expect("build hold invoice");
    node_1.insert_invoice(hold_invoice.clone(), None);

    let payment_hash = *hold_invoice.payment_hash();
    node_0
        .send_payment(SendPaymentCommand {
            amount: Some(1000),
            max_fee_rate: Some(1000),
            invoice: Some(hold_invoice.to_string()),
            ..Default::default()
        })
        .await
        .expect("send payment to hold invoice");
    node_0.wait_until_inflight(payment_hash).await;
    wait_for_tlc_sync(&node_0, &node_1, channels[0], 1).await;

    let offered_tlc_id = node_0
        .get_channel_actor_state(channels[0])
        .tlc_state
        .offered_tlcs
        .tlcs
        .iter()
        .find(|tlc| tlc.payment_hash == payment_hash)
        .map(|tlc| tlc.tlc_id)
        .expect("payer offered tlc exists");
    assert!(matches!(offered_tlc_id, TLCId::Offered(_)));
    assert_ne!(
        node_0
            .get_tlc(channels[0], offered_tlc_id)
            .expect("payer offered tlc exists")
            .outbound_status(),
        fiber_types::OutboundTlcStatus::LocalAnnounced,
        "TLC must be committed before force-close so on-chain fulfillment can settle it"
    );

    let mut key = crate::fiber_types::PaymentSessionKey::from(payment_hash);
    let original = node_0.store.get_payment_session(key).unwrap();
    if hosted {
        let scope = crate::fiber_types::UpstreamTlcKey {
            incoming_channel_id: gen_rand_sha256_hash(),
            incoming_tlc_id: 7,
        };
        key.upstream_tlc_key = Some(scope);
        let mut scoped = original.clone();
        scoped.request.upstream_tlc_key = Some(scope);
        node_0.store.insert_payment_session(scoped);
        for mut attempt in original.attempts().cloned() {
            attempt.upstream_tlc_key = Some(scope);
            node_0.store.insert_attempt(attempt);
        }
        let mut channel = node_0.get_channel_actor_state(channels[0]);
        channel
            .tlc_state
            .get_mut(&offered_tlc_id)
            .unwrap()
            .upstream_tlc_key = Some(scope);
        node_0
            .update_channel_actor_state(
                channel,
                Some(ReloadParams {
                    notify_changes: false,
                }),
            )
            .await;
    }

    node_0
        .send_shutdown(channels[0], true)
        .await
        .expect("force shutdown payer channel");
    wait_until(|| {
        matches!(
            node_0.get_channel_actor_state(channels[0]).state,
            ChannelState::Closed(flags)
                if flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT)
        )
    })
    .await;

    // Simulate the watchtower observing the preimage on-chain on the payer's own channel.
    insert_onchain_preimage(&node_0.store, &channels[0], payment_hash, hold_preimage);

    node_0
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: channels[0],
                command: ChannelCommand::NotifyEvent(ChannelEvent::MaintainChannelTlcs),
            }),
        ))
        .expect("network actor alive");

    wait_until_timeout(30_000, || {
        node_0
            .store
            .get_payment_session(key)
            .is_some_and(|session| session.status == PaymentStatus::Success)
    })
    .await;
    assert_eq!(
        node_0.store.get_payment_session(key).unwrap().status,
        PaymentStatus::Success
    );

    // The offered TLC is marked fulfilled in the payer's (force-closed) channel state.
    assert!(matches!(
        node_0
            .get_tlc(channels[0], offered_tlc_id)
            .and_then(|tlc| tlc.removed_reason),
        Some(RemoveTlcReason::RemoveTlcFulfill(..))
    ));

    let preimage_record = crate::store::store_impl::KeyValue::Preimage(payment_hash, hold_preimage);
    let persisted_preimage = fiber_store::backend::StorageBackend::get(
        &node_0.store,
        crate::store::store_impl::StoreKeyValue::key(&preimage_record),
    );
    assert_eq!(
        persisted_preimage,
        Some(crate::store::store_impl::StoreKeyValue::value(
            &preimage_record
        )),
        "on-chain payment success must persist a normal preimage record so CCH observes the same success signal as off-chain fulfillment"
    );
    if hosted {
        let ordinary = node_0.store.get_payment_session(payment_hash).unwrap();
        assert_eq!(ordinary.status, PaymentStatus::Inflight);
        assert_eq!(
            bincode::serialize(&ordinary).unwrap(),
            bincode::serialize(&original).unwrap()
        );
        assert!(ordinary
            .attempts()
            .all(|attempt| attempt.preimage.is_none()));
    }
}

#[cfg(feature = "watchtower")]
struct MppRemoteRemovedPayerFixture {
    payer: NetworkNode,
    _payee: NetworkNode,
    stuck_channel_actor: ractor::ActorRef<ChannelActorMessage>,
    stuck_channel_id: Hash256,
    payment_hash: Hash256,
    payment_preimage: Hash256,
    completed_attempt_id: Option<u64>,
    stuck_attempt_id: Option<u64>,
    stuck_tlc_id: u64,
    retry_channel_ids: Vec<Hash256>,
}

#[cfg(feature = "watchtower")]
impl MppRemoteRemovedPayerFixture {
    fn attempt_status(&self, attempt_id: Option<u64>) -> Option<AttemptStatus> {
        self.payer
            .get_payment_session(self.payment_hash)
            .and_then(|session| {
                session
                    .attempts()
                    .find(|attempt| Some(attempt.id) == attempt_id)
                    .map(|attempt| attempt.status)
            })
    }

    fn attempt_statuses(&self) -> Vec<(u64, AttemptStatus)> {
        self.payer
            .get_payment_session(self.payment_hash)
            .expect("payer payment session exists")
            .attempts()
            .map(|attempt| (attempt.id, attempt.status))
            .collect()
    }

    fn stuck_tlc(&self) -> TlcInfo {
        self.payer
            .get_tlc(self.stuck_channel_id, TLCId::Offered(self.stuck_tlc_id))
            .expect("remote-removed payer TLC exists")
    }

    fn notify_maintain_channel_tlcs(&self) {
        self.payer
            .network_actor
            .send_message(NetworkActorMessage::new_command(
                FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                    channel_id: self.stuck_channel_id,
                    command: ChannelCommand::NotifyEvent(ChannelEvent::MaintainChannelTlcs),
                }),
            ))
            .expect("network actor alive");
    }

    fn insert_onchain_settlement(&self) {
        insert_onchain_preimage(
            &self.payer.store,
            &self.stuck_channel_id,
            self.payment_hash,
            self.payment_preimage,
        );
    }

    async fn channel_barrier(&self) {
        ractor::call_t!(
            self.stuck_channel_actor.clone(),
            |reply| ChannelActorMessage::Command(ChannelCommand::TestBarrier(reply)),
            5_000
        )
        .expect("stuck channel actor must process the barrier");
    }

    fn assert_channel_running(&self) {
        assert_eq!(
            self.stuck_channel_actor.get_status(),
            ractor::ActorStatus::Running,
            "reconciliation must not crash the stuck channel actor"
        );
    }

    async fn reaches_success(&self) -> bool {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if self.payer.get_payment_status(self.payment_hash).await == PaymentStatus::Success
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .is_ok()
    }

    fn assert_pre_reconcile_state(&self) {
        assert_eq!(
            self.attempt_status(self.completed_attempt_id),
            Some(AttemptStatus::Success)
        );
        assert_eq!(
            self.attempt_status(self.stuck_attempt_id),
            Some(AttemptStatus::Inflight)
        );
        let tlc = self.stuck_tlc();
        assert_eq!(tlc.outbound_status(), OutboundTlcStatus::RemoteRemoved);
        assert!(matches!(
            tlc.removed_reason,
            Some(RemoveTlcReason::RemoveTlcFulfill(..))
        ));
        assert_eq!(tlc.removed_confirmed_at, None);
    }
}

#[cfg(feature = "watchtower")]
async fn setup_mpp_remote_removed_payer_fixture() -> MppRemoteRemovedPayerFixture {
    setup_mpp_remote_removed_payer_fixture_with_parts(2).await
}

#[cfg(feature = "watchtower")]
async fn setup_mpp_remote_removed_payer_fixture_with_parts(
    payment_parts: usize,
) -> MppRemoteRemovedPayerFixture {
    setup_mpp_remote_removed_payer_fixture_with_retry_channels(payment_parts, 0).await
}

#[cfg(feature = "watchtower")]
async fn setup_mpp_remote_removed_payer_fixture_with_retry_channels(
    payment_parts: usize,
    retry_channel_count: usize,
) -> MppRemoteRemovedPayerFixture {
    assert!(
        payment_parts >= 2,
        "fixture requires at least two MPP parts"
    );
    let part_amount = 10_000_000_000;
    let total_amount = part_amount * payment_parts as u128;
    let channel_specs =
        vec![((0, 1), (MIN_RESERVED_CKB + part_amount, MIN_RESERVED_CKB)); payment_parts];
    let (nodes, channels) = create_n_nodes_network(&channel_specs, 2).await;
    let [mut node_0, mut node_1] = nodes.try_into().expect("2 nodes");

    let payment_preimage = gen_rand_sha256_hash();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(total_amount))
        .payment_preimage(payment_preimage)
        .payee_pub_key(node_1.pubkey.into())
        .allow_mpp(true)
        .payment_secret(gen_rand_sha256_hash())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_1.private_key.0))
        .expect("build MPP hold invoice");
    node_1.insert_invoice(invoice.clone(), None);

    let payment_hash = *invoice.payment_hash();
    node_0
        .send_payment(SendPaymentCommand {
            max_parts: Some(payment_parts as u64),
            invoice: Some(invoice.to_string()),
            ..Default::default()
        })
        .await
        .expect("send MPP payment");
    node_0.wait_until_inflight(payment_hash).await;

    wait_until_timeout(30_000, || {
        channels.iter().all(|channel_id| {
            node_0
                .get_channel_actor_state(*channel_id)
                .tlc_state
                .offered_tlcs
                .tlcs
                .iter()
                .any(|tlc| {
                    tlc.payment_hash == payment_hash
                        && tlc.outbound_status() == OutboundTlcStatus::Committed
                })
        })
    })
    .await;

    let offered_tlc = |channel_id| {
        node_0
            .get_channel_actor_state(channel_id)
            .tlc_state
            .offered_tlcs
            .tlcs
            .iter()
            .find(|tlc| tlc.payment_hash == payment_hash)
            .cloned()
            .expect("payer offered MPP TLC exists")
    };
    let channel_tlcs = channels
        .iter()
        .map(|channel_id| offered_tlc(*channel_id))
        .collect::<Vec<_>>();
    let stuck_channel_index = channel_tlcs
        .iter()
        .position(|tlc| tlc.attempt_id == Some(1))
        .expect("the first MPP attempt id is allocated from one");
    let completed_channel_index = (0..channel_tlcs.len())
        .find(|index| *index != stuck_channel_index)
        .expect("fixture has another MPP part to complete normally");
    let completed_tlc = channel_tlcs[completed_channel_index].clone();
    let stuck_tlc = channel_tlcs[stuck_channel_index].clone();
    let stuck_channel_id = channels[stuck_channel_index];
    assert_ne!(completed_tlc.attempt_id, stuck_tlc.attempt_id);

    // Model the online split that completed normally. This leaves the aggregate MPP session
    // successful while the force-closed split has not delivered its payer completion event.
    node_0
        .network_actor
        .send_message(NetworkActorMessage::new_event(
            FiberActorEvent::TlcRemoveReceived(
                payment_hash.into(),
                completed_tlc.attempt_id,
                RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill { payment_preimage }),
                None,
            ),
        ))
        .expect("network actor alive");
    wait_until_timeout(10_000, || {
        node_0
            .get_payment_session(payment_hash)
            .is_some_and(|session| {
                session.status == PaymentStatus::Success
                    && session
                        .attempts()
                        .any(|attempt| attempt.status == AttemptStatus::Success)
            })
    })
    .await;
    let TLCId::Offered(stuck_tlc_id) = stuck_tlc.tlc_id else {
        panic!("payer TLC must be offered");
    };
    // Deliver the fulfill through the real peer-message handler. The test-only lookup only
    // exposes the live actor selected by channel id; all state transitions remain production code.
    let stuck_channel_actor = node_0
        .get_channel_actor(stuck_channel_id)
        .await
        .expect("stuck payer channel actor is live");
    stuck_channel_actor
        .send_message(ChannelActorMessage::PeerMessage(
            FiberChannelMessage::RemoveTlc(RemoveTlc {
                channel_id: stuck_channel_id,
                tlc_id: stuck_tlc_id,
                reason: RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill { payment_preimage }),
            }),
        ))
        .expect("stuck payer channel actor alive");
    wait_until_timeout(10_000, || {
        node_0
            .get_tlc(stuck_channel_id, TLCId::Offered(stuck_tlc_id))
            .is_some_and(|tlc| {
                tlc.outbound_status() == OutboundTlcStatus::RemoteRemoved
                    && matches!(
                        tlc.removed_reason,
                        Some(RemoveTlcReason::RemoveTlcFulfill(..))
                    )
            })
    })
    .await;
    assert_eq!(
        node_0.store.get_preimage(&payment_hash),
        Some(payment_preimage),
        "the peer-message handler must persist the learned preimage"
    );

    // Model A observing B's already-broadcast force-close before the remove commitment handshake
    // reaches `apply_remove_tlc_operation`. This is a legitimate transition from ChannelReady and
    // leaves the peer-message-produced RemoteRemoved state durable on the closed channel.
    let tx_hash = TransactionBuilder::default().build().hash();
    node_0
        .network_actor
        .send_message(NetworkActorMessage::new_event(
            FiberActorEvent::ClosingTransactionConfirmed(
                node_1.pubkey,
                stuck_channel_id,
                tx_hash,
                true,
                false,
            ),
        ))
        .expect("payer network actor alive");
    wait_until_timeout(10_000, || {
        matches!(
            node_0.get_channel_actor_state(stuck_channel_id).state,
            ChannelState::Closed(flags)
                if flags.contains(CloseFlags::UNCOOPERATIVE_REMOTE)
                    && flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT)
        )
    })
    .await;

    // Retry-specific tests need unused first-hop capacity that did not participate in the old
    // payment. Opening these channels only after the old MPP parts are fixed guarantees that a
    // later replacement attempt is backed by a real new TLC on a different channel.
    let mut retry_channel_ids = Vec::with_capacity(retry_channel_count);
    for _ in 0..retry_channel_count {
        let (channel_id, _) = establish_channel_between_nodes(
            &mut node_0,
            &mut node_1,
            ChannelParameters {
                a_max_tlc_value_in_flight: Some(total_amount),
                b_max_tlc_value_in_flight: Some(total_amount),
                ..ChannelParameters::new(MIN_RESERVED_CKB + total_amount, MIN_RESERVED_CKB)
            },
        )
        .await;
        retry_channel_ids.push(channel_id);
    }
    if retry_channel_count > 0 {
        wait_for_network_graph_update(&node_0, payment_parts + retry_channel_count).await;
    }

    // The synthetic payee is normally no longer part of the scenario after delivering the
    // fulfill. Retry tests keep it online only so production route finding and AddTlc can create a
    // real replacement TLC on the freshly opened channel.
    if retry_channel_count == 0 {
        node_1.stop().await;
    }

    let fixture = MppRemoteRemovedPayerFixture {
        payer: node_0,
        _payee: node_1,
        stuck_channel_actor,
        stuck_channel_id,
        payment_hash,
        payment_preimage,
        completed_attempt_id: completed_tlc.attempt_id,
        stuck_attempt_id: stuck_tlc.attempt_id,
        stuck_tlc_id,
        retry_channel_ids,
    };
    fixture.assert_pre_reconcile_state();
    fixture
}

// Reproduces the payer-side state reported by the PR #1512 integration test: one MPP part has
// completed off-chain, while the other part learned the fulfill from its peer but force-closed
// before the removal was commitment-confirmed. The latter TLC is therefore already
// `RemoteRemoved` with a fulfill reason, but its payment attempt is still `Inflight`. Once the
// same preimage is verified on-chain, reconciliation must deliver the missing payer completion
// event without trying to mark the TLC removed a second time.
#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_mpp_payer_remote_removed_attempt_succeeds_from_onchain_preimage() {
    init_tracing();

    let fixture = setup_mpp_remote_removed_payer_fixture().await;
    fixture.insert_onchain_settlement();
    fixture.notify_maintain_channel_tlcs();
    fixture.payer.node_info().await;
    fixture.channel_barrier().await;

    let reached_success = fixture.reaches_success().await;
    fixture.assert_channel_running();
    assert!(
        reached_success,
        "on-chain confirmation of the RemoteRemoved MPP split must complete the payer payment; status={:?}, attempts={:?}",
        fixture.payer.get_payment_status(fixture.payment_hash).await,
        fixture.attempt_statuses()
    );
}

// The fulfill and attempt state are durable. If the payer restarts before reconciliation, the
// no-live-channel fallback must recover the same missing completion event from persisted state.
#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_mpp_payer_remote_removed_attempt_succeeds_after_restart() {
    init_tracing();

    let mut fixture = setup_mpp_remote_removed_payer_fixture().await;
    fixture.payer.restart().await;
    fixture.stuck_channel_actor = fixture
        .payer
        .get_channel_actor(fixture.stuck_channel_id)
        .await
        .expect("restart restores the closed watch-chain actor");
    fixture.assert_pre_reconcile_state();

    // Stop the restored watch-chain actor so CheckChannels must use the persisted-state fallback,
    // matching a restart window where the channel actor is unavailable.
    fixture
        .payer
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: fixture.stuck_channel_id,
                command: ChannelCommand::NotifyEvent(ChannelEvent::Stop(StopReason::Closed)),
            }),
        ))
        .expect("network actor alive");
    wait_until_timeout(10_000, || {
        fixture.stuck_channel_actor.get_status() == ractor::ActorStatus::Stopped
    })
    .await;
    // The stopped actor enqueues ChannelActorStopped from post_stop. This NetworkActor RPC is a
    // barrier proving that event was consumed and the channel was removed from the live map.
    fixture.payer.node_info().await;
    assert!(
        fixture
            .payer
            .get_channel_actor(fixture.stuck_channel_id)
            .await
            .is_none(),
        "CheckChannels must exercise the no-live-channel fallback"
    );
    fixture.assert_pre_reconcile_state();

    fixture.insert_onchain_settlement();
    fixture
        .payer
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::CheckChannels,
        ))
        .expect("network actor alive");
    fixture.payer.node_info().await;

    let reached_success = fixture.reaches_success().await;
    assert!(
        reached_success,
        "restart/no-live reconciliation must complete the RemoteRemoved MPP split; status={:?}, attempts={:?}",
        fixture.payer.get_payment_status(fixture.payment_hash).await,
        fixture.attempt_statuses()
    );
}

// Watchtower and startup scans can report the same settlement repeatedly. After the first
// successful reconciliation, subsequent scans must not emit another payer completion event or
// mutate the already-reconciled TLC/payment state.
#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_mpp_payer_remote_removed_onchain_reconciliation_is_idempotent() {
    init_tracing();

    let mut fixture = setup_mpp_remote_removed_payer_fixture().await;
    fixture
        .payer
        .add_unexpected_events(vec!["panic".to_string(), "panicked".to_string()])
        .await;
    fixture.insert_onchain_settlement();
    fixture.notify_maintain_channel_tlcs();
    fixture.payer.node_info().await;
    fixture.channel_barrier().await;
    assert!(
        fixture.reaches_success().await,
        "first reconciliation must complete the payer before idempotency can be checked; status={:?}, attempts={:?}",
        fixture.payer.get_payment_status(fixture.payment_hash).await,
        fixture.attempt_statuses()
    );
    fixture.assert_channel_running();

    let tlc_after_first_scan = fixture.stuck_tlc();
    let attempts_after_first_scan = fixture.attempt_statuses();
    tokio::time::sleep(Duration::from_millis(200)).await;
    while fixture.payer.event_emitter.try_recv().is_ok() {}

    for _ in 0..3 {
        fixture.notify_maintain_channel_tlcs();
    }
    fixture.payer.node_info().await;
    fixture.channel_barrier().await;
    fixture.assert_channel_running();
    // Any duplicate TlcRemoveReceived emitted by the ChannelActor is queued back to the
    // NetworkActor. Cross that mailbox as well, then give the event-forwarding task a bounded
    // window to publish the corresponding debug notification before asserting its absence.
    fixture.payer.node_info().await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    let mut duplicate_completion_events = 0;
    let mut duplicate_payment_actor_starts = 0;
    while let Ok(event) = fixture.payer.event_emitter.try_recv() {
        if let NetworkServiceEvent::DebugEvent(DebugEvent::Common(message)) = event {
            if message.starts_with("after on_remove_tlc_event session_status:") {
                duplicate_completion_events += 1;
            } else if message.starts_with("payment actor start:") {
                duplicate_payment_actor_starts += 1;
            }
        }
    }
    assert_eq!(
        duplicate_completion_events, 0,
        "repeated settlement scans must not emit duplicate TlcRemoveReceived events"
    );
    assert_eq!(
        duplicate_payment_actor_starts, 0,
        "repeated settlement scans must not restart an already-completed payment actor"
    );
    assert_eq!(fixture.stuck_tlc(), tlc_after_first_scan);
    assert_eq!(fixture.attempt_statuses(), attempts_after_first_scan);
    assert_eq!(
        fixture.payer.get_payment_status(fixture.payment_hash).await,
        PaymentStatus::Success
    );
    assert!(
        fixture
            .payer
            .get_triggered_unexpected_events()
            .await
            .is_empty(),
        "repeated reconciliation must not panic"
    );
}

// Attempt and aggregate session records are separate writes. If the node crashes after writing
// the successful attempt but before writing the successful session, loading the session will
// optimistically recompute Success from its attempts even though the durable session record is
// still Inflight. Reconciliation must not mistake that computed value for a completed previous
// run: startup must finish the persisted session write through its payment actor.
#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_mpp_payer_onchain_reconciliation_repairs_partial_session_commit_after_restart() {
    init_tracing();

    let mut fixture = setup_mpp_remote_removed_payer_fixture().await;
    let attempt_id = fixture
        .stuck_attempt_id
        .expect("remote-removed payer TLC has an attempt id");
    let mut attempt = fixture
        .payer
        .store
        .get_attempt(fixture.payment_hash, attempt_id)
        .expect("remote-removed payer attempt exists");
    attempt.set_success_status();
    attempt.preimage = Some(fixture.payment_preimage);
    fixture.payer.store.insert_attempt(attempt);
    // Preserve an old session write while its valid fulfillment proof is already durable.
    let mut stale_session = fixture
        .payer
        .get_payment_session(fixture.payment_hash)
        .unwrap();
    stale_session.status = PaymentStatus::Inflight;
    fixture.payer.store.insert_payment_session(stale_session);

    assert_eq!(
        fixture
            .payer
            .store
            .get_persisted_payment_status(fixture.payment_hash),
        Some(PaymentStatus::Inflight),
        "the fixture must model a crash before the aggregate session write"
    );
    assert_eq!(
        fixture
            .payer
            .get_payment_session(fixture.payment_hash)
            .expect("payer payment session exists")
            .status,
        PaymentStatus::Success,
        "normal session loading must expose why the persisted status needs a separate check"
    );

    fixture.payer.restart().await;
    fixture.stuck_channel_actor = fixture
        .payer
        .get_channel_actor(fixture.stuck_channel_id)
        .await
        .expect("restart restores the closed watch-chain actor");
    while fixture.payer.event_emitter.try_recv().is_ok() {}

    fixture.insert_onchain_settlement();
    fixture.notify_maintain_channel_tlcs();
    fixture.payer.node_info().await;
    fixture.channel_barrier().await;
    wait_until_timeout(10_000, || {
        fixture
            .payer
            .store
            .get_persisted_payment_status(fixture.payment_hash)
            == Some(PaymentStatus::Success)
    })
    .await;

    fixture.payer.node_info().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut payment_actor_starts = 0;
    while let Ok(event) = fixture.payer.event_emitter.try_recv() {
        if matches!(
            event,
            NetworkServiceEvent::DebugEvent(DebugEvent::Common(message))
                if message.starts_with("payment actor start:")
        ) {
            payment_actor_starts += 1;
        }
    }
    assert_eq!(
        payment_actor_starts, 0,
        "startup repairs the session before an idempotent chain scan"
    );
}

// A valid partial-MPP preimage prevents another payment generation even when a healthy
// unused route is available. Remaining on-chain scans only finish the existing attempts.
#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_mpp_payer_preimage_prevents_retry_after_partial_success() {
    init_tracing();
    let fixture = setup_mpp_remote_removed_payer_fixture_with_retry_channels(3, 1).await;
    assert_eq!(fixture.retry_channel_ids.len(), 1);
    fixture.insert_onchain_settlement();
    fixture.notify_maintain_channel_tlcs();
    fixture.payer.node_info().await;
    fixture.channel_barrier().await;
    let session = fixture
        .payer
        .get_payment_session(fixture.payment_hash)
        .unwrap();
    assert_eq!(session.status, PaymentStatus::Success);
    let before = fixture.payer.store.get_attempts(fixture.payment_hash);
    let retry = fixture
        .payer
        .send_payment(SendPaymentCommand {
            invoice: session.request.invoice.clone(),
            max_parts: Some(3),
            ..Default::default()
        })
        .await;
    assert!(
        retry.is_err(),
        "a learned preimage must prevent another payment generation"
    );
    fixture.notify_maintain_channel_tlcs();
    fixture.payer.node_info().await;
    fixture.channel_barrier().await;
    let after = fixture.payer.store.get_attempts(fixture.payment_hash);
    assert_eq!(before.len(), after.len());
    for old in before {
        let current = after.iter().find(|attempt| attempt.id == old.id).unwrap();
        assert_eq!(old.tried_times, current.tried_times);
    }
}

// One MPP shard can be durably fulfilled on-chain while the requested amount is still incomplete.
// The existing PaymentActor continues claiming the pending shard. A repeated settlement scan
// should acknowledge the already-reconciled shard without starting a new
// actor.
#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_mpp_payer_partial_onchain_reconciliation_does_not_restart_payment_actor() {
    init_tracing();

    // Three real route parts keep the aggregate payment incomplete after the first two parts
    // succeed: one completed normally, one is reconciled below, and one remains in flight.
    let mut fixture = setup_mpp_remote_removed_payer_fixture_with_parts(3).await;
    let attempt_id = fixture
        .stuck_attempt_id
        .expect("remote-removed payer TLC has an attempt id");

    fixture.insert_onchain_settlement();
    fixture.notify_maintain_channel_tlcs();
    fixture.payer.node_info().await;
    fixture.channel_barrier().await;
    let reconciled_attempt = fixture
        .payer
        .store
        .get_attempt(fixture.payment_hash, attempt_id)
        .expect("the reconciled attempt is durable");
    assert_eq!(reconciled_attempt.status, AttemptStatus::Success);
    assert_eq!(
        reconciled_attempt.preimage,
        Some(fixture.payment_preimage),
        "the first scan must durably reconcile the exact on-chain shard"
    );
    assert_eq!(
        fixture
            .payer
            .store
            .get_persisted_payment_status(fixture.payment_hash),
        Some(PaymentStatus::Success),
        "a valid preimage succeeds while the third shard continues claiming"
    );
    assert_eq!(
        fixture
            .payer
            .get_payment_session(fixture.payment_hash)
            .expect("payer payment session exists")
            .attempts()
            .filter(|attempt| attempt.status == AttemptStatus::Inflight)
            .count(),
        1,
        "exactly one real MPP shard must still be in flight"
    );

    assert_eq!(fixture.payer.get_inflight_payment_count().await, 1);

    let payment_actor_name = format!(
        "Payment-{} Node({:?})",
        fixture.payment_hash,
        fixture.payer.network_actor.get_name()
    );
    let payment_actor: ractor::ActorRef<PaymentActorMessage> =
        ractor::registry::where_is(payment_actor_name.clone())
            .expect("the partial payment actor is still running after reconciliation")
            .into();
    payment_actor
        .send_message(PaymentActorMessage::CheckPaymentStatus)
        .expect("partial payment actor accepts its periodic status check");
    fixture.payer.node_info().await;
    assert_ne!(
        payment_actor.get_status(),
        ractor::ActorStatus::Stopped,
        "claiming must keep the existing result consumer available"
    );
    assert!(ractor::registry::where_is(payment_actor_name).is_some());

    tokio::time::sleep(Duration::from_millis(200)).await;
    while fixture.payer.event_emitter.try_recv().is_ok() {}
    fixture.notify_maintain_channel_tlcs();
    fixture.payer.node_info().await;
    fixture.channel_barrier().await;
    fixture.payer.node_info().await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    let mut duplicate_payment_actor_starts = 0;
    while let Ok(event) = fixture.payer.event_emitter.try_recv() {
        if matches!(
            event,
            NetworkServiceEvent::DebugEvent(DebugEvent::Common(message))
                if message.starts_with("payment actor start:")
        ) {
            duplicate_payment_actor_starts += 1;
        }
    }
    assert_eq!(
        duplicate_payment_actor_starts, 0,
        "an already-reconciled partial MPP shard must not restart PaymentActor on every scan"
    );
}

// When the payee's channel is force-closed with a still-pending received TLC, the payee claims it
// on-chain with the invoice preimage. Once the watchtower observes that on-chain settlement, the
// payee must mark the received TLC fulfilled in channel state and, since the invoice is now fully
// paid, move the invoice to `Paid`.
#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_payee_invoice_paid_from_onchain_preimage() {
    init_tracing();

    let (nodes, channels) =
        create_n_nodes_network(&[((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT))], 2).await;
    let [node_0, node_1] = nodes.try_into().expect("2 nodes");

    // Hold invoice so the payee keeps the received TLC pending until on-chain settlement.
    let hold_preimage = gen_rand_sha256_hash();
    let hold_invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_preimage(hold_preimage)
        .payee_pub_key(node_1.pubkey.into())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_1.private_key.0))
        .expect("build hold invoice");
    node_1.insert_invoice(hold_invoice.clone(), None);

    let payment_hash = *hold_invoice.payment_hash();
    node_0
        .send_payment(SendPaymentCommand {
            amount: Some(1000),
            max_fee_rate: Some(1000),
            invoice: Some(hold_invoice.to_string()),
            ..Default::default()
        })
        .await
        .expect("send payment to hold invoice");
    wait_for_tlc_sync(&node_0, &node_1, channels[0], 1).await;
    let received_tlc_id = node_1
        .get_channel_actor_state(channels[0])
        .tlc_state
        .received_tlcs
        .tlcs
        .iter()
        .find(|tlc| tlc.payment_hash == payment_hash)
        .map(|tlc| tlc.tlc_id)
        .expect("payee received tlc exists");
    assert!(matches!(received_tlc_id, TLCId::Received(_)));
    assert_ne!(
        node_1.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Paid)
    );

    node_1
        .send_shutdown(channels[0], true)
        .await
        .expect("force shutdown payee channel");
    wait_until_timeout(10_000, || {
        matches!(
            node_1.get_channel_actor_state(channels[0]).state,
            ChannelState::Closed(flags)
                if flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT)
        )
    })
    .await;

    // Simulate the watchtower observing the payee's on-chain claim (preimage revealed on-chain).
    insert_onchain_preimage(&node_1.store, &channels[0], payment_hash, hold_preimage);

    node_1
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: channels[0],
                command: ChannelCommand::NotifyEvent(ChannelEvent::MaintainChannelTlcs),
            }),
        ))
        .expect("network actor alive");

    wait_until_timeout(30_000, || {
        node_1.get_invoice_status(&payment_hash) == Some(CkbInvoiceStatus::Paid)
    })
    .await;

    // The received TLC is marked fulfilled in the payee's (force-closed) channel state.
    assert!(matches!(
        node_1
            .get_tlc(channels[0], received_tlc_id)
            .and_then(|tlc| tlc.removed_reason),
        Some(RemoveTlcReason::RemoveTlcFulfill(..))
    ));
}

// Mirrors the CCH receive-btc force-close timing: the channel settlement completion can be
// observed before the payee's on-chain preimage claim is discovered. The invoice must still
// converge to Paid once the later on-chain preimage settlement is recorded.
#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_payee_invoice_paid_when_onchain_preimage_arrives_after_settlement_completion() {
    init_tracing();

    let (nodes, channels) =
        create_n_nodes_network(&[((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT))], 2).await;
    let [node_0, node_1] = nodes.try_into().expect("2 nodes");

    let hold_preimage = gen_rand_sha256_hash();
    let hold_invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_preimage(hold_preimage)
        .payee_pub_key(node_1.pubkey.into())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_1.private_key.0))
        .expect("build hold invoice");
    node_1.insert_invoice(hold_invoice.clone(), None);

    let payment_hash = *hold_invoice.payment_hash();
    node_0
        .send_payment(SendPaymentCommand {
            amount: Some(1000),
            max_fee_rate: Some(1000),
            invoice: Some(hold_invoice.to_string()),
            ..Default::default()
        })
        .await
        .expect("send payment to hold invoice");
    wait_for_tlc_sync(&node_0, &node_1, channels[0], 1).await;

    let received_tlc_id = node_1
        .get_channel_actor_state(channels[0])
        .tlc_state
        .received_tlcs
        .tlcs
        .iter()
        .find(|tlc| tlc.payment_hash == payment_hash)
        .map(|tlc| tlc.tlc_id)
        .expect("payee received tlc exists");

    node_1
        .send_shutdown(channels[0], true)
        .await
        .expect("force shutdown payee channel");
    wait_until_timeout(10_000, || {
        matches!(
            node_1.get_channel_actor_state(channels[0]).state,
            ChannelState::Closed(flags)
                if flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT)
        )
    })
    .await;

    node_1
        .network_actor
        .send_message(NetworkActorMessage::new_event(
            FiberActorEvent::ChannelSettlementCompleted(channels[0]),
        ))
        .expect("network actor alive");
    wait_until_timeout(10_000, || {
        matches!(
            node_1.get_channel_actor_state(channels[0]).state,
            ChannelState::Closed(flags)
                if flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT)
                    && flags.contains(CloseFlags::ONCHAIN_SETTLEMENT_CONFIRMED)
        )
    })
    .await;
    assert_ne!(
        node_1.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Paid),
        "the invoice cannot be marked paid until an on-chain preimage settlement is recorded"
    );

    insert_onchain_preimage(&node_1.store, &channels[0], payment_hash, hold_preimage);
    node_1
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: channels[0],
                command: ChannelCommand::NotifyEvent(ChannelEvent::MaintainChannelTlcs),
            }),
        ))
        .expect("network actor alive");

    wait_until_timeout(30_000, || {
        node_1.get_invoice_status(&payment_hash) == Some(CkbInvoiceStatus::Paid)
    })
    .await;
    assert!(matches!(
        node_1
            .get_tlc(channels[0], received_tlc_id)
            .and_then(|tlc| tlc.removed_reason),
        Some(RemoveTlcReason::RemoveTlcFulfill(..))
    ));
}

// Mirrors the receive-btc hold-invoice path: the payee created an invoice with only a payment
// hash, the peer force-closed before the preimage was revealed, and the payee calls settle_invoice
// only after the channel is already waiting for on-chain settlement.
#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_hold_invoice_paid_when_settled_after_remote_force_close_and_onchain_preimage() {
    init_tracing();

    let (nodes, channels) =
        create_n_nodes_network(&[((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT))], 2).await;
    let [node_0, node_1] = nodes.try_into().expect("2 nodes");

    let payment_preimage = gen_rand_sha256_hash();
    let payment_hash: Hash256 = HashAlgorithm::Sha256.hash(payment_preimage.as_ref()).into();
    let hold_invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_hash(payment_hash)
        .hash_algorithm(HashAlgorithm::Sha256)
        .payee_pub_key(node_1.pubkey.into())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_1.private_key.0))
        .expect("build hold invoice");
    node_1.insert_invoice(hold_invoice.clone(), None);

    node_0
        .send_payment(SendPaymentCommand {
            amount: Some(1000),
            max_fee_rate: Some(1000),
            invoice: Some(hold_invoice.to_string()),
            ..Default::default()
        })
        .await
        .expect("send payment to hold invoice");
    node_0.wait_until_inflight(payment_hash).await;
    wait_until_timeout(30_000, || {
        node_1.get_invoice_status(&payment_hash) == Some(CkbInvoiceStatus::Received)
    })
    .await;
    wait_for_tlc_sync(&node_0, &node_1, channels[0], 1).await;

    let received_tlc_id = node_1
        .get_channel_actor_state(channels[0])
        .tlc_state
        .received_tlcs
        .tlcs
        .iter()
        .find(|tlc| tlc.payment_hash == payment_hash)
        .map(|tlc| tlc.tlc_id)
        .expect("payee received tlc exists");

    node_0
        .send_shutdown(channels[0], true)
        .await
        .expect("peer force shutdown channel");
    let tx_hash = TransactionBuilder::default().build().hash();
    node_1
        .network_actor
        .send_message(NetworkActorMessage::new_event(
            FiberActorEvent::ClosingTransactionConfirmed(
                node_0.pubkey,
                channels[0],
                tx_hash,
                true,
                false,
            ),
        ))
        .expect("node_1 network actor alive");
    wait_until_timeout(30_000, || {
        matches!(
            node_1.get_channel_actor_state(channels[0]).state,
            ChannelState::Closed(flags)
                if flags.contains(CloseFlags::UNCOOPERATIVE_REMOTE)
                    && flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT)
        )
    })
    .await;

    node_1
        .settle_invoice(&payment_hash, payment_preimage)
        .await
        .expect("settle invoice after remote force close");
    assert_ne!(
        node_1.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Paid),
        "local preimage reveal alone must not mark a force-closed received TLC paid"
    );

    node_1
        .network_actor
        .send_message(NetworkActorMessage::new_event(
            FiberActorEvent::ChannelSettlementCompleted(channels[0]),
        ))
        .expect("network actor alive");
    wait_until_timeout(10_000, || {
        matches!(
            node_1.get_channel_actor_state(channels[0]).state,
            ChannelState::Closed(flags)
                if flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT)
                    && flags.contains(CloseFlags::ONCHAIN_SETTLEMENT_CONFIRMED)
        )
    })
    .await;

    insert_onchain_preimage(&node_1.store, &channels[0], payment_hash, payment_preimage);
    node_1
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: channels[0],
                command: ChannelCommand::NotifyEvent(ChannelEvent::MaintainChannelTlcs),
            }),
        ))
        .expect("network actor alive");

    wait_until_timeout(30_000, || {
        node_1.get_invoice_status(&payment_hash) == Some(CkbInvoiceStatus::Paid)
    })
    .await;
    assert!(matches!(
        node_1
            .get_tlc(channels[0], received_tlc_id)
            .and_then(|tlc| tlc.removed_reason),
        Some(RemoveTlcReason::RemoveTlcFulfill(..))
    ));
}

// Mirrors the E2E timing where the payee reveals the preimage locally after the peer has already
// force-closed, but before the payee observes the close on chain. The received TLC is already
// locally fulfilled, so later on-chain reconciliation must still settle the invoice once the
// channel-scoped on-chain preimage proof appears.
#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_hold_invoice_paid_when_onchain_preimage_confirms_already_removed_received_tlc() {
    init_tracing();

    let (nodes, channels) =
        create_n_nodes_network(&[((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT))], 2).await;
    let [node_0, node_1] = nodes.try_into().expect("2 nodes");

    let payment_preimage = gen_rand_sha256_hash();
    let payment_hash: Hash256 = HashAlgorithm::Sha256.hash(payment_preimage.as_ref()).into();
    let hold_invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_hash(payment_hash)
        .hash_algorithm(HashAlgorithm::Sha256)
        .payee_pub_key(node_1.pubkey.into())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_1.private_key.0))
        .expect("build hold invoice");
    node_1.insert_invoice(hold_invoice.clone(), None);

    node_0
        .send_payment(SendPaymentCommand {
            amount: Some(1000),
            max_fee_rate: Some(1000),
            invoice: Some(hold_invoice.to_string()),
            ..Default::default()
        })
        .await
        .expect("send payment to hold invoice");
    node_0.wait_until_inflight(payment_hash).await;
    wait_until_timeout(30_000, || {
        node_1.get_invoice_status(&payment_hash) == Some(CkbInvoiceStatus::Received)
    })
    .await;
    wait_for_tlc_sync(&node_0, &node_1, channels[0], 1).await;

    let received_tlc_id = node_1
        .get_channel_actor_state(channels[0])
        .tlc_state
        .received_tlcs
        .tlcs
        .iter()
        .find(|tlc| tlc.payment_hash == payment_hash)
        .map(|tlc| tlc.tlc_id)
        .expect("payee received tlc exists");
    let TLCId::Received(received_tlc_index) = received_tlc_id else {
        panic!("payee tlc must be received");
    };

    let mut actor_state = node_1.get_channel_actor_state(channels[0]);
    actor_state.tlc_state.set_received_tlc_removed(
        received_tlc_index,
        RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill { payment_preimage }),
    );
    actor_state.state = ChannelState::Closed(
        CloseFlags::UNCOOPERATIVE_REMOTE
            | CloseFlags::WAITING_ONCHAIN_SETTLEMENT
            | CloseFlags::ONCHAIN_SETTLEMENT_CONFIRMED,
    );
    node_1
        .update_channel_actor_state(
            actor_state,
            Some(ReloadParams {
                notify_changes: false,
            }),
        )
        .await;

    node_1
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::SettleOnChainFulfilledInvoice(payment_hash),
        ))
        .expect("network actor alive");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_ne!(
        node_1.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Paid),
        "a local RemoveTlcFulfill without on-chain settlement evidence must not mark the invoice paid"
    );

    insert_onchain_preimage(&node_1.store, &channels[0], payment_hash, payment_preimage);
    node_1
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: channels[0],
                command: ChannelCommand::NotifyEvent(ChannelEvent::MaintainChannelTlcs),
            }),
        ))
        .expect("network actor alive");

    wait_until_timeout(30_000, || {
        node_1.get_invoice_status(&payment_hash) == Some(CkbInvoiceStatus::Paid)
    })
    .await;
    assert!(matches!(
        node_1
            .get_tlc(channels[0], received_tlc_id)
            .and_then(|tlc| tlc.removed_reason),
        Some(RemoveTlcReason::RemoveTlcFulfill(..))
    ));
}

// On-chain fulfillment can happen independently on multiple force-closed channels for a single
// MPP invoice. The invoice should be marked paid once all fulfilled parts across channels satisfy
// the total amount; checking only the current channel would leave it stuck at Received/Open.
#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_payee_mpp_invoice_paid_from_onchain_preimages_across_channels() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 10_000, MIN_RESERVED_CKB)),
            ((0, 1), (MIN_RESERVED_CKB + 10_000, MIN_RESERVED_CKB)),
        ],
        2,
    )
    .await;
    let [node_0, node_1] = nodes.try_into().expect("2 nodes");

    let hold_preimage = gen_rand_sha256_hash();
    let payment_secret = gen_rand_sha256_hash();
    let hold_invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(20_000))
        .payment_preimage(hold_preimage)
        .payee_pub_key(node_1.pubkey.into())
        .allow_mpp(true)
        .payment_secret(payment_secret)
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_1.private_key.0))
        .expect("build MPP hold invoice");
    node_1.insert_invoice(hold_invoice.clone(), None);

    let payment_hash = *hold_invoice.payment_hash();
    let hash_algorithm = HashAlgorithm::CkbHash;
    let mut custom_records = PaymentCustomRecords::default();
    BasicMppPaymentData::new(payment_secret, 20_000).write(&mut custom_records);
    let tlc_expiry =
        now_timestamp_as_millis_u64() + DEFAULT_FINAL_TLC_EXPIRY_DELTA + DEFAULT_TLC_EXPIRY_DELTA;
    let hops_infos = vec![
        PaymentHopData {
            amount: 10_000,
            expiry: tlc_expiry,
            next_hop: Some(node_1.pubkey),
            hash_algorithm,
            custom_records: Some(custom_records.clone()),
            ..Default::default()
        },
        PaymentHopData {
            amount: 10_000,
            expiry: tlc_expiry,
            hash_algorithm,
            custom_records: Some(custom_records),
            ..Default::default()
        },
    ];
    let packet = PeeledPaymentOnionPacket::create(
        node_0.get_private_key().clone(),
        hops_infos,
        Some(payment_hash.as_ref().to_vec()),
        SECP256K1,
    )
    .expect("create peeled packet");

    for channel_id in channels.iter().copied() {
        call!(node_0.network_actor, |rpc_reply| {
            NetworkActorMessage::new_command(FiberActorCommand::ControlFiberChannel(
                ChannelCommandWithId {
                    channel_id,
                    command: ChannelCommand::AddTlc(
                        AddTlcCommand {
                            upstream_tlc_key: None,
                            amount: 10_000,
                            hash_algorithm,
                            payment_hash,
                            expiry: tlc_expiry,
                            onion_packet: packet.next.clone(),
                            shared_secret: packet.shared_secret,
                            is_trampoline_hop: false,
                            previous_tlc: None,
                            attempt_id: None,
                        },
                        rpc_reply,
                    ),
                },
            ))
        })
        .expect("node alive")
        .expect("add MPP TLC");
    }

    wait_until_timeout(30_000, || {
        node_1.store.get_payment_hold_tlcs(payment_hash).len() == 2
    })
    .await;

    for channel_id in channels.iter().copied() {
        node_1
            .send_shutdown(channel_id, true)
            .await
            .expect("force shutdown payee channel");
        wait_until_timeout(10_000, || {
            matches!(
                node_1.get_channel_actor_state(channel_id).state,
                ChannelState::Closed(flags)
                    if flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT)
            )
        })
        .await;
    }

    for channel_id in channels.iter() {
        insert_onchain_preimage(&node_1.store, channel_id, payment_hash, hold_preimage);
    }

    node_1
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: channels[0],
                command: ChannelCommand::NotifyEvent(ChannelEvent::MaintainChannelTlcs),
            }),
        ))
        .expect("network actor alive");

    node_1
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: channels[1],
                command: ChannelCommand::NotifyEvent(ChannelEvent::MaintainChannelTlcs),
            }),
        ))
        .expect("network actor alive");

    wait_until_timeout(30_000, || {
        node_1.get_invoice_status(&payment_hash) == Some(CkbInvoiceStatus::Paid)
    })
    .await;
}

#[tokio::test]
async fn test_forwarded_payment_relays_remove_to_upstream() {
    init_tracing();

    let (nodes, _channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        3,
    )
    .await;
    let [node_0, _node_1, node_2] = nodes.try_into().expect("3 nodes");

    let payment_preimage = gen_rand_sha256_hash();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_preimage(payment_preimage)
        .payee_pub_key(node_2.pubkey.into())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_2.private_key.0))
        .expect("build invoice");
    let payment_hash = *invoice.payment_hash();
    node_2.insert_invoice(invoice.clone(), Some(payment_preimage));

    let payment = node_0
        .send_payment(SendPaymentCommand {
            amount: Some(1000),
            max_fee_rate: Some(1000),
            invoice: Some(invoice.to_string()),
            ..Default::default()
        })
        .await
        .expect("send forwarded payment");
    assert_eq!(payment.payment_hash, payment_hash);

    wait_until_timeout(30_000, || {
        node_0
            .get_payment_session(payment_hash)
            .is_some_and(|session| session.status == PaymentStatus::Success)
    })
    .await;
    assert_eq!(
        node_0.get_payment_status(payment_hash).await,
        PaymentStatus::Success
    );
}

#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_onchain_settlement_restart_restores_upstream_waiting_commitment_actor() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        3,
    )
    .await;
    let [node_0, mut node_1, node_2] = nodes.try_into().expect("3 nodes");

    let hold_preimage = gen_rand_sha256_hash();
    let hold_invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_preimage(hold_preimage)
        .payee_pub_key(node_2.pubkey.into())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_2.private_key.0))
        .expect("build hold invoice");
    node_2.insert_invoice(hold_invoice.clone(), None);

    let payment_hash = *hold_invoice.payment_hash();
    let payment = node_0
        .send_payment(SendPaymentCommand {
            amount: Some(1000),
            max_fee_rate: Some(1000),
            invoice: Some(hold_invoice.to_string()),
            ..Default::default()
        })
        .await
        .expect("send payment to hold invoice");
    assert_eq!(payment.payment_hash, payment_hash);
    node_0.wait_until_inflight(payment_hash).await;

    wait_until(|| {
        node_1
            .get_channel_actor_state(channels[1])
            .tlc_state
            .offered_tlcs
            .tlcs
            .iter()
            .any(|tlc| tlc.payment_hash == payment_hash)
    })
    .await;

    let closed_downstream_state = node_1.get_channel_actor_state(channels[1]);
    let downstream_tlc = closed_downstream_state
        .tlc_state
        .offered_tlcs
        .tlcs
        .iter()
        .find(|tlc| tlc.payment_hash == payment_hash)
        .cloned()
        .expect("downstream tlc exists");
    let (previous_channel_id, previous_tlc_id) = downstream_tlc
        .forwarding_tlc
        .expect("downstream tlc should track the upstream forwarding tlc");
    assert_eq!(previous_channel_id, channels[0]);

    node_1
        .send_shutdown(channels[1], true)
        .await
        .expect("force shutdown downstream channel");

    wait_until(|| {
        matches!(
            node_1.get_channel_actor_state(channels[1]).state,
            ChannelState::Closed(flags)
                if flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL)
                    && flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT)
        )
    })
    .await;

    let mut upstream_state = node_1.get_channel_actor_state(channels[0]);
    upstream_state.update_state(ChannelState::ShuttingDown(
        ShuttingDownFlags::WAITING_COMMITMENT_CONFIRMATION,
    ));
    node_1
        .update_channel_actor_state(
            upstream_state,
            Some(ReloadParams {
                notify_changes: false,
            }),
        )
        .await;

    node_1.restart().await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    let restored_upstream_state = node_1.get_channel_actor_state(channels[0]);
    assert!(
        !restored_upstream_state.reestablishing,
        "upstream waiting-for-confirmation channel should restore as chain-watch only"
    );
    assert_eq!(
        restored_upstream_state.connectivity_state,
        ChannelConnectivityState::Offline,
        "upstream waiting-for-confirmation channel should stay offline after restart"
    );

    let upstream_control_before_close_confirmation = call!(node_1.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::ControlFiberChannel(
            ChannelCommandWithId {
                channel_id: channels[0],
                command: ChannelCommand::Update(
                    UpdateCommand {
                        enabled: None,
                        tlc_expiry_delta: None,
                        tlc_minimum_value: None,
                        tlc_fee_proportional_millionths: None,
                    },
                    rpc_reply,
                ),
            },
        ))
    })
    .expect("node_1 alive");
    assert!(
        upstream_control_before_close_confirmation.is_ok(),
        "upstream waiting-for-confirmation channel actor should be restored after restart"
    );

    let mut restarted_downstream_state = node_1.get_channel_actor_state(channels[1]);
    restarted_downstream_state
        .tlc_state
        .get_mut(&TLCId::Offered(downstream_tlc.id()))
        .expect("closed downstream tlc exists")
        .expiry = now_timestamp_as_millis_u64().saturating_sub(1);
    node_1
        .update_channel_actor_state(
            restarted_downstream_state,
            Some(ReloadParams {
                notify_changes: false,
            }),
        )
        .await;

    node_1.store.insert_onchain_tlc_settlement(
        &fiber_types::NodeId::local(),
        &channels[1],
        TLCId::Offered(downstream_tlc.id()),
        OnChainTlcSettlement {
            payment_hash,
            hash_algorithm: HashAlgorithm::CkbHash,
            preimage: None,
            tx_hash: gen_rand_sha256_hash(),
            tlc_index: 0,
        },
    );

    node_1
        .network_actor
        .send_message(NetworkActorMessage::new_event(
            FiberActorEvent::ChannelSettlementCompleted(channels[1]),
        ))
        .expect("network actor alive");

    wait_until(|| {
        matches!(
            node_1.get_channel_actor_state(channels[1]).state,
            ChannelState::Closed(flags)
                if flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL)
                    && flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT)
        )
    })
    .await;

    assert!(
        tokio::time::timeout(
            Duration::from_millis(300),
            node_0.wait_until_failed(payment_hash)
        )
        .await
        .is_err(),
        "payment should still stay pending until waiting-commitment-confirmation gains full restart recovery"
    );

    assert!(node_1
        .get_tlc(channels[0], TLCId::Received(previous_tlc_id))
        .and_then(|tlc| tlc.removed_reason)
        .is_some());
}

#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_check_channels_onchain_fulfillment_fallback_marks_downstream_tlc() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        3,
    )
    .await;
    let [node_0, node_1, node_2] = nodes.try_into().expect("3 nodes");

    let hold_preimage = gen_rand_sha256_hash();
    let hold_invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_preimage(hold_preimage)
        .payee_pub_key(node_2.pubkey.into())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_2.private_key.0))
        .expect("build hold invoice");
    node_2.insert_invoice(hold_invoice.clone(), None);

    let payment_hash = *hold_invoice.payment_hash();
    node_0
        .send_payment(SendPaymentCommand {
            amount: Some(1000),
            max_fee_rate: Some(1000),
            invoice: Some(hold_invoice.to_string()),
            ..Default::default()
        })
        .await
        .expect("send payment to hold invoice");
    node_0.wait_until_inflight(payment_hash).await;

    wait_until(|| {
        node_1
            .get_channel_actor_state(channels[1])
            .tlc_state
            .offered_tlcs
            .tlcs
            .iter()
            .any(|tlc| tlc.payment_hash == payment_hash)
    })
    .await;

    let downstream_tlc_id = node_1
        .get_channel_actor_state(channels[1])
        .tlc_state
        .offered_tlcs
        .tlcs
        .iter()
        .find(|tlc| tlc.payment_hash == payment_hash)
        .map(|tlc| tlc.id())
        .expect("downstream tlc exists");

    node_1
        .send_shutdown(channels[1], true)
        .await
        .expect("force shutdown downstream channel");
    wait_until(|| {
        matches!(
            node_1.get_channel_actor_state(channels[1]).state,
            ChannelState::Closed(flags)
                if flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL)
                    && flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT)
        )
    })
    .await;

    insert_onchain_preimage(&node_1.store, &channels[1], payment_hash, hold_preimage);
    node_1
        .network_actor
        .send_message(NetworkActorMessage::new_event(
            FiberActorEvent::ChannelSettlementCompleted(channels[1]),
        ))
        .expect("network actor alive");
    wait_until(|| {
        matches!(
            node_1.get_channel_actor_state(channels[1]).state,
            ChannelState::Closed(flags)
                if flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL)
                    && flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT)
        )
    })
    .await;

    node_1
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::CheckChannels,
        ))
        .expect("network actor alive");

    wait_until_timeout(30_000, || {
        node_0
            .get_payment_session(payment_hash)
            .is_some_and(|session| session.status == PaymentStatus::Success)
    })
    .await;

    assert!(matches!(
        node_1
            .get_tlc(channels[1], TLCId::Offered(downstream_tlc_id))
            .and_then(|tlc| tlc.removed_reason),
        Some(RemoveTlcReason::RemoveTlcFulfill(..))
    ));
}

#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_check_channels_fallback_does_not_mark_downstream_when_upstream_rejects_remove() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        3,
    )
    .await;
    let [node_0, node_1, node_2] = nodes.try_into().expect("3 nodes");

    let hold_preimage = gen_rand_sha256_hash();
    let hold_invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_preimage(hold_preimage)
        .payee_pub_key(node_2.pubkey.into())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_2.private_key.0))
        .expect("build hold invoice");
    node_2.insert_invoice(hold_invoice.clone(), None);

    let payment_hash = *hold_invoice.payment_hash();
    node_0
        .send_payment(SendPaymentCommand {
            amount: Some(1000),
            max_fee_rate: Some(1000),
            invoice: Some(hold_invoice.to_string()),
            ..Default::default()
        })
        .await
        .expect("send payment to hold invoice");
    node_0.wait_until_inflight(payment_hash).await;

    wait_until(|| {
        node_1
            .get_channel_actor_state(channels[1])
            .tlc_state
            .offered_tlcs
            .tlcs
            .iter()
            .any(|tlc| tlc.payment_hash == payment_hash)
    })
    .await;

    let downstream_tlc = node_1
        .get_channel_actor_state(channels[1])
        .tlc_state
        .offered_tlcs
        .tlcs
        .iter()
        .find(|tlc| tlc.payment_hash == payment_hash)
        .cloned()
        .expect("downstream tlc exists");
    let (upstream_channel_id, upstream_tlc_id) = downstream_tlc
        .forwarding_tlc
        .expect("downstream tlc should track upstream tlc");
    assert_eq!(upstream_channel_id, channels[0]);

    node_1
        .send_shutdown(channels[1], true)
        .await
        .expect("force shutdown downstream channel");
    wait_until(|| {
        matches!(
            node_1.get_channel_actor_state(channels[1]).state,
            ChannelState::Closed(flags)
                if flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL)
                    && flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT)
        )
    })
    .await;

    node_1
        .network_actor
        .send_message(NetworkActorMessage::new_event(
            FiberActorEvent::ChannelSettlementCompleted(channels[1]),
        ))
        .expect("network actor alive");
    wait_until(|| {
        matches!(
            node_1.get_channel_actor_state(channels[1]).state,
            ChannelState::Closed(flags)
                if flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL)
                    && flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT)
        )
    })
    .await;

    let mut upstream_state = node_1.get_channel_actor_state(upstream_channel_id);
    upstream_state.reestablishing = true;
    node_1
        .update_channel_actor_state(
            upstream_state,
            Some(ReloadParams {
                notify_changes: false,
            }),
        )
        .await;

    insert_onchain_preimage(&node_1.store, &channels[1], payment_hash, hold_preimage);
    node_1
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::CheckChannels,
        ))
        .expect("network actor alive");
    node_1.node_info().await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    assert!(
        node_1
            .get_tlc(channels[1], TLCId::Offered(downstream_tlc.id()))
            .and_then(|tlc| tlc.removed_reason)
            .is_none(),
        "downstream TLC must not be marked fulfilled until upstream RemoveTlc is actually accepted"
    );
    assert!(
        node_1
            .get_tlc(upstream_channel_id, TLCId::Received(upstream_tlc_id))
            .and_then(|tlc| tlc.removed_reason)
            .is_none(),
        "upstream actor is reestablishing and should reject the RemoveTlcCommand"
    );
}

#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_check_channels_fallback_does_not_mutate_live_downstream_actor_state() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        3,
    )
    .await;
    let [node_0, node_1, node_2] = nodes.try_into().expect("3 nodes");

    let hold_preimage = gen_rand_sha256_hash();
    let hold_invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_preimage(hold_preimage)
        .payee_pub_key(node_2.pubkey.into())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_2.private_key.0))
        .expect("build hold invoice");
    node_2.insert_invoice(hold_invoice.clone(), None);

    let payment_hash = *hold_invoice.payment_hash();
    node_0
        .send_payment(SendPaymentCommand {
            amount: Some(1000),
            max_fee_rate: Some(1000),
            invoice: Some(hold_invoice.to_string()),
            ..Default::default()
        })
        .await
        .expect("send payment to hold invoice");
    node_0.wait_until_inflight(payment_hash).await;

    wait_until(|| {
        node_1
            .get_channel_actor_state(channels[1])
            .tlc_state
            .offered_tlcs
            .tlcs
            .iter()
            .any(|tlc| tlc.payment_hash == payment_hash)
    })
    .await;

    let downstream_tlc_id = node_1
        .get_channel_actor_state(channels[1])
        .tlc_state
        .offered_tlcs
        .tlcs
        .iter()
        .find(|tlc| tlc.payment_hash == payment_hash)
        .map(|tlc| tlc.id())
        .expect("downstream tlc exists");

    node_1
        .send_shutdown(channels[1], true)
        .await
        .expect("force shutdown downstream channel");
    wait_until(|| {
        matches!(
            node_1.get_channel_actor_state(channels[1]).state,
            ChannelState::Closed(flags)
                if flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL)
                    && flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT)
        )
    })
    .await;

    insert_onchain_preimage(&node_1.store, &channels[1], payment_hash, hold_preimage);
    node_1
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::CheckChannels,
        ))
        .expect("network actor alive");
    node_1.node_info().await;

    assert!(
        node_1
            .get_tlc(channels[1], TLCId::Offered(downstream_tlc_id))
            .and_then(|tlc| tlc.removed_reason)
            .is_none(),
        "CheckChannels fallback must not mutate a closed channel while its actor is still live"
    );
}

#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_settlement_completed_reconciles_payer_onchain_preimage_before_actor_stops() {
    assert_payer_settlement_completion(false, false).await;
}

#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_payer_peer_fail_then_onchain_fulfill_live() {
    assert_payer_settlement_completion(true, false).await;
}

#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_payer_peer_fail_then_onchain_fulfill_offline() {
    assert_payer_settlement_completion(true, true).await;
}

#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_review_onchain_fulfill_without_live_channel_finishes_payer() {
    assert_payer_settlement_completion(false, true).await;
}

#[cfg(feature = "watchtower")]
async fn assert_payer_settlement_completion(peer_failed: bool, offline: bool) {
    init_tracing();

    let (nodes, channels) =
        create_n_nodes_network(&[((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT))], 2).await;
    let [mut node_0, node_1] = nodes.try_into().expect("2 nodes");

    let hold_preimage = gen_rand_sha256_hash();
    let hold_invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_preimage(hold_preimage)
        .payee_pub_key(node_1.pubkey.into())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_1.private_key.0))
        .expect("build hold invoice");
    node_1.insert_invoice(hold_invoice.clone(), None);

    let payment_hash = *hold_invoice.payment_hash();
    node_0
        .send_payment(SendPaymentCommand {
            amount: Some(1000),
            max_fee_rate: Some(1000),
            invoice: Some(hold_invoice.to_string()),
            ..Default::default()
        })
        .await
        .expect("send payment to hold invoice");
    node_0.wait_until_inflight(payment_hash).await;
    wait_for_tlc_sync(&node_0, &node_1, channels[0], 1).await;

    // The harness does not run Watchtower; capture the signed local snapshot
    // before closing and supply the recovery record after confirmation.
    let state_before_close = node_0.get_channel_actor_state(channels[0]);
    let local_snapshot = state_before_close.build_settlement_data(false).unwrap();
    let commitment_number = state_before_close.get_current_commitment_number(false);

    node_0
        .send_shutdown(channels[0], true)
        .await
        .expect("force shutdown payer channel");
    wait_until(|| {
        matches!(
            node_0.get_channel_actor_state(channels[0]).state,
            ChannelState::Closed(flags)
                if flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT)
        )
    })
    .await;

    let closed_state = node_0.get_channel_actor_state(channels[0]);
    node_0.store.store_shutdown_settlement_record(
        &channels[0],
        &fiber_types::ShutdownSettlementRecord {
            shutdown_tx_hash: closed_state.shutdown_transaction_hash.clone().unwrap(),
            for_remote: false,
            commitment_number,
            settlement_data: local_snapshot,
        },
    );

    let payer_tlc_id = closed_state
        .tlc_state
        .offered_tlcs
        .tlcs
        .iter()
        .find(|tlc| tlc.payment_hash == payment_hash)
        .unwrap()
        .tlc_id;
    if peer_failed {
        let mut state = closed_state;
        let tlc = state.tlc_state.get_mut(&payer_tlc_id).unwrap();
        tlc.status =
            fiber_types::TlcStatus::Outbound(fiber_types::OutboundTlcStatus::RemoteRemoved);
        tlc.removed_reason = Some(RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(
            TlcErr::new(TlcErrorCode::TemporaryChannelFailure),
            &tlc.shared_secret,
        )));
        assert!(tlc.removed_confirmed_at.is_none());
        node_0
            .update_channel_actor_state(
                state,
                Some(ReloadParams {
                    notify_changes: false,
                }),
            )
            .await;
    }
    let actor = node_0.get_channel_actor(channels[0]).await.unwrap();
    if offline {
        actor
            .send_message(ChannelActorMessage::Event(ChannelEvent::Stop(
                StopReason::Closed,
            )))
            .unwrap();
        wait_until(|| actor.get_status() == ractor::ActorStatus::Stopped).await;
        node_0.node_info().await;
        assert!(node_0.get_channel_actor(channels[0]).await.is_none());
    }
    if peer_failed {
        // Closing confirmation without TLC evidence must not discard the failed payer attempt.
        node_0
            .network_actor
            .send_message(NetworkActorMessage::new_event(
                FiberActorEvent::ChannelSettlementCompleted(channels[0]),
            ))
            .unwrap();
        node_0.node_info().await;
        if !offline {
            let _ = ractor::call!(actor, |reply| ChannelActorMessage::Command(
                ChannelCommand::TestBarrier(reply)
            ));
        }
        let waiting = node_0.get_channel_actor_state(channels[0]);
        assert!(
            waiting.is_waiting_onchain_settlement(),
            "unknown payer outcome must retain recovery state"
        );
        assert!(node_0
            .store
            .get_shutdown_settlement_record(&channels[0])
            .is_some());
        assert_eq!(
            node_0.get_payment_status(payment_hash).await,
            PaymentStatus::Inflight
        );
    }
    node_0.node_info().await;
    insert_onchain_preimage(&node_0.store, &channels[0], payment_hash, hold_preimage);
    node_0
        .network_actor
        .send_message(NetworkActorMessage::new_event(
            FiberActorEvent::ChannelSettlementCompleted(channels[0]),
        ))
        .expect("network actor alive");

    wait_until_timeout(10_000, || {
        matches!(
            node_0.get_channel_actor_state(channels[0]).state,
            ChannelState::Closed(flags)
                if !flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT)
        )
    })
    .await;

    assert_eq!(
        node_0.get_payment_status(payment_hash).await,
        PaymentStatus::Success,
        "settlement completion must reconcile the observed on-chain preimage before stopping the channel actor"
    );
    let finished = node_0.get_channel_actor_state(channels[0]);
    let tlc = finished.tlc_state.get(&payer_tlc_id).unwrap();
    assert_eq!(
        tlc.removed_reason,
        Some(RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
            payment_preimage: hold_preimage
        }))
    );
    assert!(node_0
        .store
        .get_shutdown_settlement_record(&channels[0])
        .is_none());
    assert!(
        tlc.applied_flags
            .contains(fiber_types::AppliedFlags::REMOVE),
        "every acknowledged on-chain payer fulfillment must release the TLC"
    );
    node_0.wait_until_payment_finished(payment_hash).await;
    node_0.wait_until_no_inflight_payments().await;
    assert!(!node_0
        .store
        .get_payment_hashes_with_channel_index()
        .contains(&payment_hash));
    node_0.restart().await;
    node_0.node_info().await;
    assert_eq!(node_0.get_inflight_payment_count().await, 0);
    assert!(!node_0
        .store
        .get_payment_hashes_with_channel_index()
        .contains(&payment_hash));
    // Also restore a released-layout fulfill without REMOVE. Keep the node stopped
    // while checking synthetic queue/receipt ownership, then restart the historical record.
    node_0.stop().await;
    let mut legacy = finished.clone();
    legacy
        .tlc_state
        .get_mut(&payer_tlc_id)
        .unwrap()
        .applied_flags
        .remove(fiber_types::AppliedFlags::REMOVE);
    let old_tlc = legacy.tlc_state.get(&payer_tlc_id).unwrap().clone();
    node_0.store.insert_channel_actor_state(legacy.clone());
    let session = node_0.store.get_payment_session(payment_hash).unwrap();
    assert!(!session.has_pending_payment_work(&node_0.store));
    legacy
        .retryable_tlc_operations
        .push_back(fiber_types::RetryableTlcOperation::AddTlc(AddTlcCommand {
            upstream_tlc_key: None,
            amount: old_tlc.amount,
            payment_hash,
            attempt_id: old_tlc.attempt_id,
            expiry: old_tlc.expiry,
            hash_algorithm: old_tlc.hash_algorithm,
            onion_packet: old_tlc.onion_packet.clone(),
            shared_secret: old_tlc.shared_secret,
            is_trampoline_hop: false,
            previous_tlc: None,
        }));
    node_0.store.insert_channel_actor_state(legacy.clone());
    assert!(
        session.has_pending_payment_work(&node_0.store),
        "historical fulfillment must not hide queued Adds"
    );
    legacy.retryable_tlc_operations.clear();
    let execution = node_0
        .store
        .get_attempt(payment_hash, old_tlc.attempt_id.unwrap())
        .unwrap()
        .tried_times;
    legacy
        .session
        .remove_effects
        .push((old_tlc, Some(execution)));
    node_0.store.insert_channel_actor_state(legacy.clone());
    assert!(
        session.has_pending_payment_work(&node_0.store),
        "historical fulfillment must not hide V2 receipts"
    );
    legacy.session.remove_effects.clear();
    node_0.store.insert_channel_actor_state(legacy);
    tokio::time::sleep(Duration::from_secs(1)).await;
    node_0.start().await;
    node_0
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::PaymentTlcUpdated(payment_hash.into()),
        ))
        .unwrap();
    node_0.node_info().await;
    assert_eq!(
        node_0.get_inflight_payment_count().await,
        0,
        "an acknowledged historical fulfillment must not respawn a payer"
    );
    // Recovery must persist the ordinary preimage, not depend on the watchtower fallback.
    let record = crate::store::store_impl::KeyValue::Preimage(payment_hash, hold_preimage);
    assert_eq!(
        fiber_store::backend::StorageBackend::get(
            &node_0.store,
            crate::store::store_impl::StoreKeyValue::key(&record)
        ),
        Some(crate::store::store_impl::StoreKeyValue::value(&record)),
    );
}

#[cfg(feature = "watchtower")]
#[tokio::test]
async fn test_payment_succeeds_when_onchain_preimage_arrives_before_settlement_completion() {
    init_tracing();

    let (nodes, channels) =
        create_n_nodes_network(&[((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT))], 2).await;
    let [node_0, node_1] = nodes.try_into().expect("2 nodes");

    let hold_preimage = gen_rand_sha256_hash();
    let hold_invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_preimage(hold_preimage)
        .payee_pub_key(node_1.pubkey.into())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_1.private_key.0))
        .expect("build hold invoice");
    node_1.insert_invoice(hold_invoice.clone(), None);

    let payment_hash = *hold_invoice.payment_hash();
    node_0
        .send_payment(SendPaymentCommand {
            amount: Some(1000),
            max_fee_rate: Some(1000),
            invoice: Some(hold_invoice.to_string()),
            ..Default::default()
        })
        .await
        .expect("send payment to hold invoice");
    node_0.wait_until_inflight(payment_hash).await;
    wait_for_tlc_sync(&node_0, &node_1, channels[0], 1).await;

    node_0
        .send_shutdown(channels[0], true)
        .await
        .expect("force shutdown payer channel");
    wait_until(|| {
        matches!(
            node_0.get_channel_actor_state(channels[0]).state,
            ChannelState::Closed(flags)
                if flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT)
        )
    })
    .await;

    insert_onchain_preimage(&node_0.store, &channels[0], payment_hash, hold_preimage);
    node_0
        .network_actor
        .send_message(NetworkActorMessage::new_event(
            FiberActorEvent::ChannelSettlementCompleted(channels[0]),
        ))
        .expect("network actor alive");

    wait_until_timeout(30_000, || {
        node_0
            .get_payment_session(payment_hash)
            .is_some_and(|session| session.status == PaymentStatus::Success)
    })
    .await;
    assert_eq!(
        node_0.get_payment_status(payment_hash).await,
        PaymentStatus::Success
    );
}

#[tokio::test]
async fn test_send_payment_shutdown_cooperative() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((2, 3), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        4,
    )
    .await;

    let mut all_sent = HashSet::new();
    for i in 0..10 {
        let res = nodes[0].send_payment_keysend(&nodes[3], 1000, false).await;
        if let Ok(send_payment_res) = res {
            if i > 5 {
                all_sent.insert(send_payment_res.payment_hash);
            }
        }

        if i == 5 {
            let _ = nodes[3].send_shutdown(channels[2], false).await;
        }
    }

    let mut failed_count = 0;
    let all_tx_count = all_sent.len();
    while !all_sent.is_empty() {
        for payment_hash in all_sent.clone().iter() {
            nodes[0].wait_until_final_status(*payment_hash).await;
            let res = nodes[0].get_payment_result(*payment_hash).await;
            eprintln!(
                "payment_hash: {:?} status: {:?} failed_count: {:?}",
                payment_hash, res.status, failed_count
            );
            if res.status == PaymentStatus::Failed || res.status == PaymentStatus::Success {
                failed_count += 1;
                all_sent.remove(payment_hash);
            }
        }
    }
    assert_eq!(failed_count, all_tx_count);

    loop {
        let node_3_channel_actor_state = nodes[3].get_channel_actor_state(channels[2]);
        eprintln!(
            "node_3_channel_actor_state: {:?}",
            node_3_channel_actor_state.state
        );
        let node_2_channel_actor_state = nodes[2].get_channel_actor_state(channels[2]);
        eprintln!(
            "node_2_channel_actor_state: {:?}",
            node_2_channel_actor_state.state
        );
        if !node_2_channel_actor_state.any_tlc_pending()
            && !node_3_channel_actor_state.any_tlc_pending()
        {
            break;
        }
    }

    let node_3_channel_actor_state = nodes[3].get_channel_actor_state(channels[2]);
    assert_eq!(
        node_3_channel_actor_state.state,
        ChannelState::Closed(CloseFlags::COOPERATIVE)
    );
    let node_2_channel_actor_state = nodes[2].get_channel_actor_state(channels[2]);
    assert_eq!(
        node_2_channel_actor_state.state,
        ChannelState::Closed(CloseFlags::COOPERATIVE)
    );
}

#[tokio::test]
async fn test_send_payment_shutdown_cooperative_sender_sent() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((2, 3), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        4,
    )
    .await;

    let [node_0, _node_1, node_2, node_3] = nodes.try_into().expect("4 nodes");

    let old_node0_balance = node_0.get_local_balance_from_channel(channels[0]);
    let old_node3_balance = node_3.get_local_balance_from_channel(channels[2]);

    let mut all_sent = HashSet::new();
    let tlc_amount = 1000;
    for _i in 0..4 {
        let res = node_0
            .send_payment_keysend(&node_3, tlc_amount, false)
            .await;
        if let Ok(send_payment_res) = res {
            all_sent.insert(send_payment_res.payment_hash);
        }
    }

    tokio::time::sleep(tokio::time::Duration::from_millis(5000)).await;
    for _i in 0..100 {
        let node_3_channel_actor_state = node_3.get_channel_actor_state(channels[2]);
        if node_3_channel_actor_state
            .tlc_state
            .all_tlcs()
            .next()
            .is_none()
        {
            break;
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;
    }

    loop {
        let res = node_2.send_shutdown(channels[2], false).await;
        if res.is_ok() {
            debug!("send shutdown successfully");
            break;
        }
    }

    let mut succ_count = 0;
    let all_tx_count = all_sent.len();
    let mut count = 0;
    while !all_sent.is_empty() && count < 100 {
        for payment_hash in all_sent.clone().iter() {
            node_0.wait_until_final_status(*payment_hash).await;
            let res = node_0.get_payment_result(*payment_hash).await;
            eprintln!("payment_hash: {:?} status: {:?}", payment_hash, res.status);

            if res.status == PaymentStatus::Success {
                succ_count += 1;
                all_sent.remove(payment_hash);
            }
        }
        count += 1;
    }
    debug!("all_count: {:?} succ_count: {:?}", all_tx_count, succ_count);

    for _i in 0..100 {
        let node_3_channel_actor_state = node_3.get_channel_actor_state(channels[2]);
        eprintln!(
            "node_3_channel_actor_state: {:?}",
            node_3_channel_actor_state.state
        );
        let node_2_channel_actor_state = node_2.get_channel_actor_state(channels[2]);
        eprintln!(
            "node_2_channel_actor_state: {:?}",
            node_2_channel_actor_state.state
        );
        if !node_2_channel_actor_state.any_tlc_pending()
            && !node_3_channel_actor_state.any_tlc_pending()
        {
            break;
        }
    }

    let node_3_channel_actor_state = node_3.get_channel_actor_state(channels[2]);
    assert_eq!(
        node_3_channel_actor_state.state,
        ChannelState::Closed(CloseFlags::COOPERATIVE)
    );
    let node_2_channel_actor_state = node_2.get_channel_actor_state(channels[2]);
    assert_eq!(
        node_2_channel_actor_state.state,
        ChannelState::Closed(CloseFlags::COOPERATIVE)
    );

    let new_node0_balance = node_0.get_local_balance_from_channel(channels[0]);
    let new_node3_balance = node_3.get_local_balance_from_channel(channels[2]);
    debug!(
        "node0 send: {} - {} = {}",
        old_node0_balance,
        new_node0_balance,
        old_node0_balance - new_node0_balance
    );
    debug!(
        "node3 recv: {} + {} = {}",
        old_node3_balance,
        new_node3_balance - old_node3_balance,
        new_node3_balance
    );

    assert_eq!(
        old_node0_balance - new_node0_balance,
        (tlc_amount + 3) * succ_count
    );
    assert_eq!(
        new_node3_balance - old_node3_balance,
        tlc_amount * succ_count
    );
}

#[tokio::test]
async fn test_send_payment_shutdown_under_send_each_other() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((2, 3), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        4,
    )
    .await;

    let mut all_sent = HashSet::new();
    for _i in 0..5 {
        let rand_amount = 1 + (rand::random::<u64>() % 1000) as u128;
        let res = nodes[0]
            .send_payment_keysend(&nodes[3], rand_amount, false)
            .await;
        if let Ok(send_payment_res) = res {
            all_sent.insert(send_payment_res.payment_hash);
        }
        let rand_amount = 1 + (rand::random::<u64>() % 1000) as u128;
        let res = nodes[3]
            .send_payment_keysend(&nodes[0], rand_amount, false)
            .await;
        if let Ok(send_payment_res) = res {
            all_sent.insert(send_payment_res.payment_hash);
        }
    }

    tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;

    for _i in 0..20 {
        let res = nodes[3].send_shutdown(channels[2], false).await;
        if res.is_ok() {
            debug!("send shutdown successfully");
            break;
        }
        debug!("shutdown res: {:?}", res);
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    }

    for i in 0..30 {
        assert!(nodes[2].get_triggered_unexpected_events().await.is_empty());
        assert!(nodes[3].get_triggered_unexpected_events().await.is_empty());

        let node_2_channel_actor_state = nodes[2].get_channel_actor_state(channels[2]);
        eprintln!(
            "checking {}: node_2_channel_actor_state: {:?} tlc_pending:\n",
            i, node_2_channel_actor_state.state,
        );
        node_2_channel_actor_state.tlc_state.debug();

        let node_3_channel_actor_state = nodes[3].get_channel_actor_state(channels[2]);
        eprintln!(
            "checking { }: node_3_channel_actor_state: {:?} tlc_pending:\n",
            i, node_3_channel_actor_state.state,
        );
        node_3_channel_actor_state.tlc_state.debug();
        if !node_2_channel_actor_state.any_tlc_pending()
            && !node_3_channel_actor_state.any_tlc_pending()
        {
            break;
        }
    }

    wait_until(|| {
        matches!(
            nodes[3].get_channel_actor_state(channels[2]).state,
            ChannelState::Closed(..)
        )
    })
    .await;

    let node_3_channel_actor_state = nodes[3].get_channel_actor_state(channels[2]);
    assert_eq!(
        node_3_channel_actor_state.state,
        ChannelState::Closed(CloseFlags::COOPERATIVE)
    );

    wait_until(|| {
        matches!(
            nodes[2].get_channel_actor_state(channels[2]).state,
            ChannelState::Closed(..)
        )
    })
    .await;

    let node_2_channel_actor_state = nodes[2].get_channel_actor_state(channels[2]);
    assert_eq!(
        node_2_channel_actor_state.state,
        ChannelState::Closed(CloseFlags::COOPERATIVE)
    );
}

async fn run_shutdown_with_payment_send(sender: usize, receiver: usize) {
    init_tracing();
    let _span = tracing::info_span!("node", node = "test").entered();
    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        3,
    )
    .await;

    let mut node0_sent_payments = HashSet::new();
    for _i in 0..5 {
        let rand_amount = 1 + (rand::random::<u64>() % 1000) as u128;
        let res = nodes[sender]
            .send_payment_keysend(&nodes[receiver], rand_amount, false)
            .await;
        if let Ok(send_payment_res) = res {
            node0_sent_payments.insert(send_payment_res.payment_hash);
        }
    }

    tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;
    let _ = nodes[2].send_shutdown(channels[1], false).await;

    // there will be no pending tlcs
    for i in 0..10 {
        assert!(nodes[1].get_triggered_unexpected_events().await.is_empty());
        assert!(nodes[2].get_triggered_unexpected_events().await.is_empty());

        let node_1_channel_actor_state = nodes[1].get_channel_actor_state(channels[1]);
        eprintln!(
            "checking {}: node_1_channel_actor_state: {:?} tlc_pending:\n",
            i, node_1_channel_actor_state.state,
        );
        node_1_channel_actor_state.tlc_state.debug();

        let node_2_channel_actor_state = nodes[2].get_channel_actor_state(channels[1]);
        eprintln!(
            "checking { }: node_2_channel_actor_state: {:?} tlc_pending:\n",
            i, node_2_channel_actor_state.state,
        );
        node_2_channel_actor_state.tlc_state.debug();
        if !node_1_channel_actor_state.any_tlc_pending()
            && !node_2_channel_actor_state.any_tlc_pending()
        {
            break;
        }
    }

    wait_until(|| {
        matches!(
            nodes[1].get_channel_actor_state(channels[1]).state,
            ChannelState::Closed(..)
        )
    })
    .await;

    let node_1_channel_actor_state = nodes[1].get_channel_actor_state(channels[1]);
    error!("node_1 state: {:?}", node_1_channel_actor_state.state);
    assert_eq!(
        node_1_channel_actor_state.state,
        ChannelState::Closed(CloseFlags::COOPERATIVE)
    );

    wait_until(|| {
        matches!(
            nodes[2].get_channel_actor_state(channels[1]).state,
            ChannelState::Closed(..)
        )
    })
    .await;

    let node_2_channel_actor_state = nodes[2].get_channel_actor_state(channels[1]);
    error!("node_2 state: {:?}", node_2_channel_actor_state.state);
    assert_eq!(
        node_2_channel_actor_state.state,
        ChannelState::Closed(CloseFlags::COOPERATIVE)
    );
}

#[tokio::test]
async fn test_send_payment_shutdown_under_single_direction_send() {
    run_shutdown_with_payment_send(1, 2).await;
}

#[tokio::test]
async fn test_shutdown_with_pending_tlc() {
    init_tracing();

    let (nodes, channels) =
        create_n_nodes_network(&[((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT))], 2).await;

    // create a new payment hash
    let preimage: [u8; 32] = gen_rand_sha256_hash().as_ref().try_into().unwrap();

    let hash_algorithm = HashAlgorithm::Sha256;
    let payment_hash: Hash256 = hash_algorithm.hash(preimage).into();
    let expiry = now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA;
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1000))
        .payment_hash(payment_hash)
        .hash_algorithm(hash_algorithm)
        .payee_pub_key(nodes[1].pubkey.into())
        .final_expiry_delta(0)
        .build()
        .expect("build pending invoice");
    nodes[1].insert_invoice(invoice, None);
    let hops_infos = vec![
        PaymentHopData {
            amount: 1000,
            expiry,
            next_hop: Some(nodes[1].pubkey),
            hash_algorithm,
            ..Default::default()
        },
        PaymentHopData {
            amount: 1000,
            expiry,
            hash_algorithm,
            ..Default::default()
        },
    ];
    let packet = PeeledPaymentOnionPacket::create(
        nodes[0].get_private_key().clone(),
        hops_infos,
        Some(payment_hash.as_ref().to_vec()),
        SECP256K1,
    )
    .expect("create pending onion packet");
    let add_tlc_result = call!(nodes[0].network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::ControlFiberChannel(
            ChannelCommandWithId {
                channel_id: channels[0],
                command: ChannelCommand::AddTlc(
                    AddTlcCommand {
                        upstream_tlc_key: None,
                        amount: 1000,
                        hash_algorithm,
                        payment_hash,
                        expiry,
                        onion_packet: packet.next.clone(),
                        shared_secret: packet.shared_secret,
                        is_trampoline_hop: false,
                        previous_tlc: None,
                        attempt_id: None,
                    },
                    rpc_reply,
                ),
            },
        ))
    })
    .expect("node alive");
    assert!(add_tlc_result.is_ok());
    let res = nodes[0].send_shutdown(channels[0], false).await;
    assert!(res.is_err());

    let res = nodes[1].send_shutdown(channels[0], false).await;
    assert!(res.is_ok());

    tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;

    let node_0_channel_actor_state = nodes[0].get_channel_actor_state(channels[0]);
    assert!(node_0_channel_actor_state.any_tlc_pending());

    assert!(matches!(
        node_0_channel_actor_state.state,
        ChannelState::ShuttingDown(ShuttingDownFlags::AWAITING_PENDING_TLCS)
    ));
    let node_1_channel_actor_state = nodes[1].get_channel_actor_state(channels[0]);
    assert!(node_1_channel_actor_state.any_tlc_pending());
    assert!(matches!(
        node_1_channel_actor_state.state,
        ChannelState::ShuttingDown(ShuttingDownFlags::AWAITING_PENDING_TLCS)
    ));

    let remove_tlc_result = call!(nodes[1].network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::ControlFiberChannel(
            ChannelCommandWithId {
                channel_id: channels[0],
                command: ChannelCommand::RemoveTlc(
                    RemoveTlcCommand {
                        id: add_tlc_result.unwrap().tlc_id,
                        reason: RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
                            payment_preimage: preimage.into(),
                        }),
                    },
                    rpc_reply,
                ),
            },
        ))
    })
    .expect("node_b alive");
    assert!(remove_tlc_result.is_ok());

    wait_until(|| {
        matches!(
            nodes[0].get_channel_actor_state(channels[0]).state,
            ChannelState::Closed(..)
        )
    })
    .await;
    let node_0_channel_actor_state = nodes[0].get_channel_actor_state(channels[0]);
    assert_eq!(
        node_0_channel_actor_state.state,
        ChannelState::Closed(CloseFlags::COOPERATIVE)
    );

    wait_until(|| {
        matches!(
            nodes[1].get_channel_actor_state(channels[0]).state,
            ChannelState::Closed(..)
        )
    })
    .await;

    let node_1_channel_actor_state = nodes[1].get_channel_actor_state(channels[0]);
    assert_eq!(
        node_1_channel_actor_state.state,
        ChannelState::Closed(CloseFlags::COOPERATIVE)
    );
}

#[tokio::test]
async fn test_payment_onion_invoice_udt_type_script_mismatch_fails() {
    init_tracing();

    use ckb_types::prelude::*;

    let channel_udt_script = Script::new_builder().args([0u8; 53].pack()).build();
    let invoice_udt_script = Script::new_builder().args([1u8; 53].pack()).build();

    let (nodes, channels) = create_n_nodes_network_with_params(
        &[(
            (0, 1),
            ChannelParameters {
                public: true,
                node_a_funding_amount: HUGE_CKB_AMOUNT,
                node_b_funding_amount: HUGE_CKB_AMOUNT,
                funding_udt_type_script: Some(channel_udt_script.clone()),
                ..Default::default()
            },
        )],
        2,
        None,
    )
    .await;

    let [mut node_a, node_b] = nodes.try_into().expect("2 nodes");
    let source_node = &mut node_a;
    let target_pubkey = node_b.pubkey;

    let amount: u128 = 1000;
    let preimage = gen_rand_sha256_hash();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(amount))
        .payment_preimage(preimage)
        .hash_algorithm(HashAlgorithm::CkbHash)
        .udt_type_script(invoice_udt_script)
        .payee_pub_key(target_pubkey.into())
        .final_expiry_delta(0)
        .build()
        .expect("build invoice");
    node_b.insert_invoice(invoice.clone(), Some(preimage));

    let payment_hash = *invoice.payment_hash();
    let hash_algorithm = HashAlgorithm::CkbHash;

    // Build an onion packet for the receiver (last hop) carrying the payment hash.
    let hops_infos = vec![
        PaymentHopData {
            amount,
            expiry: now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA,
            next_hop: Some(target_pubkey),
            funding_tx_hash: Hash256::default(),
            hash_algorithm,
            payment_preimage: None,
            custom_records: None,
        },
        PaymentHopData {
            amount,
            expiry: now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA,
            next_hop: None,
            funding_tx_hash: Hash256::default(),
            hash_algorithm,
            payment_preimage: None,
            custom_records: None,
        },
    ];
    let packet = PeeledPaymentOnionPacket::create(
        source_node.get_private_key().clone(),
        hops_infos,
        Some(payment_hash.as_ref().to_vec()),
        SECP256K1,
    )
    .expect("create peeled packet");

    let add_tlc_result = call!(source_node.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::ControlFiberChannel(
            ChannelCommandWithId {
                channel_id: channels[0],
                command: ChannelCommand::AddTlc(
                    AddTlcCommand {
                        upstream_tlc_key: None,
                        amount,
                        hash_algorithm,
                        payment_hash,
                        expiry: now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA,
                        onion_packet: packet.next.clone(),
                        shared_secret: packet.shared_secret,
                        previous_tlc: None,
                        attempt_id: None,
                        is_trampoline_hop: false,
                    },
                    rpc_reply,
                ),
            },
        ))
    })
    .expect("node alive")
    .expect("tlc");

    // Wait until the sender observes the failure.
    let offered_id = TLCId::Offered(add_tlc_result.tlc_id);
    wait_until(|| {
        source_node
            .get_tlc(channels[0], offered_id)
            .is_some_and(|tlc| tlc.removed_reason.is_some())
    })
    .await;

    let tlc = source_node
        .get_tlc(channels[0], offered_id)
        .expect("offered tlc exists");
    let RemoveTlcReason::RemoveTlcFail(packet) = tlc.removed_reason.expect("tlc should be removed")
    else {
        panic!("expected RemoveTlcFail due to UDT mismatch");
    };

    // Decode the error using the session key used to build the onion.
    let session_key = source_node.get_private_key().0.secret_bytes();
    let err = packet
        .decode(&session_key, vec![target_pubkey])
        .expect("decode error packet");
    assert_eq!(
        err.error.error_code,
        TlcErrorCode::IncorrectOrUnknownPaymentDetails
    );
}

#[tokio::test]
async fn test_payment_onion_invoice_hash_algorithm_mismatch_fails() {
    init_tracing();

    let (nodes, channels) =
        create_n_nodes_network(&[((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT))], 2).await;

    let [mut node_a, node_b] = nodes.try_into().expect("2 nodes");
    let source_node = &mut node_a;
    let target_pubkey = node_b.pubkey;

    let amount: u128 = 1000;
    let preimage = gen_rand_sha256_hash();
    let invoice_hash_algorithm = HashAlgorithm::CkbHash;
    let tlc_hash_algorithm = HashAlgorithm::Sha256;
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(amount))
        .payment_hash(invoice_hash_algorithm.hash(preimage).into())
        .hash_algorithm(invoice_hash_algorithm)
        .payee_pub_key(target_pubkey.into())
        .build()
        .expect("build hold invoice");
    node_b.insert_invoice(invoice.clone(), None);

    let payment_hash = *invoice.payment_hash();
    let hops_infos = vec![
        PaymentHopData {
            amount,
            expiry: now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA,
            next_hop: Some(target_pubkey),
            funding_tx_hash: Hash256::default(),
            hash_algorithm: tlc_hash_algorithm,
            payment_preimage: None,
            custom_records: None,
        },
        PaymentHopData {
            amount,
            expiry: now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA,
            next_hop: None,
            funding_tx_hash: Hash256::default(),
            hash_algorithm: tlc_hash_algorithm,
            payment_preimage: None,
            custom_records: None,
        },
    ];
    let packet = PeeledPaymentOnionPacket::create(
        source_node.get_private_key().clone(),
        hops_infos,
        Some(payment_hash.as_ref().to_vec()),
        SECP256K1,
    )
    .expect("create peeled packet");

    let add_tlc_result = call!(source_node.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::ControlFiberChannel(
            ChannelCommandWithId {
                channel_id: channels[0],
                command: ChannelCommand::AddTlc(
                    AddTlcCommand {
                        upstream_tlc_key: None,
                        amount,
                        hash_algorithm: tlc_hash_algorithm,
                        payment_hash,
                        expiry: now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA,
                        onion_packet: packet.next.clone(),
                        shared_secret: packet.shared_secret,
                        previous_tlc: None,
                        attempt_id: None,
                        is_trampoline_hop: false,
                    },
                    rpc_reply,
                ),
            },
        ))
    })
    .expect("node alive")
    .expect("tlc");

    let offered_id = TLCId::Offered(add_tlc_result.tlc_id);
    wait_until(|| {
        source_node
            .get_tlc(channels[0], offered_id)
            .is_some_and(|tlc| tlc.removed_reason.is_some())
    })
    .await;

    let tlc = source_node
        .get_tlc(channels[0], offered_id)
        .expect("offered tlc exists");
    let RemoveTlcReason::RemoveTlcFail(packet) = tlc.removed_reason.expect("tlc should be removed")
    else {
        panic!("expected RemoveTlcFail due to hash algorithm mismatch");
    };

    let session_key = source_node.get_private_key().0.secret_bytes();
    let err = packet
        .decode(&session_key, vec![target_pubkey])
        .expect("decode error packet");
    assert_eq!(
        err.error.error_code,
        TlcErrorCode::IncorrectOrUnknownPaymentDetails
    );
    assert_eq!(
        node_b.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Open)
    );
}

#[tokio::test]
async fn test_forward_payment_rejects_mismatched_hash_algorithm_between_wire_and_onion() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB)),
            ((1, 2), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB)),
        ],
        3,
    )
    .await;
    let [mut node_0, node_1, node_2] = nodes.try_into().expect("3 nodes");
    let source_node = &mut node_0;
    let first_channel_funding_tx: Hash256 =
        source_node.get_channel_funding_tx(&channels[0]).unwrap();
    let second_channel_funding_tx: Hash256 = node_1.get_channel_funding_tx(&channels[1]).unwrap();

    let forward_amount: u128 = 1000;
    let source_amount: u128 = 1001;
    let onion_hash_algorithm = HashAlgorithm::CkbHash;
    let wire_hash_algorithm = HashAlgorithm::Sha256;
    let session_key = source_node.get_private_key().0.secret_bytes();
    let preimage = gen_rand_sha256_hash();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(forward_amount))
        .payment_preimage(preimage)
        .hash_algorithm(onion_hash_algorithm)
        .payee_pub_key(node_2.pubkey.into())
        .build()
        .expect("build invoice");
    node_2.insert_invoice(invoice.clone(), Some(preimage));
    let payment_hash = *invoice.payment_hash();

    let old_node_0_balance = source_node.get_local_balance_from_channel(channels[0]);
    let old_node_1_left_balance = node_1.get_local_balance_from_channel(channels[0]);
    let old_node_1_right_balance = node_1.get_local_balance_from_channel(channels[1]);
    let old_node_2_balance = node_2.get_local_balance_from_channel(channels[1]);

    let hops_infos = vec![
        PaymentHopData {
            amount: source_amount,
            expiry: now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA * 3,
            next_hop: Some(node_1.pubkey),
            funding_tx_hash: first_channel_funding_tx,
            hash_algorithm: onion_hash_algorithm,
            payment_preimage: None,
            custom_records: None,
        },
        PaymentHopData {
            amount: forward_amount,
            expiry: now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA * 2,
            next_hop: Some(node_2.pubkey),
            funding_tx_hash: second_channel_funding_tx,
            hash_algorithm: onion_hash_algorithm,
            payment_preimage: None,
            custom_records: None,
        },
        PaymentHopData {
            amount: forward_amount,
            expiry: now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA,
            next_hop: None,
            funding_tx_hash: Hash256::default(),
            hash_algorithm: onion_hash_algorithm,
            payment_preimage: None,
            custom_records: None,
        },
    ];
    let packet = PeeledPaymentOnionPacket::create(
        source_node.get_private_key().clone(),
        hops_infos,
        Some(payment_hash.as_ref().to_vec()),
        SECP256K1,
    )
    .expect("create peeled packet");

    let add_tlc_result = call!(source_node.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::ControlFiberChannel(
            ChannelCommandWithId {
                channel_id: channels[0],
                command: ChannelCommand::AddTlc(
                    AddTlcCommand {
                        upstream_tlc_key: None,
                        amount: source_amount,
                        hash_algorithm: wire_hash_algorithm,
                        payment_hash,
                        expiry: now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA * 3,
                        onion_packet: packet.next.clone(),
                        shared_secret: packet.shared_secret,
                        previous_tlc: None,
                        attempt_id: None,
                        is_trampoline_hop: false,
                    },
                    rpc_reply,
                ),
            },
        ))
    })
    .expect("node alive")
    .expect("tlc");

    let offered_id = TLCId::Offered(add_tlc_result.tlc_id);
    wait_until(|| {
        source_node
            .get_tlc(channels[0], offered_id)
            .is_some_and(|tlc| tlc.removed_reason.is_some())
            || node_2.get_local_balance_from_channel(channels[1]) != old_node_2_balance
    })
    .await;

    let tlc = source_node
        .get_tlc(channels[0], offered_id)
        .expect("offered tlc exists");
    let RemoveTlcReason::RemoveTlcFail(packet) = tlc.removed_reason.expect("tlc should be removed")
    else {
        panic!("expected RemoveTlcFail due to mismatched hash algorithm");
    };

    let err = packet
        .decode(&session_key, vec![node_1.pubkey])
        .expect("decode error packet");
    assert_eq!(
        err.error.error_code,
        TlcErrorCode::IncorrectOrUnknownPaymentDetails
    );

    let node_0_balance = source_node.get_local_balance_from_channel(channels[0]);
    let node_1_left_balance = node_1.get_local_balance_from_channel(channels[0]);
    let node_1_right_balance = node_1.get_local_balance_from_channel(channels[1]);
    let node_2_balance = node_2.get_local_balance_from_channel(channels[1]);
    assert_eq!(node_0_balance, old_node_0_balance);
    assert_eq!(node_1_left_balance, old_node_1_left_balance);
    assert_eq!(node_1_right_balance, old_node_1_right_balance);
    assert_eq!(node_2_balance, old_node_2_balance);
}

#[tokio::test]
async fn test_send_payment_middle_hop_restart_will_be_ok() {
    async fn inner_run_restart_test(restart_node_index: usize) {
        init_tracing();

        let funding_amount = MIN_RESERVED_CKB + 1000 * 100_000_000;
        let (mut nodes, _channels) = create_n_nodes_network(
            &[
                ((0, 1), (funding_amount, funding_amount)),
                ((1, 2), (funding_amount, funding_amount)),
                ((2, 3), (funding_amount, funding_amount)),
            ],
            4,
        )
        .await;

        let payment_amount = 10 * 100_000_000;
        let res = nodes[0]
            .send_payment_keysend(&nodes[3], payment_amount, false)
            .await
            .unwrap();

        let payment_hash = res.payment_hash;

        nodes[0].wait_until_success(payment_hash).await;
        let status = nodes[0].get_payment_status(payment_hash).await;
        assert_eq!(status, PaymentStatus::Success);

        nodes[restart_node_index].restart().await;

        // wait for the node to be ready after reestablish channel
        tokio::time::sleep(tokio::time::Duration::from_millis(5000)).await;

        let res = nodes[0]
            .send_payment_keysend(&nodes[3], payment_amount, false)
            .await
            .unwrap();
        let payment_hash = res.payment_hash;
        eprintln!("res: {:?}", payment_hash);

        nodes[0].wait_until_success(payment_hash).await;
        let status = nodes[0].get_payment_status(payment_hash).await;
        assert_eq!(status, PaymentStatus::Success);
    }
    for restart_index in 1..=3 {
        let _ = inner_run_restart_test(restart_index).await;
    }
}

#[tokio::test]
async fn test_send_payment_middle_hop_stop_send_payment_then_start() {
    async fn inner_run_restart_test(restart_node_index: usize) {
        init_tracing();

        let funding_amount = MIN_RESERVED_CKB + 1000 * 100_000_000;
        let (mut nodes, _channels) = create_n_nodes_network(
            &[
                ((0, 1), (funding_amount, funding_amount)),
                ((1, 2), (funding_amount, funding_amount)),
                ((2, 3), (funding_amount, funding_amount)),
            ],
            4,
        )
        .await;

        let payment_amount = 10 * 100_000_000;
        let res = nodes[0]
            .send_payment_keysend(&nodes[3], payment_amount, false)
            .await
            .unwrap();

        let payment_hash = res.payment_hash;

        nodes[0].wait_until_success(payment_hash).await;
        let status = nodes[0].get_payment_status(payment_hash).await;
        assert_eq!(status, PaymentStatus::Success);

        nodes[restart_node_index].stop().await;
        tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;

        let res = nodes[0]
            .send_payment_keysend(&nodes[3], payment_amount, false)
            .await
            .unwrap();
        let payment_hash = res.payment_hash;
        eprintln!("res: {:?}", payment_hash);

        nodes[0].wait_until_failed(payment_hash).await;
        let status = nodes[0].get_payment_status(payment_hash).await;
        assert_eq!(status, PaymentStatus::Failed);

        tokio::time::sleep(tokio::time::Duration::from_millis(4 * 1000)).await;

        // now we start nodes[2], expect the payment will success
        nodes[restart_node_index].start().await;
        tokio::time::sleep(tokio::time::Duration::from_millis(5000)).await;

        // after node reconnect, there will be new channel_update, and payment history will
        // process it to clear the old fail records, with time passed, we can send payment with larger amount
        let mut count = 0;
        loop {
            let res = nodes[0]
                .send_payment_keysend(&nodes[3], payment_amount, true)
                .await;

            if res.is_ok() {
                break;
            } else {
                count += 1;
                tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;
                eprintln!("retry to wait amount increasing: {:?}", count);
            }
        }
    }

    let _ = inner_run_restart_test(2).await;
    let _ = inner_run_restart_test(3).await;
}

#[tokio::test]
async fn test_send_payment_sync_up_new_channel_is_added() {
    init_tracing();

    // create a network with 4 nodes, but only connect with 2 channels
    // node0 -> node1 -> node2  node3
    let (nodes, _channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        4,
    )
    .await;
    let [mut node_0, mut node_1, mut node_2, mut node_3] = nodes.try_into().expect("4 nodes");

    let payment_amount = 10 * 100_000_000;
    let res = node_0
        .send_payment_keysend(&node_3, payment_amount, true)
        .await;

    assert!(res
        .unwrap_err()
        .to_string()
        .contains("Failed to build route"));

    // now add channel for node_2 and node_3
    let (channel_id, funding_tx_hash) = {
        establish_channel_between_nodes(
            &mut node_2,
            &mut node_3,
            ChannelParameters::new(HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT),
        )
        .await
    };
    let funding_tx = node_2
        .get_transaction_view_from_hash(funding_tx_hash)
        .await
        .expect("get funding tx");

    // all the other nodes submit_tx
    for node in [&mut node_0, &mut node_1].into_iter() {
        let res = node.submit_tx(funding_tx.clone()).await;
        assert!(matches!(res, TxStatus::Committed(..)));
        node.add_channel_tx(channel_id, funding_tx_hash);
        wait_for_network_graph_update(node, 3).await;
    }

    let res = node_0
        .send_payment_keysend(&node_3, payment_amount, false)
        .await;

    let payment_hash = res.unwrap().payment_hash;
    node_0.wait_until_success(payment_hash).await;
}

#[tokio::test]
// This test is not stable and may fail randomly, so we ignore it for now.
// The root cause is `assert!(node_0.get_triggered_unexpected_events().await.is_empty())` may fail
#[ignore]
async fn test_send_payment_remove_tlc_with_preimage_will_retry() {
    init_tracing();
    let _span = tracing::info_span!("node", node = "test").entered();
    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        3,
    )
    .await;
    let [mut node_0, mut node_1, node_2] = nodes.try_into().expect("3 nodes");

    let mut payments = HashSet::new();

    for i in 0..10 {
        if i % 2 == 0 {
            let amount = rand::random::<u128>() % 1000 + 1;
            let res = node_0
                .send_payment_keysend(&node_2, amount, false)
                .await
                .unwrap();
            payments.insert(res.payment_hash);
            node_0.wait_until_inflight(res.payment_hash).await;
        } else {
            let amount = rand::random::<u128>() % 1000 + 1;
            let res = node_2
                .send_payment_keysend(&node_0, amount, false)
                .await
                .unwrap();
            node_2.wait_until_created(res.payment_hash).await;
        }
    }

    let node1_pubkey = node_1.pubkey;
    node_0
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            PublicNetworkCommand::DisconnectPeer(
                node1_pubkey,
                PeerDisconnectReason::Requested,
                None,
            ),
        ))
        .expect("node_a alive");

    node_1
        .expect_event(|event| match event {
            NetworkServiceEvent::PeerDisConnected(pubkey, _) => {
                assert_eq!(pubkey, &node_0.pubkey);
                true
            }
            _ => false,
        })
        .await;

    tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;

    // reconnect node_0 and node_1
    node_0.connect_to_nonblocking(&node_1).await;

    // The live channel actor keeps retryable RemoveTlc work and resumes it after reestablishment,
    // so all the payments should succeed after reconnect.
    let started = SystemTime::now();

    loop {
        for payment_hash in payments.clone().iter() {
            assert!(node_0.get_triggered_unexpected_events().await.is_empty());
            assert!(node_1.get_triggered_unexpected_events().await.is_empty());
            assert!(node_2.get_triggered_unexpected_events().await.is_empty());

            node_0.wait_until_final_status(*payment_hash).await;
            let status = node_0.get_payment_status(*payment_hash).await;
            eprintln!("payment_hash: {:?} got status : {:?}", payment_hash, status);
            if status == PaymentStatus::Success {
                payments.remove(payment_hash);
            }
        }
        if payments.is_empty() {
            break;
        }
        let elapsed = SystemTime::now()
            .duration_since(started)
            .expect("time passed")
            .as_secs();
        if elapsed > 50 {
            let node0_state = node_0.get_channel_actor_state(channels[0]);
            eprintln!("peer {:?} node_0_state:", node_0.pubkey);
            node0_state.tlc_state.debug();

            let node1_state = node_1.get_channel_actor_state(channels[0]);
            eprintln!("peer {:?} node1_left_actor_state:", node_1.pubkey);
            node1_state.tlc_state.debug();

            let node1_right_state = node_1.get_channel_actor_state(channels[1]);
            eprintln!("peer {:?} node1_right_actor_state:", node_1.pubkey);
            node1_right_state.tlc_state.debug();

            let node2_state = node_2.get_channel_actor_state(channels[1]);
            eprintln!("peer {:?} node_2_state:", node_2.pubkey);
            node2_state.tlc_state.debug();

            panic!("timeout");
        }
    }
}

#[tokio::test]
#[ignore]
// FIXME: there is a bug in reestablishing channel.
async fn test_send_payment_send_each_other_reestablishing() {
    init_tracing();
    let _span = tracing::info_span!("node", node = "test").entered();
    let (nodes, channels) =
        create_n_nodes_network(&[((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT))], 2).await;
    let [mut node_0, mut node_1] = nodes.try_into().expect("2 nodes");

    let mut payments = HashSet::new();

    for i in 0..20 {
        if i % 2 == 0 {
            let amount = rand::random::<u128>() % 1000 + 1;
            let res = node_0
                .send_payment_keysend(&node_1, amount, false)
                .await
                .unwrap();
            payments.insert(res.payment_hash);
        } else {
            let amount = rand::random::<u128>() % 1000 + 1;
            let _res = node_1
                .send_payment_keysend(&node_0, amount, false)
                .await
                .unwrap();
        }
    }

    let node1_pubkey = node_1.pubkey;
    node_0
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            PublicNetworkCommand::DisconnectPeer(
                node1_pubkey,
                PeerDisconnectReason::Requested,
                None,
            ),
        ))
        .expect("node_a alive");

    node_1
        .expect_event(|event| match event {
            NetworkServiceEvent::PeerDisConnected(pubkey, _) => {
                assert_eq!(pubkey, &node_0.pubkey);
                true
            }
            _ => false,
        })
        .await;

    tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;

    // reconnect node_0 and node_1
    node_0.connect_to_nonblocking(&node_1).await;

    // The live channel actor keeps retryable RemoveTlc work and resumes it after reestablishment,
    // so all the payments should succeed after reconnect.
    let started = SystemTime::now();

    loop {
        for payment_hash in payments.clone().iter() {
            assert!(node_0.get_triggered_unexpected_events().await.is_empty());
            assert!(node_1.get_triggered_unexpected_events().await.is_empty());

            node_0.wait_until_final_status(*payment_hash).await;
            let status = node_0.get_payment_status(*payment_hash).await;
            eprintln!("payment_hash: {:?} got status : {:?}", payment_hash, status);
            if status == PaymentStatus::Success || status == PaymentStatus::Failed {
                payments.remove(payment_hash);
            }
        }
        if payments.is_empty() {
            break;
        }
        let elapsed = SystemTime::now()
            .duration_since(started)
            .expect("time passed")
            .as_secs();
        if elapsed > 50 {
            let node0_state = node_0.get_channel_actor_state(channels[0]);
            eprintln!("peer {:?} node_0_state:", node_0.pubkey);
            node0_state.tlc_state.debug();

            let node1_state = node_1.get_channel_actor_state(channels[0]);
            eprintln!("peer {:?} node1_left_actor_state:", node_1.pubkey);
            node1_state.tlc_state.debug();

            let node1_right_state = node_1.get_channel_actor_state(channels[1]);
            eprintln!("peer {:?} node1_right_actor_state:", node_1.pubkey);
            node1_right_state.tlc_state.debug();

            panic!("timeout");
        }
    }
}

#[tokio::test]
async fn test_send_payment_invoice_cancel_multiple_ops() {
    init_tracing();
    let _span = tracing::info_span!("node", node = "test").entered();
    let (nodes, _channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((2, 0), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        3,
    )
    .await;
    let [node_0, _node_1, _node_2] = nodes.try_into().expect("4 nodes");

    let mut payments = HashSet::new();
    let mut invoices: Vec<CkbInvoice> = vec![];

    let target_pubkey = node_0.pubkey;
    let count = 10;
    for _i in 0..count {
        let preimage = gen_rand_sha256_hash();
        let ckb_invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(100))
            .payment_preimage(preimage)
            .payee_pub_key(target_pubkey.into())
            .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_0.private_key.0))
            .expect("build invoice success");

        node_0.insert_invoice(ckb_invoice.clone(), Some(preimage));
        invoices.push(ckb_invoice);
    }

    for i in 0..count {
        let invoice = &invoices[i];

        node_0.cancel_invoice(invoice.payment_hash());
        let res = node_0
            .send_payment(SendPaymentCommand {
                invoice: Some(invoice.to_string()),
                amount: invoice.amount,
                max_fee_rate: Some(1000),
                allow_self_payment: true,
                ..Default::default()
            })
            .await
            .unwrap();
        payments.insert(res.payment_hash);
        node_0.wait_until_created(res.payment_hash).await;
    }

    loop {
        for payment_hash in payments.clone().iter() {
            node_0.wait_until_final_status(*payment_hash).await;
            let status = node_0.get_payment_status(*payment_hash).await;
            eprintln!("payment_hash: {:?} got status : {:?}", payment_hash, status);
            if status == PaymentStatus::Failed {
                payments.remove(payment_hash);
            }
            assert_ne!(status, PaymentStatus::Success);
        }
        if payments.is_empty() {
            break;
        }
    }
}

#[tokio::test]
async fn test_send_payment_no_preimage_invoice_will_make_payment_failed() {
    init_tracing();
    let _span = tracing::info_span!("node", node = "test").entered();
    let (nodes, _channels) =
        create_n_nodes_network(&[((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT))], 2).await;
    let [node_0, node_1] = nodes.try_into().expect("4 nodes");

    let mut payments = HashSet::new();
    let mut invoices: Vec<CkbInvoice> = vec![];

    let count = 2;
    let target_pubkey = node_1.pubkey;
    // Note: the preimages are not stored in db
    for _i in 0..count {
        let preimage = gen_rand_sha256_hash();
        let ckb_invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(100))
            .payment_preimage(preimage)
            .payee_pub_key(target_pubkey.into())
            .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_1.private_key.0))
            .expect("build invoice success");

        invoices.push(ckb_invoice);
    }

    for i in 0..count {
        let invoice = &invoices[i];

        let res = node_0
            .send_payment(SendPaymentCommand {
                invoice: Some(invoice.to_string()),
                amount: invoice.amount,
                allow_self_payment: true,
                ..Default::default()
            })
            .await
            .unwrap();
        payments.insert(res.payment_hash);
        node_0.wait_until_created(res.payment_hash).await;
    }

    for payment_hash in payments.iter() {
        node_0.wait_until_failed(*payment_hash).await;
    }
}

#[tokio::test]
async fn test_send_payment_with_mixed_channel_hops() {
    init_tracing();
    let _span = tracing::info_span!("node", node = "test").entered();
    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        3,
    )
    .await;
    let [node0, mut node1, mut node2] = nodes.try_into().expect("3 nodes");

    // create a private UDT channel with node_1 and node_2
    let (_new_channel_id, funding_tx) = establish_channel_between_nodes(
        &mut node1,
        &mut node2,
        ChannelParameters {
            public: false,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            funding_udt_type_script: Some(Script::default()), // UDT type
            ..Default::default()
        },
    )
    .await;
    let private_udt_channel = OutPoint::new(funding_tx.into(), 0);

    // get a router from node0 -> node2
    let router = node0
        .build_router(BuildRouterCommand {
            amount: Some(1000),
            hops_info: vec![
                HopRequire {
                    pubkey: node1.pubkey,
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: node2.pubkey,
                    channel_outpoint: None,
                },
            ],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await
        .unwrap();

    let channel0_outpoint = node0.get_channel_outpoint(&channels[0]).unwrap();
    let channel1_outpoint = node1.get_channel_outpoint(&channels[1]).unwrap();
    assert_eq!(router.router_hops[0].channel_outpoint, channel0_outpoint);
    assert_eq!(router.router_hops[1].channel_outpoint, channel1_outpoint);
    let mut copied_router = router.clone();

    // normal payment will succeed
    let res = node0
        .send_payment_with_router(SendPaymentWithRouterCommand {
            router: router.router_hops,
            keysend: Some(true),
            ..Default::default()
        })
        .await;
    eprintln!("res: {:?}", res);
    node0.wait_until_success(res.unwrap().payment_hash).await;

    // now we manually replace the second channel with the UDT channel
    // the payment will failed with proper error code
    copied_router.router_hops[1].channel_outpoint = private_udt_channel;
    let res = node0
        .send_payment_with_router(SendPaymentWithRouterCommand {
            router: copied_router.router_hops,
            keysend: Some(true),
            ..Default::default()
        })
        .await;
    eprintln!("res: {:?}", res);

    let err = res.expect_err("mixed CKB/UDT explicit route should be rejected before sending TLC");
    assert!(
        err.contains("Failed to build route, PathFind error: no path found"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn test_ckb_with_udt_mixed_routes_fail() {
    init_tracing();

    use ckb_types::prelude::*;

    let udt1_script = Script::new_builder().args([1u8; 53].pack()).build();
    let udt2_script = Script::new_builder().args([2u8; 53].pack()).build();

    // A --(CKB)--> B --(CKB)--> C --(CKB)--> A
    // A --(UDT1)--> B --(UDT1)--> C --(UDT1)--> A
    // A --(UDT2)--> B --(UDT2)--> C --(UDT2)--> A
    let channels_params = vec![
        (
            (0, 1),
            ChannelParameters {
                public: true,
                node_a_funding_amount: HUGE_CKB_AMOUNT,
                node_b_funding_amount: HUGE_CKB_AMOUNT,
                ..Default::default()
            },
        ),
        (
            (1, 2),
            ChannelParameters {
                public: true,
                node_a_funding_amount: HUGE_CKB_AMOUNT,
                node_b_funding_amount: HUGE_CKB_AMOUNT,
                ..Default::default()
            },
        ),
        (
            (2, 0),
            ChannelParameters {
                public: true,
                node_a_funding_amount: HUGE_CKB_AMOUNT,
                node_b_funding_amount: HUGE_CKB_AMOUNT,
                ..Default::default()
            },
        ),
        (
            (0, 1),
            ChannelParameters {
                public: true,
                node_a_funding_amount: HUGE_CKB_AMOUNT,
                node_b_funding_amount: HUGE_CKB_AMOUNT,
                funding_udt_type_script: Some(udt1_script.clone()),
                ..Default::default()
            },
        ),
        (
            (1, 2),
            ChannelParameters {
                public: true,
                node_a_funding_amount: HUGE_CKB_AMOUNT,
                node_b_funding_amount: HUGE_CKB_AMOUNT,
                funding_udt_type_script: Some(udt1_script.clone()),
                ..Default::default()
            },
        ),
        (
            (2, 0),
            ChannelParameters {
                public: true,
                node_a_funding_amount: HUGE_CKB_AMOUNT,
                node_b_funding_amount: HUGE_CKB_AMOUNT,
                funding_udt_type_script: Some(udt1_script.clone()),
                ..Default::default()
            },
        ),
        (
            (0, 1),
            ChannelParameters {
                public: true,
                node_a_funding_amount: HUGE_CKB_AMOUNT,
                node_b_funding_amount: HUGE_CKB_AMOUNT,
                funding_udt_type_script: Some(udt2_script.clone()),
                ..Default::default()
            },
        ),
        (
            (1, 2),
            ChannelParameters {
                public: true,
                node_a_funding_amount: HUGE_CKB_AMOUNT,
                node_b_funding_amount: HUGE_CKB_AMOUNT,
                funding_udt_type_script: Some(udt2_script.clone()),
                ..Default::default()
            },
        ),
        (
            (2, 0),
            ChannelParameters {
                public: true,
                node_a_funding_amount: HUGE_CKB_AMOUNT,
                node_b_funding_amount: HUGE_CKB_AMOUNT,
                funding_udt_type_script: Some(udt2_script.clone()),
                ..Default::default()
            },
        ),
    ];

    let (nodes, channels) = create_n_nodes_network_with_params(&channels_params, 3, None).await;
    let [node_a, node_b, node_c] = nodes.try_into().expect("3 nodes");

    let small_ckb_router = node_a
        .build_router(BuildRouterCommand {
            amount: Some(1),
            hops_info: vec![
                HopRequire {
                    pubkey: node_b.pubkey,
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: node_c.pubkey,
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: node_a.pubkey,
                    channel_outpoint: None,
                },
            ],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await
        .unwrap();
    let res = node_a
        .send_payment_with_router(SendPaymentWithRouterCommand {
            router: small_ckb_router.router_hops.clone(),
            keysend: Some(true),
            ..Default::default()
        })
        .await;

    let error = res.unwrap_err();
    assert!(error.contains("max_fee_amount is too low for selected route"));

    let amount: u128 = 1000;

    let ckb_router = node_a
        .build_router(BuildRouterCommand {
            amount: Some(amount),
            hops_info: vec![
                HopRequire {
                    pubkey: node_b.pubkey,
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: node_c.pubkey,
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: node_a.pubkey,
                    channel_outpoint: None,
                },
            ],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await
        .unwrap();

    let udt1_router = node_a
        .build_router(BuildRouterCommand {
            amount: Some(amount),
            hops_info: vec![
                HopRequire {
                    pubkey: node_b.pubkey,
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: node_c.pubkey,
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: node_a.pubkey,
                    channel_outpoint: None,
                },
            ],
            udt_type_script: Some(udt1_script.clone()),
            final_tlc_expiry_delta: None,
        })
        .await
        .unwrap();

    let udt2_router = node_a
        .build_router(BuildRouterCommand {
            amount: Some(amount),
            hops_info: vec![
                HopRequire {
                    pubkey: node_b.pubkey,
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: node_c.pubkey,
                    channel_outpoint: None,
                },
                HopRequire {
                    pubkey: node_a.pubkey,
                    channel_outpoint: None,
                },
            ],
            udt_type_script: Some(udt2_script.clone()),
            final_tlc_expiry_delta: None,
        })
        .await
        .unwrap();

    let udt2_channels = vec![channels[6], channels[7], channels[8]];
    let before_udt2_balances = capture_balances(&[&node_a, &node_b, &node_c], &udt2_channels);

    for _ in 0..3 {
        let res = node_a
            .send_payment_with_router(SendPaymentWithRouterCommand {
                router: ckb_router.router_hops.clone(),
                keysend: Some(true),
                ..Default::default()
            })
            .await
            .unwrap();
        node_a.wait_until_payment_finished(res.payment_hash).await;

        let res = node_a
            .send_payment_with_router(SendPaymentWithRouterCommand {
                router: udt1_router.router_hops.clone(),
                keysend: Some(true),
                udt_type_script: Some(udt1_script.clone()),
                ..Default::default()
            })
            .await
            .unwrap();
        node_a.wait_until_payment_finished(res.payment_hash).await;
    }

    let after_udt2_balances = capture_balances(&[&node_a, &node_b, &node_c], &udt2_channels);
    assert_eq!(
        before_udt2_balances, after_udt2_balances,
        "UDT2 balances should remain unchanged"
    );

    let mixed_router = vec![
        ckb_router.router_hops[0].clone(),
        udt1_router.router_hops[1].clone(),
        udt2_router.router_hops[2].clone(),
    ];
    let err = node_a
        .send_payment_with_router(SendPaymentWithRouterCommand {
            router: mixed_router,
            keysend: Some(true),
            ..Default::default()
        })
        .await
        .expect_err("mixed CKB/UDT explicit route should be rejected before sending TLC");
    assert!(
        err.contains("Failed to build route, PathFind error: no path found"),
        "unexpected error: {err}"
    );

    let mixed_router = vec![
        udt1_router.router_hops[0].clone(),
        udt1_router.router_hops[1].clone(),
        udt2_router.router_hops[2].clone(),
    ];
    let err = node_a
        .send_payment_with_router(SendPaymentWithRouterCommand {
            router: mixed_router,
            keysend: Some(true),
            udt_type_script: Some(udt1_script.clone()),
            ..Default::default()
        })
        .await
        .expect_err("mixed UDT explicit route should be rejected before sending TLC");
    assert!(
        err.contains("Failed to build route, PathFind error: no path found"),
        "unexpected error: {err}"
    );

    let mixed_router = vec![
        ckb_router.router_hops[0].clone(),
        udt1_router.router_hops[1].clone(),
        ckb_router.router_hops[2].clone(),
    ];
    let err = node_a
        .send_payment_with_router(SendPaymentWithRouterCommand {
            router: mixed_router,
            keysend: Some(true),
            ..Default::default()
        })
        .await
        .expect_err("mixed CKB/UDT explicit route should be rejected before sending TLC");
    assert!(
        err.contains("Failed to build route, PathFind error: no path found"),
        "unexpected error: {err}"
    );

    let mixed_router = vec![
        udt1_router.router_hops[0].clone(),
        udt2_router.router_hops[1].clone(),
        udt1_router.router_hops[2].clone(),
    ];
    let err = node_a
        .send_payment_with_router(SendPaymentWithRouterCommand {
            router: mixed_router,
            keysend: Some(true),
            udt_type_script: Some(udt1_script.clone()),
            ..Default::default()
        })
        .await
        .expect_err("mixed UDT explicit route should be rejected before sending TLC");
    assert!(
        err.contains("Failed to build route, PathFind error: no path found"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn test_send_payment_with_first_channel_retry_will_be_ok() {
    init_tracing();
    let _span = tracing::info_span!("node", node = "test").entered();
    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((0, 1), (HUGE_CKB_AMOUNT + 500, HUGE_CKB_AMOUNT)),
            ((0, 1), (HUGE_CKB_AMOUNT + 1000, HUGE_CKB_AMOUNT)), // multiple node0 -> node1 channels
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        3,
    )
    .await;
    let [node0, _node1, node2] = nodes.try_into().expect("3 nodes");

    // disable channels[2], which will be the first time choice of send_payment
    node0.disable_channel_stealthy(channels[2]).await;

    tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;

    let payment = node0
        .send_payment_keysend(&node2, 1000, false)
        .await
        .unwrap();
    node0
        .expect_router_used_channel(&payment, channels[2])
        .await;
    eprintln!("payment: {:?}", payment);
    node0.wait_until_success(payment.payment_hash).await;
    let payment_session = node0.get_payment_session(payment.payment_hash).unwrap();
    for i in 0..=2 {
        let channel_outpoint = node0.get_channel_outpoint(&channels[i]);
        eprintln!("i channel_outpoint: {:?}", channel_outpoint);
    }
    eprintln!("payment_session router: {:?}", payment_session);

    // node0 will succeeded with another channel
    node0
        .expect_payment_used_channel(payment.payment_hash, channels[1])
        .await;
    assert_eq!(payment_session.retry_times(), 2);
}

#[tokio::test]
#[ignore]
async fn test_send_payment_with_reconnect_two_times() {
    init_tracing();
    let _span = tracing::info_span!("node", node = "test").entered();
    let (nodes, _channels) =
        create_n_nodes_network(&[((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT))], 2).await;
    let [mut node0, mut node1] = nodes.try_into().expect("2 nodes");

    for _i in 0..2 {
        let mut payments = HashSet::new();
        for _j in 0..5 {
            let res = node0
                .send_payment_keysend(&node1, 1000, false)
                .await
                .unwrap();
            let payment_hash = res.payment_hash;
            payments.insert(payment_hash);
        }

        // disconnect peer
        let node1_pubkey = node1.pubkey;
        node0
            .network_actor
            .send_message(NetworkActorMessage::new_command(
                PublicNetworkCommand::DisconnectPeer(
                    node1_pubkey,
                    PeerDisconnectReason::Requested,
                    None,
                ),
            ))
            .expect("node_a alive");

        node1
            .expect_event(|event| match event {
                NetworkServiceEvent::PeerDisConnected(pubkey, _) => {
                    assert_eq!(pubkey, &node0.pubkey);
                    true
                }
                _ => false,
            })
            .await;

        tokio::time::sleep(tokio::time::Duration::from_millis(2000)).await;

        // reconnect peer
        node0.connect_to_nonblocking(&node1).await;

        tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;
        // wait for the payment to be retried
        for _i in 0..20 {
            assert!(node0.get_triggered_unexpected_events().await.is_empty());
            assert!(node1.get_triggered_unexpected_events().await.is_empty());
            for payment_hash in payments.clone().iter() {
                node0.wait_until_final_status(*payment_hash).await;
                let status = node0.get_payment_status(*payment_hash).await;
                eprintln!("payment_hash: {:?} got status : {:?}", payment_hash, status);
                if status == PaymentStatus::Success || status == PaymentStatus::Failed {
                    payments.remove(payment_hash);
                } else if status == PaymentStatus::Created {
                    // wait for the payment to be retried
                    let payment_session = node0.get_payment_session(*payment_hash).unwrap();
                    eprintln!(
                        "payment_session attempts: {:?}",
                        payment_session.attempts_count()
                    );
                }
            }
            if payments.is_empty() {
                break;
            }
        }
        if !payments.is_empty() {
            panic!("some payments are not finished: {:?}", payments);
        }
    }
}

#[tokio::test]
async fn test_send_payment_pending_count_on_find_path() {
    init_tracing();
    let _span = tracing::info_span!("node", node = "test").entered();
    let funding_amount = HUGE_CKB_AMOUNT;
    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (funding_amount, funding_amount)),
            // we build multiple channels between node_1 and node_2
            ((1, 2), (funding_amount, funding_amount)),
            ((1, 2), (funding_amount, funding_amount)),
            ((1, 2), (funding_amount, funding_amount)),
            ((1, 2), (funding_amount, funding_amount)),
            // node_2 -> node_3
            ((2, 3), (funding_amount, funding_amount)),
        ],
        4,
    )
    .await;

    let mut payments = HashSet::new();
    let mut channel_stats_map = HashMap::new();
    for i in 0..20 {
        let payment_amount = 10;
        let res = nodes[0]
            .send_payment_keysend(&nodes[3], payment_amount, false)
            .await
            .unwrap();

        let payment_hash = res.payment_hash;
        let second_hop_channel = res.routers[0].nodes[1].channel_outpoint.clone();
        channel_stats_map
            .entry(second_hop_channel)
            .and_modify(|e| *e += 1)
            .or_insert(1);

        eprintln!("i: {:?} payment_hash: {:?}", i, payment_hash);
        payments.insert(payment_hash);
    }

    // assert that the path finding tried multiple middle channels
    let mut used_channel_count = 0;
    for channel in &channels[1..channels.len() - 1] {
        let funding_tx = nodes[0].get_channel_funding_tx(channel).unwrap();
        let channel_outpoint = OutPoint::new(funding_tx.into(), 0);

        let tried_count = channel_stats_map.get(&channel_outpoint).unwrap_or(&0);
        debug!(
            "check channel_outpoint: {:?}, count: {:?}",
            channel_outpoint, tried_count
        );
        if *tried_count > 0 {
            used_channel_count += 1;
        }
    }
    assert!(used_channel_count >= 3);
}

#[tokio::test]
async fn test_send_payment_check_router_always_the_right_one() {
    init_tracing();
    let _span = tracing::info_span!("node", node = "test").entered();
    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 3), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 4), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 5), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        6,
    )
    .await;

    let channel1_funding_tx = nodes[0].get_channel_funding_tx(&channels[0]).unwrap();
    let channel1_outpoint = OutPoint::new(channel1_funding_tx.into(), 0);
    let channel2_funding_tx = nodes[1].get_channel_funding_tx(&channels[1]).unwrap();
    let channel2_outpoint = OutPoint::new(channel2_funding_tx.into(), 0);

    let check_router = |router: &SessionRoute| {
        assert_eq!(router.nodes[0].channel_outpoint, channel1_outpoint);
        assert_eq!(router.nodes[1].channel_outpoint, channel2_outpoint);
    };

    for _i in 0..5 {
        let res = nodes[0]
            .send_payment_keysend(&nodes[2], 100, false)
            .await
            .unwrap();
        check_router(&res.routers[0]);
    }

    let res = nodes[0]
        .send_payment_keysend(&nodes[2], 100, false)
        .await
        .unwrap();
    check_router(&res.routers[0]);
}

#[tokio::test]
async fn test_send_payment_with_reverse_channel_of_capaicity_not_enough() {
    init_tracing();
    let _span = tracing::info_span!("node", node = "test").entered();
    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (160000 + MIN_RESERVED_CKB, MIN_RESERVED_CKB)),
            ((1, 2), (170000 + MIN_RESERVED_CKB, MIN_RESERVED_CKB)),
            // path finding algorighm will choose this channel firstly,
            // since it has more capacity than the above two channels,
            // but there capacity from 1->2 is not enough for the payment
            // so the first payment will retry two times,
            // and the following payments will only retry once
            ((2, 1), (180000 + MIN_RESERVED_CKB, MIN_RESERVED_CKB)),
        ],
        3,
    )
    .await;

    let node0_actor_state = nodes[0].get_channel_actor_state(channels[0]);
    eprintln!(
        "node_0: {:?} {:?}",
        node0_actor_state.to_local_amount, node0_actor_state.to_remote_amount
    );

    let node1_actor_state = nodes[1].get_channel_actor_state(channels[0]);
    eprintln!(
        "node_1: {:?} {:?}",
        node1_actor_state.to_local_amount, node1_actor_state.to_remote_amount
    );

    let mut payments = HashSet::new();
    let mut statistic = HashMap::new();

    let count = 5;
    for _i in 0..count {
        let payment = nodes[0]
            .send_payment(SendPaymentCommand {
                target_pubkey: Some(nodes[2].pubkey),
                amount: Some(30000),
                keysend: Some(true),
                ..Default::default()
            })
            .await;
        let payment_hash = payment.unwrap().payment_hash;
        nodes[0].wait_until_success(payment_hash).await;
        let session = nodes[0].get_payment_session(payment_hash).unwrap();
        let retry_times = session.retry_times();
        debug!(
            "payment_hash: {:?} retry_times: {:?}",
            payment_hash, retry_times
        );
        statistic
            .entry(retry_times)
            .and_modify(|e| *e += 1)
            .or_insert(1);
        payments.insert(payment_hash);
    }

    // assert only one payment session will try 2 times
    assert_eq!(statistic[&2], 1);
    assert_eq!(statistic[&1], count - 1);
}

#[tokio::test]
#[ignore]
/// this test now can only run with cargo nextest,
/// since it invoiving a global TOKIO_TASK_TRACKER_WITH_CANCELLATION
async fn test_network_cancel_error_handling() {
    use ractor::registry;
    init_tracing();
    let _span = tracing::info_span!("node", node = "test").entered();
    let (nodes, _channels) = create_n_nodes_network(
        &[
            ((0, 1), (13900000000 + MIN_RESERVED_CKB, MIN_RESERVED_CKB)),
            ((1, 2), (14000000000 + MIN_RESERVED_CKB, MIN_RESERVED_CKB)),
            ((2, 1), (14100000000 + MIN_RESERVED_CKB, MIN_RESERVED_CKB)),
        ],
        3,
    )
    .await;

    let all_actors = registry::registered();
    error!("all actors: {:?}", all_actors.len());

    for i in 0..6 {
        let channel_prefix = format!("Channel-{}", i);
        assert!(
            all_actors
                .iter()
                .any(|actor| { actor.starts_with(&channel_prefix) }),
            "Channel actor should be registered with prefix {}",
            channel_prefix
        );
    }

    for i in 0..3 {
        let network_name = format!("network actor at {}", nodes[i].base_dir.to_str());
        assert!(
            registry::where_is(network_name).is_some(),
            "Network actor should be registered"
        );
    }

    tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
    cancel_tasks_and_wait_for_completion().await;
    tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;

    for i in 0..3 {
        let network_name = format!("network actor at {}", nodes[i].base_dir.to_str());
        assert!(
            registry::where_is(network_name).is_none(),
            "Network actor should be removed"
        );
    }
    assert!(registry::registered().is_empty());
}

#[tokio::test]
async fn test_send_payment_will_use_sent_amount_for_better_path_finding() {
    init_tracing();
    let _span = tracing::info_span!("node", node = "test").entered();
    let (nodes, _channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (105 + MIN_RESERVED_CKB, MIN_RESERVED_CKB)),
            ((1, 2), (105 + MIN_RESERVED_CKB, MIN_RESERVED_CKB)),
            ((1, 2), (105 + MIN_RESERVED_CKB, MIN_RESERVED_CKB)),
            ((2, 3), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        4,
    )
    .await;

    let [node0, _node1, _node2, node3] = nodes.try_into().expect("4 nodes");

    let payment0 = node0
        .send_payment_keysend(&node3, 100, false)
        .await
        .unwrap()
        .payment_hash;
    let payment0_retry_times = node0.get_payment_session(payment0).unwrap().retry_times();
    node0.wait_until_payment_finished(payment0).await;
    assert_eq!(payment0_retry_times, 1);

    let payment1 = node0
        .send_payment_keysend(&node3, 100, false)
        .await
        .unwrap()
        .payment_hash;

    node0.wait_until_payment_finished(payment1).await;
    let payment1_retry_times = node0.get_payment_session(payment1).unwrap().retry_times();

    // sent_amount only track the amount inflight.
    // so here we will retry the payment once
    assert_eq!(payment1_retry_times, 2);

    let payment2 = node0
        .send_payment_keysend(&node3, 100, false)
        .await
        .unwrap()
        .payment_hash;

    node0.wait_until_payment_finished(payment2).await;
    let payment2_retry_times = node0.get_payment_session(payment2).unwrap().retry_times();
    // sent_amount only track the amount inflight.
    assert_eq!(payment2_retry_times, 2);
}

#[tokio::test]
async fn test_send_payment_dry_run_will_not_create_payment_session() {
    init_tracing();

    let (nodes, _channels) = create_n_nodes_network(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 400000, MIN_RESERVED_CKB)),
            ((1, 2), (MIN_RESERVED_CKB + 100000, MIN_RESERVED_CKB)),
        ],
        4,
    )
    .await;
    let [node_0, _node_1, node_2, node_3] = nodes.try_into().expect("4 nodes");

    let payment_hash = gen_rand_sha256_hash();
    let res = node_0
        .send_payment(SendPaymentCommand {
            payment_hash: Some(payment_hash),
            amount: Some(1000),
            dry_run: true,
            target_pubkey: node_3.pubkey.into(),
            ..Default::default()
        })
        .await;
    eprintln!("res: {:?}", res);
    let payment = node_0.get_payment_session(payment_hash);
    assert!(payment.is_none(), "Payment session should not be created");

    let payment_hash = gen_rand_sha256_hash();
    let res = node_0
        .send_payment(SendPaymentCommand {
            payment_hash: Some(payment_hash),
            amount: Some(1000),
            dry_run: true,
            target_pubkey: node_2.pubkey.into(),
            ..Default::default()
        })
        .await;
    assert!(res.is_ok(), "Send payment query failed: {:?}", res);
    let payment = node_0.get_payment_session(payment_hash);
    assert!(payment.is_none(), "Payment session should not be created");
}

#[tokio::test]
async fn test_payment_with_payment_data_record() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[((0, 1), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB))],
        2,
    )
    .await;
    let [mut node_0, node_1] = nodes.try_into().expect("2 nodes");
    let source_node = &mut node_0;
    let target_pubkey = node_1.pubkey;

    let preimage = gen_rand_sha256_hash();
    let payment_secret = gen_rand_sha256_hash();
    let ckb_invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(10000000000))
        .payment_preimage(preimage)
        .payee_pub_key(target_pubkey.into())
        .allow_mpp(false)
        .payment_secret(payment_secret)
        .build()
        .expect("build invoice success");

    node_1.insert_invoice(ckb_invoice.clone(), Some(preimage));

    let payment_hash = *ckb_invoice.payment_hash();
    let hash_algorithm = HashAlgorithm::CkbHash;

    let mut custom_records = PaymentCustomRecords::default();
    let record = BasicMppPaymentData::new(payment_secret, 10000000000);
    record.write(&mut custom_records);
    let hops_infos = vec![
        PaymentHopData {
            amount: 10000000000,
            expiry: now_timestamp_as_millis_u64()
                + DEFAULT_FINAL_TLC_EXPIRY_DELTA
                + DEFAULT_TLC_EXPIRY_DELTA,
            next_hop: Some(target_pubkey),
            hash_algorithm,
            custom_records: Some(custom_records.clone()),
            ..Default::default()
        },
        PaymentHopData {
            amount: 10000000000,
            expiry: now_timestamp_as_millis_u64()
                + DEFAULT_FINAL_TLC_EXPIRY_DELTA
                + DEFAULT_TLC_EXPIRY_DELTA,
            hash_algorithm,
            custom_records: Some(custom_records.clone()),
            ..Default::default()
        },
    ];

    let packet = PeeledPaymentOnionPacket::create(
        source_node.get_private_key().clone(),
        hops_infos.clone(),
        Some(payment_hash.as_ref().to_vec()),
        SECP256K1,
    )
    .expect("create peeled packet");

    let add_tlc_result_1 = ractor::call!(source_node.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::ControlFiberChannel(
            ChannelCommandWithId {
                channel_id: channels[0],
                command: ChannelCommand::AddTlc(
                    AddTlcCommand {
                        upstream_tlc_key: None,
                        amount: 10000000000,
                        hash_algorithm,
                        payment_hash,
                        expiry: now_timestamp_as_millis_u64()
                            + DEFAULT_FINAL_TLC_EXPIRY_DELTA
                            + DEFAULT_TLC_EXPIRY_DELTA,
                        onion_packet: packet.next.clone(),
                        shared_secret: packet.shared_secret,
                        is_trampoline_hop: false,
                        previous_tlc: None,
                        attempt_id: None,
                    },
                    rpc_reply,
                ),
            },
        ))
    })
    .expect("node alive")
    .expect("tlc");

    tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;

    // wait tlc 1 is removed
    wait_until_timeout(30_000, || {
        source_node
            .get_tlc(channels[0], TLCId::Offered(add_tlc_result_1.tlc_id))
            .is_none()
    })
    .await;

    let node_0_balance = source_node.get_local_balance_from_channel(channels[0]);
    let node_1_balance = node_1.get_local_balance_from_channel(channels[0]);
    assert_eq!(node_0_balance, 0);
    assert_eq!(node_1_balance, 10000000000);
}

#[tokio::test]
async fn test_payment_with_insufficient_total_amount() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[((0, 1), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB))],
        2,
    )
    .await;
    let [mut node_0, node_1] = nodes.try_into().expect("2 nodes");
    let source_node = &mut node_0;
    let target_pubkey = node_1.pubkey;

    let preimage = gen_rand_sha256_hash();
    let payment_secret = gen_rand_sha256_hash();
    let ckb_invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(10000000000))
        .payment_preimage(preimage)
        .payee_pub_key(target_pubkey.into())
        .allow_mpp(false)
        .payment_secret(payment_secret)
        .build()
        .expect("build invoice success");

    node_1.insert_invoice(ckb_invoice.clone(), Some(preimage));

    let payment_hash = *ckb_invoice.payment_hash();
    let hash_algorithm = HashAlgorithm::CkbHash;

    let mut custom_records = PaymentCustomRecords::default();
    // set total amount to 20000000000, but pay only 10000000000
    let record = BasicMppPaymentData::new(payment_secret, 20000000000);
    record.write(&mut custom_records);
    let hops_infos = vec![
        PaymentHopData {
            amount: 10000000000,
            expiry: now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA,
            next_hop: Some(target_pubkey),
            hash_algorithm,
            custom_records: Some(custom_records.clone()),
            ..Default::default()
        },
        PaymentHopData {
            amount: 10000000000,
            expiry: now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA,
            hash_algorithm,
            custom_records: Some(custom_records.clone()),
            ..Default::default()
        },
    ];

    let packet = PeeledPaymentOnionPacket::create(
        source_node.get_private_key().clone(),
        hops_infos.clone(),
        Some(payment_hash.as_ref().to_vec()),
        SECP256K1,
    )
    .expect("create peeled packet");

    let add_tlc_result_1 = ractor::call!(source_node.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::ControlFiberChannel(
            ChannelCommandWithId {
                channel_id: channels[0],
                command: ChannelCommand::AddTlc(
                    AddTlcCommand {
                        upstream_tlc_key: None,
                        amount: 10000000000,
                        hash_algorithm,
                        payment_hash,
                        expiry: now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA,
                        onion_packet: packet.next.clone(),
                        shared_secret: packet.shared_secret,
                        is_trampoline_hop: false,
                        previous_tlc: None,
                        attempt_id: None,
                    },
                    rpc_reply,
                ),
            },
        ))
    })
    .expect("node alive")
    .expect("tlc");

    // timeout hold tlc after 5 seconds
    let channel_id = channels[0];
    let tlc_id = add_tlc_result_1.tlc_id;
    node_1
        .network_actor
        .send_after(Duration::from_secs(5), move || {
            NetworkActorMessage::new_command(FiberActorCommand::TimeoutHoldTlc(
                payment_hash,
                channel_id,
                tlc_id,
            ))
        });

    // because tlc is not fulfilled, it should be removed after 5 seconds instead of settling
    while source_node
        .get_tlc(channels[0], TLCId::Offered(add_tlc_result_1.tlc_id))
        .unwrap()
        .removed_reason
        .is_none()
    {
        tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
    }

    // tlc should be removed after 5 seconds
    let tlc_result = source_node
        .get_tlc(channels[0], TLCId::Offered(add_tlc_result_1.tlc_id))
        .unwrap()
        .removed_reason;
    assert!(matches!(
        tlc_result,
        Some(RemoveTlcReason::RemoveTlcFail(..))
    ));

    // balance should not change
    let node_0_balance = source_node.get_local_balance_from_channel(channels[0]);
    let node_1_balance = node_1.get_local_balance_from_channel(channels[0]);
    assert_eq!(node_0_balance, 10000000000);
    assert_eq!(node_1_balance, 0);
}

#[tokio::test]
async fn test_delayed_final_hold_invoice_cancel_failure_is_decodable_by_payer() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[((0, 1), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB))],
        2,
    )
    .await;
    let [node_0, node_1] = nodes.try_into().expect("2 nodes");
    let target_pubkey = node_1.pubkey;

    let payment_hash = gen_rand_sha256_hash();
    let payment_secret = gen_rand_sha256_hash();
    let ckb_invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(10000000000))
        .payment_hash(payment_hash)
        .payee_pub_key(target_pubkey.into())
        .allow_mpp(false)
        .payment_secret(payment_secret)
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_1.private_key.0))
        .expect("build invoice success");

    node_1.insert_invoice(ckb_invoice.clone(), None);

    node_0
        .send_payment(SendPaymentCommand {
            invoice: Some(ckb_invoice.to_string()),
            ..Default::default()
        })
        .await
        .expect("send hold invoice payment");

    wait_until_timeout(10_000, || {
        node_1.get_invoice_status(&payment_hash) == Some(CkbInvoiceStatus::Received)
    })
    .await;

    let payment_session = node_0
        .get_payment_session(payment_hash)
        .expect("payment session exists");
    let attempt = payment_session
        .attempts()
        .next()
        .expect("payment has one attempt")
        .clone();
    let offered_tlc_id = node_0
        .get_channel_actor_state(channels[0])
        .tlc_state
        .offered_tlcs
        .tlcs
        .iter()
        .find(|tlc| tlc.payment_hash == payment_hash)
        .map(|tlc| TLCId::Offered(tlc.id()))
        .expect("offered hold tlc exists");

    node_1.cancel_invoice(&payment_hash);

    wait_until_timeout(10_000, || {
        node_0
            .get_tlc(channels[0], offered_tlc_id)
            .is_some_and(|tlc| tlc.removed_reason.is_some())
    })
    .await;

    let tlc = node_0
        .get_tlc(channels[0], offered_tlc_id)
        .expect("offered tlc exists");
    let Some(RemoveTlcReason::RemoveTlcFail(packet)) = tlc.removed_reason else {
        panic!("expected delayed RemoveTlcFail");
    };

    let decoded = packet
        .decode(&attempt.session_key, attempt.hops_public_keys())
        .expect("payer should decode delayed final-hop failure");
    assert!(matches!(
        decoded.error.error_code,
        TlcErrorCode::InvoiceCancelled | TlcErrorCode::HoldTlcTimeout
    ));
    assert_eq!(decoded.hop_index, 0);
}

#[tokio::test]
async fn test_payment_with_wrong_payment_secret() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[((0, 1), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB))],
        2,
    )
    .await;
    let [mut node_0, node_1] = nodes.try_into().expect("2 nodes");
    let source_node = &mut node_0;
    let target_pubkey = node_1.pubkey;

    let preimage = gen_rand_sha256_hash();
    let payment_secret = gen_rand_sha256_hash();
    let ckb_invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(10000000000))
        .payment_preimage(preimage)
        .payee_pub_key(target_pubkey.into())
        .allow_mpp(false)
        .payment_secret(payment_secret)
        .build()
        .expect("build invoice success");

    node_1.insert_invoice(ckb_invoice.clone(), Some(preimage));

    let payment_hash = *ckb_invoice.payment_hash();
    let hash_algorithm = HashAlgorithm::CkbHash;

    let wrong_payment_secret = gen_rand_sha256_hash();
    let mut custom_records = PaymentCustomRecords::default();
    let record = BasicMppPaymentData::new(wrong_payment_secret, 10000000000);
    record.write(&mut custom_records);
    let hops_infos = vec![
        PaymentHopData {
            amount: 10000000000,
            expiry: now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA,
            next_hop: Some(target_pubkey),
            hash_algorithm,
            custom_records: Some(custom_records.clone()),
            ..Default::default()
        },
        PaymentHopData {
            amount: 10000000000,
            expiry: now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA,
            hash_algorithm,
            custom_records: Some(custom_records.clone()),
            ..Default::default()
        },
    ];

    let packet = PeeledPaymentOnionPacket::create(
        source_node.get_private_key().clone(),
        hops_infos.clone(),
        Some(payment_hash.as_ref().to_vec()),
        SECP256K1,
    )
    .expect("create peeled packet");

    let add_tlc_result_1 = ractor::call!(source_node.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::ControlFiberChannel(
            ChannelCommandWithId {
                channel_id: channels[0],
                command: ChannelCommand::AddTlc(
                    AddTlcCommand {
                        upstream_tlc_key: None,
                        amount: 10000000000,
                        hash_algorithm,
                        payment_hash,
                        expiry: now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA,
                        onion_packet: packet.next.clone(),
                        shared_secret: packet.shared_secret,
                        is_trampoline_hop: false,
                        previous_tlc: None,
                        attempt_id: None,
                    },
                    rpc_reply,
                ),
            },
        ))
    })
    .expect("node alive")
    .expect("tlc");

    tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;

    // wait tlc 1 is removed
    while source_node
        .get_tlc(channels[0], TLCId::Offered(add_tlc_result_1.tlc_id))
        .is_some_and(|t| t.removed_reason.is_none())
    {
        tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
    }

    let tlc_result = source_node
        .get_tlc(channels[0], TLCId::Offered(add_tlc_result_1.tlc_id))
        .unwrap()
        .removed_reason;
    assert!(matches!(
        tlc_result,
        Some(RemoveTlcReason::RemoveTlcFail(..))
    ));

    let node_0_balance = source_node.get_local_balance_from_channel(channels[0]);
    let node_1_balance = node_1.get_local_balance_from_channel(channels[0]);
    assert_eq!(node_0_balance, 10000000000);
    assert_eq!(node_1_balance, 0);
}

#[tokio::test]
async fn test_payment_with_insufficient_amount_with_payment_data() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB)),
            ((0, 1), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB)),
        ],
        2,
    )
    .await;
    let [mut node_0, node_1] = nodes.try_into().expect("2 nodes");
    let source_node = &mut node_0;
    let target_pubkey = node_1.pubkey;

    let preimage = gen_rand_sha256_hash();
    let payment_secret = gen_rand_sha256_hash();
    let ckb_invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(10000000000))
        .payment_preimage(preimage)
        .payee_pub_key(target_pubkey.into())
        .allow_mpp(false)
        .payment_secret(payment_secret)
        .build()
        .expect("build invoice success");

    node_1.insert_invoice(ckb_invoice.clone(), Some(preimage));

    let payment_hash = *ckb_invoice.payment_hash();
    let hash_algorithm = HashAlgorithm::CkbHash;

    let mut custom_records = PaymentCustomRecords::default();
    let record = BasicMppPaymentData::new(payment_secret, 9000000000);
    record.write(&mut custom_records);
    let hops_infos = vec![
        PaymentHopData {
            amount: 9000000000,
            expiry: now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA,
            next_hop: Some(target_pubkey),
            hash_algorithm,
            custom_records: Some(custom_records.clone()),
            ..Default::default()
        },
        PaymentHopData {
            amount: 9000000000,
            expiry: now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA,
            hash_algorithm,
            custom_records: Some(custom_records.clone()),
            ..Default::default()
        },
    ];

    let packet = PeeledPaymentOnionPacket::create(
        source_node.get_private_key().clone(),
        hops_infos.clone(),
        Some(payment_hash.as_ref().to_vec()),
        SECP256K1,
    )
    .expect("create peeled packet");

    let add_tlc_result_1 = ractor::call!(source_node.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::ControlFiberChannel(
            ChannelCommandWithId {
                channel_id: channels[0],
                command: ChannelCommand::AddTlc(
                    AddTlcCommand {
                        upstream_tlc_key: None,
                        amount: 9000000000,
                        hash_algorithm,
                        payment_hash,
                        expiry: now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA,
                        onion_packet: packet.next.clone(),
                        shared_secret: packet.shared_secret,
                        is_trampoline_hop: false,
                        previous_tlc: None,
                        attempt_id: None,
                    },
                    rpc_reply,
                ),
            },
        ))
    })
    .expect("node alive")
    .expect("tlc");

    tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;

    // wait tlc 1 is removed
    while source_node
        .get_tlc(channels[0], TLCId::Offered(add_tlc_result_1.tlc_id))
        .is_some_and(|t| t.removed_reason.is_none())
    {
        tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
    }

    let tlc_result = source_node
        .get_tlc(channels[0], TLCId::Offered(add_tlc_result_1.tlc_id))
        .unwrap()
        .removed_reason;
    assert!(matches!(
        tlc_result,
        Some(RemoveTlcReason::RemoveTlcFail(..))
    ));

    let node_0_balance = source_node.get_local_balance_from_channel(channels[0]);
    let node_1_balance = node_1.get_local_balance_from_channel(channels[0]);
    assert_eq!(node_0_balance, 10000000000);
    assert_eq!(node_1_balance, 0);
}

#[tokio::test]
async fn test_payment_with_insufficient_amount_without_payment_data() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB)),
            ((0, 1), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB)),
        ],
        2,
    )
    .await;
    let [mut node_0, node_1] = nodes.try_into().expect("2 nodes");
    let source_node = &mut node_0;
    let target_pubkey = node_1.pubkey;

    let preimage = gen_rand_sha256_hash();
    let payment_secret = gen_rand_sha256_hash();
    let ckb_invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(10000000000))
        .payment_preimage(preimage)
        .payee_pub_key(target_pubkey.into())
        .allow_mpp(false)
        .payment_secret(payment_secret)
        .build()
        .expect("build invoice success");

    node_1.insert_invoice(ckb_invoice.clone(), Some(preimage));

    let payment_hash = *ckb_invoice.payment_hash();
    let hash_algorithm = HashAlgorithm::CkbHash;

    let hops_infos = vec![
        PaymentHopData {
            amount: 9000000000,
            expiry: now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA,
            next_hop: Some(target_pubkey),
            hash_algorithm,
            ..Default::default()
        },
        PaymentHopData {
            amount: 9000000000,
            expiry: now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA,
            hash_algorithm,
            ..Default::default()
        },
    ];

    let packet = PeeledPaymentOnionPacket::create(
        source_node.get_private_key().clone(),
        hops_infos.clone(),
        Some(payment_hash.as_ref().to_vec()),
        SECP256K1,
    )
    .expect("create peeled packet");

    let add_tlc_result_1 = ractor::call!(source_node.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::ControlFiberChannel(
            ChannelCommandWithId {
                channel_id: channels[0],
                command: ChannelCommand::AddTlc(
                    AddTlcCommand {
                        upstream_tlc_key: None,
                        amount: 9000000000,
                        hash_algorithm,
                        payment_hash,
                        expiry: now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA,
                        onion_packet: packet.next.clone(),
                        shared_secret: packet.shared_secret,
                        is_trampoline_hop: false,
                        previous_tlc: None,
                        attempt_id: None,
                    },
                    rpc_reply,
                ),
            },
        ))
    })
    .expect("node alive")
    .expect("tlc");

    tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;

    // wait tlc 1 is removed
    while source_node
        .get_tlc(channels[0], TLCId::Offered(add_tlc_result_1.tlc_id))
        .is_some_and(|t| t.removed_reason.is_none())
    {
        tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
    }

    let tlc_result = source_node
        .get_tlc(channels[0], TLCId::Offered(add_tlc_result_1.tlc_id))
        .unwrap()
        .removed_reason;
    assert!(matches!(
        tlc_result,
        Some(RemoveTlcReason::RemoveTlcFail(..))
    ));

    let node_0_balance = source_node.get_local_balance_from_channel(channels[0]);
    let node_1_balance = node_1.get_local_balance_from_channel(channels[0]);
    assert_eq!(node_0_balance, 10000000000);
    assert_eq!(node_1_balance, 0);
}

#[tokio::test]
async fn test_send_two_node_send_each_other_multiple_time() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network(
        &[((0, 1), (MIN_RESERVED_CKB + 20000000000, MIN_RESERVED_CKB))],
        2,
    )
    .await;
    let [node_0, node_1] = nodes.try_into().expect("2 nodes");
    for _i in 0..3 {
        let res = node_0
            .send_payment_keysend(&node_1, 20000000000, false)
            .await;

        eprintln!("res: {:?}", res);
        assert!(res.is_ok());
        let payment_hash = res.unwrap().payment_hash;
        eprintln!("begin to wait for payment: {} success ...", payment_hash);
        node_0.wait_until_payment_finished(payment_hash).await;

        let payment_session = node_0.get_payment_session(payment_hash).unwrap();
        dbg!(&payment_session.status, &payment_session.attempts_count());

        tokio::time::sleep(Duration::from_secs(1)).await;

        let res = node_1
            .send_payment_keysend(&node_0, 20000000000, false)
            .await;

        eprintln!("res: {:?}", res);
        assert!(res.is_ok());
        let payment_hash = res.unwrap().payment_hash;
        eprintln!("begin to wait for payment: {} success ...", payment_hash);
        node_1.wait_until_payment_finished(payment_hash).await;

        let payment_session = node_1.get_payment_session(payment_hash).unwrap();
        dbg!(&payment_session.status, &payment_session.attempts_count());
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    let res = node_0
        .send_payment_keysend(&node_1, 20000000000, false)
        .await;

    eprintln!("res: {:?}", res);
    assert!(res.is_ok());
    let payment_hash = res.unwrap().payment_hash;
    eprintln!("begin to wait for payment: {} success ...", payment_hash);
    node_0.wait_until_payment_finished(payment_hash).await;

    let payment_session = node_0.get_payment_session(payment_hash).unwrap();
    dbg!(&payment_session.status, &payment_session.attempts_count());

    let node_0_balance = node_0.get_local_balance_from_channel(channels[0]);
    let node_1_balance = node_1.get_local_balance_from_channel(channels[0]);
    dbg!(node_0_balance, node_1_balance);
    assert_eq!(node_0_balance, 0);
    assert_eq!(node_1_balance, 20000000000);
}

#[tokio::test]
async fn test_network_with_hops_max_number_limit() {
    init_tracing();
    let _span = tracing::info_span!("node", node = "test").entered();
    let (nodes, _channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((2, 3), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((3, 4), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((4, 5), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((5, 6), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((6, 7), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((7, 8), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((8, 9), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((9, 10), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((10, 11), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((11, 12), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((12, 13), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((13, 14), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((14, 15), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        16,
    )
    .await;

    let thirteen_hop_base_limit = DEFAULT_TLC_EXPIRY_DELTA * 12 + DEFAULT_FINAL_TLC_EXPIRY_DELTA;
    let thirteen_hop_limit = thirteen_hop_base_limit + DEFAULT_TLC_EXPIRY_DELTA;

    let payment = nodes[0]
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(nodes[14].pubkey), // can not make a payment with 14 hops
            amount: Some(1000),
            keysend: Some(true),
            max_fee_rate: Some(1000),
            tlc_expiry_limit: Some(thirteen_hop_limit),
            ..Default::default()
        })
        .await;

    assert!(payment.is_err());

    eprintln!("now test begin to send payment ...");
    let payment = nodes[0]
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(nodes[13].pubkey),
            amount: Some(1000),
            keysend: Some(true),
            max_fee_rate: Some(1000),
            tlc_expiry_limit: Some(thirteen_hop_limit),
            ..Default::default()
        })
        .await
        .expect("send payment success");
    eprintln!("payment: {:?}", payment);
    nodes[0].wait_until_success(payment.payment_hash).await;

    let payment = nodes[0]
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(nodes[13].pubkey),
            amount: Some(1000),
            keysend: Some(true),
            max_fee_rate: Some(1000),
            tlc_expiry_limit: Some(15 * 24 * 60 * 60 * 1000), // 15 days
            ..Default::default()
        })
        .await;

    assert!(
        payment.is_err(),
        "we can not set a max tlc expiry limit larger than 14 days"
    );
}

#[cfg(not(target_arch = "wasm32"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_network_with_relay_remove_will_be_ok() {
    init_tracing();
    let _span = tracing::info_span!("node", node = "test").entered();
    let (mut nodes, channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((2, 3), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((3, 4), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((4, 5), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        6,
    )
    .await;

    eprintln!("now test begin to send payment ...");
    let payment = nodes[0]
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(nodes[5].pubkey),
            amount: Some(1000),
            keysend: Some(true),
            max_fee_rate: Some(1000),
            tlc_expiry_limit: Some(DEFAULT_TLC_EXPIRY_DELTA * 10 + DEFAULT_FINAL_TLC_EXPIRY_DELTA),
            ..Default::default()
        })
        .await
        .expect("send payment success");
    eprintln!("payment: {:?}", payment);

    loop {
        let channel_actor_state = nodes[1].get_channel_actor_state(channels[1]);
        if !channel_actor_state.tlc_state.offered_tlcs.tlcs.is_empty() {
            nodes[0].stop().await;
            break;
        }
        tokio::time::sleep(tokio::time::Duration::from_micros(500)).await;
    }

    loop {
        let channel_actor_state = nodes[1].get_channel_actor_state(channels[0]);
        if !channel_actor_state.retryable_tlc_operations.is_empty() {
            eprintln!(
                "channel_actor_state: {:?}",
                channel_actor_state.retryable_tlc_operations
            );
            break;
        } else {
            tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
            eprintln!("channel actor state: {:?}", channel_actor_state.state);
        }
    }

    nodes[0].start().await;
    nodes[0].wait_until_success(payment.payment_hash).await;
}

#[tokio::test]
async fn test_send_payment_with_invalid_amount() {
    init_tracing();
    let _span = tracing::info_span!("node", node = "test").entered();
    let (nodes, _channels) = create_n_nodes_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 0), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        3,
    )
    .await;
    let [node_0, node_1, node_2] = nodes.try_into().expect("3 nodes");

    let payment = node_0
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(node_1.pubkey),
            amount: Some(0),
            keysend: Some(true),
            allow_self_payment: true,
            dry_run: true,
            ..Default::default()
        })
        .await;

    debug!("payment: {:?}", payment);
    assert!(payment.is_err());
    let error = payment.unwrap_err();
    assert!(error.contains("amount must be greater than 0"));

    let router = node_0
        .build_router(BuildRouterCommand {
            amount: Some(0),
            hops_info: vec![HopRequire {
                pubkey: node_1.pubkey,
                channel_outpoint: None,
            }],
            udt_type_script: None,
            final_tlc_expiry_delta: None,
        })
        .await;

    eprintln!("result: {:?}", router);
    let error = router.unwrap_err();
    assert!(error.contains("amount must be greater than 0"));

    let payment = node_0.send_mpp_payment(&node_2, 0, Some(2)).await;

    debug!("payment: {:?}", payment);

    let error = payment.unwrap_err();
    assert!(error.contains("amount must be greater than 0"));
}

#[tokio::test]
async fn test_send_payment_direct_channel_error_from_node_stop() {
    init_tracing();

    let (nodes, _channels) = create_n_nodes_network(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB)),
            ((1, 2), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB)),
        ],
        3,
    )
    .await;
    let [node_0, mut node_1, node_2] = nodes.try_into().expect("3 nodes");

    node_1.stop().await;
    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
    let payment = node_0
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(node_2.pubkey),
            amount: Some(100),
            keysend: Some(true),
            ..Default::default()
        })
        .await;

    assert!(payment.unwrap_err().contains("Insufficient balance"));
}

#[cfg(not(target_arch = "wasm32"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_send_payment_with_same_invoice() {
    init_tracing();

    let (nodes, _channels) = create_n_nodes_network_with_params(
        &[
            (
                (0, 3),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: HUGE_CKB_AMOUNT,
                    node_b_funding_amount: HUGE_CKB_AMOUNT,
                    ..Default::default()
                },
            ),
            (
                (1, 3),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: HUGE_CKB_AMOUNT,
                    node_b_funding_amount: HUGE_CKB_AMOUNT,
                    ..Default::default()
                },
            ),
            (
                (2, 3),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: HUGE_CKB_AMOUNT,
                    node_b_funding_amount: HUGE_CKB_AMOUNT,
                    ..Default::default()
                },
            ),
            (
                (3, 4),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: HUGE_CKB_AMOUNT,
                    node_b_funding_amount: HUGE_CKB_AMOUNT,
                    ..Default::default()
                },
            ),
        ],
        5,
        Some(gen_rpc_config()),
    )
    .await;

    let invoice = nodes[4]
        .gen_invoice(NewInvoiceParams {
            amount: 100000,
            ..Default::default()
        })
        .await;

    let mut all_sents: HashMap<usize, Hash256> = Default::default();

    for i in 0..=2 {
        let res = nodes[i]
            .send_payment(SendPaymentCommand {
                invoice: Some(invoice.invoice_address.clone()),
                ..Default::default()
            })
            .await;
        let payment_hash = res.as_ref().expect("send payment ok").payment_hash;
        all_sents.insert(i, payment_hash);
    }

    let mut succeeded_count = 0;
    for (node, payment_hash) in all_sents {
        nodes[node].wait_until_final_status(payment_hash).await;
        let status = nodes[node]
            .get_payment_session(payment_hash)
            .expect("payment session exist")
            .status;
        if status == PaymentStatus::Success {
            succeeded_count += 1;
        }
    }
    assert_eq!(succeeded_count, 1);
}

#[cfg(not(target_arch = "wasm32"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_send_payment_two_with_same_invoice() {
    init_tracing();

    let (nodes, _channels) = create_n_nodes_network_with_params(
        &[
            (
                (0, 2),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: HUGE_CKB_AMOUNT,
                    node_b_funding_amount: HUGE_CKB_AMOUNT,
                    ..Default::default()
                },
            ),
            (
                (1, 2),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: HUGE_CKB_AMOUNT,
                    node_b_funding_amount: HUGE_CKB_AMOUNT,
                    ..Default::default()
                },
            ),
        ],
        3,
        Some(gen_rpc_config()),
    )
    .await;

    let invoice = nodes[2]
        .gen_invoice(NewInvoiceParams {
            amount: 100000,
            ..Default::default()
        })
        .await;

    let mut all_sents: HashMap<usize, Hash256> = Default::default();

    for i in 0..=1 {
        let res = nodes[i]
            .send_payment(SendPaymentCommand {
                invoice: Some(invoice.invoice_address.clone()),
                ..Default::default()
            })
            .await;
        let payment_hash = res.as_ref().expect("send payment ok").payment_hash;
        all_sents.insert(i, payment_hash);
    }

    let mut succeeded_count = 0;
    for (node, payment_hash) in all_sents {
        nodes[node].wait_until_final_status(payment_hash).await;
        let status = nodes[node]
            .get_payment_session(payment_hash)
            .expect("payment session exist")
            .status;
        if status == PaymentStatus::Success {
            succeeded_count += 1;
        }
    }
    assert_eq!(succeeded_count, 1);
}

#[cfg(not(target_arch = "wasm32"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_tlc_removed_while_waiting_for_forwarding_result() {
    init_tracing();
    let (nodes, _channels) = create_n_nodes_network_with_params(
        &[
            (
                (0, 1),
                ChannelParameters::new(MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB),
            ),
            (
                (1, 2),
                ChannelParameters::new(MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB),
            ),
        ],
        3,
        Some(gen_rpc_config()),
    )
    .await;

    let [node_0, node_1, node_2] = nodes.try_into().expect("3 nodes");

    // 1. Successful payment to ensure route and preimage on Node 1 (Router)
    let amount = 1000000;
    let preimage = gen_rand_sha256_hash();

    let invoice_params = NewInvoiceParams {
        amount,
        payment_preimage: Some(preimage.into()),
        description: Some("Description".to_string()),
        ..Default::default()
    };

    let invoice_result = node_2.gen_invoice(invoice_params).await;
    let invoice = invoice_result.invoice;
    let payment_hash: InternalHash256 = invoice.data.payment_hash.into();
    let invoice_address = invoice_result.invoice_address;

    let res = node_0
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(node_2.pubkey),
            amount: Some(amount),
            payment_hash: Some(payment_hash),
            invoice: Some(invoice_address.clone()),
            ..Default::default()
        })
        .await;
    assert!(res.is_ok());
    node_0.wait_until_success(payment_hash).await;

    // Node 1 should now have the preimage.
    // Intermediate nodes don't persist preimages by default in this implementation,
    // but the bug relies on the node having it (possibly from race or other source).
    // We manually insert it to simulate the condition.
    if node_1.store.get_preimage(&payment_hash).is_none() {
        node_1.store.insert_preimage(payment_hash, preimage);
    }
    assert!(node_1.store.get_preimage(&payment_hash).is_some());

    // 2. Send duplicate payment with SAME payment hash
    let res = node_0
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(node_2.pubkey),
            amount: Some(amount),
            payment_hash: Some(payment_hash),
            invoice: Some(invoice_address.clone()),
            ..Default::default()
        })
        .await;

    if res.is_ok() {
        node_0.wait_until_failed(payment_hash).await;
    }

    // 3. Verify Node 1 is alive by making a fresh payment
    let invoice_params2 = NewInvoiceParams {
        amount,
        description: Some("Fresh Payment".to_string()),
        ..Default::default()
    };
    let invoice_result2 = node_2.gen_invoice(invoice_params2).await;
    let invoice2 = invoice_result2.invoice;
    let payment_hash2: InternalHash256 = invoice2.data.payment_hash.into();
    let invoice_address2 = invoice_result2.invoice_address;

    let res2 = node_0
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(node_2.pubkey),
            amount: Some(amount),
            invoice: Some(invoice_address2),
            ..Default::default()
        })
        .await;
    assert!(res2.is_ok());
    node_0.wait_until_success(payment_hash2).await;
}

#[tokio::test]
async fn test_send_payment_max_fee_rate_limit() {
    let payment_data = SendPaymentData::new(
        SendPaymentCommand {
            target_pubkey: Some(gen_rand_fiber_public_key()),
            amount: Some(1000),
            keysend: Some(true),
            ..Default::default()
        },
        Currency::Fibd,
    )
    .expect("payment data ok");

    assert_eq!(payment_data.max_fee_amount, Some(5));

    let payment_data = SendPaymentData::new(
        SendPaymentCommand {
            target_pubkey: Some(gen_rand_fiber_public_key()),
            amount: Some(1000),
            keysend: Some(true),
            max_fee_rate: Some(10),
            max_fee_amount: Some(6),
            ..Default::default()
        },
        Currency::Fibd,
    )
    .expect("payment data ok");

    assert_eq!(payment_data.max_fee_amount, Some(6));

    let payment_data = SendPaymentData::new(
        SendPaymentCommand {
            target_pubkey: Some(gen_rand_fiber_public_key()),
            amount: Some(1000),
            keysend: Some(true),
            max_fee_rate: Some(10),
            max_fee_amount: Some(20),
            ..Default::default()
        },
        Currency::Fibd,
    )
    .expect("payment data ok");

    assert_eq!(payment_data.max_fee_amount, Some(10));
}

#[test]
fn test_send_payment_uses_invoice_trampoline_route_hint() {
    let (payee_private_key, payee) = gen_rand_secp256k1_keypair_tuple();
    let trampoline = gen_rand_fiber_public_key();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1_000))
        .payment_preimage(gen_rand_sha256_hash())
        .payee_pub_key(payee)
        .trampoline_route_hint(trampoline.into())
        .build_with_sign(|message| SECP256K1.sign_ecdsa_recoverable(message, &payee_private_key))
        .expect("build invoice with trampoline route hint");

    let payment = SendPaymentData::new(
        SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            ..Default::default()
        },
        Currency::Fibd,
    )
    .expect("build trampoline payment from invoice hint");
    assert_eq!(payment.trampoline_hops, Some(vec![trampoline]));

    let explicit_trampoline = gen_rand_fiber_public_key();
    let payment = SendPaymentData::new(
        SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            trampoline_hops: Some(vec![explicit_trampoline]),
            ..Default::default()
        },
        Currency::Fibd,
    )
    .expect("explicit trampoline hop overrides invoice hint");
    assert_eq!(payment.trampoline_hops, Some(vec![explicit_trampoline]));
}

#[test]
fn test_invoice_hint_is_resolved_before_payment_validation() {
    let (payee_private_key, payee) = gen_rand_secp256k1_keypair_tuple();
    let payee_lsp = gen_rand_fiber_public_key();
    let payer_lsp = gen_rand_fiber_public_key();
    let tenant = gen_rand_fiber_public_key();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1_000))
        .payment_preimage(gen_rand_sha256_hash())
        .payee_pub_key(payee)
        .trampoline_route_hint(payee_lsp.into())
        .build_with_sign(|message| SECP256K1.sign_ecdsa_recoverable(message, &payee_private_key))
        .expect("build invoice with trampoline route hint")
        .to_string();
    let command = || SendPaymentCommand {
        invoice: Some(invoice.clone()),
        ..Default::default()
    };

    let same_node = command()
        .build_send_payment_data_for_payer(Currency::Fibd, payee_lsp, None)
        .expect("public LSP can pay its tenant directly");
    assert_eq!(same_node.trampoline_hops, None);

    let cross_lsp = command()
        .build_send_payment_data_for_payer(Currency::Fibd, tenant, Some(payer_lsp))
        .expect("tenant first reaches its own LSP");
    assert_eq!(cross_lsp.trampoline_hops, Some(vec![payer_lsp, payee_lsp]));

    let same_lsp = command()
        .build_send_payment_data_for_payer(Currency::Fibd, tenant, Some(payee_lsp))
        .expect("tenant reaches payee through their shared LSP");
    assert_eq!(same_lsp.trampoline_hops, Some(vec![payee_lsp]));

    let explicit = SendPaymentCommand {
        trampoline_hops: Some(vec![payer_lsp]),
        ..command()
    }
    .build_send_payment_data_for_payer(Currency::Fibd, tenant, Some(payee_lsp))
    .expect("explicit hops override invoice hint");
    assert_eq!(explicit.trampoline_hops, Some(vec![payer_lsp]));
}

fn malicious_invoice_that_used_to_panic_parser() -> String {
    let mut data = vec![u5::try_from_u8(0).expect("valid unsigned invoice marker")];
    data.extend(std::iter::repeat_n(
        u5::try_from_u8(31).expect("valid u5"),
        SIGNATURE_U5_SIZE,
    ));
    encode("fibb", data, Variant::Bech32m).expect("valid bech32m invoice wrapper")
}

#[test]
fn test_send_payment_malicious_invoice_does_not_crash_node_entrypoint() {
    let command = SendPaymentCommand {
        target_pubkey: Some(gen_rand_fiber_public_key()),
        amount: Some(1000),
        payment_hash: Some(gen_rand_sha256_hash()),
        invoice: Some(malicious_invoice_that_used_to_panic_parser()),
        ..Default::default()
    };

    // NetworkActor handles SendPayment by calling this builder first. Before
    // invoice parser errors were propagated, this malformed invoice payload
    // could panic there and take down the actor.
    let result = panic::catch_unwind(panic::AssertUnwindSafe(move || {
        command.build_send_payment_data(Currency::Fibd)
    }));
    let err = result
        .expect("malicious invoice must be rejected without panicking")
        .expect_err("malicious invoice must not build a payment request");

    match err {
        crate::Error::InvalidParameter(message) => {
            assert!(
                message.contains("invoice is invalid"),
                "unexpected validation error: {message}"
            );
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn test_send_payment_dry_run_with_too_large_hop_hint_expiry_delta() {
    init_tracing();
    let (nodes, _channels) = create_n_nodes_network(
        &[((0, 1), (MIN_RESERVED_CKB + 40000000000, MIN_RESERVED_CKB))],
        3,
    )
    .await;
    let [node1, mut node2, mut node3] = nodes.try_into().expect("3 nodes");

    let (_new_channel_id, funding_tx_hash) = establish_channel_between_nodes(
        &mut node2,
        &mut node3,
        ChannelParameters {
            public: false,
            node_a_funding_amount: MIN_RESERVED_CKB + 20000000000,
            node_b_funding_amount: MIN_RESERVED_CKB,
            ..Default::default()
        },
    )
    .await;
    let funding_tx = node2
        .get_transaction_view_from_hash(funding_tx_hash)
        .await
        .expect("get funding tx");
    let outpoint = funding_tx.output_pts_iter().next().unwrap();

    let res = node1
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(node3.pubkey),
            amount: Some(10000000000),
            keysend: Some(true),
            dry_run: true,
            hop_hints: Some(vec![HopHint {
                pubkey: node2.pubkey,
                channel_outpoint: outpoint,
                fee_rate: DEFAULT_TLC_FEE_PROPORTIONAL_MILLIONTHS as u64,
                tlc_expiry_delta: u64::MAX,
            }]),
            ..Default::default()
        })
        .await;

    assert!(res.is_err(), "Expect send payment failed: {:?}", res);
    assert_eq!(node1.get_inflight_payment_count().await, 0);
}

#[cfg(not(target_arch = "wasm32"))]
#[tokio::test]
async fn test_local_remove_notification_reuses_retry_policy_without_double_failure() {
    let mut node = NetworkNode::new().await;
    let payment_hash = gen_rand_sha256_hash();
    let source = node.get_public_key();
    let target = gen_rand_fiber_public_key();
    let funding_hash = gen_rand_sha256_hash();
    let channel_outpoint = OutPoint::new(funding_hash.into(), 0);
    let mut session = PaymentSession {
        request: SendPaymentDataBuilder::new(target, 1000, payment_hash)
            .max_fee_amount(Some(100))
            .build()
            .unwrap(),
        status: PaymentStatus::Inflight,
        last_error: None,
        last_error_code: None,
        try_limit: 3,
        created_at: 0,
        last_updated_at: 0,
        cached_attempts: vec![],
    };
    let mut attempt = session.new_attempt(
        1,
        source,
        target,
        vec![
            PaymentHopData {
                amount: 1000,
                next_hop: Some(target),
                funding_tx_hash: funding_hash,
                ..Default::default()
            },
            PaymentHopData {
                amount: 1000,
                ..Default::default()
            },
        ],
    );
    attempt.set_inflight_status();
    session.append_attempt(attempt.clone());
    node.store.insert_payment_session(session);
    node.store.insert_attempt(attempt);
    let actor = PaymentActor::new(
        node.store.clone(),
        node.network_graph.clone(),
        crate::fiber::FiberActorRef::from_network(&node.network_actor),
    );
    let mut state = PaymentActorState::new(PaymentActorArguments {
        session_key: payment_hash.into(),
        init_command: PaymentActorMessage::CheckPaymentStatus,
    });
    let completion = PaymentTlcRemoveContext {
        channel_id: gen_rand_sha256_hash(),
        tlc_id: TLCId::Offered(0),
        channel_outpoint: channel_outpoint.clone(),
        tried_times: 1,
    };
    let local_error = TlcErr::new_channel_fail(
        TlcErrorCode::PermanentChannelFailure,
        source,
        channel_outpoint,
        None,
    );
    let reason = RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(local_error.clone(), &[0; 32]));
    assert!(
        actor
            .handle_remove_tlc_event(
                &mut state,
                Some(1),
                reason.clone(),
                Some(&local_error),
                Some(&completion)
            )
            .await
            .unwrap(),
        "normal failure policy should permit a retry"
    );
    let retry = node.store.get_attempt(payment_hash, 1).unwrap();
    assert_eq!(retry.status, AttemptStatus::Retrying);
    assert_eq!(retry.tried_times, 2);
    // Replaying the same notification acknowledges the persisted outcome without
    // applying another failure or requesting another retry.
    assert!(!actor
        .handle_remove_tlc_event(
            &mut state,
            Some(1),
            reason.clone(),
            Some(&local_error),
            Some(&completion)
        )
        .await
        .unwrap());
    let replayed = node.store.get_attempt(payment_hash, 1).unwrap();
    assert_eq!(replayed.tried_times, 2);
    assert_eq!(replayed.last_updated_at, retry.last_updated_at);
    // Fresh actor state must request recovery of the persisted retry exactly once.
    // This checks the handler result, not timer execution or a full node restart.
    let mut recovered_state = PaymentActorState::new(PaymentActorArguments {
        session_key: payment_hash.into(),
        init_command: PaymentActorMessage::CheckPaymentStatus,
    });
    assert!(actor
        .handle_remove_tlc_event(
            &mut recovered_state,
            Some(1),
            reason.clone(),
            Some(&local_error),
            Some(&completion)
        )
        .await
        .unwrap());
    assert!(!actor
        .handle_remove_tlc_event(
            &mut recovered_state,
            Some(1),
            reason.clone(),
            Some(&local_error),
            Some(&completion)
        )
        .await
        .unwrap());
    // Even a retry using the same first-hop channel is a different execution.
    let mut replacement = replayed;
    replacement.set_inflight_status();
    node.store.insert_attempt(replacement);
    assert!(!actor
        .handle_remove_tlc_event(
            &mut state,
            Some(1),
            reason,
            Some(&local_error),
            Some(&completion)
        )
        .await
        .unwrap());
    assert_eq!(
        node.store.get_attempt(payment_hash, 1).unwrap().status,
        AttemptStatus::Inflight
    );
    node.stop().await;
}

/// Records the ERROR events emitted on this thread while it is alive.
struct ErrorEvents {
    messages: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    _guard: tracing::dispatcher::DefaultGuard,
    _second: tracing::Dispatch,
}

impl ErrorEvents {
    fn capture() -> Self {
        use tracing_subscriber::layer::SubscriberExt;

        struct Recorder(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

        struct Message(String);

        impl tracing::field::Visit for Message {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                }
            }
        }

        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Recorder {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _ctx: tracing_subscriber::layer::Context<'_, S>,
            ) {
                if *event.metadata().level() == tracing::Level::ERROR {
                    let mut message = Message(String::new());
                    event.record(&mut message);
                    self.0.lock().unwrap().push(message.0);
                }
            }
        }

        let messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorder =
            tracing::Dispatch::new(tracing_subscriber::registry().with(Recorder(messages.clone())));
        // tracing caches a callsite's interest when the callsite is first hit. While only one
        // dispatcher is alive, it asks only the default of the thread that hits it, which can be
        // another test's thread with no subscriber. A second live dispatcher makes it ask all.
        let second = tracing::Dispatch::new(tracing_subscriber::registry());
        Self {
            messages,
            _guard: tracing::dispatcher::set_default(&recorder),
            _second: second,
        }
    }

    fn messages(&self) -> Vec<String> {
        self.messages.lock().unwrap().clone()
    }
}

// A dry run stores no payment session, so it must not end with "Can't find payment session".
#[tokio::test]
async fn test_send_payment_dry_run_logs_no_error() {
    init_tracing();

    let (nodes, _channels) = create_n_nodes_network(
        &[((0, 1), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB))],
        2,
    )
    .await;
    let [node_0, node_1] = nodes.try_into().expect("2 nodes");

    // The test runtime is single threaded, so the payment actor logs on this thread.
    let errors = ErrorEvents::capture();
    for _ in 0..3 {
        let res = node_0
            .send_payment_keysend(&node_1, 10000000000, true)
            .await;
        assert!(res.is_ok(), "dry run failed: {res:?}");
        let payment_hash = res.unwrap().payment_hash;
        assert!(node_0.get_payment_session(payment_hash).is_none());

        // The payment actor of a dry run still stops by itself.
        let mut inflight = node_0.get_inflight_payment_count().await;
        for _ in 0..50 {
            if inflight == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            inflight = node_0.get_inflight_payment_count().await;
        }
        assert_eq!(inflight, 0, "the dry run payment actor did not stop");
    }
    assert_eq!(errors.messages(), Vec::<String>::new());
}

// Only dry runs are skipped: a payment actor that finds no session for a real payment
// still logs "Can't find payment session".
#[tokio::test]
async fn test_missing_payment_session_is_still_logged() {
    struct Mailbox;

    #[async_trait::async_trait]
    impl ractor::Actor for Mailbox {
        type Msg = PaymentActorMessage;
        type State = ();
        type Arguments = ();

        async fn pre_start(
            &self,
            _: ractor::ActorRef<Self::Msg>,
            _: (),
        ) -> Result<(), ractor::ActorProcessingErr> {
            Ok(())
        }

        async fn handle(
            &self,
            _: ractor::ActorRef<Self::Msg>,
            _: Self::Msg,
            _: &mut (),
        ) -> Result<(), ractor::ActorProcessingErr> {
            Ok(())
        }
    }

    init_tracing();

    let (nodes, _channels) = create_n_nodes_network(
        &[((0, 1), (MIN_RESERVED_CKB + 10000000000, MIN_RESERVED_CKB))],
        2,
    )
    .await;
    let node = &nodes[0];
    let actor = PaymentActor::new(
        node.store.clone(),
        node.network_graph.clone(),
        crate::fiber::FiberActorRef::from_network(&node.network_actor),
    );
    let payment_hash = gen_rand_sha256_hash();
    let mut state = PaymentActorState::new(PaymentActorArguments {
        session_key: payment_hash.into(),
        init_command: PaymentActorMessage::RetrySendPayment(None),
    });
    let (mailbox, task) = ractor::Actor::spawn(None, Mailbox, ())
        .await
        .expect("spawn mailbox");

    let errors = ErrorEvents::capture();
    actor
        .handle_command(
            mailbox,
            &mut state,
            PaymentActorMessage::RetrySendPayment(None),
        )
        .await
        .expect("handle retry");
    assert_eq!(
        errors.messages(),
        vec!["Can't find payment session".to_string()]
    );
    // check_payment_final stops the actor it was given.
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("the actor stops")
        .expect("the actor ends cleanly");
}

// A trampoline payment whose upstream channel was force-closed: the incoming TLC is settled on
// chain, so startup recovery keeps the preimage and sends no removal to the closed channel.
#[tokio::test]
async fn test_startup_skips_closed_upstream_channel_on_success() {
    assert_startup_skips_closed_upstream_channel(true).await;
}

#[tokio::test]
async fn test_startup_skips_closed_upstream_channel_on_failure() {
    assert_startup_skips_closed_upstream_channel(false).await;
}

async fn assert_startup_skips_closed_upstream_channel(success: bool) {
    init_tracing();
    let (upstream, mut relay, channel) =
        create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    let preimage = gen_rand_sha256_hash();
    let invoice = relay.build_basic_invoice(1000, preimage);
    let hash = *invoice.payment_hash();
    relay.insert_invoice(invoice.clone(), None);
    upstream
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
    wait_until_timeout(5000, || {
        relay
            .get_channel_actor_state(channel)
            .tlc_state
            .received_tlcs
            .tlcs
            .iter()
            .any(|tlc| {
                tlc.payment_hash == hash
                    && tlc.inbound_status() == fiber_types::InboundTlcStatus::Committed
            })
    })
    .await;
    relay.stop().await;
    let mut state = relay.get_channel_actor_state(channel);
    let tlc = state
        .tlc_state
        .received_tlcs
        .tlcs
        .iter()
        .find(|tlc| tlc.payment_hash == hash)
        .unwrap()
        .clone();
    // The upstream channel was force-closed while the downstream payment was in flight.
    state.state = ChannelState::Closed(
        CloseFlags::UNCOOPERATIVE_LOCAL | CloseFlags::WAITING_ONCHAIN_SETTLEMENT,
    );
    relay.store.insert_channel_actor_state(state);

    // The downstream payment then ended, before its result reached the upstream TLC.
    let target = gen_rand_fiber_public_key();
    let request = SendPaymentDataBuilder::new(target, 1000, hash)
        .max_fee_amount(Some(1000))
        .trampoline_context(Some(TrampolineContext {
            previous_tlcs: vec![PrevTlcInfo::new_with_shared_secret(
                channel,
                tlc.id(),
                0,
                tlc.shared_secret,
            )],
            hash_algorithm: tlc.hash_algorithm,
            ..Default::default()
        }))
        .build()
        .unwrap();
    let mut session = fiber_types::PaymentSession::new_session(&relay.store, request, 1);
    if success {
        let mut attempt = session.new_attempt(
            1,
            relay.pubkey,
            target,
            vec![PaymentHopData {
                amount: 1000,
                ..Default::default()
            }],
        );
        attempt.set_success_status();
        attempt.preimage = Some(preimage);
        relay.store.insert_attempt(attempt);
        session.set_success_status();
    } else {
        session.set_failed_status("downstream route failed");
    }
    relay.store.insert_payment_session(session);
    relay.store.clear_attempts_channel_index(hash);

    // The test runtime is single threaded, so the node logs on this thread.
    let errors = ErrorEvents::capture();
    relay.start().await;
    if success {
        // The preimage is kept for the on-chain settlement of the incoming TLC.
        wait_until_timeout(5000, || {
            crate::invoice::PreimageStore::get_preimage(&relay.store, &hash) == Some(preimage)
        })
        .await;
    }
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let removals: Vec<String> = errors
        .messages()
        .into_iter()
        .filter(|message| message.contains("removing tlc") || message.contains("upstream channel"))
        .collect();
    assert_eq!(removals, Vec::<String>::new());
}

#[tokio::test]
async fn test_direct_channel_supports_max_tlc_number_in_flight_hold_payments() {
    init_tracing();
    let max_in_flight = crate::fiber::channel::MAX_TLC_NUMBER_IN_FLIGHT as usize;
    let (buyer, hub, channel_id) =
        create_nodes_with_established_channel(100_000_000_000, 10_000_000_000, true).await;

    let mut payment_hashes = Vec::with_capacity(max_in_flight);
    for i in 0..max_in_flight {
        let preimage = gen_rand_sha256_hash();
        let invoice = hub.build_basic_invoice(100_000_000, preimage);
        let payment_hash = *invoice.payment_hash();
        hub.insert_invoice(invoice.clone(), None);
        let res = buyer
            .send_payment(SendPaymentCommand {
                invoice: Some(invoice.to_string()),
                ..Default::default()
            })
            .await
            .unwrap_or_else(|err| {
                panic!(
                    "hold payment #{} (of {}) should find route and start, got: {}",
                    i + 1,
                    max_in_flight,
                    err
                )
            });
        assert_eq!(res.payment_hash, payment_hash);
        payment_hashes.push(payment_hash);
    }

    wait_until_timeout(60_000, || {
        let state = hub.get_channel_actor_state(channel_id);
        let committed_count = state
            .tlc_state
            .received_tlcs
            .tlcs
            .iter()
            .filter(|tlc| tlc.inbound_status() == fiber_types::InboundTlcStatus::Committed)
            .count();
        committed_count == max_in_flight
    })
    .await;

    for payment_hash in payment_hashes {
        assert_eq!(
            buyer.get_payment_status(payment_hash).await,
            PaymentStatus::Inflight
        );
    }
}

pub(super) async fn create_two_slot_direct_channel() -> (NetworkNode, NetworkNode, Hash256) {
    let [mut payer, mut payee] = NetworkNode::new_n_interconnected_nodes().await;
    let (channel_id, _) = establish_channel_between_nodes(
        &mut payer,
        &mut payee,
        ChannelParameters {
            public: true,
            node_a_funding_amount: 100_000_000_000,
            node_b_funding_amount: 10_000_000_000,
            b_max_tlc_number_in_flight: Some(2),
            ..Default::default()
        },
    )
    .await;
    (payer, payee, channel_id)
}

pub(super) async fn fill_two_tlc_slots_with_hold_payments(
    payer: &NetworkNode,
    payee: &NetworkNode,
    channel_id: Hash256,
) -> Vec<(Hash256, Hash256)> {
    let mut held = Vec::new();
    for _ in 0..2 {
        let preimage = gen_rand_sha256_hash();
        let invoice = payee.build_basic_invoice(100_000_000, preimage);
        let hash = *invoice.payment_hash();
        payee.insert_invoice(invoice.clone(), None);
        payer
            .send_payment(SendPaymentCommand {
                invoice: Some(invoice.to_string()),
                ..Default::default()
            })
            .await
            .expect("hold payment should start");
        held.push((hash, preimage));
    }

    wait_until_timeout(10_000, || {
        payee
            .get_channel_actor_state(channel_id)
            .tlc_state
            .received_tlcs
            .tlcs
            .iter()
            .filter(|tlc| tlc.inbound_status() == fiber_types::InboundTlcStatus::Committed)
            .count()
            == 2
    })
    .await;
    held
}

async fn assert_slot_failover(
    payer: &NetworkNode,
    payee: &NetworkNode,
    full: Hash256,
    backup: Hash256,
) {
    let payment = payer
        .send_payment_keysend(payee, 200_000_000, false)
        .await
        .unwrap();
    payer.expect_router_used_channel(&payment, full).await;
    let hash = payment.payment_hash;
    payer.wait_until_payment_finished(hash).await;
    payer.expect_payment_used_channel(hash, backup).await;
    assert_eq!(payer.get_payment_session(hash).unwrap().retry_times(), 2);
}

#[tokio::test]
async fn test_full_tlc_slot_retries_around_direct_channel() {
    let funding = ChannelParameters::new(100_000_000_000, MIN_RESERVED_CKB);
    let full = ChannelParameters {
        b_max_tlc_number_in_flight: Some(2),
        ..funding.clone()
    };
    let (nodes, channels) = create_n_nodes_network_with_params(
        &[((0, 2), full), ((0, 1), funding.clone()), ((1, 2), funding)],
        3,
        None,
    )
    .await;
    let [payer, _relay, payee] = nodes.try_into().expect("three nodes");
    fill_two_tlc_slots_with_hold_payments(&payer, &payee, channels[0]).await;
    assert_slot_failover(&payer, &payee, channels[0], channels[1]).await;
}

#[tokio::test]
async fn test_full_tlc_slot_retries_parallel_channel_at_relay() {
    let funding = ChannelParameters::new(100_000_000_000, MIN_RESERVED_CKB);
    let full = ChannelParameters {
        b_max_tlc_number_in_flight: Some(2),
        a_tlc_fee_proportional_millionths: Some(0),
        ..funding.clone()
    };
    // Only the cheap channel accepts the 1 CKB holds. Both can carry 2 CKB.
    let backup = ChannelParameters {
        a_tlc_min_value: Some(200_000_000),
        ..funding.clone()
    };
    let (nodes, channels) = create_n_nodes_network_with_params(
        &[((0, 1), funding), ((1, 2), full), ((1, 2), backup)],
        3,
        None,
    )
    .await;
    let [payer, relay, payee] = nodes.try_into().expect("three nodes");
    fill_two_tlc_slots_with_hold_payments(&relay, &payee, channels[1]).await;

    assert_slot_failover(&payer, &payee, channels[1], channels[2]).await;
}

#[tokio::test]
async fn test_full_tlc_slot_retries_independent_path() {
    let funding = ChannelParameters::new(100_000_000_000, MIN_RESERVED_CKB);
    let full = ChannelParameters {
        b_max_tlc_number_in_flight: Some(2),
        a_tlc_fee_proportional_millionths: Some(0),
        ..funding.clone()
    };
    let (nodes, channels) = create_n_nodes_network_with_params(
        &[
            ((0, 1), funding.clone()),
            ((1, 2), full),
            ((0, 3), funding.clone()),
            ((3, 2), funding),
        ],
        4,
        None,
    )
    .await;
    let [payer, relay, payee, _backup] = nodes.try_into().expect("four nodes");
    fill_two_tlc_slots_with_hold_payments(&relay, &payee, channels[1]).await;
    assert_slot_failover(&payer, &payee, channels[1], channels[3]).await;
}

#[tokio::test]
async fn test_direct_tlc_slot_exhaustion_does_not_poison_amount_history() {
    init_tracing();
    let (payer, payee, channel_id) = create_two_slot_direct_channel().await;
    let held = fill_two_tlc_slots_with_hold_payments(&payer, &payee, channel_id).await;

    // A full TLC slot is temporary; it says nothing about the channel's balance.
    let blocked_preimage = gen_rand_sha256_hash();
    let blocked_invoice = payee.build_basic_invoice(100_000_000, blocked_preimage);
    let blocked_hash = *blocked_invoice.payment_hash();
    payee.insert_invoice(blocked_invoice.clone(), Some(blocked_preimage));
    payer
        .send_payment(SendPaymentCommand {
            invoice: Some(blocked_invoice.to_string()),
            ..Default::default()
        })
        .await
        .expect("full-slot payment should start before the channel refuses it");
    payer.wait_until_failed(blocked_hash).await;
    let result = payer.get_payment_result(blocked_hash).await;
    assert_eq!(result.failed_error.as_deref(), Some("TlcNumberExceedLimit"));
    let blocked_session = payer
        .get_payment_session(blocked_hash)
        .expect("full-slot payment session exists");
    assert_eq!(
        blocked_session.last_error_code,
        Some(TlcErrorCode::TlcNumberExceedLimit)
    );
    assert_eq!(blocked_session.attempts_count(), 1);
    assert_eq!(blocked_session.retry_times(), 1);

    // Free one slot, then send more than the amount that was just refused.
    let (held_hash, held_preimage) = held[0];
    payee
        .settle_invoice(&held_hash, held_preimage)
        .await
        .expect("settle first held payment");
    payer.wait_until_payment_finished(held_hash).await;

    let next_preimage = gen_rand_sha256_hash();
    let next_invoice = payee.build_basic_invoice(200_000_000, next_preimage);
    let next_hash = *next_invoice.payment_hash();
    payee.insert_invoice(next_invoice.clone(), Some(next_preimage));
    payer
        .send_payment(SendPaymentCommand {
            invoice: Some(next_invoice.to_string()),
            ..Default::default()
        })
        .await
        .expect("a free slot should permit a larger payment on the same channel");
    payer.wait_until_success(next_hash).await;
}

#[tokio::test]
async fn test_mpp_invoice_on_full_channel_does_not_retry_same_tlc_slot() {
    init_tracing();
    let (payer, payee, channel_id) = create_two_slot_direct_channel().await;
    let _held = fill_two_tlc_slots_with_hold_payments(&payer, &payee, channel_id).await;

    let preimage = gen_rand_sha256_hash();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(200_000_000))
        .payment_preimage(preimage)
        .payee_pub_key(payee.pubkey.into())
        .allow_mpp(true)
        .payment_secret(gen_rand_sha256_hash())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &payee.private_key.0))
        .expect("build MPP invoice");
    let hash = *invoice.payment_hash();
    payee.insert_invoice(invoice.clone(), Some(preimage));
    payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_parts: Some(3),
            ..Default::default()
        })
        .await
        .expect("MPP-enabled payment should start before slot refusal");
    payer.wait_until_failed(hash).await;

    let session = payer
        .get_payment_session(hash)
        .expect("MPP-enabled payment session exists");
    assert!(session.request.allow_mpp());
    assert_eq!(session.request.max_parts(), 3);
    assert_eq!(
        session.last_error_code,
        Some(TlcErrorCode::TlcNumberExceedLimit)
    );
    assert_eq!(session.attempts_count(), 1);
    assert_eq!(session.retry_times(), 1);
}

#[tokio::test]
async fn test_forwarded_tlc_slot_exhaustion_does_not_poison_amount_history() {
    init_tracing();
    let (nodes, channels) = create_n_nodes_network_with_params(
        &[
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: 100_000_000_000,
                    node_b_funding_amount: 10_000_000_000,
                    ..Default::default()
                },
            ),
            (
                (1, 2),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: 100_000_000_000,
                    node_b_funding_amount: 10_000_000_000,
                    b_max_tlc_number_in_flight: Some(2),
                    ..Default::default()
                },
            ),
        ],
        3,
        None,
    )
    .await;
    let [payer, _relay, payee] = nodes.try_into().expect("3 nodes");

    let held = fill_two_tlc_slots_with_hold_payments(&payer, &payee, channels[1]).await;

    // The refusal is at B -> C, not at the payer's own first channel.
    let blocked_preimage = gen_rand_sha256_hash();
    let blocked_invoice = payee.build_basic_invoice(100_000_000, blocked_preimage);
    let blocked_hash = *blocked_invoice.payment_hash();
    payee.insert_invoice(blocked_invoice.clone(), Some(blocked_preimage));
    payer
        .send_payment(SendPaymentCommand {
            invoice: Some(blocked_invoice.to_string()),
            ..Default::default()
        })
        .await
        .expect("forwarded full-slot payment should start");
    payer.wait_until_failed(blocked_hash).await;
    let result = payer.get_payment_result(blocked_hash).await;
    assert_eq!(result.failed_error.as_deref(), Some("TlcNumberExceedLimit"));
    let blocked_session = payer
        .get_payment_session(blocked_hash)
        .expect("forwarded full-slot payment session exists");
    assert_eq!(
        blocked_session.last_error_code,
        Some(TlcErrorCode::TlcNumberExceedLimit)
    );
    assert_eq!(blocked_session.attempts_count(), 1);
    assert_eq!(blocked_session.retry_times(), 1);

    // Do not restart A: its live routing history must not retain a false liquidity failure.
    let (held_hash, held_preimage) = held[0];
    payee
        .settle_invoice(&held_hash, held_preimage)
        .await
        .expect("settle first forwarded hold payment");
    payer.wait_until_payment_finished(held_hash).await;

    let next_preimage = gen_rand_sha256_hash();
    let next_invoice = payee.build_basic_invoice(200_000_000, next_preimage);
    let next_hash = *next_invoice.payment_hash();
    payee.insert_invoice(next_invoice.clone(), Some(next_preimage));
    payer
        .send_payment(SendPaymentCommand {
            invoice: Some(next_invoice.to_string()),
            ..Default::default()
        })
        .await
        .expect("a free downstream slot should permit a larger forwarded payment");
    payer.wait_until_success(next_hash).await;
}

#[tokio::test]
async fn test_direct_channel_final_incorrect_amount_does_not_block_next_payment() {
    init_tracing();
    let (node_a, node_b, _channel_id) =
        create_nodes_with_established_channel(34_300_000_000, 10_000_000_000, true).await;

    // 1. B creates a 1 CKB invoice, and A pays B directly with a wrong amount (0.5 CKB).
    let preimage_1 = gen_rand_sha256_hash();
    let invoice_1 = node_b.build_basic_invoice(100_000_000, preimage_1);
    let payment_hash_1 = *invoice_1.payment_hash();
    node_b.insert_invoice(invoice_1, Some(preimage_1));

    let first_res = node_a
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(node_b.pubkey),
            amount: Some(50_000_000),
            payment_hash: Some(payment_hash_1),
            ..Default::default()
        })
        .await
        .expect("send wrong-amount direct payment");
    assert_eq!(first_res.payment_hash, payment_hash_1);
    node_a.wait_until_failed(payment_hash_1).await;

    let failed_res = node_a.get_payment_result(payment_hash_1).await;
    assert_eq!(failed_res.status, PaymentStatus::Failed);
    assert!(
        failed_res
            .failed_error
            .as_deref()
            .is_some_and(|e| e.contains("FinalIncorrectTlcAmount")),
        "expected FinalIncorrectTlcAmount, got {:?}",
        failed_res.failed_error
    );

    // 2. B creates a new 0.1 CKB invoice; A's dry_run and subsequent payment must succeed
    //    immediately over the same direct channel without disconnecting.
    let preimage_2 = gen_rand_sha256_hash();
    let invoice_2 = node_b.build_basic_invoice(10_000_000, preimage_2);
    let payment_hash_2 = *invoice_2.payment_hash();
    node_b.insert_invoice(invoice_2.clone(), Some(preimage_2));

    let dry_run = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice_2.to_string()),
            dry_run: true,
            ..Default::default()
        })
        .await
        .expect("dry_run after direct final-hop refusal should still find a route");
    assert_eq!(dry_run.payment_hash, payment_hash_2);

    let second_res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice_2.to_string()),
            ..Default::default()
        })
        .await
        .expect("second direct payment should start");
    assert_eq!(second_res.payment_hash, payment_hash_2);
    node_a.wait_until_success(payment_hash_2).await;
}

#[tokio::test]
async fn test_direct_channel_final_incorrect_expiry_does_not_block_next_payment() {
    init_tracing();
    let (node_a, node_b, _channel_id) =
        create_nodes_with_established_channel(34_300_000_000, 10_000_000_000, true).await;

    // 1. B creates a 1 CKB invoice requiring a 14-day final_expiry_delta; A pays directly
    //    without the invoice string using a 48-hour tlc_expiry_limit.
    let preimage_1 = gen_rand_sha256_hash();
    let invoice_1 = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(100_000_000))
        .payment_preimage(preimage_1)
        .hash_algorithm(HashAlgorithm::CkbHash)
        .payee_pub_key(node_b.pubkey.into())
        .final_expiry_delta(14 * 24 * 60 * 60 * 1000)
        .build()
        .expect("build invoice with 14-day final_expiry_delta");
    let payment_hash_1 = *invoice_1.payment_hash();
    node_b.insert_invoice(invoice_1, Some(preimage_1));

    let first_res = node_a
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(node_b.pubkey),
            amount: Some(100_000_000),
            payment_hash: Some(payment_hash_1),
            tlc_expiry_limit: Some(48 * 60 * 60 * 1000),
            ..Default::default()
        })
        .await
        .expect("send short-expiry direct payment");
    assert_eq!(first_res.payment_hash, payment_hash_1);
    node_a.wait_until_failed(payment_hash_1).await;

    let failed_res = node_a.get_payment_result(payment_hash_1).await;
    assert_eq!(failed_res.status, PaymentStatus::Failed);
    assert!(
        failed_res
            .failed_error
            .as_deref()
            .is_some_and(|e| e.contains("FinalIncorrectExpiryDelta")),
        "expected FinalIncorrectExpiryDelta, got {:?}",
        failed_res.failed_error
    );
    assert_eq!(
        node_b.get_invoice_status(&payment_hash_1),
        Some(CkbInvoiceStatus::Open)
    );

    // 2. B creates a new 0.1 CKB invoice; A's dry_run and subsequent payment must succeed
    //    immediately over the same direct channel without disconnecting.
    let preimage_2 = gen_rand_sha256_hash();
    let invoice_2 = node_b.build_basic_invoice(10_000_000, preimage_2);
    let payment_hash_2 = *invoice_2.payment_hash();
    node_b.insert_invoice(invoice_2.clone(), Some(preimage_2));

    let dry_run = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice_2.to_string()),
            dry_run: true,
            ..Default::default()
        })
        .await
        .expect("dry_run after direct final-expiry refusal should still find a route");
    assert_eq!(dry_run.payment_hash, payment_hash_2);

    let second_res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice_2.to_string()),
            ..Default::default()
        })
        .await
        .expect("second direct payment should start");
    assert_eq!(second_res.payment_hash, payment_hash_2);
    node_a.wait_until_success(payment_hash_2).await;
    assert_eq!(
        node_b.get_invoice_status(&payment_hash_2),
        Some(CkbInvoiceStatus::Paid)
    );
}

#[cfg(not(target_arch = "wasm32"))]
#[tokio::test]
async fn test_mpp_payment_with_private_channel_hop_hints() {
    init_tracing();

    // Two public channels node1 -> node2 (150 CKB each), plus one private channel node2 -> node3 (250 CKB).
    let (nodes, _channels) = create_n_nodes_network(
        &[
            (
                (0, 1),
                (MIN_RESERVED_CKB + 15_000_000_000, MIN_RESERVED_CKB),
            ),
            (
                (0, 1),
                (MIN_RESERVED_CKB + 15_000_000_000, MIN_RESERVED_CKB),
            ),
        ],
        3,
    )
    .await;
    let [node1, mut node2, mut node3] = nodes.try_into().expect("3 nodes");

    let (_private_channel_id, funding_tx_hash) = establish_channel_between_nodes(
        &mut node2,
        &mut node3,
        ChannelParameters {
            public: false,
            node_a_funding_amount: MIN_RESERVED_CKB + 25_000_000_000,
            node_b_funding_amount: MIN_RESERVED_CKB,
            ..Default::default()
        },
    )
    .await;
    let funding_tx = node2
        .get_transaction_view_from_hash(funding_tx_hash)
        .await
        .expect("get funding tx");
    let private_outpoint = funding_tx.output_pts_iter().next().unwrap();

    let preimage = gen_rand_sha256_hash();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(20_000_000_000))
        .payment_preimage(preimage)
        .payee_pub_key(node3.pubkey.into())
        .allow_mpp(true)
        .allow_trampoline_routing(true)
        .payment_secret(gen_rand_sha256_hash())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node3.private_key.0))
        .expect("build MPP invoice");
    let payment_hash = *invoice.payment_hash();
    node3.insert_invoice(invoice.clone(), Some(preimage));

    let res = node1
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_parts: Some(3),
            hop_hints: Some(vec![HopHint {
                pubkey: node2.pubkey,
                channel_outpoint: private_outpoint,
                fee_rate: DEFAULT_TLC_FEE_PROPORTIONAL_MILLIONTHS as u64,
                tlc_expiry_delta: DEFAULT_TLC_EXPIRY_DELTA,
            }]),
            ..Default::default()
        })
        .await;
    assert!(
        res.is_ok(),
        "MPP payment with private channel hop hint failed: {:?}",
        res
    );
    node1.wait_until_success(payment_hash).await;
    assert_eq!(
        node3.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Paid)
    );
}

#[cfg(not(target_arch = "wasm32"))]
#[tokio::test]
async fn test_mpp_direct_private_hop_hint_no_capacity_overflow() {
    init_tracing();

    // Give node1 outbound liquidity via an unrelated channel to node3 so the only route
    // to node2 is the direct 1-hop private hint (path_max = u128::MAX).
    let (nodes, _channels) = create_n_nodes_network(
        &[((0, 2), (MIN_RESERVED_CKB + 2_000_000_000, MIN_RESERVED_CKB))],
        3,
    )
    .await;
    let [node1, node2, _node3] = nodes.try_into().expect("3 nodes");

    let preimage = gen_rand_sha256_hash();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1_000_000_000))
        .payment_preimage(preimage)
        .payee_pub_key(node2.pubkey.into())
        .allow_mpp(true)
        .allow_trampoline_routing(true)
        .payment_secret(gen_rand_sha256_hash())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node2.private_key.0))
        .expect("build MPP invoice");
    let payment_hash = *invoice.payment_hash();
    node2.insert_invoice(invoice.clone(), Some(preimage));

    let res = node1
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_parts: Some(3),
            dry_run: true,
            hop_hints: Some(vec![HopHint {
                pubkey: node1.pubkey,
                channel_outpoint: OutPoint::new(gen_rand_sha256_hash().into(), 0),
                fee_rate: DEFAULT_TLC_FEE_PROPORTIONAL_MILLIONTHS as u64,
                tlc_expiry_delta: DEFAULT_TLC_EXPIRY_DELTA,
            }]),
            ..Default::default()
        })
        .await;
    assert!(
        res.is_ok(),
        "dry-run MPP with direct 1-hop hint should not overflow: {:?}",
        res
    );
    assert_eq!(res.unwrap().payment_hash, payment_hash);
}
