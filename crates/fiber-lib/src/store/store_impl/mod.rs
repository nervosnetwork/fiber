#[cfg(feature = "watchtower")]
use ckb_types::packed::Script;

use super::channel_state::{new_channel_cache, ChannelStateCache, ChannelStates};
use crate::fiber_types::{PaymentSessionKey, UpstreamTlcKey};
use crate::store::store_trait::{FiberStore, PrefixIterOptions};
use crate::store::NodeNamespace;
use fiber_store::backend::{BatchWriter, StorageBackend, TakeWhileFn};
use fiber_store::iterator::{IteratorDirection, KVPair};
use fiber_store::StoreError;

use std::path::Path;
use std::sync::Arc;

#[cfg(not(target_arch = "wasm32"))]
use crate::cch::{CchOrderStore, CchStoreError};
use crate::fiber::gossip::GossipMessageStore;
use crate::fiber::onchain_tlc_reconcile::OnChainTlcSettlement;
use crate::fiber::types::HoldTlc;
#[cfg(feature = "watchtower")]
use crate::watchtower::WatchtowerStore;
use crate::{
    fiber::{
        channel::{ChannelActorState, ChannelActorStateStore, ChannelOpenRecordStore},
        graph::NetworkGraphStateStore,
        network::NetworkActorStateStore,
        payment::{attempt_has_channel_work, PaymentSessionExt},
    },
    invoice::{CkbInvoice, CkbInvoiceStatus, InvoiceError, InvoiceStore, PreimageStore},
};
use ckb_types::packed::OutPoint;
use ckb_types::prelude::Entity;
use fiber_store::db_migrate::DbMigrate;
use fiber_store::migration::{
    MigrateConfirmFn, MigrateProgressFn, INIT_DB_VERSION, MIGRATION_VERSION_KEY,
};
use fiber_types::schema::*;
#[cfg(feature = "watchtower")]
use fiber_types::ChannelFeatures;
use fiber_types::{
    Attempt, AttemptStatus, BroadcastMessage, BroadcastMessageID, ChannelData,
    ChannelImmutableData, ChannelMutableData, ChannelOpenRecord, ChannelState, Cursor, Direction,
    Hash256, PaymentCustomRecords, PaymentSession, PaymentStatus, PersistentNetworkActorState,
    Pubkey, SettlementData, ShutdownSettlementRecord, TLCId, TimedResult, CURSOR_SIZE,
};
#[cfg(not(target_arch = "wasm32"))]
use fiber_types::{CchOrder, CchReceiveBtcOrderCreation, CchSendBtcOrderCreation};
#[cfg(feature = "watchtower")]
use fiber_types::{NodeId, RevocationData, WatchChannelKeys, WatchtowerSignerState};

use fiber_types::collections::{HashMap, HashSet};
use serde::{Deserialize, Serialize};
use tracing::info;
#[cfg(all(feature = "watchtower", not(any(target_arch = "wasm32", test))))]
use tracing::warn;

/// Wrapper around `fiber_store::Store` that embeds an optional watcher callback.
///
/// The watcher is invoked after specific write operations (invoice insert/update,
/// preimage insert, payment session insert) to notify interested components
/// (e.g. the CCH subsystem) of store changes.
///
/// All production code accesses the store through domain traits
/// (`InvoiceStore`, `PreimageStore`, etc.), never through the concrete type.
#[derive(Clone)]
pub struct Store {
    inner: fiber_store::Store,
    namespace: Option<NodeNamespace>,
    watcher: Option<Arc<dyn Fn(StoreChange) + Send + Sync>>,
    /// In-memory snapshots of channel states. `None` disables the cache.
    channel_cache: Option<Arc<ChannelStateCache>>,
    #[cfg(feature = "watchtower")]
    watchtower_write_locks: Arc<parking_lot::Mutex<HashMap<NodeId, Arc<parking_lot::Mutex<()>>>>>,
    #[cfg(feature = "watchtower")]
    watchtower_quota_counts: Arc<parking_lot::Mutex<WatchtowerQuotaCounts>>,
    #[cfg(feature = "watchtower")]
    onchain_tlc_settlement_write_lock: Arc<parking_lot::Mutex<()>>,
}

#[cfg(feature = "watchtower")]
#[derive(Default)]
struct WatchtowerQuotaCounts {
    initialized: bool,
    channels_total: usize,
    channels_per_node: HashMap<NodeId, usize>,
    preimages_total: usize,
    preimages_per_node: HashMap<NodeId, usize>,
    /// Per-node backoff floor preserved across `remove_watch_channel` so deleting a
    /// watched channel cannot reset an active `retry_after_ms` backoff window.
    node_retry_after_ms: HashMap<NodeId, u64>,
}

#[cfg(feature = "watchtower")]
impl WatchtowerQuotaCounts {
    fn record_retry_after(&mut self, node_id: &NodeId, retry_after_ms: u64) {
        let now_ms = crate::now_timestamp_as_millis_u64();
        self.node_retry_after_ms
            .retain(|_, &mut expiry| expiry > now_ms);
        if retry_after_ms > now_ms {
            let entry = self.node_retry_after_ms.entry(node_id.clone()).or_default();
            *entry = (*entry).max(retry_after_ms);
        }
    }

    fn retry_after(&self, node_id: &NodeId) -> u64 {
        self.node_retry_after_ms
            .get(node_id)
            .copied()
            .unwrap_or_default()
    }
    fn inc_channel(&mut self, node_id: &NodeId) {
        if self.initialized && *node_id != NodeId::local() {
            self.channels_total = self.channels_total.saturating_add(1);
            *self.channels_per_node.entry(node_id.clone()).or_default() += 1;
        }
    }

    fn dec_channel(&mut self, node_id: &NodeId) {
        if self.initialized && *node_id != NodeId::local() {
            self.channels_total = self.channels_total.saturating_sub(1);
            if let Some(count) = self.channels_per_node.get_mut(node_id) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    self.channels_per_node.remove(node_id);
                }
            }
        }
    }

    fn inc_preimage(&mut self, node_id: &NodeId) {
        if self.initialized && *node_id != NodeId::local() {
            self.preimages_total = self.preimages_total.saturating_add(1);
            *self.preimages_per_node.entry(node_id.clone()).or_default() += 1;
        }
    }

    fn dec_preimages(&mut self, node_id: &NodeId, removed: usize) {
        if self.initialized && removed > 0 && *node_id != NodeId::local() {
            self.preimages_total = self.preimages_total.saturating_sub(removed);
            if let Some(count) = self.preimages_per_node.get_mut(node_id) {
                *count = count.saturating_sub(removed);
                if *count == 0 {
                    self.preimages_per_node.remove(node_id);
                }
            }
        }
    }
}

#[cfg(feature = "watchtower")]
#[derive(Clone, Copy)]
enum WatchtowerPreimageCleanupTarget<'a> {
    Exact(&'a Hash256),
    ExactSet(&'a HashSet<Hash256>),
}

#[cfg(feature = "watchtower")]
impl WatchtowerPreimageCleanupTarget<'_> {
    fn matches(self, payment_hash: &Hash256) -> bool {
        match self {
            WatchtowerPreimageCleanupTarget::Exact(target) => payment_hash == target,
            WatchtowerPreimageCleanupTarget::ExactSet(targets) => targets.contains(payment_hash),
        }
    }
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store")
            .field("inner", &self.inner)
            .field("namespace", &self.namespace)
            .field("watcher", &self.watcher.as_ref().map(|_| "..."))
            .finish()
    }
}

impl Store {
    /// Create a logical node store backed by this store's physical database.
    pub fn namespaced(&self, namespace: NodeNamespace) -> Self {
        Self {
            inner: self.inner.clone(),
            namespace: Some(namespace),
            // Watchers observe one logical node's state changes. Inheriting
            // Public T's watcher would expose hosted tenant invoices and
            // payments to Public T consumers such as CCH.
            watcher: None,
            channel_cache: self.channel_cache.clone(),
            #[cfg(feature = "watchtower")]
            watchtower_write_locks: self.watchtower_write_locks.clone(),
            #[cfg(feature = "watchtower")]
            watchtower_quota_counts: self.watchtower_quota_counts.clone(),
            #[cfg(feature = "watchtower")]
            onchain_tlc_settlement_write_lock: self.onchain_tlc_settlement_write_lock.clone(),
        }
    }

    pub(super) fn namespace(&self) -> Option<&NodeNamespace> {
        self.namespace.as_ref()
    }

    /// Return all hosted tenant namespaces that have persisted state in this
    /// physical store.
    pub fn hosted_tenant_namespaces(&self) -> Vec<NodeNamespace> {
        let mut seen = HashSet::default();
        let mut namespaces = Vec::new();
        for (key, _) in self
            .inner
            .prefix_iterator(NodeNamespace::physical_prefix().to_vec())
        {
            if let Some(namespace) = NodeNamespace::parse_hosted_tenant_from_physical_key(&key) {
                if seen.insert(namespace.clone()) {
                    namespaces.push(namespace);
                }
            }
        }
        namespaces
    }

    /// Initialize or migrate this logical store to the current Fiber schema.
    ///
    /// A namespaced store owns its own migration version key, so migrations
    /// scan only that node's logical keyspace.
    pub fn ensure_current_schema(&self) -> Result<(), String> {
        run_auto_migrate(self, Box::new(|_| true), Box::new(|_| {}))
    }

    fn namespace_prefix(&self) -> Option<Vec<u8>> {
        self.namespace.as_ref().map(NodeNamespace::key_prefix)
    }

    fn physical_key(&self, key: &[u8]) -> Vec<u8> {
        let Some(mut physical_key) = self.namespace_prefix() else {
            return key.to_vec();
        };
        physical_key.extend_from_slice(key);
        physical_key
    }

    fn restore_payment_session(&self, session: PaymentSession) -> PaymentSession {
        session.init_attempts(self)
    }

    /// Resolve a list view without probing channels for unindexed historical failures.
    /// This compatibility shortcut is deliberately not used for settlement or notifications.
    fn filter_payment_session(
        &self,
        session: PaymentSession,
        status: Option<PaymentStatus>,
    ) -> Option<PaymentSession> {
        if session.status.is_final()
            && status.is_some_and(|wanted| {
                session.status != wanted
                    && !(session.status == PaymentStatus::Failed
                        && matches!(wanted, PaymentStatus::Success | PaymentStatus::Inflight))
            })
        {
            return None;
        }
        let mut session = self.restore_payment_session(session);
        // Channel work can only promote Failed to Inflight, never to Success.
        if status.is_some_and(|wanted| {
            session.status != wanted
                && !(session.status == PaymentStatus::Failed && wanted == PaymentStatus::Inflight)
        }) {
            return None;
        }
        if session.status == PaymentStatus::Failed {
            let pending = session.attempts().any(Attempt::is_inflight)
                || session.attempts().any(|attempt| {
                    attempt
                        .first_hop_channel_outpoint()
                        .is_some_and(|outpoint| {
                            let key = KeyValue::AttemptChannelIndex((
                                outpoint.clone(),
                                attempt.session_key(),
                                attempt.id,
                            ))
                            .key();
                            self.get(key).is_some() && attempt_has_channel_work(attempt, self)
                        })
                });
            if pending {
                // List views only: neither the session record nor its attempts are rewritten.
                session.status = PaymentStatus::Inflight;
            }
        }
        if status.is_some_and(|wanted| session.status != wanted) {
            None
        } else {
            Some(session)
        }
    }

    /// Shut down the browser database after all actors and background writes stop.
    #[cfg(target_arch = "wasm32")]
    pub fn shutdown(self) {
        self.inner.shutdown();
    }

    /// Set a watcher callback that will be invoked on relevant store changes.
    pub fn set_watcher(&mut self, watcher: Arc<dyn Fn(StoreChange) + Send + Sync>) {
        self.watcher = Some(watcher);
    }

    /// Whether every write waits for the disk, see `FiberConfig::store_sync_writes`.
    pub fn sync_writes(&self) -> bool {
        self.inner.sync_writes()
    }

    fn notify(&self, change: StoreChange) {
        if let Some(ref watcher) = self.watcher {
            watcher(change);
        }
    }

    fn channel_owns_attempt(&self, channel_outpoint: &OutPoint, attempt: &Attempt) -> bool {
        self.get_channel_state_by_outpoint(channel_outpoint)
            .is_some_and(|channel_state| channel_state.owns_payment_attempt(attempt))
    }

    /// The channel records with the read cache: the only place a single channel record is read or
    /// written. Bulk reads (`get_all_channel_states`, index scans) decode the prefix themselves.
    pub(crate) fn channel_states(&self) -> ChannelStates<'_> {
        ChannelStates::new(self, self.channel_cache.as_ref())
    }

    #[cfg(feature = "watchtower")]
    fn watchtower_write_lock(&self, node_id: &NodeId) -> Arc<parking_lot::Mutex<()>> {
        self.watchtower_write_locks
            .lock()
            .entry(node_id.clone())
            .or_insert_with(|| Arc::new(parking_lot::Mutex::new(())))
            .clone()
    }

    #[cfg(feature = "watchtower")]
    fn local_watchtower_node_id(&self, channel_id: &Hash256) -> Option<NodeId> {
        // Hosted channel state is namespaced, but its host watchtower keeps
        // snapshots and settlement proofs in the root store. Resolve ownership
        // from this namespace before reading those shared rows.
        if self.namespace.is_some() {
            let state = self.get_channel_actor_state(channel_id)?;
            Some(NodeId::from_bytes(
                state.get_local_pubkey().serialize().to_vec(),
            ))
        } else {
            Some(NodeId::local())
        }
    }
}

/// A write batch that applies one node namespace to every physical key.
pub struct StoreBatch {
    inner: fiber_store::Batch,
    namespace_prefix: Option<Vec<u8>>,
}

impl StoreBatch {
    fn physical_key(&self, key: &[u8]) -> Vec<u8> {
        let Some(namespace_prefix) = &self.namespace_prefix else {
            return key.to_vec();
        };
        let mut physical_key = Vec::with_capacity(namespace_prefix.len() + key.len());
        physical_key.extend_from_slice(namespace_prefix);
        physical_key.extend_from_slice(key);
        physical_key
    }
}

impl BatchWriter for StoreBatch {
    fn put<K: AsRef<[u8]>, V: AsRef<[u8]>>(&mut self, key: K, value: V) {
        self.inner.put(self.physical_key(key.as_ref()), value)
    }

    fn delete<K: AsRef<[u8]>>(&mut self, key: K) {
        self.inner.delete(self.physical_key(key.as_ref()))
    }

    fn commit(self) {
        self.inner.commit()
    }
}

impl StorageBackend for Store {
    type Batch = StoreBatch;

    fn sync_writes(&self) -> bool {
        self.inner.sync_writes()
    }

    fn get<K: AsRef<[u8]>>(&self, key: K) -> Option<Vec<u8>> {
        self.inner.get(self.physical_key(key.as_ref()))
    }

    fn multi_get<K: AsRef<[u8]>>(&self, keys: &[K]) -> Vec<Option<Vec<u8>>> {
        let physical_keys: Vec<Vec<u8>> = keys
            .iter()
            .map(|key| self.physical_key(key.as_ref()))
            .collect();
        self.inner.multi_get(&physical_keys)
    }

    fn put<K: AsRef<[u8]>, V: AsRef<[u8]>>(&self, key: K, value: V) {
        self.inner.put(self.physical_key(key.as_ref()), value)
    }

    fn delete<K: AsRef<[u8]>>(&self, key: K) {
        self.inner.delete(self.physical_key(key.as_ref()))
    }

    fn batch(&self) -> Self::Batch {
        StoreBatch {
            inner: self.inner.batch(),
            namespace_prefix: self.namespace_prefix(),
        }
    }

    fn collect_iterator(
        &self,
        start: Vec<u8>,
        direction: IteratorDirection,
        take_while_fn: TakeWhileFn,
        limit: usize,
    ) -> Vec<KVPair> {
        let Some(namespace_prefix) = self.namespace_prefix() else {
            return self
                .inner
                .collect_iterator(start, direction, take_while_fn, limit);
        };
        let mut physical_start = namespace_prefix.clone();
        physical_start.extend_from_slice(&start);
        let physical_namespace_prefix = namespace_prefix.clone();
        self.inner
            .collect_iterator(
                physical_start,
                direction,
                Box::new(move |physical_key| {
                    physical_key
                        .strip_prefix(physical_namespace_prefix.as_slice())
                        .is_some_and(&take_while_fn)
                }),
                limit,
            )
            .into_iter()
            .filter_map(|mut kv| {
                kv.key = kv.key.strip_prefix(namespace_prefix.as_slice())?.to_vec();
                Some(kv)
            })
            .collect()
    }

    fn backup(&self, path: &Path) -> Result<(), StoreError> {
        self.inner.backup(path)
    }

    fn restore(&self, restore_path: &Path, db_path: &Path) -> Result<(), StoreError> {
        // The snapshots describe the database that is about to be replaced.
        if let Some(cache) = &self.channel_cache {
            cache.clear();
        }
        self.inner.restore(restore_path, db_path)
    }
}

#[derive(Copy, Clone)]
enum ChannelTimestamp {
    ChannelAnnouncement(),
    ChannelUpdateOfNode1(),
    ChannelUpdateOfNode2(),
}

pub(crate) fn serialize_to_vec<T: ?Sized + Serialize>(value: &T, field_name: &str) -> Vec<u8> {
    bincode::serialize(value)
        .unwrap_or_else(|e| panic!("serialization of {} failed: {}", field_name, e))
}

pub(crate) fn deserialize_from<'a, T>(slice: &'a [u8], field_name: &str) -> T
where
    T: serde::Deserialize<'a>,
{
    bincode::deserialize(slice)
        .unwrap_or_else(|e| panic!("deserialization of {} failed: {}", field_name, e))
}

pub(super) fn deserialize_channel_state_parts(
    id: &Hash256,
    mutable: &[u8],
    immutable: &[u8],
) -> ChannelActorState {
    fiber_types::channel_v2_validation::decode_channel_actor_data_parts(id, mutable, immutable)
        .unwrap_or_else(|e| panic!("deserialization of ChannelActorState failed: {e}"))
        .into()
}

pub(super) fn channel_mutable_key(id: &Hash256) -> Vec<u8> {
    [&[CHANNEL_ACTOR_STATE_PREFIX], id.as_ref()].concat()
}

pub(super) fn channel_immutable_key(id: &Hash256) -> Vec<u8> {
    [&[CHANNEL_IMMUTABLE_STATE_PREFIX], id.as_ref()].concat()
}

/// Queue the two channel records plus their indexes into one atomic batch.
// `store` is only read by the debug assertion.
#[cfg_attr(not(debug_assertions), allow(unused_variables))]
pub(super) fn stage_channel_actor_state(
    store: &Store,
    batch: &mut impl BatchWriter,
    state: ChannelActorState,
    write_immutable: bool,
) {
    let id = state.id;
    let channel_state = state.state;
    let remote_pubkey = state.get_remote_pubkey();
    let funding_outpoint = state.get_funding_transaction_outpoint();

    let kv = KeyValue::PubkeyChannelId((remote_pubkey, id), channel_state);
    batch.put(kv.key(), kv.value());
    if let Some(outpoint) = funding_outpoint {
        let kv = KeyValue::OutPointChannelId(outpoint, id);
        batch.put(kv.key(), kv.value());
    }

    // `write_immutable` is decided by the caller: a normal persist of an established channel
    // keeps the record that is already there, a rewrite from another id has to write it.
    // shortcut: a fixed field changed after ChannelReady is only caught by the debug assertion
    // below; release builds keep the old fixed record, so a cached snapshot (built from the
    // in-memory state) and a reloaded one would disagree. Upgrade if any runtime path needs to
    // rewrite a field listed in ChannelImmutableData.
    let (immutable, mutable) = state.core.into_parts();
    let kv = KeyValue::ChannelMutableState(id, mutable);
    batch.put(kv.key(), kv.value());
    if write_immutable {
        let kv = KeyValue::ChannelImmutableState(id, immutable);
        batch.put(kv.key(), kv.value());
    } else {
        #[cfg(debug_assertions)]
        debug_assert_immutable_unchanged(store, &id, &immutable);
    }
}

/// Catch a field that was classified as immutable but is written on a live channel.
#[cfg(debug_assertions)]
fn debug_assert_immutable_unchanged(store: &Store, id: &Hash256, immutable: &ChannelImmutableData) {
    let Some(stored) = store.get(channel_immutable_key(id)) else {
        panic!("channel {id}: established state has no immutable record");
    };
    let stored: ChannelImmutableData = bincode::deserialize(&stored)
        .unwrap_or_else(|e| panic!("stored immutable record of channel {id} is invalid: {e}"));
    let differing = stored.differing_fields(immutable);
    debug_assert!(
        differing.is_empty(),
        "channel {id}: immutable fields changed after the channel was established: {differing:?}"
    );
}

/// Exact decode of one stored record, reporting trailing bytes.
fn check_exact<T: serde::de::DeserializeOwned>(
    value: &[u8],
    what: &str,
    errors: &mut HashSet<String>,
) -> Option<T> {
    use bincode::Options;
    match bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_limit(value.len() as u64)
        .reject_trailing_bytes()
        .deserialize::<T>(value)
    {
        Ok(value) => Some(value),
        Err(e) => {
            errors.insert(format!("Failed to deserialize {what}: {e}"));
            None
        }
    }
}

fn channel_id(key: &[u8], what: &str, errors: &mut HashSet<String>) -> Option<Hash256> {
    match key.get(1..).and_then(|id| <[u8; 32]>::try_from(id).ok()) {
        Some(id) => Some(id.into()),
        None => {
            errors.insert(format!("{what}: key does not end in a channel id"));
            None
        }
    }
}

/// Check one stored channel-side record (both halves of a channel, an opening record, a watchtower
/// channel) against the layout the database is in, collecting every problem it finds.
///
/// `check_validate` runs this after the migration preflight, which validates the same records while
/// its version is the current one; these checks are what remains once a schema bump retires that
/// migration, so they are kept separate to be testable on their own.
pub(crate) fn validate_stored_channel_record(
    store: &Store,
    key: &[u8],
    value: &[u8],
    split_schema: bool,
    errors: &mut HashSet<String>,
) {
    match key[0] {
        // Prefix 0 holds the mutable half in a split database and the whole record before it.
        CHANNEL_ACTOR_STATE_PREFIX => {
            let Some(id) = channel_id(key, "CHANNEL_ACTOR_STATE_PREFIX", errors) else {
                return;
            };
            if !split_schema {
                // An upgradeable database still holds released layouts, which only the
                // migration can read; it validates them in its preflight.
                return;
            }
            // The two records together are the channel, so they are checked the way the store
            // reads them (the decoder reports a missing fixed record too).
            match store.get(channel_immutable_key(&id)) {
                Some(immutable) => {
                    if let Err(e) = fiber_types::channel_v2_validation::
                            decode_and_validate_channel_actor_data_parts(&id, value, &immutable)
                        {
                            errors.insert(format!("channel {id}: {e}"));
                        }
                }
                None => {
                    errors.insert(format!(
                        "channel {id}: mutable record without its fixed record"
                    ));
                }
            }
        }
        CHANNEL_IMMUTABLE_STATE_PREFIX => {
            let Some(id) = channel_id(key, "CHANNEL_IMMUTABLE_STATE_PREFIX", errors) else {
                return;
            };
            let Some(immutable) =
                check_exact::<ChannelImmutableData>(value, "channel fixed", errors)
            else {
                return;
            };
            if immutable.id != id {
                errors.insert(format!("channel {id}: fixed record holds another id"));
            }
            if store.get(channel_mutable_key(&id)).is_none() {
                errors.insert(format!(
                    "channel {id}: fixed record without its mutable record"
                ));
            }
        }
        CHANNEL_OPEN_RECORD_PREFIX => {
            if !split_schema {
                // A released record carries the legacy feature byte, which the current type
                // rejects; the migration validates it.
                return;
            }
            let Some(record) =
                check_exact::<ChannelOpenRecord>(value, "channel open record", errors)
            else {
                return;
            };
            if key.get(1..) != Some(record.channel_id.as_ref()) {
                errors.insert(format!(
                    "channel open record {}: key holds another id",
                    record.channel_id
                ));
            }
        }
        WATCHTOWER_CHANNEL_PREFIX => {
            if !split_schema {
                return;
            }
            let Some(record) = check_exact::<ChannelData>(value, "watchtower channel", errors)
            else {
                return;
            };
            if key.len() < 33 || key[key.len() - 32..] != record.channel_id.as_ref()[..] {
                errors.insert(format!(
                    "watchtower channel {}: key holds another id",
                    record.channel_id
                ));
            }
        }
        // Only the four channel-side prefixes reach here.
        _ => {}
    }
}

/// Both durable records read from a single database snapshot.
#[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
#[derive(PartialEq, Eq)]
pub struct ChannelRecords {
    id: Hash256,
    mutable: Vec<u8>,
    immutable: Vec<u8>,
}

#[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
impl ChannelRecords {
    /// Decode the captured records without consulting Fiber's cache.
    pub fn decode(&self) -> ChannelActorState {
        deserialize_channel_state_parts(&self.id, &self.mutable, &self.immutable)
    }

    /// Bytes of the record that must stay fixed once the channel is established.
    pub fn immutable(&self) -> &[u8] {
        &self.immutable
    }

    fn from_rows(id: Hash256, [mutable, immutable]: [Option<Vec<u8>>; 2]) -> Option<Self> {
        match (mutable, immutable) {
            (Some(mutable), Some(immutable)) => Some(Self {
                id,
                mutable,
                immutable,
            }),
            (None, None) => None,
            (Some(_), None) => panic!("DST channel {id}: missing immutable record"),
            (None, Some(_)) => panic!("DST channel {id}: missing mutable record"),
        }
    }
}

#[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
impl Store {
    pub(crate) fn simulation_all_stored_preimages(&self) -> Vec<(Hash256, Hash256)> {
        use std::collections::BTreeSet;

        let mut seen: BTreeSet<(Hash256, Hash256)> = BTreeSet::new();
        for kv in self.collect_by_prefix(&[PREIMAGE_PREFIX]) {
            if kv.key.len() == 33 {
                let hash = Hash256::from(
                    <[u8; 32]>::try_from(&kv.key[1..33]).expect("32-byte payment hash"),
                );
                let preimage: Hash256 = deserialize_from(&kv.value, "Hash256");
                seen.insert((hash, preimage));
            }
        }
        #[cfg(feature = "watchtower")]
        for kv in self.collect_by_prefix(&[WATCHTOWER_PREIMAGE_PREFIX]) {
            if kv.key.len() >= 33 {
                let hash = Hash256::from(
                    <[u8; 32]>::try_from(&kv.key[1..33]).expect("32-byte payment hash"),
                );
                let preimage: Hash256 = deserialize_from(&kv.value, "Hash256");
                seen.insert((hash, preimage));
            }
        }
        for session in self.get_all_payment_sessions() {
            if let Some(preimage) = session.payment_preimage() {
                seen.insert((session.payment_hash(), preimage));
            }
        }
        seen.into_iter().collect()
    }

    pub(crate) fn simulation_all_attempt_channel_index_entries(
        &self,
    ) -> Vec<(PaymentSessionKey, u64)> {
        let mut out = Vec::new();
        for kv in self.collect_by_prefix(&[ATTEMPT_CHANNEL_INDEX_PREFIX]) {
            if !matches!(kv.key.len(), 77 | 117) {
                continue;
            }
            let session_end = kv.key.len() - 8;
            let session_key = PaymentSessionKey {
                payment_hash: Hash256::from(
                    <[u8; 32]>::try_from(&kv.key[37..69]).expect("32-byte payment hash"),
                ),
                upstream_tlc_key: (session_end == 109).then(|| UpstreamTlcKey {
                    incoming_channel_id: Hash256::from(
                        <[u8; 32]>::try_from(&kv.key[69..101]).expect("32-byte upstream channel"),
                    ),
                    incoming_tlc_id: u64::from_le_bytes(
                        kv.key[101..109].try_into().expect("8-byte upstream TLC"),
                    ),
                }),
            };
            let attempt_id =
                u64::from_le_bytes(kv.key[session_end..].try_into().expect("8-byte attempt id"));
            out.push((session_key, attempt_id));
        }
        out
    }

    pub(crate) fn simulation_channel_records(&self, id: &Hash256) -> Option<ChannelRecords> {
        let rows = self.multi_get(&[channel_mutable_key(id), channel_immutable_key(id)]);
        ChannelRecords::from_rows(*id, rows.try_into().expect("two keys requested"))
    }

    pub(crate) fn simulation_cached_channel_matches_disk(&self, id: &Hash256) -> Option<bool> {
        let cached = self.channel_states().cache_peek(id)?;
        let (immutable, mutable) = cached.core.into_parts();
        Some(self.simulation_channel_records(id).is_some_and(|records| {
            serialize_to_vec(&immutable, "ChannelImmutableState") == records.immutable
                && serialize_to_vec(&mutable, "ChannelMutableState") == records.mutable
        }))
    }

    pub(crate) fn simulation_indexed_funding_outpoints(&self, id: &Hash256) -> Vec<OutPoint> {
        self.collect_by_prefix(&[CHANNEL_OUTPOINT_CHANNEL_ID_PREFIX])
            .into_iter()
            .filter(|kv| deserialize_from::<Hash256>(&kv.value, "ChannelId") == *id)
            .map(|kv| OutPoint::from_slice(&kv.key[1..]).expect("decode indexed funding outpoint"))
            .collect()
    }

    pub(crate) fn simulation_all_invoice_statuses(&self) -> Vec<(Hash256, CkbInvoiceStatus)> {
        let mut out: Vec<(Hash256, CkbInvoiceStatus)> = self
            .collect_by_prefix(&[CKB_INVOICE_STATUS_PREFIX])
            .into_iter()
            .filter_map(|kv| {
                let raw: [u8; 32] = kv.key.get(1..)?.try_into().ok()?;
                let status: CkbInvoiceStatus = deserialize_from(&kv.value, "CkbInvoiceStatus");
                Some((Hash256::from(raw), status))
            })
            .collect();
        out.sort_by_key(|(hash, _)| *hash);
        out
    }

    pub(crate) fn simulation_unpaid_invoice_preimages(&self) -> Vec<(Hash256, Hash256)> {
        let mut out = Vec::new();
        for (hash, status) in self.simulation_all_invoice_statuses() {
            if status != CkbInvoiceStatus::Paid {
                if let Some(preimage) = self.get_preimage(&hash) {
                    out.push((hash, preimage));
                }
            }
        }
        out
    }

    pub(crate) fn simulation_verify_payment_hash_index(&self) -> Result<(), String> {
        use std::collections::{BTreeMap, BTreeSet};

        let mut expected_by_channel: BTreeMap<Hash256, BTreeSet<Hash256>> = BTreeMap::new();
        let mut expected_pairs: BTreeSet<(Hash256, Hash256)> = BTreeSet::new();
        for kv in self.collect_by_prefix(&[CHANNEL_ACTOR_STATE_PREFIX]) {
            let channel_id: [u8; 32] = kv
                .key
                .get(1..)
                .and_then(|bytes| bytes.try_into().ok())
                .ok_or_else(|| format!("malformed channel key len={}", kv.key.len()))?;
            let channel_id = Hash256::from(channel_id);
            let Some(records) = self.simulation_channel_records(&channel_id) else {
                continue;
            };
            let state = records.decode();
            let hashes = state.pending_payment_hashes();
            if !hashes.is_empty() {
                for &hash in &hashes {
                    expected_pairs.insert((hash, channel_id));
                }
                expected_by_channel.insert(channel_id, hashes);
            }
        }

        let mut actual_by_channel: BTreeMap<Hash256, BTreeSet<Hash256>> = BTreeMap::new();
        for kv in self.collect_by_prefix(&[CHANNEL_PAYMENT_HASHES_PREFIX]) {
            let channel_id: [u8; 32] = kv
                .key
                .get(1..)
                .and_then(|bytes| bytes.try_into().ok())
                .ok_or_else(|| {
                    format!("malformed channel-payment-hashes key len={}", kv.key.len())
                })?;
            let channel_id = Hash256::from(channel_id);
            let hashes: Vec<Hash256> = deserialize_from(kv.value.as_ref(), "ChannelPaymentHashes");
            if hashes.is_empty() {
                return Err(format!(
                    "empty CHANNEL_PAYMENT_HASHES_PREFIX row for channel {channel_id}"
                ));
            }
            if !hashes.windows(2).all(|pair| pair[0] < pair[1]) {
                return Err(format!(
                    "unsorted or duplicate CHANNEL_PAYMENT_HASHES_PREFIX row for channel {channel_id}"
                ));
            }
            actual_by_channel.insert(channel_id, hashes.into_iter().collect());
        }
        if actual_by_channel != expected_by_channel {
            return Err(format!(
                "CHANNEL_PAYMENT_HASHES_PREFIX mismatch: actual={actual_by_channel:?}, expected={expected_by_channel:?}"
            ));
        }

        let mut actual_pairs: BTreeSet<(Hash256, Hash256)> = BTreeSet::new();
        for kv in self.collect_by_prefix(&[PAYMENT_HASH_CHANNEL_ID_PREFIX]) {
            if kv.key.len() != 65 || !kv.value.is_empty() {
                return Err(format!(
                    "malformed PAYMENT_HASH_CHANNEL_ID_PREFIX row: key_len={}, val_len={}",
                    kv.key.len(),
                    kv.value.len()
                ));
            }
            let payment_hash =
                Hash256::from(<[u8; 32]>::try_from(&kv.key[1..33]).expect("32-byte payment hash"));
            let channel_id =
                Hash256::from(<[u8; 32]>::try_from(&kv.key[33..65]).expect("32-byte channel id"));
            actual_pairs.insert((payment_hash, channel_id));
        }
        if actual_pairs != expected_pairs {
            return Err(format!(
                "PAYMENT_HASH_CHANNEL_ID_PREFIX mismatch: actual={actual_pairs:?}, expected={expected_pairs:?}"
            ));
        }
        Ok(())
    }

    #[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
    pub(crate) fn simulation_verify_store_index_bijections(&self) -> Result<(), String> {
        use std::collections::BTreeSet;

        let mut actor_channel_ids: BTreeSet<Hash256> = BTreeSet::new();
        for kv in self.collect_by_prefix(&[CHANNEL_ACTOR_STATE_PREFIX]) {
            if kv.key.len() == 33 {
                actor_channel_ids.insert(Hash256::from(
                    <[u8; 32]>::try_from(&kv.key[1..33]).expect("32-byte channel id"),
                ));
            }
        }
        // Prefix 1 (CHANNEL_IMMUTABLE_STATE_PREFIX) must never outlive prefix 0.
        for kv in self.collect_by_prefix(&[CHANNEL_IMMUTABLE_STATE_PREFIX]) {
            if kv.key.len() != 33 {
                return Err(format!(
                    "malformed CHANNEL_IMMUTABLE_STATE_PREFIX key len={}",
                    kv.key.len()
                ));
            }
            let cid =
                Hash256::from(<[u8; 32]>::try_from(&kv.key[1..33]).expect("32-byte channel id"));
            if !actor_channel_ids.contains(&cid) {
                return Err(format!(
                    "orphan CHANNEL_IMMUTABLE_STATE_PREFIX row for missing channel {cid}"
                ));
            }
        }
        // Prefix 64 (PUBKEY_CHANNEL_ID_PREFIX) must only reference existing channels.
        for kv in self.collect_by_prefix(&[PUBKEY_CHANNEL_ID_PREFIX]) {
            if kv.key.len() != 66 {
                return Err(format!(
                    "malformed PUBKEY_CHANNEL_ID_PREFIX key len={}",
                    kv.key.len()
                ));
            }
            let cid =
                Hash256::from(<[u8; 32]>::try_from(&kv.key[34..66]).expect("32-byte channel id"));
            if !actor_channel_ids.contains(&cid) {
                return Err(format!(
                    "orphan PUBKEY_CHANNEL_ID_PREFIX row for missing channel {cid}"
                ));
            }
        }
        // Prefix 65 (CHANNEL_OUTPOINT_CHANNEL_ID_PREFIX) must only reference existing channels.
        for kv in self.collect_by_prefix(&[CHANNEL_OUTPOINT_CHANNEL_ID_PREFIX]) {
            let cid: Hash256 = deserialize_from(kv.value.as_ref(), "ChannelId");
            if !actor_channel_ids.contains(&cid) {
                return Err(format!(
                    "orphan CHANNEL_OUTPOINT_CHANNEL_ID_PREFIX row for missing channel {cid}"
                ));
            }
        }
        // Watchtower preimage primary (225: [225, payment_hash(32), node_id(..)]) and reverse
        // index (226: [226, node_id(..), payment_hash(32)]) must be in exact bijection.
        #[cfg(feature = "watchtower")]
        {
            let mut primary_pairs: BTreeSet<(Vec<u8>, Hash256)> = BTreeSet::new();
            for kv in self.collect_by_prefix(&[WATCHTOWER_PREIMAGE_PREFIX]) {
                if kv.key.len() < 33 {
                    return Err(format!(
                        "malformed WATCHTOWER_PREIMAGE_PREFIX key len={}",
                        kv.key.len()
                    ));
                }
                let hash = Hash256::from(
                    <[u8; 32]>::try_from(&kv.key[1..33]).expect("32-byte payment hash"),
                );
                let node_id = kv.key[33..].to_vec();
                primary_pairs.insert((node_id, hash));
            }
            let mut reverse_pairs: BTreeSet<(Vec<u8>, Hash256)> = BTreeSet::new();
            for kv in self.collect_by_prefix(&[WATCHTOWER_NODE_PAYMENTHASH_PREFIX]) {
                if kv.key.len() < 33 {
                    return Err(format!(
                        "malformed WATCHTOWER_NODE_PAYMENTHASH_PREFIX key len={}",
                        kv.key.len()
                    ));
                }
                let split = kv.key.len() - 32;
                let node_id = kv.key[1..split].to_vec();
                let hash = Hash256::from(
                    <[u8; 32]>::try_from(&kv.key[split..]).expect("32-byte payment hash"),
                );
                reverse_pairs.insert((node_id, hash));
            }
            if primary_pairs != reverse_pairs {
                return Err(format!(
                    "WATCHTOWER_PREIMAGE_PREFIX / WATCHTOWER_NODE_PAYMENTHASH_PREFIX mismatch: primary={} reverse={}",
                    primary_pairs.len(),
                    reverse_pairs.len()
                ));
            }
        }
        Ok(())
    }

    #[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
    pub(crate) fn simulation_verify_attempt_channel_index(&self) -> Result<(), String> {
        use fiber_types::PaymentSessionKey;

        for kv in self.collect_by_prefix(&[ATTEMPT_CHANNEL_INDEX_PREFIX]) {
            if !matches!(kv.key.len(), 77 | 117) || !kv.value.is_empty() {
                return Err(format!(
                    "malformed ATTEMPT_CHANNEL_INDEX_PREFIX row: key_len={}, val_len={}",
                    kv.key.len(),
                    kv.value.len()
                ));
            }
            let session_end = kv.key.len() - 8;
            let session_key = PaymentSessionKey {
                payment_hash: Hash256::from(
                    <[u8; 32]>::try_from(&kv.key[37..69]).expect("32-byte payment hash"),
                ),
                upstream_tlc_key: (session_end == 109).then(|| UpstreamTlcKey {
                    incoming_channel_id: Hash256::from(
                        <[u8; 32]>::try_from(&kv.key[69..101]).expect("32-byte upstream channel"),
                    ),
                    incoming_tlc_id: u64::from_le_bytes(
                        kv.key[101..109].try_into().expect("8-byte upstream TLC"),
                    ),
                }),
            };
            let attempt_id =
                u64::from_le_bytes(kv.key[session_end..].try_into().expect("8-byte attempt id"));
            let Some(attempt) = self.get_attempt(session_key, attempt_id) else {
                return Err(format!(
                    "orphan ATTEMPT_CHANNEL_INDEX_PREFIX row for missing attempt ({session_key:?}, {attempt_id})"
                ));
            };
            let indexed_outpoint = OutPoint::from_slice(&kv.key[1..37]).map_err(|err| {
                format!("malformed OutPoint in ATTEMPT_CHANNEL_INDEX_PREFIX key: {err}")
            })?;
            if attempt.first_hop_channel_outpoint() != Some(&indexed_outpoint) {
                return Err(format!(
                    "stale ATTEMPT_CHANNEL_INDEX_PREFIX outpoint {indexed_outpoint:?} != attempt.first_hop {:?} for ({session_key:?}, {attempt_id})",
                    attempt.first_hop_channel_outpoint()
                ));
            }
        }
        Ok(())
    }

    /// Comprehensive cross-prefix storage invariant audit covering all 28 persisted prefixes in
    /// `fiber_types::schema`: bidirectional index checks, parent existence, invoice/preimage
    /// cryptographic consistency, gossip timestamp coherence, CCH creation/order mutual exclusion,
    /// and watchtower companion-row ownership.
    #[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
    pub(crate) fn simulation_verify_all_store_invariants(&self) -> Result<(), String> {
        use std::collections::{BTreeMap, BTreeSet};

        // 1. Exact bijection between prefix 0 (mutable) and prefix 1 (immutable) channel rows.
        //    Must run BEFORE `simulation_verify_payment_hash_index`, which decodes (0, 1) pairs.
        let mut actor_channel_ids: BTreeSet<Hash256> = BTreeSet::new();
        for kv in self.collect_by_prefix(&[CHANNEL_ACTOR_STATE_PREFIX]) {
            if kv.key.len() != 33 {
                return Err(format!(
                    "malformed CHANNEL_ACTOR_STATE_PREFIX key len={}",
                    kv.key.len()
                ));
            }
            let cid =
                Hash256::from(<[u8; 32]>::try_from(&kv.key[1..33]).expect("32-byte channel id"));
            actor_channel_ids.insert(cid);
        }
        let mut immutable_channel_ids: BTreeSet<Hash256> = BTreeSet::new();
        for kv in self.collect_by_prefix(&[CHANNEL_IMMUTABLE_STATE_PREFIX]) {
            if kv.key.len() != 33 {
                return Err(format!(
                    "malformed CHANNEL_IMMUTABLE_STATE_PREFIX key len={}",
                    kv.key.len()
                ));
            }
            let cid =
                Hash256::from(<[u8; 32]>::try_from(&kv.key[1..33]).expect("32-byte channel id"));
            immutable_channel_ids.insert(cid);
        }
        if actor_channel_ids != immutable_channel_ids {
            return Err(format!(
                "CHANNEL_ACTOR_STATE_PREFIX (0) / CHANNEL_IMMUTABLE_STATE_PREFIX (1) mismatch: mutable={} immutable={}",
                actor_channel_ids.len(),
                immutable_channel_ids.len()
            ));
        }

        self.simulation_verify_payment_hash_index()?;
        self.simulation_verify_store_index_bijections()?;
        self.simulation_verify_attempt_channel_index()?;

        // 2. Prefix 49 (CHANNEL_SHUTDOWN_SETTLEMENT_PREFIX) must reference existing channel 0.
        for kv in self.collect_by_prefix(&[CHANNEL_SHUTDOWN_SETTLEMENT_PREFIX]) {
            if kv.key.len() != 33 {
                return Err(format!(
                    "malformed CHANNEL_SHUTDOWN_SETTLEMENT_PREFIX key len={}",
                    kv.key.len()
                ));
            }
            let cid =
                Hash256::from(<[u8; 32]>::try_from(&kv.key[1..33]).expect("32-byte channel id"));
            if !actor_channel_ids.contains(&cid) {
                return Err(format!(
                    "orphan CHANNEL_SHUTDOWN_SETTLEMENT_PREFIX (49) row for missing channel {cid}"
                ));
            }
        }

        // 3. Prefix 32 (CKB_INVOICE_PREFIX) <-> 34 (CKB_INVOICE_STATUS_PREFIX) exact bijection,
        //    and 35 (INVOICE_PREIMAGE_PREFIX) -> 32 & 33, plus hash(preimage) == key.
        let mut invoices: BTreeMap<Hash256, CkbInvoice> = BTreeMap::new();
        for kv in self.collect_by_prefix(&[CKB_INVOICE_PREFIX]) {
            if kv.key.len() != 33 {
                return Err(format!(
                    "malformed CKB_INVOICE_PREFIX key len={}",
                    kv.key.len()
                ));
            }
            let hash =
                Hash256::from(<[u8; 32]>::try_from(&kv.key[1..33]).expect("32-byte payment hash"));
            let invoice: CkbInvoice = deserialize_from(&kv.value, "CkbInvoice");
            if *invoice.payment_hash() != hash {
                return Err(format!(
                    "CKB_INVOICE_PREFIX (32) key {hash} != invoice.payment_hash {}",
                    invoice.payment_hash()
                ));
            }
            invoices.insert(hash, invoice);
        }
        let mut status_hashes: BTreeSet<Hash256> = BTreeSet::new();
        for kv in self.collect_by_prefix(&[CKB_INVOICE_STATUS_PREFIX]) {
            if kv.key.len() != 33 {
                return Err(format!(
                    "malformed CKB_INVOICE_STATUS_PREFIX key len={}",
                    kv.key.len()
                ));
            }
            let hash =
                Hash256::from(<[u8; 32]>::try_from(&kv.key[1..33]).expect("32-byte payment hash"));
            status_hashes.insert(hash);
        }
        let invoice_hashes: BTreeSet<Hash256> = invoices.keys().copied().collect();
        if invoice_hashes != status_hashes {
            return Err(format!(
                "CKB_INVOICE_PREFIX (32) / CKB_INVOICE_STATUS_PREFIX (34) mismatch: invoices={} statuses={}",
                invoice_hashes.len(),
                status_hashes.len()
            ));
        }
        let mut preimages: BTreeMap<Hash256, Hash256> = BTreeMap::new();
        for kv in self.collect_by_prefix(&[PREIMAGE_PREFIX]) {
            if kv.key.len() != 33 {
                return Err(format!(
                    "malformed PREIMAGE_PREFIX key len={}",
                    kv.key.len()
                ));
            }
            let hash =
                Hash256::from(<[u8; 32]>::try_from(&kv.key[1..33]).expect("32-byte payment hash"));
            let preimage: Hash256 = deserialize_from(&kv.value, "Preimage");
            if let Some(invoice) = invoices.get(&hash) {
                let expected = Hash256::from(
                    invoice
                        .hash_algorithm()
                        .copied()
                        .unwrap_or_default()
                        .hash(preimage),
                );
                if expected != hash {
                    return Err(format!(
                        "PREIMAGE_PREFIX (33) hash mismatch for invoice {hash}: computed {expected}"
                    ));
                }
            }
            preimages.insert(hash, preimage);
        }
        for kv in self.collect_by_prefix(&[INVOICE_PREIMAGE_PREFIX]) {
            if kv.key.len() != 33 {
                return Err(format!(
                    "malformed INVOICE_PREIMAGE_PREFIX key len={}",
                    kv.key.len()
                ));
            }
            let hash =
                Hash256::from(<[u8; 32]>::try_from(&kv.key[1..33]).expect("32-byte payment hash"));
            if !invoices.contains_key(&hash) {
                return Err(format!(
                    "orphan INVOICE_PREIMAGE_PREFIX (35) marker for missing invoice {hash}"
                ));
            }
            if !preimages.contains_key(&hash) {
                return Err(format!(
                    "dangling INVOICE_PREIMAGE_PREFIX (35) marker without PREIMAGE_PREFIX (33) for {hash}"
                ));
            }
        }

        // 4. Prefix 195 (ATTEMPT_PREFIX) -> 192 (PAYMENT_SESSION_PREFIX) parent check AND
        //    bidirectional 195 <-> 196 (ATTEMPT_CHANNEL_INDEX_PREFIX) for active sessions'
        //    non-final attempts (`clear_attempts_channel_index` intentionally retires 196 once
        //    `session.status.is_final() && !session.has_pending_payment_work(self)`).
        let sessions: BTreeMap<PaymentSessionKey, PaymentSession> = self
            .get_all_payment_sessions()
            .into_iter()
            .map(|s| (s.session_key(), s))
            .collect();
        let indexed_attempt_keys: BTreeSet<Vec<u8>> = self
            .collect_by_prefix(&[ATTEMPT_CHANNEL_INDEX_PREFIX])
            .into_iter()
            .map(|kv| kv.key.to_vec())
            .collect();
        for kv in self.collect_by_prefix(&[ATTEMPT_PREFIX]) {
            let attempt: Attempt = deserialize_from(&kv.value, "Attempt");
            let skey = attempt.session_key();
            let Some(session) = sessions.get(&skey) else {
                return Err(format!(
                    "orphan ATTEMPT_PREFIX (195) row ({skey:?}, {}) without PAYMENT_SESSION_PREFIX (192)",
                    attempt.id
                ));
            };
            let session_cleared =
                session.status.is_final() && !session.has_pending_payment_work(self);
            if !attempt.status.is_final() && !session_cleared {
                if let Some(outpoint) = attempt.first_hop_channel_outpoint() {
                    let expected_key =
                        KeyValue::AttemptChannelIndex((outpoint.clone(), skey, attempt.id)).key();
                    if !indexed_attempt_keys.contains(&expected_key) {
                        return Err(format!(
                            "missing ATTEMPT_CHANNEL_INDEX_PREFIX (196) row for live attempt ({skey:?}, {})",
                            attempt.id
                        ));
                    }
                }
            }
        }

        // 5. Prefix 97 (BROADCAST_MESSAGE_TIMESTAMP_PREFIX) -> 96 (BROADCAST_MESSAGE_PREFIX)
        //    covering ChannelAnnouncement, ChannelUpdate, and NodeAnnouncement timestamps.
        for (outpoint, timestamps) in self.get_channel_timestamps_iter() {
            if timestamps[0] != 0
                && self
                    .get_broadcast_message_with_cursor(&Cursor::new(
                        timestamps[0],
                        BroadcastMessageID::ChannelAnnouncement(outpoint.clone()),
                    ))
                    .is_none()
            {
                return Err(format!(
                    "dangling BROADCAST_MESSAGE_TIMESTAMP_PREFIX (97) CA timestamp {} for {outpoint:?} missing in prefix 96",
                    timestamps[0]
                ));
            }
            for &cu_ts in &timestamps[1..] {
                if cu_ts != 0
                    && self
                        .get_broadcast_message_with_cursor(&Cursor::new(
                            cu_ts,
                            BroadcastMessageID::ChannelUpdate(outpoint.clone()),
                        ))
                        .is_none()
                {
                    return Err(format!(
                        "dangling BROADCAST_MESSAGE_TIMESTAMP_PREFIX (97) CU timestamp {cu_ts} for {outpoint:?} missing in prefix 96"
                    ));
                }
            }
        }
        for kv in self.collect_by_prefix(&[BROADCAST_MESSAGE_TIMESTAMP_PREFIX, 2]) {
            if kv.key.len() != 38 || kv.value.len() != 8 {
                return Err(format!(
                    "malformed BROADCAST_MESSAGE_TIMESTAMP_PREFIX (97) NodeAnnouncement row: key_len={} val_len={}",
                    kv.key.len(),
                    kv.value.len()
                ));
            }
            let message_id = BroadcastMessageID::from_bytes(&kv.key[1..]).map_err(|err| {
                format!("malformed NodeAnnouncement BroadcastMessageID in prefix 97: {err}")
            })?;
            let BroadcastMessageID::NodeAnnouncement(pk) = message_id else {
                return Err(format!(
                    "unexpected BroadcastMessageID variant in prefix [97, 2]: {message_id:?}"
                ));
            };
            let ts = u64::from_be_bytes(kv.value[..8].try_into().expect("8-byte timestamp"));
            if ts != 0
                && self
                    .get_broadcast_message_with_cursor(&Cursor::new(
                        ts,
                        BroadcastMessageID::NodeAnnouncement(pk),
                    ))
                    .is_none()
            {
                return Err(format!(
                    "dangling BROADCAST_MESSAGE_TIMESTAMP_PREFIX (97) NodeAnnouncement timestamp {ts} for {pk:?} missing in prefix 96"
                ));
            }
        }

        // 6. Prefix 233/234 (CCH order creations) must not coexist with completed 232 (CCH_ORDER_PREFIX).
        let cch_orders: BTreeSet<Hash256> = self.get_cch_order_keys_iter().into_iter().collect();
        for hash in self.get_receive_btc_order_creation_keys_iter() {
            if cch_orders.contains(&hash) {
                return Err(format!(
                    "CCH_RECEIVE_BTC_ORDER_CREATION_PREFIX (233) coexists with CCH_ORDER_PREFIX (232) for {hash}"
                ));
            }
        }
        for hash in self.get_send_btc_order_creation_keys_iter() {
            if cch_orders.contains(&hash) {
                return Err(format!(
                    "CCH_SEND_BTC_ORDER_CREATION_PREFIX (234) coexists with CCH_ORDER_PREFIX (232) for {hash}"
                ));
            }
        }

        // 7. Watchtower companion prefixes (227, 228, 229) must reference an existing watched channel (224).
        #[cfg(feature = "watchtower")]
        {
            let watched_keys: BTreeSet<Vec<u8>> = self
                .collect_by_prefix(&[WATCHTOWER_CHANNEL_PREFIX])
                .into_iter()
                .map(|kv| kv.key[1..].to_vec())
                .collect();
            for (prefix, name) in [
                (
                    WATCHTOWER_SUPERSEDED_SETTLEMENT_PREFIX,
                    "WATCHTOWER_SUPERSEDED_SETTLEMENT_PREFIX (227)",
                ),
                (WATCHTOWER_SIGNER_PREFIX, "WATCHTOWER_SIGNER_PREFIX (228)"),
                (
                    WATCHTOWER_NUMBERED_SETTLEMENT_PREFIX,
                    "WATCHTOWER_NUMBERED_SETTLEMENT_PREFIX (229)",
                ),
            ] {
                for kv in self.collect_by_prefix(&[prefix]) {
                    if kv.key.len() < 33 {
                        return Err(format!("malformed {name} key len={}", kv.key.len()));
                    }
                    let owner_and_cid = &kv.key[1..];
                    if !watched_keys.contains(owner_and_cid) {
                        return Err(format!(
                            "orphan {name} row without WATCHTOWER_CHANNEL_PREFIX (224)"
                        ));
                    }
                }
            }
        }

        Ok(())
    }

    /// Return a canonical, cross-process deterministic blake2b digest of all `(key, value)` pairs
    /// strictly within `self`'s namespace.
    ///
    /// Persisted structs that contain `std::collections::HashMap` fields (prefixes `0`, `16`,
    /// `192`, `194`, `195`) are canonicalized into sorted key order before hashing so OS SipHash
    /// `RandomState` bucket ordering never causes cross-process digest drift.
    #[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
    pub(crate) fn simulation_canonical_kv_digest(&self) -> String {
        use std::collections::BTreeMap;

        let is_root = self.namespace().is_none();
        let mut buf = Vec::new();
        for (key, value) in self.prefix_iterator(Vec::new()) {
            // Root store scans the raw backend; skip namespaced rows (prefixed with 0xFF) so root
            // digest stays strictly scoped to the root namespace.
            if is_root && key.first() == Some(&0xFF) {
                continue;
            }
            buf.extend_from_slice(&(key.len() as u64).to_le_bytes());
            buf.extend_from_slice(&key);
            let canonical_value: Vec<u8> = match key.first().copied() {
                Some(CHANNEL_ACTOR_STATE_PREFIX) => {
                    let mut data: ChannelMutableData =
                        deserialize_from(&value, "ChannelMutableData");
                    let sorted_forwards: BTreeMap<_, _> =
                        data.waiting_forward_tlc_tasks.drain().collect();
                    let mut v = serialize_to_vec(&data, "ChannelMutableData");
                    v.extend_from_slice(&serialize_to_vec(
                        &sorted_forwards,
                        "CanonicalWaitingForwards",
                    ));
                    v
                }
                Some(PUBLIC_KEY_NETWORK_ACTOR_STATE_PREFIX) => {
                    let data: PersistentNetworkActorState =
                        deserialize_from(&value, "PersistentNetworkActorState");
                    let sorted_addrs: BTreeMap<_, _> = data
                        .sample_n_peers_to_connect(usize::MAX)
                        .into_iter()
                        .collect();
                    serialize_to_vec(&sorted_addrs, "CanonicalSavedPeerAddresses")
                }
                Some(PAYMENT_CUSTOM_RECORD_PREFIX) => {
                    let records: PaymentCustomRecords =
                        deserialize_from(&value, "PaymentCustomRecords");
                    let sorted: BTreeMap<u32, Vec<u8>> = records.data.into_iter().collect();
                    serialize_to_vec(&sorted, "CanonicalPaymentCustomRecords")
                }
                Some(PAYMENT_SESSION_PREFIX) => {
                    let mut sess: PaymentSession = deserialize_from(&value, "PaymentSession");
                    let sorted_custom: Option<BTreeMap<u32, Vec<u8>>> = sess
                        .request
                        .custom_records
                        .take()
                        .map(|cr| cr.data.into_iter().collect());
                    let mut v = serialize_to_vec(&sess, "PaymentSession");
                    v.extend_from_slice(&serialize_to_vec(
                        &sorted_custom,
                        "CanonicalSessionCustomRecords",
                    ));
                    v
                }
                Some(ATTEMPT_PREFIX) => {
                    let mut attempt: Attempt = deserialize_from(&value, "Attempt");
                    let mut sorted_hop_records: Vec<Option<BTreeMap<u32, Vec<u8>>>> =
                        Vec::with_capacity(attempt.route_hops.len());
                    for hop in &mut attempt.route_hops {
                        sorted_hop_records.push(
                            hop.custom_records
                                .take()
                                .map(|cr| cr.data.into_iter().collect()),
                        );
                    }
                    let mut v = serialize_to_vec(&attempt, "Attempt");
                    v.extend_from_slice(&serialize_to_vec(
                        &sorted_hop_records,
                        "CanonicalAttemptHopCustomRecords",
                    ));
                    v
                }
                _ => value.to_vec(),
            };
            buf.extend_from_slice(&(canonical_value.len() as u64).to_le_bytes());
            buf.extend_from_slice(&canonical_value);
        }
        hex::encode(ckb_hash::blake2b_256(&buf))
    }

    /// Return a fast same-process byte-exact blake2b digest over all `(key, value)` pairs in the
    /// store (covering all 28 prefixes and hosted-tenant namespaces without serde decoding overhead)
    /// for crash-recovery equivalence checks.
    #[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
    pub(crate) fn simulation_store_logical_digest(&self) -> String {
        let mut hasher = ckb_hash::new_blake2b();
        hasher.update(b"fiber-dst-recovery-kv-v1");
        for (key, value) in self.prefix_iterator(Vec::new()) {
            hasher.update(&(key.len() as u64).to_le_bytes());
            hasher.update(&key);
            hasher.update(&(value.len() as u64).to_le_bytes());
            hasher.update(&value);
        }
        let mut out = [0u8; 32];
        hasher.finalize(&mut out);
        hex::encode(out)
    }
}

/// Open a store at `path`, running auto-migration with auto-confirm.
/// Use this when no user interaction is needed (e.g. tests, simple setups).
pub fn open_store<P: AsRef<Path>>(path: P) -> Result<Store, String> {
    open_store_with_migration(
        path,
        false,
        crate::fiber::config::DEFAULT_STORE_CHANNEL_CACHE_CAPACITY,
        Box::new(|_| true),
        Box::new(|_| {}),
    )
}

/// Open a store at `path`, running auto-migration with custom confirm/progress callbacks.
/// Use this when user interaction is required (e.g. CLI, WASM).
///
/// `sync_writes` (`FiberConfig::store_sync_writes`) is set before the migrations run, so their
/// writes wait for the disk too. The browser store has no such setting and ignores it.
///
/// `channel_cache_capacity` (`FiberConfig::store_channel_cache_capacity`) bounds the in-memory
/// channel state cache; `0` disables it.
pub fn open_store_with_migration<P: AsRef<Path>>(
    path: P,
    sync_writes: bool,
    channel_cache_capacity: usize,
    confirm_fn: MigrateConfirmFn,
    progress_fn: MigrateProgressFn,
) -> Result<Store, String> {
    let mut migrate = DbMigrate::new();
    fiber_store::migrations::register_all_migrations(&mut migrate);
    open_store_with_migrations(
        path,
        sync_writes,
        channel_cache_capacity,
        migrate,
        confirm_fn,
        progress_fn,
    )
}

/// `open_store_with_migration` with the migrations given, for tests.
pub(crate) fn open_store_with_migrations<P: AsRef<Path>>(
    path: P,
    sync_writes: bool,
    channel_cache_capacity: usize,
    migrate: DbMigrate,
    confirm_fn: MigrateConfirmFn,
    progress_fn: MigrateProgressFn,
) -> Result<Store, String> {
    #[allow(unused_mut)]
    let mut db = fiber_store::Store::open_db(path.as_ref())?;
    #[cfg(not(target_arch = "wasm32"))]
    db.set_sync_writes(sync_writes);
    #[cfg(target_arch = "wasm32")]
    let _ = sync_writes;
    migrate
        .auto_migrate(&db, confirm_fn, progress_fn)
        .map_err(|e| e.to_string())?;
    Ok(Store {
        inner: db,
        namespace: None,
        watcher: None,
        channel_cache: new_channel_cache(channel_cache_capacity),
        #[cfg(feature = "watchtower")]
        watchtower_write_locks: Arc::new(parking_lot::Mutex::new(HashMap::default())),
        #[cfg(feature = "watchtower")]
        watchtower_quota_counts: Arc::new(
            parking_lot::Mutex::new(WatchtowerQuotaCounts::default()),
        ),
        #[cfg(feature = "watchtower")]
        onchain_tlc_settlement_write_lock: Arc::new(parking_lot::Mutex::new(())),
    })
}

fn run_auto_migrate<S: StorageBackend>(
    db: &S,
    confirm_fn: MigrateConfirmFn,
    progress_fn: MigrateProgressFn,
) -> Result<(), String> {
    let mut migrate = DbMigrate::new();
    fiber_store::migrations::register_all_migrations(&mut migrate);
    migrate
        .auto_migrate(db, confirm_fn, progress_fn)
        .map_err(|e| e.to_string())
}

pub fn check_validate<P: AsRef<Path>>(path: P) -> Result<(), String> {
    let db = fiber_store::Store::open_db(path.as_ref())?;
    let mut migrate = DbMigrate::new();
    fiber_store::migrations::register_all_migrations(&mut migrate);
    migrate.preflight(&db).map_err(|error| error.to_string())?;
    let version = db
        .get(MIGRATION_VERSION_KEY)
        .ok_or("Database has no version; use its matching old binary first")?;
    let version = std::str::from_utf8(&version).map_err(|_| "Invalid database version")?;
    if !(INIT_DB_VERSION..=fiber_store::migration::LATEST_DB_VERSION).contains(&version) {
        return Err(format!(
            "Unsupported database version {version}; supported upgrade base is {INIT_DB_VERSION}"
        ));
    }
    if migrate.check(&db) == std::cmp::Ordering::Less {
        info!("Database is eligible for migration at startup");
    }
    // A database at the current layout keeps every channel in two records; an older one still holds
    // a single record per channel and is validated by the migration instead.
    //
    // The migration validates these records too, but only while its version is the current one: the
    // checks below are what remains after the next schema bump retires it, so they stay here even
    // though they are redundant today.
    let split_schema = migrate.check(&db) == std::cmp::Ordering::Equal;
    let store = Store {
        inner: db,
        namespace: None,
        watcher: None,
        channel_cache: None,
        #[cfg(feature = "watchtower")]
        watchtower_write_locks: Arc::new(parking_lot::Mutex::new(HashMap::default())),
        #[cfg(feature = "watchtower")]
        watchtower_quota_counts: Arc::new(
            parking_lot::Mutex::new(WatchtowerQuotaCounts::default()),
        ),
        #[cfg(feature = "watchtower")]
        onchain_tlc_settlement_write_lock: Arc::new(parking_lot::Mutex::new(())),
    };
    let mut errors = HashSet::default();

    fn check_deserialization<T: serde::de::DeserializeOwned>(
        value: &[u8],
        prefix_name: &str,
        errors: &mut HashSet<String>,
    ) {
        if let Err(e) = bincode::deserialize::<T>(value) {
            errors.insert(format!("Failed to deserialize {}: {:?}", prefix_name, e));
        }
    }

    for (key, value) in store.prefix_iterator([]) {
        if key.is_empty() {
            errors.insert("Encountered empty key".to_string());
            continue;
        }

        if matches!(
            key[0],
            CHANNEL_ACTOR_STATE_PREFIX
                | CHANNEL_IMMUTABLE_STATE_PREFIX
                | CHANNEL_OPEN_RECORD_PREFIX
                | WATCHTOWER_CHANNEL_PREFIX
        ) {
            validate_stored_channel_record(&store, &key, &value, split_schema, &mut errors);
            continue;
        }
        match key[0] {
            PUBLIC_KEY_NETWORK_ACTOR_STATE_PREFIX => {
                check_deserialization::<PersistentNetworkActorState>(
                    &value,
                    "PUBLIC_KEY_NETWORK_ACTOR_STATE_PREFIX",
                    &mut errors,
                );
            }
            CKB_INVOICE_PREFIX => {
                check_deserialization::<CkbInvoice>(&value, "CKB_INVOICE_PREFIX", &mut errors);
            }
            PREIMAGE_PREFIX => {
                check_deserialization::<Hash256>(&value, "PREIMAGE_PREFIX", &mut errors);
            }
            CKB_INVOICE_STATUS_PREFIX => {
                check_deserialization::<CkbInvoiceStatus>(
                    &value,
                    "CKB_INVOICE_STATUS_PREFIX",
                    &mut errors,
                );
            }
            INVOICE_PREIMAGE_PREFIX => {
                check_deserialization::<()>(&value, "INVOICE_PREIMAGE_PREFIX", &mut errors);
            }
            PUBKEY_CHANNEL_ID_PREFIX | PAYMENT_HASH_CHANNEL_ID_PREFIX => {}
            CHANNEL_PAYMENT_HASHES_PREFIX => {
                check_deserialization::<Vec<Hash256>>(
                    &value,
                    "CHANNEL_PAYMENT_HASHES_PREFIX",
                    &mut errors,
                );
            }
            CHANNEL_OUTPOINT_CHANNEL_ID_PREFIX => {
                check_deserialization::<Hash256>(
                    &value,
                    "CHANNEL_OUTPOINT_CHANNEL_ID_PREFIX",
                    &mut errors,
                );
            }
            BROADCAST_MESSAGE_PREFIX => {
                check_deserialization::<BroadcastMessage>(
                    &value,
                    "BROADCAST_MESSAGE_PREFIX",
                    &mut errors,
                );
            }
            BROADCAST_MESSAGE_TIMESTAMP_PREFIX => {}
            PAYMENT_SESSION_PREFIX if split_schema => {
                check_deserialization::<PaymentSession>(
                    &value,
                    "PAYMENT_SESSION_PREFIX",
                    &mut errors,
                );
            }
            PAYMENT_HISTORY_TIMED_RESULT_PREFIX => {
                check_deserialization::<TimedResult>(
                    &value,
                    "PAYMENT_HISTORY_TIMED_RESULT_PREFIX",
                    &mut errors,
                );
            }
            PAYMENT_CUSTOM_RECORD_PREFIX => {
                check_deserialization::<PaymentCustomRecords>(
                    &value,
                    "PAYMENT_CUSTOM_RECORD_PREFIX",
                    &mut errors,
                );
            }
            #[cfg(not(target_arch = "wasm32"))]
            CCH_ORDER_PREFIX => {
                check_deserialization::<CchOrder>(&value, "CCH_ORDER_PREFIX", &mut errors);
            }
            #[cfg(not(target_arch = "wasm32"))]
            CCH_RECEIVE_BTC_ORDER_CREATION_PREFIX => {
                check_deserialization::<CchReceiveBtcOrderCreation>(
                    &value,
                    "CCH_RECEIVE_BTC_ORDER_CREATION_PREFIX",
                    &mut errors,
                );
            }
            #[cfg(not(target_arch = "wasm32"))]
            CCH_SEND_BTC_ORDER_CREATION_PREFIX => {
                check_deserialization::<CchSendBtcOrderCreation>(
                    &value,
                    "CCH_SEND_BTC_ORDER_CREATION_PREFIX",
                    &mut errors,
                );
            }
            #[cfg(feature = "watchtower")]
            WATCHTOWER_NUMBERED_SETTLEMENT_PREFIX if split_schema => {
                check_deserialization::<NumberedSettlements>(
                    &value,
                    "numbered settlements",
                    &mut errors,
                );
            }
            #[cfg(feature = "watchtower")]
            WATCHTOWER_SUPERSEDED_SETTLEMENT_PREFIX if split_schema => {
                check_deserialization::<Vec<SettlementData>>(
                    &value,
                    "WATCHTOWER_SUPERSEDED_SETTLEMENT_PREFIX",
                    &mut errors,
                );
            }
            CHANNEL_SHUTDOWN_SETTLEMENT_PREFIX
                if split_schema
                    && bincode::deserialize::<ShutdownSettlementRecord>(&value).is_err()
                    && bincode::deserialize::<SettlementData>(&value).is_err() =>
            {
                errors.insert(
                    "CHANNEL_SHUTDOWN_SETTLEMENT_PREFIX: deserialization failed".to_string(),
                );
            }
            _ => {}
        }
    }

    let mut errors: Vec<String> = errors.into_iter().collect();
    errors.sort();
    if errors.is_empty() {
        info!("All keys and values in the store are valid.");
        Ok(())
    } else {
        Err(errors.join("\n"))
    }
}

fn parse_hold_tlc(key: &[u8], value: &[u8]) -> (Hash256, HoldTlc) {
    let payment_hash: [u8; 32] = key[1..33]
        .try_into()
        .expect("payment_hash should be 32 bytes");

    let channel_id: [u8; 32] = key[33..65]
        .try_into()
        .expect("channel_id should be 32 bytes");

    let tlc_id: u64 = u64::from_le_bytes(key[65..].try_into().expect("tlc_id should be 8 bytes"));

    let expired_at: u64 = deserialize_from(value, "HoldTlc");

    let hold_tlc = HoldTlc {
        channel_id: channel_id.into(),
        tlc_id,
        hold_expire_at: expired_at,
    };

    (payment_hash.into(), hold_tlc)
}

pub enum KeyValue {
    ChannelMutableState(Hash256, ChannelMutableData),
    ChannelImmutableState(Hash256, ChannelImmutableData),
    CkbInvoice(Hash256, CkbInvoice),
    Preimage(Hash256, Hash256),
    CkbInvoiceStatus(Hash256, CkbInvoiceStatus),
    PubkeyChannelId((Pubkey, Hash256), ChannelState),
    OutPointChannelId(OutPoint, Hash256),
    BroadcastMessageTimestamp(BroadcastMessageID, u64),
    BroadcastMessage(Cursor, BroadcastMessage),
    #[cfg(feature = "watchtower")]
    WatchtowerChannel(NodeId, Hash256, ChannelData),
    #[cfg(feature = "watchtower")]
    // Preimage record, the payment_hash in first position to allow fast retrieve
    WatchtowerPreimage(Hash256, NodeId, Hash256),
    #[cfg(feature = "watchtower")]
    // Index of NodeId -> Preimage PaymentHash, which allows we query preimages of a node
    WatchtowerNodePaymentHash(NodeId, Hash256),
    PaymentSession(PaymentSessionKey, PaymentSession),
    PaymentHistoryTimedResult((OutPoint, Direction), TimedResult),
    PaymentCustomRecord(Hash256, PaymentCustomRecords),
    NetworkActorState(Pubkey, PersistentNetworkActorState),
    Attempt((PaymentSessionKey, u64), Attempt),
    // Index for attempts by first hop channel outpoint
    // Key: (channel_outpoint, payment_hash, attempt_id), Value: ()
    AttemptChannelIndex((OutPoint, PaymentSessionKey, u64)),
    HoldTlc((Hash256, Hash256, u64), u64),
    #[cfg(not(target_arch = "wasm32"))]
    CchOrder(Hash256, CchOrder),
    #[cfg(not(target_arch = "wasm32"))]
    CchReceiveBtcOrderCreation(Hash256, CchReceiveBtcOrderCreation),
    #[cfg(not(target_arch = "wasm32"))]
    CchSendBtcOrderCreation(Hash256, CchSendBtcOrderCreation),
    ChannelOpenRecord(Hash256, ChannelOpenRecord),
}

/// Recorded store changes.
///
/// This is a subset of all `put_kv(KeyValue)` and `delete(&[u8])` changes. Only interested changes
/// are recorded and sent to watchers.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum StoreChange {
    PutPreimage {
        payment_hash: Hash256,
        payment_preimage: Hash256,
    },
    PutCkbInvoiceStatus {
        payment_hash: Hash256,
        invoice_status: CkbInvoiceStatus,
    },
    PutPaymentSession {
        payment_hash: Hash256,
        payment_session: PaymentSession,
        #[serde(default)]
        payment_preimage: Option<Hash256>,
    },
    PutAttempt {
        payment_hash: Hash256,
        attempt_status: AttemptStatus,
    },
}

/// Delivers each store change to every subscriber, in the order the store made them.
///
/// ractor's `OutputPort` holds at most 16 messages between a sender and each subscriber's
/// forwarding task, and drops a subscriber for good once its task falls further behind. The
/// store can send more changes than that in a row (#1717), so this port hands each change
/// straight to the subscriber's mailbox instead, keeping no queue of its own. A subscriber
/// that has stopped is removed.
#[derive(Default)]
pub struct StoreChangePort {
    subscribers: parking_lot::Mutex<Vec<StoreChangeDelivery>>,
}

/// Hands a change to one subscriber; false once the subscriber has stopped.
type StoreChangeDelivery = Box<dyn Fn(StoreChange) -> bool + Send>;

impl StoreChangePort {
    pub fn subscribe<M>(&self, receiver: ractor::ActorRef<M>)
    where
        M: ractor::Message + From<StoreChange>,
    {
        self.subscribers.lock().push(Box::new(move |change| {
            receiver.cast(M::from(change)).is_ok()
        }));
    }

    pub fn send(&self, change: StoreChange) {
        self.subscribers
            .lock()
            .retain(|deliver| deliver(change.clone()));
    }
}

pub trait StoreKeyValue {
    fn key(&self) -> Vec<u8>;
    fn value(&self) -> Vec<u8>;
}

impl StoreKeyValue for KeyValue {
    fn key(&self) -> Vec<u8> {
        match self {
            KeyValue::ChannelMutableState(id, _) => channel_mutable_key(id),
            KeyValue::ChannelImmutableState(id, _) => channel_immutable_key(id),
            KeyValue::CkbInvoice(id, _) => [&[CKB_INVOICE_PREFIX], id.as_ref()].concat(),
            KeyValue::Preimage(id, _) => [&[PREIMAGE_PREFIX], id.as_ref()].concat(),
            KeyValue::CkbInvoiceStatus(id, _) => {
                [&[CKB_INVOICE_STATUS_PREFIX], id.as_ref()].concat()
            }
            KeyValue::PubkeyChannelId((pubkey, channel_id), _) => {
                let pubkey_bytes = pubkey.serialize();
                [
                    &[PUBKEY_CHANNEL_ID_PREFIX][..],
                    &pubkey_bytes[..],
                    channel_id.as_ref(),
                ]
                .concat()
            }
            KeyValue::OutPointChannelId(outpoint, _) => {
                [&[CHANNEL_OUTPOINT_CHANNEL_ID_PREFIX], outpoint.as_slice()].concat()
            }
            KeyValue::PaymentSession(payment_hash, _) => [
                &[PAYMENT_SESSION_PREFIX],
                payment_hash.storage_bytes().as_slice(),
            ]
            .concat(),
            KeyValue::Attempt((payment_hash, attempt_id), _) => [
                &[ATTEMPT_PREFIX],
                payment_hash.storage_bytes().as_slice(),
                &attempt_id.to_le_bytes(),
            ]
            .concat(),
            KeyValue::AttemptChannelIndex((channel_outpoint, payment_hash, attempt_id)) => [
                &[ATTEMPT_CHANNEL_INDEX_PREFIX],
                channel_outpoint.as_slice(),
                payment_hash.storage_bytes().as_slice(),
                &attempt_id.to_le_bytes(),
            ]
            .concat(),
            #[cfg(feature = "watchtower")]
            KeyValue::WatchtowerChannel(node_id, channel_id, _) => [
                &[WATCHTOWER_CHANNEL_PREFIX],
                node_id.as_ref(),
                channel_id.as_ref(),
            ]
            .concat(),

            #[cfg(feature = "watchtower")]
            KeyValue::WatchtowerPreimage(payment_hash, node_id, _) => [
                &[WATCHTOWER_PREIMAGE_PREFIX],
                payment_hash.as_ref(),
                node_id.as_ref(),
            ]
            .concat(),
            #[cfg(feature = "watchtower")]
            KeyValue::WatchtowerNodePaymentHash(node_id, payment_hash) => [
                &[WATCHTOWER_NODE_PAYMENTHASH_PREFIX],
                node_id.as_ref(),
                payment_hash.as_ref(),
            ]
            .concat(),
            KeyValue::NetworkActorState(pubkey, _) => {
                let pubkey_bytes = pubkey.serialize();
                [&[PUBLIC_KEY_NETWORK_ACTOR_STATE_PREFIX], &pubkey_bytes[..]].concat()
            }
            KeyValue::PaymentHistoryTimedResult((channel_outpoint, direction), _) => [
                &[PAYMENT_HISTORY_TIMED_RESULT_PREFIX],
                channel_outpoint.as_slice(),
                serialize_to_vec(direction, "Direction").as_slice(),
            ]
            .concat(),
            KeyValue::BroadcastMessageTimestamp(broadcast_message_id, _) => [
                &[BROADCAST_MESSAGE_TIMESTAMP_PREFIX],
                broadcast_message_id.to_bytes().as_slice(),
            ]
            .concat(),
            KeyValue::BroadcastMessage(cursor, _) => {
                [&[BROADCAST_MESSAGE_PREFIX], cursor.to_bytes().as_slice()].concat()
            }
            KeyValue::PaymentCustomRecord(payment_hash, _data) => {
                [&[PAYMENT_CUSTOM_RECORD_PREFIX], payment_hash.as_ref()].concat()
            }
            KeyValue::HoldTlc((payment_hash, channel_id, tlc_id), _hold_tlc) => [
                &[HOLD_TLC_PREFIX],
                payment_hash.as_ref(),
                channel_id.as_ref(),
                &tlc_id.to_le_bytes(),
            ]
            .concat(),
            #[cfg(not(target_arch = "wasm32"))]
            KeyValue::CchOrder(payment_hash, _data) => {
                [&[CCH_ORDER_PREFIX], payment_hash.as_ref()].concat()
            }
            #[cfg(not(target_arch = "wasm32"))]
            KeyValue::CchReceiveBtcOrderCreation(payment_hash, _data) => [
                &[CCH_RECEIVE_BTC_ORDER_CREATION_PREFIX],
                payment_hash.as_ref(),
            ]
            .concat(),
            #[cfg(not(target_arch = "wasm32"))]
            KeyValue::CchSendBtcOrderCreation(payment_hash, _data) => {
                [&[CCH_SEND_BTC_ORDER_CREATION_PREFIX], payment_hash.as_ref()].concat()
            }
            KeyValue::ChannelOpenRecord(channel_id, _) => {
                [&[CHANNEL_OPEN_RECORD_PREFIX], channel_id.as_ref()].concat()
            }
        }
    }

    fn value(&self) -> Vec<u8> {
        match self {
            KeyValue::ChannelMutableState(_, state) => {
                serialize_to_vec(state, "ChannelMutableState")
            }
            KeyValue::ChannelImmutableState(_, state) => {
                serialize_to_vec(state, "ChannelImmutableState")
            }
            KeyValue::CkbInvoice(_, invoice) => serialize_to_vec(invoice, "CkbInvoice"),
            KeyValue::Preimage(_, preimage) => serialize_to_vec(preimage, "Hash256"),
            KeyValue::CkbInvoiceStatus(_, status) => serialize_to_vec(status, "CkbInvoiceStatus"),
            KeyValue::PubkeyChannelId(_, state) => serialize_to_vec(state, "ChannelState"),
            KeyValue::OutPointChannelId(_, channel_id) => serialize_to_vec(channel_id, "ChannelId"),
            KeyValue::PaymentSession(_, payment_session) => {
                serialize_to_vec(payment_session, "PaymentSession")
            }
            KeyValue::Attempt(_, attempt) => serialize_to_vec(attempt, "Attempt"),
            KeyValue::AttemptChannelIndex(_) => vec![], // Index only, no value needed
            #[cfg(feature = "watchtower")]
            KeyValue::WatchtowerChannel(_, _, channel_data) => {
                serialize_to_vec(channel_data, "ChannelData")
            }
            #[cfg(feature = "watchtower")]
            KeyValue::WatchtowerPreimage(_, _, preimage) => serialize_to_vec(preimage, "Hash256"),
            #[cfg(feature = "watchtower")]
            KeyValue::WatchtowerNodePaymentHash(..) => Vec::new(),
            KeyValue::NetworkActorState(_, persistent_network_actor_state) => serialize_to_vec(
                persistent_network_actor_state,
                "PersistentNetworkActorState",
            ),
            KeyValue::BroadcastMessageTimestamp(_, value) => value.to_be_bytes().into(),
            KeyValue::BroadcastMessage(_cursor, broadcast_message) => {
                serialize_to_vec(broadcast_message, "BroadcastMessage")
            }
            KeyValue::PaymentHistoryTimedResult(_, result) => {
                serialize_to_vec(result, "TimedResult")
            }
            KeyValue::PaymentCustomRecord(_, custom_records) => {
                serialize_to_vec(custom_records, "PaymentCustomRecord")
            }
            KeyValue::HoldTlc(_, expired_at) => serialize_to_vec(expired_at, "HoldTlc"),
            #[cfg(not(target_arch = "wasm32"))]
            KeyValue::CchOrder(_, cch_order) => serialize_to_vec(cch_order, "CchOrder"),
            #[cfg(not(target_arch = "wasm32"))]
            KeyValue::CchReceiveBtcOrderCreation(_, creation) => {
                serialize_to_vec(creation, "CchReceiveBtcOrderCreation")
            }
            #[cfg(not(target_arch = "wasm32"))]
            KeyValue::CchSendBtcOrderCreation(_, creation) => {
                serialize_to_vec(creation, "CchSendBtcOrderCreation")
            }
            KeyValue::ChannelOpenRecord(_, record) => serialize_to_vec(record, "ChannelOpenRecord"),
        }
    }
}

#[cfg(any(test, feature = "sample", feature = "bench"))]
impl Store {
    /// Persist a fault-injected channel state, refreshing its immutable block too.
    ///
    /// Production channels never touch the immutable block once established, so the normal write
    /// path skips it; tests that inject a fixed field need it stored. Both records go through the
    /// normal write path, in one batch and under the channel's cache slot.
    pub fn insert_channel_actor_state_for_test(&self, state: ChannelActorState) {
        self.channel_states().insert_for_test(state)
    }
}

#[cfg(feature = "watchtower")]
type NumberedSettlements = std::collections::BTreeMap<u64, Vec<SettlementData>>;

#[cfg(feature = "watchtower")]
fn settlement_key(prefix: u8, node: &NodeId, channel: &Hash256) -> Vec<u8> {
    [&[prefix], node.as_ref(), channel.as_ref()].concat()
}

#[cfg(feature = "watchtower")]
fn superseded_settlements(
    db: &impl StorageBackend,
    node: &NodeId,
    channel: &Hash256,
) -> Vec<SettlementData> {
    let mut legacy: Vec<SettlementData> = db
        .get(settlement_key(
            WATCHTOWER_SUPERSEDED_SETTLEMENT_PREFIX,
            node,
            channel,
        ))
        .map(|v| deserialize_from(&v, "legacy settlements"))
        .unwrap_or_default();
    if let Some(bytes) = db.get(settlement_key(
        WATCHTOWER_NUMBERED_SETTLEMENT_PREFIX,
        node,
        channel,
    )) {
        let mut numbered: NumberedSettlements = deserialize_from(&bytes, "numbered settlements");
        // The latest round's last entry is already in ChannelData's pending slot.
        if let Some(mut latest) = numbered.last_entry() {
            latest.get_mut().pop();
        }
        legacy.extend(numbered.into_values().flatten());
    }
    legacy
}

#[cfg(feature = "watchtower")]
impl Store {
    fn numbered_settlements(
        &self,
        key: &[u8],
        node: &NodeId,
        channel: &ChannelData,
        batch: &mut StoreBatch,
    ) -> NumberedSettlements {
        if let Some(bytes) = self.get(key) {
            return deserialize_from(&bytes, "numbered settlements");
        }
        // Old rows have no round metadata. Keep their last two slots with the legacy candidates.
        let legacy_key = settlement_key(
            WATCHTOWER_SUPERSEDED_SETTLEMENT_PREFIX,
            node,
            &channel.channel_id,
        );
        let mut legacy: Vec<SettlementData> = self
            .get(&legacy_key)
            .map(|v| deserialize_from(&v, "legacy settlements"))
            .unwrap_or_default();
        for slot in [
            &channel.remote_settlement_data,
            &channel.pending_remote_settlement_data,
        ] {
            if !legacy.contains(slot) {
                legacy.push(slot.clone());
            }
        }
        batch.put(legacy_key, serialize_to_vec(&legacy, "legacy settlements"));
        NumberedSettlements::new()
    }

    fn tlc_on_chain_settled_key(node_id: &NodeId, channel_id: &Hash256, tlc_id: TLCId) -> Vec<u8> {
        let (direction, id) = match tlc_id {
            TLCId::Offered(id) => (0u8, id),
            TLCId::Received(id) => (1u8, id),
        };
        [
            &[WATCHTOWER_TLC_SETTLED_PREFIX],
            channel_id.as_ref(),
            &[2u8, direction],
            &id.to_be_bytes(),
            node_id.as_ref(),
        ]
        .concat()
    }

    fn watchtower_preimage_key(node_id: &NodeId, payment_hash: &Hash256) -> Vec<u8> {
        [
            &[WATCHTOWER_PREIMAGE_PREFIX],
            payment_hash.as_ref(),
            node_id.as_ref(),
        ]
        .concat()
    }

    fn watchtower_node_payment_hash_key(node_id: &NodeId, payment_hash: &Hash256) -> Vec<u8> {
        [
            &[WATCHTOWER_NODE_PAYMENTHASH_PREFIX],
            node_id.as_ref(),
            payment_hash.as_ref(),
        ]
        .concat()
    }

    fn parse_watchtower_scoped_payment_hash_key(key: &[u8]) -> Option<(NodeId, Hash256)> {
        if key.len() < 1 + 32 {
            return None;
        }
        let payment_hash_offset = key.len() - 32;
        let payment_hash: [u8; 32] = key[payment_hash_offset..].try_into().ok()?;
        Some((
            NodeId::from_bytes(key[1..payment_hash_offset].to_vec()),
            payment_hash.into(),
        ))
    }

    fn parse_watchtower_channel_key(key: &[u8]) -> Option<(NodeId, Hash256)> {
        if key.len() < 1 + 32 {
            return None;
        }
        let channel_id_offset = key.len() - 32;
        let channel_id: [u8; 32] = key[channel_id_offset..].try_into().ok()?;
        Some((
            NodeId::from_bytes(key[1..channel_id_offset].to_vec()),
            channel_id.into(),
        ))
    }

    fn watch_channels_for_node(&self, node_id: &NodeId) -> Vec<ChannelData> {
        let prefix = [&[WATCHTOWER_CHANNEL_PREFIX], node_id.as_ref()].concat();
        self.collect_by_prefix(&prefix)
            .into_iter()
            .filter_map(|kv| {
                let (channel_node_id, _) = Self::parse_watchtower_channel_key(&kv.key)?;
                (channel_node_id == *node_id)
                    .then(|| deserialize_from(kv.value.as_ref(), "ChannelData"))
            })
            .collect()
    }

    fn watch_channel_needs_preimage(
        &self,
        node_id: &NodeId,
        channel_data: &ChannelData,
        payment_hash: &Hash256,
    ) -> bool {
        let superseded = self.get_superseded_remote_settlements(node_id, &channel_data.channel_id);
        let snapshot_statuses = std::iter::once((&channel_data.remote_settlement_data, true))
            .chain(std::iter::once((
                &channel_data.pending_remote_settlement_data,
                true,
            )))
            .chain(
                superseded
                    .iter()
                    .map(|settlement_data| (settlement_data, true)),
            )
            .chain(std::iter::once((
                &channel_data.local_settlement_data,
                false,
            )))
            .filter_map(|(settlement_data, for_remote)| {
                let mut has_matching_tlc = false;
                let mut has_exact_settlement = false;
                let mut has_unsettled_tlc = false;
                for tlc in settlement_data
                    .tlcs
                    .iter()
                    .filter(|tlc| &tlc.payment_hash == payment_hash)
                {
                    has_matching_tlc = true;
                    let tlc_id = if for_remote {
                        tlc.tlc_id
                    } else {
                        tlc.tlc_id.flip()
                    };
                    let is_exactly_settled = self
                        .get(Self::tlc_on_chain_settled_key(
                            node_id,
                            &channel_data.channel_id,
                            tlc_id,
                        ))
                        .map(|value| {
                            deserialize_from::<OnChainTlcSettlement>(
                                value.as_ref(),
                                "OnChainTlcSettlement",
                            )
                        })
                        .is_some_and(|settlement| {
                            settlement.payment_hash == tlc.payment_hash
                                && settlement.hash_algorithm == tlc.hash_algorithm
                        });
                    has_exact_settlement |= is_exactly_settled;
                    has_unsettled_tlc |= !is_exactly_settled;
                }
                has_matching_tlc.then_some((has_exact_settlement, has_unsettled_tlc))
            })
            .collect::<Vec<_>>();

        // ChannelData retains several candidate commitment snapshots. Once an exact settlement
        // exists, only snapshots containing exact evidence can represent the active on-chain
        // chain. Within those candidates every same-hash TLC must be settled before its shared
        // preimage can be removed. Unrecognized prefix-keyed records provide no evidence
        // here because they cannot identify a specific TLC.
        if snapshot_statuses
            .iter()
            .any(|(has_exact_settlement, _)| *has_exact_settlement)
        {
            snapshot_statuses
                .iter()
                .any(|(has_exact_settlement, has_unsettled_tlc)| {
                    *has_exact_settlement && *has_unsettled_tlc
                })
        } else {
            !snapshot_statuses.is_empty()
        }
    }

    fn watch_channel_payment_hashes(
        channel_data: &ChannelData,
        superseded: &[SettlementData],
    ) -> HashSet<Hash256> {
        std::iter::once(&channel_data.remote_settlement_data)
            .chain(std::iter::once(
                &channel_data.pending_remote_settlement_data,
            ))
            .chain(superseded.iter())
            .chain(std::iter::once(&channel_data.local_settlement_data))
            .flat_map(|settlement_data| settlement_data.tlcs.iter().map(|tlc| tlc.payment_hash))
            .collect()
    }

    fn watch_preimage_in_use(&self, node_id: &NodeId, payment_hash: &Hash256) -> bool {
        self.watch_channels_for_node(node_id)
            .iter()
            .any(|channel_data| {
                self.watch_channel_needs_preimage(node_id, channel_data, payment_hash)
            })
    }

    fn watch_preimage_entries(&self, node_id: Option<&NodeId>) -> Vec<(NodeId, Hash256)> {
        let prefix = match node_id {
            Some(node_id) => [&[WATCHTOWER_NODE_PAYMENTHASH_PREFIX], node_id.as_ref()].concat(),
            None => vec![WATCHTOWER_NODE_PAYMENTHASH_PREFIX],
        };
        self.collect_by_prefix(&prefix)
            .into_iter()
            .filter_map(|kv| Self::parse_watchtower_scoped_payment_hash_key(&kv.key))
            .filter(|(preimage_node_id, _)| {
                node_id.is_none_or(|node_id| preimage_node_id == node_id)
            })
            .collect()
    }

    fn cleanup_unused_watch_preimages(
        &self,
        node_id: Option<&NodeId>,
        target: WatchtowerPreimageCleanupTarget<'_>,
    ) {
        match node_id {
            Some(node_id) => {
                self.cleanup_unused_watch_preimages_with_hook(node_id, target, || {});
            }
            None => {
                let node_ids: HashSet<_> = self
                    .watch_preimage_entries(None)
                    .into_iter()
                    .filter(|(_, payment_hash)| target.matches(payment_hash))
                    .map(|(node_id, _)| node_id)
                    .collect();
                for node_id in node_ids {
                    self.cleanup_unused_watch_preimages_with_hook(&node_id, target, || {});
                }
            }
        }
    }

    fn cleanup_unused_watch_preimages_with_hook(
        &self,
        node_id: &NodeId,
        target: WatchtowerPreimageCleanupTarget<'_>,
        before_commit: impl FnOnce(),
    ) {
        let lock = self.watchtower_write_lock(node_id);
        let _guard = lock.lock();
        self.cleanup_unused_watch_preimages_locked(node_id, target, before_commit);
    }

    fn cleanup_unused_watch_preimages_locked(
        &self,
        node_id: &NodeId,
        target: WatchtowerPreimageCleanupTarget<'_>,
        before_commit: impl FnOnce(),
    ) -> usize {
        let preimages = match target {
            WatchtowerPreimageCleanupTarget::Exact(payment_hash) => {
                if self
                    .get(Self::watchtower_node_payment_hash_key(
                        node_id,
                        payment_hash,
                    ))
                    .is_some()
                {
                    vec![(node_id.clone(), *payment_hash)]
                } else {
                    Vec::new()
                }
            }
            _ => self.watch_preimage_entries(Some(node_id)),
        };
        if preimages.is_empty() {
            return 0;
        }

        let mut batch = self.batch();
        let mut removed = 0usize;
        for (node_id, payment_hash) in preimages {
            if !target.matches(&payment_hash) {
                continue;
            }

            if !self.watch_preimage_in_use(&node_id, &payment_hash) {
                batch.delete(Self::watchtower_preimage_key(&node_id, &payment_hash));
                batch.delete(Self::watchtower_node_payment_hash_key(
                    &node_id,
                    &payment_hash,
                ));
                removed += 1;
            }
        }
        if removed > 0 {
            before_commit();
            let mut counts = self.watchtower_quota_counts.lock();
            batch.commit();
            counts.dec_preimages(node_id, removed);
        }
        removed
    }
}

impl NetworkActorStateStore for Store {
    fn get_network_actor_state(&self, id: &Pubkey) -> Option<PersistentNetworkActorState> {
        let key = [
            &[PUBLIC_KEY_NETWORK_ACTOR_STATE_PREFIX],
            &id.serialize()[..],
        ]
        .concat();
        self.get(key)
            .map(|value| deserialize_from(value.as_ref(), "PersistentNetworkActorState"))
    }

    fn insert_network_actor_state(&self, id: &Pubkey, state: PersistentNetworkActorState) {
        let mut batch = self.batch();
        let kv = KeyValue::NetworkActorState(*id, state);
        batch.put(kv.key(), kv.value());
        batch.commit();
    }
}

impl ChannelActorStateStore for Store {
    fn persist_channel_open_failure_detail(&self, channel_id: &Hash256, detail: String) {
        if let Some(mut record) = self.get_channel_open_record(channel_id) {
            if record.status != fiber_types::ChannelOpeningStatus::ChannelReady
                && record.failure_detail.is_none()
            {
                record.fail(detail);
                self.insert_channel_open_record(record);
            }
        }
    }

    fn get_ordinary_trampoline_context(
        &self,
        payment_hash: Hash256,
    ) -> Option<fiber_types::TrampolineContext> {
        let key = [&[PAYMENT_SESSION_PREFIX], payment_hash.as_ref()].concat();
        self.get(key)
            .map(|value| deserialize_from::<PaymentSession>(value.as_ref(), "PaymentSession"))
            .and_then(|session| session.request.trampoline_context)
    }
    #[cfg(not(target_arch = "wasm32"))]
    fn is_internal_channel(&self, peer: &Pubkey) -> Result<bool, String> {
        // Only Public T owns hosted peers. Tenant stores must retain their own
        // timeout policy and must not resolve peers through the host's registry.
        if self.namespace.is_some() {
            return Ok(false);
        }
        #[cfg(feature = "lsp")]
        {
            return crate::lsp::TenantRegistry::new(self.namespaced(NodeNamespace::lsp_metadata()))
                .find_by_tenant_pubkey(peer)
                .map(|tenant| tenant.is_some());
        }
        #[cfg(not(feature = "lsp"))]
        {
            let _ = peer;
            Ok(false)
        }
    }

    fn trampoline_payment_session_for_tlc(
        &self,
        payment_hash: Hash256,
        channel_id: Hash256,
        tlc_id: u64,
    ) -> Option<PaymentSessionKey> {
        let scoped = PaymentSessionKey {
            payment_hash,
            upstream_tlc_key: Some(UpstreamTlcKey {
                incoming_channel_id: channel_id,
                incoming_tlc_id: tlc_id,
            }),
        };
        // Check the scoped hosted session before any ordinary unscoped session sharing the hash.
        [scoped, payment_hash.into()].into_iter().find(|&key| {
            self.get_payment_session(key)
                .and_then(|session| session.request.trampoline_context)
                .is_some_and(|context| {
                    context.previous_tlcs.iter().any(|previous| {
                        previous.prev_channel_id == channel_id && previous.prev_tlc_id == tlc_id
                    })
                })
        })
    }

    fn has_active_hosted_delivery_for_tlc(
        &self,
        payment_hash: Hash256,
        channel_id: Hash256,
        tlc_id: u64,
    ) -> bool {
        if self.namespace.is_some() {
            return false;
        }
        #[cfg(all(feature = "lsp", not(target_arch = "wasm32")))]
        {
            let key = crate::lsp::LspPaymentDeliveryKey {
                incoming_channel_id: channel_id,
                incoming_tlc_id: tlc_id,
            };
            match crate::lsp::LspPaymentDeliveryStore::get_lsp_payment_delivery(
                &self.namespaced(NodeNamespace::lsp_metadata()),
                &key,
            ) {
                Ok(Some(delivery)) => {
                    delivery.payment_hash == payment_hash && !delivery.status.is_final()
                }
                Ok(None) => false,
                Err(error) => {
                    tracing::warn!(
                        %payment_hash,
                        %channel_id,
                        tlc_id,
                        %error,
                        "Failed to inspect hosted delivery ownership for incoming TLC; preserving TLC"
                    );
                    true
                }
            }
        }
        #[cfg(not(all(feature = "lsp", not(target_arch = "wasm32"))))]
        {
            let _ = (payment_hash, channel_id, tlc_id);
            false
        }
    }

    fn get_channel_actor_state(&self, id: &Hash256) -> Option<ChannelActorState> {
        #[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
        if crate::simulation::is_running() && !crate::simulation::is_marks_suppressed() {
            crate::simulation::record_store_channel_read();
        }
        self.channel_states().get(id)
    }

    fn insert_channel_actor_state(&self, state: ChannelActorState) {
        #[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
        let settlements = if crate::simulation::is_running() {
            Some(crate::simulation::diff_tlc_settlements(
                self.channel_states().get(&state.id).as_ref(),
                &state,
            ))
        } else {
            None
        };
        self.channel_states().insert(state);
        #[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
        if let Some(settlements) = settlements {
            crate::simulation::publish_tlc_settlements(settlements);
        }
    }

    fn move_channel_actor_state(&self, old_id: &Hash256, state: ChannelActorState) {
        self.channel_states().move_to(old_id, state)
    }

    fn delete_channel_actor_state(&self, id: &Hash256) {
        self.channel_states().delete(id)
    }

    fn get_channel_ids_by_pubkey(&self, pubkey: &Pubkey) -> Vec<Hash256> {
        let pubkey_bytes = pubkey.serialize();
        let prefix = [&[PUBKEY_CHANNEL_ID_PREFIX][..], &pubkey_bytes[..]].concat();
        self.collect_by_prefix(&prefix)
            .into_iter()
            .map(|kv| {
                let channel_id: [u8; 32] = kv.key[prefix.len()..]
                    .try_into()
                    .expect("channel id should be 32 bytes");
                channel_id.into()
            })
            .collect()
    }

    fn get_channel_states(&self, pubkey: Option<Pubkey>) -> Vec<(Pubkey, Hash256, ChannelState)> {
        #[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
        if pubkey.is_none()
            && crate::simulation::is_running()
            && !crate::simulation::is_marks_suppressed()
        {
            crate::simulation::record_store_channel_scan();
        }
        let prefix = match pubkey {
            Some(pubkey) => {
                let pubkey_bytes = pubkey.serialize();
                [&[PUBKEY_CHANNEL_ID_PREFIX][..], &pubkey_bytes[..]].concat()
            }
            None => vec![PUBKEY_CHANNEL_ID_PREFIX],
        };
        self.collect_by_prefix(&prefix)
            .into_iter()
            .map(|kv| {
                let key_len = kv.key.len();
                let pubkey = Pubkey::from_slice(&kv.key[1..key_len - 32])
                    .expect("deserialize pubkey should be OK");
                let channel_id: [u8; 32] = kv.key[key_len - 32..]
                    .try_into()
                    .expect("channel id should be 32 bytes");
                let state = deserialize_from(kv.value.as_ref(), "ChannelState");
                (pubkey, channel_id.into(), state)
            })
            .collect()
    }

    fn other_channel_has_pending_payment_hash(
        &self,
        payment_hash: &Hash256,
        channel_id: &Hash256,
    ) -> bool {
        let prefix = [&[PAYMENT_HASH_CHANNEL_ID_PREFIX][..], payment_hash.as_ref()].concat();
        let take_prefix = prefix.clone();
        // Two rows are enough: at most one of them is the excluded channel.
        self.collect_iterator(
            prefix,
            IteratorDirection::Forward,
            Box::new(move |key| key.starts_with(&take_prefix)),
            2,
        )
        .into_iter()
        .any(|kv| kv.key.get(33..) != Some(channel_id.as_ref()))
    }

    fn get_channel_state_by_outpoint(&self, outpoint: &OutPoint) -> Option<ChannelActorState> {
        let key = [&[CHANNEL_OUTPOINT_CHANNEL_ID_PREFIX], outpoint.as_slice()].concat();
        self.get(key)
            .map(|channel_id| deserialize_from(channel_id.as_ref(), "Hash256"))
            .and_then(|channel_id: Hash256| self.get_channel_actor_state(&channel_id))
    }

    fn get_all_channel_states(&self) -> Vec<ChannelActorState> {
        let prefix = &[CHANNEL_ACTOR_STATE_PREFIX];
        self.collect_by_prefix(prefix)
            .into_iter()
            // A concurrent move or delete removes both records of an id, so an id collected here
            // may be gone by the time it is read; only a half record is an error, and `load`
            // reports that itself.
            .filter_map(|kv| {
                let channel_id: [u8; 32] = kv.key[1..]
                    .try_into()
                    .expect("channel id should be 32 bytes");
                self.get_channel_actor_state(&channel_id.into())
            })
            .collect()
    }

    fn insert_payment_custom_records(
        &self,
        payment_hash: &Hash256,
        custom_records: PaymentCustomRecords,
    ) {
        let mut batch = self.batch();
        let kv = KeyValue::PaymentCustomRecord(*payment_hash, custom_records);
        batch.put(kv.key(), kv.value());
        batch.commit();
    }

    fn get_payment_custom_records(&self, payment_hash: &Hash256) -> Option<PaymentCustomRecords> {
        let key = [&[PAYMENT_CUSTOM_RECORD_PREFIX], payment_hash.as_ref()].concat();
        self.get(key)
            .map(|v| deserialize_from(v.as_ref(), "PaymentCustomRecord"))
    }

    fn insert_payment_hold_tlc(&self, payment_hash: Hash256, hold_tlc: HoldTlc) {
        let mut batch = self.batch();
        let kv = KeyValue::HoldTlc(
            (payment_hash, hold_tlc.channel_id, hold_tlc.tlc_id),
            hold_tlc.hold_expire_at,
        );
        batch.put(kv.key(), kv.value());
        batch.commit();
    }

    fn remove_payment_hold_tlc(&self, payment_hash: &Hash256, channel_id: &Hash256, tlc_id: u64) {
        let prefix = [
            &[HOLD_TLC_PREFIX],
            payment_hash.as_ref(),
            channel_id.as_ref(),
            &tlc_id.to_le_bytes(),
        ]
        .concat();
        let mut batch = self.batch();
        batch.delete(prefix);
        batch.commit();
    }

    fn get_payment_hold_tlcs(&self, payment_hash: Hash256) -> Vec<HoldTlc> {
        let prefix = [&[HOLD_TLC_PREFIX], payment_hash.as_ref()].concat();
        self.collect_by_prefix(&prefix)
            .into_iter()
            .map(|kv| {
                let (_, hold_tlc) = parse_hold_tlc(&kv.key, &kv.value);
                hold_tlc
            })
            .collect()
    }

    fn get_node_hold_tlcs(&self) -> HashMap<Hash256, Vec<HoldTlc>> {
        let prefix = [HOLD_TLC_PREFIX];
        self.collect_by_prefix(&prefix)
            .into_iter()
            .map(|kv| parse_hold_tlc(&kv.key, &kv.value))
            .fold(
                HashMap::default(),
                |mut acc: HashMap<Hash256, Vec<HoldTlc>>, (payment_hash, hold_tlc)| {
                    acc.entry(payment_hash).or_default().push(hold_tlc);
                    acc
                },
            )
    }

    fn has_watch_channel(&self, channel_id: &Hash256) -> bool {
        #[cfg(feature = "watchtower")]
        {
            use crate::watchtower::WatchtowerStore;
            self.get_watch_channels()
                .iter()
                .any(|w| w.channel_id == *channel_id)
        }
        #[cfg(not(feature = "watchtower"))]
        {
            let _ = channel_id;
            false
        }
    }

    fn get_onchain_tlc_settlement(
        &self,
        channel_id: &Hash256,
        tlc_id: TLCId,
        payment_hash: &Hash256,
    ) -> Option<OnChainTlcSettlement> {
        #[cfg(feature = "watchtower")]
        {
            if self.namespace.is_some() {
                let node_id = self.local_watchtower_node_id(channel_id)?;
                // Legacy proofs have no node identity and cannot establish
                // tenant ownership. Hosted tenants only consume exact proofs
                // from the host watchtower, never another namespace's fallback.
                let key = Self::tlc_on_chain_settled_key(&node_id, channel_id, tlc_id);
                return self
                    .inner
                    .get(key)
                    .map(|value| deserialize_from(value.as_ref(), "OnChainTlcSettlement"));
            }
            WatchtowerStore::get_onchain_tlc_settlement(
                self,
                &NodeId::local(),
                channel_id,
                tlc_id,
                payment_hash,
            )
        }
        #[cfg(not(feature = "watchtower"))]
        {
            let _ = (channel_id, tlc_id, payment_hash);
            None
        }
    }

    fn store_shutdown_settlement_record(
        &self,
        channel_id: &Hash256,
        record: &ShutdownSettlementRecord,
    ) {
        let key = [&[CHANNEL_SHUTDOWN_SETTLEMENT_PREFIX], channel_id.as_ref()].concat();
        let value = serialize_to_vec(record, "ShutdownSettlementRecord");
        self.put(key, value);
    }

    fn get_shutdown_settlement_record(
        &self,
        channel_id: &Hash256,
    ) -> Option<ShutdownSettlementRecord> {
        let key = [&[CHANNEL_SHUTDOWN_SETTLEMENT_PREFIX], channel_id.as_ref()].concat();
        self.get(&key)
            .and_then(|v| bincode::deserialize::<ShutdownSettlementRecord>(&v).ok())
    }

    fn delete_shutdown_settlement_record(&self, channel_id: &Hash256) {
        let key = [&[CHANNEL_SHUTDOWN_SETTLEMENT_PREFIX], channel_id.as_ref()].concat();
        self.delete(&key);
    }

    #[cfg(feature = "watchtower")]
    fn get_local_watch_channel(&self, channel_id: &Hash256) -> Option<ChannelData> {
        let node_id = self.local_watchtower_node_id(channel_id)?;
        let key = [
            &[WATCHTOWER_CHANNEL_PREFIX],
            node_id.as_ref(),
            channel_id.as_ref(),
        ]
        .concat();
        self.inner
            .get(&key)
            .map(|v| deserialize_from(&v, "ChannelData"))
    }

    #[cfg(not(feature = "watchtower"))]
    fn get_local_watch_channel(&self, _channel_id: &Hash256) -> Option<ChannelData> {
        None
    }

    #[cfg(feature = "watchtower")]
    fn get_local_superseded_remote_settlements(&self, channel_id: &Hash256) -> Vec<SettlementData> {
        let Some(node_id) = self.local_watchtower_node_id(channel_id) else {
            return Vec::new();
        };
        superseded_settlements(&self.inner, &node_id, channel_id)
    }
}

fn tenant_channel_opening_key(channel_id: &Hash256) -> Vec<u8> {
    let mut key = Vec::with_capacity(1 + channel_id.as_ref().len());
    key.push(TENANT_CHANNEL_OPENING_PREFIX);
    key.extend_from_slice(channel_id.as_ref());
    key
}

pub(super) fn stage_move_channel_open_records(
    batch: &mut impl BatchWriter,
    temporary_channel_id: &Hash256,
    record: Option<ChannelOpenRecord>,
    opening: Option<crate::fiber::channel::TenantChannelOpening>,
) {
    if let Some(opening) = opening {
        if opening.channel_id != *temporary_channel_id {
            batch.delete(tenant_channel_opening_key(temporary_channel_id));
        }
        batch.put(
            tenant_channel_opening_key(&opening.channel_id),
            serde_json::to_vec(&opening).expect("serializable tenant opening"),
        );
    }
    if let Some(record) = record {
        if record.channel_id != *temporary_channel_id {
            let old_key = [&[CHANNEL_OPEN_RECORD_PREFIX], temporary_channel_id.as_ref()].concat();
            batch.delete(old_key);
        }
        let kv = KeyValue::ChannelOpenRecord(record.channel_id, record);
        batch.put(kv.key(), kv.value());
    }
}

impl ChannelOpenRecordStore for Store {
    // Use a tenant-namespaced Store: get() prefixes the key and reads only that tenant's record.
    fn get_tenant_channel_opening(
        &self,
        channel_id: &Hash256,
    ) -> Option<crate::fiber::channel::TenantChannelOpening> {
        self.get(tenant_channel_opening_key(channel_id))
            .map(|bytes| serde_json::from_slice(&bytes).expect("valid persisted tenant opening"))
    }

    fn list_tenant_channel_openings(&self) -> Vec<crate::fiber::channel::TenantChannelOpening> {
        self.collect_by_prefix(&[TENANT_CHANNEL_OPENING_PREFIX])
            .into_iter()
            .map(|pair| {
                serde_json::from_slice(&pair.value).expect("valid persisted tenant opening")
            })
            .collect()
    }

    // put()/delete() prefix the key with this Store's tenant namespace; each
    // opening has its own channel-id key.
    fn put_tenant_channel_opening(&self, opening: crate::fiber::channel::TenantChannelOpening) {
        self.put(
            tenant_channel_opening_key(&opening.channel_id),
            serde_json::to_vec(&opening).expect("serializable tenant opening"),
        );
    }

    fn delete_tenant_channel_opening(&self, channel_id: &Hash256) {
        self.delete(tenant_channel_opening_key(channel_id));
    }

    fn get_channel_open_records(&self) -> Vec<ChannelOpenRecord> {
        let prefix = [CHANNEL_OPEN_RECORD_PREFIX];
        self.collect_by_prefix(&prefix)
            .into_iter()
            .map(|kv| deserialize_from(kv.value.as_ref(), "ChannelOpenRecord"))
            .collect()
    }

    fn get_channel_open_record(&self, channel_id: &Hash256) -> Option<ChannelOpenRecord> {
        let key = [&[CHANNEL_OPEN_RECORD_PREFIX], channel_id.as_ref()].concat();
        self.get(key)
            .map(|v| deserialize_from(v.as_ref(), "ChannelOpenRecord"))
    }

    fn insert_channel_open_record(&self, record: ChannelOpenRecord) {
        let mut batch = self.batch();
        let kv = KeyValue::ChannelOpenRecord(record.channel_id, record);
        batch.put(kv.key(), kv.value());
        batch.commit();
    }

    fn delete_channel_open_record(&self, channel_id: &Hash256) {
        let key = [&[CHANNEL_OPEN_RECORD_PREFIX], channel_id.as_ref()].concat();
        self.delete(key);
    }

    fn move_channel_open_records(
        &self,
        temporary_channel_id: &Hash256,
        record: Option<ChannelOpenRecord>,
        opening: Option<crate::fiber::channel::TenantChannelOpening>,
    ) {
        let mut batch = self.batch();
        stage_move_channel_open_records(&mut batch, temporary_channel_id, record, opening);
        batch.commit();
    }
}

impl InvoiceStore for Store {
    fn get_invoice(&self, id: &Hash256) -> Option<CkbInvoice> {
        let key = [&[CKB_INVOICE_PREFIX], id.as_ref()].concat();
        self.get(key).map(|v| deserialize_from(&v, "CkbInvoice"))
    }

    fn get_invoices_with_limit(
        &self,
        limit: usize,
        after: Option<Hash256>,
    ) -> Result<Vec<(CkbInvoice, CkbInvoiceStatus)>, InvoiceError> {
        let prefix = [CKB_INVOICE_PREFIX];
        let iter = match after {
            Some(hash) => self.prefix_iterator_from(prefix, [&prefix[..], hash.as_ref()].concat()),
            None => self.prefix_iterator(prefix),
        };
        let invoices: Vec<CkbInvoice> = iter
            .take(limit)
            .map(|(_, value)| deserialize_from(&value, "CkbInvoice"))
            .collect();
        let keys: Vec<_> = invoices
            .iter()
            .map(|invoice| {
                [
                    &[CKB_INVOICE_STATUS_PREFIX],
                    invoice.payment_hash().as_ref(),
                ]
                .concat()
            })
            .collect();
        invoices
            .into_iter()
            .zip(self.multi_get(&keys))
            .map(|(invoice, status)| {
                let status = status.ok_or(InvoiceError::InvoiceNotFound)?;
                Ok((invoice, deserialize_from(&status, "CkbInvoiceStatus")))
            })
            .collect()
    }

    fn insert_invoice(
        &self,
        invoice: CkbInvoice,
        preimage: Option<Hash256>,
    ) -> Result<(), InvoiceError> {
        let payment_hash = *invoice.payment_hash();
        if self.get_invoice(&payment_hash).is_some() {
            return Err(InvoiceError::DuplicatedInvoice(payment_hash.to_string()));
        }

        let mut batch = self.batch();
        let kv = KeyValue::CkbInvoice(payment_hash, invoice);
        batch.put(kv.key(), kv.value());
        let kv = KeyValue::CkbInvoiceStatus(payment_hash, CkbInvoiceStatus::Open);
        batch.put(kv.key(), kv.value());
        if let Some(preimage) = preimage {
            let kv = KeyValue::Preimage(payment_hash, preimage);
            batch.put(kv.key(), kv.value());
            batch.put(
                [&[INVOICE_PREIMAGE_PREFIX], payment_hash.as_ref()].concat(),
                serialize_to_vec(&(), "invoice preimage marker"),
            );
        }
        batch.commit();
        self.notify(StoreChange::PutCkbInvoiceStatus {
            payment_hash,
            invoice_status: CkbInvoiceStatus::Open,
        });
        if let Some(preimage) = preimage {
            self.notify(StoreChange::PutPreimage {
                payment_hash,
                payment_preimage: preimage,
            });
        }
        return Ok(());
    }

    fn update_invoice_status(
        &self,
        id: &Hash256,
        status: crate::invoice::CkbInvoiceStatus,
    ) -> Result<(), InvoiceError> {
        self.get_invoice(id).ok_or(InvoiceError::InvoiceNotFound)?;
        let mut batch = self.batch();
        let kv = KeyValue::CkbInvoiceStatus(*id, status);
        batch.put(kv.key(), kv.value());
        batch.commit();
        self.notify(StoreChange::PutCkbInvoiceStatus {
            payment_hash: *id,
            invoice_status: status,
        });
        Ok(())
    }

    fn get_invoice_status(&self, id: &Hash256) -> Option<CkbInvoiceStatus> {
        let key = [&[CKB_INVOICE_STATUS_PREFIX], id.as_ref()].concat();
        self.get(key)
            .map(|v| deserialize_from(v.as_ref(), "CkbInvoiceStatus"))
    }

    fn has_invoice_preimage(&self, id: &Hash256) -> bool {
        let key = [&[INVOICE_PREIMAGE_PREFIX], id.as_ref()].concat();
        self.get(key).is_some()
    }
}

impl PreimageStore for Store {
    fn insert_preimage(&self, payment_hash: Hash256, preimage: Hash256) {
        let kv = KeyValue::Preimage(payment_hash, preimage);
        let key = kv.key();
        if let Some(existing) = self
            .get(&key)
            .map(|v| deserialize_from::<Hash256>(v.as_ref(), "Preimage"))
        {
            if existing == preimage {
                // Watchers are in-memory. Replaying the same persisted preimage after restart must
                // still emit PutPreimage so CCH/payment tracking can recover success events.
                self.notify(StoreChange::PutPreimage {
                    payment_hash,
                    payment_preimage: preimage,
                });
                return;
            }
            tracing::warn!(
                "Overwriting preimage for payment hash {:?}: existing value differs",
                payment_hash
            );
        }

        let mut batch = self.batch();
        batch.put(key, kv.value());
        batch.commit();
        self.notify(StoreChange::PutPreimage {
            payment_hash,
            payment_preimage: preimage,
        });
    }

    fn remove_preimage(&self, payment_hash: &Hash256) {
        let mut batch = self.batch();
        batch.delete([&[PREIMAGE_PREFIX], payment_hash.as_ref()].concat());
        batch.delete([&[INVOICE_PREIMAGE_PREFIX], payment_hash.as_ref()].concat());
        batch.commit();
    }

    #[cfg(feature = "watchtower")]
    fn get_preimage(&self, payment_hash: &Hash256) -> Option<Hash256> {
        let key = [&[PREIMAGE_PREFIX], payment_hash.as_ref()].concat();
        self.get(key)
            .map(|v| deserialize_from(v.as_ref(), "Preimage"))
            .or_else(|| self.get_watch_preimage(&NodeId::local(), payment_hash))
    }

    #[cfg(not(feature = "watchtower"))]
    fn get_preimage(&self, payment_hash: &Hash256) -> Option<Hash256> {
        let key = [&[PREIMAGE_PREFIX], payment_hash.as_ref()].concat();
        self.get(key)
            .map(|v| deserialize_from(v.as_ref(), "Preimage"))
    }
}

impl NetworkGraphStateStore for Store {
    fn get_payment_session(
        &self,
        session_key: impl Into<PaymentSessionKey>,
    ) -> Option<PaymentSession> {
        let session_key = session_key.into();
        let prefix = [
            &[PAYMENT_SESSION_PREFIX],
            session_key.storage_bytes().as_slice(),
        ]
        .concat();
        self.get(prefix)
            .map(|v| deserialize_from(v.as_ref(), "PaymentSession"))
            .map(|session: PaymentSession| self.restore_payment_session(session))
    }

    fn get_persisted_payment_status(
        &self,
        session_key: impl Into<PaymentSessionKey>,
    ) -> Option<PaymentStatus> {
        let session_key = session_key.into();
        let key = [
            &[PAYMENT_SESSION_PREFIX],
            session_key.storage_bytes().as_slice(),
        ]
        .concat();
        self.get(key)
            .map(|v| deserialize_from::<PaymentSession>(v.as_ref(), "PaymentSession").status)
    }

    fn get_all_payment_sessions(&self) -> Vec<PaymentSession> {
        let prefix = [PAYMENT_SESSION_PREFIX];
        self.collect_by_prefix(&prefix)
            .into_iter()
            .map(|kv| {
                let session: PaymentSession = deserialize_from(kv.value.as_ref(), "PaymentSession");
                self.restore_payment_session(session)
            })
            .collect()
    }

    fn get_payment_hashes_with_channel_index(&self) -> HashSet<Hash256> {
        // Key: prefix(1) | outpoint(36) | payment hash(32) | attempt id(8).
        // Stream the index and deduplicate without loading sessions or attempts.
        self.prefix_iterator([ATTEMPT_CHANNEL_INDEX_PREFIX])
            .filter_map(|(key, _)| key.get(37..69)?.try_into().ok())
            .collect()
    }

    fn reconcile_attempts_channel_index(&self) -> HashSet<PaymentSessionKey> {
        // Enumerate only recovery keys, never the payment/attempt tables. Group by
        // payment so completion checks load its attempts and channel work once.
        let mut indexed = HashMap::<PaymentSessionKey, Vec<(Vec<u8>, u64)>>::default();
        for (key, _) in self.prefix_iterator([ATTEMPT_CHANNEL_INDEX_PREFIX]) {
            if !matches!(key.len(), 77 | 117) {
                continue;
            }
            let session_end = key.len() - 8;
            let hash = PaymentSessionKey {
                payment_hash: Hash256::from(
                    <[u8; 32]>::try_from(&key[37..69]).expect("index hash"),
                ),
                upstream_tlc_key: (session_end == 109).then(|| UpstreamTlcKey {
                    incoming_channel_id: Hash256::from(
                        <[u8; 32]>::try_from(&key[69..101]).expect("index upstream channel"),
                    ),
                    incoming_tlc_id: u64::from_le_bytes(
                        key[101..109].try_into().expect("index upstream TLC"),
                    ),
                }),
            };
            let id = u64::from_le_bytes(key[session_end..].try_into().expect("index attempt id"));
            indexed.entry(hash).or_default().push((key.to_vec(), id));
        }
        let mut hashes = HashSet::default();
        for (hash, entries) in indexed {
            let session = self.get_payment_session(hash);
            if session.is_some() {
                hashes.insert(hash);
            }
            let finished = session.as_ref().is_none_or(|session| {
                session.status.is_final() && !session.has_pending_payment_work(self)
            });
            // Bound write batches even when an old node accumulated many aliases.
            for chunk in entries.chunks(256) {
                let mut batch = self.batch();
                let mut changed = false;
                for (key, id) in chunk {
                    let current_key = if finished {
                        None
                    } else {
                        session.as_ref().and_then(|session| {
                            session
                                .attempts()
                                .find(|attempt| attempt.id == *id)
                                .and_then(|attempt| attempt.first_hop_channel_outpoint())
                                .map(|outpoint| {
                                    KeyValue::AttemptChannelIndex((outpoint.clone(), hash, *id))
                                        .key()
                                })
                        })
                    };
                    if current_key.as_ref() == Some(key) {
                        continue;
                    }
                    batch.delete(key.clone());
                    if let Some(current_key) = current_key {
                        if self.get(&current_key).is_none() {
                            batch.put(current_key, vec![]);
                        }
                    }
                    changed = true;
                }
                if changed {
                    batch.commit();
                }
            }
        }
        hashes
    }

    fn get_payment_sessions_with_status(&self, status: PaymentStatus) -> Vec<PaymentSession> {
        let prefix = [PAYMENT_SESSION_PREFIX];
        self.collect_by_prefix(&prefix)
            .into_iter()
            .filter_map(|kv| {
                let session: PaymentSession = deserialize_from(kv.value.as_ref(), "PaymentSession");
                self.filter_payment_session(session, Some(status))
            })
            .collect()
    }

    fn get_payment_sessions_with_limit(
        &self,
        limit: usize,
        after: Option<Hash256>,
        status: Option<PaymentStatus>,
    ) -> Vec<PaymentSession> {
        let prefix = [PAYMENT_SESSION_PREFIX];
        let start_key = after.map(|h| [&[PAYMENT_SESSION_PREFIX], h.as_ref()].concat());
        let iter = match start_key {
            Some(key) => self.prefix_iterator_from(prefix, key),
            None => self.prefix_iterator(prefix),
        };

        iter.filter_map(|(_key, value)| {
            let session: PaymentSession = deserialize_from(&value, "PaymentSession");
            if session.request.upstream_tlc_key.is_some() {
                return None;
            }
            self.filter_payment_session(session, status)
        })
        .take(limit)
        .collect()
    }

    fn insert_payment_session(&self, session: PaymentSession) {
        let payment_hash = session.payment_hash();
        let is_public = session.request.upstream_tlc_key.is_none();
        let mut batch = self.batch();
        let kv = KeyValue::PaymentSession(session.session_key(), session);
        batch.put(kv.key(), kv.value());
        batch.commit();
        if is_public {
            self.publish_payment_result(payment_hash);
        }
    }

    fn publish_payment_result(&self, session_key: impl Into<PaymentSessionKey>) {
        let session_key = session_key.into();
        // Public subscriptions are hash addressed, never disclose hosted execution outcomes.
        if session_key.upstream_tlc_key.is_some() {
            return;
        }
        let payment_hash = session_key.payment_hash;
        let Some(mut session) = self.get_payment_session(session_key) else {
            return;
        };
        session.status = session.effective_status(self);
        let payment_preimage = session.payment_preimage();
        self.notify(StoreChange::PutPaymentSession {
            payment_hash,
            payment_session: session,
            payment_preimage,
        });
    }

    fn get_attempt(
        &self,
        session_key: impl Into<PaymentSessionKey>,
        attempt_id: u64,
    ) -> Option<Attempt> {
        let session_key = session_key.into();
        let key = [
            &[ATTEMPT_PREFIX],
            session_key.storage_bytes().as_slice(),
            &attempt_id.to_le_bytes(),
        ]
        .concat();
        self.get(key)
            .map(|v| deserialize_from(v.as_ref(), "Attempt"))
    }

    fn insert_attempt(&self, attempt: Attempt) {
        assert_ne!(attempt.id, 0, "Attempt ID should not be zero");

        let first_hop_outpoint = attempt.first_hop_channel_outpoint().cloned();
        let previous = self.get_attempt(attempt.session_key(), attempt.id);
        let previous_outpoint = previous
            .as_ref()
            .and_then(|a| a.first_hop_channel_outpoint());

        let mut batch = self.batch();

        // Update the main attempt record
        let kv = KeyValue::Attempt((attempt.session_key(), attempt.id), attempt.clone());
        batch.put(kv.key(), kv.value());

        // Route changes and their wake-up index must become durable together.
        // Status/preimage updates must not recreate an already retired index.
        if previous.is_none() || previous_outpoint != first_hop_outpoint.as_ref() {
            if let Some(outpoint) = previous_outpoint {
                batch.delete(
                    KeyValue::AttemptChannelIndex((
                        outpoint.clone(),
                        attempt.session_key(),
                        attempt.id,
                    ))
                    .key(),
                );
            }
            if let Some(outpoint) = first_hop_outpoint {
                let kv =
                    KeyValue::AttemptChannelIndex((outpoint, attempt.session_key(), attempt.id));
                batch.put(kv.key(), kv.value());
            }
        }

        batch.commit();
        if attempt.upstream_tlc_key.is_none() {
            self.notify(StoreChange::PutAttempt {
                payment_hash: attempt.payment_hash,
                attempt_status: attempt.status,
            });
        }
    }

    fn get_attempts(&self, session_key: impl Into<PaymentSessionKey>) -> Vec<Attempt> {
        let session_key = session_key.into();
        let prefix = [&[ATTEMPT_PREFIX], session_key.storage_bytes().as_slice()].concat();
        self.collect_by_prefix(&prefix)
            .into_iter()
            .map(|kv| deserialize_from::<Attempt>(kv.value.as_ref(), "Attempt"))
            // A hash-only prefix also matches hosted executions. All callers,
            // including cleanup, must select the complete execution identity.
            .filter(|attempt| attempt.session_key() == session_key)
            .collect()
    }

    fn delete_attempts(&self, session_key: impl Into<PaymentSessionKey>) {
        let session_key = session_key.into();
        let mut batch = self.batch();

        // Delete both main records and channel index entries
        for attempt in self.get_attempts(session_key) {
            if let Some(outpoint) = attempt.first_hop_channel_outpoint() {
                let index =
                    KeyValue::AttemptChannelIndex((outpoint.clone(), session_key, attempt.id));
                batch.delete(index.key());
            }
            batch.delete(KeyValue::Attempt((session_key, attempt.id), attempt).key());
        }

        batch.commit();
    }

    fn delete_unsettled_attempts(&self, session_key: impl Into<PaymentSessionKey>) {
        let session_key = session_key.into();
        let mut batch = self.batch();
        for attempt in self.get_attempts(session_key) {
            // Retain delivered value so retrying cannot overpay the recipient.
            if attempt.is_success() {
                continue;
            }
            if let Some(outpoint) = attempt.first_hop_channel_outpoint() {
                batch.delete(
                    KeyValue::AttemptChannelIndex((outpoint.clone(), session_key, attempt.id))
                        .key(),
                );
            }
            batch.delete(KeyValue::Attempt((session_key, attempt.id), attempt).key());
        }
        batch.commit();
    }

    fn clear_attempts_channel_index(&self, session_key: impl Into<PaymentSessionKey>) {
        let session_key = session_key.into();
        let finished = self
            .get_payment_session(session_key)
            .is_some_and(|session| {
                session.status.is_final() && !session.has_pending_payment_work(self)
            });
        if !finished {
            return;
        }
        let mut batch = self.batch();
        for attempt in self.get_attempts(session_key) {
            if let Some(outpoint) = attempt.first_hop_channel_outpoint() {
                let index =
                    KeyValue::AttemptChannelIndex((outpoint.clone(), session_key, attempt.id));
                batch.delete(index.key());
            }
        }

        batch.commit();
    }

    fn get_pending_attempts_by_channel_outpoint(
        &self,
        channel_outpoint: &OutPoint,
    ) -> Vec<Attempt> {
        let prefix = [&[ATTEMPT_CHANNEL_INDEX_PREFIX], channel_outpoint.as_slice()].concat();

        self.collect_by_prefix(&prefix)
            .into_iter()
            .filter_map(|kv| {
                // [PREFIX, outpoint(36), payment_hash(32), optional upstream TLC(40), attempt_id(8)]
                // The upstream TLC is incoming_channel_id(32) + incoming_tlc_id(8).
                let key_slice: &[u8] = &kv.key;
                let outpoint_len = channel_outpoint.as_slice().len();
                let prefix_and_outpoint_len = 1 + outpoint_len;

                if key_slice.len() < prefix_and_outpoint_len + 32 + 8 {
                    return None;
                }

                let payment_hash_start = prefix_and_outpoint_len;
                let payment_hash_end = payment_hash_start + 32;
                let attempt_id_start = key_slice.len() - 8;
                let attempt_id_end = attempt_id_start + 8;

                let payment_hash: Hash256 = (&key_slice[payment_hash_start..payment_hash_end])
                    .try_into()
                    .ok()?;
                let attempt_id = u64::from_le_bytes(
                    key_slice[attempt_id_start..attempt_id_end]
                        .try_into()
                        .ok()?,
                );

                let upstream_tlc_key = match attempt_id_start - payment_hash_end {
                    0 => None,
                    40 => Some(UpstreamTlcKey {
                        incoming_channel_id: key_slice[payment_hash_end..payment_hash_end + 32]
                            .try_into()
                            .ok()?,
                        incoming_tlc_id: u64::from_le_bytes(
                            key_slice[payment_hash_end + 32..attempt_id_start]
                                .try_into()
                                .ok()?,
                        ),
                    }),
                    _ => return None,
                };
                let attempt = self.get_attempt(
                    PaymentSessionKey {
                        payment_hash,
                        upstream_tlc_key,
                    },
                    attempt_id,
                )?;
                match attempt.status {
                    AttemptStatus::Retrying => Some(attempt),
                    AttemptStatus::Created
                        if !self.channel_owns_attempt(channel_outpoint, &attempt) =>
                    {
                        Some(attempt)
                    }
                    _ => None,
                }
            })
            .collect()
    }

    fn insert_payment_history_result(
        &mut self,
        channel_outpoint: OutPoint,
        direction: Direction,
        result: TimedResult,
    ) {
        let mut batch = self.batch();
        let kv = KeyValue::PaymentHistoryTimedResult((channel_outpoint, direction), result);
        batch.put(kv.key(), kv.value());
        batch.commit();
    }

    fn remove_channel_history(&mut self, channel_outpoint: &OutPoint) {
        let prefix = [
            &[PAYMENT_HISTORY_TIMED_RESULT_PREFIX],
            channel_outpoint.as_slice(),
        ]
        .concat();
        let mut batch = self.batch();
        for kv in self.collect_by_prefix(&prefix) {
            batch.delete(kv.key);
        }
        batch.commit();
    }

    fn get_payment_history_results(&self) -> Vec<(OutPoint, Direction, TimedResult)> {
        let prefix = vec![PAYMENT_HISTORY_TIMED_RESULT_PREFIX];
        self.collect_by_prefix(&prefix)
            .into_iter()
            .map(|kv| {
                let channel_outpoint: OutPoint = OutPoint::from_slice(&kv.key[1..=36])
                    .expect("deserialize OutPoint should be OK");
                let direction = deserialize_from(&kv.key[37..], "Direction");
                let result = deserialize_from(kv.value.as_ref(), "TimedResult");
                (channel_outpoint, direction, result)
            })
            .collect()
    }
}

#[cfg(feature = "watchtower")]
impl Store {
    /// Lazily populate in-memory watchtower channel and preimage counts once from storage.
    fn ensure_watchtower_quota_counts_initialized(&self, counts: &mut WatchtowerQuotaCounts) {
        if counts.initialized {
            return;
        }
        let local_node_id = NodeId::local();
        for (raw_key, _) in self.prefix_iterator(vec![WATCHTOWER_CHANNEL_PREFIX]) {
            if let Some((channel_node_id, _)) = Self::parse_watchtower_channel_key(&raw_key) {
                if channel_node_id != local_node_id {
                    counts.channels_total += 1;
                    *counts.channels_per_node.entry(channel_node_id).or_default() += 1;
                }
            }
        }
        for (raw_key, _) in self.prefix_iterator(vec![WATCHTOWER_NODE_PAYMENTHASH_PREFIX]) {
            if raw_key.len() > 32 && raw_key.first() == Some(&WATCHTOWER_NODE_PAYMENTHASH_PREFIX) {
                let owner = NodeId::from_bytes(raw_key[1..raw_key.len() - 32].to_vec());
                if owner != local_node_id {
                    counts.preimages_total += 1;
                    *counts.preimages_per_node.entry(owner).or_default() += 1;
                }
            }
        }
        counts.initialized = true;
    }

    fn check_watch_channel_quota_counts(
        counts: &WatchtowerQuotaCounts,
        node_id: &NodeId,
        pending_node: usize,
        pending_total: usize,
        quotas: &crate::lsp_config::WatchtowerQuotas,
    ) -> Result<(), String> {
        let node_count = counts
            .channels_per_node
            .get(node_id)
            .copied()
            .unwrap_or(0)
            .saturating_add(pending_node);
        if node_count >= quotas.max_channels_per_node {
            return Err(format!(
                "watchtower channel quota exceeded for node (max {})",
                quotas.max_channels_per_node
            ));
        }
        if counts.channels_total.saturating_add(pending_total) >= quotas.max_channels_total {
            return Err(format!(
                "global watchtower channel quota exceeded (max {})",
                quotas.max_channels_total
            ));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_watch_channel_inner(
        &self,
        node_id: NodeId,
        channel_id: Hash256,
        funding_udt_type_script: Option<Script>,
        keys: WatchChannelKeys,
        settlement_data: SettlementData,
        channel_features: ChannelFeatures,
        quotas: Option<&crate::lsp_config::WatchtowerQuotas>,
    ) -> Result<bool, String> {
        let lock = self.watchtower_write_lock(&node_id);
        let _guard = lock.lock();
        let key = [
            &[WATCHTOWER_CHANNEL_PREFIX],
            node_id.as_ref(),
            channel_id.as_ref(),
        ]
        .concat();
        // Registration is at-least-once across channel actor crashes. Never reset
        // an already monitored channel's usable settlement/revocation or signer state.
        if self.get(&key).is_some() {
            return Ok(false);
        }
        let external = keys.local_settlement.is_external();
        settlement_data.validate_signing_keys(external)?;
        let (local_settlement_key, local_settlement_key_pubkey) = keys.local_settlement.to_parts();
        let value = serialize_to_vec(
            &ChannelData {
                channel_id,
                funding_udt_type_script,
                local_settlement_key,
                local_settlement_key_pubkey,
                remote_settlement_key: keys.remote_settlement,
                local_funding_pubkey: keys.local_funding,
                remote_funding_pubkey: keys.remote_funding,
                pending_remote_settlement_data: settlement_data.clone(),
                remote_settlement_data: settlement_data.clone(),
                local_settlement_data: settlement_data.clone(),
                revocation_data: None,
                channel_features,
            },
            "ChannelData",
        );
        let signer_state = if external {
            WatchtowerSignerState::External(fiber_types::WatchtowerExternalSignerState::default())
        } else {
            WatchtowerSignerState::Internal
        };
        let signer_key = [
            &[WATCHTOWER_SIGNER_PREFIX],
            node_id.as_ref(),
            channel_id.as_ref(),
        ]
        .concat();
        let mut batch = self.batch();
        batch.put(key, value);
        batch.put(
            settlement_key(WATCHTOWER_NUMBERED_SETTLEMENT_PREFIX, &node_id, &channel_id),
            serialize_to_vec(&NumberedSettlements::new(), "numbered settlements"),
        );
        batch.put(
            signer_key,
            serialize_to_vec(&signer_state, "WatchtowerSignerState"),
        );

        let mut counts = self.watchtower_quota_counts.lock();
        if let Some(quotas) = quotas {
            self.ensure_watchtower_quota_counts_initialized(&mut counts);
            Self::check_watch_channel_quota_counts(&counts, &node_id, 0, 0, quotas)?;
        }
        batch.commit();
        counts.inc_channel(&node_id);
        Ok(true)
    }

    fn insert_watch_preimage_inner(
        &self,
        node_id: NodeId,
        payment_hash: Hash256,
        preimage: Hash256,
        quotas: Option<&crate::lsp_config::WatchtowerQuotas>,
    ) -> Result<(), String> {
        let lock = self.watchtower_write_lock(&node_id);
        let _guard = lock.lock();
        let already_exists = self
            .get(Self::watchtower_preimage_key(&node_id, &payment_hash))
            .is_some();
        if quotas.is_some() && already_exists {
            return Ok(());
        }
        let mut batch = self.batch();
        let kv = KeyValue::WatchtowerPreimage(payment_hash, node_id.clone(), preimage);
        batch.put(kv.key(), kv.value());
        let kv = KeyValue::WatchtowerNodePaymentHash(node_id.clone(), payment_hash);
        batch.put(kv.key(), kv.value());

        let mut counts = self.watchtower_quota_counts.lock();
        if let Some(quotas) = quotas {
            self.ensure_watchtower_quota_counts_initialized(&mut counts);
            let node_count = counts
                .preimages_per_node
                .get(&node_id)
                .copied()
                .unwrap_or(0);
            if node_count >= quotas.max_preimages_per_node {
                return Err(format!(
                    "watchtower preimage quota exceeded for node (max {})",
                    quotas.max_preimages_per_node
                ));
            }
            if counts.preimages_total >= quotas.max_preimages_total {
                return Err(format!(
                    "global watchtower preimage quota exceeded (max {})",
                    quotas.max_preimages_total
                ));
            }
        }
        batch.commit();
        if !already_exists {
            counts.inc_preimage(&node_id);
        }
        Ok(())
    }
}

#[cfg(feature = "watchtower")]
impl WatchtowerStore for Store {
    fn get_watch_channels_for_node(&self, node_id: &NodeId) -> Vec<ChannelData> {
        self.watch_channels_for_node(node_id)
    }

    fn get_watch_channels_with_nodes(&self) -> Vec<(NodeId, ChannelData)> {
        let prefix = vec![WATCHTOWER_CHANNEL_PREFIX];
        self.collect_by_prefix(&prefix)
            .into_iter()
            .filter_map(|kv| {
                let (node_id, _) = Self::parse_watchtower_channel_key(&kv.key)?;
                let channel_data = deserialize_from(kv.value.as_ref(), "ChannelData");
                Some((node_id, channel_data))
            })
            .collect()
    }

    fn insert_watch_channel(
        &self,
        node_id: NodeId,
        channel_id: Hash256,
        funding_udt_type_script: Option<Script>,
        keys: WatchChannelKeys,
        settlement_data: SettlementData,
        channel_features: ChannelFeatures,
    ) -> bool {
        match self.insert_watch_channel_inner(
            node_id,
            channel_id,
            funding_udt_type_script,
            keys,
            settlement_data,
            channel_features,
            None,
        ) {
            Ok(created) => created,
            Err(error) => {
                tracing::error!(%channel_id, %error, "invalid watch channel signing keys");
                false
            }
        }
    }

    fn insert_watch_channel_checked(
        &self,
        node_id: NodeId,
        channel_id: Hash256,
        funding_udt_type_script: Option<Script>,
        keys: WatchChannelKeys,
        settlement_data: SettlementData,
        channel_features: ChannelFeatures,
        quotas: &crate::lsp_config::WatchtowerQuotas,
    ) -> Result<bool, String> {
        self.insert_watch_channel_inner(
            node_id,
            channel_id,
            funding_udt_type_script,
            keys,
            settlement_data,
            channel_features,
            Some(quotas),
        )
    }

    fn check_watch_channel_quota_with_pending(
        &self,
        node_id: &NodeId,
        pending_node: usize,
        pending_total: usize,
        quotas: &crate::lsp_config::WatchtowerQuotas,
    ) -> Result<(), String> {
        let mut counts = self.watchtower_quota_counts.lock();
        self.ensure_watchtower_quota_counts_initialized(&mut counts);
        Self::check_watch_channel_quota_counts(
            &counts,
            node_id,
            pending_node,
            pending_total,
            quotas,
        )
    }

    fn remove_watch_channel(&self, node_id: NodeId, channel_id: Hash256) -> bool {
        // Only allow removing watchtower monitoring for closed channels.
        // Prevents accidental or malicious disabling of active channel protection.
        // Skipped in test builds to allow e2e tests to simulate stopping the watchtower.
        #[cfg(not(test))]
        if let Some(state) = self.get_channel_actor_state(&channel_id) {
            if !state.is_closed() {
                warn!(
                    "Refusing to remove watchtower for live channel {} (state: {:?})",
                    channel_id, state.state
                );
                return false;
            }
        }
        let key = [
            &[WATCHTOWER_CHANNEL_PREFIX],
            node_id.as_ref(),
            channel_id.as_ref(),
        ]
        .concat();
        let lock = self.watchtower_write_lock(&node_id);
        let _guard = lock.lock();
        let superseded = self.get_superseded_remote_settlements(&node_id, &channel_id);
        let existing = self.get(key.clone());
        let existed = existing.is_some();
        let payment_hashes = existing
            .map(|v| deserialize_from::<ChannelData>(v.as_ref(), "ChannelData"))
            .map(|channel_data| Self::watch_channel_payment_hashes(&channel_data, &superseded))
            .unwrap_or_default();
        let signer_key = [
            &[WATCHTOWER_SIGNER_PREFIX],
            node_id.as_ref(),
            channel_id.as_ref(),
        ]
        .concat();
        let mut retry_after_ms = None;
        if let Some(raw_signer) = self.get(signer_key.clone()) {
            let signer_state: WatchtowerSignerState =
                deserialize_from(raw_signer.as_ref(), "WatchtowerSignerState");
            if let WatchtowerSignerState::External(ext) = signer_state {
                // Preserve any active per-node backoff floor across channel deletion.
                if ext.retry_after_ms > 0 {
                    retry_after_ms = Some(ext.retry_after_ms);
                }
            }
        }
        let mut batch = self.batch();
        batch.delete(key);
        batch.delete(signer_key);
        batch.delete(settlement_key(
            WATCHTOWER_NUMBERED_SETTLEMENT_PREFIX,
            &node_id,
            &channel_id,
        ));
        batch.delete(
            [
                &[WATCHTOWER_SUPERSEDED_SETTLEMENT_PREFIX],
                node_id.as_ref(),
                channel_id.as_ref(),
            ]
            .concat(),
        );
        {
            let mut counts = self.watchtower_quota_counts.lock();
            batch.commit();
            if existed {
                counts.dec_channel(&node_id);
            }
            if let Some(ms) = retry_after_ms {
                counts.record_retry_after(&node_id, ms);
            }
        }
        self.cleanup_unused_watch_preimages_locked(
            &node_id,
            WatchtowerPreimageCleanupTarget::ExactSet(&payment_hashes),
            || {},
        );
        true
    }

    fn update_revocation(
        &self,
        node_id: NodeId,
        channel_id: Hash256,
        revocation_data: RevocationData,
        remote_settlement_data: SettlementData,
    ) {
        let lock = self.watchtower_write_lock(&node_id);
        let _guard = lock.lock();
        let key = [
            &[WATCHTOWER_CHANNEL_PREFIX],
            node_id.as_ref(),
            channel_id.as_ref(),
        ]
        .concat();
        if let Some(mut channel_data) = self
            .get(key)
            .map(|v| deserialize_from::<ChannelData>(v.as_ref(), "ChannelData"))
        {
            if let Err(error) = remote_settlement_data
                .validate_signing_keys(channel_data.local_settlement_key.is_none())
            {
                tracing::error!(%channel_id, %error, "invalid remote settlement signing keys");
                return;
            }
            // Recovery replays exact durable snapshots. An older queued delivery
            // must not replace a newer revocation (or its settlement snapshot).
            if channel_data
                .revocation_data
                .as_ref()
                .is_some_and(|old| old.commitment_number >= revocation_data.commitment_number)
            {
                return;
            }
            let key = settlement_key(WATCHTOWER_NUMBERED_SETTLEMENT_PREFIX, &node_id, &channel_id);
            let mut batch = self.batch();
            let mut snapshots =
                self.numbered_settlements(&key, &node_id, &channel_data, &mut batch);
            snapshots.retain(|n, _| *n > revocation_data.commitment_number);
            batch.put(key, serialize_to_vec(&snapshots, "numbered settlements"));
            channel_data.remote_settlement_data = remote_settlement_data;
            channel_data.revocation_data = Some(revocation_data);
            let kv = KeyValue::WatchtowerChannel(node_id, channel_id, channel_data);
            batch.put(kv.key(), kv.value());
            batch.commit();
        } else {
            tracing::warn!(
                node_id = %node_id,
                channel_id = %channel_id,
                "update_revocation ignored: watch channel row does not exist"
            );
        }
    }

    fn update_pending_remote_settlement(
        &self,
        node_id: NodeId,
        channel_id: Hash256,
        number: u64,
        settlement: SettlementData,
    ) -> Result<(), String> {
        let lock = self.watchtower_write_lock(&node_id);
        let _guard = lock.lock();
        let mut channel = self
            .get_watch_channel(&node_id, &channel_id)
            .ok_or_else(|| "watch channel not found".to_string())?;
        settlement.validate_signing_keys(channel.local_settlement_key.is_none())?;
        if channel
            .revocation_data
            .as_ref()
            .is_some_and(|r| number <= r.commitment_number)
        {
            return Ok(());
        }
        let key = settlement_key(WATCHTOWER_NUMBERED_SETTLEMENT_PREFIX, &node_id, &channel_id);
        let mut batch = self.batch();
        let mut snapshots = self.numbered_settlements(&key, &node_id, &channel, &mut batch);
        let latest = snapshots.last_key_value().is_none_or(|(n, _)| number >= *n);
        let round = snapshots.entry(number).or_default();
        if round.last() == Some(&settlement) {
            return Ok(());
        }
        if let Some(index) = round.iter().position(|s| s == &settlement) {
            round.remove(index);
        } else if round.len() >= fiber_types::MAX_SETTLEMENT_VARIANTS {
            return Err("watch channel settlement budget exhausted".to_string());
        }
        round.push(settlement.clone());
        // A missed revocation must not prevent retention of a newer signed round.
        if snapshots.len() > 2 {
            snapshots.pop_first();
        }
        if latest {
            channel.pending_remote_settlement_data = settlement;
            let kv = KeyValue::WatchtowerChannel(node_id, channel_id, channel);
            batch.put(kv.key(), kv.value());
        }
        batch.put(key, serialize_to_vec(&snapshots, "numbered settlements"));
        batch.commit();
        Ok(())
    }

    fn get_superseded_remote_settlements(
        &self,
        node_id: &NodeId,
        channel_id: &Hash256,
    ) -> Vec<SettlementData> {
        superseded_settlements(self, node_id, channel_id)
    }

    fn update_local_settlement(
        &self,
        node_id: NodeId,
        channel_id: Hash256,
        local_settlement_data: SettlementData,
    ) {
        let lock = self.watchtower_write_lock(&node_id);
        let _guard = lock.lock();
        let key = [
            &[WATCHTOWER_CHANNEL_PREFIX],
            node_id.as_ref(),
            channel_id.as_ref(),
        ]
        .concat();
        if let Some(mut channel_data) = self
            .get(key)
            .map(|v| deserialize_from::<ChannelData>(v.as_ref(), "ChannelData"))
        {
            if let Err(error) = local_settlement_data
                .validate_signing_keys(channel_data.local_settlement_key.is_none())
            {
                tracing::error!(%channel_id, %error, "invalid local settlement signing keys");
                return;
            }
            channel_data.local_settlement_data = local_settlement_data;
            let mut batch = self.batch();
            let kv = KeyValue::WatchtowerChannel(node_id, channel_id, channel_data);
            batch.put(kv.key(), kv.value());
            batch.commit();
        }
    }

    fn insert_watch_preimage(&self, node_id: NodeId, payment_hash: Hash256, preimage: Hash256) {
        let _ = self.insert_watch_preimage_inner(node_id, payment_hash, preimage, None);
    }

    fn insert_watch_preimage_checked(
        &self,
        node_id: NodeId,
        payment_hash: Hash256,
        preimage: Hash256,
        quotas: &crate::lsp_config::WatchtowerQuotas,
    ) -> Result<(), String> {
        self.insert_watch_preimage_inner(node_id, payment_hash, preimage, Some(quotas))
    }

    fn remove_watch_preimage(&self, node_id: NodeId, payment_hash: Hash256) {
        self.cleanup_unused_watch_preimages(
            Some(&node_id),
            WatchtowerPreimageCleanupTarget::Exact(&payment_hash),
        );
    }

    fn get_watch_preimage(&self, node_id: &NodeId, payment_hash: &Hash256) -> Option<Hash256> {
        self.get(Self::watchtower_preimage_key(node_id, payment_hash))
            .map(|v| deserialize_from(v.as_ref(), "Preimage"))
    }

    fn get_watch_channel(&self, node_id: &NodeId, channel_id: &Hash256) -> Option<ChannelData> {
        let key = [
            &[WATCHTOWER_CHANNEL_PREFIX],
            node_id.as_ref(),
            channel_id.as_ref(),
        ]
        .concat();
        self.get(key)
            .map(|v| deserialize_from(v.as_ref(), "ChannelData"))
    }

    fn get_watchtower_signer(
        &self,
        node_id: &NodeId,
        channel_id: &Hash256,
    ) -> WatchtowerSignerState {
        let key = [
            &[WATCHTOWER_SIGNER_PREFIX],
            node_id.as_ref(),
            channel_id.as_ref(),
        ]
        .concat();
        self.get(key)
            .map(|v| deserialize_from(v.as_ref(), "WatchtowerSignerState"))
            .unwrap_or(WatchtowerSignerState::Internal)
    }

    fn watchtower_external_signing_stats(&self, node_id: &NodeId) -> (usize, usize, u64) {
        let node_prefix = [&[WATCHTOWER_SIGNER_PREFIX], node_id.as_ref()].concat();
        let mut node_active = 0usize;
        let mut global_active = 0usize;
        let mut node_retry_after_ms = 0u64;
        for (raw_key, raw_val) in self.prefix_iterator(vec![WATCHTOWER_SIGNER_PREFIX]) {
            if raw_key.len() <= 32 || raw_key.first() != Some(&WATCHTOWER_SIGNER_PREFIX) {
                continue;
            }
            let state: WatchtowerSignerState =
                deserialize_from(raw_val.as_ref(), "WatchtowerSignerState");
            if let WatchtowerSignerState::External(ext) = state {
                let active = ext.pending_requests.len() + ext.signed_signatures.len();
                global_active = global_active.saturating_add(active);
                if raw_key.len() == node_prefix.len() + 32 && raw_key.starts_with(&node_prefix) {
                    node_active = node_active.saturating_add(active);
                    node_retry_after_ms = node_retry_after_ms.max(ext.retry_after_ms);
                }
            }
        }
        let retained_retry_after_ms = self.watchtower_quota_counts.lock().retry_after(node_id);
        node_retry_after_ms = node_retry_after_ms.max(retained_retry_after_ms);
        (node_active, global_active, node_retry_after_ms)
    }

    fn put_watchtower_signer(
        &self,
        node_id: &NodeId,
        channel_id: &Hash256,
        state: WatchtowerSignerState,
    ) {
        let lock = self.watchtower_write_lock(node_id);
        let _guard = lock.lock();
        let key = [
            &[WATCHTOWER_SIGNER_PREFIX],
            node_id.as_ref(),
            channel_id.as_ref(),
        ]
        .concat();
        let mut batch = self.batch();
        batch.put(key, serialize_to_vec(&state, "WatchtowerSignerState"));
        batch.commit();
    }

    fn update_watchtower_signer<R, E>(
        &self,
        node_id: &NodeId,
        channel_id: &Hash256,
        update: impl FnOnce(&mut WatchtowerSignerState) -> Result<R, E>,
    ) -> Result<R, E> {
        let lock = self.watchtower_write_lock(node_id);
        let _guard = lock.lock();
        let mut state = self.get_watchtower_signer(node_id, channel_id);
        let original = state.clone();
        let result = update(&mut state)?;
        if state != original {
            // Write directly: put_watchtower_signer would acquire this lock again.
            let key = [
                &[WATCHTOWER_SIGNER_PREFIX],
                node_id.as_ref(),
                channel_id.as_ref(),
            ]
            .concat();
            let mut batch = self.batch();
            batch.put(key, serialize_to_vec(&state, "WatchtowerSignerState"));
            batch.commit();
        }
        Ok(result)
    }

    fn insert_onchain_tlc_settlement(
        &self,
        node_id: &NodeId,
        channel_id: &Hash256,
        tlc_id: TLCId,
        settlement: OnChainTlcSettlement,
    ) {
        let _guard = self.onchain_tlc_settlement_write_lock.lock();
        let key = Self::tlc_on_chain_settled_key(node_id, channel_id, tlc_id);
        if settlement.preimage.is_none() {
            if let Some(existing) = self.get(&key) {
                let existing: OnChainTlcSettlement =
                    deserialize_from(existing.as_ref(), "OnChainTlcSettlement");
                if existing.preimage.is_some() {
                    return;
                }
            }
        }

        let mut batch = self.batch();
        batch.put(key, serialize_to_vec(&settlement, "OnChainTlcSettlement"));
        batch.commit();
        drop(_guard);
        if settlement.preimage.is_none() {
            // A timeout cannot prune another node's pre-registered preimage for this hash.
            self.cleanup_unused_watch_preimages(
                Some(node_id),
                WatchtowerPreimageCleanupTarget::Exact(&settlement.payment_hash),
            );
        }
    }

    fn get_onchain_tlc_settlement(
        &self,
        node_id: &NodeId,
        channel_id: &Hash256,
        tlc_id: TLCId,
        _payment_hash: &Hash256,
    ) -> Option<OnChainTlcSettlement> {
        self.get(Store::tlc_on_chain_settled_key(node_id, channel_id, tlc_id))
            .map(|value| deserialize_from(value.as_ref(), "OnChainTlcSettlement"))
    }
}

impl GossipMessageStore for Store {
    fn get_broadcast_messages(
        &self,
        after_cursor: &Cursor,
        limit: usize,
    ) -> Vec<crate::fiber::types::BroadcastMessageWithTimestamp> {
        let cursor = after_cursor.to_bytes();
        let prefix = [BROADCAST_MESSAGE_PREFIX];
        let start = [&prefix, cursor.as_slice()].concat();
        let mut options = PrefixIterOptions::new()
            .start_key(&start)
            .start_key_exclusive();
        if limit > 0 {
            options = options.limit(limit);
        }
        self.collect_by_prefix_with(&prefix, options)
            .into_iter()
            .map(|kv| {
                debug_assert_eq!(kv.key.len(), 1 + CURSOR_SIZE);
                let mut timestamp_bytes = [0u8; 8];
                timestamp_bytes.copy_from_slice(&kv.key[1..9]);
                let timestamp = u64::from_be_bytes(timestamp_bytes);
                let message: BroadcastMessage =
                    deserialize_from(kv.value.as_ref(), "BroadcastMessage");
                (message, timestamp).into()
            })
            .collect::<Vec<_>>()
    }

    fn get_broadcast_messages_reverse(
        &self,
        before_cursor: Option<&Cursor>,
        limit: usize,
    ) -> Vec<crate::fiber::types::BroadcastMessageWithTimestamp> {
        let prefix = [BROADCAST_MESSAGE_PREFIX];
        let mut options = PrefixIterOptions::new().reverse().limit(limit);

        let start_cloned = before_cursor.map(|cursor| {
            let cursor_bytes = cursor.to_bytes();
            [&prefix, cursor_bytes.as_slice()].concat()
        });

        if let Some(start) = start_cloned.as_ref() {
            options = options.start_key(start).start_key_exclusive();
        }

        self.collect_by_prefix_with(&prefix, options)
            .into_iter()
            .map(|kv| {
                debug_assert_eq!(kv.key.len(), 1 + CURSOR_SIZE);
                let mut timestamp_bytes = [0u8; 8];
                timestamp_bytes.copy_from_slice(&kv.key[1..9]);
                let timestamp = u64::from_be_bytes(timestamp_bytes);
                let message: BroadcastMessage =
                    deserialize_from(kv.value.as_ref(), "BroadcastMessage");
                (message, timestamp).into()
            })
            .collect::<Vec<_>>()
    }

    fn get_broadcast_message_with_cursor(
        &self,
        cursor: &Cursor,
    ) -> Option<crate::fiber::types::BroadcastMessageWithTimestamp> {
        let key = [&[BROADCAST_MESSAGE_PREFIX], cursor.to_bytes().as_slice()].concat();
        self.get(key).map(|v| {
            let message: BroadcastMessage = deserialize_from(v.as_ref(), "BroadcastMessage");
            (message, cursor.timestamp).into()
        })
    }

    fn get_latest_broadcast_message_cursor(&self) -> Option<Cursor> {
        let prefix = vec![BROADCAST_MESSAGE_PREFIX];
        self.collect_by_prefix_with(&prefix, PrefixIterOptions::new().reverse().limit(1))
            .into_iter()
            .next()
            .map(|kv| {
                let last_key = kv.key.to_vec();
                Cursor::from_bytes(&last_key[1..]).expect("deserialize Cursor should be OK")
            })
    }

    fn get_latest_channel_announcement_timestamp(&self, outpoint: &OutPoint) -> Option<u64> {
        let key = get_channel_timestamps_key(outpoint);
        self.get(
            [
                [BROADCAST_MESSAGE_TIMESTAMP_PREFIX].as_slice(),
                key.as_slice(),
            ]
            .concat(),
        )
        .and_then(|v| {
            let v: [u8; 24] = v.try_into().expect("Invalid timestamp value length");
            let timestamp = u64::from_be_bytes(
                v[..8]
                    .try_into()
                    .expect("timestamp length valid, shown above"),
            );
            // The default timestamp value is 0.
            (timestamp != 0).then_some(timestamp)
        })
    }

    fn get_latest_channel_update_timestamp(
        &self,
        outpoint: &OutPoint,
        is_node1: bool,
    ) -> Option<u64> {
        let key = get_channel_timestamps_key(outpoint);
        self.get(
            [
                [BROADCAST_MESSAGE_TIMESTAMP_PREFIX].as_slice(),
                key.as_slice(),
            ]
            .concat(),
        )
        .map(|v| {
            let v: [u8; 24] = v.try_into().expect("Invalid timestamp value length");
            let start_index = if is_node1 { 8 } else { 16 };
            u64::from_be_bytes(
                v[start_index..start_index + 8]
                    .try_into()
                    .expect("timestamp length valid, shown above"),
            )
        })
    }

    fn get_latest_node_announcement_timestamp(
        &self,
        pk: &crate::fiber::types::Pubkey,
    ) -> Option<u64> {
        self.get(
            [
                [BROADCAST_MESSAGE_TIMESTAMP_PREFIX].as_slice(),
                BroadcastMessageID::NodeAnnouncement(*pk)
                    .to_bytes()
                    .as_slice(),
            ]
            .concat(),
        )
        .map(|v| u64::from_be_bytes(v.try_into().expect("Invalid timestamp value length")))
    }

    fn delete_broadcast_message(&self, cursor: &Cursor) {
        let key = [&[BROADCAST_MESSAGE_PREFIX], cursor.to_bytes().as_slice()].concat();
        let mut batch = self.batch();
        batch.delete(key);
        batch.commit();
    }

    fn save_channel_announcement(
        &self,
        timestamp: u64,
        channel_announcement: crate::fiber::types::ChannelAnnouncement,
    ) {
        if let Some(_old_timestamp) =
            self.get_latest_channel_announcement_timestamp(&channel_announcement.channel_outpoint)
        {
            // Channel announcement is immutable. If we have already saved one channel announcement,
            // we can early return now.
            return;
        }

        let mut batch = self.batch();

        update_channel_timestamp(
            self,
            &mut batch,
            &channel_announcement.channel_outpoint,
            timestamp,
            ChannelTimestamp::ChannelAnnouncement(),
        );

        let kv = KeyValue::BroadcastMessage(
            Cursor::new(
                timestamp,
                BroadcastMessageID::ChannelAnnouncement(
                    channel_announcement.channel_outpoint.clone(),
                ),
            ),
            BroadcastMessage::ChannelAnnouncement(channel_announcement),
        );
        batch.put(kv.key(), kv.value());

        batch.commit();
    }

    fn save_channel_update(&self, channel_update: crate::fiber::types::ChannelUpdate) {
        let mut batch = self.batch();
        let message_id = BroadcastMessageID::ChannelUpdate(channel_update.channel_outpoint.clone());

        // Remove old channel update if exists
        if let Some(old_timestamp) = self.get_latest_channel_update_timestamp(
            &channel_update.channel_outpoint,
            channel_update.is_update_of_node_1(),
        ) {
            if channel_update.timestamp <= old_timestamp {
                // This is an outdated channel update, early return
                return;
            }
            // Delete old channel update
            batch.delete(
                [
                    &[BROADCAST_MESSAGE_PREFIX],
                    Cursor::new(old_timestamp, message_id.clone())
                        .to_bytes()
                        .as_slice(),
                ]
                .concat(),
            );
        }

        update_channel_timestamp(
            self,
            &mut batch,
            &channel_update.channel_outpoint,
            channel_update.timestamp,
            if channel_update.is_update_of_node_1() {
                ChannelTimestamp::ChannelUpdateOfNode1()
            } else {
                ChannelTimestamp::ChannelUpdateOfNode2()
            },
        );

        // Save the channel update
        let kv = KeyValue::BroadcastMessage(
            Cursor::new(channel_update.timestamp, message_id),
            BroadcastMessage::ChannelUpdate(channel_update),
        );
        batch.put(kv.key(), kv.value());
        batch.commit();
    }

    fn save_node_announcement(&self, node_announcement: crate::fiber::types::NodeAnnouncement) {
        debug_assert!(
            node_announcement.verify(),
            "Node announcement must be verified: {:?}",
            node_announcement
        );
        let mut batch = self.batch();
        let message_id = BroadcastMessageID::NodeAnnouncement(node_announcement.node_id);

        if let Some(old_timestamp) =
            self.get_latest_node_announcement_timestamp(&node_announcement.node_id)
        {
            if node_announcement.timestamp <= old_timestamp {
                // This is an outdated node announcement. Early return.
                return;
            }

            // Delete old node announcement
            batch.delete(
                [
                    &[BROADCAST_MESSAGE_PREFIX],
                    Cursor::new(old_timestamp, message_id.clone())
                        .to_bytes()
                        .as_slice(),
                ]
                .concat(),
            );
        }
        let kv = KeyValue::BroadcastMessageTimestamp(
            BroadcastMessageID::NodeAnnouncement(node_announcement.node_id),
            node_announcement.timestamp,
        );
        batch.put(kv.key(), kv.value());

        let kv = KeyValue::BroadcastMessage(
            Cursor::new(node_announcement.timestamp, message_id.clone()),
            BroadcastMessage::NodeAnnouncement(node_announcement.clone()),
        );
        batch.put(kv.key(), kv.value());
        batch.commit();
    }

    fn get_channel_timestamps_iter(&self) -> impl IntoIterator<Item = (OutPoint, [u64; 3])> {
        // 0 is used to get timestamps for channels instead of node announcements.
        const PREFIX: [u8; 2] = [BROADCAST_MESSAGE_TIMESTAMP_PREFIX, 0];
        self.collect_by_prefix(&PREFIX).into_iter().map(|kv| {
            let outpoint =
                OutPoint::from_slice(&kv.key[2..]).expect("deserialize OutPoint should be OK");
            assert_eq!(kv.value.len(), 24);
            let timestamps = [
                u64::from_be_bytes(kv.value[0..8].try_into().unwrap()),
                u64::from_be_bytes(kv.value[8..16].try_into().unwrap()),
                u64::from_be_bytes(kv.value[16..24].try_into().unwrap()),
            ];
            (outpoint, timestamps)
        })
    }

    fn delete_channel_timestamps(&self, outpoint: &OutPoint) {
        let key = get_channel_timestamps_key(outpoint);
        let mut batch = self.batch();
        batch.delete([&[BROADCAST_MESSAGE_TIMESTAMP_PREFIX], key.as_slice()].concat());
        batch.commit();
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl CchOrderStore for Store {
    fn get_cch_order(&self, payment_hash: &Hash256) -> Result<CchOrder, CchStoreError> {
        let key = [&[CCH_ORDER_PREFIX], payment_hash.as_ref()].concat();
        self.get(key)
            .map(|v| deserialize_from(&v, "CchOrder"))
            .ok_or(CchStoreError::NotFound(*payment_hash))
    }

    fn insert_cch_order(&self, order: CchOrder) -> Result<(), CchStoreError> {
        let key = [&[CCH_ORDER_PREFIX], order.payment_hash.as_ref()].concat();
        if self.get(&key).is_some() {
            return Err(CchStoreError::Duplicated(order.payment_hash));
        }
        let mut batch = self.batch();
        let kv = KeyValue::CchOrder(order.payment_hash, order);
        batch.put(kv.key(), kv.value());
        batch.commit();
        Ok(())
    }

    fn update_cch_order(&self, order: CchOrder) {
        let mut batch = self.batch();
        let kv = KeyValue::CchOrder(order.payment_hash, order);
        batch.put(kv.key(), kv.value());
        batch.commit();
    }

    fn get_cch_order_keys_iter(&self) -> impl IntoIterator<Item = Hash256> {
        const PREFIX_LEN: usize = 1;
        const PREFIX: [u8; PREFIX_LEN] = [CCH_ORDER_PREFIX];
        self.collect_by_prefix(&PREFIX).into_iter().map(|kv| {
            Hash256::try_from(&kv.key[PREFIX_LEN..]).expect("CchOrder key must be Hash256")
        })
    }

    fn delete_cch_order(&self, payment_hash: &Hash256) {
        let key = [&[CCH_ORDER_PREFIX], payment_hash.as_ref()].concat();
        let mut batch = self.batch();
        batch.delete(key);
        batch.commit();
    }

    fn get_receive_btc_order_creation(
        &self,
        payment_hash: &Hash256,
    ) -> Result<CchReceiveBtcOrderCreation, CchStoreError> {
        let key = [
            &[CCH_RECEIVE_BTC_ORDER_CREATION_PREFIX],
            payment_hash.as_ref(),
        ]
        .concat();
        self.get(key)
            .map(|value| deserialize_from(&value, "CchReceiveBtcOrderCreation"))
            .ok_or(CchStoreError::NotFound(*payment_hash))
    }

    fn insert_receive_btc_order_creation(
        &self,
        creation: CchReceiveBtcOrderCreation,
    ) -> Result<(), CchStoreError> {
        let key = [
            &[CCH_RECEIVE_BTC_ORDER_CREATION_PREFIX],
            creation.payment_hash.as_ref(),
        ]
        .concat();
        if self.get(&key).is_some() {
            return Err(CchStoreError::Duplicated(creation.payment_hash));
        }
        let mut batch = self.batch();
        let kv = KeyValue::CchReceiveBtcOrderCreation(creation.payment_hash, creation);
        batch.put(kv.key(), kv.value());
        batch.commit();
        Ok(())
    }

    fn get_receive_btc_order_creation_keys_iter(&self) -> impl IntoIterator<Item = Hash256> {
        const PREFIX_LEN: usize = 1;
        const PREFIX: [u8; PREFIX_LEN] = [CCH_RECEIVE_BTC_ORDER_CREATION_PREFIX];
        self.collect_by_prefix(&PREFIX).into_iter().map(|kv| {
            Hash256::try_from(&kv.key[PREFIX_LEN..])
                .expect("CchReceiveBtcOrderCreation key must be Hash256")
        })
    }

    fn complete_receive_btc_order_creation(&self, order: CchOrder) -> Result<(), CchStoreError> {
        let order_key = [&[CCH_ORDER_PREFIX], order.payment_hash.as_ref()].concat();
        if self.get(&order_key).is_some() {
            return Err(CchStoreError::Duplicated(order.payment_hash));
        }

        let creation_key = [
            &[CCH_RECEIVE_BTC_ORDER_CREATION_PREFIX],
            order.payment_hash.as_ref(),
        ]
        .concat();
        let mut batch = self.batch();
        let kv = KeyValue::CchOrder(order.payment_hash, order);
        batch.put(kv.key(), kv.value());
        batch.delete(creation_key);
        batch.commit();
        Ok(())
    }

    fn delete_receive_btc_order_creation(&self, payment_hash: &Hash256) {
        let key = [
            &[CCH_RECEIVE_BTC_ORDER_CREATION_PREFIX],
            payment_hash.as_ref(),
        ]
        .concat();
        let mut batch = self.batch();
        batch.delete(key);
        batch.commit();
    }

    fn get_send_btc_order_creation(
        &self,
        payment_hash: &Hash256,
    ) -> Result<CchSendBtcOrderCreation, CchStoreError> {
        let key = [&[CCH_SEND_BTC_ORDER_CREATION_PREFIX], payment_hash.as_ref()].concat();
        self.get(key)
            .map(|value| deserialize_from(&value, "CchSendBtcOrderCreation"))
            .ok_or(CchStoreError::NotFound(*payment_hash))
    }

    fn insert_send_btc_order_creation(
        &self,
        creation: CchSendBtcOrderCreation,
    ) -> Result<(), CchStoreError> {
        let key = [
            &[CCH_SEND_BTC_ORDER_CREATION_PREFIX],
            creation.payment_hash.as_ref(),
        ]
        .concat();
        if self.get(&key).is_some() {
            return Err(CchStoreError::Duplicated(creation.payment_hash));
        }
        let mut batch = self.batch();
        let kv = KeyValue::CchSendBtcOrderCreation(creation.payment_hash, creation);
        batch.put(kv.key(), kv.value());
        batch.commit();
        Ok(())
    }

    fn get_send_btc_order_creation_keys_iter(&self) -> impl IntoIterator<Item = Hash256> {
        const PREFIX_LEN: usize = 1;
        const PREFIX: [u8; PREFIX_LEN] = [CCH_SEND_BTC_ORDER_CREATION_PREFIX];
        self.collect_by_prefix(&PREFIX).into_iter().map(|kv| {
            Hash256::try_from(&kv.key[PREFIX_LEN..])
                .expect("CchSendBtcOrderCreation key must be Hash256")
        })
    }

    fn complete_send_btc_order_creation(&self, order: CchOrder) -> Result<(), CchStoreError> {
        let order_key = [&[CCH_ORDER_PREFIX], order.payment_hash.as_ref()].concat();
        if self.get(&order_key).is_some() {
            return Err(CchStoreError::Duplicated(order.payment_hash));
        }

        let creation_key = [
            &[CCH_SEND_BTC_ORDER_CREATION_PREFIX],
            order.payment_hash.as_ref(),
        ]
        .concat();
        let mut batch = self.batch();
        let kv = KeyValue::CchOrder(order.payment_hash, order);
        batch.put(kv.key(), kv.value());
        batch.delete(creation_key);
        batch.commit();
        Ok(())
    }

    fn delete_send_btc_order_creation(&self, payment_hash: &Hash256) {
        let key = [&[CCH_SEND_BTC_ORDER_CREATION_PREFIX], payment_hash.as_ref()].concat();
        let mut batch = self.batch();
        batch.delete(key);
        batch.commit();
    }
}

// All timestamps are saved in a 24-byte array, with BroadcastMessageID::ChannelAnnouncement(outpoint) as the key.
// the first 8 bytes in the 24 bytes is the timestamp for channel announcement, the second 8 bytes
// is the timestamp for channel update of node 1 and the last 8 bytes for channel update of node 2.
// TODO: previous implementation accidentally used BroadcastMessageID::ChannelUpdate as the key
// for the channel updates timestamps. I have fixed it here by using the same key as the channel
// announcement. This is a breaking change, we need migration for this.
pub(crate) fn get_channel_timestamps_key(outpoint: &OutPoint) -> Vec<u8> {
    BroadcastMessageID::ChannelAnnouncement(outpoint.clone())
        .to_bytes()
        .to_vec()
}

fn update_channel_timestamp(
    store: &Store,
    batch: &mut <Store as StorageBackend>::Batch,
    outpoint: &OutPoint,
    timestamp: u64,
    channel_timestamp: ChannelTimestamp,
) {
    let offset = match channel_timestamp {
        ChannelTimestamp::ChannelAnnouncement() => 0,
        ChannelTimestamp::ChannelUpdateOfNode1() => 8,
        ChannelTimestamp::ChannelUpdateOfNode2() => 16,
    };
    let message_id = get_channel_timestamps_key(outpoint);

    let timestamp_key = [&[BROADCAST_MESSAGE_TIMESTAMP_PREFIX], message_id.as_slice()].concat();
    let mut timestamps = store
        .get(&timestamp_key)
        .map(|v: Vec<u8>| v.try_into().expect("Invalid timestamp value length"))
        .unwrap_or([0u8; 24]);
    timestamps[offset..offset + 8].copy_from_slice(&timestamp.to_be_bytes());
    batch.put(timestamp_key, timestamps);
}

#[cfg(all(test, feature = "watchtower", not(target_arch = "wasm32")))]
#[cfg(test)]
mod tests;

#[cfg(test)]
mod test_helpers;
