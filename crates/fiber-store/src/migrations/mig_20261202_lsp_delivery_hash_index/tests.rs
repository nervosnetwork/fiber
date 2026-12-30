use std::{cell::RefCell, collections::BTreeMap};

use bincode::Options;
use fiber_types::{Hash256, Privkey, Pubkey, TenantId};
use serde::Serialize;

use super::{
    MigrationObj, LSP_METADATA_NAMESPACE_PREFIX, PAYMENT_DELIVERY_HASH_INDEX_PREFIX,
    PAYMENT_DELIVERY_PREFIX,
};
use crate::migration::{Migration, MigrationStore};

#[derive(Default)]
struct InMemoryMigrationStore {
    rows: RefCell<BTreeMap<Vec<u8>, Vec<u8>>>,
}

impl MigrationStore for InMemoryMigrationStore {
    fn get(&self, key: &[u8]) -> Option<Vec<u8>> {
        self.rows.borrow().get(key).cloned()
    }

    fn put(&self, key: &[u8], value: &[u8]) {
        self.rows.borrow_mut().insert(key.to_vec(), value.to_vec());
    }

    fn write_batch(&self, puts: &[(Vec<u8>, Vec<u8>)], deletes: &[Vec<u8>]) {
        let mut rows = self.rows.borrow_mut();
        for key in deletes {
            rows.remove(key);
        }
        for (key, value) in puts {
            rows.insert(key.clone(), value.clone());
        }
    }

    fn collect_prefix(&self, prefix: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
        self.rows
            .borrow()
            .iter()
            .filter(|(key, _)| key.starts_with(prefix))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    }

    fn sync_writes(&self) -> bool {
        false
    }

    fn iter_prefix(&self, prefix: &[u8]) -> Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + '_> {
        Box::new(self.collect_prefix(prefix).into_iter())
    }
}

/// Exact leading bincode layout of `v0.11.0-rc1` / `rc2` `LspPaymentDelivery`
/// followed by opaque trailing payload bytes.
#[derive(Serialize)]
struct LegacyDeliveryHeader {
    payment_hash: Hash256,
    tenant_id: TenantId,
    private_channel_id: Hash256,
    request_payment_hash: Hash256,
    next_node_id: Pubkey,
    trailing_payload: Vec<u8>,
}

fn encode_legacy_delivery(
    payment_hash: Hash256,
    tenant_id: &TenantId,
    private_channel_id: Hash256,
    next_node_id: Pubkey,
    trailing_tag: u8,
) -> Vec<u8> {
    let record = LegacyDeliveryHeader {
        payment_hash,
        tenant_id: tenant_id.clone(),
        private_channel_id,
        request_payment_hash: payment_hash,
        next_node_id,
        trailing_payload: vec![trailing_tag; 24],
    };
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .serialize(&record)
        .expect("serialize legacy delivery")
}

fn upstream_tlc_key(channel_id: Hash256, tlc_id: u64) -> Vec<u8> {
    let mut key = Vec::with_capacity(40);
    key.extend_from_slice(channel_id.as_ref());
    key.extend_from_slice(&tlc_id.to_be_bytes());
    key
}

#[test]
fn migrate_rebuilds_lsp_metadata_delivery_hash_index_for_shared_hash_and_is_idempotent() {
    let store = InMemoryMigrationStore::default();
    let shared_hash = Hash256::from([0x42; 32]);

    let tenant_a_id = TenantId::new("tenant-a").expect("valid tenant id");
    let tenant_b_id = TenantId::new("tenant-b").expect("valid tenant id");
    let tenant_a_pubkey = Privkey::from(&[0x11; 32]).pubkey();
    let tenant_b_pubkey = Privkey::from(&[0x22; 32]).pubkey();

    let upstream_a = upstream_tlc_key(Hash256::from([0xa1; 32]), 7);
    let upstream_b = upstream_tlc_key(Hash256::from([0xb2; 32]), 9);

    let delivery_a_key = [
        LSP_METADATA_NAMESPACE_PREFIX,
        PAYMENT_DELIVERY_PREFIX,
        &upstream_a,
    ]
    .concat();
    let delivery_b_key = [
        LSP_METADATA_NAMESPACE_PREFIX,
        PAYMENT_DELIVERY_PREFIX,
        &upstream_b,
    ]
    .concat();
    let delivery_a_val = encode_legacy_delivery(
        shared_hash,
        &tenant_a_id,
        Hash256::from([0xc1; 32]),
        tenant_a_pubkey,
        0xaa,
    );
    let delivery_b_val = encode_legacy_delivery(
        shared_hash,
        &tenant_b_id,
        Hash256::from([0xc2; 32]),
        tenant_b_pubkey,
        0xbb,
    );

    // Seed v0.11.0-rc1/rc2 delivery rows and legacy hash-index rows (without tenant_pubkey)
    // under the physical `lsp/metadata` namespace prefix.
    let legacy_index_a_key = [
        LSP_METADATA_NAMESPACE_PREFIX,
        PAYMENT_DELIVERY_HASH_INDEX_PREFIX,
        shared_hash.as_ref(),
        &upstream_a,
    ]
    .concat();
    let legacy_index_b_key = [
        LSP_METADATA_NAMESPACE_PREFIX,
        PAYMENT_DELIVERY_HASH_INDEX_PREFIX,
        shared_hash.as_ref(),
        &upstream_b,
    ]
    .concat();

    store.put(&delivery_a_key, &delivery_a_val);
    store.put(&delivery_b_key, &delivery_b_val);
    store.put(&legacy_index_a_key, &[]);
    store.put(&legacy_index_b_key, &[]);

    let migration = MigrationObj::new();
    migration
        .migrate(&store)
        .expect("initial migration succeeds");
    migration
        .migrate(&store)
        .expect("rerunning migration is idempotent");

    // Legacy keys must be removed.
    assert!(store.get(&legacy_index_a_key).is_none());
    assert!(store.get(&legacy_index_b_key).is_none());

    // Exact replacement tenant-scoped keys must exist and be the only hash-index rows.
    let expected_index_a_key = [
        LSP_METADATA_NAMESPACE_PREFIX,
        PAYMENT_DELIVERY_HASH_INDEX_PREFIX,
        shared_hash.as_ref(),
        &tenant_a_pubkey.serialize(),
        &upstream_a,
    ]
    .concat();
    let expected_index_b_key = [
        LSP_METADATA_NAMESPACE_PREFIX,
        PAYMENT_DELIVERY_HASH_INDEX_PREFIX,
        shared_hash.as_ref(),
        &tenant_b_pubkey.serialize(),
        &upstream_b,
    ]
    .concat();

    let hash_index_prefix = [
        LSP_METADATA_NAMESPACE_PREFIX,
        PAYMENT_DELIVERY_HASH_INDEX_PREFIX,
    ]
    .concat();
    let mut actual_index_keys: Vec<Vec<u8>> = store
        .collect_prefix(&hash_index_prefix)
        .into_iter()
        .map(|(key, value)| {
            assert!(value.is_empty(), "index value must remain empty");
            key
        })
        .collect();
    actual_index_keys.sort();
    let mut expected_index_keys = vec![expected_index_a_key, expected_index_b_key];
    expected_index_keys.sort();
    assert_eq!(actual_index_keys, expected_index_keys);

    // Durable delivery records must be preserved byte-for-byte.
    assert_eq!(store.get(&delivery_a_key), Some(delivery_a_val));
    assert_eq!(store.get(&delivery_b_key), Some(delivery_b_val));
}

#[test]
fn preflight_and_migrate_reject_invalid_delivery_without_wiping_existing_hash_index() {
    let shared_hash = Hash256::from([0x77; 32]);
    let upstream = upstream_tlc_key(Hash256::from([0xd1; 32]), 3);
    let existing_index_key = [
        LSP_METADATA_NAMESPACE_PREFIX,
        PAYMENT_DELIVERY_HASH_INDEX_PREFIX,
        shared_hash.as_ref(),
        &upstream,
    ]
    .concat();

    // Case 1: Invalid delivery key length (< 40 bytes).
    let bad_len_store = InMemoryMigrationStore::default();
    bad_len_store.put(&existing_index_key, &[]);
    let bad_len_key = [
        LSP_METADATA_NAMESPACE_PREFIX,
        PAYMENT_DELIVERY_PREFIX,
        &[1u8; 5][..],
    ]
    .concat();
    bad_len_store.put(&bad_len_key, &[0u8; 16]);

    let migration = MigrationObj::new();
    let err = migration
        .preflight(&bad_len_store)
        .expect_err("preflight must reject invalid delivery key length");
    assert!(
        err.contains("Invalid hosted payment delivery key length"),
        "{err}"
    );
    let err = migration
        .migrate(&bad_len_store)
        .expect_err("migrate must reject invalid delivery key length");
    assert!(
        err.contains("Invalid hosted payment delivery key length"),
        "{err}"
    );
    assert_eq!(
        bad_len_store.get(&existing_index_key),
        Some(Vec::new()),
        "existing hash index must remain intact after failed migration"
    );

    // Case 2: Corrupt delivery header payload.
    let corrupt_store = InMemoryMigrationStore::default();
    corrupt_store.put(&existing_index_key, &[]);
    let corrupt_delivery_key = [
        LSP_METADATA_NAMESPACE_PREFIX,
        PAYMENT_DELIVERY_PREFIX,
        &upstream,
    ]
    .concat();
    corrupt_store.put(&corrupt_delivery_key, &[0xff; 8]);

    let err = migration
        .preflight(&corrupt_store)
        .expect_err("preflight must reject corrupt delivery header");
    assert!(
        err.contains("Failed to decode hosted payment delivery header"),
        "{err}"
    );
    let err = migration
        .migrate(&corrupt_store)
        .expect_err("migrate must reject corrupt delivery header");
    assert!(
        err.contains("Failed to decode hosted payment delivery header"),
        "{err}"
    );
    assert_eq!(
        corrupt_store.get(&existing_index_key),
        Some(Vec::new()),
        "existing hash index must remain intact after corrupt header failure"
    );
}
