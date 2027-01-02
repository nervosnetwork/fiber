//! Build creation-time secondary indexes for invoices and public payment sessions.
//!
//! - Invoices: `[INVOICE_CREATED_AT_INDEX_PREFIX, created_at_u128_be (16B), payment_hash (32B)] -> []`
//! - Public payments (`upstream_tlc_key.is_none()`):
//!   `[PAYMENT_SESSION_CREATED_AT_INDEX_PREFIX, created_at_u64_be (8B), payment_hash (32B)] -> []`
//!
//! Hosted trampoline relay payment sessions (`upstream_tlc_key.is_some()`, 73-byte keys)
//! are intentionally excluded from `PAYMENT_SESSION_CREATED_AT_INDEX_PREFIX`.
use bincode::Options;
use fiber_types::schema::{
    invoice_created_at_index_key, payment_session_created_at_index_key, CKB_INVOICE_PREFIX,
    INVOICE_CREATED_AT_INDEX_PREFIX, PAYMENT_SESSION_CREATED_AT_INDEX_PREFIX,
    PAYMENT_SESSION_PREFIX,
};
use fiber_types::{CkbInvoice, Hash256, PaymentSession};
use serde::de::DeserializeOwned;

use crate::migration::{Migration, MigrationStore, INIT_DB_VERSION, MIGRATION_VERSION_KEY};

const MIGRATION_DB_VERSION: &str = "20261230000001";
const BATCH_SIZE: usize = 1024;
const PUBLIC_RECORD_KEY_LEN: usize = 1 + 32;
const HOSTED_PAYMENT_SESSION_KEY_LEN: usize = 1 + 32 + 40;

#[derive(Default)]
pub struct MigrationObj;

impl MigrationObj {
    pub fn new() -> Self {
        Self
    }
}

impl Migration for MigrationObj {
    fn version(&self) -> &str {
        MIGRATION_DB_VERSION
    }

    fn preflight(&self, store: &dyn MigrationStore) -> Result<(), String> {
        // Defer missing/non-UTF-8 versions and pre-epoch stores (< INIT_DB_VERSION)
        // to `Migrations::auto_migrate` so it can report `DatabaseTooOld` or the
        // unversioned-store error, and skip full scans once already migrated.
        let Some(version_bytes) = store.get(MIGRATION_VERSION_KEY) else {
            return Ok(());
        };
        let Ok(version) = std::str::from_utf8(&version_bytes) else {
            return Ok(());
        };
        if !(INIT_DB_VERSION..MIGRATION_DB_VERSION).contains(&version) {
            return Ok(());
        }
        validate_store(store, true)
    }

    fn migrate(&self, store: &dyn MigrationStore) -> Result<(), String> {
        // Validate every record before modifying any index rows so corrupt data
        // fails non-destructively. Earlier migrations (including v2_only) have
        // already converted PaymentSession rows to the current layout.
        validate_store(store, false)?;

        // Clear existing index rows in bounded pages so reruns after interruption
        // always converge to the exact same index.
        for prefix in [
            INVOICE_CREATED_AT_INDEX_PREFIX,
            PAYMENT_SESSION_CREATED_AT_INDEX_PREFIX,
        ] {
            loop {
                let deletes: Vec<Vec<u8>> = store
                    .iter_prefix(&[prefix])
                    .take(BATCH_SIZE)
                    .map(|(key, _)| key)
                    .collect();
                if deletes.is_empty() {
                    break;
                }
                store.write_batch(&[], &deletes);
            }
        }

        let mut puts = Vec::new();
        for (key, value) in store.iter_prefix(&[CKB_INVOICE_PREFIX]) {
            let (payment_hash, created_at) = decode_invoice_entry(&key, &value)?;
            puts.push((
                invoice_created_at_index_key(created_at, &payment_hash),
                Vec::new(),
            ));
            if puts.len() >= BATCH_SIZE {
                store.write_batch(&puts, &[]);
                puts.clear();
            }
        }
        for (key, value) in store.iter_prefix(&[PAYMENT_SESSION_PREFIX]) {
            if let Some((payment_hash, created_at)) =
                decode_public_payment_session_entry(&key, &value, false)?
            {
                puts.push((
                    payment_session_created_at_index_key(created_at, &payment_hash),
                    Vec::new(),
                ));
                if puts.len() >= BATCH_SIZE {
                    store.write_batch(&puts, &[]);
                    puts.clear();
                }
            }
        }
        if !puts.is_empty() {
            store.write_batch(&puts, &[]);
        }
        Ok(())
    }
}

fn decode_exact<T: DeserializeOwned>(value: &[u8]) -> Result<T, String> {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_limit(value.len() as u64)
        .reject_trailing_bytes()
        .deserialize(value)
        .map_err(|error| error.to_string())
}

fn decode_invoice_entry(key: &[u8], value: &[u8]) -> Result<(Hash256, u128), String> {
    if key.len() != PUBLIC_RECORD_KEY_LEN {
        return Err(format!("Invalid invoice key length: {}", key.len()));
    }
    let key_hash: [u8; 32] = key[1..]
        .try_into()
        .map_err(|_| format!("Invalid invoice key {}", hex(key)))?;
    let key_hash = Hash256::from(key_hash);
    let invoice: CkbInvoice = decode_exact(value)
        .map_err(|error| format!("Failed to decode invoice {key_hash}: {error}"))?;
    if *invoice.payment_hash() != key_hash {
        return Err(format!(
            "Invoice key hash {key_hash} does not match payload payment hash {}",
            invoice.payment_hash()
        ));
    }
    Ok((key_hash, invoice.data.timestamp))
}

fn decode_public_payment_session_entry(
    key: &[u8],
    value: &[u8],
    allow_legacy_v0100: bool,
) -> Result<Option<(Hash256, u64)>, String> {
    if key.len() == HOSTED_PAYMENT_SESSION_KEY_LEN {
        // Hosted trampoline relay sessions are keyed with an upstream TLC key
        // and are excluded from public payment listing.
        return Ok(None);
    }
    if key.len() != PUBLIC_RECORD_KEY_LEN {
        return Err(format!("Invalid payment session key length: {}", key.len()));
    }
    let key_hash: [u8; 32] = key[1..]
        .try_into()
        .map_err(|_| format!("Invalid payment session key {}", hex(key)))?;
    let key_hash = Hash256::from(key_hash);
    match decode_exact::<PaymentSession>(value) {
        Ok(session) => {
            if session.request.upstream_tlc_key.is_some() {
                return Ok(None);
            }
            if session.payment_hash() != key_hash {
                return Err(format!(
                    "Payment session key hash {key_hash} does not match payload payment hash {}",
                    session.payment_hash()
                ));
            }
            Ok(Some((key_hash, session.created_at)))
        }
        Err(current_err) if allow_legacy_v0100 => {
            let legacy: fiber_types_0100::PaymentSession = decode_exact(value).map_err(|_| {
                format!("Failed to decode payment session {key_hash}: {current_err}")
            })?;
            Ok(Some((key_hash, legacy.created_at)))
        }
        Err(error) => Err(format!(
            "Failed to decode payment session {key_hash}: {error}"
        )),
    }
}

fn validate_store(store: &dyn MigrationStore, allow_legacy_v0100: bool) -> Result<(), String> {
    for (key, value) in store.iter_prefix(&[CKB_INVOICE_PREFIX]) {
        decode_invoice_entry(&key, &value)?;
    }
    for (key, value) in store.iter_prefix(&[PAYMENT_SESSION_PREFIX]) {
        decode_public_payment_session_entry(&key, &value, allow_legacy_v0100)?;
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
#[path = "mig_20261230_created_at_indexes/tests.rs"]
mod tests;
