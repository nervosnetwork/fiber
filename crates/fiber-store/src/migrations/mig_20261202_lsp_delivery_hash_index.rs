//! Rebuild the hosted LSP delivery payment-hash index with the tenant pubkey segment.
//!
//! `v0.11.0-rc1` wrote `PAYMENT_DELIVERY_HASH_INDEX_PREFIX` keys as:
//! `prefix || payment_hash (32B) || incoming_channel_id (32B) || incoming_tlc_id (8B)`.
//! Tenant-scoped delivery lookups now require:
//! `prefix || payment_hash (32B) || tenant_pubkey (33B) || incoming_channel_id (32B) || incoming_tlc_id (8B)`.
//!
//! This migration retires all legacy hash-index rows and rebuilds the tenant-scoped
//! index from the durable `PAYMENT_DELIVERY_PREFIX` records.
use bincode::Options;
use fiber_types::{Hash256, Pubkey, TenantId};
use serde::Deserialize;

use crate::migration::{Migration, MigrationStore};

const MIGRATION_DB_VERSION: &str = "20261202000001";
const BATCH_SIZE: usize = 1024;
const UPSTREAM_TLC_KEY_LEN: usize = 40;

/// Physical key prefix for `NodeNamespace::lsp_metadata()` (`"lsp/metadata"`, length 12).
const LSP_METADATA_NAMESPACE_PREFIX: &[u8] =
    b"\xfffnn/node-namespace/v1/\x00\x00\x00\x0clsp/metadata";
const PAYMENT_DELIVERY_PREFIX: &[u8] = b"\xf2lsp/delivery/";
const PAYMENT_DELIVERY_HASH_INDEX_PREFIX: &[u8] = b"\xf2lsp/delivery-by-hash/";

/// Leading bincode fields of `fnn::lsp::LspPaymentDelivery` up through
/// `request.next_node_id`, which is the hosted tenant's Fiber pubkey.
#[derive(Deserialize)]
struct LspPaymentDeliveryHeader {
    payment_hash: Hash256,
    _tenant_id: TenantId,
    _private_channel_id: Hash256,
    _request_payment_hash: Hash256,
    next_node_id: Pubkey,
}

#[derive(Default)]
pub struct MigrationObj;

impl MigrationObj {
    pub fn new() -> Self {
        Self
    }
}

const NAMESPACE_PREFIXES: [&[u8]; 2] = [&[], LSP_METADATA_NAMESPACE_PREFIX];

impl Migration for MigrationObj {
    fn version(&self) -> &str {
        MIGRATION_DB_VERSION
    }

    fn preflight(&self, store: &dyn MigrationStore) -> Result<(), String> {
        // Validate every delivery record across all namespaces before any index rows
        // are deleted so malformed stores fail non-destructively.
        for namespace_prefix in NAMESPACE_PREFIXES {
            validate_namespace(store, namespace_prefix)?;
        }
        Ok(())
    }

    fn migrate(&self, store: &dyn MigrationStore) -> Result<(), String> {
        self.preflight(store)?;
        // Production stores keep LSP metadata under `NodeNamespace::lsp_metadata()`,
        // while direct tests or namespaced views may store them at the root prefix.
        for namespace_prefix in NAMESPACE_PREFIXES {
            rebuild_namespace(store, namespace_prefix)?;
        }
        Ok(())
    }
}

fn decode_delivery_index_key(
    hash_index_prefix: &[u8],
    delivery_prefix: &[u8],
    key: &[u8],
    value: &[u8],
) -> Result<Vec<u8>, String> {
    let upstream_tlc_key = &key[delivery_prefix.len()..];
    if upstream_tlc_key.len() != UPSTREAM_TLC_KEY_LEN {
        return Err(format!(
            "Invalid hosted payment delivery key length: {}",
            upstream_tlc_key.len()
        ));
    }
    let header: LspPaymentDeliveryHeader = bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .allow_trailing_bytes()
        .with_limit(value.len() as u64)
        .deserialize(value)
        .map_err(|error| format!("Failed to decode hosted payment delivery header: {error}"))?;

    let mut index_key =
        Vec::with_capacity(hash_index_prefix.len() + 32 + 33 + UPSTREAM_TLC_KEY_LEN);
    index_key.extend_from_slice(hash_index_prefix);
    index_key.extend_from_slice(header.payment_hash.as_ref());
    index_key.extend_from_slice(&header.next_node_id.serialize());
    index_key.extend_from_slice(upstream_tlc_key);
    Ok(index_key)
}

fn validate_namespace(store: &dyn MigrationStore, namespace_prefix: &[u8]) -> Result<(), String> {
    let hash_index_prefix = [namespace_prefix, PAYMENT_DELIVERY_HASH_INDEX_PREFIX].concat();
    let delivery_prefix = [namespace_prefix, PAYMENT_DELIVERY_PREFIX].concat();
    for (key, value) in store.iter_prefix(&delivery_prefix) {
        decode_delivery_index_key(&hash_index_prefix, &delivery_prefix, &key, &value)?;
    }
    Ok(())
}

fn rebuild_namespace(store: &dyn MigrationStore, namespace_prefix: &[u8]) -> Result<(), String> {
    let hash_index_prefix = [namespace_prefix, PAYMENT_DELIVERY_HASH_INDEX_PREFIX].concat();
    let delivery_prefix = [namespace_prefix, PAYMENT_DELIVERY_PREFIX].concat();

    // Start from no rows so a rerun after an interrupted migration produces the same index
    // and all legacy 94-byte keys are retired, paging deletions to keep memory bounded.
    loop {
        let deletes: Vec<Vec<u8>> = store
            .iter_prefix(&hash_index_prefix)
            .take(BATCH_SIZE)
            .map(|(key, _)| key)
            .collect();
        if deletes.is_empty() {
            break;
        }
        store.write_batch(&[], &deletes);
    }

    let mut puts = Vec::new();
    for (key, value) in store.iter_prefix(&delivery_prefix) {
        let index_key =
            decode_delivery_index_key(&hash_index_prefix, &delivery_prefix, &key, &value)?;
        puts.push((index_key, Vec::new()));
        if puts.len() >= BATCH_SIZE {
            store.write_batch(&puts, &[]);
            puts.clear();
        }
    }
    if !puts.is_empty() {
        store.write_batch(&puts, &[]);
    }
    Ok(())
}

#[cfg(test)]
#[path = "mig_20261202_lsp_delivery_hash_index/tests.rs"]
mod tests;
