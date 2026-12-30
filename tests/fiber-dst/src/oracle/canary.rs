//! Self-test canary suite (`CanarySuite`) proving every core Fiber DST oracle is alive.
//!
//! Inspired by TigerBeetle's `vopr` / `fuzz` canary self-tests, each canary runs:
//! - a **positive control** (valid state -> oracle MUST pass, proving zero false positives), and
//! - a **sabotage control** (controlled violation -> oracle MUST fail with the expected error
//!   category, proving the oracle is not hollow).
//!
//! Every check is deterministic, self-contained, and exercises the real oracle implementations
//! in `crate::oracle`.

use std::fmt::Write as _;
use std::time::Duration;

use anyhow::{bail, ensure, Context as _, Result};
use ckb_hash::blake2b_256;
use ckb_types::core::{EpochNumberWithFraction, TransactionBuilder};
use ckb_types::packed::{Byte32, Bytes, CellInput, CellOutput, OutPoint, Script};
use ckb_types::prelude::*;
use fiber_store::backend::{BatchWriter, StorageBackend};
use fnn::fiber::channel::ChannelActorStateStore;
use fnn::fiber::config::MIN_TLC_EXPIRY_DELTA;
use fnn::fiber::{Hash256, Privkey};
use fnn::fiber_types::schema::ATTEMPT_CHANNEL_INDEX_PREFIX;
use fnn::fiber_types::{HashAlgorithm, PaymentSessionKey};
use fnn::invoice::{CkbInvoiceStatus, Currency, InvoiceBuilder, InvoiceStore};
use fnn::simulation::{self, SimSettlementTransition};
use fnn::store::Store;
use ractor::ActorId;
use secp256k1::SECP256K1;

use super::{
    audit_store_scope, with_error_oracle, CoverageTracker, CrossModuleContractOracle,
    HotPathWorkBudgetOracle, ResourceLifecycleOracle,
};

#[cfg(test)]
mod tests;

const CANARY_SEED_BASE: u64 = 0xCA04_0000;
const CANARY_NOW_MS: u64 = 1_700_000_000_000;

/// Result of running one oracle canary (positive control + sabotage control).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CanaryOutcome {
    /// Canonical oracle name.
    pub oracle: &'static str,
    /// True iff the positive control passed without false positive.
    pub positive_passed: bool,
    /// True iff all sabotage controls were rejected with the expected error category.
    pub sabotage_caught: bool,
    /// Concise diagnostic describing pass summary or failure detail.
    pub detail: String,
}

impl CanaryOutcome {
    /// Whether both the positive control and sabotage control succeeded.
    pub fn passed(&self) -> bool {
        self.positive_passed && self.sabotage_caught
    }
}

/// Aggregate result of running the full `CanarySuite`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CanaryReport {
    /// Per-oracle outcomes in deterministic order.
    pub outcomes: Vec<CanaryOutcome>,
}

impl CanaryReport {
    /// True iff every oracle canary passed both positive and sabotage controls.
    pub fn all_passed(&self) -> bool {
        !self.outcomes.is_empty() && self.outcomes.iter().all(CanaryOutcome::passed)
    }

    /// Render a human-readable summary table with `[PASS]` / `[FAIL]` per oracle.
    pub fn render_table(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "Fiber DST Oracle Canary Self-Test");
        let _ = writeln!(
            out,
            "{:<6}  {:<28}  {:<8}  {:<8}  Detail",
            "Status", "Oracle", "Positive", "Sabotage"
        );
        let _ = writeln!(out, "{}", "-".repeat(92));
        for item in &self.outcomes {
            let status = if item.passed() { "[PASS]" } else { "[FAIL]" };
            let pos = if item.positive_passed { "ok" } else { "FAIL" };
            let sab = if item.sabotage_caught {
                "caught"
            } else {
                "MISSED"
            };
            let _ = writeln!(
                out,
                "{status:<6}  {:<28}  {pos:<8}  {sab:<8}  {}",
                item.oracle, item.detail
            );
        }
        let passed = self.outcomes.iter().filter(|o| o.passed()).count();
        let _ = writeln!(out, "{}", "-".repeat(92));
        let _ = writeln!(
            out,
            "Summary: {passed}/{} oracle canaries passed",
            self.outcomes.len()
        );
        out
    }
}

/// Deterministic, self-contained canary suite covering all 5 core Fiber DST oracles.
pub struct CanarySuite;

impl CanarySuite {
    /// Run all 5 core oracle canaries and return a structured [`CanaryReport`].
    pub fn run() -> CanaryReport {
        let outcomes = vec![
            Self::check_consistency_oracle(),
            Self::check_secret_hygiene_oracle(),
            Self::check_hot_path_work_budget_oracle(),
            Self::check_resource_lifecycle_oracle(),
            Self::check_cross_module_contract_oracle(),
        ];
        CanaryReport { outcomes }
    }

    fn check_consistency_oracle() -> CanaryOutcome {
        let positive = simulation::run(
            CANARY_SEED_BASE + 1,
            || Some(CANARY_NOW_MS),
            || -> Result<()> {
                let (_dir, store) = open_canary_store()?;
                let (_payment_hash, _invoice) = insert_canary_invoice(&store)?;
                audit_store_scope(&store, None, "canary-positive")
            },
        );

        let sabotage = simulation::run(
            CANARY_SEED_BASE + 11,
            || Some(CANARY_NOW_MS),
            || -> Result<()> {
                let (_dir, store) = open_canary_store()?;
                let (payment_hash, _invoice) = insert_canary_invoice(&store)?;
                // Sabotage: mark invoice Paid with zero fulfilled received TLCs and no preimage.
                store
                    .update_invoice_status(&payment_hash, CkbInvoiceStatus::Paid)
                    .map_err(|err| anyhow::anyhow!("update_invoice_status: {err}"))?;
                audit_store_scope(&store, None, "canary-sabotage")
            },
        );

        evaluate_canary(
            "ConsistencyOracle",
            positive,
            &[(sabotage, "has zero fulfilled received TLCs")],
            "paid invoice without fulfilled TLC rejected",
        )
    }

    fn check_secret_hygiene_oracle() -> CanaryOutcome {
        let preimage = Hash256::from([0x42u8; 32]);
        let secret_hex = hex::encode(preimage.as_ref());

        let positive = with_error_oracle(|oracle| {
            oracle.register_secrets(&[("canary_preimage".to_owned(), secret_hex.clone())]);
            tracing::info!(
                target: "fiber_dst::canary",
                "clean tracing event without secret material"
            );
            oracle.check(0, &CoverageTracker::default())
        });

        let sabotage = with_error_oracle(|oracle| {
            oracle.register_secrets(&[("canary_preimage".to_owned(), secret_hex.clone())]);
            tracing::debug!(
                target: "fiber_dst::canary",
                "leaked preimage={secret_hex}"
            );
            oracle.check(0, &CoverageTracker::default())
        });

        evaluate_canary(
            "SecretHygieneOracle",
            positive,
            &[(sabotage, "SecretHygieneOracle caught secret leak")],
            "preimage leak in tracing log rejected",
        )
    }

    fn check_hot_path_work_budget_oracle() -> CanaryOutcome {
        let run_guarded = |seed: u64,
                           label: &'static str,
                           full_scan: bool,
                           actor_reads: u8,
                           max_closed_channels: usize|
         -> Result<()> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .context("build canary tokio runtime")?;
            simulation::run(
                seed,
                || Some(CANARY_NOW_MS),
                || -> Result<()> {
                    let (_dir, store) = open_canary_store()?;
                    rt.block_on(async {
                        let store_task = store.clone();
                        tokio::spawn(async move {
                            let _guard = simulation::HotPathChannelWorkGuard::enter(Some(label));
                            if full_scan {
                                let _ = store_task.get_channel_states(None);
                            }
                            for i in 0..actor_reads {
                                let _ = store_task.get_channel_actor_state(&Hash256::from([i; 32]));
                            }
                        })
                        .await
                    })
                    .context("join hot-path canary task")?;
                    let peaks = simulation::peak_hot_path_channel_work();
                    HotPathWorkBudgetOracle::audit_peaks(
                        &peaks,
                        max_closed_channels,
                        &CoverageTracker::default(),
                    )
                },
            )
        };

        let positive = run_guarded(CANARY_SEED_BASE + 3, "PeerMessage", false, 2, 50);
        let sabotage_full_scan =
            run_guarded(CANARY_SEED_BASE + 31, "ForwardTlcResult", true, 0, 25);
        let sabotage_excess_reads =
            run_guarded(CANARY_SEED_BASE + 32, "PeerMessage", false, 20, 50);

        evaluate_canary(
            "HotPathWorkBudgetOracle",
            positive,
            &[
                (sabotage_full_scan, "full-table get_channel_states(None)"),
                (sabotage_excess_reads, "> O(1) budget"),
            ],
            "full-table scan and excess O(1) reads rejected",
        )
    }

    fn check_resource_lifecycle_oracle() -> CanaryOutcome {
        let positive = simulation::run(
            CANARY_SEED_BASE + 4,
            || Some(CANARY_NOW_MS),
            || -> Result<()> {
                let (_dir, store) = open_canary_store()?;
                let actor_id = ActorId::Local(9_001);
                let skey = PaymentSessionKey {
                    payment_hash: Hash256::from([0x71; 32]),
                    upstream_tlc_key: None,
                };
                simulation::record_payment_actor_started(actor_id, skey);
                simulation::record_payment_actor_stopped(actor_id);
                let coverage = CoverageTracker::default();
                ResourceLifecycleOracle::check_live_payment_actors(&coverage)?;
                ResourceLifecycleOracle::audit_payment_store_scope(
                    "canary-positive",
                    &store,
                    &coverage,
                )
            },
        );

        let sabotage_leaked_actor = simulation::run(
            CANARY_SEED_BASE + 41,
            || Some(CANARY_NOW_MS),
            || -> Result<()> {
                let actor_id = ActorId::Local(9_002);
                let skey = PaymentSessionKey {
                    payment_hash: Hash256::from([0x72; 32]),
                    upstream_tlc_key: None,
                };
                simulation::record_payment_actor_started(actor_id, skey);
                ResourceLifecycleOracle::check_live_payment_actors(&CoverageTracker::default())
            },
        );

        let sabotage_orphan_index = simulation::run(
            CANARY_SEED_BASE + 42,
            || Some(CANARY_NOW_MS),
            || -> Result<()> {
                let (_dir, store) = open_canary_store()?;
                // 77-byte ATTEMPT_CHANNEL_INDEX_PREFIX key:
                //   [0]      ATTEMPT_CHANNEL_INDEX_PREFIX (1 byte)
                //   [1..37]  outpoint (36 bytes)
                //   [37..69] payment_hash (32 bytes)
                //   [69..77] attempt_id (8 bytes, LE)
                let mut key = Vec::with_capacity(77);
                key.push(ATTEMPT_CHANNEL_INDEX_PREFIX);
                key.extend_from_slice(&[0x11u8; 36]);
                key.extend_from_slice(&[0x73u8; 32]);
                key.extend_from_slice(&1u64.to_le_bytes());
                {
                    let mut batch = store.batch();
                    batch.put(&key, []);
                    batch.commit();
                }
                ResourceLifecycleOracle::audit_payment_store_scope(
                    "canary-sabotage",
                    &store,
                    &CoverageTracker::default(),
                )
            },
        );

        evaluate_canary(
            "ResourceLifecycleOracle",
            positive,
            &[
                (sabotage_leaked_actor, "lingering PaymentActor(s)"),
                (sabotage_orphan_index, "orphan AttemptChannelIndex row"),
            ],
            "leaked PaymentActor and orphan AttemptChannelIndex rejected",
        )
    }

    fn check_cross_module_contract_oracle() -> CanaryOutcome {
        let (commit_code_hash, input_cell, valid_terminal_tx, sabotaged_terminal_tx) =
            build_terminal_settlement_fixtures();

        let inbound_delay_epoch = EpochNumberWithFraction::new(6, 0, 1).full_value();
        let inbound_floor = simulation::tlc_expiry_delay(
            &EpochNumberWithFraction::from_full_value(inbound_delay_epoch),
        );
        let required_delta = inbound_floor.max(MIN_TLC_EXPIRY_DELTA);
        let outbound_expiry = CANARY_NOW_MS;

        let positive = (|| -> Result<()> {
            ensure!(
                simulation::classify_settlement_transition(
                    &input_cell,
                    &[],
                    &valid_terminal_tx.data(),
                    0
                ) == SimSettlementTransition::Terminal,
                "positive fixture must classify as Terminal"
            );
            let coverage = CoverageTracker::default();
            CrossModuleContractOracle::verify_single_settlement_transition(
                Hash256::from([0xa1; 32]),
                0,
                &input_cell,
                &[],
                &valid_terminal_tx,
                &commit_code_hash,
                &coverage,
            )?;
            CrossModuleContractOracle::verify_relay_timelock_pair(
                "canary-positive",
                Hash256::from([0x01; 32]),
                Hash256::from([0x02; 32]),
                outbound_expiry + required_delta,
                outbound_expiry,
                required_delta,
                &coverage,
            )
        })();

        let sabotage_settlement = (|| -> Result<()> {
            ensure!(
                simulation::classify_settlement_transition(
                    &input_cell,
                    &[],
                    &sabotaged_terminal_tx.data(),
                    0
                ) == SimSettlementTransition::Terminal,
                "sabotage fixture must classify as Terminal"
            );
            CrossModuleContractOracle::verify_single_settlement_transition(
                Hash256::from([0xa2; 32]),
                0,
                &input_cell,
                &[],
                &sabotaged_terminal_tx,
                &commit_code_hash,
                &CoverageTracker::default(),
            )
        })();

        let sabotage_relay_timelock = CrossModuleContractOracle::verify_relay_timelock_pair(
            "canary-sabotage",
            Hash256::from([0x01; 32]),
            Hash256::from([0x02; 32]),
            outbound_expiry + required_delta.saturating_sub(1),
            outbound_expiry,
            required_delta,
            &CoverageTracker::default(),
        );

        evaluate_canary(
            "CrossModuleContractOracle",
            positive,
            &[
                (sabotage_settlement, "returned Terminal"),
                (sabotage_relay_timelock, "inbound safety floor"),
            ],
            "terminal settlement mismatch and relay timelock floor violation rejected",
        )
    }
}

/// Run the full oracle canary suite, print the summary table, and return an error if any
/// oracle failed its positive or sabotage check.
pub fn run_canary_suite() -> Result<CanaryReport> {
    let report = CanarySuite::run();
    print!("{}", report.render_table());
    if !report.all_passed() {
        let failed: Vec<&str> = report
            .outcomes
            .iter()
            .filter(|o| !o.passed())
            .map(|o| o.oracle)
            .collect();
        bail!(
            "canary self-test failed for oracle(s): {}",
            failed.join(", ")
        );
    }
    Ok(report)
}

pub(crate) fn evaluate_canary(
    oracle: &'static str,
    positive: Result<()>,
    sabotages: &[(Result<()>, &str)],
    pass_detail: &str,
) -> CanaryOutcome {
    let (positive_passed, pos_err) = match positive {
        Ok(()) => (true, None),
        Err(err) => (false, Some(format!("positive false-positive: {err}"))),
    };

    let mut sabotage_caught = !sabotages.is_empty();
    let mut sab_errs = Vec::new();
    for (idx, (res, expected_substr)) in sabotages.iter().enumerate() {
        match res {
            Ok(()) => {
                sabotage_caught = false;
                sab_errs.push(format!(
                    "sabotage[{idx}] NOT caught (expected error containing '{expected_substr}')"
                ));
            }
            Err(err) => {
                let msg = err.to_string();
                if !msg.contains(expected_substr) {
                    sabotage_caught = false;
                    sab_errs.push(format!(
                        "sabotage[{idx}] wrong error '{msg}' (expected '{expected_substr}')"
                    ));
                }
            }
        }
    }

    let detail = if positive_passed && sabotage_caught {
        pass_detail.to_owned()
    } else {
        let mut parts = Vec::new();
        if let Some(err) = pos_err {
            parts.push(err);
        }
        parts.extend(sab_errs);
        parts.join("; ")
    };

    CanaryOutcome {
        oracle,
        positive_passed,
        sabotage_caught,
        detail,
    }
}

fn open_canary_store() -> Result<(tempfile::TempDir, Store)> {
    let dir = tempfile::tempdir().context("create canary tempdir")?;
    let store = fnn::store::open_store(dir.path().join("db"))
        .map_err(|err| anyhow::anyhow!("open canary store: {err}"))?;
    Ok((dir, store))
}

fn insert_canary_invoice(store: &Store) -> Result<(Hash256, fnn::invoice::CkbInvoice)> {
    let payee_key = Privkey::from([0x11u8; 32]);
    let preimage = Hash256::from([0xA1u8; 32]);
    let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(100 * 100_000_000))
        .payment_hash(payment_hash)
        .payment_secret(Hash256::from([0xB1u8; 32]))
        .expiry_time(Duration::from_secs(3600))
        .payee_pub_key(payee_key.pubkey().into())
        .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0))
        .map_err(|err| anyhow::anyhow!("build canary invoice: {err}"))?;
    store
        .insert_invoice(invoice.clone(), None)
        .map_err(|err| anyhow::anyhow!("insert canary invoice: {err}"))?;
    Ok((payment_hash, invoice))
}

fn build_terminal_settlement_fixtures() -> (
    Byte32,
    CellOutput,
    ckb_types::core::TransactionView,
    ckb_types::core::TransactionView,
) {
    let commit_code_hash = Byte32::new([0x55; 32]);
    let payout_code_hash = Byte32::new([0x99; 32]);

    // Valid raw V2 SettlementWitness for a Terminal balance unlock:
    //   unlock_count=1, pending_htlc_count=0, other_slot=[0;20] -> Terminal.
    let mut witness_bytes =
        fnn::fiber_types::channel_v2_validation::XUDT_COMPATIBLE_WITNESS.to_vec();
    witness_bytes.push(1);
    witness_bytes.push(0);
    witness_bytes.extend_from_slice(&[0u8; 20]);
    witness_bytes.extend_from_slice(&0u128.to_le_bytes());
    witness_bytes.extend_from_slice(&[0x33u8; 20]);
    witness_bytes.extend_from_slice(&500_000_000_000u128.to_le_bytes());
    let witness_body_hash = blake2b_256(&witness_bytes[17..90]);
    witness_bytes.push(0xFF);
    witness_bytes.push(0x00);
    witness_bytes.extend_from_slice(&[0u8; 65]);

    let mut in_args = [0x11u8; 58];
    in_args[36..56].copy_from_slice(&witness_body_hash[..20]);
    in_args[56] = 0x00;
    in_args[57] = 0x01;
    let commit_lock = Script::new_builder()
        .code_hash(commit_code_hash.clone())
        .args(in_args.pack())
        .build();
    let payout_lock = Script::new_builder()
        .code_hash(payout_code_hash)
        .args([0x22u8; 20].pack())
        .build();

    let input_cell = CellOutput::new_builder()
        .capacity(500_000_000_000u64)
        .lock(commit_lock.clone())
        .build();

    let witness_packed = ckb_types::bytes::Bytes::from(witness_bytes).pack();

    let valid_terminal_tx = TransactionBuilder::default()
        .input(CellInput::new(OutPoint::default(), 0))
        .output(
            CellOutput::new_builder()
                .capacity(499_000_000_000u64)
                .lock(payout_lock)
                .build(),
        )
        .output_data(Bytes::default())
        .witness(witness_packed.clone())
        .build();

    let sabotaged_terminal_tx = TransactionBuilder::default()
        .input(CellInput::new(OutPoint::default(), 0))
        .output(
            CellOutput::new_builder()
                .capacity(100_000_000_000u64)
                .lock(commit_lock)
                .build(),
        )
        .output_data(Bytes::default())
        .witness(witness_packed)
        .build();

    (
        commit_code_hash,
        input_cell,
        valid_terminal_tx,
        sabotaged_terminal_tx,
    )
}
