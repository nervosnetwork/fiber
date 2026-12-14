//! Remove node announcements accepted before the gossip size limit was introduced.
//!
//! Gossip sync reads broadcast records in timestamp order. An oversized record at the
//! start of a page could otherwise make a newly upgraded node repeatedly return an
//! empty page. This is a one-time database cleanup, not work for every actor start.

use bincode::Options;
use ckb_types::prelude::Entity;
use fiber_types::schema::{BROADCAST_MESSAGE_PREFIX, BROADCAST_MESSAGE_TIMESTAMP_PREFIX};
use fiber_types::{BroadcastMessage, MAX_NODE_ANNOUNCEMENT_BYTES};
use tracing::info;

use crate::migration::{Migration, MigrationStore};

const MIGRATION_DB_VERSION: &str = "20261210000001";
const BATCH_SIZE: usize = 256;
// Keep the encoded BatchWrite request below an 8 KiB browser IPC buffer.
const BATCH_KEY_BYTES: usize = 4 * 1024;
const NODE_ANNOUNCEMENT_TAG: u8 = 2;
const BROADCAST_KEY_SIZE: usize = 1 + fiber_types::CURSOR_SIZE;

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

    fn migrate(&self, store: &dyn MigrationStore) -> Result<(), String> {
        let mut deletes = Vec::new();
        let mut batch_key_bytes = 0;
        let mut removed = 0;
        for (key, value) in store.iter_prefix(&[BROADCAST_MESSAGE_PREFIX]) {
            if key.len() != BROADCAST_KEY_SIZE {
                return Err(format!(
                    "Invalid broadcast message key length: {}",
                    key.len()
                ));
            }
            // The cursor holds an eight-byte timestamp followed by a message ID. Only
            // node announcements need decoding; channel gossip is untouched.
            if key[9] != NODE_ANNOUNCEMENT_TAG {
                continue;
            }
            let message: BroadcastMessage = bincode::DefaultOptions::new()
                .with_fixint_encoding()
                .with_limit(value.len() as u64)
                .reject_trailing_bytes()
                .deserialize(&value)
                .map_err(|error| format!("Failed to decode node announcement: {error}"))?;
            let BroadcastMessage::NodeAnnouncement(announcement) = message else {
                return Err("Node announcement cursor contains another message type".to_owned());
            };
            let encoded: fiber_types::gen::gossip::BroadcastMessage =
                BroadcastMessage::NodeAnnouncement(announcement).into();
            if encoded.as_slice().len() <= MAX_NODE_ANNOUNCEMENT_BYTES {
                continue;
            }

            let index_key = [
                &[BROADCAST_MESSAGE_TIMESTAMP_PREFIX],
                &key[9..BROADCAST_KEY_SIZE],
            ]
            .concat();
            let delete_index = store.get(&index_key).as_deref() == Some(&key[1..9]);
            let record_bytes = key.len() + if delete_index { index_key.len() } else { 0 };
            if !deletes.is_empty()
                && (deletes.len() + 1 + usize::from(delete_index) > BATCH_SIZE
                    || batch_key_bytes + record_bytes > BATCH_KEY_BYTES)
            {
                store.write_batch(&[], &deletes);
                deletes.clear();
                batch_key_bytes = 0;
            }
            if delete_index {
                deletes.push(index_key);
            }
            deletes.push(key);
            batch_key_bytes += record_bytes;
            removed += 1;
        }
        if !deletes.is_empty() {
            store.write_batch(&[], &deletes);
        }
        info!(removed, "Pruned oversized legacy node announcements");
        Ok(())
    }
}

#[cfg(test)]
#[path = "oversized_node_announcements/tests.rs"]
mod tests;
