//! Remove gossip announcements accepted before the size limits were introduced.
//!
//! Gossip sync reads broadcast records in timestamp order. An oversized record at the
//! start of a page could otherwise make a newly upgraded node repeatedly return an
//! empty page. This is a one-time database cleanup, not work for every actor start.

use bincode::Options;
use ckb_types::prelude::Entity;
use fiber_types::schema::{BROADCAST_MESSAGE_PREFIX, BROADCAST_MESSAGE_TIMESTAMP_PREFIX};
use fiber_types::{BroadcastMessage, MAX_CHANNEL_ANNOUNCEMENT_BYTES, MAX_NODE_ANNOUNCEMENT_BYTES};
use tracing::info;

use crate::migration::{Migration, MigrationStore};

const MIGRATION_DB_VERSION: &str = "20261210000001";
const BATCH_SIZE: usize = 256;
// Keep the encoded BatchWrite request below an 8 KiB browser IPC buffer.
const BATCH_KEY_BYTES: usize = 4 * 1024;
const CHANNEL_ANNOUNCEMENT_TAG: u8 = 0;
const CHANNEL_UPDATE_TAG: u8 = 1;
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
        let mut removed_nodes = 0;
        let mut removed_channels = 0;
        for (key, value) in store.iter_prefix(&[BROADCAST_MESSAGE_PREFIX]) {
            if key.len() != BROADCAST_KEY_SIZE {
                return Err(format!(
                    "Invalid broadcast message key length: {}",
                    key.len()
                ));
            }
            // The cursor holds an eight-byte timestamp followed by a message ID.
            let tag = key[9];
            if tag != NODE_ANNOUNCEMENT_TAG && tag != CHANNEL_ANNOUNCEMENT_TAG {
                continue;
            }
            let message: BroadcastMessage = bincode::DefaultOptions::new()
                .with_fixint_encoding()
                .with_limit(value.len() as u64)
                .reject_trailing_bytes()
                .deserialize(&value)
                .map_err(|error| format!("Failed to decode gossip announcement: {error}"))?;
            let max_len = match (&message, tag) {
                (BroadcastMessage::NodeAnnouncement(_), NODE_ANNOUNCEMENT_TAG) => {
                    MAX_NODE_ANNOUNCEMENT_BYTES
                }
                (BroadcastMessage::ChannelAnnouncement(_), CHANNEL_ANNOUNCEMENT_TAG) => {
                    MAX_CHANNEL_ANNOUNCEMENT_BYTES
                }
                _ => {
                    return Err(
                        "Gossip announcement cursor contains another message type".to_owned()
                    )
                }
            };
            let encoded: fiber_types::gen::gossip::BroadcastMessage = message.into();
            if encoded.as_slice().len() <= max_len {
                continue;
            }

            let index_key = [
                &[BROADCAST_MESSAGE_TIMESTAMP_PREFIX],
                &key[9..BROADCAST_KEY_SIZE],
            ]
            .concat();
            let mut record_deletes = vec![key];
            if let Some(index) = store.get(&index_key) {
                let index_matches = if tag == NODE_ANNOUNCEMENT_TAG {
                    index.as_slice() == &record_deletes[0][1..9]
                } else {
                    if index.len() != 24 {
                        return Err(format!(
                            "Invalid channel timestamp index length: {}",
                            index.len()
                        ));
                    }
                    index[..8] == record_deletes[0][1..9]
                };
                if index_matches {
                    if tag == CHANNEL_ANNOUNCEMENT_TAG {
                        // Two latest signed updates depend on this announcement.
                        // Deleting only the CA would leave unresolvable CU rows in GET.
                        let mut update_id = record_deletes[0][9..].to_vec();
                        update_id[0] = CHANNEL_UPDATE_TAG;
                        for offset in [8, 16] {
                            let timestamp = &index[offset..offset + 8];
                            if timestamp.iter().any(|byte| *byte != 0) {
                                record_deletes.push(
                                    [&[BROADCAST_MESSAGE_PREFIX], timestamp, &update_id].concat(),
                                );
                            }
                        }
                    }
                    record_deletes.push(index_key);
                }
            }
            let record_bytes = record_deletes.iter().map(Vec::len).sum::<usize>();
            if !deletes.is_empty()
                && (deletes.len() + record_deletes.len() > BATCH_SIZE
                    || batch_key_bytes + record_bytes > BATCH_KEY_BYTES)
            {
                store.write_batch(&[], &deletes);
                deletes.clear();
                batch_key_bytes = 0;
            }
            if tag == CHANNEL_ANNOUNCEMENT_TAG {
                removed_channels += 1;
            } else {
                removed_nodes += 1;
            }
            deletes.extend(record_deletes);
            batch_key_bytes += record_bytes;
        }
        if !deletes.is_empty() {
            store.write_batch(&[], &deletes);
        }
        info!(
            removed_nodes,
            removed_channels, "Pruned oversized legacy gossip announcements"
        );
        Ok(())
    }
}

#[cfg(test)]
#[path = "oversized_node_announcements/tests.rs"]
mod tests;
