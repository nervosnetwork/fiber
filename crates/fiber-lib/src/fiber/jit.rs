use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr};

use ckb_types::packed::Script;
use ckb_types::prelude::Entity;

use fiber_types::{
    Hash256, PersistedJit, PersistedJitAssetRegistration, PersistedJitCarveOut,
    PersistedJitOfflineHold, PersistedJitOpen, PersistedJitPeerRegistrations, PersistedJitQueue,
    PersistedJitReservation, PersistedJitSponsoredOpen, Pubkey,
};

use super::config::{JitChannelConfig, DEFAULT_JIT_MAX_INFLIGHT_OPENS_PER_IP};
use super::types::{
    JitChannelRegister, OpenChannelV2, JIT_REGISTER_FLAG_RECEIVER_PAYS_OPEN_FEE,
    JIT_REGISTER_FLAG_SELF_FUNDED_RESERVE,
};

/// Upper bound for one CKB block when budgeting JIT funding confirmation.
const ASSUMED_BLOCK_INTERVAL_MS: u64 = 30_000;
/// Time to negotiate, build, and broadcast a JIT funding transaction before confirmations start.
const FUNDING_SETUP_SLACK_MS: u64 = 3 * 60 * 1000;
/// Time after the funding transaction is confirmed for the payment to be forwarded and settled.
pub(crate) const POST_READY_SLACK_MS: u64 = 2 * 60 * 1000;
/// Safety margin retained between offline hold expiry and downstream TLC expiry budget.
pub(crate) const JIT_OFFLINE_HOLD_SAFETY_MARGIN_MS: u64 = 30_000;
/// Maximum persisted JIT peer registration records retained in memory/store.
pub(crate) const MAX_PERSISTED_JIT_REGISTRATIONS: usize = 4_096;
/// Maximum persisted JIT registrations retained per non-unknown IP bucket.
pub(crate) const MAX_PERSISTED_JIT_REGISTRATIONS_PER_IP: usize = 32;
/// Maximum persisted JIT registrations shared by peers without a known IP.
pub(crate) const MAX_PERSISTED_JIT_REGISTRATIONS_UNKNOWN_IP: usize = 8;
/// Maximum offline-held trampoline payments waiting on one peer.
pub(crate) const MAX_JIT_OFFLINE_HOLDS_PER_PEER: usize = 8;
/// Maximum offline-held trampoline payments attributed to one upstream peer.
pub(crate) const MAX_JIT_OFFLINE_HOLDS_PER_UPSTREAM: usize = 32;
/// Maximum offline-held trampoline payments waiting across all peers.
pub(crate) const MAX_JIT_OFFLINE_HOLDS_TOTAL: usize = 256;
/// Maximum number of peers tracked in the JIT open-failure cooldown map.
const MAX_TRACKED_COOLDOWN_PEERS: usize = 4_096;
/// Maximum exponential backoff cooldown after repeated JIT open failures, in milliseconds.
const MAX_JIT_OPEN_FAILURE_COOLDOWN_MS: u64 = 600_000;
/// Maximum pending pre-Init JIT registrations buffered in memory.
pub(crate) const MAX_PENDING_JIT_REGISTERS: usize = 1_024;
/// Maximum queued JIT payments waiting on one peer.
pub(crate) const MAX_JIT_QUEUED_PER_PEER: usize = 16;
/// Maximum queued JIT payments waiting across all peers.
pub(crate) const MAX_JIT_QUEUED_TOTAL: usize = 256;
/// Tight concurrency cap shared by peers without a known IP (e.g., Tor).
const MAX_UNKNOWN_IP_INFLIGHT_OPENS: usize = 2;

/// IP aggregation bucket for JIT concurrency caps, cooldowns, and eviction protection.
///
/// IPv4 addresses are bucketed per `/32`, IPv6 addresses (excluding IPv4-mapped IPv6)
/// are bucketed per `/48`, and peers without an IP (e.g., Tor) share `Unknown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum IpBucket {
    V4(Ipv4Addr),
    V6Prefix([u8; 6]),
    /// Loaded from disk on startup before the peer reconnects with a live IP address.
    /// Isolated from `Unknown` so Tor/unknown-IP peers cannot evict restored real-IP entries.
    Restored,
    Unknown,
}

impl IpBucket {
    pub(crate) fn from_opt(ip: Option<IpAddr>) -> Self {
        match ip {
            Some(IpAddr::V4(v4)) => Self::V4(v4),
            Some(IpAddr::V6(v6)) => {
                if let Some(v4) = v6.to_ipv4_mapped() {
                    Self::V4(v4)
                } else {
                    let octets = v6.octets();
                    Self::V6Prefix([
                        octets[0], octets[1], octets[2], octets[3], octets[4], octets[5],
                    ])
                }
            }
            None => Self::Unknown,
        }
    }

    pub(crate) fn supports_cross_peer_cooldown(self) -> bool {
        !matches!(self, Self::Unknown | Self::Restored)
    }
}

/// CKB funding total, in shannons: payment plus reserved cell capacity, plus the cushion when it fits.
///
/// Do not call this for a UDT payment. A token count must not be added to shannons.
pub(crate) fn jit_channel_funding_amount(
    payment: u128,
    reserved: u128,
    cushion: u128,
    max_funding: u128,
) -> Result<u128, &'static str> {
    let base = payment
        .checked_add(reserved)
        .ok_or("JIT funding amount overflows")?;
    if base > max_funding {
        return Err("JIT funding amount exceeds maximum");
    }
    Ok(base.saturating_add(cushion).min(max_funding))
}

/// Computes `(open_channel_funding_amount, tlc_amount)` for a self-funded-reserve JIT open.
///
/// The receiver's `remote_reserved` CKB capacity and `open_fee` are carved out of `payment`,
/// leaving `tlc_amount = payment - remote_reserved - open_fee` spendable over Fiber while
/// keeping `remote_reserved` as the receiver's own refundable on-chain cell reserve.
/// `open_channel_funding_amount` covers `local_reserved + tlc_amount + cushion`
/// (and `FundingTxBuilder` adds `remote_reserved` via `sponsor_remote_reserve`).
pub(crate) fn jit_self_funded_channel_funding_amount(
    payment: u128,
    local_reserved: u128,
    remote_reserved: u128,
    open_fee: u128,
    cushion: u128,
    max_funding: u128,
) -> Result<(u128, u128), &'static str> {
    let total_carve_out = remote_reserved
        .checked_add(open_fee)
        .ok_or("JIT reserve and open fee overflow")?;
    if payment <= total_carve_out {
        return Err("JIT payment does not exceed receiver channel reserve and open fee");
    }
    let tlc_amount = payment - total_carve_out;
    let max_local_total = max_funding
        .checked_sub(remote_reserved)
        .ok_or("JIT max funding does not cover receiver reserve")?;
    let open_channel_funding_amount =
        jit_channel_funding_amount(tlc_amount, local_reserved, cushion, max_local_total)?;
    Ok((open_channel_funding_amount, tlc_amount))
}

pub(crate) fn channel_confirmation_slack_ms(confirmations: u64) -> u64 {
    FUNDING_SETUP_SLACK_MS
        .saturating_add(confirmations.saturating_mul(ASSUMED_BLOCK_INTERVAL_MS))
        .saturating_add(POST_READY_SLACK_MS)
}

pub(crate) enum JitInboundOpen {
    Accept,
    Abort(&'static str),
    Pass,
}

/// Channel open the liquidity node is funding for one receiver.
///
/// `channel_id` is set once the open has an id. The payment hash is known as
/// soon as the open is claimed.
#[derive(Debug, Clone)]
struct InFlightOpen {
    payment_hash: Hash256,
    channel_id: Option<Hash256>,
    ip_bucket: IpBucket,
}

/// Outbound registration flags sent to the configured LSP for this session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OutboundJitRegister {
    self_funded_reserve: bool,
    receiver_pays_open_fee: bool,
}

/// Per-peer registration record for `JitChannelRegister`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JitRegistration {
    pub funding_udt_type_script: Option<Script>,
    pub max_amount: u128,
    pub open_fee: u128,
    pub min_amount: u128,
    pub self_funded_reserve: bool,
    pub receiver_pays_open_fee: bool,
}

impl From<JitChannelRegister> for JitRegistration {
    fn from(reg: JitChannelRegister) -> Self {
        let self_funded_reserve = reg.self_funded_reserve();
        let receiver_pays_open_fee = reg.receiver_pays_open_fee();
        Self {
            funding_udt_type_script: reg.funding_udt_type_script,
            max_amount: reg.max_amount,
            open_fee: reg.open_fee,
            min_amount: reg.min_amount,
            self_funded_reserve,
            receiver_pays_open_fee,
        }
    }
}

impl From<&JitRegistration> for PersistedJitAssetRegistration {
    fn from(reg: &JitRegistration) -> Self {
        Self {
            funding_udt_type_script: reg.funding_udt_type_script.clone(),
            max_amount: reg.max_amount,
            open_fee: reg.open_fee,
            min_amount: reg.min_amount,
            self_funded_reserve: reg.self_funded_reserve,
            receiver_pays_open_fee: reg.receiver_pays_open_fee,
            expires_at_ms: 0,
        }
    }
}

impl From<PersistedJitAssetRegistration> for JitRegistration {
    fn from(reg: PersistedJitAssetRegistration) -> Self {
        Self {
            funding_udt_type_script: reg.funding_udt_type_script,
            max_amount: reg.max_amount,
            open_fee: reg.open_fee,
            min_amount: reg.min_amount,
            self_funded_reserve: reg.self_funded_reserve,
            receiver_pays_open_fee: reg.receiver_pays_open_fee,
        }
    }
}

#[derive(Debug, Clone)]
struct PersistedJitPeerEntry {
    assets: HashMap<JitAsset, (JitRegistration, u64)>,
    registered_at_ms: u64,
    expires_at_ms: u64,
    ip_bucket: IpBucket,
    has_channel_history: bool,
}

/// Active pre-broadcast JIT reserve-carve-out open tracked on the LSP.
#[derive(Debug, Clone)]
struct PreBroadcastJitOpen {
    payment_hash: Hash256,
    peer: Pubkey,
    ip_bucket: IpBucket,
}

/// Asset key for JIT registrations and terms (`None` = CKB, `Some(script)` = UDT).
pub(crate) type JitAsset = Option<Script>;

/// LSP-acknowledged terms for one asset in the current session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LspAssetTerms {
    pub open_fee: u128,
    pub min_amount: Option<u128>,
    pub self_funded_reserve: bool,
    pub receiver_pays_open_fee: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct JitSession {
    config: JitChannelConfig,
    registrations: HashMap<Pubkey, HashMap<JitAsset, JitRegistration>>,
    registration_ips: HashMap<Pubkey, IpBucket>,
    pending_registers: HashMap<Pubkey, HashMap<JitAsset, JitRegistration>>,
    outbound_registers_sent: HashMap<JitAsset, OutboundJitRegister>,
    registered_lsp: Option<Pubkey>,
    lsp_terms: HashMap<JitAsset, LspAssetTerms>,
    opens: HashMap<Pubkey, InFlightOpen>,
    queued: HashMap<Pubkey, VecDeque<Hash256>>,
    routing_peer: HashMap<Hash256, Pubkey>,
    pending_pumps: VecDeque<Pubkey>,
    draining: bool,
    direct_route_retried: HashSet<Hash256>,
    waiting_existing: HashSet<Hash256>,
    reserved: HashMap<Hash256, (Pubkey, Hash256)>,
    restored_forwards: HashSet<Hash256>,
    sponsored_peers: HashSet<Pubkey>,
    sponsored_channels: HashMap<Hash256, (Pubkey, u64)>,
    sponsored_total_ckb: u64,
    pre_broadcast_by_channel: HashMap<Hash256, PreBroadcastJitOpen>,
    pre_broadcast_reserve_by_payment: HashMap<Hash256, u64>,
    carve_outs: HashMap<Hash256, PersistedJitCarveOut>,
    open_failure_cooldowns: HashMap<Pubkey, (u32, u64)>,
    ip_open_failure_cooldowns: HashMap<IpBucket, (u32, u64)>,
    persisted_registrations: HashMap<Pubkey, PersistedJitPeerEntry>,
    offline_holds: HashMap<Hash256, PersistedJitOfflineHold>,
    waking_offline_holds: HashSet<Hash256>,
    offline_hold_upstreams: HashMap<Hash256, Vec<Pubkey>>,
}

impl JitSession {
    pub(crate) fn new(config: JitChannelConfig) -> Self {
        Self {
            config,
            registrations: HashMap::new(),
            registration_ips: HashMap::new(),
            pending_registers: HashMap::new(),
            outbound_registers_sent: HashMap::new(),
            registered_lsp: None,
            lsp_terms: HashMap::new(),
            opens: HashMap::new(),
            queued: HashMap::new(),
            routing_peer: HashMap::new(),
            pending_pumps: VecDeque::new(),
            draining: false,
            direct_route_retried: HashSet::new(),
            waiting_existing: HashSet::new(),
            reserved: HashMap::new(),
            restored_forwards: HashSet::new(),
            sponsored_peers: HashSet::new(),
            sponsored_channels: HashMap::new(),
            sponsored_total_ckb: 0,
            pre_broadcast_by_channel: HashMap::new(),
            pre_broadcast_reserve_by_payment: HashMap::new(),
            carve_outs: HashMap::new(),
            open_failure_cooldowns: HashMap::new(),
            ip_open_failure_cooldowns: HashMap::new(),
            persisted_registrations: HashMap::new(),
            offline_holds: HashMap::new(),
            waking_offline_holds: HashSet::new(),
            offline_hold_upstreams: HashMap::new(),
        }
    }

    pub(crate) fn config(&self) -> &JitChannelConfig {
        &self.config
    }

    pub(crate) fn lsp_pubkey(&self) -> Option<Pubkey> {
        self.config.lsp_pubkey
    }

    pub(crate) fn service_enabled(&self) -> bool {
        self.config.service_enabled
    }

    pub(crate) fn outbound_register(
        &self,
        asset: &JitAsset,
        self_funded_reserve: bool,
    ) -> Option<JitChannelRegister> {
        let max_amount = self.config.receiver_max_amount(asset)?;
        let mut flags = 0;
        if asset.is_none() && self_funded_reserve {
            flags |= JIT_REGISTER_FLAG_SELF_FUNDED_RESERVE;
            flags |= JIT_REGISTER_FLAG_RECEIVER_PAYS_OPEN_FEE;
        }
        Some(JitChannelRegister {
            funding_udt_type_script: asset.clone(),
            max_amount,
            open_fee: 0,
            min_amount: 0,
            flags,
        })
    }

    pub(crate) fn quoted_open_fee(&self) -> Result<u128, &'static str> {
        if self.config.open_fee_required() {
            Err("JIT open fee is not configured")
        } else {
            Ok(self.config.open_fee_amount())
        }
    }

    pub(crate) fn lsp_terms(&self, asset: &JitAsset) -> Option<LspAssetTerms> {
        self.lsp_terms.get(asset).copied()
    }

    pub(crate) fn lsp_open_fee(&self, asset: &JitAsset) -> Option<u128> {
        self.lsp_terms.get(asset).map(|terms| terms.open_fee)
    }

    #[cfg(test)]
    pub(crate) fn lsp_min_amount(&self, asset: &JitAsset) -> Option<u128> {
        self.lsp_terms.get(asset).and_then(|terms| terms.min_amount)
    }

    #[cfg(test)]
    pub(crate) fn lsp_self_funded_reserve(&self, asset: &JitAsset) -> bool {
        self.lsp_terms
            .get(asset)
            .is_some_and(|terms| terms.self_funded_reserve)
    }

    pub(crate) fn lsp_receiver_pays_open_fee(&self, asset: &JitAsset) -> bool {
        self.lsp_terms
            .get(asset)
            .is_some_and(|terms| terms.receiver_pays_open_fee)
    }

    pub(crate) fn record_outbound_register(
        &mut self,
        asset: JitAsset,
        self_funded_reserve: bool,
        receiver_pays_open_fee: bool,
    ) {
        self.outbound_registers_sent.insert(
            asset,
            OutboundJitRegister {
                self_funded_reserve,
                receiver_pays_open_fee,
            },
        );
    }

    pub(crate) fn queue_register(&mut self, peer: Pubkey, register: JitRegistration) -> bool {
        if !self.pending_registers.contains_key(&peer)
            && self.pending_registers.len() >= MAX_PENDING_JIT_REGISTERS
            && self.config.lsp_pubkey != Some(peer)
        {
            return false;
        }
        let max_assets = 1usize.saturating_add(self.config.udts.len());
        let peer_map = self.pending_registers.entry(peer).or_default();
        if !peer_map.contains_key(&register.funding_udt_type_script) && peer_map.len() >= max_assets
        {
            return false;
        }
        peer_map.insert(register.funding_udt_type_script.clone(), register);
        true
    }

    pub(crate) fn take_pending_registers(&mut self, peer: &Pubkey) -> Vec<JitRegistration> {
        let Some(map) = self.pending_registers.remove(peer) else {
            return Vec::new();
        };
        let mut regs: Vec<_> = map.into_values().collect();
        regs.sort_by(
            |a, b| match (&a.funding_udt_type_script, &b.funding_udt_type_script) {
                (None, None) => std::cmp::Ordering::Equal,
                (None, Some(_)) => std::cmp::Ordering::Less,
                (Some(_), None) => std::cmp::Ordering::Greater,
                (Some(sa), Some(sb)) => sa.as_slice().cmp(sb.as_slice()),
            },
        );
        regs
    }

    pub(crate) fn accept_lsp(&mut self, peer: Pubkey, register: &JitChannelRegister) -> bool {
        let reg = JitRegistration::from(register.clone());
        self.accept_lsp_registration(peer, &reg)
    }

    fn accept_lsp_registration(&mut self, peer: Pubkey, register: &JitRegistration) -> bool {
        let asset = &register.funding_udt_type_script;
        let Some(expected) = self.config.receiver_max_amount(asset) else {
            return false;
        };
        let Some(outbound) = self.outbound_registers_sent.get(asset) else {
            return false;
        };
        // Reject any LSP acknowledgement whose flags exceed what we sent.
        if (register.self_funded_reserve && !outbound.self_funded_reserve)
            || (register.receiver_pays_open_fee && !outbound.receiver_pays_open_fee)
        {
            return false;
        }
        // A UDT acknowledgement must echo a configured script and charge no open fee.
        // The CKB fee is not a token amount and must not be quoted on a UDT invoice.
        if register.max_amount != expected
            || (asset.is_none() && register.open_fee > self.config.max_open_fee.unwrap_or(0))
            || (asset.is_some() && register.open_fee != 0)
            || (asset.is_some() && register.self_funded_reserve)
            || (asset.is_some() && register.receiver_pays_open_fee)
        {
            return false;
        }
        // The first acknowledgement for each asset sets the terms quoted on invoices
        // and accepted on opens. A later message may only repeat those exact terms;
        // flipping open_fee, min_amount, receiver_pays_open_fee, or self_funded_reserve
        // mid-session is rejected.
        let new_terms = LspAssetTerms {
            open_fee: register.open_fee,
            min_amount: (register.min_amount > 0).then_some(register.min_amount),
            self_funded_reserve: register.self_funded_reserve,
            receiver_pays_open_fee: register.receiver_pays_open_fee,
        };
        if let Some(registered) = self.registered_lsp {
            if registered != peer {
                return false;
            }
        }
        if let Some(existing) = self.lsp_terms.get(asset) {
            return existing == &new_terms;
        }
        self.registered_lsp = Some(peer);
        self.lsp_terms.insert(asset.clone(), new_terms);
        true
    }

    #[cfg(test)]
    pub(crate) fn insert_registration(&mut self, peer: Pubkey, register: JitRegistration) {
        self.insert_registration_with_bucket(peer, register, IpBucket::Unknown);
    }

    pub(crate) fn insert_registration_with_bucket(
        &mut self,
        peer: Pubkey,
        register: JitRegistration,
        bucket: IpBucket,
    ) {
        self.registrations
            .entry(peer)
            .or_default()
            .insert(register.funding_udt_type_script.clone(), register);
        self.registration_ips.insert(peer, bucket);
    }

    pub(crate) fn registration_count_for_bucket(&self, bucket: IpBucket) -> usize {
        self.registration_ips
            .values()
            .filter(|entry| **entry == bucket)
            .count()
    }

    pub(crate) fn registration_bucket(&self, peer: &Pubkey) -> Option<IpBucket> {
        self.registration_ips.get(peer).copied()
    }

    pub(crate) fn peer_requests_self_funded_reserve(&self, peer: &Pubkey) -> bool {
        self.config.self_funded_reserve
            && self
                .registration(peer, &None)
                .is_some_and(|reg| reg.self_funded_reserve)
    }

    pub(crate) fn peer_receiver_pays_open_fee(&self, peer: &Pubkey) -> bool {
        self.config.service_enabled
            && self.config.self_funded_reserve
            && self
                .registration(peer, &None)
                .is_some_and(|reg| reg.receiver_pays_open_fee)
    }

    /// The peer registered for this asset. An empty script is CKB.
    pub(crate) fn serves_asset(&self, peer: &Pubkey, asset: &JitAsset) -> bool {
        self.registration(peer, asset).is_some()
    }

    pub(crate) fn has_registration(&self, peer: &Pubkey) -> bool {
        self.registrations
            .get(peer)
            .is_some_and(|map| !map.is_empty())
    }

    pub(crate) fn registration(&self, peer: &Pubkey, asset: &JitAsset) -> Option<&JitRegistration> {
        self.registrations.get(peer).and_then(|map| map.get(asset))
    }

    pub(crate) fn upsert_persisted_registration(
        &mut self,
        peer: Pubkey,
        register: JitRegistration,
        ip_bucket: IpBucket,
        has_channel_history: bool,
        now_ms: u64,
    ) -> (Option<PersistedJitPeerRegistrations>, Vec<Pubkey>) {
        let mut evicted = Vec::new();
        let expired: Vec<Pubkey> = self
            .persisted_registrations
            .iter()
            .filter_map(|(k, entry)| (entry.expires_at_ms <= now_ms).then_some(*k))
            .collect();
        for key in expired {
            if !self.has_offline_hold_for_peer(&key) {
                self.persisted_registrations.remove(&key);
                evicted.push(key);
            }
        }
        let is_new_peer = !self.persisted_registrations.contains_key(&peer);
        let bucket_changed = self
            .persisted_registrations
            .get(&peer)
            .is_none_or(|entry| entry.ip_bucket != ip_bucket);
        if bucket_changed && ip_bucket != IpBucket::Restored {
            let per_ip_cap = if ip_bucket == IpBucket::Unknown {
                MAX_PERSISTED_JIT_REGISTRATIONS_UNKNOWN_IP
            } else {
                MAX_PERSISTED_JIT_REGISTRATIONS_PER_IP
            };
            let bucket_count = self
                .persisted_registrations
                .iter()
                .filter(|(k, entry)| *k != &peer && entry.ip_bucket == ip_bucket)
                .count();
            if bucket_count >= per_ip_cap {
                let victim = self
                    .persisted_registrations
                    .iter()
                    .filter(|(k, entry)| {
                        *k != &peer
                            && entry.ip_bucket == ip_bucket
                            && !self.has_offline_hold_for_peer(k)
                    })
                    .min_by_key(|(_, entry)| (entry.has_channel_history, entry.expires_at_ms))
                    .map(|(k, _)| *k);
                let Some(victim) = victim else {
                    return (None, evicted);
                };
                self.persisted_registrations.remove(&victim);
                evicted.push(victim);
            }
        }
        if is_new_peer && self.persisted_registrations.len() >= MAX_PERSISTED_JIT_REGISTRATIONS {
            let victim = self
                .persisted_registrations
                .iter()
                .filter(|(k, entry)| {
                    !self.has_offline_hold_for_peer(k)
                        && (has_channel_history || !entry.has_channel_history)
                })
                .min_by_key(|(_, entry)| (entry.has_channel_history, entry.expires_at_ms))
                .map(|(k, _)| *k);
            let Some(victim) = victim else {
                return (None, evicted);
            };
            self.persisted_registrations.remove(&victim);
            evicted.push(victim);
        }
        let asset_expires_at_ms = now_ms.saturating_add(self.config.registration_ttl_ms());
        let entry =
            self.persisted_registrations
                .entry(peer)
                .or_insert_with(|| PersistedJitPeerEntry {
                    assets: HashMap::new(),
                    registered_at_ms: now_ms,
                    expires_at_ms: asset_expires_at_ms,
                    ip_bucket,
                    has_channel_history,
                });
        entry.ip_bucket = ip_bucket;
        entry.has_channel_history |= has_channel_history;
        entry.assets.retain(|_, (_, exp)| *exp > now_ms);
        entry.assets.insert(
            register.funding_udt_type_script.clone(),
            (register, asset_expires_at_ms),
        );
        entry.expires_at_ms = entry
            .assets
            .values()
            .map(|(_, exp)| *exp)
            .max()
            .unwrap_or(0);
        let mut assets: Vec<_> = entry
            .assets
            .values()
            .map(|(reg, exp)| {
                let mut persisted = PersistedJitAssetRegistration::from(reg);
                persisted.expires_at_ms = *exp;
                persisted
            })
            .collect();
        assets.sort_by(
            |a, b| match (&a.funding_udt_type_script, &b.funding_udt_type_script) {
                (None, None) => std::cmp::Ordering::Equal,
                (None, Some(_)) => std::cmp::Ordering::Less,
                (Some(_), None) => std::cmp::Ordering::Greater,
                (Some(sa), Some(sb)) => sa.as_slice().cmp(sb.as_slice()),
            },
        );
        let record = PersistedJitPeerRegistrations {
            peer,
            assets,
            registered_at_ms: entry.registered_at_ms,
            expires_at_ms: entry.expires_at_ms,
        };
        (Some(record), evicted)
    }

    pub(crate) fn restore_persisted_registration(
        &mut self,
        record: PersistedJitPeerRegistrations,
        has_channel_history: bool,
        now_ms: u64,
    ) -> bool {
        let mut assets = HashMap::new();
        for asset in record.assets {
            let asset_exp = if asset.expires_at_ms > 0 {
                asset.expires_at_ms
            } else {
                record.expires_at_ms
            };
            if asset_exp > now_ms {
                let reg = JitRegistration::from(asset);
                assets.insert(reg.funding_udt_type_script.clone(), (reg, asset_exp));
            }
        }
        if assets.is_empty() {
            return false;
        }
        let max_exp = assets.values().map(|(_, exp)| *exp).max().unwrap_or(0);
        self.persisted_registrations.insert(
            record.peer,
            PersistedJitPeerEntry {
                assets,
                registered_at_ms: record.registered_at_ms,
                expires_at_ms: max_exp,
                ip_bucket: IpBucket::Restored,
                has_channel_history,
            },
        );
        true
    }

    pub(crate) fn remove_persisted_registration(&mut self, peer: &Pubkey) -> bool {
        self.persisted_registrations.remove(peer).is_some()
    }

    pub(crate) fn persisted_registration(
        &self,
        peer: &Pubkey,
        asset: &JitAsset,
        now_ms: u64,
    ) -> Option<&JitRegistration> {
        self.persisted_registrations
            .get(peer)
            .and_then(|entry| entry.assets.get(asset))
            .filter(|(_, exp)| *exp > now_ms)
            .map(|(reg, _)| reg)
    }

    pub(crate) fn effective_registration(
        &self,
        peer: &Pubkey,
        asset: &JitAsset,
        now_ms: u64,
    ) -> Option<&JitRegistration> {
        self.registration(peer, asset).or_else(|| {
            self.config
                .offline_hold_enabled()
                .then(|| self.persisted_registration(peer, asset, now_ms))
                .flatten()
        })
    }

    pub(crate) fn serves_persisted_asset(
        &self,
        peer: &Pubkey,
        asset: &JitAsset,
        now_ms: u64,
    ) -> bool {
        self.persisted_registration(peer, asset, now_ms).is_some()
    }

    pub(crate) fn effective_peer_receiver_pays_open_fee(&self, peer: &Pubkey, now_ms: u64) -> bool {
        self.config.service_enabled
            && self.config.self_funded_reserve
            && self
                .effective_registration(peer, &None, now_ms)
                .is_some_and(|reg| reg.receiver_pays_open_fee)
    }

    pub(crate) fn effective_peer_requests_self_funded_reserve(
        &self,
        peer: &Pubkey,
        now_ms: u64,
    ) -> bool {
        self.config.self_funded_reserve
            && self
                .effective_registration(peer, &None, now_ms)
                .is_some_and(|reg| reg.self_funded_reserve)
    }

    pub(crate) fn effective_allows_zero_open_fee(&self, peer: &Pubkey, now_ms: u64) -> bool {
        self.config.service_enabled
            && self.config.open_fee == Some(0)
            && self.effective_registration(peer, &None, now_ms).is_some()
    }

    pub(crate) fn effective_amount_exceeds_registration(
        &self,
        peer: &Pubkey,
        asset: &JitAsset,
        amount: u128,
        now_ms: u64,
    ) -> bool {
        self.effective_registration(peer, asset, now_ms)
            .is_some_and(|register| amount > register.max_amount)
    }

    pub(crate) fn effective_inbound_cushion_within_registration(
        &self,
        peer: &Pubkey,
        payment: u128,
        now_ms: u64,
    ) -> u128 {
        let Some(register) = self.effective_registration(peer, &None, now_ms) else {
            return 0;
        };
        self.config
            .inbound_cushion
            .min(register.max_amount.saturating_sub(payment))
    }

    pub(crate) fn hold_offline_payment(
        &mut self,
        hold: PersistedJitOfflineHold,
        upstream_peers: Vec<Pubkey>,
    ) -> Result<bool, &'static str> {
        if self.offline_holds.contains_key(&hold.payment_hash) {
            return Ok(false);
        }
        let peer_count = self
            .offline_holds
            .values()
            .filter(|entry| entry.peer == hold.peer)
            .count();
        if peer_count >= MAX_JIT_OFFLINE_HOLDS_PER_PEER {
            return Err("offline JIT hold limit reached for peer");
        }
        for up in &upstream_peers {
            let up_count = self
                .offline_hold_upstreams
                .values()
                .filter(|peers| peers.contains(up))
                .count();
            if up_count >= MAX_JIT_OFFLINE_HOLDS_PER_UPSTREAM {
                return Err("offline JIT hold limit reached for upstream peer");
            }
        }
        if self.offline_holds.len() >= MAX_JIT_OFFLINE_HOLDS_TOTAL {
            return Err("offline JIT hold limit reached");
        }
        self.routing_peer.insert(hold.payment_hash, hold.peer);
        self.offline_hold_upstreams
            .insert(hold.payment_hash, upstream_peers);
        self.offline_holds.insert(hold.payment_hash, hold);
        Ok(true)
    }

    pub(crate) fn restore_offline_hold(
        &mut self,
        hold: PersistedJitOfflineHold,
        upstream_peers: Vec<Pubkey>,
    ) {
        self.routing_peer.insert(hold.payment_hash, hold.peer);
        self.offline_hold_upstreams
            .insert(hold.payment_hash, upstream_peers);
        self.offline_holds.insert(hold.payment_hash, hold);
    }

    pub(crate) fn offline_hold(&self, payment_hash: &Hash256) -> Option<&PersistedJitOfflineHold> {
        self.offline_holds.get(payment_hash)
    }

    #[cfg(test)]
    pub(crate) fn is_held_offline(&self, payment_hash: Hash256) -> bool {
        self.offline_holds.contains_key(&payment_hash)
    }

    pub(crate) fn is_parked_offline(&self, payment_hash: Hash256) -> bool {
        self.offline_holds.contains_key(&payment_hash)
            && !self.waking_offline_holds.contains(&payment_hash)
    }

    pub(crate) fn mark_offline_hold_waking(&mut self, payment_hash: Hash256) {
        if self.offline_holds.contains_key(&payment_hash) {
            self.waking_offline_holds.insert(payment_hash);
        }
    }

    pub(crate) fn clear_offline_hold_waking(&mut self, payment_hash: &Hash256) {
        self.waking_offline_holds.remove(payment_hash);
    }

    pub(crate) fn clear_offline_hold_waking_for_peer(&mut self, peer: &Pubkey) {
        let to_clear: Vec<Hash256> = self
            .waking_offline_holds
            .iter()
            .copied()
            .filter(|hash| {
                self.offline_holds
                    .get(hash)
                    .is_some_and(|h| h.peer == *peer)
            })
            .collect();
        for hash in to_clear {
            self.waking_offline_holds.remove(&hash);
        }
    }

    pub(crate) fn is_offline_hold_waking(&self, payment_hash: &Hash256) -> bool {
        self.waking_offline_holds.contains(payment_hash)
    }

    pub(crate) fn has_offline_hold_for_peer(&self, peer: &Pubkey) -> bool {
        self.offline_holds.values().any(|entry| entry.peer == *peer)
    }

    pub(crate) fn remove_offline_hold(
        &mut self,
        payment_hash: &Hash256,
    ) -> Option<PersistedJitOfflineHold> {
        self.waking_offline_holds.remove(payment_hash);
        self.offline_hold_upstreams.remove(payment_hash);
        let removed = self.offline_holds.remove(payment_hash);
        if removed.is_some()
            && !self.tracks_payment(*payment_hash)
            && !self.waiting_existing.contains(payment_hash)
            && !self.direct_route_retried.contains(payment_hash)
        {
            self.routing_peer.remove(payment_hash);
        }
        removed
    }

    pub(crate) fn offline_holds_for_peer(&self, peer: &Pubkey) -> Vec<PersistedJitOfflineHold> {
        let mut holds: Vec<_> = self
            .offline_holds
            .values()
            .filter(|entry| entry.peer == *peer)
            .cloned()
            .collect();
        holds.sort_by(|a, b| {
            a.held_at_ms
                .cmp(&b.held_at_ms)
                .then_with(|| a.payment_hash.as_ref().cmp(b.payment_hash.as_ref()))
        });
        holds
    }

    pub(crate) fn amount_exceeds_registration(
        &self,
        peer: &Pubkey,
        asset: &JitAsset,
        amount: u128,
    ) -> bool {
        self.registration(peer, asset)
            .is_some_and(|register| amount > register.max_amount)
    }

    /// Extra CKB shannons locked beyond a CKB payment, capped by the registration.
    ///
    /// Callers must not add this to a UDT amount.
    pub(crate) fn inbound_cushion_within_registration(&self, peer: &Pubkey, payment: u128) -> u128 {
        let Some(register) = self.registration(peer, &None) else {
            return 0;
        };
        self.config
            .inbound_cushion
            .min(register.max_amount.saturating_sub(payment))
    }

    pub(crate) fn clear_session(&mut self, peer: Pubkey) -> bool {
        self.pending_registers.remove(&peer);
        self.registration_ips.remove(&peer);
        if self.config.lsp_pubkey == Some(peer) || self.registered_lsp == Some(peer) {
            self.outbound_registers_sent.clear();
        }
        if self.registered_lsp == Some(peer) {
            self.registered_lsp = None;
            self.lsp_terms.clear();
        }
        self.registrations.remove(&peer).is_some()
    }

    pub(crate) fn classify_open(
        &self,
        peer: Pubkey,
        open_channel: &OpenChannelV2,
        another_open_in_progress: bool,
        min_funding_floor: u128,
        has_active_jit_invoice: impl FnOnce() -> bool,
    ) -> JitInboundOpen {
        if self.config.lsp_pubkey != Some(peer) || self.registered_lsp != Some(peer) {
            if open_channel.is_jit_reserve_carve_out() {
                return JitInboundOpen::Abort(
                    "JIT reserve carve-out is only allowed from the registered liquidity node",
                );
            }
            return JitInboundOpen::Pass;
        }
        let asset = &open_channel.funding_udt_type_script;
        let Some(terms) = self.lsp_terms.get(asset) else {
            return JitInboundOpen::Abort(
                "JIT receiver only accepts a two-way private channel of the registered asset",
            );
        };
        if open_channel.is_public()
            || open_channel.is_one_way()
            || open_channel.is_external_funding()
        {
            return JitInboundOpen::Abort(
                "JIT receiver only accepts a two-way private channel of the registered asset",
            );
        }
        if open_channel.is_jit_reserve_carve_out()
            && (!terms.self_funded_reserve || asset.is_some())
        {
            return JitInboundOpen::Abort(
                "JIT receiver did not negotiate self-funded reserve carve-out",
            );
        }
        if another_open_in_progress {
            return JitInboundOpen::Abort(
                "JIT receiver already has a channel opening with its liquidity node",
            );
        }
        if open_channel.max_tlc_number_in_flight == 0 || open_channel.max_tlc_value_in_flight == 0 {
            return JitInboundOpen::Abort(
                "JIT channel open must allow at least one TLC with positive value",
            );
        }
        let Some(max_amount) = self.config.receiver_max_amount(asset) else {
            return JitInboundOpen::Abort("JIT receiver has no funding maximum");
        };
        if open_channel.funding_amount == 0 {
            return JitInboundOpen::Abort("JIT channel funding amount must be positive");
        }
        if open_channel.funding_amount < min_funding_floor.max(1) {
            return JitInboundOpen::Abort("JIT channel funding amount is below receiver minimum");
        }
        if open_channel.funding_amount > max_amount {
            return JitInboundOpen::Abort("JIT channel funding exceeds receiver maximum");
        }
        if !has_active_jit_invoice() {
            return JitInboundOpen::Abort("JIT receiver has no active unpaid JIT invoice");
        }
        JitInboundOpen::Accept
    }

    pub(crate) fn open_id(&self, peer: &Pubkey) -> Option<Hash256> {
        self.opens.get(peer).and_then(|open| open.channel_id)
    }

    pub(crate) fn open_payment(&self, peer: &Pubkey) -> Option<Hash256> {
        self.opens.get(peer).map(|open| open.payment_hash)
    }

    pub(crate) fn open_ip_bucket(&self, peer: &Pubkey) -> Option<IpBucket> {
        self.opens.get(peer).map(|open| open.ip_bucket)
    }

    pub(crate) fn has_open(&self, peer: &Pubkey) -> bool {
        self.opens.contains_key(peer)
    }

    pub(crate) fn opens_in_flight_count(&self) -> usize {
        let extra_pre_broadcast = self
            .pre_broadcast_by_channel
            .keys()
            .filter(|cid| {
                !self
                    .opens
                    .values()
                    .any(|open| open.channel_id == Some(**cid))
            })
            .count();
        self.opens.len() + extra_pre_broadcast
    }

    pub(crate) fn effective_ip_open_limit(&self, bucket: IpBucket) -> usize {
        let configured = DEFAULT_JIT_MAX_INFLIGHT_OPENS_PER_IP;
        match bucket {
            IpBucket::Unknown | IpBucket::Restored => configured.min(MAX_UNKNOWN_IP_INFLIGHT_OPENS),
            IpBucket::V4(_) | IpBucket::V6Prefix(_) => configured,
        }
    }

    pub(crate) fn inflight_opens_for_ip(&self, bucket: IpBucket) -> usize {
        let from_opens = self
            .opens
            .values()
            .filter(|open| open.ip_bucket == bucket)
            .count();
        let from_pre_broadcast = self
            .pre_broadcast_by_channel
            .iter()
            .filter(|(cid, pb)| {
                pb.ip_bucket == bucket
                    && !self
                        .opens
                        .values()
                        .any(|open| open.channel_id == Some(**cid))
            })
            .count();
        from_opens + from_pre_broadcast
    }

    pub(crate) fn record_pre_broadcast(
        &mut self,
        channel_id: Hash256,
        peer: Pubkey,
        payment_hash: Hash256,
        reserve_ckb: u64,
        ip_bucket: IpBucket,
    ) {
        self.pre_broadcast_by_channel.insert(
            channel_id,
            PreBroadcastJitOpen {
                payment_hash,
                peer,
                ip_bucket,
            },
        );
        self.pre_broadcast_reserve_by_payment
            .insert(payment_hash, reserve_ckb);
    }

    pub(crate) fn update_pre_broadcast_reserve(&mut self, channel_id: &Hash256, reserve_ckb: u64) {
        if let Some(entry) = self.pre_broadcast_by_channel.get(channel_id) {
            self.pre_broadcast_reserve_by_payment
                .insert(entry.payment_hash, reserve_ckb);
        }
    }

    pub(crate) fn reserve_ckb_for_payment(&self, payment_hash: &Hash256) -> Option<u64> {
        self.pre_broadcast_reserve_by_payment
            .get(payment_hash)
            .copied()
    }

    pub(crate) fn is_pre_broadcast_channel(&self, channel_id: &Hash256) -> bool {
        self.pre_broadcast_by_channel.contains_key(channel_id)
    }

    pub(crate) fn pre_broadcast_peer(&self, channel_id: &Hash256) -> Option<Pubkey> {
        self.pre_broadcast_by_channel
            .get(channel_id)
            .map(|entry| entry.peer)
    }

    pub(crate) fn pre_broadcast_ip_bucket(&self, channel_id: &Hash256) -> Option<IpBucket> {
        self.pre_broadcast_by_channel
            .get(channel_id)
            .map(|entry| entry.ip_bucket)
    }

    pub(crate) fn remove_pre_broadcast(&mut self, channel_id: &Hash256) {
        if let Some(entry) = self.pre_broadcast_by_channel.remove(channel_id) {
            self.pre_broadcast_reserve_by_payment
                .remove(&entry.payment_hash);
        }
    }

    pub(crate) fn record_carve_out(&mut self, carve_out: PersistedJitCarveOut) {
        self.carve_outs.insert(carve_out.channel_id, carve_out);
    }

    pub(crate) fn carve_out_for_channel(
        &self,
        channel_id: &Hash256,
    ) -> Option<&PersistedJitCarveOut> {
        self.carve_outs.get(channel_id)
    }

    pub(crate) fn update_carve_out_reserve(&mut self, channel_id: &Hash256, reserve_ckb: u64) {
        if let Some(entry) = self.carve_outs.get_mut(channel_id) {
            entry.reserve_carve_out = reserve_ckb;
        }
    }

    pub(crate) fn remove_carve_out(
        &mut self,
        channel_id: &Hash256,
    ) -> Option<PersistedJitCarveOut> {
        self.carve_outs.remove(channel_id)
    }

    pub(crate) fn remove_carve_outs_for_payment(&mut self, payment_hash: Hash256) {
        self.carve_outs
            .retain(|_, entry| entry.payment_hash != payment_hash);
    }

    pub(crate) fn replace_open_id(&mut self, old: Hash256, new: Hash256) {
        if let Some(open) = self
            .opens
            .values_mut()
            .find(|open| open.channel_id == Some(old))
        {
            open.channel_id = Some(new);
        }
        if let Some(reservation) = self.reserved.remove(&old) {
            self.reserved.insert(new, reservation);
        }
        if let Some(sponsored) = self.sponsored_channels.remove(&old) {
            self.sponsored_channels.insert(new, sponsored);
        }
        if let Some(pre_broadcast) = self.pre_broadcast_by_channel.remove(&old) {
            self.pre_broadcast_by_channel.insert(new, pre_broadcast);
        }
        if let Some(mut carve_out) = self.carve_outs.remove(&old) {
            carve_out.channel_id = new;
            self.carve_outs.insert(new, carve_out);
        }
    }

    pub(crate) fn peer_eligible_for_sponsor(
        &self,
        peer: &Pubkey,
        reserve_ckb: u64,
        has_existing_channel_history: bool,
    ) -> bool {
        if !self.config.sponsor_receiver_reserve
            || has_existing_channel_history
            || self.sponsored_peers.contains(peer)
        {
            return false;
        }
        if let Some(allowed) = self.config.sponsor_allowed_peers.as_ref() {
            if !allowed.contains(peer) {
                return false;
            }
        }
        if let Some(max_total) = self.config.sponsor_max_total_ckb {
            if self.sponsored_total_ckb.saturating_add(reserve_ckb) > max_total {
                return false;
            }
        }
        true
    }

    pub(crate) fn has_sponsored_channel(&self, channel_id: &Hash256) -> bool {
        self.sponsored_channels.contains_key(channel_id)
    }

    pub(crate) fn sponsored_channel_cap(&self, channel_id: &Hash256) -> Option<u64> {
        self.sponsored_channels
            .get(channel_id)
            .map(|(_, reserve_ckb)| *reserve_ckb)
    }

    pub(crate) fn restore_sponsored_state(
        &mut self,
        total_ckb: u64,
        opens: Vec<(Hash256, Pubkey, u64)>,
    ) {
        self.sponsored_total_ckb = total_ckb;
        for (channel_id, peer, reserve_ckb) in opens {
            self.sponsored_peers.insert(peer);
            self.sponsored_channels
                .insert(channel_id, (peer, reserve_ckb));
        }
    }

    pub(crate) fn reconcile_sponsored_open(
        &mut self,
        channel_id: Hash256,
        actual_reserve_ckb: Option<u64>,
    ) -> bool {
        let Some((_, cap)) = self.sponsored_channels.get_mut(&channel_id) else {
            return false;
        };
        match actual_reserve_ckb {
            Some(actual) => {
                let prev = *cap;
                *cap = actual;
                self.sponsored_total_ckb = self
                    .sponsored_total_ckb
                    .saturating_sub(prev)
                    .saturating_add(actual);
                true
            }
            None => self.refund_sponsored_open(&channel_id),
        }
    }

    pub(crate) fn reserve_sponsored_open(
        &mut self,
        peer: Pubkey,
        channel_id: Hash256,
        reserve_ckb: u64,
    ) {
        self.sponsored_peers.insert(peer);
        if self
            .sponsored_channels
            .insert(channel_id, (peer, reserve_ckb))
            .is_none()
        {
            self.sponsored_total_ckb = self.sponsored_total_ckb.saturating_add(reserve_ckb);
        }
    }

    pub(crate) fn refund_sponsored_open(&mut self, channel_id: &Hash256) -> bool {
        if let Some((peer, reserve_ckb)) = self.sponsored_channels.remove(channel_id) {
            self.sponsored_total_ckb = self.sponsored_total_ckb.saturating_sub(reserve_ckb);
            self.sponsored_peers.remove(&peer);
            true
        } else {
            false
        }
    }

    pub(crate) fn finalize_sponsored_open(&mut self, channel_id: &Hash256) -> bool {
        self.sponsored_channels.remove(channel_id).is_some()
    }

    pub(crate) fn record_open_failure_for_bucket(
        &mut self,
        peer: Pubkey,
        bucket: IpBucket,
        now_ms: u64,
    ) {
        let base_seconds = self.config.open_failure_cooldown_seconds;
        if base_seconds == 0 {
            return;
        }
        Self::bump_cooldown(&mut self.open_failure_cooldowns, peer, base_seconds, now_ms);
        if bucket.supports_cross_peer_cooldown() {
            Self::bump_cooldown(
                &mut self.ip_open_failure_cooldowns,
                bucket,
                base_seconds,
                now_ms,
            );
        }
    }

    fn bump_cooldown<K: Eq + std::hash::Hash + Copy>(
        map: &mut HashMap<K, (u32, u64)>,
        key: K,
        base_seconds: u64,
        now_ms: u64,
    ) {
        if !map.contains_key(&key) && map.len() >= MAX_TRACKED_COOLDOWN_PEERS {
            map.retain(|_, &mut (_, until)| until > now_ms);
            if map.len() >= MAX_TRACKED_COOLDOWN_PEERS {
                if let Some(evict_key) = map
                    .iter()
                    .min_by_key(|(_, (_, until))| *until)
                    .map(|(k, _)| *k)
                {
                    map.remove(&evict_key);
                }
            }
        }
        let failures = match map.get(&key) {
            Some(&(count, until)) => {
                // Reset backoff once the cooldown window has stayed expired for 2x base_seconds.
                let reset_after = until.saturating_add(base_seconds.saturating_mul(2_000));
                if now_ms >= reset_after {
                    1
                } else {
                    count.saturating_add(1)
                }
            }
            None => 1,
        };
        let shift = failures.saturating_sub(1).min(5);
        let cooldown_ms = base_seconds
            .saturating_mul(1_000)
            .saturating_mul(1u64 << shift)
            .min(MAX_JIT_OPEN_FAILURE_COOLDOWN_MS);
        map.insert(key, (failures, now_ms.saturating_add(cooldown_ms)));
    }

    pub(crate) fn clear_open_failure_cooldown(&mut self, peer: &Pubkey) {
        self.open_failure_cooldowns.remove(peer);
    }

    pub(crate) fn is_in_open_cooldown(&self, peer: &Pubkey, now_ms: u64) -> bool {
        self.open_failure_cooldowns
            .get(peer)
            .is_some_and(|(_, until)| *until > now_ms)
    }

    pub(crate) fn is_in_open_cooldown_for_bucket(
        &self,
        peer: &Pubkey,
        bucket: IpBucket,
        now_ms: u64,
    ) -> bool {
        self.is_in_open_cooldown(peer, now_ms)
            || (bucket.supports_cross_peer_cooldown()
                && self
                    .ip_open_failure_cooldowns
                    .get(&bucket)
                    .is_some_and(|(_, until)| *until > now_ms))
    }

    pub(crate) fn reserve_channel(
        &mut self,
        peer: Pubkey,
        channel_id: Hash256,
        payment_hash: Hash256,
    ) {
        self.reserved.insert(channel_id, (peer, payment_hash));
        self.routing_peer.entry(payment_hash).or_insert(peer);
    }

    pub(crate) fn release_reservation(&mut self, payment_hash: Hash256) {
        self.reserved.retain(|_, (_, owner)| *owner != payment_hash);
        self.restored_forwards.remove(&payment_hash);
    }

    pub(crate) fn release_reserved_channel(
        &mut self,
        channel_id: &Hash256,
    ) -> Option<(Pubkey, Hash256)> {
        let removed = self.reserved.remove(channel_id)?;
        if !self.reserved.values().any(|(_, owner)| *owner == removed.1) {
            self.restored_forwards.remove(&removed.1);
        }
        Some(removed)
    }

    pub(crate) fn reserved_channels_for_payment(&self, payment_hash: Hash256) -> Vec<Hash256> {
        self.reserved
            .iter()
            .filter_map(|(channel_id, (_, owner))| (*owner == payment_hash).then_some(*channel_id))
            .collect()
    }

    pub(crate) fn is_channel_reserved_or_opening(&self, channel_id: Hash256) -> bool {
        self.reserved.contains_key(&channel_id)
            || self
                .opens
                .values()
                .any(|open| open.channel_id == Some(channel_id))
    }

    // An in-flight open keeps this peer's slot. A ready channel on another id is
    // reserved and woken once. An empty slot is claimed so that reservation is
    // forwarded with the open.
    pub(crate) fn restore_ready_channel(
        &mut self,
        peer: Pubkey,
        channel_id: Hash256,
        payment_hash: Hash256,
        from_open: bool,
    ) {
        let existing = self.open_id(&peer);
        if from_open || existing.is_none() {
            self.record_open(peer, channel_id, payment_hash);
        } else if existing != Some(channel_id) {
            self.restored_forwards.insert(payment_hash);
        }
        self.reserve_channel(peer, channel_id, payment_hash);
    }

    pub(crate) fn restored_forward_channels(&self, peer: &Pubkey) -> Vec<Hash256> {
        self.reserved
            .iter()
            .filter_map(|(channel_id, (reserved_peer, payment_hash))| {
                (*reserved_peer == *peer && self.restored_forwards.contains(payment_hash))
                    .then_some(*channel_id)
            })
            .collect()
    }

    pub(crate) fn take_restored_forward(&mut self, channel_id: Hash256) -> Option<Hash256> {
        let payment_hash = self
            .reserved
            .get(&channel_id)
            .map(|(_, payment)| *payment)?;
        self.restored_forwards
            .remove(&payment_hash)
            .then_some(payment_hash)
    }

    pub(crate) fn allows_channel_for_payment(
        &self,
        channel_id: Hash256,
        payment_hash: Hash256,
    ) -> bool {
        let reserved_ok = self
            .reserved
            .get(&channel_id)
            .is_none_or(|(_, owner)| *owner == payment_hash);
        let open_ok = !self
            .opens
            .values()
            .any(|open| open.channel_id == Some(channel_id) && open.payment_hash != payment_hash);
        reserved_ok && open_ok
    }

    pub(crate) fn snapshot(&self) -> PersistedJit {
        let mut opens = Vec::new();
        for (peer, open) in &self.opens {
            let Some(channel_id) = open.channel_id else {
                continue;
            };
            opens.push(PersistedJitOpen {
                peer: *peer,
                channel_id,
                payment_hash: open.payment_hash,
            });
        }
        opens.sort_by(|left, right| {
            left.peer
                .cmp(&right.peer)
                .then_with(|| left.payment_hash.as_ref().cmp(right.payment_hash.as_ref()))
        });
        let mut queued: Vec<_> = self
            .queued
            .iter()
            .map(|(peer, queue)| PersistedJitQueue {
                peer: *peer,
                payments: queue.iter().copied().collect(),
            })
            .collect();
        queued.sort_by_key(|queue| queue.peer);
        let mut reserved: Vec<_> = self
            .reserved
            .iter()
            .map(
                |(channel_id, (peer, payment_hash))| PersistedJitReservation {
                    peer: *peer,
                    channel_id: *channel_id,
                    payment_hash: *payment_hash,
                },
            )
            .collect();
        reserved.sort_by(|left, right| left.channel_id.as_ref().cmp(right.channel_id.as_ref()));
        let mut sponsored_opens: Vec<_> = self
            .sponsored_channels
            .iter()
            .filter(|(channel_id, _)| **channel_id != Hash256::default())
            .map(
                |(channel_id, (peer, reserve_ckb))| PersistedJitSponsoredOpen {
                    peer: *peer,
                    channel_id: *channel_id,
                    reserve_ckb: *reserve_ckb,
                },
            )
            .collect();
        sponsored_opens
            .sort_by(|left, right| left.channel_id.as_ref().cmp(right.channel_id.as_ref()));
        let mut carve_outs: Vec<_> = self
            .carve_outs
            .values()
            .filter(|entry| entry.channel_id != Hash256::default())
            .cloned()
            .collect();
        carve_outs.sort_by(|left, right| left.channel_id.as_ref().cmp(right.channel_id.as_ref()));
        PersistedJit {
            opens,
            queued,
            reserved,
            sponsored_opens,
            sponsored_total_ckb: self.sponsored_total_ckb,
            carve_outs,
        }
    }

    pub(crate) fn record_open(&mut self, peer: Pubkey, channel_id: Hash256, payment_hash: Hash256) {
        let ip_bucket = self
            .opens
            .get(&peer)
            .map(|open| open.ip_bucket)
            .or_else(|| self.registration_ips.get(&peer).copied())
            .unwrap_or(IpBucket::Unknown);
        self.record_open_with_bucket(peer, channel_id, payment_hash, ip_bucket);
    }

    pub(crate) fn record_open_with_bucket(
        &mut self,
        peer: Pubkey,
        channel_id: Hash256,
        payment_hash: Hash256,
        ip_bucket: IpBucket,
    ) {
        self.opens.insert(
            peer,
            InFlightOpen {
                payment_hash,
                channel_id: Some(channel_id),
                ip_bucket,
            },
        );
        self.routing_peer.insert(payment_hash, peer);
        self.remove_queued(peer, payment_hash);
    }

    pub(crate) fn enqueue(&mut self, peer: Pubkey, payment_hash: Hash256) -> bool {
        if self
            .opens
            .get(&peer)
            .is_some_and(|open| open.payment_hash == payment_hash)
        {
            return true;
        }
        if self
            .queued
            .get(&peer)
            .is_some_and(|queue| queue.contains(&payment_hash))
        {
            return true;
        }
        let peer_len = self.queued.get(&peer).map_or(0, VecDeque::len);
        if peer_len >= MAX_JIT_QUEUED_PER_PEER {
            return false;
        }
        let total_len: usize = self.queued.values().map(VecDeque::len).sum();
        if total_len >= MAX_JIT_QUEUED_TOTAL {
            return false;
        }
        let queue = self.queued.entry(peer).or_default();
        queue.push_back(payment_hash);
        self.routing_peer.insert(payment_hash, peer);
        true
    }

    pub(crate) fn front_queued(&self, peer: &Pubkey) -> Option<Hash256> {
        self.queued
            .get(peer)
            .and_then(|queue| queue.front().copied())
    }

    pub(crate) fn release_queued(&mut self, peer: &Pubkey, payment_hash: Hash256) {
        self.remove_queued(*peer, payment_hash);
    }

    pub(crate) fn take_queued(&mut self, peer: &Pubkey) -> Vec<Hash256> {
        self.queued
            .remove(peer)
            .map(|queue| queue.into_iter().collect())
            .unwrap_or_default()
    }

    pub(crate) fn queued_peers(&self) -> Vec<Pubkey> {
        let mut peers: Vec<Pubkey> = self
            .queued
            .iter()
            .filter_map(|(peer, queue)| (!queue.is_empty()).then_some(*peer))
            .collect();
        peers.sort();
        peers
    }

    pub(crate) fn take_funded_payment(&mut self, peer: &Pubkey) -> Option<Hash256> {
        self.opens.remove(peer).map(|open| open.payment_hash)
    }

    pub(crate) fn is_waiting(&self, payment_hash: Hash256) -> bool {
        self.opens
            .values()
            .any(|open| open.payment_hash == payment_hash)
            || self
                .queued
                .values()
                .any(|queue| queue.contains(&payment_hash))
    }

    pub(crate) fn peer_for_payment(&self, payment_hash: Hash256) -> Option<Pubkey> {
        self.routing_peer.get(&payment_hash).copied()
    }

    pub(crate) fn tracks_open_or_reservation(&self, payment_hash: Hash256) -> bool {
        self.is_waiting(payment_hash)
            || self
                .reserved
                .values()
                .any(|(_, owner)| *owner == payment_hash)
    }

    pub(crate) fn tracks_payment(&self, payment_hash: Hash256) -> bool {
        self.tracks_open_or_reservation(payment_hash)
            || self.offline_holds.contains_key(&payment_hash)
    }

    #[cfg(test)]
    pub(crate) fn detach(&mut self, payment_hash: Hash256) -> (Option<Pubkey>, Vec<Hash256>) {
        self.waking_offline_holds.remove(&payment_hash);
        self.offline_hold_upstreams.remove(&payment_hash);
        self.offline_holds.remove(&payment_hash);
        let Some(peer) = self.routing_peer.remove(&payment_hash) else {
            return (None, Vec::new());
        };
        self.remove_queued(peer, payment_hash);
        let mut abandon = Vec::new();
        if self
            .opens
            .get(&peer)
            .is_some_and(|open| open.payment_hash == payment_hash)
        {
            if let Some(channel_id) = self.opens.remove(&peer).and_then(|open| open.channel_id) {
                abandon.push(channel_id);
            }
        }
        (Some(peer), abandon)
    }

    pub(crate) fn detach_with_bucket(
        &mut self,
        payment_hash: Hash256,
    ) -> (Option<Pubkey>, IpBucket, Vec<Hash256>) {
        self.waking_offline_holds.remove(&payment_hash);
        self.offline_hold_upstreams.remove(&payment_hash);
        self.offline_holds.remove(&payment_hash);
        let Some(peer) = self.routing_peer.remove(&payment_hash) else {
            return (None, IpBucket::Unknown, Vec::new());
        };
        self.remove_queued(peer, payment_hash);
        let mut abandon = Vec::new();
        let mut ip_bucket = self
            .registration_ips
            .get(&peer)
            .copied()
            .unwrap_or(IpBucket::Unknown);
        if self
            .opens
            .get(&peer)
            .is_some_and(|open| open.payment_hash == payment_hash)
        {
            if let Some(open) = self.opens.remove(&peer) {
                ip_bucket = open.ip_bucket;
                if let Some(channel_id) = open.channel_id {
                    abandon.push(channel_id);
                }
            }
        }
        (Some(peer), ip_bucket, abandon)
    }

    pub(crate) fn take_failed_open(
        &mut self,
        channel_id: Hash256,
    ) -> Option<(Pubkey, IpBucket, Hash256)> {
        let peer = self
            .opens
            .iter()
            .find_map(|(peer, open)| (open.channel_id == Some(channel_id)).then_some(*peer))?;
        self.opens
            .remove(&peer)
            .map(|open| (peer, open.ip_bucket, open.payment_hash))
    }

    pub(crate) fn take_peer(&mut self, peer: &Pubkey) -> (Option<Hash256>, Vec<Hash256>) {
        let open = self.opens.remove(peer);
        let channel_id = open.as_ref().and_then(|open| open.channel_id);
        let mut seen = HashSet::new();
        let mut payments = Vec::new();
        if let Some(open) = open {
            self.routing_peer.remove(&open.payment_hash);
            if seen.insert(open.payment_hash) {
                payments.push(open.payment_hash);
            }
        }
        if let Some(queue) = self.queued.remove(peer) {
            for payment in queue {
                self.routing_peer.remove(&payment);
                if seen.insert(payment) {
                    payments.push(payment);
                }
            }
        }
        (channel_id, payments)
    }

    pub(crate) fn schedule_pump(&mut self, peer: Pubkey) {
        if !self.pending_pumps.contains(&peer) {
            self.pending_pumps.push_back(peer);
        }
    }

    pub(crate) fn unschedule_pump(&mut self, peer: &Pubkey) {
        self.pending_pumps.retain(|queued| queued != peer);
    }

    pub(crate) fn pop_pump(&mut self) -> Option<Pubkey> {
        self.pending_pumps.pop_front()
    }

    pub(crate) fn try_begin_drain(&mut self) -> bool {
        if self.draining {
            return false;
        }
        self.draining = true;
        true
    }

    pub(crate) fn end_drain(&mut self) {
        self.draining = false;
    }

    fn remove_queued(&mut self, peer: Pubkey, payment_hash: Hash256) {
        let Some(queue) = self.queued.get_mut(&peer) else {
            return;
        };
        queue.retain(|payment| *payment != payment_hash);
        if queue.is_empty() {
            self.queued.remove(&peer);
        }
    }

    pub(crate) fn forget_direct_retry(&mut self, payment_hash: Hash256) {
        self.direct_route_retried.remove(&payment_hash);
        self.waiting_existing.remove(&payment_hash);
    }

    pub(crate) fn begin_direct_retry(&mut self, payment_hash: Hash256) -> bool {
        self.direct_route_retried.insert(payment_hash)
    }

    pub(crate) fn is_direct_retry(&self, payment_hash: Hash256) -> bool {
        self.direct_route_retried.contains(&payment_hash)
    }

    pub(crate) fn wait_for_existing_channel(&mut self, payment_hash: Hash256, peer: Pubkey) {
        self.routing_peer.entry(payment_hash).or_insert(peer);
        self.waiting_existing.insert(payment_hash);
    }

    pub(crate) fn clear_existing_channel_wait(&mut self, payment_hash: Hash256) {
        self.waiting_existing.remove(&payment_hash);
    }

    pub(crate) fn is_waiting_for_existing_channel(&self, payment_hash: Hash256) -> bool {
        self.waiting_existing.contains(&payment_hash)
    }

    pub(crate) fn waiting_existing_for_peer(&self, peer: &Pubkey) -> Vec<Hash256> {
        self.waiting_existing
            .iter()
            .copied()
            .filter(|payment_hash| self.routing_peer.get(payment_hash) == Some(peer))
            .collect()
    }
}
