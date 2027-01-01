use super::*;

use fiber_types::{HashAlgorithm, TlcState};

struct PaymentNoticeCounter;

#[async_trait::async_trait]
impl Actor for PaymentNoticeCounter {
    type Msg = FiberActorMessage;
    type State = u32;
    type Arguments = ();
    async fn pre_start(&self, _: ActorRef<Self::Msg>, _: ()) -> Result<u32, ActorProcessingErr> {
        Ok(0)
    }
    async fn handle(
        &self,
        _: ActorRef<Self::Msg>,
        message: Self::Msg,
        count: &mut u32,
    ) -> Result<(), ActorProcessingErr> {
        match message {
            FiberActorMessage::Command(FiberActorCommand::PaymentTlcUpdated(_)) => *count += 1,
            FiberActorMessage::Command(FiberActorCommand::GetInflightPaymentCount(reply)) => {
                let _ = reply.send(Ok(*count));
            }
            FiberActorMessage::Command(FiberActorCommand::CompleteClosedLocalAdd {
                reply, ..
            }) => {
                let _ = reply.send(Ok(()));
            }
            _ => {}
        }
        Ok(())
    }
}

struct NoticeChannelMailbox;

#[async_trait::async_trait]
impl Actor for NoticeChannelMailbox {
    type Msg = ChannelActorMessage;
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
async fn test_review_queued_add_owner_release_notifies_once() {
    for closed in [false, true] {
        let (store, _dir) = crate::tests::test_utils::generate_store();
        let (network, task) = Actor::spawn(None, PaymentNoticeCounter, ()).await.unwrap();
        let (myself, channel_task) = Actor::spawn(None, NoticeChannelMailbox, ()).await.unwrap();
        let mut state =
            channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
        state.funding_tx = Some(ckb_types::packed::Transaction::default());
        if closed {
            state.state = ChannelState::Closed(
                CloseFlags::UNCOOPERATIVE_LOCAL | CloseFlags::WAITING_ONCHAIN_SETTLEMENT,
            );
        }
        let command = AddTlcCommand {
            upstream_tlc_key: None,
            amount: 100,
            payment_hash: [7; 32].into(),
            attempt_id: Some(1),
            expiry: 0,
            hash_algorithm: HashAlgorithm::CkbHash,
            onion_packet: None,
            shared_secret: [0; 32],
            is_trampoline_hop: false,
            previous_tlc: None,
        };
        state
            .retryable_tlc_operations
            .push_back(RetryableTlcOperation::AddTlc(command.clone()));
        store.insert_channel_actor_state_for_test(state.clone());
        let actor = ChannelActor::new(
            state.local_pubkey,
            state.remote_pubkey,
            network.clone(),
            store,
            None,
        );
        if closed {
            actor
                .finalize_closed_retryable_tlc_operations(&myself, &mut state)
                .await;
        } else {
            state.retryable_tlc_operations.pop_front();
            actor.post_add_tlc_command(
                &myself,
                &mut state,
                command,
                &Err(ProcessingChannelError::InternalError(
                    "queued Add rejected".to_owned(),
                )),
            );
        }
        assert!(state.retryable_tlc_operations.is_empty());
        actor.persist_state_and_publish_pending_effects(&mut state);
        actor.persist_state_and_publish_pending_effects(&mut state);
        let count = ractor::call_t!(
            network,
            |reply| FiberActorMessage::new_command(FiberActorCommand::GetInflightPaymentCount(
                reply
            )),
            5000
        )
        .unwrap()
        .unwrap();
        myself.stop(None);
        channel_task.await.unwrap();
        network.stop(None);
        task.await.unwrap();
        assert_eq!(
            count, 1,
            "releasing the last queued Add owner must notify once (closed={closed})"
        );
    }
}

#[tokio::test]
async fn test_review_unchanged_tlc_does_not_republish_payment() {
    let (store, _dir) = crate::tests::test_utils::generate_store();
    let (network, task) = Actor::spawn(None, PaymentNoticeCounter, ()).await.unwrap();
    let mut state =
        channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
    let mut tlc = failed_remove_ack_confirmed_tlc(TLCId::Offered(0), 100);
    tlc.attempt_id = Some(1);
    let hash = tlc.payment_hash;
    state.tlc_state.add_offered_tlc(tlc);
    // Synthetic established channel: seed the fixed-field record it would have.
    store.insert_channel_actor_state_for_test(state.clone());
    let actor = ChannelActor::new(
        state.local_pubkey,
        state.remote_pubkey,
        network.clone(),
        store,
        None,
    );
    state.pending_payment_notifications.insert(hash.into());
    for _ in 0..3 {
        actor.persist_state_and_publish_pending_effects(&mut state);
    }
    let count = ractor::call_t!(
        network,
        |reply| FiberActorMessage::new_command(FiberActorCommand::GetInflightPaymentCount(reply)),
        5000
    )
    .unwrap()
    .unwrap();
    network.stop(None);
    task.await.unwrap();
    assert_eq!(
        count, 1,
        "unrelated channel messages must not republish a completed TLC"
    );
}

#[test]
fn reestablish_timer_excludes_offline_time_and_preserves_remaining_budget() {
    let start = 1_000_000;
    let online = REESTABLISH_TIMEOUT * 3 / 5;
    let running = ReestablishTimer::RunningSince(start);
    let paused = running.pause(start + online);
    assert_eq!(paused, ReestablishTimer::PausedAfter(online));
    let reconnect = start + online + REESTABLISH_TIMEOUT * 100;
    assert_eq!(paused.elapsed(reconnect), online);
    assert!(!paused.expired(reconnect));
    assert_eq!(paused.pause(reconnect), paused);
    let resumed = paused.resume(reconnect);
    assert_eq!(resumed.elapsed(reconnect), online);
    assert_eq!(
        resumed.remaining_millis(reconnect),
        REESTABLISH_TIMEOUT - online + 1
    );
    // Duplicate reconnect/handshake events must not grant another window.
    assert_eq!(resumed.resume(reconnect + online), resumed);
    assert!(!resumed.expired(reconnect + REESTABLISH_TIMEOUT - online));
    assert!(resumed.expired(reconnect + REESTABLISH_TIMEOUT - online + 1));
    let expired_pause = resumed.pause(reconnect + online);
    assert!(!expired_pause.expired(reconnect + online));
    let resumed_expired = expired_pause.resume(reconnect + online * 10);
    assert_eq!(resumed_expired.remaining_millis(reconnect + online * 10), 1);
    assert!(resumed_expired.expired(reconnect + online * 10));
}

#[test]
fn test_musig2_agg_context_is_cached_per_key_order() {
    let state =
        channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
    let local = state.get_local_channel_public_keys().funding_pubkey;
    let remote = state.get_remote_channel_public_keys().funding_pubkey;

    let local_first = state.get_musig2_agg_context(true);
    let local_first_again = state.get_musig2_agg_context(true);
    assert!(Arc::ptr_eq(&local_first, &local_first_again), "cached");

    let remote_first = state.get_musig2_agg_context(false);
    assert!(
        !Arc::ptr_eq(&local_first, &remote_first),
        "one per key order"
    );

    // The cache must not change the aggregated key for either order.
    assert_eq!(
        local_first.aggregated_pubkey::<Pubkey>(),
        KeyAggContext::new([local, remote])
            .unwrap()
            .aggregated_pubkey::<Pubkey>()
    );
    assert_eq!(
        remote_first.aggregated_pubkey::<Pubkey>(),
        KeyAggContext::new([remote, local])
            .unwrap()
            .aggregated_pubkey::<Pubkey>()
    );

    // The deterministic helper reuses whichever cached order matches its ordering.
    let deterministic = state.get_deterministic_musig2_agg_context();
    assert_eq!(
        deterministic.aggregated_pubkey::<Pubkey>(),
        KeyAggContext::new(state.order_things_for_musig2(local, remote))
            .unwrap()
            .aggregated_pubkey::<Pubkey>()
    );
    let expected = if state.should_local_go_first_in_musig2() {
        local_first
    } else {
        remote_first
    };
    assert!(Arc::ptr_eq(&deterministic, &expected));
}

fn channel_state_with_limits(
    local_constraints: ChannelConstraints,
    remote_constraints: ChannelConstraints,
) -> ChannelActorState {
    let signer = InMemorySigner::generate_from_seed(b"tlc-limit-local");
    let remote_signer = InMemorySigner::generate_from_seed(b"tlc-limit-remote");

    ChannelActorState {
        channel_signer: ChannelSigner::local(signer.clone()),
        pending_messages: Default::default(),
        core: ChannelActorData {
            state: ChannelState::ChannelReady,
            signing_context: Default::default(),
            public_channel_info: None,
            local_tlc_info: ChannelTlcInfo {
                enabled: true,
                ..Default::default()
            },
            remote_tlc_info: None,
            local_pubkey: signer.funding_key.pubkey(),
            remote_pubkey: remote_signer.funding_key.pubkey(),
            id: Hash256::from([42; 32]),
            funding_tx: None,
            funding_tx_confirmed_at: None,
            funding_udt_type_script: None,
            is_acceptor: false,
            is_one_way: false,
            to_local_amount: 1_000_000,
            to_remote_amount: 1_000_000,
            local_reserved_ckb_amount: 0,
            remote_reserved_ckb_amount: 0,
            commitment_fee_rate: DEFAULT_COMMITMENT_FEE_RATE,
            commitment_delay_epoch: DEFAULT_COMMITMENT_DELAY_EPOCHS,
            funding_fee_rate: DEFAULT_FEE_RATE,
            local_channel_public_keys: signer.get_base_public_keys(),
            session: new_session(Hash256::from([42; 32]), &signer.funding_key, None),
            signer: Some(signer),
            commitment_numbers: CommitmentNumbers::default(),
            local_constraints,
            remote_constraints,
            tlc_state: TlcState::default(),
            retryable_tlc_operations: VecDeque::new(),
            waiting_forward_tlc_tasks: HashMap::new(),
            remote_shutdown_script: None,
            local_shutdown_script: Script::default(),
            remote_commitment_points: Vec::new(),
            remote_channel_public_keys: Some(remote_signer.get_base_public_keys()),
            local_shutdown_info: None,
            remote_shutdown_info: None,
            shutdown_transaction_hash: None,
            reestablishing: false,
            created_at: SystemTime::now(),
            pending_replay_updates: vec![],
            last_was_revoke: false,
            connectivity_state: ChannelConnectivityState::Online,
            external_funding: None,
            channel_features: Default::default(),
        },
        defer_peer_tlc_updates: false,
        deferred_peer_tlc_updates: VecDeque::new(),
        waiting_peer_response: None,
        reestablish_timer: None,
        network: None,
        recovery_peer_v2: None,
        scheduled_channel_update_handle: None,
        pending_notify_settle_tlcs: vec![],
        ephemeral_config: ChannelEphemeralConfig::default(),
        pre_broadcast_jit_payment_hash: None,
        pre_broadcast_jit_reserve_ckb: 0,
        pre_broadcast_jit_authorized: false,
        funding_tx_broadcast: false,
        local_funding_inputs_added: false,
        awaiting_funding_confirmation: false,
        jit_reserve_credit_remaining: 0,
        jit_credit_reserved_tlc: None,
        jit_applied_credit: None,
        jit_reserve_credit_dirty: false,
        funding_abort_detail: None,
        private_key: None,
        needs_backup: false,
        musig2_agg_context_local_first: Default::default(),
        musig2_agg_context_remote_first: Default::default(),
        pending_remove_effects_v2: 0,
        pending_payment_notifications: Default::default(),
        replayed_tlc_updates_v2: 0,
        resigning_outgoing_v2: false,
    }
}

#[test]
fn external_v2_material_is_atomic_and_nonce_exhaustion_fails_closed() {
    let mut state =
        channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
    let signer = state.signer.take().unwrap();
    state.channel_signer = ChannelSigner::external();
    let owner = signer.funding_key.pubkey();
    let other_owner = state
        .remote_channel_public_keys
        .as_ref()
        .unwrap()
        .funding_pubkey;
    let nonces: Vec<_> = (1..=3)
        .map(|byte| musig2::SecNonce::build([byte; 32]).build().public_nonce())
        .collect();
    let point = signer.get_commitment_point(3);
    let other_point = signer.get_commitment_point(4);
    assert!(state
        .install_public_material_v2(nonces.clone(), vec![(3, point), (3, other_point)])
        .is_err());
    assert!(state.signing_context.v2_nonce_pool.is_empty());
    assert!(state.signing_context.v2_commitment_points.is_empty());
    state
        .install_public_material_v2(nonces, vec![(3, point)])
        .unwrap();
    let first = state
        .allocate_v2(owner, 2, NoncePurposeV2::Commitment)
        .unwrap();
    let replay = state
        .allocate_v2(owner, 2, NoncePurposeV2::Commitment)
        .unwrap();
    assert_eq!(first.public_nonce, replay.public_nonce);
    let reverse = state
        .allocate_v2(other_owner, 2, NoncePurposeV2::Commitment)
        .unwrap();
    let closing = state
        .allocate_v2(owner, 0, NoncePurposeV2::Closing)
        .unwrap();
    assert_ne!(first.public_nonce, reverse.public_nonce);
    assert_ne!(first.public_nonce, closing.public_nonce);
    assert!(state.refresh_own_nonce_v2(3).is_err());
    assert_eq!(state.signing_context.v2_allocations.len(), 3);
    assert!(state
        .signing_context
        .v2_allocations
        .iter()
        .all(|record| record.seed == [0; 32]));
    assert!(state.signer.is_none());
    assert!(state
        .install_public_material_v2(vec![first.public_nonce], vec![])
        .is_err());
    assert!(state.signing_context.v2_nonce_pool.is_empty());
}

fn failed_remove_ack_confirmed_tlc(tlc_id: TLCId, amount: u128) -> TlcInfo {
    let status = if tlc_id.is_offered() {
        TlcStatus::Outbound(OutboundTlcStatus::RemoveAckConfirmed)
    } else {
        TlcStatus::Inbound(InboundTlcStatus::RemoveAckConfirmed)
    };

    TlcInfo {
        upstream_tlc_key: None,
        status,
        tlc_id,
        amount,
        payment_hash: Hash256::from([u64::from(tlc_id) as u8; 32]),
        total_amount: None,
        payment_secret: None,
        attempt_id: None,
        expiry: 0,
        hash_algorithm: HashAlgorithm::CkbHash,
        onion_packet: None,
        shared_secret: NO_SHARED_SECRET,
        is_trampoline_hop: false,
        created_at: CommitmentNumbers {
            local: 1,
            remote: 1,
        },
        removed_reason: Some(RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(
            TlcErr::new(TlcErrorCode::TemporaryChannelFailure),
            &NO_SHARED_SECRET,
        ))),
        forwarding_tlc: None,
        removed_confirmed_at: Some(1),
        applied_flags: AppliedFlags::REMOVE,
    }
}

fn committed_tlc(tlc_id: TLCId, amount: u128) -> TlcInfo {
    let status = if tlc_id.is_offered() {
        TlcStatus::Outbound(OutboundTlcStatus::Committed)
    } else {
        TlcStatus::Inbound(InboundTlcStatus::Committed)
    };

    TlcInfo {
        upstream_tlc_key: None,
        status,
        tlc_id,
        amount,
        payment_hash: Hash256::from([u64::from(tlc_id) as u8 + 1; 32]),
        total_amount: None,
        payment_secret: None,
        attempt_id: None,
        expiry: 0,
        hash_algorithm: HashAlgorithm::CkbHash,
        onion_packet: None,
        shared_secret: NO_SHARED_SECRET,
        is_trampoline_hop: false,
        created_at: CommitmentNumbers {
            local: 1,
            remote: 1,
        },
        removed_reason: None,
        forwarding_tlc: None,
        removed_confirmed_at: None,
        applied_flags: AppliedFlags::ADD,
    }
}

#[test]
fn remote_commitment_points_keep_references_and_prune_obsolete_rounds() {
    let mut state = channel_state_with_limits(
        ChannelConstraints::new(1_000_000, 1),
        ChannelConstraints::new(1_000_000, 1),
    );
    let remote_signer = InMemorySigner::generate_from_seed(b"tlc-limit-remote");
    let mut offered = committed_tlc(TLCId::Offered(0), 10);
    offered.created_at = CommitmentNumbers {
        local: 2,
        remote: 3,
    };
    let mut received = committed_tlc(TLCId::Received(0), 10);
    received.created_at = CommitmentNumbers {
        local: 4,
        remote: 5,
    };
    state.tlc_state.add_offered_tlc(offered.clone());
    state.tlc_state.add_received_tlc(received.clone());
    state.remote_commitment_points = (2..=5)
        .map(|number| (number, remote_signer.get_commitment_point(number)))
        .collect();
    let offered_keys = state.get_tlc_pubkeys(&offered).unwrap();
    let received_keys = state.get_tlc_pubkeys(&received).unwrap();

    assert_eq!(state.channel_features, ChannelFeatures::V2);
    for number in 6..=40 {
        state.commitment_numbers = CommitmentNumbers {
            local: number,
            remote: number - 1,
        };
        state.append_remote_commitment_point(remote_signer.get_commitment_point(number));
        assert_eq!(state.get_tlc_pubkeys(&offered).unwrap(), offered_keys);
        assert_eq!(state.get_tlc_pubkeys(&received).unwrap(), received_keys);
        assert!(state.remote_commitment_points.len() <= 6);
    }
    let point_numbers = |state: &ChannelActorState| {
        state
            .remote_commitment_points
            .iter()
            .map(|(number, _)| *number)
            .collect::<Vec<_>>()
    };
    assert_eq!(point_numbers(&state), vec![2, 3, 4, 5, 39, 40]);
    state.apply_remove_tlc(offered.tlc_id);
    assert_eq!(point_numbers(&state), vec![4, 5, 39, 40]);
    state.apply_remove_tlc(received.tlc_id);
    assert_eq!(point_numbers(&state), vec![39, 40]);
    for number in 41..=64 {
        state.commitment_numbers = CommitmentNumbers {
            local: number,
            remote: number - 1,
        };
        state.append_remote_commitment_point(remote_signer.get_commitment_point(number));
        assert_eq!(point_numbers(&state), vec![number - 1, number]);
    }
}

#[test]
fn signature_deadline_reserves_normal_onchain_delay() {
    let mut state =
        channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
    state.commitment_delay_epoch = EpochNumberWithFraction::new(6, 0, 1).full_value();
    let reserve = tlc_expiry_delay(&EpochNumberWithFraction::from_full_value(
        state.commitment_delay_epoch,
    ));
    let mut tlc = committed_tlc(TLCId::Received(0), 10);
    tlc.status = TlcStatus::Inbound(InboundTlcStatus::AnnounceWaitAck);
    tlc.expiry = 100_000 + reserve;
    state.tlc_state.received_tlcs.tlcs.push(tlc);
    assert_eq!(state.pending_tlc_signature_deadline(), Some(100_000));
    // A removal is still at risk until its acknowledgement is confirmed.
    state.tlc_state.received_tlcs.tlcs[0].removed_reason = Some(RemoveTlcReason::RemoveTlcFail(
        TlcErrPacket::new(TlcErr::new(TlcErrorCode::ExpiryTooSoon), &NO_SHARED_SECRET),
    ));
    assert_eq!(state.pending_tlc_signature_deadline(), Some(100_000));
    state.tlc_state.received_tlcs.tlcs[0].removed_confirmed_at = Some(1);
    assert_eq!(state.pending_tlc_signature_deadline(), None);
    // Include outgoing updates not yet signed, unlike normal committed-TLC maintenance.
    let mut offered = committed_tlc(TLCId::Offered(0), 10);
    offered.status = TlcStatus::Outbound(OutboundTlcStatus::LocalAnnounced);
    offered.expiry = reserve - 1;
    state.tlc_state.offered_tlcs.tlcs.push(offered);
    assert_eq!(state.pending_tlc_signature_deadline(), Some(0));
}

#[test]
fn periodic_signature_deadline_guards_healthy_received_tlcs_and_catches_stalled_local_announced() {
    let mut state =
        channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
    state.state = ChannelState::ChannelReady;
    state.ephemeral_config.is_internal_channel = true;
    state.commitment_delay_epoch = EpochNumberWithFraction::new(6, 0, 1).full_value();
    let reserve = tlc_expiry_delay(&EpochNumberWithFraction::from_full_value(
        state.commitment_delay_epoch,
    ));

    // Healthy internal channel with an expiring Received TLC must NOT trigger force-close.
    let mut received = committed_tlc(TLCId::Received(0), 10);
    received.status = TlcStatus::Inbound(InboundTlcStatus::Committed);
    received.expiry = 100_000 + reserve;
    state.tlc_state.received_tlcs.tlcs.push(received);
    assert!(!state.periodic_signature_tlc_deadline_reached(100_000));
    assert!(!state.periodic_signature_tlc_deadline_reached(100_000 + reserve));

    // Stalled LocalAnnounced offered TLC on internal channel MUST trigger at deadline.
    let mut offered = committed_tlc(TLCId::Offered(0), 10);
    offered.status = TlcStatus::Outbound(OutboundTlcStatus::LocalAnnounced);
    offered.expiry = 100_000 + reserve;
    state.tlc_state.offered_tlcs.tlcs.push(offered);
    state.tlc_state.waiting_ack = true;
    assert!(!state.periodic_signature_tlc_deadline_reached(99_999));
    assert!(state.periodic_signature_tlc_deadline_reached(100_000));

    // Even if waiting_ack was cleared by reestablish while offered TLC stays LocalAnnounced,
    // the deadline check still triggers.
    state.tlc_state.waiting_ack = false;
    assert!(state.periodic_signature_tlc_deadline_reached(100_000));

    // Once force-close has started waiting for on-chain confirmation, stop re-triggering.
    state.state = ChannelState::ShuttingDown(ShuttingDownFlags::WAITING_COMMITMENT_CONFIRMATION);
    assert!(!state.periodic_signature_tlc_deadline_reached(100_000));
}

#[test]
fn onchain_received_fulfill_can_mark_announce_wait_ack_tlc() {
    let mut tlc_state = TlcState::default();
    let mut tlc = committed_tlc(TLCId::Received(0), 10);
    let payment_hash = tlc.payment_hash;
    tlc.status = TlcStatus::Inbound(InboundTlcStatus::AnnounceWaitAck);
    tlc_state.received_tlcs.tlcs.push(tlc);

    tlc_state.set_received_tlc_removed(
        0,
        RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
            payment_preimage: Hash256::from([42; 32]),
        }),
    );

    let tlc = tlc_state
        .get(&TLCId::Received(0))
        .expect("received TLC remains in state");
    assert_eq!(tlc.payment_hash, payment_hash);
    assert!(matches!(
        tlc.removed_reason,
        Some(RemoveTlcReason::RemoveTlcFulfill(..))
    ));
    assert_eq!(tlc.inbound_status(), InboundTlcStatus::LocalRemoved);
}

#[test]
fn pending_tlcs_include_confirmed_removals_until_applied() {
    let mut state =
        channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
    state
        .tlc_state
        .add_received_tlc(failed_remove_ack_confirmed_tlc(TLCId::Received(0), 10));
    assert!(!state.any_tlc_pending());

    // The peer has acknowledged the removal, but the payer may still need to
    // retry binding the payment effect before applying it locally.
    let mut unapplied = failed_remove_ack_confirmed_tlc(TLCId::Offered(0), 20);
    unapplied.applied_flags.remove(AppliedFlags::REMOVE);
    state.tlc_state.add_offered_tlc(unapplied);
    assert!(state.any_tlc_pending());
    let pending: Vec<_> = state.pending_tlcs().map(|tlc| tlc.tlc_id).collect();
    assert_eq!(pending, [TLCId::Offered(0)]);
}

#[test]
fn failed_remove_ack_confirmed_tlcs_do_not_consume_number_limits() {
    let mut state = channel_state_with_limits(
        ChannelConstraints::new(1_000_000, 1),
        ChannelConstraints::new(1_000_000, 1),
    );
    state
        .tlc_state
        .offered_tlcs
        .tlcs
        .push(failed_remove_ack_confirmed_tlc(TLCId::Offered(0), 10));
    assert!(
        state.check_tlc_limits(10, true).is_ok(),
        "settled failed offered TLC should not consume remote incoming number limit"
    );

    let mut state = channel_state_with_limits(
        ChannelConstraints::new(1_000_000, 1),
        ChannelConstraints::new(1_000_000, 1),
    );
    state
        .tlc_state
        .received_tlcs
        .tlcs
        .push(failed_remove_ack_confirmed_tlc(TLCId::Received(0), 10));
    assert!(
        state.check_tlc_limits(10, false).is_ok(),
        "settled failed received TLC should not consume local incoming number limit"
    );
}

#[test]
fn failed_remove_ack_confirmed_tlcs_do_not_consume_value_limits() {
    let mut state = channel_state_with_limits(
        ChannelConstraints::new(100, 10),
        ChannelConstraints::new(100, 10),
    );
    state
        .tlc_state
        .offered_tlcs
        .tlcs
        .push(failed_remove_ack_confirmed_tlc(TLCId::Offered(0), 90));
    assert!(
        state.check_tlc_limits(20, true).is_ok(),
        "settled failed offered TLC should not consume remote incoming value limit"
    );

    let mut state = channel_state_with_limits(
        ChannelConstraints::new(100, 10),
        ChannelConstraints::new(100, 10),
    );
    state
        .tlc_state
        .received_tlcs
        .tlcs
        .push(failed_remove_ack_confirmed_tlc(TLCId::Received(0), 90));
    assert!(
        state.check_tlc_limits(20, false).is_ok(),
        "settled failed received TLC should not consume local incoming value limit"
    );
}

#[test]
fn active_received_tlcs_still_limit_peer_adds_with_settled_failed_tlcs_present() {
    let mut state = channel_state_with_limits(
        ChannelConstraints::new(100, 1),
        ChannelConstraints::new(100, 1),
    );
    state
        .tlc_state
        .received_tlcs
        .tlcs
        .push(failed_remove_ack_confirmed_tlc(TLCId::Received(0), 90));
    state
        .tlc_state
        .received_tlcs
        .tlcs
        .push(committed_tlc(TLCId::Received(1), 90));

    assert!(matches!(
        state.check_tlc_limits(1, false),
        Err(ProcessingChannelError::TlcNumberExceedLimit)
    ));

    let mut state = channel_state_with_limits(
        ChannelConstraints::new(100, 10),
        ChannelConstraints::new(100, 10),
    );
    state
        .tlc_state
        .received_tlcs
        .tlcs
        .push(failed_remove_ack_confirmed_tlc(TLCId::Received(0), 90));
    state
        .tlc_state
        .received_tlcs
        .tlcs
        .push(committed_tlc(TLCId::Received(1), 90));
    assert!(matches!(
        state.check_tlc_limits(20, false),
        Err(ProcessingChannelError::TlcValueInflightExceedLimit)
    ));
}

#[test]
fn received_tlc_fulfill_cannot_be_overridden_by_expiry_fail() {
    use crate::store::sample::StoreSample;

    for algorithm in [HashAlgorithm::Sha256, HashAlgorithm::CkbHash] {
        let mut state = channel_state_with_limits(
            ChannelConstraints::new(1_000_000, 10),
            ChannelConstraints::new(1_000_000, 10),
        );
        state.session = ChannelActorState::samples(0).remove(0).session.clone();
        let preimage = Hash256::from([7; 32]);
        let fulfill = RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
            payment_preimage: preimage,
        });
        let fail = RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(
            TlcErr::new(TlcErrorCode::ExpiryTooSoon),
            &NO_SHARED_SECRET,
        ));
        let mut tlc = committed_tlc(TLCId::Received(0), 10);
        tlc.hash_algorithm = algorithm;
        tlc.payment_hash = algorithm.hash(preimage).into();
        state.tlc_state.received_tlcs.tlcs.push(tlc.clone());
        // A fulfill for another TLC, even with the same hash, does not authorize this one.
        state
            .retryable_tlc_operations
            .push_back(RetryableTlcOperation::RemoveTlc(
                TLCId::Received(1),
                fulfill.clone(),
            ));
        assert!(state.pending_received_tlc_claim_preimage(&tlc).is_none());
        assert!(state
            .check_remove_tlc_with_reason(tlc.tlc_id, &fail)
            .is_ok());

        // An older queued failure must neither hide nor supersede a valid fulfill.
        state
            .retryable_tlc_operations
            .push_back(RetryableTlcOperation::RemoveTlc(tlc.tlc_id, fail.clone()));
        state
            .retryable_tlc_operations
            .push_back(RetryableTlcOperation::RemoveTlc(
                tlc.tlc_id,
                fulfill.clone(),
            ));
        assert_eq!(
            state.pending_received_tlc_claim_preimage(&tlc),
            Some(preimage)
        );
        assert!(matches!(
            state.check_remove_tlc_with_reason(tlc.tlc_id, &fail),
            Err(ProcessingChannelError::RepeatedProcessing(_))
        ));
        assert!(state
            .check_remove_tlc_with_reason(tlc.tlc_id, &fulfill)
            .is_ok());
        tlc.payment_hash = Hash256::from([9; 32]);
        assert!(state.pending_received_tlc_claim_preimage(&tlc).is_none());
        tlc.payment_hash = algorithm.hash(preimage).into();
        tlc.status = TlcStatus::Inbound(InboundTlcStatus::LocalRemoved);
        tlc.removed_reason = Some(fulfill);
        assert_eq!(
            state.pending_received_tlc_claim_preimage(&tlc),
            Some(preimage)
        );
        tlc.removed_confirmed_at = Some(1);
        assert!(state.pending_received_tlc_claim_preimage(&tlc).is_none());
        tlc.removed_confirmed_at = None;
        tlc.removed_reason = Some(fail);
        assert!(state.pending_received_tlc_claim_preimage(&tlc).is_none());
    }
}

#[test]
fn reject_invalid_script_hash_type_in_channel_validation_and_tenant_opening() {
    let state =
        channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
    let invalid_script = Script::new_builder()
        .hash_type(ckb_types::packed::Byte::new(0xff))
        .build();

    assert!(!state.check_shutdown_fee_valid(&invalid_script, DEFAULT_FEE_RATE));

    let err = ChannelActorState::check_accept_channel_parameters_for_values(
        1_000_000,
        1_000_000,
        6_100_000_000,
        6_100_000_000,
        DEFAULT_COMMITMENT_FEE_RATE,
        &None,
        &invalid_script,
        &Script::default(),
        1,
        1,
    )
    .unwrap_err();
    assert!(matches!(err, ProcessingChannelError::InvalidParameter(_)));

    let udt_err = ChannelActorState::check_accept_channel_parameters_for_values(
        1_000_000,
        1_000_000,
        14_200_000_000,
        14_200_000_000,
        DEFAULT_COMMITMENT_FEE_RATE,
        &Some(invalid_script.clone()),
        &Script::default(),
        &Script::default(),
        1,
        1,
    )
    .unwrap_err();
    assert!(matches!(
        udt_err,
        ProcessingChannelError::InvalidParameter(_)
    ));

    let mut tenant_state = state;
    tenant_state.core.remote_shutdown_script = Some(invalid_script);
    assert!(tenant_state
        .tenant_opening_result(Transaction::default())
        .is_err());
}

impl ChannelActorState {
    /// Give synthetic on-chain fixtures genuine signed V2 bootstrap history.
    #[cfg(test)]
    pub(crate) fn sign_test_bootstrap_v2(&mut self) -> ProcessingChannelResult {
        let state = self.state;
        let tlcs = std::mem::take(&mut self.tlc_state);
        self.state = ChannelState::NegotiatingFunding(NegotiatingFundingFlags::empty());
        self.funding_tx.get_or_insert_with(Default::default);
        self.local_channel_public_keys = self.signer.as_ref().unwrap().get_base_public_keys();
        let remote_signer = fiber_types::InMemorySigner::generate_from_seed(&[1; 32]);
        self.remote_channel_public_keys = Some(remote_signer.get_base_public_keys());
        self.commitment_numbers = fiber_types::CommitmentNumbers {
            local: 1,
            remote: 1,
        };
        self.musig2_agg_context_local_first = OnceLock::new();
        self.musig2_agg_context_remote_first = OnceLock::new();
        let mut peer = self.clone();
        peer.channel_signer = ChannelSigner::local(remote_signer.clone());
        peer.signer = Some(remote_signer);
        peer.local_channel_public_keys = peer.signer.as_ref().unwrap().get_base_public_keys();
        peer.remote_channel_public_keys = Some(self.local_channel_public_keys.clone());
        peer.to_local_amount = self.to_remote_amount;
        peer.to_remote_amount = self.to_local_amount;
        peer.local_reserved_ckb_amount = self.remote_reserved_ckb_amount;
        peer.remote_reserved_ckb_amount = self.local_reserved_ckb_amount;
        self.session = new_session(
            self.id,
            &self
                .channel_signer
                .local_material()
                .ok_or_else(|| invalid("External signing required"))?
                .funding_key,
            None,
        );
        let local_nonce = self.session.own.public_nonce.clone();
        peer.session = new_session(
            peer.id,
            &peer.signer.as_ref().unwrap().funding_key,
            Some(local_nonce),
        );
        let remote_nonce = peer.session.own.public_nonce.clone();
        let session = &mut self.session;
        session.remote_nonce = Some(remote_nonce.clone());
        session.bootstrap_remote_nonce = Some(remote_nonce);
        let (ours, _) = self.prepare_outgoing_v2(true)?;
        let (theirs, _) = peer.prepare_outgoing_v2(true)?;
        let verified = self.stage_incoming_v2(&theirs, true)?;
        self.accept_commitment_v2(&theirs, true, verified)?;
        let verified = peer.stage_incoming_v2(&ours, true)?;
        peer.accept_commitment_v2(&ours, true, verified)?;
        self.commitment_numbers = fiber_types::CommitmentNumbers {
            local: 2,
            remote: 2,
        };
        peer.commitment_numbers = self.commitment_numbers;
        self.ready_wire_message()?;
        let FiberMessage::ChannelNormalOperation(FiberChannelMessage::ChannelReadyV2(ready)) =
            peer.ready_wire_message()?
        else {
            return Err(invalid("Expected V2 bootstrap Ready"));
        };
        let session = &mut self.session;
        session.remote_number = ready.next_commitment_number;
        session.remote_nonce = Some(ready.next_commitment_nonce.clone());
        session.remote_ready = Some(ready.into());
        if tlcs.waiting_ack {
            self.prepare_outgoing_v2(false)?;
        }
        self.tlc_state = tlcs;
        self.state = state;
        self.validate_session()
    }
}

pub(crate) fn handle_test_message(
    state: &mut ChannelActorState,
    message: crate::tests::TestChannelMessage,
) {
    match message {
        crate::tests::TestChannelMessage::GetPendingMessages(reply) => {
            let _ = reply.send(crate::tests::TestPendingMessages {
                pending_peer_message_count: state.pending_messages.peer_messages.len(),
                has_pending_peer_commitment: state
                    .pending_messages
                    .peer_messages
                    .iter()
                    .any(|(m, _)| matches!(m, FiberChannelMessage::CommitmentSignedV2(_))),
            });
        }
    }
}

pub(crate) async fn handle_test_command(command: crate::tests::TestChannelCommand) {
    match command {
        crate::tests::TestChannelCommand::Pause(reply) => {
            let (release, wait) = oneshot::channel();
            let _ = reply.send(release);
            let _ = wait.await;
        }
    }
}

#[test]
fn test_udt_reserve_exposure_with_long_shutdown_script() {
    let udt_type_script = Some(Script::default());
    let exposure = |args_len: usize| {
        let shutdown_script = Script::new_builder()
            .args(vec![0u8; args_len].pack())
            .build();
        let reserved = reserved_capacity(&shutdown_script, &udt_type_script)
            .unwrap()
            .as_u64();
        let successor_min_args_len = ChannelFeatures::LOCK_ARGS_LEN;
        let successor_min = occupied_capacity(
            &Script::new_builder()
                .args(vec![0u8; successor_min_args_len].pack())
                .build(),
            &udt_type_script,
        )
        .unwrap()
        .as_u64();
        reserved - successor_min
    };

    assert_eq!(exposure(ChannelFeatures::LOCK_ARGS_LEN), CKB_SHANNONS);
    assert_eq!(
        exposure(ChannelFeatures::LOCK_ARGS_LEN + 2),
        3 * CKB_SHANNONS
    );
    assert_eq!(exposure(99), 42 * CKB_SHANNONS);
}

#[test]
fn test_jit_channel_rejects_nonzero_accept_funding_amount() {
    use crate::fiber::types::AcceptChannelV2;
    use crate::gen_rand_fiber_public_key;

    let mut state =
        channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
    state.state = ChannelState::NegotiatingFunding(NegotiatingFundingFlags::OUR_INIT_SENT);
    state.ephemeral_config.require_zero_remote_funding = true;
    let reserved = reserved_capacity(&Script::default(), &None)
        .expect("reserved capacity")
        .as_u64();
    state.local_reserved_ckb_amount = reserved;
    let accept = AcceptChannelV2 {
        channel_id: state.id,
        funding_amount: 1,
        shutdown_script: Script::default(),
        reserved_ckb_amount: reserved,
        max_tlc_value_in_flight: 1000,
        max_tlc_number_in_flight: 10,
        funding_pubkey: gen_rand_fiber_public_key(),
        tlc_basepoint: gen_rand_fiber_public_key(),
        first_per_commitment_point: gen_rand_fiber_public_key(),
        second_per_commitment_point: gen_rand_fiber_public_key(),
        channel_announcement_nonce: None,
        initial_commitment_nonce: state.session.own.public_nonce.clone(),
        channel_features: 1,
    };
    let err = state
        .handle_accept_channel_message(accept)
        .expect_err("JIT open must reject AcceptChannelV2.funding_amount > 0");
    assert!(
        err.to_string().contains("funding_amount == 0"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn test_jit_reserve_credit_allows_second_tlc_after_confirmed_failure() {
    let (store, _dir) = crate::tests::test_utils::generate_store();
    let (network, task) = Actor::spawn(None, PaymentNoticeCounter, ()).await.unwrap();
    let mut state =
        channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
    state.state = ChannelState::ChannelReady;
    state.is_acceptor = true;
    state.jit_reserve_credit_remaining = 1_000;
    let failed_tlc = TlcInfo {
        status: TlcStatus::Inbound(InboundTlcStatus::RemoveAckConfirmed),
        tlc_id: TLCId::Received(0),
        amount: 500,
        payment_hash: [1u8; 32].into(),
        total_amount: None,
        payment_secret: None,
        attempt_id: None,
        expiry: u64::MAX,
        hash_algorithm: HashAlgorithm::CkbHash,
        onion_packet: None,
        shared_secret: [0u8; 32],
        is_trampoline_hop: false,
        created_at: CommitmentNumbers::default(),
        removed_reason: Some(RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(
            TlcErr::new(TlcErrorCode::TemporaryNodeFailure),
            &[0u8; 32],
        ))),
        forwarding_tlc: None,
        removed_confirmed_at: Some(1),
        applied_flags: AppliedFlags::REMOVE,
        upstream_tlc_key: None,
    };
    state.tlc_state.received_tlcs.tlcs.push(failed_tlc);
    state.tlc_state.received_tlcs.next_tlc_id = 1;
    let actor = ChannelActor::new(
        state.local_pubkey,
        state.remote_pubkey,
        network.clone(),
        store,
        None,
    );
    let add = AddTlc {
        channel_id: state.id,
        tlc_id: 1,
        amount: 500,
        payment_hash: [2u8; 32].into(),
        expiry: u64::MAX,
        hash_algorithm: HashAlgorithm::CkbHash,
        onion_packet: None,
    };
    let result = actor.handle_add_tlc_peer_message(&mut state, add);
    assert!(
        !matches!(
            result,
            Err(ProcessingChannelError::InvalidState(ref msg)) if msg.contains("single active incoming TLC")
        ),
        "confirmed-failed TLC must not brick reserve-credit JIT channel, got: {result:?}"
    );
    network.stop(None);
    let _ = task.await;
}

#[tokio::test]
async fn test_enter_pre_broadcast_jit_ready_preserves_local_witnesses() {
    use ckb_types::packed::{Bytes, Transaction};

    let (store, _dir) = crate::tests::test_utils::generate_store();
    let (network, task) = Actor::spawn(None, PaymentNoticeCounter, ()).await.unwrap();
    let (myself, channel_task) = Actor::spawn(None, NoticeChannelMailbox, ()).await.unwrap();
    let mut state =
        channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
    state.state =
        ChannelState::AwaitingTxSignatures(AwaitingTxSignaturesFlags::THEIR_TX_SIGNATURES_SENT);
    state.to_remote_amount = 0;
    state.remote_reserved_ckb_amount = 100;
    state.session.own.number = INITIAL_COMMITMENT_NUMBER + 2;
    let original_wit: Bytes = [0xAAu8; 85].pack();
    let funding_tx = Transaction::default()
        .as_advanced_builder()
        .witness(original_wit.clone())
        .build()
        .data();
    state.funding_tx = Some(funding_tx);
    let actor = ChannelActor::new(
        state.local_pubkey,
        state.remote_pubkey,
        network.clone(),
        store,
        None,
    );
    let (reply, rx) = oneshot::channel();
    let _ = actor
        .handle_command(
            &myself,
            &mut state,
            ChannelCommand::EnterPreBroadcastJitReady {
                payment_hash: [9u8; 32].into(),
                reserve_ckb: 100,
                reply: reply.into(),
            },
        )
        .await;
    let res = rx.await.unwrap();
    assert!(res.is_ok(), "EnterPreBroadcastJitReady failed: {res:?}");
    let saved_wits: Vec<Vec<u8>> = state
        .funding_tx
        .as_ref()
        .unwrap()
        .witnesses()
        .into_iter()
        .map(|w| w.unpack())
        .collect();
    assert_eq!(saved_wits, vec![vec![0xAAu8; 85]]);
    myself.stop(None);
    let _ = channel_task.await;
    network.stop(None);
    let _ = task.await;
}

#[tokio::test]
async fn test_jit_pre_confirmation_channel_rejects_forwarding_tlc() {
    use fiber_types::{PaymentHopData, PaymentOnionPacket, PeeledPaymentOnionPacket};

    let (store, _dir) = crate::tests::test_utils::generate_store();
    let (network, task) = Actor::spawn(None, PaymentNoticeCounter, ()).await.unwrap();
    let mut state =
        channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
    state.network = Some(network.clone().into());
    state.state = ChannelState::AwaitingTxSignatures(AwaitingTxSignaturesFlags::empty());
    store.insert_channel_actor_state(state.clone());
    state.state = ChannelState::ChannelReady;
    state.awaiting_funding_confirmation = true;
    state.jit_reserve_credit_remaining = 1_000;
    let add_tlc = TlcInfo {
        status: TlcStatus::Inbound(InboundTlcStatus::Committed),
        tlc_id: TLCId::Received(0),
        amount: 500,
        payment_hash: [3u8; 32].into(),
        total_amount: None,
        payment_secret: None,
        attempt_id: None,
        expiry: 2_000,
        hash_algorithm: HashAlgorithm::CkbHash,
        onion_packet: None,
        shared_secret: [0u8; 32],
        is_trampoline_hop: false,
        created_at: CommitmentNumbers::default(),
        removed_reason: None,
        forwarding_tlc: None,
        removed_confirmed_at: None,
        applied_flags: AppliedFlags::empty(),
        upstream_tlc_key: None,
    };
    state.tlc_state.received_tlcs.tlcs.push(add_tlc.clone());
    let next_hop_data = PaymentHopData {
        amount: 500,
        expiry: 1_000,
        funding_tx_hash: [1u8; 32].into(),
        next_hop: Some(crate::gen_rand_fiber_public_key()),
        hash_algorithm: HashAlgorithm::CkbHash,
        ..Default::default()
    };
    let peeled = PeeledPaymentOnionPacket {
        current: next_hop_data.into(),
        next: Some(PaymentOnionPacket::new(vec![0u8; 32])),
        shared_secret: [0u8; 32],
    };
    let actor = ChannelActor::new(
        state.local_pubkey,
        state.remote_pubkey,
        network.clone(),
        store,
        None,
    );
    let err = actor
        .apply_add_tlc_operation_with_peeled_onion_packet(&mut state, &add_tlc, peeled)
        .expect_err("pre-confirmation JIT channel must reject forwarding TLC");
    assert!(
        err.to_string().contains("cannot forward TLCs"),
        "unexpected error: {err}"
    );
    network.stop(None);
    let _ = task.await;
}

#[tokio::test]
async fn test_pre_broadcast_jit_confirmed_allows_force_shutdown() {
    use ckb_types::H256;

    let (store, _dir) = crate::tests::test_utils::generate_store();
    let (network, task) = Actor::spawn(None, PaymentNoticeCounter, ()).await.unwrap();
    let (myself, channel_task) = Actor::spawn(None, NoticeChannelMailbox, ()).await.unwrap();
    let mut state =
        channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
    state.network = Some(network.clone().into());
    state.state = ChannelState::AwaitingTxSignatures(AwaitingTxSignaturesFlags::empty());
    store.insert_channel_actor_state(state.clone());
    state.state = ChannelState::ChannelReady;
    state.awaiting_funding_confirmation = true;
    state.funding_tx_broadcast = true;
    state.ephemeral_config.pre_broadcast_jit = true;
    state.pre_broadcast_jit_payment_hash = Some([7u8; 32].into());
    state.pre_broadcast_jit_authorized = true;
    state.funding_tx_confirmed_at = None;
    let actor = ChannelActor::new(
        state.local_pubkey,
        state.remote_pubkey,
        network.clone(),
        store,
        None,
    );
    actor
        .handle_event(
            &myself,
            &mut state,
            ChannelEvent::FundingTransactionConfirmed(H256::default(), 0, 1234),
        )
        .await
        .expect("funding confirmation");
    assert!(!state.ephemeral_config.pre_broadcast_jit);
    assert!(!state.is_unauthorized_pre_broadcast_jit());
    assert!(state.funding_tx_confirmed_at.is_some());
    myself.stop(None);
    let _ = channel_task.await;
    network.stop(None);
    let _ = task.await;
}

#[tokio::test]
async fn test_non_mpp_jit_credit_reserved_even_with_mpp_record() {
    use crate::invoice::{Currency, InvoiceBuilder, InvoiceStore};
    use fiber_types::{
        BasicMppPaymentData, PaymentCustomRecords, PaymentHopData, PaymentOnionPacket,
        PeeledPaymentOnionPacket,
    };

    let (store, _dir) = crate::tests::test_utils::generate_store();
    let (network, task) = Actor::spawn(None, PaymentNoticeCounter, ()).await.unwrap();
    let mut state =
        channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
    state.network = Some(network.clone().into());
    state.state = ChannelState::AwaitingTxSignatures(AwaitingTxSignaturesFlags::empty());
    store.insert_channel_actor_state(state.clone());
    state.state = ChannelState::ChannelReady;
    state.is_acceptor = true;
    state.jit_reserve_credit_remaining = 10_200_000_000;
    state.awaiting_funding_confirmation = true;
    let lsp_pubkey = state.remote_pubkey;
    let receiver_sk = crate::gen_rand_fiber_private_key();
    let preimage_1 = crate::gen_rand_sha256_hash();
    let hash_1 = Hash256::from(ckb_hash::blake2b_256(preimage_1));
    let preimage_2 = crate::gen_rand_sha256_hash();
    let hash_2 = Hash256::from(ckb_hash::blake2b_256(preimage_2));
    for (p, h) in [(preimage_1, hash_1), (preimage_2, hash_2)] {
        let inv = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(11_000_000_000))
            .payment_hash(h)
            .trampoline_route_hint(lsp_pubkey.into())
            .allow_trampoline_routing(true)
            .build_with_sign(|digest| {
                secp256k1::SECP256K1.sign_ecdsa_recoverable(digest, &receiver_sk.0)
            })
            .unwrap();
        store.insert_invoice(inv, Some(p)).unwrap();
    }
    let expiry = crate::now_timestamp_as_millis_u64() + 100_000_000;
    let make_tlc = |id: u64, hash: Hash256| TlcInfo {
        status: TlcStatus::Inbound(InboundTlcStatus::Committed),
        tlc_id: TLCId::Received(id),
        amount: 800_000_000,
        payment_hash: hash,
        total_amount: None,
        payment_secret: None,
        attempt_id: None,
        expiry,
        hash_algorithm: HashAlgorithm::CkbHash,
        onion_packet: None,
        shared_secret: [0u8; 32],
        is_trampoline_hop: false,
        created_at: CommitmentNumbers::default(),
        removed_reason: None,
        forwarding_tlc: None,
        removed_confirmed_at: None,
        applied_flags: AppliedFlags::empty(),
        upstream_tlc_key: None,
    };
    let make_peeled = |amt: u128| {
        let mut records = PaymentCustomRecords::default();
        BasicMppPaymentData::new([5u8; 32].into(), 11_000_000_000).write(&mut records);
        PeeledPaymentOnionPacket {
            current: PaymentHopData {
                amount: amt,
                expiry,
                funding_tx_hash: Hash256::default(),
                next_hop: None,
                hash_algorithm: HashAlgorithm::CkbHash,
                custom_records: Some(records),
                ..Default::default()
            }
            .into(),
            next: None::<PaymentOnionPacket>,
            shared_secret: [0u8; 32],
        }
    };
    let tlc_1 = make_tlc(0, hash_1);
    let tlc_2 = make_tlc(1, hash_2);
    state.tlc_state.received_tlcs.tlcs.push(tlc_1.clone());
    let actor = ChannelActor::new(
        state.local_pubkey,
        state.remote_pubkey,
        network.clone(),
        store.clone(),
        None,
    );
    actor
        .apply_add_tlc_operation_with_peeled_onion_packet(
            &mut state,
            &tlc_1,
            make_peeled(tlc_1.amount),
        )
        .expect("first non-MPP TLC with BasicMppPaymentData should reserve credit");
    assert_eq!(state.jit_credit_reserved_tlc, Some((0, hash_1)));

    // Second concurrent non-MPP TLC cannot reuse the already-reserved credit.
    state.tlc_state.received_tlcs.tlcs.push(tlc_2.clone());
    let err = actor
        .apply_add_tlc_operation_with_peeled_onion_packet(
            &mut state,
            &tlc_2,
            make_peeled(tlc_2.amount),
        )
        .expect_err("second concurrent non-MPP TLC must not multi-spend reserved credit");
    assert!(
        matches!(
            err,
            ProcessingChannelError::FinalIncorrectHTLCAmount
                | ProcessingChannelError::FinalIncorrectMPPInfo(_)
                | ProcessingChannelError::InvalidState(_)
        ),
        "unexpected error rejecting second concurrent non-MPP TLC: {err:?}"
    );

    // Once credit is exhausted, remove_tlc_update must refuse fulfilling an underpaid non-MPP TLC.
    state.jit_reserve_credit_remaining = 0;
    state.jit_credit_reserved_tlc = None;
    let err = actor
        .remove_tlc_update(
            &mut state,
            RemoveTlcCommand {
                id: 1,
                reason: RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
                    payment_preimage: preimage_2,
                }),
            },
        )
        .expect_err("underpaid non-MPP TLC fulfill must fail without remaining credit");
    assert!(
        err.to_string()
            .contains("without available JIT reserve credit"),
        "unexpected error: {err}"
    );
    network.stop(None);
    let _ = task.await;
}

#[tokio::test]
async fn test_acceptor_funding_tx_broadcast_flag_on_sign_and_restore() {
    use ckb_types::packed::{Bytes, CellInput, OutPoint, Transaction};

    let (store, _dir) = crate::tests::test_utils::generate_store();
    let (network, task) = Actor::spawn(None, PaymentNoticeCounter, ()).await.unwrap();
    let mut state =
        channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
    state.is_acceptor = true;
    state.funding_tx_broadcast = false;
    state.state = ChannelState::AwaitingTxSignatures(AwaitingTxSignaturesFlags::empty());

    // Incomplete placeholder tx (receiver sends 0-input TxSignatures first).
    let placeholder_raw = ckb_types::packed::WitnessArgs::new_builder()
        .lock(Some(ckb_types::bytes::Bytes::from(vec![0u8; 65])).pack())
        .build()
        .as_bytes();
    assert!(crate::ckb::is_secp_sighash_placeholder_witness(
        &placeholder_raw
    ));
    let placeholder_wit: Bytes = placeholder_raw.pack();
    let incomplete_tx = Transaction::default()
        .as_advanced_builder()
        .input(
            CellInput::new_builder()
                .previous_output(OutPoint::default())
                .build(),
        )
        .witness(placeholder_wit)
        .build()
        .data();
    state
        .apply_funding_tx_signed(incomplete_tx.clone())
        .expect("apply incomplete tx");
    assert!(
        !state.funding_tx_broadcast,
        "receiver sending 0-input TxSignatures first must not mark funding_tx_broadcast"
    );

    // Once THEIR_TX_SIGNATURES_SENT is already set, apply_funding_tx_signed marks broadcast = true.
    let real_wit: Bytes = [0x42u8; 85].pack();
    let complete_tx = Transaction::default()
        .as_advanced_builder()
        .input(
            CellInput::new_builder()
                .previous_output(OutPoint::default())
                .build(),
        )
        .witness(real_wit)
        .build()
        .data();
    state.state =
        ChannelState::AwaitingTxSignatures(AwaitingTxSignaturesFlags::THEIR_TX_SIGNATURES_SENT);
    state.funding_tx_broadcast = false;
    state
        .apply_funding_tx_signed(complete_tx.clone())
        .expect("apply complete tx");
    assert!(
        state.funding_tx_broadcast,
        "apply_funding_tx_signed must mark funding_tx_broadcast once peer TxSignatures arrived or witnesses are complete"
    );

    // Post-broadcast TxSignatures must refuse overwriting complete funding witnesses even if funding_tx_broadcast is false.
    state.state = ChannelState::ChannelReady;
    state.funding_tx = Some(complete_tx);
    state.funding_tx_broadcast = false;
    state.funding_tx_confirmed_at = None;
    state.awaiting_funding_confirmation = true;
    state.session.own.number = INITIAL_COMMITMENT_NUMBER + 2;
    let dummy_nonce = musig2::SecNonce::build(crate::gen_rand_fiber_private_key().as_ref())
        .build()
        .public_nonce();
    state.session.incoming = Some(fiber_types::IncomingCommitmentV2 {
        request: Default::default(),
        funding: fiber_types::SigningNonceV2 {
            seed: [0u8; 32],
            channel_id: state.id,
            owner: state.local_pubkey,
            number: INITIAL_COMMITMENT_NUMBER + 1,
            purpose: fiber_types::NoncePurposeV2::Commitment,
            public_nonce: dummy_nonce,
            context: None,
            signature: None,
        },
        revocation: None,
        revocation_context: None,
        transaction: Transaction::default(),
        settlement: fiber_types::SettlementData {
            local_amount: 0,
            remote_amount: 0,
            tlcs: Vec::new(),
        },
        response: None,
    });
    let (myself, channel_task) = Actor::spawn(None, NoticeChannelMailbox, ()).await.unwrap();
    let actor = ChannelActor::new(
        state.local_pubkey,
        state.remote_pubkey,
        network.clone(),
        store,
        None,
    );
    let channel_id = state.id;
    let overwrite_err = actor
        .handle_peer_message(
            &myself,
            &mut state,
            FiberChannelMessage::TxSignatures(TxSignatures {
                channel_id,
                witnesses: vec![vec![0x99u8; 85]],
            }),
        )
        .await
        .expect_err("must refuse overwriting already-complete funding witnesses");
    assert!(
        overwrite_err
            .to_string()
            .contains("Refusing to overwrite already-complete funding witnesses"),
        "unexpected overwrite error: {overwrite_err}"
    );
    myself.stop(None);
    let _ = channel_task.await;
    network.stop(None);
    let _ = task.await;
}

#[tokio::test]
async fn test_final_hop_jit_credit_accepts_partial_deduction() {
    use crate::fiber::types::TrampolineHopPayload;
    use crate::invoice::{Currency, InvoiceBuilder, InvoiceStore};
    use fiber_types::{PaymentHopData, PaymentOnionPacket, PeeledPaymentOnionPacket};

    let (store, _dir) = crate::tests::test_utils::generate_store();
    let (network, task) = Actor::spawn(None, PaymentNoticeCounter, ()).await.unwrap();
    let mut state =
        channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
    state.state = ChannelState::ChannelReady;
    state.is_acceptor = true;
    state.jit_reserve_credit_remaining = 10_200_000_000; // reserve (100 CKB) + open_fee (2 CKB)
    state.awaiting_funding_confirmation = true;

    let final_amount = 15_000_000_000u128; // 150 CKB
    let delivered_amount = 5_000_000_000u128; // LSP carved only 100 CKB reserve (open fee waived)
    let receiver_sk = crate::gen_rand_fiber_private_key();
    let preimage = crate::gen_rand_sha256_hash();
    let payment_hash = Hash256::from(ckb_hash::blake2b_256(preimage));
    let inv = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(final_amount))
        .payment_hash(payment_hash)
        .trampoline_route_hint(state.remote_pubkey.into())
        .allow_trampoline_routing(true)
        .build_with_sign(|digest| {
            secp256k1::SECP256K1.sign_ecdsa_recoverable(digest, &receiver_sk.0)
        })
        .unwrap();
    store.insert_invoice(inv.clone(), Some(preimage)).unwrap();

    let expiry = crate::now_timestamp_as_millis_u64() + 100_000_000;
    let add_tlc = TlcInfo {
        status: TlcStatus::Inbound(InboundTlcStatus::Committed),
        tlc_id: TLCId::Received(0),
        amount: delivered_amount,
        payment_hash,
        total_amount: None,
        payment_secret: None,
        attempt_id: None,
        expiry,
        hash_algorithm: HashAlgorithm::CkbHash,
        onion_packet: None,
        shared_secret: [0u8; 32],
        is_trampoline_hop: false,
        created_at: CommitmentNumbers::default(),
        removed_reason: None,
        forwarding_tlc: None,
        removed_confirmed_at: None,
        applied_flags: AppliedFlags::empty(),
        upstream_tlc_key: None,
    };
    state.tlc_state.received_tlcs.tlcs.push(add_tlc.clone());
    let peeled = PeeledPaymentOnionPacket {
        current: PaymentHopData {
            amount: delivered_amount,
            expiry,
            funding_tx_hash: Hash256::default(),
            next_hop: None,
            hash_algorithm: HashAlgorithm::CkbHash,
            ..Default::default()
        }
        .into(),
        next: None::<PaymentOnionPacket>,
        shared_secret: [0u8; 32],
    };
    let actor = ChannelActor::new(
        state.local_pubkey,
        state.remote_pubkey,
        network.clone(),
        store,
        None,
    );
    let inner = TrampolineHopPayload::Final {
        final_amount,
        final_tlc_expiry_delta: MIN_TLC_EXPIRY_DELTA,
        payment_preimage: None,
        custom_records: None,
    };
    let res = actor.apply_final_hop_tlc_onion_packet(
        &mut state,
        &add_tlc,
        &Some(inv),
        &peeled,
        Some(inner),
    );
    assert!(
        res.is_ok(),
        "partial carve-out strictly between final_amount - jit_credit and final_amount must succeed: {res:?}"
    );
    assert_eq!(state.jit_credit_reserved_tlc, Some((0, payment_hash)));
    network.stop(None);
    let _ = task.await;
}

#[tokio::test]
async fn test_remove_tlc_fulfill_allows_forwarded_and_trampoline_tlc_colliding_with_local_invoice()
{
    use crate::invoice::{Currency, InvoiceBuilder};

    let (store, _dir) = crate::tests::test_utils::generate_store();
    let (network, task) = Actor::spawn(None, PaymentNoticeCounter, ()).await.unwrap();
    let mut state =
        channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
    state.state = ChannelState::ChannelReady;
    state.is_acceptor = true;

    let receiver_sk = crate::gen_rand_fiber_private_key();
    let preimage = crate::gen_rand_sha256_hash();
    let payment_hash = Hash256::from(ckb_hash::blake2b_256(preimage));
    let inv = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(10_000_000_000))
        .payment_hash(payment_hash)
        .trampoline_route_hint(state.remote_pubkey.into())
        .allow_trampoline_routing(true)
        .build_with_sign(|digest| {
            secp256k1::SECP256K1.sign_ecdsa_recoverable(digest, &receiver_sk.0)
        })
        .unwrap();
    store.insert_invoice(inv, Some(preimage)).unwrap();

    let expiry = crate::now_timestamp_as_millis_u64() + 100_000_000;
    let base_tlc = |id: u64, forwarding_tlc| TlcInfo {
        status: TlcStatus::Inbound(InboundTlcStatus::Committed),
        tlc_id: TLCId::Received(id),
        amount: 5_000_000_000,
        payment_hash,
        total_amount: None,
        payment_secret: None,
        attempt_id: None,
        expiry,
        hash_algorithm: HashAlgorithm::CkbHash,
        onion_packet: None,
        shared_secret: [0u8; 32],
        is_trampoline_hop: false,
        created_at: CommitmentNumbers::default(),
        removed_reason: None,
        forwarding_tlc,
        removed_confirmed_at: None,
        applied_flags: AppliedFlags::empty(),
        upstream_tlc_key: None,
    };
    state
        .tlc_state
        .received_tlcs
        .tlcs
        .push(base_tlc(0, Some((crate::gen_rand_sha256_hash(), 42))));
    state.tlc_state.received_tlcs.tlcs.push(base_tlc(1, None));
    state
        .waiting_forward_tlc_tasks
        .insert(TLCId::Received(1), [0u8; 32]);
    state.tlc_state.received_tlcs.tlcs.push(base_tlc(2, None));

    let actor = ChannelActor::new(
        state.local_pubkey,
        state.remote_pubkey,
        network.clone(),
        store,
        None,
    );

    // Forwarded TLC colliding with local non-MPP invoice must succeed.
    assert!(actor
        .remove_tlc_update(
            &mut state,
            RemoveTlcCommand {
                id: 0,
                reason: RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
                    payment_preimage: preimage,
                }),
            },
        )
        .is_ok());

    // Trampoline/waiting-forward TLC colliding with local non-MPP invoice must succeed.
    assert!(actor
        .remove_tlc_update(
            &mut state,
            RemoveTlcCommand {
                id: 1,
                reason: RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
                    payment_preimage: preimage,
                }),
            },
        )
        .is_ok());

    // Locally settled underpaid non-MPP TLC without credit must still be rejected.
    let err = actor
        .remove_tlc_update(
            &mut state,
            RemoveTlcCommand {
                id: 2,
                reason: RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
                    payment_preimage: preimage,
                }),
            },
        )
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("Refusing to fulfill underpaid non-MPP TLC"),
        "unexpected error: {err}"
    );

    network.stop(None);
    let _ = task.await;
}

#[tokio::test]
async fn test_acceptor_tx_signatures_in_awaiting_tx_signatures_sets_broadcast_and_blocks_tx_abort()
{
    let (store, _dir) = crate::tests::test_utils::generate_store();
    let (network, task) = Actor::spawn(None, PaymentNoticeCounter, ()).await.unwrap();
    let mut state =
        channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
    state.is_acceptor = true;
    state.to_local_amount = 0;
    state.to_remote_amount = 5_000_000_000;
    state.local_funding_inputs_added = false;
    state.awaiting_funding_confirmation = true;
    state.funding_tx_broadcast = false;
    state.funding_tx_confirmed_at = None;
    state.jit_reserve_credit_remaining = 10_000_000_000;
    state.state =
        ChannelState::AwaitingTxSignatures(AwaitingTxSignaturesFlags::OUR_TX_SIGNATURES_SENT);
    state.session.own.owner = state.local_channel_public_keys.funding_pubkey;
    state.session.own.purpose = fiber_types::NoncePurposeV2::Commitment;

    let input = ckb_types::packed::CellInput::new_builder()
        .previous_output(ckb_types::packed::OutPoint::default())
        .build();
    let tx = ckb_types::core::TransactionBuilder::default()
        .input(input)
        .witness([0x55u8; 85].pack())
        .build()
        .data();
    state.funding_tx = Some(tx);
    store.insert_channel_actor_state_for_test(state.clone());

    let actor = ChannelActor::new(
        state.local_pubkey,
        state.remote_pubkey,
        network.clone(),
        store.clone(),
        None,
    );
    let (sink, sink_handle) = Actor::spawn(None, PaymentNoticeCounter, ()).await.unwrap();
    let _ = &sink;

    let (ch_sink, ch_sink_handle) = {
        struct SinkChannel;
        #[async_trait::async_trait]
        impl Actor for SinkChannel {
            type Msg = ChannelActorMessage;
            type State = ();
            type Arguments = ();
            async fn pre_start(
                &self,
                _: ActorRef<Self::Msg>,
                _: (),
            ) -> Result<(), ractor::ActorProcessingErr> {
                Ok(())
            }
            async fn handle(
                &self,
                _: ActorRef<Self::Msg>,
                _: Self::Msg,
                _: &mut (),
            ) -> Result<(), ractor::ActorProcessingErr> {
                Ok(())
            }
        }
        Actor::spawn(None, SinkChannel, ()).await.unwrap()
    };

    let channel_id = state.id;
    actor
        .handle_peer_message(
            &ch_sink,
            &mut state,
            FiberChannelMessage::TxSignatures(TxSignatures {
                channel_id,
                witnesses: vec![vec![0x99u8; 85]],
            }),
        )
        .await
        .expect("accept complete TxSignatures in AwaitingTxSignatures");
    assert!(state.funding_tx_broadcast);
    assert!(matches!(state.state, ChannelState::AwaitingChannelReady(_)));

    let abort_err = actor
        .handle_peer_message(
            &ch_sink,
            &mut state,
            FiberChannelMessage::TxAbort(TxAbort {
                channel_id,
                message: b"late abort".to_vec(),
            }),
        )
        .await;
    assert!(
        !matches!(state.state, ChannelState::Closed(_)),
        "TxAbort must not abort an already-broadcast channel (err={abort_err:?})"
    );
    assert!(state.jit_reserve_credit_remaining > 0);

    ch_sink.stop(None);
    let _ = ch_sink_handle.await;
    sink.stop(None);
    let _ = sink_handle.await;
    network.stop(None);
    let _ = task.await;
}

#[tokio::test]
async fn test_funding_confirmed_on_closed_channel_reconciles_onchain_settled_credit() {
    let (store, _dir) = crate::tests::test_utils::generate_store();
    let (network, task) = Actor::spawn(None, PaymentNoticeCounter, ()).await.unwrap();
    let mut state =
        channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
    state.is_acceptor = true;
    state.state = ChannelState::Closed(CloseFlags::UNCOOPERATIVE_LOCAL);
    state.awaiting_funding_confirmation = true;
    state.funding_tx_confirmed_at = None;
    let payment_hash = crate::gen_rand_sha256_hash();
    state.jit_reserve_credit_remaining = 10_000_000_000;
    state.jit_credit_reserved_tlc = Some((0, payment_hash));
    state.jit_applied_credit = Some((0, payment_hash, 10_000_000_000));
    store.insert_channel_actor_state_for_test(state.clone());

    // Simulate SettleOnChainFulfilledInvoiceCommand having already cleared the credit
    // while keeping the record solely because awaiting_funding_confirmation was still true.
    store.insert_jit_reserve_credit(fiber_types::PersistedJitReserveCredit {
        channel_id: state.id,
        reserve_credit_remaining: 0,
        awaiting_funding_confirmation: true,
        reserved_tlc: None,
        applied_credit: None,
    });

    let actor = ChannelActor::new(
        state.local_pubkey,
        state.remote_pubkey,
        network.clone(),
        store.clone(),
        None,
    );
    let (ch_sink, ch_sink_handle) = {
        struct SinkChannel;
        #[async_trait::async_trait]
        impl Actor for SinkChannel {
            type Msg = ChannelActorMessage;
            type State = ();
            type Arguments = ();
            async fn pre_start(
                &self,
                _: ActorRef<Self::Msg>,
                _: (),
            ) -> Result<(), ractor::ActorProcessingErr> {
                Ok(())
            }
            async fn handle(
                &self,
                _: ActorRef<Self::Msg>,
                _: Self::Msg,
                _: &mut (),
            ) -> Result<(), ractor::ActorProcessingErr> {
                Ok(())
            }
        }
        Actor::spawn(None, SinkChannel, ()).await.unwrap()
    };

    actor
        .handle_event(
            &ch_sink,
            &mut state,
            ChannelEvent::FundingTransactionConfirmed(H256::default(), 0, 1),
        )
        .await
        .expect("handle FundingTransactionConfirmed on Closed channel");

    assert_eq!(state.jit_reserve_credit_remaining, 0);
    assert_eq!(state.jit_credit_reserved_tlc, None);
    assert_eq!(state.jit_applied_credit, None);
    assert!(
        store.get_jit_reserve_credit(&state.id).is_none(),
        "stale consumed credit must not be resurrected on disk"
    );

    ch_sink.stop(None);
    let _ = ch_sink_handle.await;
    network.stop(None);
    let _ = task.await;
}

#[tokio::test]
async fn test_acceptor_tx_abort_blocked_with_active_tlc_and_allowed_after_fail() {
    let (store, _dir) = crate::tests::test_utils::generate_store();
    let (network, task) = Actor::spawn(None, PaymentNoticeCounter, ()).await.unwrap();
    let mut state =
        channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
    state.is_acceptor = true;
    state.to_local_amount = 0;
    state.local_funding_inputs_added = false;
    state.awaiting_funding_confirmation = true;
    state.funding_tx_confirmed_at = None;
    state.jit_reserve_credit_remaining = 10_000_000_000;
    state.state = ChannelState::ChannelReady;
    let payment_hash = crate::gen_rand_sha256_hash();
    state.tlc_state.received_tlcs.tlcs.push(TlcInfo {
        status: TlcStatus::Inbound(InboundTlcStatus::Committed),
        tlc_id: TLCId::Received(0),
        amount: 1_000_000_000,
        payment_hash,
        total_amount: None,
        payment_secret: None,
        attempt_id: None,
        expiry: u64::MAX,
        hash_algorithm: HashAlgorithm::CkbHash,
        onion_packet: None,
        shared_secret: [0u8; 32],
        is_trampoline_hop: false,
        created_at: CommitmentNumbers::default(),
        removed_reason: None,
        forwarding_tlc: None,
        removed_confirmed_at: None,
        applied_flags: AppliedFlags::empty(),
        upstream_tlc_key: None,
    });
    store.insert_channel_actor_state_for_test(state.clone());

    let actor = ChannelActor::new(
        state.local_pubkey,
        state.remote_pubkey,
        network.clone(),
        store.clone(),
        None,
    );
    let (ch_sink, ch_sink_handle) = {
        struct SinkChannel;
        #[async_trait::async_trait]
        impl Actor for SinkChannel {
            type Msg = ChannelActorMessage;
            type State = ();
            type Arguments = ();
            async fn pre_start(
                &self,
                _: ActorRef<Self::Msg>,
                _: (),
            ) -> Result<(), ractor::ActorProcessingErr> {
                Ok(())
            }
            async fn handle(
                &self,
                _: ActorRef<Self::Msg>,
                _: Self::Msg,
                _: &mut (),
            ) -> Result<(), ractor::ActorProcessingErr> {
                Ok(())
            }
        }
        Actor::spawn(None, SinkChannel, ()).await.unwrap()
    };

    let channel_id = state.id;
    actor
        .handle_peer_message(
            &ch_sink,
            &mut state,
            FiberChannelMessage::TxAbort(TxAbort {
                channel_id,
                message: b"premature abort".to_vec(),
            }),
        )
        .await
        .expect("TxAbort handled cleanly");
    assert_eq!(
        state.state,
        ChannelState::ChannelReady,
        "TxAbort must not abort 0-conf channel while a received TLC is active"
    );

    // Once the TLC is failed and credit reservation is cleared, TxAbort may abort.
    state.tlc_state.received_tlcs.tlcs[0].removed_reason = Some(RemoveTlcReason::RemoveTlcFail(
        TlcErrPacket::new(TlcErr::new(TlcErrorCode::TemporaryNodeFailure), &[0u8; 32]),
    ));
    state.jit_credit_reserved_tlc = None;
    actor
        .handle_peer_message(
            &ch_sink,
            &mut state,
            FiberChannelMessage::TxAbort(TxAbort {
                channel_id,
                message: b"abort after fail".to_vec(),
            }),
        )
        .await
        .expect("TxAbort after fail handled cleanly");
    assert_eq!(
        state.state,
        ChannelState::Closed(CloseFlags::FUNDING_ABORTED),
        "TxAbort should abort 0-conf channel once all received TLCs failed"
    );

    ch_sink.stop(None);
    let _ = ch_sink_handle.await;
    network.stop(None);
    let _ = task.await;
}

#[tokio::test]
async fn test_enter_pre_broadcast_jit_ready_is_idempotent_and_preserves_auth() {
    let (store, _dir) = crate::tests::test_utils::generate_store();
    let (network, task) = Actor::spawn(None, PaymentNoticeCounter, ()).await.unwrap();
    let mut state =
        channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
    let payment_hash: Hash256 = [9u8; 32].into();
    state.state = ChannelState::AwaitingChannelReady(AwaitingChannelReadyFlags::OUR_CHANNEL_READY);
    state.pre_broadcast_jit_payment_hash = Some(payment_hash);
    state.pre_broadcast_jit_authorized = true;
    state.funding_tx_broadcast = true;
    store.insert_pre_broadcast_jit(fiber_types::PersistedPreBroadcastJit {
        channel_id: state.id,
        peer: state.remote_pubkey,
        payment_hash,
        reserve_ckb: 100,
        broadcast_authorized: true,
        broadcast_started: true,
        open_fee_carve_out: 50,
    });
    let (myself, channel_task) = Actor::spawn(None, PaymentNoticeCounter, ()).await.unwrap();
    let _ = &myself;
    struct SinkChannel;
    #[async_trait::async_trait]
    impl Actor for SinkChannel {
        type Msg = ChannelActorMessage;
        type State = ();
        type Arguments = ();
        async fn pre_start(
            &self,
            _: ActorRef<Self::Msg>,
            _: (),
        ) -> Result<(), ractor::ActorProcessingErr> {
            Ok(())
        }
        async fn handle(
            &self,
            _: ActorRef<Self::Msg>,
            _: Self::Msg,
            _: &mut (),
        ) -> Result<(), ractor::ActorProcessingErr> {
            Ok(())
        }
    }
    let (ch_sink, ch_sink_handle) = Actor::spawn(None, SinkChannel, ()).await.unwrap();
    let actor = ChannelActor::new(
        state.local_pubkey,
        state.remote_pubkey,
        network.clone(),
        store.clone(),
        None,
    );
    let (reply, rx) = oneshot::channel();
    actor
        .handle_command(
            &ch_sink,
            &mut state,
            ChannelCommand::EnterPreBroadcastJitReady {
                payment_hash,
                reserve_ckb: 100,
                reply: reply.into(),
            },
        )
        .await
        .expect("idempotent EnterPreBroadcastJitReady should succeed");
    assert!(rx.await.unwrap().is_ok());
    let persisted = store.get_pre_broadcast_jit(&state.id).expect("record kept");
    assert!(persisted.broadcast_authorized);
    assert!(persisted.broadcast_started);
    assert_eq!(persisted.open_fee_carve_out, 50);
    assert!(state.pre_broadcast_jit_authorized);
    assert!(state.funding_tx_broadcast);

    ch_sink.stop(None);
    let _ = ch_sink_handle.await;
    myself.stop(None);
    let _ = channel_task.await;
    network.stop(None);
    let _ = task.await;
}

#[test]
fn test_apply_funding_tx_signed_accepts_stale_when_pre_broadcast_authorized() {
    let mut state =
        channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
    state.state = ChannelState::Stale;
    state.pre_broadcast_jit_authorized = true;
    state.funding_tx_confirmed_at = None;
    state.funding_tx_broadcast = false;
    let tx = ckb_types::core::TransactionBuilder::default()
        .build()
        .data();
    state
        .apply_funding_tx_signed(tx)
        .expect("Stale authorized pre-broadcast channel must accept FundingTxSigned");
    assert!(state.funding_tx_broadcast);
}

#[tokio::test]
async fn test_late_tx_signatures_in_shutting_down_after_confirmation_ok() {
    let (store, _dir) = crate::tests::test_utils::generate_store();
    let (network, task) = Actor::spawn(None, PaymentNoticeCounter, ()).await.unwrap();
    let mut state =
        channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
    state.is_acceptor = true;
    state.funding_tx_confirmed_at = Some((H256::default(), 0, 10));
    state.state = ChannelState::ShuttingDown(ShuttingDownFlags::empty());
    let actor = ChannelActor::new(
        state.local_pubkey,
        state.remote_pubkey,
        network.clone(),
        store,
        None,
    );
    struct SinkChannel;
    #[async_trait::async_trait]
    impl Actor for SinkChannel {
        type Msg = ChannelActorMessage;
        type State = ();
        type Arguments = ();
        async fn pre_start(
            &self,
            _: ActorRef<Self::Msg>,
            _: (),
        ) -> Result<(), ractor::ActorProcessingErr> {
            Ok(())
        }
        async fn handle(
            &self,
            _: ActorRef<Self::Msg>,
            _: Self::Msg,
            _: &mut (),
        ) -> Result<(), ractor::ActorProcessingErr> {
            Ok(())
        }
    }
    let (ch_sink, ch_sink_handle) = Actor::spawn(None, SinkChannel, ()).await.unwrap();
    let channel_id = state.id;
    let res = actor
        .handle_peer_message(
            &ch_sink,
            &mut state,
            FiberChannelMessage::TxSignatures(TxSignatures {
                channel_id,
                witnesses: vec![vec![0x11u8; 85]],
            }),
        )
        .await;
    assert!(
        res.is_ok(),
        "late TxSignatures in ShuttingDown after confirm must return Ok: {res:?}"
    );
    ch_sink.stop(None);
    let _ = ch_sink_handle.await;
    network.stop(None);
    let _ = task.await;
}
