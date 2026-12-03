use std::collections::BTreeSet;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use fnn::fiber::channel::ChannelActorStateStore;
use fnn::fiber::config::DEFAULT_HOLD_TLC_TIMEOUT;
use fnn::fiber::graph::NetworkGraphStateStore;
use fnn::fiber::network::SendPaymentResponse;
use fnn::fiber::payment::{PaymentSessionExt, SendPaymentCommand};
use fnn::fiber::{
    FiberActorCommand, Hash256, HashAlgorithm, PaymentSession, PaymentStatus, Privkey,
};
use fnn::invoice::{CkbInvoiceStatus, Currency, InvoiceBuilder, InvoiceStore};
use fnn::simulation;
use rand::{Rng, SeedableRng, rngs::StdRng};
use secp256k1::SECP256K1;
use tokio::sync::oneshot;

use crate::host::NAMES;

use super::{
    Driver, FUNDING_AMOUNT, PHASE_TICKS, TICK,
    faults::{FaultWindow, schedule_fault_windows},
    funding::Edge,
};

mod ledger;
pub(super) mod random;
#[cfg(test)]
mod random_tests;
use ledger::Ledger;

const RELAY_FEE_PPM: u128 = 1_000;
const MPP_AMOUNT: u128 = FUNDING_AMOUNT * 6 / 5;
const MAX_ONCHAIN_DRAIN_MS: u128 = 2_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Direct,
    Multihop,
    Mpp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HoldAction {
    Settle,
    Cancel,
    Expire,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HoldPlan {
    action: HoldAction,
    delay_ticks: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HoldState {
    None,
    WaitingReceived,
    TriggeredAt(usize),
    Dispatched(usize),
}

struct Order {
    tick: usize,
    from: usize,
    to: usize,
    kind: Kind,
    amount: u128,
    amountless: bool,
    hold: Option<HoldPlan>,
}

struct Payment {
    order: Order,
    hash: Hash256,
    preimage: Option<Hash256>,
    invoice: String,
    admission: Admission,
    hold_state: HoldState,
}

enum Admission {
    Scheduled,
    Submitted(oneshot::Receiver<Result<SendPaymentResponse, String>>),
    Accepted,
    Rejected,
    ReplyLost,
}

struct WaveResult {
    peak: usize,
    fault_overlapped_payment: bool,
}

impl Driver {
    pub(super) fn swarm(&mut self, seed: u64, links: &[(usize, usize)]) -> Result<()> {
        let edges = links
            .iter()
            .map(|&(from, to)| self.public_edge(from, to, FUNDING_AMOUNT, RELAY_FEE_PPM))
            .collect::<Result<Vec<_>>>()?;
        self.step()?;
        simulation::observe_tlc_settlements();
        let mut ledger = Ledger::new(&edges);
        let mut workload = StdRng::seed_from_u64(seed ^ 0x0073_776f_726b);
        let mut faults = StdRng::seed_from_u64(seed ^ 0x0073_6661_756c);
        let mut invoices = StdRng::seed_from_u64(seed ^ 0x0073_696e_766f);

        let baseline = [
            order(0, 0, Kind::Mpp, MPP_AMOUNT),
            order(0, 3, Kind::Mpp, MPP_AMOUNT),
            order(0, 1, Kind::Multihop, 100_000),
            order(0, 2, Kind::Multihop, 100_000),
        ];
        let mut payments = self.prepare_payments(baseline, &mut invoices, &mut ledger)?;
        let baseline = self.drive_payment_wave("baseline", &mut payments, &mut [], &mut ledger)?;
        ensure!(
            baseline.peak >= 2,
            "baseline never had concurrent payments in flight"
        );
        ledger.check_payments(self, &payments, true)?;

        let mut stress = vec![
            order(0, 0, Kind::Mpp, MPP_AMOUNT),
            order(0, 3, Kind::Mpp, MPP_AMOUNT),
            order(0, 1, Kind::Multihop, 100_000),
            order(0, 2, Kind::Multihop, 100_000),
        ];
        for tick in 1..=6 {
            let from = workload.random_range(0..self.runtime.peers.len());
            let kind = [Kind::Direct, Kind::Multihop, Kind::Mpp][workload.random_range(0..3)];
            let amount = if kind == Kind::Mpp {
                MPP_AMOUNT
            } else {
                workload.random_range(100_000..1_000_000)
            };
            stress.push(order(
                workload.random_range(tick * 2..=tick * 2 + 1),
                from,
                kind,
                amount,
            ));
        }
        let mut stress = self.prepare_payments(stress, &mut invoices, &mut ledger)?;
        let mut windows = schedule_fault_windows(&mut faults, links, self.runtime.peers.len(), 100);
        let wave =
            self.drive_payment_wave("fault workload", &mut stress, &mut windows, &mut ledger)?;
        ensure!(
            wave.fault_overlapped_payment,
            "no scheduled fault overlapped an in-flight payment"
        );
        ledger.check_payments(self, &stress, false)?;

        // Advance past PaymentHistory's 60s DEFAULT_MIN_FAIL_RELAX_INTERVAL so routes
        // penalized during the fault wave are eligible again for healthy recovery probes.
        self.advance_clock_by(61_000);
        let probes = [
            order(0, 0, Kind::Direct, 10_000),
            order(0, 3, Kind::Direct, 10_000),
            order(0, 1, Kind::Multihop, 10_000),
            order(0, 2, Kind::Multihop, 10_000),
        ];
        let mut probes = self.prepare_payments(probes, &mut invoices, &mut ledger)?;
        self.drive_payment_wave("recovery probes", &mut probes, &mut [], &mut ledger)?;
        ledger.check_payments(self, &probes, true)?;
        ledger.check_consumed()?;
        self.runtime
            .note("swarm reconciled all payments, TLC fulfillments and channels");
        Ok(())
    }

    fn prepare_payments(
        &mut self,
        orders: impl IntoIterator<Item = Order>,
        invoices: &mut StdRng,
        ledger: &mut Ledger<'_>,
    ) -> Result<Vec<Payment>> {
        let mut payments = Vec::new();
        for order in orders {
            if self.chaos.is_some() && !self.runtime.node_available(order.to) {
                self.until("payee online while preparing workload", |s| {
                    Ok(s.runtime.node_available(order.to).then_some(()))
                })?;
            }
            let preimage = Hash256::from(invoices.random::<[u8; 32]>());
            let key = Privkey::from([(order.to + 1) as u8; 32]);
            let is_manual_hold = order.hold.is_some();
            if order.amountless {
                self.coverage.hit("chaos_wave_amountless_invoice");
                if order.kind == Kind::Mpp {
                    self.coverage.hit("chaos_wave_amountless_mpp_invoice");
                }
            }
            let mut builder = InvoiceBuilder::new(Currency::Fibd)
                .amount((!order.amountless).then_some(order.amount))
                .payment_secret(Hash256::from(invoices.random::<[u8; 32]>()))
                .payee_pub_key(self.runtime.peers[order.to].into())
                .allow_mpp(order.kind == Kind::Mpp);
            builder = if is_manual_hold {
                let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
                builder.payment_hash(payment_hash)
            } else {
                builder.payment_preimage(preimage)
            };
            let invoice = builder
                .build_with_sign(|message| SECP256K1.sign_ecdsa_recoverable(message, &key.0))?;
            let hash = *invoice.payment_hash();
            self.runtime.nodes.borrow()[order.to]
                .node
                .as_ref()
                .context("payee offline while preparing workload")?
                .store
                .insert_invoice(invoice.clone(), (!is_manual_hold).then_some(preimage))?;
            ledger.register(hash, order.from, order.to, order.amount)?;
            payments.push(Payment {
                order,
                hash,
                preimage: is_manual_hold.then_some(preimage),
                invoice: invoice.to_string(),
                admission: Admission::Scheduled,
                hold_state: if is_manual_hold {
                    HoldState::WaitingReceived
                } else {
                    HoldState::None
                },
            });
        }
        Ok(payments)
    }

    fn drive_payment_wave(
        &mut self,
        phase: &str,
        payments: &mut [Payment],
        faults: &mut [FaultWindow],
        ledger: &mut Ledger<'_>,
    ) -> Result<WaveResult> {
        self.runtime.note(format_args!("swarm {phase} starts"));
        let last_fault = faults
            .iter()
            .map(|window| window.end)
            .max()
            .unwrap_or_default();
        // A partial MPP or expiring manual hold may legitimately hold funds until the
        // protocol timer expires, even in a wave with zero injected fault windows.
        let has_mpp = payments.iter().any(|p| p.order.kind == Kind::Mpp);
        let has_hold = payments.iter().any(|p| p.order.hold.is_some());
        let budget = TICK * PHASE_TICKS as u32
            + if faults.is_empty() && self.chaos.is_none() && !has_mpp && !has_hold {
                Duration::ZERO
            } else {
                Duration::from_millis(DEFAULT_HOLD_TLC_TIMEOUT)
            };
        let last_order = payments
            .iter()
            .map(|p| p.order.tick)
            .max()
            .unwrap_or_default();
        let mut max_ticks = last_order + (budget.as_millis() / TICK.as_millis()) as usize;
        let hard_max_ticks = last_order + (MAX_ONCHAIN_DRAIN_MS / TICK.as_millis()) as usize;
        let mut last_onchain_state = (0usize, usize::MAX, false);
        let mut nudged_final_delay = false;
        let mut peak = 0;
        let mut faults_during_payment = false;
        let mut completed = vec![false; payments.len()];
        let mut tick = 0;
        let mut quiet_ticks = 0usize;
        let mut last_progress_sig = (0usize, 0usize, 0usize, 0usize, (0usize, usize::MAX, false));
        const QUIET_FAST_FORWARD_TICKS: usize = 400;
        while tick < max_ticks {
            for window in faults.iter_mut() {
                window.advance(tick, &mut self.runtime, &self.coverage)?;
            }
            for payment in payments.iter_mut() {
                let order = &payment.order;
                if matches!(payment.admission, Admission::Scheduled)
                    && tick >= order.tick
                    && self.runtime.node_available(order.from)
                {
                    let reply = self.runtime.request(order.from, |reply| {
                        FiberActorCommand::SendPayment(
                            SendPaymentCommand {
                                invoice: Some(payment.invoice.clone()),
                                amount: order.amountless.then_some(order.amount),
                                max_parts: Some(if order.kind == Kind::Mpp { 2 } else { 1 }),
                                max_fee_rate: Some(5),
                                ..Default::default()
                            },
                            reply,
                        )
                    })?;
                    payment.admission = Admission::Submitted(reply);
                    self.runtime.note(format_args!(
                        "swarm submit {:?} {}->{} amount={} amountless={} hash={} hold={:?}",
                        order.kind,
                        NAMES[order.from],
                        NAMES[order.to],
                        order.amount,
                        order.amountless,
                        payment.hash,
                        order.hold.map(|h| h.action)
                    ));
                }
                if let Some(plan) = order.hold {
                    if self.runtime.node_available(order.to) {
                        let inv_status = self
                            .runtime
                            .store(order.to)
                            .ok()
                            .and_then(|store| store.get_invoice_status(&payment.hash));
                        if inv_status == Some(CkbInvoiceStatus::Received) {
                            match payment.hold_state {
                                HoldState::WaitingReceived => {
                                    payment.hold_state =
                                        HoldState::TriggeredAt(tick + plan.delay_ticks);
                                }
                                HoldState::TriggeredAt(target) if tick >= target => {
                                    match plan.action {
                                        HoldAction::Settle => {
                                            if let Some(preimage) = payment.preimage {
                                                let _ = self.runtime.request(order.to, |reply| {
                                                    FiberActorCommand::SettleInvoice(
                                                        payment.hash,
                                                        preimage,
                                                        reply,
                                                    )
                                                });
                                                self.coverage.hit("chaos_wave_manual_hold_settle");
                                            }
                                        }
                                        HoldAction::Cancel => {
                                            let _ = self.runtime.request(order.to, |reply| {
                                                FiberActorCommand::CancelInvoice(
                                                    payment.hash,
                                                    reply,
                                                )
                                            });
                                            self.coverage.hit("chaos_wave_manual_hold_cancel");
                                        }
                                        HoldAction::Expire => {
                                            self.coverage.hit("chaos_wave_manual_hold_expire");
                                            if order.amountless {
                                                self.coverage
                                                    .hit("chaos_wave_amountless_hold_expire");
                                            }
                                        }
                                    }
                                    payment.hold_state = HoldState::Dispatched(tick);
                                }
                                HoldState::Dispatched(sent_at)
                                    if plan.action != HoldAction::Expire
                                        && tick >= sent_at + 40 =>
                                {
                                    // Retry if the payee crashed while the command was in flight.
                                    match plan.action {
                                        HoldAction::Settle => {
                                            if let Some(preimage) = payment.preimage {
                                                let _ = self.runtime.request(order.to, |reply| {
                                                    FiberActorCommand::SettleInvoice(
                                                        payment.hash,
                                                        preimage,
                                                        reply,
                                                    )
                                                });
                                            }
                                        }
                                        HoldAction::Cancel => {
                                            let _ = self.runtime.request(order.to, |reply| {
                                                FiberActorCommand::CancelInvoice(
                                                    payment.hash,
                                                    reply,
                                                )
                                            });
                                        }
                                        HoldAction::Expire => {}
                                    }
                                    payment.hold_state = HoldState::Dispatched(tick);
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            self.step()?;
            if self.runtime.watchtowers.is_some()
                && self.runtime.elapsed().as_millis().is_multiple_of(250)
            {
                self.scan_onchain(ledger.onchain_endpoints(self))?;
            }
            ledger.observe(self)?;

            let mut in_flight = 0;
            let mut pending = 0;
            let mut relays = BTreeSet::new();
            for (payment, completed) in payments.iter_mut().zip(&mut completed) {
                if *completed {
                    continue;
                }
                if let Admission::Submitted(reply) = &mut payment.admission {
                    match reply.try_recv() {
                        Ok(Ok(result)) => {
                            ensure!(
                                result.payment_hash == payment.hash,
                                "payment admission changed hash"
                            );
                            payment.admission = Admission::Accepted;
                        }
                        Ok(Err(_)) => payment.admission = Admission::Rejected,
                        Err(oneshot::error::TryRecvError::Closed) => {
                            payment.admission = Admission::ReplyLost
                        }
                        Err(oneshot::error::TryRecvError::Empty) => {}
                    }
                }
                let session = self.swarm_session(payment);
                let active = session
                    .as_ref()
                    .is_some_and(|session| session.attempts().any(|attempt| attempt.is_inflight()));
                if let Some(session) = session.as_ref().filter(|_| self.chaos.is_some()) {
                    for attempt in session.attempts().filter(|attempt| attempt.is_inflight()) {
                        let hops = &attempt.route.nodes;
                        for hop in hops.iter().skip(1).take(hops.len().saturating_sub(2)) {
                            if let Some(node) = self
                                .runtime
                                .peers
                                .iter()
                                .position(|peer| *peer == hop.pubkey)
                            {
                                relays.insert(node);
                            }
                        }
                    }
                }
                in_flight += usize::from(active);
                let reply_pending = matches!(
                    payment.admission,
                    Admission::Scheduled | Admission::Submitted(_)
                );
                let status_pending = match session {
                    Some(session) => !self.swarm_status(payment, &session)?.is_final(),
                    None => matches!(payment.admission, Admission::Accepted),
                };
                let unfinished = reply_pending || status_pending;
                pending += usize::from(unfinished);
                *completed =
                    !unfinished && !active && self.runtime.node_available(payment.order.from);
            }
            peak = peak.max(in_flight);
            let (chaos_active, chaos_drained) =
                self.chaos.as_mut().map_or((false, true), |chaos| {
                    chaos.set_relays(relays);
                    (
                        chaos.fault_active(),
                        chaos.quiescent(self.runtime.elapsed()),
                    )
                });
            if in_flight > 0 && (chaos_active || faults.iter().any(FaultWindow::is_active)) {
                faults_during_payment = true;
            }
            if tick >= last_fault
                && chaos_drained
                && pending == 0
                && in_flight == 0
                && ledger.channels_drained(self)
            {
                for node in 0..self.runtime.peers.len() {
                    self.wait_payment_actor(node)?;
                }
                ledger.observe_full(self)?;
                self.runtime.note(format_args!(
                    "swarm {phase} drained peak_inflight={peak} faults_during_payment={faults_during_payment}"
                ));
                return Ok(WaveResult {
                    peak,
                    fault_overlapped_payment: faults_during_payment,
                });
            }
            let completed_count = completed.iter().filter(|&&done| done).count();
            let onchain_sig = if self.runtime.watchtowers.is_some() {
                self.onchain_drain_state()
            } else {
                (0, 0, false)
            };
            let progress_sig = (
                completed_count,
                pending,
                in_flight,
                ledger.fulfillment_count(),
                onchain_sig,
            );
            if tick >= last_fault && tick >= last_order && chaos_drained {
                if progress_sig != last_progress_sig {
                    last_progress_sig = progress_sig;
                    quiet_ticks = 0;
                } else {
                    quiet_ticks += 1;
                }
            } else {
                last_progress_sig = progress_sig;
                quiet_ticks = 0;
            }
            let hold_action_pending = payments
                .iter()
                .any(|p| matches!(p.hold_state, HoldState::TriggeredAt(_)));
            let non_hold_pending = payments
                .iter()
                .zip(&completed)
                .any(|(p, &done)| !done && p.order.hold.is_none() && p.order.kind != Kind::Mpp);
            tick += 1;
            let quiet_hold_ready = quiet_ticks >= QUIET_FAST_FORWARD_TICKS
                && !hold_action_pending
                && !non_hold_pending
                && !onchain_sig.2;
            let quiet_onchain_ready =
                quiet_ticks >= QUIET_FAST_FORWARD_TICKS && !hold_action_pending && onchain_sig.2;
            if (tick == max_ticks || quiet_hold_ready || quiet_onchain_ready)
                && tick >= last_fault
                && chaos_drained
                && max_ticks < hard_max_ticks
            {
                if (tick == max_ticks || quiet_hold_ready)
                    && self.next_pending_hold_expire_at(payments).is_some()
                {
                    if let Some(target_ms) = self.next_pending_hold_expire_at(payments) {
                        self.advance_clock_past(target_ms);
                        quiet_ticks = 0;
                        max_ticks = max_ticks.max((tick + PHASE_TICKS).min(hard_max_ticks));
                        self.runtime.note(format_args!(
                            "swarm {phase} fast-forwarding virtual clock to {target_ms} for pending hold TLC timeout"
                        ));
                    }
                } else if (tick == max_ticks || quiet_hold_ready)
                    && self.next_expiring_hold_tlc_target(payments).is_some()
                {
                    if let Some(target_ms) = self.next_expiring_hold_tlc_target(payments) {
                        self.advance_clock_past(target_ms);
                        self.trigger_channel_maintenance(0..self.runtime.peers.len())?;
                        quiet_ticks = 0;
                        max_ticks = max_ticks.max((tick + PHASE_TICKS).min(hard_max_ticks));
                        self.runtime.note(format_args!(
                            "swarm {phase} fast-forwarding virtual clock to {target_ms} for HoldAction::Expire"
                        ));
                    }
                } else if self.runtime.watchtowers.is_some() {
                    if let Some(expiry) = ledger.next_onchain_expiry(self) {
                        // The fault schedule uses Turmoil elapsed time. Only the Unix clock
                        // shared by Fiber and the synthetic CKB advances between faults.
                        last_onchain_state = self.onchain_drain_state();
                        nudged_final_delay = false;
                        self.advance_clock_past(expiry);
                        quiet_ticks = 0;
                        max_ticks = max_ticks.max((tick + PHASE_TICKS).min(hard_max_ticks));
                    } else if tick == max_ticks {
                        let current = self.onchain_drain_state();
                        if current.0 > last_onchain_state.0
                            || (current.2 && current.1 < last_onchain_state.1)
                        {
                            last_onchain_state = current;
                            nudged_final_delay = false;
                            max_ticks = (max_ticks + PHASE_TICKS).min(hard_max_ticks);
                            self.runtime.note(format_args!(
                                "swarm {phase} extending drain budget on on-chain progress settlements={} unresolved_tlcs={}",
                                current.0, current.1
                            ));
                        } else if current.2 && !nudged_final_delay {
                            last_onchain_state = current;
                            nudged_final_delay = true;
                            self.advance_clock_past(self.clock_ms());
                            max_ticks = (max_ticks + PHASE_TICKS).min(hard_max_ticks);
                        }
                    }
                }
            }
        }
        let states: Vec<_> = payments
            .iter()
            .map(|payment| {
                let session = self.swarm_session(payment);
                let status = session.as_ref().map(|session| session.status);
                let unfinished_attempts =
                    session
                        .filter(|session| !session.status.is_final())
                        .map(|session| {
                            session
                                .attempts()
                                .map(|attempt| {
                                    (attempt.id, attempt.status, attempt.last_error.clone())
                                })
                                .collect::<Vec<_>>()
                        });
                (payment.hash, status, unfinished_attempts)
            })
            .collect();
        bail!(
            "swarm {phase} failed to drain after {} virtual ms\npayments (hash, status, attempts for non-final sessions): {states:?}\nchannels: {:#?}",
            TICK.as_millis() * (max_ticks - last_order) as u128,
            ledger.channel_diagnostics(self)
        )
    }

    fn swarm_session(&self, payment: &Payment) -> Option<PaymentSession> {
        if !self.runtime.node_available(payment.order.from) {
            return None;
        }
        self.runtime.nodes.borrow()[payment.order.from]
            .node
            .as_ref()?
            .store
            .get_payment_session(payment.hash)
    }

    fn swarm_status(&self, payment: &Payment, session: &PaymentSession) -> Result<PaymentStatus> {
        let nodes = self.runtime.nodes.borrow();
        let payer = nodes[payment.order.from]
            .node
            .as_ref()
            .context("payer offline")?;
        Ok(session.effective_status(&payer.store))
    }

    /// Snapshot on-chain drain progress across all online nodes:
    /// `(confirmed_settlement_txs, unresolved_onchain_tlcs, any_waiting_onchain_settlement)`.
    fn next_pending_hold_expire_at(&self, payments: &[Payment]) -> Option<u64> {
        let now = self.clock_ms();
        let mut target: Option<u64> = None;
        for payment in payments {
            let Ok(store) = self.runtime.store(payment.order.to) else {
                continue;
            };
            // Only fast-forward `DEFAULT_HOLD_TLC_TIMEOUT` for holds on non-Received invoices
            // (e.g. late-arriving partial MPP shards). Received manual holds ignore
            // `hold.expire_at` and are handled by `next_expiring_hold_tlc_target`.
            if store.get_invoice_status(&payment.hash) == Some(CkbInvoiceStatus::Received) {
                continue;
            }
            for hold in store.get_payment_hold_tlcs(payment.hash) {
                if hold.hold_expire_at > now {
                    target = Some(
                        target.map_or(hold.hold_expire_at, |cur| cur.max(hold.hold_expire_at)),
                    );
                }
            }
        }
        target
    }

    fn next_expiring_hold_tlc_target(&self, payments: &[Payment]) -> Option<u64> {
        let now = self.clock_ms();
        let mut target: Option<u64> = None;
        for payment in payments {
            if !matches!(
                payment.order.hold,
                Some(HoldPlan {
                    action: HoldAction::Expire,
                    ..
                })
            ) {
                continue;
            }
            let Ok(store) = self.runtime.store(payment.order.to) else {
                continue;
            };
            for state in store.get_all_channel_states() {
                if !state.is_ready() {
                    continue;
                }
                // `2/3 * commitment_delay_epoch > MIN_TLC_EXPIRY_DELTA` (see `fiber/config.rs`),
                // so `tlc.expiry - MIN_TLC_EXPIRY_DELTA / 2` lands strictly inside the receiver's
                // off-chain `ExpiryTooSoon` maintenance window without crossing `tlc.expiry`
                // (where the sender would force-close).
                let half_safety = fnn::fiber::config::MIN_TLC_EXPIRY_DELTA / 2;
                for tlc in state.tlc_state.get_committed_received_tlcs() {
                    if tlc.payment_hash == payment.hash && tlc.forwarding_tlc.is_none() {
                        let wake_at = tlc.expiry.saturating_sub(half_safety);
                        if wake_at > now {
                            target = Some(target.map_or(wake_at, |cur| cur.max(wake_at)));
                        }
                    }
                }
            }
        }
        target
    }

    fn onchain_drain_state(&self) -> (usize, usize, bool) {
        let mut settled_txs = 0usize;
        let mut unresolved_tlcs = 0usize;
        let mut any_waiting = false;
        let mut seen_commitments = BTreeSet::new();
        for node in 0..self.runtime.peers.len() {
            let Ok(store) = self.runtime.store(node) else {
                continue;
            };
            for state in store.get_all_channel_states() {
                if !state.is_closed() {
                    continue;
                }
                let waiting = state.is_waiting_onchain_settlement();
                if waiting {
                    any_waiting = true;
                }
                let Some(commitment) = state.shutdown_transaction_hash.clone().map(Hash256::from)
                else {
                    continue;
                };
                if seen_commitments.insert(commitment) {
                    settled_txs += self.runtime.chain.commitment_settlements(commitment).len();
                }
                if waiting {
                    let channel_id = state.get_id();
                    if let Some(record) = store.get_shutdown_settlement_record(&channel_id) {
                        if Hash256::from(record.shutdown_tx_hash) == commitment {
                            unresolved_tlcs += record
                                .settlement_data
                                .tlcs
                                .iter()
                                .filter(|tlc| {
                                    let id = if record.for_remote {
                                        tlc.tlc_id
                                    } else {
                                        tlc.tlc_id.flip()
                                    };
                                    store
                                        .get_onchain_tlc_settlement(
                                            &channel_id,
                                            id,
                                            &tlc.payment_hash,
                                        )
                                        .is_none()
                                })
                                .count();
                        }
                    }
                }
            }
        }
        (settled_txs, unresolved_tlcs, any_waiting)
    }
}

fn order(tick: usize, from: usize, kind: Kind, amount: u128) -> Order {
    let to = if kind == Kind::Direct {
        from ^ 1
    } else {
        from ^ 3
    };
    Order {
        tick,
        from,
        to,
        kind,
        amount,
        amountless: false,
        hold: None,
    }
}
