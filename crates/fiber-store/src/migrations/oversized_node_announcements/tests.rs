use ckb_types::{
    bytes::Bytes,
    packed::Script,
    prelude::{Builder, Entity, Pack},
};
use fiber_types::sample::{deterministic_privkey, StoreSample};
use fiber_types::schema::{BROADCAST_MESSAGE_PREFIX, BROADCAST_MESSAGE_TIMESTAMP_PREFIX};
use fiber_types::{
    BroadcastMessage, BroadcastMessageID, ChannelAnnouncement, ChannelUpdate,
    ChannelUpdateMessageFlags, Cursor, FeatureVector, Hash256, NodeAnnouncement,
    MAX_CHANNEL_ANNOUNCEMENT_BYTES, MAX_NODE_ANNOUNCEMENT_BYTES,
};
use fiber_types_0100::{
    BroadcastMessage as OldBroadcastMessage, FeatureVector as OldFeatureVector,
    NodeAnnouncement as OldNodeAnnouncement,
};

use super::{MigrationObj, MIGRATION_DB_VERSION};
use crate::backend::StorageBackend;
use crate::db_migrate::DbMigrate;
use crate::migration::{Migration, MIGRATION_VERSION_KEY};

struct BoundedBatchStore<'a>(&'a crate::Store);

impl crate::migration::MigrationStore for BoundedBatchStore<'_> {
    fn get(&self, key: &[u8]) -> Option<Vec<u8>> {
        crate::migration::MigrationStore::get(self.0, key)
    }

    fn put(&self, key: &[u8], value: &[u8]) {
        crate::migration::MigrationStore::put(self.0, key, value)
    }

    fn write_batch(&self, puts: &[(Vec<u8>, Vec<u8>)], deletes: &[Vec<u8>]) {
        let key_bytes = puts.iter().map(|(key, _)| key.len()).sum::<usize>()
            + deletes.iter().map(Vec::len).sum::<usize>();
        assert!(key_bytes <= super::BATCH_KEY_BYTES);
        crate::migration::MigrationStore::write_batch(self.0, puts, deletes)
    }

    fn collect_prefix(&self, prefix: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
        crate::migration::MigrationStore::collect_prefix(self.0, prefix)
    }

    fn sync_writes(&self) -> bool {
        crate::migration::MigrationStore::sync_writes(self.0)
    }

    fn iter_prefix(&self, prefix: &[u8]) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> {
        crate::migration::MigrationStore::iter_prefix(self.0, prefix)
    }
}

fn database() -> (tempfile::TempDir, crate::Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::Store::open_db(dir.path()).unwrap();
    store.put(MIGRATION_VERSION_KEY, b"20261121000001");
    (dir, store)
}

fn announcement(seed: u64, timestamp: u64, feature_len: usize) -> NodeAnnouncement {
    NodeAnnouncement::new_signed(
        "node".into(),
        FeatureVector::from(vec![0; feature_len]),
        vec![],
        &deterministic_privkey(seed, 0),
        Hash256::default(),
        timestamp,
        0,
        Default::default(),
        "0.10.0".to_owned(),
    )
}

fn encoded_len(announcement: &NodeAnnouncement) -> usize {
    let encoded: fiber_types::gen::gossip::BroadcastMessage =
        BroadcastMessage::NodeAnnouncement(announcement.clone()).into();
    encoded.as_slice().len()
}

fn message_key(announcement: &NodeAnnouncement) -> Vec<u8> {
    [
        &[BROADCAST_MESSAGE_PREFIX],
        Cursor::new(
            announcement.timestamp,
            BroadcastMessageID::NodeAnnouncement(announcement.node_id),
        )
        .to_bytes()
        .as_slice(),
    ]
    .concat()
}

fn index_key(announcement: &NodeAnnouncement) -> Vec<u8> {
    [
        &[BROADCAST_MESSAGE_TIMESTAMP_PREFIX],
        BroadcastMessageID::NodeAnnouncement(announcement.node_id)
            .to_bytes()
            .as_slice(),
    ]
    .concat()
}

fn put_announcement(store: &crate::Store, announcement: &NodeAnnouncement) {
    store.put(
        message_key(announcement),
        bincode::serialize(&BroadcastMessage::NodeAnnouncement(announcement.clone())).unwrap(),
    );
    store.put(
        index_key(announcement),
        announcement.timestamp.to_be_bytes(),
    );
}

fn channel_messages(
    seed: u64,
    args_len: usize,
) -> (ChannelAnnouncement, ChannelUpdate, ChannelUpdate) {
    let samples = BroadcastMessage::samples(seed);
    let BroadcastMessage::ChannelAnnouncement(mut announcement) = samples[0].clone() else {
        unreachable!("first sample is a channel announcement")
    };
    announcement.udt_type_script = Some(
        Script::new_builder()
            .args(Bytes::from(vec![0; args_len]).pack())
            .build(),
    );
    let BroadcastMessage::ChannelUpdate(mut node1_update) = samples[1].clone() else {
        unreachable!("second sample is a channel update")
    };
    node1_update.channel_outpoint = announcement.channel_outpoint.clone();
    node1_update.timestamp = seed + 1_000;
    let mut node2_update = node1_update.clone();
    node2_update.message_flags = ChannelUpdateMessageFlags::UPDATE_OF_NODE2;
    node2_update.timestamp += 1;
    (announcement, node1_update, node2_update)
}

fn channel_message_key(timestamp: u64, id: BroadcastMessageID) -> Vec<u8> {
    [
        &[BROADCAST_MESSAGE_PREFIX],
        Cursor::new(timestamp, id).to_bytes().as_slice(),
    ]
    .concat()
}

fn channel_index_key(announcement: &ChannelAnnouncement) -> Vec<u8> {
    [
        &[BROADCAST_MESSAGE_TIMESTAMP_PREFIX],
        BroadcastMessageID::ChannelAnnouncement(announcement.channel_outpoint.clone())
            .to_bytes()
            .as_slice(),
    ]
    .concat()
}

fn put_channel_messages(
    store: &crate::Store,
    announcement: &ChannelAnnouncement,
    announcement_timestamp: u64,
    node1_update: &ChannelUpdate,
    node2_update: &ChannelUpdate,
) {
    store.put(
        channel_message_key(
            announcement_timestamp,
            BroadcastMessageID::ChannelAnnouncement(announcement.channel_outpoint.clone()),
        ),
        bincode::serialize(&BroadcastMessage::ChannelAnnouncement(announcement.clone())).unwrap(),
    );
    for update in [node1_update, node2_update] {
        store.put(
            channel_message_key(
                update.timestamp,
                BroadcastMessageID::ChannelUpdate(announcement.channel_outpoint.clone()),
            ),
            bincode::serialize(&BroadcastMessage::ChannelUpdate(update.clone())).unwrap(),
        );
    }
    store.put(
        channel_index_key(announcement),
        [
            announcement_timestamp.to_be_bytes().as_slice(),
            node1_update.timestamp.to_be_bytes().as_slice(),
            node2_update.timestamp.to_be_bytes().as_slice(),
        ]
        .concat(),
    );
}

#[test]
fn test_migration_prunes_unqueryable_channel_and_both_dependent_updates() {
    let (_dir, store) = database();
    let (oversized, old_node1, old_node2) = channel_messages(11, 132_650);
    let encoded: fiber_types::gen::gossip::BroadcastMessage =
        BroadcastMessage::ChannelAnnouncement(oversized.clone()).into();
    assert!(encoded.as_slice().len() > MAX_CHANNEL_ANNOUNCEMENT_BYTES);
    put_channel_messages(&store, &oversized, 11, &old_node1, &old_node2);
    let (valid, valid_node1, valid_node2) = channel_messages(12, 32);
    put_channel_messages(&store, &valid, 12, &valid_node1, &valid_node2);

    migrate(&store);

    assert!(store
        .get(channel_message_key(
            11,
            BroadcastMessageID::ChannelAnnouncement(oversized.channel_outpoint.clone())
        ))
        .is_none());
    for update in [&old_node1, &old_node2] {
        assert!(
            store
                .get(channel_message_key(
                    update.timestamp,
                    BroadcastMessageID::ChannelUpdate(oversized.channel_outpoint.clone())
                ))
                .is_none(),
            "a fresh peer must not receive an orphan signed update"
        );
    }
    assert!(store.get(channel_index_key(&oversized)).is_none());
    assert!(store
        .get(channel_message_key(
            12,
            BroadcastMessageID::ChannelAnnouncement(valid.channel_outpoint.clone())
        ))
        .is_some());
    for update in [&valid_node1, &valid_node2] {
        assert!(store
            .get(channel_message_key(
                update.timestamp,
                BroadcastMessageID::ChannelUpdate(valid.channel_outpoint.clone())
            ))
            .is_some());
    }
    assert!(store.get(channel_index_key(&valid)).is_some());
    assert_eq!(
        store
            .prefix_iterator(vec![BROADCAST_MESSAGE_PREFIX])
            .count(),
        3
    );
}

#[test]
fn test_migration_preserves_newer_indexed_channel_updates() {
    let (_dir, store) = database();
    let (oversized, old_node1, old_node2) = channel_messages(21, 132_650);
    put_channel_messages(&store, &oversized, 21, &old_node1, &old_node2);
    let (valid, valid_node1, valid_node2) = channel_messages(21, 32);
    put_channel_messages(&store, &valid, 22, &valid_node1, &valid_node2);

    migrate(&store);

    assert!(store
        .get(channel_message_key(
            21,
            BroadcastMessageID::ChannelAnnouncement(oversized.channel_outpoint.clone()),
        ))
        .is_none());
    assert!(store
        .get(channel_message_key(
            22,
            BroadcastMessageID::ChannelAnnouncement(valid.channel_outpoint.clone()),
        ))
        .is_some());
    for update in [&valid_node1, &valid_node2] {
        assert!(store
            .get(channel_message_key(
                update.timestamp,
                BroadcastMessageID::ChannelUpdate(valid.channel_outpoint.clone()),
            ))
            .is_some());
    }
    assert_eq!(
        &store.get(channel_index_key(&valid)).unwrap()[..8],
        &22u64.to_be_bytes()
    );
}

fn migrate(store: &crate::Store) {
    let mut migrations = DbMigrate::new();
    migrations.add_migration(std::sync::Arc::new(MigrationObj::new()));
    migrations
        .auto_migrate(store, Box::new(|_| true), Box::new(|_| {}))
        .unwrap();
}

#[test]
fn test_migration_prunes_oversized_announcements_and_matching_indexes() {
    let (_dir, store) = database();
    let oversized: Vec<_> = (0..300)
        .map(|seed| announcement(seed, seed + 1, 5_000))
        .collect();
    for item in &oversized {
        put_announcement(&store, item);
    }
    let valid = announcement(999, 1_000, 0);
    put_announcement(&store, &valid);

    migrate(&store);

    for item in &oversized {
        assert!(store.get(message_key(item)).is_none());
        assert!(store.get(index_key(item)).is_none());
    }
    assert!(store.get(message_key(&valid)).is_some());
    assert_eq!(
        store.get(index_key(&valid)).unwrap(),
        valid.timestamp.to_be_bytes()
    );
    assert_eq!(
        store.get(MIGRATION_VERSION_KEY).unwrap(),
        MIGRATION_DB_VERSION.as_bytes()
    );

    // Repeating an interrupted migration must not change the remaining gossip records.
    MigrationObj::new().migrate(&store).unwrap();
    assert_eq!(
        store
            .prefix_iterator(vec![BROADCAST_MESSAGE_PREFIX])
            .count(),
        1
    );
}

#[test]
fn test_migration_limits_delete_batch_bytes() {
    let (_dir, store) = database();
    for seed in 0..300 {
        put_announcement(&store, &announcement(seed, seed + 1, 5_000));
    }
    for seed in 300..330 {
        let (channel, node1_update, node2_update) = channel_messages(seed, 132_650);
        put_channel_messages(&store, &channel, seed, &node1_update, &node2_update);
    }
    MigrationObj::new()
        .migrate(&BoundedBatchStore(&store))
        .expect("bounded migration completes");
}

#[test]
fn test_migration_preserves_newer_index_and_exact_size_boundary() {
    let (_dir, store) = database();
    let base_size = encoded_len(&announcement(1, 12, 0));
    assert!(base_size < MAX_NODE_ANNOUNCEMENT_BYTES);
    let exact = announcement(1, 12, MAX_NODE_ANNOUNCEMENT_BYTES - base_size);
    assert_eq!(encoded_len(&exact), MAX_NODE_ANNOUNCEMENT_BYTES);
    let too_large = announcement(1, 11, MAX_NODE_ANNOUNCEMENT_BYTES - base_size + 1);
    assert_eq!(encoded_len(&too_large), MAX_NODE_ANNOUNCEMENT_BYTES + 1);

    put_announcement(&store, &too_large);
    put_announcement(&store, &exact);
    let newer = announcement(2, 13, 0);
    put_announcement(&store, &newer);
    // The old oversized record belongs to the same node as `exact`, but its
    // timestamp index already points at the newer valid announcement.
    migrate(&store);

    assert!(store.get(message_key(&too_large)).is_none());
    assert!(store.get(message_key(&exact)).is_some());
    assert_eq!(
        store.get(index_key(&exact)).unwrap(),
        exact.timestamp.to_be_bytes()
    );
    assert!(store.get(message_key(&newer)).is_some());
}

#[test]
fn test_migration_decodes_released_node_announcement_layout() {
    let (_dir, store) = database();
    let old = OldNodeAnnouncement::new_signed(
        "node".into(),
        OldFeatureVector::from(vec![0; 5_000]),
        vec![],
        &fiber_types_0100::sample::deterministic_privkey(1_500, 0),
        fiber_types_0100::Hash256::default(),
        1_500,
        0,
        Default::default(),
        "0.10.0".to_owned(),
    );
    assert!(old.verify());
    let encoded = bincode::serialize(&OldBroadcastMessage::NodeAnnouncement(old)).unwrap();
    let BroadcastMessage::NodeAnnouncement(current) = bincode::deserialize(&encoded).unwrap()
    else {
        unreachable!("released node announcement decodes as a node announcement");
    };
    assert!(current.verify());
    assert!(encoded_len(&current) > MAX_NODE_ANNOUNCEMENT_BYTES);
    store.put(message_key(&current), encoded);
    store.put(index_key(&current), current.timestamp.to_be_bytes());

    migrate(&store);

    assert!(store.get(message_key(&current)).is_none());
    assert!(store.get(index_key(&current)).is_none());
}
