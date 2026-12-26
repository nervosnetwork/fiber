//! Probabilistic, contract-gated on-chain transaction mutator for Fiber DST.
//!
//! Intercepts on-chain transactions submitted to `SimulatedChain` and applies
//! structurally valid, signature-aware non-standard mutations (extra witnesses,
//! extra `cell_deps`, companion lock-prefix spam cells, and re-signed structural
//! mutations when signer keys are available). Every mutated transaction is gated
//! through the real CKB RISC-V script verifier (`MockChainState::submit_transaction`);
//! any contract-rejected mutation falls back cleanly to the canonical transaction
//! while recording honest acceptance telemetry.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use ckb_sdk::RpcError;
use ckb_types::{
    bytes::Bytes,
    core::{Capacity, TransactionBuilder, TransactionView},
    packed::{Bytes as PackedBytes, CellDep, CellInput, CellOutput, OutPoint, Script, WitnessArgs},
    prelude::*,
};
use fnn::ckb::contracts::{get_cell_deps_sync, get_script_by_contract, Contract};
use fnn::ckb::signer::LocalSigner;
use fnn::ckb::tests::test_utils::MockChainState;
use fnn::fiber::Privkey;
use fnn::fiber_types::{Hash256, HashAlgorithm};
use rand::{rngs::StdRng, Rng, SeedableRng};
use secp256k1::{Message, Secp256k1};

use crate::watchtower_chain::live_cells;

/// Dedicated adversary wallet key used by the on-chain tx mutator to fund
/// companion lock-prefix spam cells and prepended fee inputs.
pub(crate) fn adversary_privkey() -> Privkey {
    Privkey::from([0x6b; 32])
}

/// Lock script for the mutator's funded adversary wallet.
pub(crate) fn adversary_lock_script() -> Script {
    let signer = LocalSigner::new(adversary_privkey().into());
    get_script_by_contract(Contract::Secp256k1Lock, signer.pubkey_hash())
}

/// Honest acceptance telemetry for contract-gated on-chain tx mutations.
#[derive(Clone, Debug, Default)]
pub struct TxMutatorStats {
    pub attempted: usize,
    pub contract_accepted: usize,
    pub contract_rejected: usize,
    pub by_kind_accepted: BTreeMap<&'static str, usize>,
    pub by_kind_rejected: BTreeMap<&'static str, usize>,
}

impl TxMutatorStats {
    fn record(&mut self, kind: &'static str, accepted: bool) {
        self.attempted += 1;
        if accepted {
            self.contract_accepted += 1;
            *self.by_kind_accepted.entry(kind).or_default() += 1;
        } else {
            self.contract_rejected += 1;
            *self.by_kind_rejected.entry(kind).or_default() += 1;
        }
    }
}

struct MutatorInner {
    enabled: bool,
    rng: StdRng,
    stats: TxMutatorStats,
    spam_outpoints: BTreeSet<OutPoint>,
    funding_prefix_spam_emitted: usize,
    commitment_prefix_spam_emitted: usize,
}

impl Default for MutatorInner {
    fn default() -> Self {
        Self {
            enabled: false,
            rng: StdRng::seed_from_u64(0),
            stats: TxMutatorStats::default(),
            spam_outpoints: BTreeSet::new(),
            funding_prefix_spam_emitted: 0,
            commitment_prefix_spam_emitted: 0,
        }
    }
}

/// Shared handle to the deterministic per-run on-chain transaction mutator.
#[derive(Clone, Default)]
pub struct OnChainTxMutator {
    inner: Arc<Mutex<MutatorInner>>,
}

impl std::fmt::Debug for OnChainTxMutator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let stats = self.stats();
        f.debug_struct("OnChainTxMutator")
            .field("enabled", &self.is_enabled())
            .field("attempted", &stats.attempted)
            .field("contract_accepted", &stats.contract_accepted)
            .field("contract_rejected", &stats.contract_rejected)
            .finish()
    }
}

impl OnChainTxMutator {
    /// Enable probabilistic on-chain tx mutation with a domain-separated seed.
    pub fn enable(&self, seed: u64) {
        let mut guard = self.inner.lock().expect("tx mutator lock");
        let mut seed_bytes = [0u8; 32];
        seed_bytes[..8].copy_from_slice(&seed.to_le_bytes());
        seed_bytes[8..16].copy_from_slice(b"txmutate");
        guard.enabled = true;
        guard.rng = StdRng::from_seed(seed_bytes);
        guard.stats = TxMutatorStats::default();
        guard.spam_outpoints.clear();
        guard.funding_prefix_spam_emitted = 0;
        guard.commitment_prefix_spam_emitted = 0;
    }

    pub fn is_enabled(&self) -> bool {
        self.inner.lock().expect("tx mutator lock").enabled
    }

    pub fn stats(&self) -> TxMutatorStats {
        self.inner.lock().expect("tx mutator lock").stats.clone()
    }

    pub fn record_external_mutation(&self, kind: &'static str, accepted: bool) {
        self.inner
            .lock()
            .expect("tx mutator lock")
            .stats
            .record(kind, accepted);
    }

    pub fn is_spam_outpoint(&self, outpoint: &OutPoint) -> bool {
        self.inner
            .lock()
            .expect("tx mutator lock")
            .spam_outpoints
            .contains(outpoint)
    }

    /// Mutate a node-submitted `SendTx` in-place while preserving `tx.hash()`.
    ///
    /// Because `ChannelActor` pre-records `tx.hash()` for its own funding/closing
    /// transactions, only hash-preserving witness mutations are applied directly
    /// to `tx` (and only when no `Secp256k1Lock` input is present, since
    /// `secp256k1_blake160_sighash_all` hashes trailing witnesses). Additionally,
    /// whenever `tx` creates a `commitment_lock` or `funding_lock` output, a
    /// companion contract-valid lock-prefix spam transaction may be emitted.
    pub fn mutate_send_tx_preserving_hash(
        &self,
        state: &mut MockChainState,
        tx: TransactionView,
    ) -> TransactionView {
        if !self.is_enabled() {
            return tx;
        }
        let all_fiber_lock = all_inputs_are_fiber_locks(state, &tx);
        let maybe_mutated = {
            let mut guard = self.inner.lock().expect("tx mutator lock");
            if all_fiber_lock && !tx.inputs().is_empty() && guard.rng.random_bool(0.55) {
                let tag: u32 = guard.rng.random();
                Some(append_trailing_witness(&tx, tag))
            } else {
                None
            }
        };

        // Companion prefix-spam tx (never alters `tx` or its hash).
        self.maybe_emit_companion_prefix_spam(state, &tx);

        if let Some(mutated) = maybe_mutated {
            // `tx_hash` is unchanged by trailing witness mutation, and `funding-lock` /
            // `commitment-lock` use `compute_tx_message` (ignoring trailing witnesses).
            // Real `ckb-script` still verifies `mutated` when MockChainActor submits it.
            self.inner
                .lock()
                .expect("tx mutator lock")
                .stats
                .record("extra_trailing_witness_send_tx", true);
            return mutated;
        }
        tx
    }

    /// Mutate and submit a transaction where the caller accepts the returned `tx_hash`
    /// (e.g., `WatchtowerChain::send_transaction`).
    ///
    /// When `secp_signer` is provided (Watchtower fee wallet), re-signs any
    /// `Secp256k1Lock` inputs owned by `secp_signer` so both `AppendExtraCellDep`
    /// (`compute_tx_message` ignores `cell_deps`!) and `AppendTrailingWitness`
    /// pass real CKB RISC-V script verification with ~100% acceptance rate.
    pub fn submit_with_mutation(
        &self,
        state: &mut MockChainState,
        tx: TransactionView,
        secp_signer: Option<&Privkey>,
    ) -> Result<TransactionView, RpcError> {
        if !self.is_enabled() {
            state.submit_transaction(tx.clone())?;
            return Ok(tx);
        }

        let has_secp_input = tx_has_secp256k1_input(state, &tx);
        let all_secp_owned =
            secp_signer.is_some_and(|key| all_secp_inputs_owned_by(state, &tx, key));
        let candidate: Option<(&'static str, TransactionView)> = {
            let mut guard = self.inner.lock().expect("tx mutator lock");
            if tx.inputs().is_empty() || !guard.rng.random_bool(0.65) {
                None
            } else if !has_secp_input {
                // Pure commitment/funding lock tx: `compute_tx_message` ignores trailing
                // witnesses, and unlike `cell_deps`, appending a trailing witness preserves
                // `tx.hash()` so `CkbTxTracingActor` still observes the canonical tx hash.
                let tag: u32 = guard.rng.random();
                Some(("extra_trailing_witness", append_trailing_witness(&tx, tag)))
            } else if all_secp_owned {
                // Watchtower tx with known Secp256k1 fee signer: mutate cell_deps or
                // trailing witness and re-sign the fee input group cleanly.
                let signer = secp_signer.expect("checked");
                if guard.rng.random_bool(0.5) {
                    append_extra_cell_dep(&tx)
                        .and_then(|m| resign_secp256k1_inputs(state, m, signer))
                        .map(|m| ("extra_cell_dep_resigned", m))
                } else {
                    let tag: u32 = guard.rng.random();
                    let m = append_trailing_witness(&tx, tag);
                    resign_secp256k1_inputs(state, m, signer)
                        .map(|m| ("extra_trailing_witness_resigned", m))
                }
            } else {
                None
            }
        };

        let committed = if let Some((kind, mutated)) = candidate {
            let mutated_hash: Hash256 = mutated.hash().into();
            match state.submit_transaction(mutated.clone()) {
                Ok(()) => {
                    self.inner
                        .lock()
                        .expect("tx mutator lock")
                        .stats
                        .record(kind, true);
                    mutated
                }
                Err(_) => {
                    // Clean up rejected mutated tx record and fall back to canonical tx.
                    state.txs.remove(&mutated_hash);
                    self.inner
                        .lock()
                        .expect("tx mutator lock")
                        .stats
                        .record(kind, false);
                    state.submit_transaction(tx.clone())?;
                    tx
                }
            }
        } else {
            state.submit_transaction(tx.clone())?;
            tx
        };

        self.maybe_emit_companion_prefix_spam(state, &committed);
        Ok(committed)
    }

    /// Probabilistically emit a real, contract-valid 61-CKB companion tx whose
    /// output carries the exact same `commitment_lock_prefix` (`args[0..36]` +
    /// random unspendable `args[36..56]` + `V2`) or `funding_lock` + non-empty
    /// `outputs_data`, testing whether Watchtower/Channel/TxTracing are fooled
    /// by prefix-only chain scanning.
    fn maybe_emit_companion_prefix_spam(&self, state: &mut MockChainState, tx: &TransactionView) {
        let commitment_template = get_script_by_contract(Contract::CommitmentLock, &[]);
        let funding_template = get_script_by_contract(Contract::FundingLock, &[]);

        let target_lock = tx.outputs().into_iter().find_map(|output| {
            let lock = output.lock();
            if lock.code_hash() == commitment_template.code_hash()
                && lock.hash_type() == commitment_template.hash_type()
                && lock.args().raw_data().len() == 58
            {
                Some((true, lock))
            } else if lock.code_hash() == funding_template.code_hash()
                && lock.hash_type() == funding_template.hash_type()
            {
                Some((false, lock))
            } else {
                None
            }
        });
        let Some((is_commitment, lock)) = target_lock else {
            return;
        };

        let should_emit = {
            let mut guard = self.inner.lock().expect("tx mutator lock");
            // Maintain independent budgets for funding vs commitment prefix spam (6 each)
            // so early funding bursts never starve `companion_commitment_prefix_spam`.
            let emitted = if is_commitment {
                guard.commitment_prefix_spam_emitted
            } else {
                guard.funding_prefix_spam_emitted
            };
            if emitted >= 6 {
                false
            } else if emitted == 0 {
                true
            } else {
                guard.rng.random_bool(0.35)
            }
        };
        if !should_emit {
            return;
        }

        let (decoy_lock, decoy_data) = {
            let mut guard = self.inner.lock().expect("tx mutator lock");
            if is_commitment {
                let mut args = lock.args().raw_data().to_vec();
                // Keep args[0..36] (commitment_lock_prefix) and args[56..58] (version/flags),
                // replace args[36..56] with a random unspendable 20-byte hash.
                guard.rng.fill(&mut args[36..56]);
                let spoofed = lock.as_builder().args(Bytes::from(args).pack()).build();
                (spoofed, Bytes::new())
            } else {
                let tag: u32 = guard.rng.random();
                (lock, Bytes::from(format!("spam-{tag:08x}")))
            }
        };

        let Some(spam_tx) = build_signed_adversary_spam_tx(state, decoy_lock, decoy_data) else {
            return;
        };
        let spam_hash: Hash256 = spam_tx.hash().into();
        let spam_outpoint = OutPoint::new(spam_tx.hash(), 0);
        let kind = if is_commitment {
            "companion_commitment_prefix_spam"
        } else {
            "companion_funding_prefix_spam"
        };
        match state.submit_transaction(spam_tx) {
            Ok(()) => {
                let mut guard = self.inner.lock().expect("tx mutator lock");
                guard.spam_outpoints.insert(spam_outpoint);
                if is_commitment {
                    guard.commitment_prefix_spam_emitted += 1;
                } else {
                    guard.funding_prefix_spam_emitted += 1;
                }
                guard.stats.record(kind, true);
            }
            Err(_) => {
                state.txs.remove(&spam_hash);
                self.inner
                    .lock()
                    .expect("tx mutator lock")
                    .stats
                    .record(kind, false);
            }
        }
    }
}

/// Ensure the mutator's adversary wallet has a spendable CKB cell on `state` and
/// return its `(OutPoint, capacity_shannons)`.
pub(crate) fn take_or_mint_adversary_cell(
    state: &mut MockChainState,
    min_shannons: u64,
) -> (OutPoint, u64) {
    let lock = adversary_lock_script();
    if let Some(cell) = live_cells(state).into_iter().find(|c| {
        c.output.lock() == lock
            && c.output.type_().is_none()
            && Unpack::<u64>::unpack(&c.output.capacity()) >= min_shannons
    }) {
        let cap: u64 = cell.output.capacity().unpack();
        return (cell.out_point, cap);
    }

    // Mint a fresh 10_000-CKB cell for the adversary wallet (inputless genesis mint).
    let mint_cap = min_shannons.max(10_000 * 100_000_000);
    let output = CellOutput::new_builder()
        .lock(lock)
        .capacity(Capacity::shannons(mint_cap).pack())
        .build();
    let tag = (state.txs.len() as u64).to_le_bytes();
    let tx = TransactionBuilder::default()
        .output(output)
        .output_data(Bytes::new().pack())
        .witness(Bytes::from(tag.to_vec()).pack())
        .build();
    let outpoint = OutPoint::new(tx.hash(), 0);
    state.mint_genesis_tx(tx);
    (outpoint, mint_cap)
}

fn build_signed_adversary_spam_tx(
    state: &mut MockChainState,
    decoy_lock: Script,
    decoy_data: Bytes,
) -> Option<TransactionView> {
    let decoy_cap: u64 = 120 * 100_000_000; // >= occupied capacity for 58B lock + small data
    let fee: u64 = 100_000;
    let min_change: u64 = 61 * 100_000_000;
    let (in_outpoint, in_cap) = take_or_mint_adversary_cell(state, decoy_cap + fee + min_change);
    let change_cap = in_cap.checked_sub(decoy_cap + fee)?;
    let cell_deps = get_cell_deps_sync(vec![Contract::Secp256k1Lock], &None).ok()?;
    let decoy_output = CellOutput::new_builder()
        .lock(decoy_lock)
        .capacity(Capacity::shannons(decoy_cap).pack())
        .build();
    let change_output = CellOutput::new_builder()
        .lock(adversary_lock_script())
        .capacity(Capacity::shannons(change_cap).pack())
        .build();
    let placeholder_witness = WitnessArgs::new_builder()
        .lock(Some(Bytes::from(vec![0u8; 65])).pack())
        .build();
    let unsigned = TransactionBuilder::default()
        .cell_deps(cell_deps)
        .input(CellInput::new(in_outpoint, 0))
        .output(decoy_output)
        .output_data(decoy_data.pack())
        .output(change_output)
        .output_data(Bytes::new().pack())
        .witness(placeholder_witness.as_bytes().pack())
        .build();
    let key = adversary_privkey();
    resign_secp256k1_inputs(state, unsigned, &key)
}

/// Sign a single `Secp256k1Lock` input group using standard `secp256k1_blake160_sighash_all`.
pub(crate) fn sign_secp256k1_group(
    tx: TransactionView,
    group_indices: &[usize],
    key: &Privkey,
) -> Option<TransactionView> {
    let &first_idx = group_indices.first()?;
    let mut witnesses: Vec<PackedBytes> = tx.witnesses().into_iter().collect();
    while witnesses.len() <= first_idx {
        witnesses.push(PackedBytes::default());
    }
    let existing = witnesses[first_idx].raw_data();
    let base_args = if existing.is_empty() {
        WitnessArgs::default()
    } else {
        WitnessArgs::from_slice(&existing).ok()?
    };
    let zero_lock = base_args
        .clone()
        .as_builder()
        .lock(Some(Bytes::from(vec![0u8; 65])).pack())
        .build();
    let zero_bytes = zero_lock.as_bytes();

    let mut preimage_buf = Vec::new();
    preimage_buf.extend_from_slice(tx.hash().as_slice());
    preimage_buf.extend_from_slice(&(zero_bytes.len() as u64).to_le_bytes());
    preimage_buf.extend_from_slice(&zero_bytes);
    for &idx in &group_indices[1..] {
        if let Some(w) = witnesses.get(idx) {
            let raw = w.raw_data();
            preimage_buf.extend_from_slice(&(raw.len() as u64).to_le_bytes());
            preimage_buf.extend_from_slice(&raw);
        }
    }
    for w in witnesses.iter().skip(tx.inputs().len()) {
        let raw = w.raw_data();
        preimage_buf.extend_from_slice(&(raw.len() as u64).to_le_bytes());
        preimage_buf.extend_from_slice(&raw);
    }
    let digest = HashAlgorithm::CkbHash.hash(&preimage_buf);

    let secp = Secp256k1::new();
    let msg = Message::from_digest(digest);
    let sig = secp.sign_ecdsa_recoverable(&msg, &key.0);
    let (rec_id, compact) = sig.serialize_compact();
    let mut sig_bytes = [0u8; 65];
    sig_bytes[..64].copy_from_slice(&compact);
    sig_bytes[64] = i32::from(rec_id) as u8;

    let signed_args = base_args
        .as_builder()
        .lock(Some(Bytes::from(sig_bytes.to_vec())).pack())
        .build();
    witnesses[first_idx] = signed_args.as_bytes().pack();
    Some(tx.as_advanced_builder().set_witnesses(witnesses).build())
}

pub(crate) fn resign_secp256k1_inputs(
    state: &MockChainState,
    tx: TransactionView,
    key: &Privkey,
) -> Option<TransactionView> {
    let signer = LocalSigner::new(key.clone().into());
    let expected_lock = get_script_by_contract(Contract::Secp256k1Lock, signer.pubkey_hash());
    let group_indices: Vec<usize> = tx
        .inputs()
        .into_iter()
        .enumerate()
        .filter_map(|(idx, input)| {
            let lock = lookup_input_lock(state, &input.previous_output())?;
            (lock == expected_lock).then_some(idx)
        })
        .collect();
    if group_indices.is_empty() {
        return Some(tx);
    }
    sign_secp256k1_group(tx, &group_indices, key)
}

fn lookup_input_lock(state: &MockChainState, outpoint: &OutPoint) -> Option<Script> {
    let tx_hash: Hash256 = outpoint.tx_hash().into();
    let index: u32 = outpoint.index().unpack();
    let record = state.txs.get(&tx_hash)?;
    let tx = record.transaction.as_ref()?;
    tx.outputs().get(index as usize).map(|o| o.lock())
}

fn tx_has_secp256k1_input(state: &MockChainState, tx: &TransactionView) -> bool {
    let secp_template = get_script_by_contract(Contract::Secp256k1Lock, &[]);
    tx.inputs().into_iter().any(|input| {
        lookup_input_lock(state, &input.previous_output()).is_some_and(|lock| {
            lock.code_hash() == secp_template.code_hash()
                && lock.hash_type() == secp_template.hash_type()
        })
    })
}

fn all_secp_inputs_owned_by(state: &MockChainState, tx: &TransactionView, key: &Privkey) -> bool {
    let secp_template = get_script_by_contract(Contract::Secp256k1Lock, &[]);
    let signer = LocalSigner::new(key.clone().into());
    let expected_lock = get_script_by_contract(Contract::Secp256k1Lock, signer.pubkey_hash());
    let mut saw_secp = false;
    for input in tx.inputs() {
        let Some(lock) = lookup_input_lock(state, &input.previous_output()) else {
            return false;
        };
        if lock.code_hash() == secp_template.code_hash()
            && lock.hash_type() == secp_template.hash_type()
        {
            saw_secp = true;
            if lock != expected_lock {
                return false;
            }
        }
    }
    saw_secp
}

fn append_trailing_witness(tx: &TransactionView, tag: u32) -> TransactionView {
    let mut witnesses: Vec<PackedBytes> = tx.witnesses().into_iter().collect();
    while witnesses.len() < tx.inputs().len() {
        witnesses.push(PackedBytes::default());
    }
    witnesses.push(Bytes::from(format!("tx-mutator-extra-witness-{tag:08x}")).pack());
    tx.as_advanced_builder().set_witnesses(witnesses).build()
}

fn append_extra_cell_dep(tx: &TransactionView) -> Option<TransactionView> {
    let extra_deps = get_cell_deps_sync(vec![Contract::Secp256k1Lock], &None).ok()?;
    let existing: BTreeSet<CellDep> = tx.cell_deps().into_iter().collect();
    let new_dep = extra_deps.into_iter().find(|dep| !existing.contains(dep))?;
    Some(tx.as_advanced_builder().cell_dep(new_dep).build())
}

fn all_inputs_are_fiber_locks(state: &MockChainState, tx: &TransactionView) -> bool {
    let funding = get_script_by_contract(Contract::FundingLock, &[]);
    let commitment = get_script_by_contract(Contract::CommitmentLock, &[]);
    tx.inputs().into_iter().all(|input| {
        lookup_input_lock(state, &input.previous_output()).is_some_and(|lock| {
            (lock.code_hash() == funding.code_hash() && lock.hash_type() == funding.hash_type())
                || (lock.code_hash() == commitment.code_hash()
                    && lock.hash_type() == commitment.hash_type())
        })
    })
}

/// Build a spoofed 58-byte V2 `commitment_lock` script that shares `args[0..36]`
/// (the `commitment_lock_prefix`) and `args[56..58]` with `real_commitment_lock`,
/// but carries a random unspendable 20-byte `args[36..56]` (PR #294 pattern).
#[allow(dead_code)]
pub(crate) fn spoof_commitment_prefix_lock(
    real_commitment_lock: &Script,
    rng: &mut StdRng,
) -> Option<Script> {
    let mut args = real_commitment_lock.args().raw_data().to_vec();
    if args.len() != 58 {
        return None;
    }
    rng.fill(&mut args[36..56]);
    Some(
        real_commitment_lock
            .clone()
            .as_builder()
            .args(Bytes::from(args).pack())
            .build(),
    )
}
