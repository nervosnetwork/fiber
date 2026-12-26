//! Stateful micro-fuzzer for real production `fnn::fiber::graph::NetworkGraph<Store>` +
//! `GossipMessageStore` + `PaymentHistory` (`cannot_send` backoff & recovery across
//! `MIN_FAIL_RELAX_MS`) + MPP routing with `ExpiryClock`.

use std::cell::Cell;
use std::collections::BTreeMap;

use anyhow::{ensure, Context, Result};
use ckb_types::packed::OutPoint;
use ckb_types::prelude::*;
use fiber_types::{
    AnnouncedNodeName, ChannelAnnouncement, ChannelUpdate, ChannelUpdateChannelFlags,
    ChannelUpdateMessageFlags, Direction, EcdsaSignature, FeatureVector, Hash256, NodeAnnouncement,
    Pubkey, SendPaymentData, UdtCfgInfos,
};
use fnn::fiber::gossip::GossipMessageStore;
use fnn::fiber::graph::{GraphChannelStat, NetworkGraph, SendPaymentState};
use fnn::fiber::network::get_chain_hash;
use fnn::store::open_store_with_migration;
use secp256k1::{Keypair, Message, PublicKey, Secp256k1, SecretKey};

use crate::mem_vfs::MemDisk;
use crate::prng::{ExpiryClock, Ratio, SimPrng};

const MIN_FAIL_RELAX_MS: u64 = 60_000;

thread_local! {
    static GRAPH_VIRTUAL_TIME_MS: Cell<u64> = const { Cell::new(1_700_000_000_000) };
}

fn make_keypair(idx: u8) -> (SecretKey, Pubkey, Keypair) {
    let secp = Secp256k1::new();
    let mut raw = [0u8; 32];
    raw[31] = idx.saturating_add(1);
    raw[0] = 0x71;
    let sk = SecretKey::from_slice(&raw).expect("valid sk");
    let pk = PublicKey::from_secret_key(&secp, &sk);
    let kp = Keypair::from_secret_key(&secp, &sk);
    (sk, pk.into(), kp)
}

fn sign_hash(sk: &SecretKey, msg_hash: [u8; 32]) -> EcdsaSignature {
    let secp = Secp256k1::new();
    let msg = Message::from_digest(msg_hash);
    EcdsaSignature(secp.sign_ecdsa(&msg, sk))
}

#[allow(clippy::too_many_arguments)]
fn sign_channel_update(
    sk: &SecretKey,
    chain_hash: Hash256,
    channel_outpoint: OutPoint,
    timestamp: u64,
    is_node2: bool,
    disabled: bool,
    tlc_expiry_delta: u64,
    tlc_minimum_value: u128,
    fee_rate: u128,
) -> ChannelUpdate {
    let mut cu = ChannelUpdate {
        signature: None,
        chain_hash,
        channel_outpoint,
        timestamp,
        message_flags: if is_node2 {
            ChannelUpdateMessageFlags::UPDATE_OF_NODE2
        } else {
            ChannelUpdateMessageFlags::empty()
        },
        channel_flags: if disabled {
            ChannelUpdateChannelFlags::DISABLED
        } else {
            ChannelUpdateChannelFlags::empty()
        },
        tlc_expiry_delta,
        tlc_minimum_value,
        tlc_fee_proportional_millionths: fee_rate,
    };
    let sig = sign_hash(sk, cu.message_to_sign());
    cu.signature = Some(sig);
    cu
}

#[derive(Clone)]
struct EdgeMeta {
    n1: usize,
    n2: usize,
    outpoint: OutPoint,
    capacity: u128,
    last_ts: [u64; 2],
    disabled: [bool; 2],
    min_tlc: [u128; 2],
}

#[derive(Clone, Copy)]
struct TrackedFailure {
    eidx: usize,
    forward: bool,
    fail_time: u64,
    fail_amount: u128,
    last_cannot_send: u128,
}

/// Run `steps` stateful routing + dynamic `ChannelUpdate` + `PaymentHistory` (`cannot_send`
/// backoff/recovery across `MIN_FAIL_RELAX_MS`) + MPP transitions against real
/// `NetworkGraph<Store>`, returning a deterministic execution digest.
pub fn run_graph_router_fuzz(seed: u64, steps: usize) -> Result<String> {
    let mut rng = SimPrng::from_seed(seed).fork("graph_router_fuzz");
    let mut clock = ExpiryClock::new(1_700_000_000_000);
    GRAPH_VIRTUAL_TIME_MS.set(clock.now_ms());

    fnn::simulation::run(
        seed ^ 0x4752_4150_4801,
        || Some(GRAPH_VIRTUAL_TIME_MS.get()),
        || {
            let dir = tempfile::tempdir().context("graph_router_fuzz tempdir")?;
            let _disk = MemDisk::mount(dir.path());
            let store = open_store_with_migration(
                dir.path(),
                true,
                0,
                Box::new(|_| true),
                Box::new(|_| {}),
            )
            .map_err(|e| anyhow::anyhow!("open_store_with_migration: {e}"))?;

            let chain_hash = get_chain_hash();
            let node_count = 8usize;
            let mut nodes: Vec<(SecretKey, Pubkey, Keypair)> =
                (0..node_count as u8).map(make_keypair).collect();
            nodes.sort_by_key(|(_, pk, _)| *pk);

            let base_ts = clock.now_ms();
            let mut mpp_features = FeatureVector::default();
            mpp_features.set_basic_mpp_optional();
            for (idx, (sk, pk, _)) in nodes.iter().enumerate() {
                let mut na = NodeAnnouncement::new_unsigned(
                    AnnouncedNodeName::from_string(&format!("N{idx}")).expect("name"),
                    mpp_features.clone(),
                    vec![],
                    *pk,
                    chain_hash,
                    base_ts + idx as u64,
                    1_000,
                    UdtCfgInfos::default(),
                    "0.11.0".to_string(),
                );
                na.signature = Some(sign_hash(sk, na.message_to_sign()));
                store.save_node_announcement(na);
            }

            let edge_pairs: [(usize, usize); 12] = [
                (0, 1),
                (0, 2),
                (1, 3),
                (2, 3),
                (1, 4),
                (2, 5),
                (3, 6),
                (4, 6),
                (5, 6),
                (4, 7),
                (5, 7),
                (6, 7),
            ];
            let secp = Secp256k1::new();
            let mut edges: Vec<EdgeMeta> = Vec::new();
            let mut edge_map: BTreeMap<OutPoint, usize> = BTreeMap::new();
            for (idx, &(n1, n2)) in edge_pairs.iter().enumerate() {
                let mut tx_hash = [0u8; 32];
                tx_hash[0..4].copy_from_slice(&(idx as u32 + 1).to_le_bytes());
                tx_hash[31] = 0xCC;
                let outpoint = OutPoint::new(tx_hash.pack(), 0);
                let capacity = rng.range_u64(5_000_000, 100_000_000) as u128;
                let (xonly, _) = nodes[n1].2.x_only_public_key();
                let mut ca = ChannelAnnouncement::new_unsigned(
                    &nodes[n1].1,
                    &nodes[n2].1,
                    outpoint.clone(),
                    chain_hash,
                    &xonly,
                    capacity,
                    None,
                );
                let msg = ca.message_to_sign();
                ca.node1_signature = Some(sign_hash(&nodes[n1].0, msg));
                ca.node2_signature = Some(sign_hash(&nodes[n2].0, msg));
                ca.ckb_signature = Some(fiber_types::SchnorrSignature(
                    secp.sign_schnorr_no_aux_rand(&msg, &nodes[n1].2),
                ));
                store.save_channel_announcement(base_ts + 100 + idx as u64, ca);

                let mut last_ts = [base_ts + 200; 2];
                let mut min_tlc = [0u128; 2];
                for side in 0..2usize {
                    let sk = if side == 0 {
                        &nodes[n1].0
                    } else {
                        &nodes[n2].0
                    };
                    let min_v = rng.range_u64(100, 5_000) as u128;
                    let fee = rng.range_u64(0, 5_000) as u128;
                    let delta = rng.range_u64(60_000, 300_000);
                    let ts = base_ts + 200 + (idx as u64) * 2 + side as u64;
                    let cu = sign_channel_update(
                        sk,
                        chain_hash,
                        outpoint.clone(),
                        ts,
                        side == 1,
                        false,
                        delta,
                        min_v,
                        fee,
                    );
                    store.save_channel_update(cu);
                    last_ts[side] = ts;
                    min_tlc[side] = min_v;
                }
                edge_map.insert(outpoint.clone(), edges.len());
                edges.push(EdgeMeta {
                    n1,
                    n2,
                    outpoint,
                    capacity,
                    last_ts,
                    disabled: [false, false],
                    min_tlc,
                });
            }

            let observer = make_keypair(99).1;
            let source = nodes[0].1;
            let mut graph = NetworkGraph::new(store.clone(), observer, true);
            ensure!(
                graph.channels().count() == edges.len(),
                "graph_router_fuzz: expected {} channels loaded, got {}",
                edges.len(),
                graph.channels().count()
            );

            let mut routes_found: u64 = 0;
            let mut routes_err: u64 = 0;
            let mut updates_applied: u64 = 0;
            let mut history_events: u64 = 0;
            let mut zero_fail_recoveries: u64 = 0;
            let mut cannot_send_recoveries: u64 = 0;
            let mut max_cap_ok: u64 = 0;
            let mut tracked_failures: BTreeMap<(usize, bool), TrackedFailure> = BTreeMap::new();

            // Guarantee mandatory ops (find_path, PaymentHistory, find_path_max_capacity, clock).
            let mut op_weights = rng.enum_weights::<5>(4);
            for mandatory in [0usize, 2, 3, 4] {
                if op_weights[mandatory] == 0 {
                    op_weights[mandatory] = rng.range_u64(1, 8);
                }
            }

            for step in 0..steps {
                match rng.choose_weighted(&op_weights) {
                    0 => {
                        let target_idx = rng.range_usize(1, node_count - 1);
                        let target = nodes[target_idx].1;
                        let amount = rng.range_u64(500, 40_000_000) as u128;
                        let max_fee = rng.range_u64(10_000, 5_000_000) as u128;
                        let allow_mpp = rng.chance(Ratio::new(1, 3));
                        let now = clock.now_ms();
                        let res = graph.find_path(
                            source,
                            target,
                            Some(amount),
                            Some(max_fee),
                            None,
                            now + 600_000,
                            now + 24 * 3_600_000,
                            false,
                            &[],
                            &GraphChannelStat::default(),
                            allow_mpp,
                        );
                        match res {
                            Ok(hops) => {
                                routes_found += 1;
                                ensure!(
                                    !hops.is_empty(),
                                    "graph_router_fuzz step={step}: empty route returned"
                                );
                                ensure!(
                                    hops.last().unwrap().target == target,
                                    "graph_router_fuzz step={step}: final hop target mismatch"
                                );
                                ensure!(
                                    hops.last().unwrap().amount_received == amount,
                                    "graph_router_fuzz step={step}: final hop amount {} != {amount}",
                                    hops.last().unwrap().amount_received
                                );
                                ensure!(
                                    hops[0].amount_received <= amount.saturating_add(max_fee),
                                    "graph_router_fuzz step={step}: total amount {} exceeds amount+max_fee {}",
                                    hops[0].amount_received,
                                    amount.saturating_add(max_fee)
                                );
                                for pair in hops.windows(2) {
                                    ensure!(
                                        pair[0].amount_received >= pair[1].amount_received,
                                        "graph_router_fuzz step={step}: hop amount increased {} -> {}",
                                        pair[0].amount_received,
                                        pair[1].amount_received
                                    );
                                    ensure!(
                                        pair[0].incoming_tlc_expiry >= pair[1].incoming_tlc_expiry,
                                        "graph_router_fuzz step={step}: hop expiry increased {} -> {}",
                                        pair[0].incoming_tlc_expiry,
                                        pair[1].incoming_tlc_expiry
                                    );
                                }
                                let mut cur = source;
                                for hop in &hops {
                                    if let Some(&eidx) = edge_map.get(&hop.channel_outpoint) {
                                        let edge = &edges[eidx];
                                        let side = if cur == nodes[edge.n1].1 { 0 } else { 1 };
                                        ensure!(
                                            !edge.disabled[side],
                                            "graph_router_fuzz step={step}: route selected disabled channel {eidx} side={side}"
                                        );
                                        ensure!(
                                            hop.amount_received <= edge.capacity,
                                            "graph_router_fuzz step={step}: hop amount {} exceeds capacity {}",
                                            hop.amount_received,
                                            edge.capacity
                                        );
                                        ensure!(
                                            hop.amount_received >= edge.min_tlc[side],
                                            "graph_router_fuzz step={step}: hop amount {} < min_tlc {}",
                                            hop.amount_received,
                                            edge.min_tlc[side]
                                        );
                                    }
                                    cur = hop.target;
                                }
                            }
                            Err(_) => {
                                routes_err += 1;
                            }
                        }
                    }
                    1 => {
                        let eidx = rng.index(edges.len());
                        let side = rng.index(2);
                        let edge = &mut edges[eidx];
                        let disabled = rng.chance(Ratio::new(1, 5));
                        let min_v = rng.range_u64(100, 10_000) as u128;
                        let fee = rng.range_u64(0, 10_000) as u128;
                        let delta = rng.range_u64(60_000, 300_000);
                        let new_ts = edge.last_ts[side].max(clock.now_ms()) + 1;
                        let sk = if side == 0 {
                            &nodes[edge.n1].0
                        } else {
                            &nodes[edge.n2].0
                        };
                        let cu = sign_channel_update(
                            sk,
                            chain_hash,
                            edge.outpoint.clone(),
                            new_ts,
                            side == 1,
                            disabled,
                            delta,
                            min_v,
                            fee,
                        );
                        store.save_channel_update(cu.clone());
                        graph.simulation_apply_channel_update(cu);
                        // `PaymentHistory::process_channel_update` intentionally clears stale
                        // failure history for the updated channel direction.
                        tracked_failures.remove(&(eidx, side == 0));
                        edge.last_ts[side] = new_ts;
                        edge.disabled[side] = disabled;
                        edge.min_tlc[side] = min_v;
                        updates_applied += 1;
                    }
                    2 => {
                        // Drive real `PaymentHistory` (`apply_pair_result`, `eval_probability`,
                        // and `cannot_send` time-decay recovery across `MIN_FAIL_RELAX_MS`).
                        let eidx = rng.index(edges.len());
                        let edge = &edges[eidx];
                        let forward = rng.bool();
                        let (from, target, dir) = if forward {
                            (nodes[edge.n1].1, nodes[edge.n2].1, Direction::Forward)
                        } else {
                            (nodes[edge.n2].1, nodes[edge.n1].1, Direction::Backward)
                        };
                        let now = clock.now_ms();
                        let kind = rng.below_u64(3);
                        match kind {
                            0 => {
                                // Channel/node-level failure (amount = 0) -> immediate p = 0.0
                                graph.simulation_record_payment_result(
                                    edge.outpoint.clone(),
                                    dir,
                                    0,
                                    false,
                                    now,
                                );
                                clock.track_deadline(now.saturating_add(MIN_FAIL_RELAX_MS));
                                let p_now = graph.simulation_eval_probability(
                                    from,
                                    target,
                                    &edge.outpoint,
                                    10_000,
                                    edge.capacity,
                                );
                                ensure!(
                                    p_now == 0.0,
                                    "graph_router_fuzz step={step}: amount=0 fail must yield prob=0.0 immediately, got {p_now}"
                                );
                                tracked_failures.insert(
                                    (eidx, forward),
                                    TrackedFailure {
                                        eidx,
                                        forward,
                                        fail_time: now,
                                        fail_amount: 0,
                                        last_cannot_send: 0,
                                    },
                                );
                            }
                            1 => {
                                // Liquidity failure at `fail_amt` -> track monotonic `cannot_send` recovery.
                                let fail_amt =
                                    rng.range_u64(1_000, (edge.capacity / 2).max(2_000) as u64)
                                        as u128;
                                graph.simulation_record_payment_result(
                                    edge.outpoint.clone(),
                                    dir,
                                    fail_amt,
                                    false,
                                    now,
                                );
                                clock.track_deadline(now.saturating_add(MIN_FAIL_RELAX_MS));
                                let cs_now =
                                    graph.simulation_cannot_send(fail_amt, now, edge.capacity);
                                ensure!(
                                    cs_now >= fail_amt.min(edge.capacity)
                                        && cs_now <= edge.capacity,
                                    "graph_router_fuzz step={step}: cannot_send={cs_now} out of [fail_amt={fail_amt}, cap={}]",
                                    edge.capacity
                                );
                                tracked_failures.insert(
                                    (eidx, forward),
                                    TrackedFailure {
                                        eidx,
                                        forward,
                                        fail_time: now,
                                        fail_amount: fail_amt,
                                        last_cannot_send: cs_now,
                                    },
                                );
                            }
                            _ => {
                                // Payment success clears any tracked failure expectation for this edge/dir.
                                let succ_amt =
                                    rng.range_u64(1_000, edge.capacity as u64) as u128;
                                graph.simulation_record_payment_result(
                                    edge.outpoint.clone(),
                                    dir,
                                    succ_amt,
                                    true,
                                    now,
                                );
                                tracked_failures.remove(&(eidx, forward));
                                let p = graph.simulation_eval_probability(
                                    from,
                                    target,
                                    &edge.outpoint,
                                    succ_amt,
                                    edge.capacity,
                                );
                                ensure!(
                                    (0.0..=1.0).contains(&p) && !p.is_nan(),
                                    "graph_router_fuzz step={step}: invalid probability {p}"
                                );
                            }
                        }
                        history_events += 1;
                    }
                    3 => {
                        let target_idx = rng.range_usize(1, node_count - 1);
                        let req = SendPaymentData {
                            target_pubkey: nodes[target_idx].1,
                            amount: 10_000,
                            payment_hash: Hash256::from([0x11; 32]),
                            invoice: None,
                            final_tlc_expiry_delta: 600_000,
                            tlc_expiry_limit: 24 * 3_600_000,
                            timeout: None,
                            max_fee_amount: Some(500_000),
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
                        let pstate = SendPaymentState::new(req);
                        graph.simulation_set_source(source);
                        let cap_res = graph.find_path_max_capacity(&pstate);
                        graph.simulation_set_source(observer);
                        if let Ok(cap) = cap_res {
                            ensure!(
                                cap > 0,
                                "graph_router_fuzz step={step}: find_path_max_capacity returned zero"
                            );
                            max_cap_ok += 1;
                        }
                    }
                    _ => {
                        let new_now = clock.advance(&mut rng, 120_000);
                        GRAPH_VIRTUAL_TIME_MS.set(new_now);
                        // Verify `PaymentHistory` backoff & recovery across `MIN_FAIL_RELAX_MS`.
                        let mut recovered_keys = Vec::new();
                        for (&key, tf) in &mut tracked_failures {
                            let edge = &edges[tf.eidx];
                            let (from, target) = if tf.forward {
                                (nodes[edge.n1].1, nodes[edge.n2].1)
                            } else {
                                (nodes[edge.n2].1, nodes[edge.n1].1)
                            };
                            let elapsed = new_now.saturating_sub(tf.fail_time);
                            if tf.fail_amount == 0 {
                                let p = graph.simulation_eval_probability(
                                    from,
                                    target,
                                    &edge.outpoint,
                                    10_000,
                                    edge.capacity,
                                );
                                if elapsed < MIN_FAIL_RELAX_MS {
                                    ensure!(
                                        p == 0.0,
                                        "graph_router_fuzz step={step}: amount=0 fail recovered early at elapsed={elapsed}ms < {MIN_FAIL_RELAX_MS}ms (p={p})"
                                    );
                                } else {
                                    ensure!(
                                        p > 0.0 && p <= 1.0,
                                        "graph_router_fuzz step={step}: amount=0 fail did not recover after elapsed={elapsed}ms >= {MIN_FAIL_RELAX_MS}ms (p={p})"
                                    );
                                    zero_fail_recoveries += 1;
                                    recovered_keys.push(key);
                                }
                            } else {
                                let cs = graph.simulation_cannot_send(
                                    tf.fail_amount,
                                    tf.fail_time,
                                    edge.capacity,
                                );
                                ensure!(
                                    cs >= tf.last_cannot_send && cs <= edge.capacity,
                                    "graph_router_fuzz step={step}: cannot_send decreased over time {} -> {cs} (elapsed={elapsed}ms)",
                                    tf.last_cannot_send
                                );
                                if cs > tf.last_cannot_send {
                                    cannot_send_recoveries += 1;
                                }
                                tf.last_cannot_send = cs;
                                if cs == edge.capacity {
                                    recovered_keys.push(key);
                                }
                            }
                        }
                        for k in recovered_keys {
                            tracked_failures.remove(&k);
                        }
                    }
                }
            }

            if steps >= 200 {
                ensure!(
                    routes_found > 0
                        && history_events > 0
                        && max_cap_ok > 0
                        && (zero_fail_recoveries > 0 || cannot_send_recoveries > 0),
                    "graph_router_fuzz anti-vacuity failed: routes={routes_found} history={history_events} max_cap_ok={max_cap_ok} zero_rec={zero_fail_recoveries} cs_rec={cannot_send_recoveries}"
                );
            }

            let mut hasher = ckb_hash::new_blake2b();
            hasher.update(b"graph_router_fuzz");
            for v in [
                routes_found,
                routes_err,
                updates_applied,
                history_events,
                zero_fail_recoveries,
                cannot_send_recoveries,
                max_cap_ok,
                clock.now_ms(),
            ] {
                hasher.update(&v.to_le_bytes());
            }
            let mut out = [0u8; 32];
            hasher.finalize(&mut out);
            Ok(hex::encode(out))
        },
    )
}
