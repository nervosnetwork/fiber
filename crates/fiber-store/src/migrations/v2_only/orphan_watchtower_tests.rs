use super::*;
use crate::migrations::drop_v1_channels;
use ckb_types::{core::TransactionBuilder, packed::CellInput};
use fiber_types_0100::{CommitDiff, CommitmentContractFeatures};

#[test]
fn selected_orphans_are_deleted_and_channels_archived_in_one_batch() {
    let (_dir, store) = database();
    let (channel, watch) = local_watchtower_pair(155);
    let id = archive_id(&channel);
    let key = [&[WATCHTOWER_CHANNEL_PREFIX], id.as_ref()].concat();
    let history = [&[WATCHTOWER_SUPERSEDED_SETTLEMENT_PREFIX], id.as_ref()].concat();
    let bytes = bincode::serialize(&watch).unwrap();
    let settlements = bincode::serialize(&vec![watch.local_settlement_data.clone()]).unwrap();
    store.put(&key, &bytes);
    store.put(&history, &settlements);
    let client = [&[WATCHTOWER_CHANNEL_PREFIX], &[3; 33][..], id.as_ref()].concat();
    let mut full_hash = watch.clone();
    full_hash.commitment_contract_features = CommitmentContractFeatures::ONCHAIN_FULL_PAYMENT_HASH;
    let client_bytes = bincode::serialize(&full_hash).unwrap();
    store.put(&client, &client_bytes);

    let before = snapshot(&store);
    assert!(migrate(&store)
        .unwrap_err()
        .to_string()
        .contains("Local V1 watchtower"));
    assert!(super::super::archive_v1_channels(&store, &[id], true).is_err());
    assert_eq!(
        drop_v1_channels(&store, &[id, id], false).unwrap()[0]
            .deleted_watchtower_keys
            .len(),
        2
    );
    assert!(drop_v1_channels(&store, &[id, fiber_types::Hash256::from([8; 32])], true).is_err());
    assert_eq!(snapshot(&store), before);
    let actor = v1_awaiting(158);
    let actor_key = actor_key(&actor.id);
    let actor_bytes = bincode::serialize(&actor).unwrap();
    store.put(&actor_key, &actor_bytes);
    let ids = [id, archive_id(&actor)];
    store.put(archive_key(&actor_key), b"conflict");
    let before = snapshot(&store);
    assert!(drop_v1_channels(&store, &ids, true)
        .unwrap_err()
        .contains("Conflicting V1 archive"));
    assert_eq!(snapshot(&store), before);
    store.delete(archive_key(&actor_key));

    let (other, watch) = local_watchtower_pair(159);
    let other_key = [&[WATCHTOWER_CHANNEL_PREFIX], other.id.as_ref()].concat();
    let other_bytes = bincode::serialize(&watch).unwrap();
    store.put(&other_key, &other_bytes);
    drop_v1_channels(&store, &ids, true).unwrap();
    assert_eq!(store.get(&other_key), Some(other_bytes));
    assert!(store.get(&actor_key).is_none());
    assert_eq!(store.get(archive_key(&actor_key)), Some(actor_bytes));
    for key in [key, history] {
        assert!(store.get(&key).is_none());
        assert!(store.get(archive_key(&key)).is_none());
    }
    assert_eq!(store.get(&client), Some(client_bytes));
    assert_eq!(
        store.get(MIGRATION_VERSION_KEY).unwrap(),
        RELEASED_VERSION.as_bytes()
    );
    assert!(migrate(&store).is_err());
    drop_v1_channels(&store, &[archive_id(&other)], true).unwrap();
    migrate(&store).unwrap();
}

#[test]
fn reject_non_v1_mismatched_and_still_linked_watchtowers() {
    let (_dir, store) = database();
    let (channel, mut watch) = local_watchtower_pair(156);
    let id = archive_id(&channel);
    let key = [&[WATCHTOWER_CHANNEL_PREFIX], id.as_ref()].concat();
    let check = |apply| {
        let before = snapshot(&store);
        assert!(drop_v1_channels(&store, &[id], apply).is_err());
        assert_eq!(snapshot(&store), before);
    };
    watch.commitment_contract_features = CommitmentContractFeatures::ONCHAIN_FULL_PAYMENT_HASH;
    store.put(&key, bincode::serialize(&watch).unwrap());
    check(true);
    watch.commitment_contract_features = CommitmentContractFeatures::LEGACY;
    watch.channel_id = [42; 32].into();
    store.put(&key, bincode::serialize(&watch).unwrap());
    check(true);
    watch.channel_id = channel.id;
    store.put(&key, bincode::serialize(&watch).unwrap());
    for (apply, linked, value) in [
        (
            true,
            archive_key(&actor_key(&id)),
            bincode::serialize(&channel).unwrap(),
        ),
        (
            false,
            [
                &[PUBKEY_CHANNEL_ID_PREFIX],
                channel.remote_pubkey.serialize().as_slice(),
                id.as_ref(),
            ]
            .concat(),
            bincode::serialize(&channel.state).unwrap(),
        ),
    ] {
        store.put(&linked, value);
        check(apply);
        store.delete(linked);
    }
}

#[test]
fn failed_open_replay_is_evidence_not_an_archive_target() {
    let (_dir, store) = database();
    let (channel, watch) = local_watchtower_pair(157);
    let id = archive_id(&channel);
    store.put(
        [&[WATCHTOWER_CHANNEL_PREFIX], id.as_ref()].concat(),
        bincode::serialize(&watch).unwrap(),
    );
    let diff_key = [&[super::super::PENDING_COMMIT_DIFF_PREFIX], id.as_ref()].concat();
    let outpoint = OutPoint::new([0x33; 32].into(), 0);
    let index_key = [&[CHANNEL_OUTPOINT_CHANNEL_ID_PREFIX], outpoint.as_slice()].concat();
    let diff = CommitDiff {
        version: fiber_types_0100::CURRENT_COMMIT_DIFF_VERSION,
        channel_id: channel.id,
        local_commitment_number_at_send: 0,
        remote_commitment_number_at_send: 0,
        commit_tx: TransactionBuilder::default()
            .input(CellInput::new(outpoint, 0))
            .build()
            .data(),
        replay_updates: vec![],
        commitment_signed_template: None,
        replay_order_hint: None,
        created_at_ms: 0,
    };
    let diff_bytes = bincode::serialize(&diff).unwrap();
    store.put(&diff_key, &diff_bytes);
    assert!(drop_v1_channels(&store, &[id], false)
        .unwrap_err()
        .contains("unresolved commitment"));
    let open_key = [&[CHANNEL_OPEN_RECORD_PREFIX], id.as_ref()].concat();
    let mut opening = OldChannelOpenRecord::samples(157).remove(0);
    opening.channel_id = channel.id;
    opening.commitment_contract_features = CommitmentContractFeatures::LEGACY;
    opening.status = OldChannelOpeningStatus::ChannelReady;
    store.put(&open_key, bincode::serialize(&opening).unwrap());
    assert!(drop_v1_channels(&store, &[id], false)
        .unwrap_err()
        .contains("unfinished"));
    opening.status = OldChannelOpeningStatus::Failed;
    let open_bytes = bincode::serialize(&opening).unwrap();
    store.put(&open_key, &open_bytes);
    let other_index = [
        &[CHANNEL_OUTPOINT_CHANNEL_ID_PREFIX],
        OutPoint::default().as_slice(),
    ]
    .concat();
    store.put(&other_index, bincode::serialize(&channel.id).unwrap());
    assert!(drop_v1_channels(&store, &[id], false)
        .unwrap_err()
        .contains("Conflicting funding outpoints"));
    store.delete(&other_index);
    store.put(&index_key, bincode::serialize(&channel.id).unwrap());
    let preview = drop_v1_channels(&store, &[id], false).unwrap().remove(0);
    assert_eq!(
        preview.funding_outpoint,
        Some(format!("0x{}:0", "33".repeat(32)))
    );
    store.put(&other_index, bincode::serialize(&channel.id).unwrap());
    let summary = drop_v1_channels(&store, &[id], true).unwrap().remove(0);
    assert!(store.get(other_index).is_some());
    assert!(store.get(index_key).is_some());
    assert_eq!(summary.archived_keys, 0);
    assert_eq!(summary.deleted_watchtower_keys.len(), 1);
    assert!(summary.funding_outpoint.is_none());
    assert_eq!(store.get(open_key), Some(open_bytes));
    assert_eq!(store.get(diff_key), Some(diff_bytes));
    migrate(&store).unwrap();
}
