use std::collections::{HashMap, HashSet, VecDeque};

use ckb_types::packed::Script;

use fiber_types::{
    Hash256, PersistedJit, PersistedJitOpen, PersistedJitQueue, PersistedJitReservation, Pubkey,
};

use super::config::JitChannelConfig;
use super::types::{JitChannelRegister, OpenChannelV2};

/// Upper bound for one CKB block when budgeting JIT funding confirmation.
const ASSUMED_BLOCK_INTERVAL_MS: u64 = 30_000;
/// Time to negotiate, build, and broadcast a JIT funding transaction before confirmations start.
const FUNDING_SETUP_SLACK_MS: u64 = 3 * 60 * 1000;
/// Time after the funding transaction is confirmed for the payment to be forwarded and settled.
const POST_READY_SLACK_MS: u64 = 2 * 60 * 1000;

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

#[derive(Debug, Clone)]
pub(crate) struct JitSession {
    config: JitChannelConfig,
    registrations: HashMap<Pubkey, JitChannelRegister>,
    pending_registers: HashMap<Pubkey, JitChannelRegister>,
    registered_lsp: Option<Pubkey>,
    lsp_open_fee: Option<u128>,
    opens_in_flight: HashMap<Pubkey, Hash256>,
    open_for: HashMap<Pubkey, Hash256>,
    queued: HashMap<Pubkey, VecDeque<Hash256>>,
    routing_peer: HashMap<Hash256, Pubkey>,
    pending_pumps: VecDeque<Pubkey>,
    draining: bool,
    direct_route_retried: HashSet<Hash256>,
    waiting_existing: HashSet<Hash256>,
    reserved: HashMap<Hash256, (Pubkey, Hash256)>,
    restored_forwards: HashSet<Hash256>,
}

impl JitSession {
    pub(crate) fn new(config: JitChannelConfig) -> Self {
        Self {
            config,
            registrations: HashMap::new(),
            pending_registers: HashMap::new(),
            registered_lsp: None,
            lsp_open_fee: None,
            opens_in_flight: HashMap::new(),
            open_for: HashMap::new(),
            queued: HashMap::new(),
            routing_peer: HashMap::new(),
            pending_pumps: VecDeque::new(),
            draining: false,
            direct_route_retried: HashSet::new(),
            waiting_existing: HashSet::new(),
            reserved: HashMap::new(),
            restored_forwards: HashSet::new(),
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

    pub(crate) fn outbound_register(&self) -> JitChannelRegister {
        JitChannelRegister {
            funding_udt_type_script: self.config.udt_type_script.clone(),
            max_amount: self.config.max_amount.unwrap_or(0),
            open_fee: 0,
        }
    }

    pub(crate) fn quoted_open_fee(&self) -> Result<u128, &'static str> {
        if self.config.open_fee_required() {
            Err("JIT open fee is not configured")
        } else {
            Ok(self.config.open_fee_amount())
        }
    }

    pub(crate) fn lsp_open_fee(&self) -> Option<u128> {
        self.lsp_open_fee
    }

    pub(crate) fn queue_register(&mut self, peer: Pubkey, register: JitChannelRegister) {
        self.pending_registers.insert(peer, register);
    }

    pub(crate) fn take_pending_register(&mut self, peer: &Pubkey) -> Option<JitChannelRegister> {
        self.pending_registers.remove(peer)
    }

    pub(crate) fn accept_lsp(&mut self, peer: Pubkey, register: &JitChannelRegister) -> bool {
        let expected = self.config.max_amount.unwrap_or(0);
        // A UDT acknowledgement must echo the registered script and charge no open fee.
        // The CKB fee is not a token amount and must not be quoted on a UDT invoice.
        if register.funding_udt_type_script != self.config.udt_type_script
            || register.max_amount != expected
            || register.open_fee > self.config.max_open_fee.unwrap_or(0)
            || (self.config.udt_type_script.is_some() && register.open_fee != 0)
        {
            return false;
        }
        // The first acknowledgement sets the fee quoted on invoices. A later
        // message can repeat that fee. A different fee waits until the session
        // is cleared, so a live session cannot reprice invoices already being built.
        if let Some(registered) = self.registered_lsp {
            return registered == peer && self.lsp_open_fee == Some(register.open_fee);
        }
        self.registered_lsp = Some(peer);
        self.lsp_open_fee = Some(register.open_fee);
        true
    }

    pub(crate) fn insert_registration(&mut self, peer: Pubkey, register: JitChannelRegister) {
        self.registrations.insert(peer, register);
    }

    /// The peer registered for this asset. An empty script is CKB.
    pub(crate) fn serves_asset(&self, peer: &Pubkey, asset: &Option<Script>) -> bool {
        self.registrations
            .get(peer)
            .is_some_and(|register| &register.funding_udt_type_script == asset)
    }

    pub(crate) fn allows_zero_open_fee(&self, next: &Pubkey) -> bool {
        self.config.service_enabled
            && self.config.open_fee == Some(0)
            && self.serves_asset(next, &None)
    }

    pub(crate) fn amount_exceeds_registration(&self, peer: &Pubkey, amount: u128) -> bool {
        self.registrations
            .get(peer)
            .is_some_and(|register| amount > register.max_amount)
    }

    /// Extra CKB shannons locked beyond a CKB payment, capped by the registration.
    ///
    /// Callers must not add this to a UDT amount.
    pub(crate) fn inbound_cushion_within_registration(&self, peer: &Pubkey, payment: u128) -> u128 {
        let Some(register) = self.registrations.get(peer) else {
            return 0;
        };
        if register.funding_udt_type_script.is_some() {
            return 0;
        }
        self.config
            .inbound_cushion
            .min(register.max_amount.saturating_sub(payment))
    }

    pub(crate) fn clear_session(&mut self, peer: Pubkey) -> bool {
        self.pending_registers.remove(&peer);
        if self.registered_lsp == Some(peer) {
            self.registered_lsp = None;
            self.lsp_open_fee = None;
        }
        self.registrations.remove(&peer).is_some()
    }

    pub(crate) fn classify_open(
        &self,
        peer: Pubkey,
        open_channel: &OpenChannelV2,
        another_open_in_progress: bool,
    ) -> JitInboundOpen {
        if self.config.lsp_pubkey != Some(peer) || self.registered_lsp != Some(peer) {
            return JitInboundOpen::Pass;
        }
        // CKB registration (empty script) aborts a UDT open. A UDT registration
        // aborts a CKB open and any other script.
        if open_channel.funding_udt_type_script != self.config.udt_type_script
            || open_channel.is_public()
            || open_channel.is_one_way()
            || open_channel.is_external_funding()
        {
            return JitInboundOpen::Abort(
                "JIT receiver only accepts a two-way private channel of the registered asset",
            );
        }
        if another_open_in_progress {
            return JitInboundOpen::Abort(
                "JIT receiver already has a channel opening with its liquidity node",
            );
        }
        let Some(max_amount) = self.config.max_amount else {
            return JitInboundOpen::Abort("JIT receiver has no funding maximum");
        };
        if open_channel.funding_amount == 0 {
            return JitInboundOpen::Abort("JIT channel funding amount must be positive");
        }
        if open_channel.funding_amount > max_amount {
            return JitInboundOpen::Abort("JIT channel funding exceeds receiver maximum");
        }
        JitInboundOpen::Accept
    }

    pub(crate) fn open_id(&self, peer: &Pubkey) -> Option<Hash256> {
        self.opens_in_flight.get(peer).copied()
    }

    pub(crate) fn open_payment(&self, peer: &Pubkey) -> Option<Hash256> {
        self.open_for.get(peer).copied()
    }

    pub(crate) fn has_open(&self, peer: &Pubkey) -> bool {
        self.opens_in_flight.contains_key(peer)
    }

    pub(crate) fn opens_in_flight_count(&self) -> usize {
        self.opens_in_flight.len()
    }

    pub(crate) fn replace_open_id(&mut self, old: Hash256, new: Hash256) {
        if let Some(peer) = self
            .opens_in_flight
            .iter()
            .find_map(|(peer, id)| (*id == old).then_some(*peer))
        {
            self.opens_in_flight.insert(peer, new);
        }
        if let Some(reservation) = self.reserved.remove(&old) {
            self.reserved.insert(new, reservation);
        }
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
        self.reserved
            .get(&channel_id)
            .is_none_or(|(_, owner)| *owner == payment_hash)
    }

    pub(crate) fn snapshot(&self) -> PersistedJit {
        let mut opens = Vec::new();
        for (peer, channel_id) in &self.opens_in_flight {
            let Some(payment_hash) = self.open_for.get(peer) else {
                continue;
            };
            opens.push(PersistedJitOpen {
                peer: *peer,
                channel_id: *channel_id,
                payment_hash: *payment_hash,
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
        PersistedJit {
            opens,
            queued,
            reserved,
        }
    }

    pub(crate) fn record_open(&mut self, peer: Pubkey, channel_id: Hash256, payment_hash: Hash256) {
        self.opens_in_flight.insert(peer, channel_id);
        self.open_for.insert(peer, payment_hash);
        self.routing_peer.insert(payment_hash, peer);
        self.remove_queued(peer, payment_hash);
    }

    pub(crate) fn enqueue(&mut self, peer: Pubkey, payment_hash: Hash256) {
        if self.open_for.get(&peer) == Some(&payment_hash) {
            return;
        }
        let queue = self.queued.entry(peer).or_default();
        if queue.contains(&payment_hash) {
            return;
        }
        queue.push_back(payment_hash);
        self.routing_peer.insert(payment_hash, peer);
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

    pub(crate) fn take_funded_payment(&mut self, peer: &Pubkey) -> Option<Hash256> {
        self.opens_in_flight.remove(peer);
        self.open_for.remove(peer)
    }

    pub(crate) fn is_waiting(&self, payment_hash: Hash256) -> bool {
        self.open_for
            .values()
            .any(|payment| *payment == payment_hash)
            || self
                .queued
                .values()
                .any(|queue| queue.contains(&payment_hash))
    }

    pub(crate) fn peer_for_payment(&self, payment_hash: Hash256) -> Option<Pubkey> {
        self.routing_peer.get(&payment_hash).copied()
    }

    pub(crate) fn tracks_payment(&self, payment_hash: Hash256) -> bool {
        self.is_waiting(payment_hash)
            || self
                .reserved
                .values()
                .any(|(_, owner)| *owner == payment_hash)
    }

    pub(crate) fn detach(&mut self, payment_hash: Hash256) -> (Option<Pubkey>, Vec<Hash256>) {
        let Some(peer) = self.routing_peer.remove(&payment_hash) else {
            return (None, Vec::new());
        };
        self.remove_queued(peer, payment_hash);
        let mut abandon = Vec::new();
        if self.open_for.get(&peer) == Some(&payment_hash) {
            self.open_for.remove(&peer);
            if let Some(channel_id) = self.opens_in_flight.remove(&peer) {
                abandon.push(channel_id);
            }
        }
        (Some(peer), abandon)
    }

    pub(crate) fn take_failed_open(&mut self, channel_id: Hash256) -> Option<Hash256> {
        let peer = self
            .opens_in_flight
            .iter()
            .find_map(|(peer, id)| (*id == channel_id).then_some(*peer))?;
        self.opens_in_flight.remove(&peer);
        self.open_for.remove(&peer)
    }

    pub(crate) fn take_peer(&mut self, peer: &Pubkey) -> (Option<Hash256>, Vec<Hash256>) {
        let channel_id = self.opens_in_flight.remove(peer);
        let mut payments = Vec::new();
        if let Some(payment) = self.open_for.remove(peer) {
            self.routing_peer.remove(&payment);
            payments.push(payment);
        }
        if let Some(queue) = self.queued.remove(peer) {
            for payment in queue {
                self.routing_peer.remove(&payment);
                if !payments.contains(&payment) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fiber::config::JitChannelConfig;
    use crate::fiber::types::{JitChannelRegister, OpenChannelV2};
    use crate::{gen_rand_fiber_private_key, gen_rand_fiber_public_key};
    use ckb_types::packed::Script;
    use ckb_types::prelude::{Builder, Entity, Pack};
    use fiber_types::{ChannelFlags, Hash256, Pubkey};
    use musig2::SecNonce;

    fn register(open_fee: u128) -> JitChannelRegister {
        JitChannelRegister {
            funding_udt_type_script: None,
            max_amount: u128::MAX,
            open_fee,
        }
    }

    fn capped_session(peer: Pubkey) -> JitSession {
        JitSession::new(JitChannelConfig {
            lsp_pubkey: Some(peer),
            max_amount: Some(u128::MAX),
            max_open_fee: Some(u128::MAX),
            ..JitChannelConfig::default()
        })
    }

    #[test]
    fn funding_keeps_spare_inbound_inside_the_cap() {
        assert_eq!(jit_channel_funding_amount(100, 99, 0, 1_000), Ok(199));
        assert_eq!(jit_channel_funding_amount(100, 99, 500, 1_000), Ok(699));
        assert_eq!(jit_channel_funding_amount(100, 99, 5_000, 1_000), Ok(1_000));
        assert_eq!(
            jit_channel_funding_amount(900, 200, 500, 1_000),
            Err("JIT funding amount exceeds maximum")
        );
        assert_eq!(
            jit_channel_funding_amount(u128::MAX, 1, 0, u128::MAX),
            Err("JIT funding amount overflows")
        );
    }

    #[test]
    fn inbound_cushion_stays_inside_the_registered_maximum() {
        let peer = gen_rand_fiber_public_key();
        let mut session = JitSession::new(JitChannelConfig {
            inbound_cushion: 50,
            ..JitChannelConfig::default()
        });
        session.insert_registration(
            peer,
            JitChannelRegister {
                funding_udt_type_script: None,
                max_amount: 100,
                open_fee: 0,
            },
        );
        assert_eq!(session.inbound_cushion_within_registration(&peer, 100), 0);
        assert_eq!(session.inbound_cushion_within_registration(&peer, 80), 20);
        assert_eq!(session.inbound_cushion_within_registration(&peer, 40), 50);

        let reserved = 10;
        let cushion = session.inbound_cushion_within_registration(&peer, 80);
        let total = jit_channel_funding_amount(80, reserved, cushion, 1_000).unwrap();
        let inbound = total - reserved;
        assert!(inbound <= 100);
        assert_eq!(inbound, 100);

        let udt_peer = gen_rand_fiber_public_key();
        session.insert_registration(
            udt_peer,
            JitChannelRegister {
                funding_udt_type_script: Some(Script::default()),
                max_amount: 100,
                open_fee: 0,
            },
        );
        assert_eq!(
            session.inbound_cushion_within_registration(&udt_peer, 40),
            0
        );
    }

    #[test]
    fn lsp_ack_keeps_the_first_open_fee() {
        let peer = gen_rand_fiber_public_key();
        let mut session = capped_session(peer);
        assert!(session.accept_lsp(peer, &register(100)));
        assert_eq!(session.lsp_open_fee(), Some(100));
        assert!(!session.accept_lsp(peer, &register(500)));
        assert_eq!(session.lsp_open_fee(), Some(100));
        assert!(session.accept_lsp(peer, &register(100)));
        session.clear_session(peer);
        assert!(session.lsp_open_fee().is_none());
        assert!(session.accept_lsp(peer, &register(500)));
        assert_eq!(session.lsp_open_fee(), Some(500));
    }

    #[test]
    fn lsp_ack_rejects_an_open_fee_above_the_receiver_maximum() {
        let peer = gen_rand_fiber_public_key();
        let mut session = JitSession::new(JitChannelConfig {
            lsp_pubkey: Some(peer),
            max_amount: Some(u128::MAX),
            max_open_fee: Some(100),
            ..JitChannelConfig::default()
        });
        assert!(!session.accept_lsp(peer, &register(101)));
        assert!(session.lsp_open_fee().is_none());
        assert!(session.accept_lsp(peer, &register(100)));
        assert_eq!(session.lsp_open_fee(), Some(100));
    }

    fn inbound_open(amount: u128, flags: ChannelFlags, udt: bool) -> OpenChannelV2 {
        let nonce = SecNonce::build(gen_rand_fiber_private_key().as_ref())
            .build()
            .public_nonce();
        OpenChannelV2 {
            chain_hash: Hash256::default(),
            channel_id: Hash256::default(),
            funding_udt_type_script: udt.then(Script::default),
            funding_amount: amount,
            shutdown_script: Script::default(),
            reserved_ckb_amount: 0,
            funding_fee_rate: 0,
            commitment_fee_rate: 0,
            commitment_delay_epoch: 0,
            max_tlc_value_in_flight: 0,
            max_tlc_number_in_flight: 0,
            funding_pubkey: gen_rand_fiber_public_key(),
            tlc_basepoint: gen_rand_fiber_public_key(),
            first_per_commitment_point: gen_rand_fiber_public_key(),
            second_per_commitment_point: gen_rand_fiber_public_key(),
            channel_announcement_nonce: None,
            initial_commitment_nonce: nonce,
            channel_flags: flags,
            channel_features: 1,
        }
    }

    #[test]
    fn classify_open_aborts_public_udt_and_uncapped_opens() {
        let peer = gen_rand_fiber_public_key();
        let mut session = capped_session(peer);
        assert!(session.accept_lsp(peer, &register(0)));
        let private = inbound_open(50, ChannelFlags::empty(), false);
        assert!(matches!(
            session.classify_open(peer, &private, false),
            JitInboundOpen::Accept
        ));

        let public = inbound_open(50, ChannelFlags::PUBLIC, false);
        assert!(matches!(
            session.classify_open(peer, &public, false),
            JitInboundOpen::Abort(_)
        ));
        let udt = inbound_open(50, ChannelFlags::empty(), true);
        assert!(matches!(
            session.classify_open(peer, &udt, false),
            JitInboundOpen::Abort(_)
        ));
        let one_way = inbound_open(50, ChannelFlags::ONE_WAY, false);
        assert!(matches!(
            session.classify_open(peer, &one_way, false),
            JitInboundOpen::Abort(_)
        ));
        let external = inbound_open(50, ChannelFlags::EXTERNAL_FUNDING, false);
        assert!(matches!(
            session.classify_open(peer, &external, false),
            JitInboundOpen::Abort(_)
        ));
        let zero = inbound_open(0, ChannelFlags::empty(), false);
        assert!(matches!(
            session.classify_open(peer, &zero, false),
            JitInboundOpen::Abort(_)
        ));

        let mut uncapped = JitSession::new(JitChannelConfig {
            lsp_pubkey: Some(peer),
            max_open_fee: Some(0),
            ..JitChannelConfig::default()
        });
        assert!(uncapped.accept_lsp(
            peer,
            &JitChannelRegister {
                funding_udt_type_script: None,
                max_amount: 0,
                open_fee: 0,
            }
        ));
        assert!(matches!(
            uncapped.classify_open(peer, &private, false),
            JitInboundOpen::Abort(_)
        ));
    }

    #[test]
    fn udt_ack_requires_the_registered_script_and_zero_fee() {
        let peer = gen_rand_fiber_public_key();
        let script = Script::default();
        let config = JitChannelConfig {
            lsp_pubkey: Some(peer),
            max_amount: Some(1_000),
            max_open_fee: Some(u128::MAX),
            udt_type_script: Some(script.clone()),
            ..JitChannelConfig::default()
        };
        let ack = JitChannelRegister {
            funding_udt_type_script: Some(script),
            max_amount: 1_000,
            open_fee: 0,
        };
        let mut session = JitSession::new(config.clone());
        assert!(session.accept_lsp(peer, &ack));
        assert_eq!(session.lsp_open_fee(), Some(0));

        let mut priced = ack.clone();
        priced.open_fee = 1;
        let mut session = JitSession::new(config.clone());
        assert!(!session.accept_lsp(peer, &priced));
        assert!(session.lsp_open_fee().is_none());

        let mut ckb = ack.clone();
        ckb.funding_udt_type_script = None;
        let mut session = JitSession::new(config);
        assert!(!session.accept_lsp(peer, &ckb));
        assert!(session.lsp_open_fee().is_none());
    }

    #[test]
    fn classify_open_accepts_only_the_registered_udt() {
        let peer = gen_rand_fiber_public_key();
        let script = Script::default();
        let mut session = JitSession::new(JitChannelConfig {
            lsp_pubkey: Some(peer),
            max_amount: Some(100),
            max_open_fee: Some(0),
            udt_type_script: Some(script.clone()),
            ..JitChannelConfig::default()
        });
        assert!(session.accept_lsp(
            peer,
            &JitChannelRegister {
                funding_udt_type_script: Some(script),
                max_amount: 100,
                open_fee: 0,
            }
        ));

        let matching = inbound_open(50, ChannelFlags::empty(), true);
        assert!(matches!(
            session.classify_open(peer, &matching, false),
            JitInboundOpen::Accept
        ));
        assert!(matches!(
            session.classify_open(peer, &inbound_open(50, ChannelFlags::empty(), false), false),
            JitInboundOpen::Abort(_)
        ));
        let mut other_script = inbound_open(50, ChannelFlags::empty(), true);
        other_script.funding_udt_type_script =
            Some(Script::new_builder().args([1u8].pack()).build());
        assert!(matches!(
            session.classify_open(peer, &other_script, false),
            JitInboundOpen::Abort(_)
        ));
        assert!(matches!(
            session.classify_open(peer, &inbound_open(50, ChannelFlags::PUBLIC, true), false),
            JitInboundOpen::Abort(_)
        ));
        assert!(matches!(
            session.classify_open(peer, &inbound_open(50, ChannelFlags::ONE_WAY, true), false),
            JitInboundOpen::Abort(_)
        ));
        assert!(matches!(
            session.classify_open(
                peer,
                &inbound_open(50, ChannelFlags::EXTERNAL_FUNDING, true),
                false
            ),
            JitInboundOpen::Abort(_)
        ));
        assert!(matches!(
            session.classify_open(peer, &inbound_open(101, ChannelFlags::empty(), true), false),
            JitInboundOpen::Abort(_)
        ));
        assert!(matches!(
            session.classify_open(peer, &inbound_open(0, ChannelFlags::empty(), true), false),
            JitInboundOpen::Abort(_)
        ));
    }

    #[test]
    fn one_open_does_not_cover_a_later_payment() {
        let peer = gen_rand_fiber_public_key();
        let mut session = JitSession::new(JitChannelConfig::default());
        let first = Hash256::default();
        let second = Hash256::from([1u8; 32]);
        let channel_id = Hash256::from([2u8; 32]);

        session.record_open(peer, channel_id, first);
        session.enqueue(peer, second);
        assert!(session.is_waiting(first));
        assert!(session.is_waiting(second));
        assert_eq!(session.front_queued(&peer), Some(second));

        assert_eq!(session.take_funded_payment(&peer), Some(first));
        assert!(!session.has_open(&peer));
        assert!(!session.is_waiting(first));
        assert_eq!(session.front_queued(&peer), Some(second));

        session.record_open(peer, channel_id, first);
        session.enqueue(peer, second);
        let (detached_peer, abandon) = session.detach(first);
        assert_eq!(detached_peer, Some(peer));
        assert_eq!(abandon, vec![channel_id]);
        assert!(!session.has_open(&peer));
        assert_eq!(session.front_queued(&peer), Some(second));
        assert!(session.is_waiting(second));
    }

    #[test]
    fn reserved_channel_stays_with_its_payment_across_snapshot() {
        let peer = gen_rand_fiber_public_key();
        let mut session = JitSession::new(JitChannelConfig::default());
        let first = Hash256::default();
        let second = Hash256::from([1u8; 32]);
        let channel_id = Hash256::from([2u8; 32]);

        session.record_open(peer, channel_id, first);
        session.enqueue(peer, second);
        let saved = session.snapshot();
        assert_eq!(saved.opens.len(), 1);
        assert_eq!(saved.queued.len(), 1);
        assert_eq!(saved.queued[0].payments, vec![second]);

        session.reserve_channel(peer, channel_id, first);
        assert!(session.allows_channel_for_payment(channel_id, first));
        assert!(!session.allows_channel_for_payment(channel_id, second));
        let queued = session.take_queued(&peer);
        assert_eq!(queued, vec![second]);
        assert!(session.has_open(&peer));

        let mut restored = JitSession::new(JitChannelConfig::default());
        let saved = session.snapshot();
        for open in saved.opens {
            restored.record_open(open.peer, open.channel_id, open.payment_hash);
        }
        for reservation in &saved.reserved {
            restored.reserve_channel(
                reservation.peer,
                reservation.channel_id,
                reservation.payment_hash,
            );
        }
        assert!(restored.has_open(&peer));
        assert!(restored.allows_channel_for_payment(channel_id, first));
        assert!(!restored.allows_channel_for_payment(channel_id, second));
    }

    #[test]
    fn ready_reservation_keeps_a_different_in_flight_open() {
        let peer = gen_rand_fiber_public_key();
        let mut session = JitSession::new(JitChannelConfig::default());
        let reserved_payment = Hash256::from([1u8; 32]);
        let opening_payment = Hash256::from([2u8; 32]);
        let reserved_channel = Hash256::from([3u8; 32]);
        let opening_channel = Hash256::from([4u8; 32]);

        session.record_open(peer, opening_channel, opening_payment);
        session.restore_ready_channel(peer, reserved_channel, reserved_payment, false);

        assert_eq!(session.open_id(&peer), Some(opening_channel));
        assert_eq!(session.open_payment(&peer), Some(opening_payment));
        assert!(session.allows_channel_for_payment(reserved_channel, reserved_payment));
        assert!(!session.allows_channel_for_payment(reserved_channel, opening_payment));
        assert_eq!(
            session.take_restored_forward(reserved_channel),
            Some(reserved_payment)
        );
        assert!(session.take_restored_forward(reserved_channel).is_none());
    }

    #[test]
    fn lone_ready_reservation_claims_the_open_slot() {
        let peer = gen_rand_fiber_public_key();
        let mut session = JitSession::new(JitChannelConfig::default());
        let payment = Hash256::from([1u8; 32]);
        let channel_id = Hash256::from([3u8; 32]);

        session.restore_ready_channel(peer, channel_id, payment, false);

        assert_eq!(session.open_id(&peer), Some(channel_id));
        assert_eq!(session.open_payment(&peer), Some(payment));
        assert!(session.allows_channel_for_payment(channel_id, payment));
        assert!(session.restored_forward_channels(&peer).is_empty());
    }

    #[test]
    fn existing_channel_wait_is_listed_for_its_peer() {
        let peer = gen_rand_fiber_public_key();
        let other = gen_rand_fiber_public_key();
        let mut session = JitSession::new(JitChannelConfig::default());
        let payment_hash = Hash256::from([4u8; 32]);
        session.wait_for_existing_channel(payment_hash, peer);
        assert_eq!(session.waiting_existing_for_peer(&peer), vec![payment_hash]);
        assert!(session.waiting_existing_for_peer(&other).is_empty());
        session.forget_direct_retry(payment_hash);
        assert!(session.waiting_existing_for_peer(&peer).is_empty());
    }
}
