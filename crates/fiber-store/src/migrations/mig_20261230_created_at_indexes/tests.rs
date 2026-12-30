use std::{cell::RefCell, collections::BTreeMap};

use bincode::Options;
use fiber_types::schema::{
    invoice_created_at_index_key, payment_session_created_at_index_key, CKB_INVOICE_PREFIX,
    INVOICE_CREATED_AT_INDEX_PREFIX, PAYMENT_SESSION_CREATED_AT_INDEX_PREFIX,
    PAYMENT_SESSION_PREFIX,
};
use fiber_types::{
    CkbInvoice, Currency, Hash256, InvoiceData, PaymentSession, PaymentStatus, Privkey,
    SendPaymentData, UpstreamTlcKey,
};

use super::{MigrationObj, MIGRATION_DB_VERSION};
use crate::migration::{Migration, MigrationStore, MIGRATION_VERSION_KEY};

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

fn encode<T: serde::Serialize>(value: &T) -> Vec<u8> {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .serialize(value)
        .expect("serialize test fixture")
}

fn make_invoice(hash: Hash256, timestamp: u128) -> CkbInvoice {
    CkbInvoice {
        currency: Currency::Fibd,
        amount: Some(1_000),
        signature: None,
        data: InvoiceData {
            timestamp,
            payment_hash: hash,
            attrs: vec![],
        },
    }
}

fn make_payment_session(
    hash: Hash256,
    created_at: u64,
    upstream_tlc_key: Option<UpstreamTlcKey>,
) -> PaymentSession {
    let target_pubkey = Privkey::from(&[0x11; 32]).pubkey();
    let request = SendPaymentData {
        target_pubkey,
        amount: 100,
        payment_hash: hash,
        invoice: None,
        final_tlc_expiry_delta: 60_000,
        tlc_expiry_limit: 120_000,
        timeout: None,
        max_fee_amount: Some(10),
        max_parts: None,
        keysend: true,
        udt_type_script: None,
        preimage: None,
        allow_self_payment: false,
        hop_hints: vec![],
        allow_mpp: false,
        router: vec![],
        trampoline_hops: None,
        trampoline_context: None,
        upstream_tlc_key,
        dry_run: false,
        custom_records: None,
    };
    PaymentSession {
        request,
        last_error: None,
        last_error_code: None,
        try_limit: 1,
        status: PaymentStatus::Created,
        created_at,
        last_updated_at: created_at,
        cached_attempts: vec![],
    }
}

#[test]
fn migrate_backfills_invoice_and_public_payment_created_at_indexes_idempotently() {
    let store = InMemoryMigrationStore::default();

    let inv_hash_1 = Hash256::from([0x11; 32]);
    let inv_hash_2 = Hash256::from([0x22; 32]);
    let inv_1 = make_invoice(inv_hash_1, 1_000);
    let inv_2 = make_invoice(inv_hash_2, 2_500);
    store.put(
        &[&[CKB_INVOICE_PREFIX][..], inv_hash_1.as_ref()].concat(),
        &encode(&inv_1),
    );
    store.put(
        &[&[CKB_INVOICE_PREFIX][..], inv_hash_2.as_ref()].concat(),
        &encode(&inv_2),
    );

    let pay_hash_1 = Hash256::from([0x33; 32]);
    let pay_hash_2 = Hash256::from([0x44; 32]);
    let hosted_hash = Hash256::from([0x55; 32]);
    let pay_1 = make_payment_session(pay_hash_1, 10_000, None);
    let pay_2 = make_payment_session(pay_hash_2, 20_000, None);
    let hosted_session = make_payment_session(
        hosted_hash,
        30_000,
        Some(UpstreamTlcKey {
            incoming_channel_id: Hash256::from([0xaa; 32]),
            incoming_tlc_id: 7,
        }),
    );
    store.put(
        &[
            &[PAYMENT_SESSION_PREFIX][..],
            pay_1.session_key().storage_bytes().as_slice(),
        ]
        .concat(),
        &encode(&pay_1),
    );
    store.put(
        &[
            &[PAYMENT_SESSION_PREFIX][..],
            pay_2.session_key().storage_bytes().as_slice(),
        ]
        .concat(),
        &encode(&pay_2),
    );
    store.put(
        &[
            &[PAYMENT_SESSION_PREFIX][..],
            hosted_session.session_key().storage_bytes().as_slice(),
        ]
        .concat(),
        &encode(&hosted_session),
    );

    // Seed stale orphan index rows that migration must clear.
    let stale_inv_idx = invoice_created_at_index_key(999, &Hash256::from([0xff; 32]));
    let stale_pay_idx = payment_session_created_at_index_key(999, &Hash256::from([0xfe; 32]));
    store.put(&stale_inv_idx, &[]);
    store.put(&stale_pay_idx, &[]);

    let migration = MigrationObj::new();
    migration.preflight(&store).expect("preflight succeeds");
    migration.migrate(&store).expect("initial migrate succeeds");
    migration.migrate(&store).expect("rerun migrate is idempotent");

    assert!(store.get(&stale_inv_idx).is_none());
    assert!(store.get(&stale_pay_idx).is_none());

    let invoice_index = store.collect_prefix(&[INVOICE_CREATED_AT_INDEX_PREFIX]);
    assert_eq!(
        invoice_index,
        vec![
            (invoice_created_at_index_key(1_000, &inv_hash_1), vec![]),
            (invoice_created_at_index_key(2_500, &inv_hash_2), vec![]),
        ]
    );

    let payment_index = store.collect_prefix(&[PAYMENT_SESSION_CREATED_AT_INDEX_PREFIX]);
    assert_eq!(
        payment_index,
        vec![
            (
                payment_session_created_at_index_key(10_000, &pay_hash_1),
                vec![]
            ),
            (
                payment_session_created_at_index_key(20_000, &pay_hash_2),
                vec![]
            ),
        ]
    );
}

#[test]
fn migrate_fails_non_destructively_on_corrupt_record_and_preflight_skips_migrated_store() {
    let store = InMemoryMigrationStore::default();
    let existing_idx = invoice_created_at_index_key(1_000, &Hash256::from([0x01; 32]));
    store.put(&existing_idx, &[]);
    store.put(
        &[&[CKB_INVOICE_PREFIX][..], Hash256::from([0x02; 32]).as_ref()].concat(),
        b"corrupt-invoice-bytes",
    );

    let migration = MigrationObj::new();
    assert!(migration.preflight(&store).is_err());
    assert!(migration.migrate(&store).is_err());
    // Existing index row must remain untouched when validation fails.
    assert!(store.get(&existing_idx).is_some());

    // Once a store is stamped at or above MIGRATION_DB_VERSION, preflight is O(1)
    // and does not scan invoice/payment tables on startup.
    store.put(MIGRATION_VERSION_KEY, MIGRATION_DB_VERSION.as_bytes());
    assert!(migration.preflight(&store).is_ok());
}
