//! Stateful differential micro-fuzzer for real `fnn::store::Store` (SQLite WAL backend mounted
//! on in-memory `MemDisk`) against an in-memory `BTreeMap` reference model across invoices,
//! preimages, payment sessions, attempts, attempt-channel indices, real VFS torn-WAL power-loss
//! crashes, synced snapshot rollbacks, and cold `open_store_with_migration` reopens + full
//! 28-prefix invariant checks + byte-exact `canonical_kv_digest` determinism.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{ensure, Context, Result};
use ckb_types::packed::OutPoint;
use ckb_types::prelude::*;
use fiber_types::{
    Attempt, AttemptStatus, CkbInvoice, CkbInvoiceStatus, Currency, Hash256, HashAlgorithm,
    PaymentSession, PaymentStatus, Pubkey, SendPaymentData, SessionRoute, SessionRouteNode,
};
use fnn::fiber::channel::ChannelActorStateStore;
use fnn::fiber::graph::NetworkGraphStateStore;
use fnn::invoice::{InvoiceBuilder, InvoiceStore, PreimageStore};
use fnn::store::{open_store_with_migration, Store};
use secp256k1::{PublicKey, Secp256k1, SecretKey};

use crate::mem_vfs::MemDisk;
use crate::prng::{HotColdPool, Ratio, SimPrng};

thread_local! {
    static STORE_VIRTUAL_TIME_MS: Cell<u64> = const { Cell::new(1_700_000_000_000) };
}

fn pubkey_from_byte(b: u8) -> Pubkey {
    let secp = Secp256k1::new();
    let mut raw = [0u8; 32];
    raw[31] = b.saturating_add(1);
    raw[0] = 0x33;
    let sk = SecretKey::from_slice(&raw).expect("valid sk");
    PublicKey::from_secret_key(&secp, &sk).into()
}

fn secret_from_byte(b: u8) -> SecretKey {
    let mut raw = [0u8; 32];
    raw[31] = b.saturating_add(1);
    raw[0] = 0x33;
    SecretKey::from_slice(&raw).expect("valid sk")
}

fn make_invoice(payment_hash: Hash256, amount: u128, sk: &SecretKey) -> CkbInvoice {
    let secp = Secp256k1::new();
    let pk = PublicKey::from_secret_key(&secp, sk);
    InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(amount))
        .payment_hash(payment_hash)
        .hash_algorithm(HashAlgorithm::CkbHash)
        .payee_pub_key(pk)
        .build_with_sign(|msg| secp.sign_ecdsa_recoverable(msg, sk))
        .expect("valid invoice")
}

fn make_session(payment_hash: Hash256, target: Pubkey, amount: u128) -> PaymentSession {
    let data = SendPaymentData {
        target_pubkey: target,
        amount,
        payment_hash,
        invoice: None,
        final_tlc_expiry_delta: 600_000,
        tlc_expiry_limit: 3_600_000,
        timeout: None,
        max_fee_amount: Some(10_000),
        max_parts: Some(4),
        keysend: false,
        udt_type_script: None,
        preimage: None,
        custom_records: None,
        allow_self_payment: false,
        hop_hints: vec![],
        router: vec![],
        allow_mpp: true,
        dry_run: false,
        trampoline_hops: None,
        trampoline_context: None,
        upstream_tlc_key: None,
    };
    PaymentSession {
        request: data,
        last_error: None,
        last_error_code: None,
        try_limit: 3,
        status: PaymentStatus::Created,
        created_at: STORE_VIRTUAL_TIME_MS.get(),
        last_updated_at: STORE_VIRTUAL_TIME_MS.get(),
        cached_attempts: vec![],
    }
}

fn make_attempt(
    attempt_id: u64,
    payment_hash: Hash256,
    channel_outpoint: OutPoint,
    node1: Pubkey,
    node2: Pubkey,
    amount: u128,
    status: AttemptStatus,
) -> Attempt {
    Attempt {
        id: attempt_id,
        try_limit: 3,
        tried_times: 1,
        hash: payment_hash,
        status,
        payment_hash,
        route: SessionRoute {
            nodes: vec![
                SessionRouteNode {
                    pubkey: node1,
                    amount,
                    channel_outpoint,
                },
                SessionRouteNode {
                    pubkey: node2,
                    amount,
                    channel_outpoint: OutPoint::default(),
                },
            ],
        },
        route_hops: vec![],
        session_key: [0x11; 32],
        preimage: None,
        created_at: STORE_VIRTUAL_TIME_MS.get(),
        last_updated_at: STORE_VIRTUAL_TIME_MS.get(),
        last_error: None,
        upstream_tlc_key: None,
    }
}

#[derive(Clone, Default)]
struct ShadowStore {
    invoices: BTreeMap<Hash256, CkbInvoiceStatus>,
    preimages: BTreeMap<Hash256, Hash256>,
    sessions: BTreeMap<Hash256, PaymentStatus>,
    attempts: BTreeMap<(Hash256, u64), (AttemptStatus, OutPoint)>,
    cleared_indices: BTreeSet<Hash256>,
}

/// Run `steps` stateful transitions against real SQLite `Store` (on in-memory WAL VFS) vs
/// `ShadowStore`, periodically injecting real power-loss torn-WAL tails / snapshot rollbacks and
/// reopening via `open_store_with_migration` with full 28-prefix invariant verification.
pub fn run_store_index_fuzz(seed: u64, steps: usize) -> Result<String> {
    let mut rng = SimPrng::from_seed(seed).fork("store_index_fuzz");
    STORE_VIRTUAL_TIME_MS.set(1_700_000_000_000);

    fnn::simulation::run(
        seed ^ 0x5354_4F52_4501,
        || Some(STORE_VIRTUAL_TIME_MS.get()),
        || {
            let dir = tempfile::tempdir().context("store_index_fuzz tempdir")?;
            let disk = MemDisk::mount(dir.path());
            let mut store = open_store_with_migration(
                dir.path(),
                true,
                rng.range_usize(0, 8),
                Box::new(|_| true),
                Box::new(|_| {}),
            )
            .map_err(|e| anyhow::anyhow!("open_store_with_migration: {e}"))?;

            let sk = secret_from_byte(1);
            let pk1 = pubkey_from_byte(1);
            let pk2 = pubkey_from_byte(2);

            let pairs: Vec<(Hash256, Hash256)> = (0..24u8)
                .map(|i| {
                    let mut pre = [0u8; 32];
                    pre[0] = i;
                    pre[31] = 0xA5;
                    let preimage = Hash256::from(pre);
                    let hash = Hash256::from(HashAlgorithm::CkbHash.hash(preimage.as_ref()));
                    (hash, preimage)
                })
                .collect();
            let hash_pool = HotColdPool::new(pairs, 6);
            let outpoints: Vec<OutPoint> = (0..6u32)
                .map(|i| {
                    let mut h = [0u8; 32];
                    h[0..4].copy_from_slice(&i.to_le_bytes());
                    OutPoint::new(h.pack(), i)
                })
                .collect();

            let mut shadow = ShadowStore::default();
            let mut saved_snapshot: Option<(
                std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>,
                ShadowStore,
            )> = None;
            let mut next_attempt_id: u64 = 1;
            let mut reopens: u64 = 0;
            let mut torn_wal_recoveries: u64 = 0;
            let mut snapshot_rollbacks: u64 = 0;
            let mut ops_executed: u64 = 0;

            // Keep Swarm weight diversity while guaranteeing mandatory producers (invoices,
            // sessions, attempts) remain active on every seed.
            let mut op_weights = rng.enum_weights::<5>(3);
            for mandatory in [0usize, 2, 3] {
                if op_weights[mandatory] == 0 {
                    op_weights[mandatory] = rng.range_u64(1, 8);
                }
            }

            let reopen_stride = (steps / 20).max(50);
            let verify_stride = (steps / 40).max(32);

            for step in 0..steps {
                ops_executed += 1;
                STORE_VIRTUAL_TIME_MS.set(STORE_VIRTUAL_TIME_MS.get().saturating_add(17));
                match rng.choose_weighted(&op_weights) {
                    0 => {
                        let (hash, preimage) = *hash_pool.pick(&mut rng);
                        match shadow.invoices.entry(hash) {
                            std::collections::btree_map::Entry::Vacant(e) => {
                                let amount = rng.range_u64(1_000, 100_000) as u128;
                                let inv = make_invoice(hash, amount, &sk);
                                let with_pre = rng.chance(Ratio::new(2, 3));
                                store
                                    .insert_invoice(inv, with_pre.then_some(preimage))
                                    .context("insert_invoice")?;
                                e.insert(CkbInvoiceStatus::Open);
                                if with_pre {
                                    shadow.preimages.insert(hash, preimage);
                                }
                            }
                            std::collections::btree_map::Entry::Occupied(mut e) => {
                                let new_status = match rng.below_u64(4) {
                                    0 => CkbInvoiceStatus::Received,
                                    1 => CkbInvoiceStatus::Paid,
                                    2 => CkbInvoiceStatus::Cancelled,
                                    _ => CkbInvoiceStatus::Expired,
                                };
                                store
                                    .update_invoice_status(&hash, new_status)
                                    .context("update_invoice_status")?;
                                e.insert(new_status);
                            }
                        }
                    }
                    1 => {
                        let (hash, preimage) = *hash_pool.pick(&mut rng);
                        if shadow.invoices.contains_key(&hash) {
                            if rng.bool() {
                                store.insert_preimage(hash, preimage);
                                shadow.preimages.insert(hash, preimage);
                            } else {
                                store.remove_preimage(&hash);
                                shadow.preimages.remove(&hash);
                            }
                        }
                    }
                    2 => {
                        let (hash, _) = *hash_pool.pick(&mut rng);
                        let mut sess = store.get_payment_session(hash).unwrap_or_else(|| {
                            make_session(hash, pk2, rng.range_u64(1_000, 50_000) as u128)
                        });
                        let status = match rng.below_u64(4) {
                            0 => PaymentStatus::Created,
                            1 => PaymentStatus::Inflight,
                            2 => PaymentStatus::Success,
                            _ => PaymentStatus::Failed,
                        };
                        if status.is_final() {
                            let terminal_att = if status == PaymentStatus::Success {
                                AttemptStatus::Success
                            } else {
                                AttemptStatus::Failed
                            };
                            let live_ids: Vec<(u64, OutPoint)> = shadow
                                .attempts
                                .iter()
                                .filter(|&(&(h, _), (st, _))| h == hash && !st.is_final())
                                .map(|(&(_, id), (_, op))| (id, op.clone()))
                                .collect();
                            for (id, op) in live_ids {
                                let att = make_attempt(
                                    id,
                                    hash,
                                    op.clone(),
                                    pk1,
                                    pk2,
                                    10_000,
                                    terminal_att,
                                );
                                store.insert_attempt(att);
                                shadow.attempts.insert((hash, id), (terminal_att, op));
                            }
                        }
                        sess.status = status;
                        store.insert_payment_session(sess);
                        shadow.sessions.insert(hash, status);
                        if status.is_final() && rng.chance(Ratio::new(1, 2)) {
                            store.clear_attempts_channel_index(hash);
                            shadow.cleared_indices.insert(hash);
                        }
                    }
                    3 => {
                        if !shadow.sessions.is_empty() {
                            let (&hash, &sess_status) = shadow
                                .sessions
                                .iter()
                                .nth(rng.index(shadow.sessions.len()))
                                .unwrap();
                            if !sess_status.is_final() {
                                let op = outpoints[rng.index(outpoints.len())].clone();
                                let att_status = match rng.below_u64(4) {
                                    0 => AttemptStatus::Created,
                                    1 => AttemptStatus::Inflight,
                                    2 => AttemptStatus::Success,
                                    _ => AttemptStatus::Failed,
                                };
                                let id = next_attempt_id;
                                next_attempt_id += 1;
                                let att =
                                    make_attempt(id, hash, op.clone(), pk1, pk2, 10_000, att_status);
                                store.insert_attempt(att);
                                shadow.attempts.insert((hash, id), (att_status, op));
                                shadow.cleared_indices.remove(&hash);
                            }
                        }
                    }
                    _ => {
                        // Fast single-key spot check on hot steps.
                        let (hash, _) = *hash_pool.pick(&mut rng);
                        ensure!(
                            store.get_invoice_status(&hash) == shadow.invoices.get(&hash).copied(),
                            "store_index_fuzz step={step}: fast invoice status mismatch for {hash}"
                        );
                        ensure!(
                            store.get_persisted_payment_status(hash)
                                == shadow.sessions.get(&hash).copied(),
                            "store_index_fuzz step={step}: fast session status mismatch for {hash}"
                        );
                    }
                }

                // Periodic full shadow + 28-prefix verification (unconditional on stride).
                if step > 0 && step % verify_stride == 0 {
                    verify_shadow_matches_store(&store, &shadow, step)?;
                    fnn::simulation::verify_all_store_invariants(&store)
                        .map_err(|e| anyhow::anyhow!("step={step} store invariant failed: {e}"))?;
                }

                // Periodic crash-reopen with real power-loss torn-WAL or snapshot rollback
                // (unconditional on stride so it is never starved by op weights).
                if step > 0 && step % reopen_stride == 0 {
                    let action = reopens % 3;
                    if action == 0 || saved_snapshot.is_none() {
                        // Real power-loss crash: freeze disk BEFORE drop(store) so SQLite
                        // cannot checkpoint or delete `-wal`, then append a torn WAL tail.
                        disk.begin_power_loss();
                        drop(store);
                        disk.finish_power_loss();
                        if saved_snapshot.is_none() {
                            saved_snapshot = Some((disk.snapshot(), shadow.clone()));
                        }
                        if disk.inject_torn_wal_tail(&mut rng) {
                            torn_wal_recoveries += 1;
                        }
                    } else if action == 1 {
                        // Snapshot rollback to earlier crash image.
                        disk.begin_power_loss();
                        drop(store);
                        disk.finish_power_loss();
                        if let Some((ref snap, ref snap_shadow)) = saved_snapshot {
                            disk.restore_snapshot(snap);
                            shadow = snap_shadow.clone();
                            snapshot_rollbacks += 1;
                        }
                    } else {
                        // Clean close + refresh saved snapshot from checkpointed image.
                        drop(store);
                        saved_snapshot = Some((disk.snapshot(), shadow.clone()));
                    }

                    let cache_cap = [0usize, 16, 128][rng.index(3)];
                    store = open_store_with_migration(
                        dir.path(),
                        true,
                        cache_cap,
                        Box::new(|_| true),
                        Box::new(|_| {}),
                    )
                    .map_err(|e| anyhow::anyhow!("reopen store step={step}: {e}"))?;
                    reopens += 1;
                    verify_shadow_matches_store(&store, &shadow, step)?;
                    fnn::simulation::verify_all_store_invariants(&store).map_err(|e| {
                        anyhow::anyhow!("reopen step={step} store invariant failed: {e}")
                    })?;
                }
            }

            // Final simulated power-loss + torn-WAL recovery check.
            disk.begin_power_loss();
            drop(store);
            disk.finish_power_loss();
            if disk.inject_torn_wal_tail(&mut rng) {
                torn_wal_recoveries += 1;
            }
            let final_store = open_store_with_migration(
                dir.path(),
                true,
                0,
                Box::new(|_| true),
                Box::new(|_| {}),
            )
            .map_err(|e| anyhow::anyhow!("final reopen: {e}"))?;
            verify_shadow_matches_store(&final_store, &shadow, steps)?;
            fnn::simulation::verify_all_store_invariants(&final_store)
                .map_err(|e| anyhow::anyhow!("final store invariant failed: {e}"))?;
            ensure!(final_store.get_channel_states(None).is_empty());
            ensure!(
                disk.write_count() > 0 && disk.sync_count() > 0,
                "store_index_fuzz: MemDisk VFS was bypassed (writes={}, syncs={})",
                disk.write_count(),
                disk.sync_count()
            );
            ensure!(
                torn_wal_recoveries > 0,
                "store_index_fuzz: torn-WAL recovery never triggered (dead fault injection)!"
            );
            if steps >= 200 {
                ensure!(
                    !shadow.invoices.is_empty()
                        && !shadow.sessions.is_empty()
                        && reopens > 0
                        && snapshot_rollbacks > 0,
                    "store_index_fuzz anti-vacuity failed: invoices={} sessions={} reopens={} rollbacks={}",
                    shadow.invoices.len(),
                    shadow.sessions.len(),
                    reopens,
                    snapshot_rollbacks
                );
            }

            // Fold byte-exact canonical KV digest to prove full SQLite state determinism
            // (zero wall-clock / OS-RNG leakage).
            let kv_digest = fnn::simulation::canonical_kv_digest(&final_store);
            let mut hasher = ckb_hash::new_blake2b();
            hasher.update(b"store_index_fuzz");
            hasher.update(kv_digest.as_bytes());
            for v in [
                ops_executed,
                reopens,
                torn_wal_recoveries,
                snapshot_rollbacks,
                shadow.invoices.len() as u64,
                shadow.sessions.len() as u64,
                shadow.attempts.len() as u64,
            ] {
                hasher.update(&v.to_le_bytes());
            }
            let mut out = [0u8; 32];
            hasher.finalize(&mut out);
            Ok(hex::encode(out))
        },
    )
}

fn verify_shadow_matches_store(store: &Store, shadow: &ShadowStore, step: usize) -> Result<()> {
    for (&hash, &expected_status) in &shadow.invoices {
        ensure!(
            store.get_invoice(&hash).is_some(),
            "store_index_fuzz step={step}: missing invoice {hash}"
        );
        ensure!(
            store.get_invoice_status(&hash) == Some(expected_status),
            "store_index_fuzz step={step}: invoice {hash} status {:?} != expected {expected_status:?}",
            store.get_invoice_status(&hash)
        );
    }
    for (&hash, &expected_pre) in &shadow.preimages {
        ensure!(
            store.get_preimage(&hash) == Some(expected_pre),
            "store_index_fuzz step={step}: preimage mismatch for {hash}"
        );
    }
    for (&hash, &expected_status) in &shadow.sessions {
        ensure!(
            store.get_payment_session(hash).is_some(),
            "store_index_fuzz step={step}: missing session {hash}"
        );
        ensure!(
            store.get_persisted_payment_status(hash) == Some(expected_status),
            "store_index_fuzz step={step}: persisted session {hash} status {:?} != {expected_status:?}",
            store.get_persisted_payment_status(hash)
        );
    }
    for (&(hash, id), &(expected_status, ref expected_op)) in &shadow.attempts {
        let att = store.get_attempt(hash, id).with_context(|| {
            format!("store_index_fuzz step={step}: missing attempt ({hash}, {id})")
        })?;
        ensure!(
            att.status == expected_status,
            "store_index_fuzz step={step}: attempt ({hash}, {id}) status {:?} != {expected_status:?}",
            att.status
        );
        ensure!(
            att.route
                .nodes
                .first()
                .is_some_and(|n| &n.channel_outpoint == expected_op),
            "store_index_fuzz step={step}: attempt ({hash}, {id}) first-hop outpoint mismatch"
        );
    }
    Ok(())
}
