use ckb_types::prelude::Entity;
use fiber_types::sample::deterministic_privkey;
use fiber_types::schema::{BROADCAST_MESSAGE_PREFIX, BROADCAST_MESSAGE_TIMESTAMP_PREFIX};
use fiber_types::{
    BroadcastMessage, BroadcastMessageID, Cursor, FeatureVector, Hash256, NodeAnnouncement,
    MAX_NODE_ANNOUNCEMENT_BYTES,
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
