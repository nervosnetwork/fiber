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

#[tokio::test]
async fn test_check_normal_forward_tlc_enforces_inbound_commitment_delay_floor() {
    let (store, _dir) = crate::tests::test_utils::generate_store();
    let (network, task) = Actor::spawn(None, PaymentNoticeCounter, ()).await.unwrap();

    let mut inbound =
        channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
    inbound.id = Hash256::from([0x11; 32]);
    inbound.state = ChannelState::ChannelReady;
    inbound.commitment_delay_epoch = EpochNumberWithFraction::new(10, 0, 1).full_value();
    let inbound_delay = tlc_expiry_delay(&EpochNumberWithFraction::new(10, 0, 1));

    let mut outbound =
        channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
    outbound.id = Hash256::from([0x22; 32]);
    outbound.state = ChannelState::ChannelReady;
    outbound.local_tlc_info.tlc_expiry_delta = 1_000;
    assert!(
        inbound_delay > outbound.local_tlc_info.tlc_expiry_delta,
        "test requires inbound_delay ({inbound_delay}) > outbound tlc_expiry_delta"
    );

    let payment_hash = Hash256::from([0x33; 32]);
    let outbound_expiry = 1_000_000u64;
    let inbound_tlc_id = 7u64;
    inbound.tlc_state.received_tlcs.tlcs.push(TlcInfo {
        status: TlcStatus::Inbound(InboundTlcStatus::Committed),
        tlc_id: TLCId::Received(inbound_tlc_id),
        amount: 100,
        payment_hash,
        total_amount: None,
        payment_secret: None,
        attempt_id: None,
        expiry: outbound_expiry + outbound.local_tlc_info.tlc_expiry_delta + 1,
        hash_algorithm: HashAlgorithm::CkbHash,
        onion_packet: None,
        shared_secret: [0; 32],
        is_trampoline_hop: false,
        created_at: fiber_types::CommitmentNumbers {
            local: 0,
            remote: 0,
        },
        removed_reason: None,
        forwarding_tlc: None,
        removed_confirmed_at: None,
        upstream_tlc_key: None,
        applied_flags: AppliedFlags::empty(),
    });
    store.insert_channel_actor_state_for_test(inbound.clone());

    let actor = ChannelActor::new(
        outbound.local_pubkey,
        outbound.remote_pubkey,
        network.clone(),
        store.clone(),
        None,
    );
    let command = AddTlcCommand {
        upstream_tlc_key: None,
        amount: 100,
        payment_hash,
        attempt_id: None,
        expiry: outbound_expiry,
        hash_algorithm: HashAlgorithm::CkbHash,
        onion_packet: None,
        shared_secret: [0; 32],
        is_trampoline_hop: false,
        previous_tlc: Some(PrevTlcInfo {
            prev_channel_id: inbound.id,
            prev_tlc_id: inbound_tlc_id,
            forwarding_fee: 0,
            shared_secret: Some([0; 32]),
        }),
    };

    let err = actor
        .check_normal_forward_tlc_consistent(&command, &outbound)
        .expect_err("must reject forward whose expiry gap is below inbound commitment_delay_epoch");
    assert!(
        matches!(err, ProcessingChannelError::IncorrectTlcExpiry),
        "expected IncorrectTlcExpiry, got {err:?}"
    );

    // Raising inbound expiry to meet `inbound_delay` must succeed.
    inbound.tlc_state.received_tlcs.tlcs[0].expiry = outbound_expiry + inbound_delay;
    store.insert_channel_actor_state_for_test(inbound);
    actor
        .check_normal_forward_tlc_consistent(&command, &outbound)
        .expect("expiry gap meeting inbound commitment_delay_epoch must succeed");

    network.stop(None);
    let _ = task.await;
}

#[tokio::test]
async fn test_apply_retryable_tlc_operations_persists_popped_failed_add_before_notifying_upstream()
{
    let (store, _dir) = crate::tests::test_utils::generate_store();
    let (network, task) = Actor::spawn(None, PaymentNoticeCounter, ()).await.unwrap();
    let (myself, channel_task) = Actor::spawn(None, NoticeChannelMailbox, ()).await.unwrap();

    let mut state =
        channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
    state.id = Hash256::from([0x44; 32]);
    state.state = ChannelState::ChannelReady;
    state.funding_tx = Some(ckb_types::packed::Transaction::default());
    state.to_local_amount = 10; // smaller than command.amount so add_tlc_update fails

    let command = AddTlcCommand {
        upstream_tlc_key: None,
        amount: 10_000,
        payment_hash: Hash256::from([0x45; 32]),
        attempt_id: None,
        expiry: 1_000_000,
        hash_algorithm: HashAlgorithm::CkbHash,
        onion_packet: None,
        shared_secret: [0; 32],
        is_trampoline_hop: false,
        previous_tlc: Some(PrevTlcInfo {
            prev_channel_id: Hash256::from([0x46; 32]),
            prev_tlc_id: 1,
            forwarding_fee: 0,
            shared_secret: Some([0; 32]),
        }),
    };
    state
        .retryable_tlc_operations
        .push_back(RetryableTlcOperation::AddTlc(command));
    store.insert_channel_actor_state_for_test(state.clone());

    let actor = ChannelActor::new(
        state.local_pubkey,
        state.remote_pubkey,
        network.clone(),
        store.clone(),
        None,
    );
    actor
        .apply_retryable_tlc_operations(&myself, &mut state, false)
        .await;

    let persisted = store
        .get_channel_actor_state(&state.id)
        .expect("persisted channel state");
    assert!(
        persisted.retryable_tlc_operations.is_empty(),
        "failed queued AddTlc must be persisted as popped before notifying upstream"
    );

    myself.stop(None);
    network.stop(None);
    let _ = channel_task.await;
    let _ = task.await;
}

#[tokio::test]
async fn test_handle_forward_tlc_result_avoids_full_store_scan_over_closed_channels() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    #[derive(Clone)]
    struct CountingStore {
        inner: crate::store::Store,
        full_scans: Arc<AtomicUsize>,
        actor_reads: Arc<AtomicUsize>,
    }

    impl ChannelActorStateStore for CountingStore {
        fn trampoline_payment_session_for_tlc(
            &self,
            payment_hash: Hash256,
            channel_id: Hash256,
            tlc_id: u64,
        ) -> Option<crate::fiber_types::PaymentSessionKey> {
            self.inner
                .trampoline_payment_session_for_tlc(payment_hash, channel_id, tlc_id)
        }
        fn get_ordinary_trampoline_context(
            &self,
            payment_hash: Hash256,
        ) -> Option<fiber_types::TrampolineContext> {
            self.inner.get_ordinary_trampoline_context(payment_hash)
        }
        fn get_channel_actor_state(&self, id: &Hash256) -> Option<ChannelActorState> {
            self.actor_reads.fetch_add(1, Ordering::Relaxed);
            self.inner.get_channel_actor_state(id)
        }
        fn insert_channel_actor_state(&self, state: ChannelActorState) {
            self.inner.insert_channel_actor_state(state)
        }
        fn move_channel_actor_state(&self, old_id: &Hash256, state: ChannelActorState) {
            self.inner.move_channel_actor_state(old_id, state)
        }
        fn delete_channel_actor_state(&self, id: &Hash256) {
            self.inner.delete_channel_actor_state(id)
        }
        fn get_channel_ids_by_pubkey(&self, pubkey: &Pubkey) -> Vec<Hash256> {
            self.inner.get_channel_ids_by_pubkey(pubkey)
        }
        fn get_channel_ids_by_payment_hash(&self, payment_hash: &Hash256) -> Vec<Hash256> {
            self.inner.get_channel_ids_by_payment_hash(payment_hash)
        }
        fn get_channel_states(
            &self,
            pubkey: Option<Pubkey>,
        ) -> Vec<(Pubkey, Hash256, ChannelState)> {
            if pubkey.is_none() {
                self.full_scans.fetch_add(1, Ordering::Relaxed);
            }
            self.inner.get_channel_states(pubkey)
        }
        fn get_channel_state_by_outpoint(&self, id: &OutPoint) -> Option<ChannelActorState> {
            self.inner.get_channel_state_by_outpoint(id)
        }
        fn get_all_channel_states(&self) -> Vec<ChannelActorState> {
            self.inner.get_all_channel_states()
        }
        fn insert_payment_custom_records(
            &self,
            payment_hash: &Hash256,
            custom_records: PaymentCustomRecords,
        ) {
            self.inner
                .insert_payment_custom_records(payment_hash, custom_records)
        }
        fn get_payment_custom_records(
            &self,
            payment_hash: &Hash256,
        ) -> Option<PaymentCustomRecords> {
            self.inner.get_payment_custom_records(payment_hash)
        }
        fn insert_payment_hold_tlc(&self, payment_hash: Hash256, hold_tlc: HoldTlc) {
            self.inner.insert_payment_hold_tlc(payment_hash, hold_tlc)
        }
        fn remove_payment_hold_tlc(
            &self,
            payment_hash: &Hash256,
            channel_id: &Hash256,
            tlc_id: u64,
        ) {
            self.inner
                .remove_payment_hold_tlc(payment_hash, channel_id, tlc_id)
        }
        fn get_payment_hold_tlcs(&self, payment_hash: Hash256) -> Vec<HoldTlc> {
            self.inner.get_payment_hold_tlcs(payment_hash)
        }
        fn get_node_hold_tlcs(&self) -> HashMap<Hash256, Vec<HoldTlc>> {
            self.inner.get_node_hold_tlcs()
        }
        fn get_onchain_tlc_settlement(
            &self,
            channel_id: &Hash256,
            tlc_id: TLCId,
            payment_hash: &Hash256,
        ) -> Option<OnChainTlcSettlement> {
            self.inner
                .get_onchain_tlc_settlement(channel_id, tlc_id, payment_hash)
        }
        fn store_shutdown_settlement_record(
            &self,
            channel_id: &Hash256,
            record: &ShutdownSettlementRecord,
        ) {
            self.inner
                .store_shutdown_settlement_record(channel_id, record)
        }
        fn get_shutdown_settlement_record(
            &self,
            channel_id: &Hash256,
        ) -> Option<ShutdownSettlementRecord> {
            self.inner.get_shutdown_settlement_record(channel_id)
        }
        fn delete_shutdown_settlement_record(&self, channel_id: &Hash256) {
            self.inner.delete_shutdown_settlement_record(channel_id)
        }
    }

    impl InvoiceStore for CountingStore {
        fn get_invoice(&self, id: &Hash256) -> Option<crate::invoice::CkbInvoice> {
            self.inner.get_invoice(id)
        }
        fn get_invoices_with_limit(
            &self,
            limit: usize,
            after: Option<Hash256>,
        ) -> Result<
            Vec<(crate::invoice::CkbInvoice, crate::invoice::CkbInvoiceStatus)>,
            crate::invoice::InvoiceError,
        > {
            self.inner.get_invoices_with_limit(limit, after)
        }
        fn insert_invoice(
            &self,
            invoice: crate::invoice::CkbInvoice,
            preimage: Option<Hash256>,
        ) -> Result<(), crate::invoice::InvoiceError> {
            self.inner.insert_invoice(invoice, preimage)
        }
        fn update_invoice_status(
            &self,
            id: &Hash256,
            status: crate::invoice::CkbInvoiceStatus,
        ) -> Result<(), crate::invoice::InvoiceError> {
            self.inner.update_invoice_status(id, status)
        }
        fn get_invoice_status(&self, id: &Hash256) -> Option<crate::invoice::CkbInvoiceStatus> {
            self.inner.get_invoice_status(id)
        }
    }

    impl PreimageStore for CountingStore {
        fn insert_preimage(&self, payment_hash: Hash256, preimage: Hash256) {
            self.inner.insert_preimage(payment_hash, preimage)
        }
        fn remove_preimage(&self, payment_hash: &Hash256) {
            self.inner.remove_preimage(payment_hash)
        }
        fn get_preimage(&self, payment_hash: &Hash256) -> Option<Hash256> {
            self.inner.get_preimage(payment_hash)
        }
    }

    let (raw_store, _dir) = crate::tests::test_utils::generate_store();
    let (network, task) = Actor::spawn(None, PaymentNoticeCounter, ()).await.unwrap();
    let (myself, channel_task) = Actor::spawn(None, NoticeChannelMailbox, ()).await.unwrap();

    // Populate 20 closed historical channels.
    for i in 1u8..=20 {
        let mut closed =
            channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
        closed.id = Hash256::from([i; 32]);
        closed.state = ChannelState::Closed(CloseFlags::COOPERATIVE);
        raw_store.insert_channel_actor_state_for_test(closed);
    }

    let payment_hash = Hash256::from([0x99; 32]);
    let mut upstream =
        channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
    upstream.id = Hash256::from([0x88; 32]);
    upstream.state = ChannelState::ChannelReady;
    upstream
        .waiting_forward_tlc_tasks
        .insert(TLCId::Received(5), [0x11; 32]);

    // Also insert one downstream channel with a queued AddTlc for this payment_hash.
    let mut downstream =
        channel_state_with_limits(ChannelConstraints::default(), ChannelConstraints::default());
    downstream.id = Hash256::from([0x77; 32]);
    downstream.state = ChannelState::ChannelReady;
    downstream
        .retryable_tlc_operations
        .push_back(RetryableTlcOperation::AddTlc(AddTlcCommand {
            upstream_tlc_key: None,
            amount: 100,
            payment_hash,
            attempt_id: None,
            expiry: 1_000_000,
            hash_algorithm: HashAlgorithm::CkbHash,
            onion_packet: None,
            shared_secret: [0; 32],
            is_trampoline_hop: false,
            previous_tlc: Some(PrevTlcInfo {
                prev_channel_id: upstream.id,
                prev_tlc_id: 5,
                forwarding_fee: 0,
                shared_secret: Some([0; 32]),
            }),
        }));
    raw_store.insert_channel_actor_state_for_test(downstream);

    let full_scans = Arc::new(AtomicUsize::new(0));
    let actor_reads = Arc::new(AtomicUsize::new(0));
    let counting = CountingStore {
        inner: raw_store,
        full_scans: Arc::clone(&full_scans),
        actor_reads: Arc::clone(&actor_reads),
    };
    let actor = ChannelActor::new(
        upstream.local_pubkey,
        upstream.remote_pubkey,
        network.clone(),
        counting,
        None,
    );

    let upstream_id = upstream.id;
    actor.handle_forward_tlc_result(
        &myself,
        &mut upstream,
        ForwardTlcResult {
            channel_id: upstream_id,
            tlc_id: 5,
            payment_hash,
            add_tlc_result: Err((
                ProcessingChannelError::InvalidParameter("transient".to_string()),
                TlcErr::new(TlcErrorCode::TemporaryChannelFailure),
            )),
        },
    );

    assert_eq!(
        full_scans.load(Ordering::Relaxed),
        0,
        "handle_forward_tlc_result hot path must not call get_channel_states(None)"
    );
    assert!(
        actor_reads.load(Ordering::Relaxed) <= 2,
        "handle_forward_tlc_result must not read closed historical channels (read {})",
        actor_reads.load(Ordering::Relaxed)
    );
    assert!(
        upstream
            .waiting_forward_tlc_tasks
            .contains_key(&TLCId::Received(5)),
        "queued downstream AddTlc must still be detected via payment_hash index"
    );

    myself.stop(None);
    network.stop(None);
    let _ = channel_task.await;
    let _ = task.await;
}
