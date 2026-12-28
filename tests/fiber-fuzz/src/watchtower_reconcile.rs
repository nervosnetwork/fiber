//! Stateful micro-fuzzer for real production `fnn::watchtower::WatchtowerStore`,
//! `fnn::fiber::onchain_tlc_reconcile::{parse_commitment_lock, verify_and_select_settlement_data_with_superseded}`,
//! `WatchtowerQuotas`, superseded snapshot reconciliation, local (`for_remote=false`)
//! reconciliation, and `ExpiryClock` deadline boundary jumping.

use std::collections::BTreeMap;

use anyhow::{ensure, Context, Result};
use ckb_hash::blake2b_256;
use ckb_sdk::util::blake160;
use ckb_types::packed::{Bytes as PackedBytes, CellOutput, Script};
use fiber_types::watchtower::settlement_data_witness;
use fiber_types::{
    ChannelFeatures, Hash256, HashAlgorithm, NodeId, Privkey, Pubkey, RevocationData,
    SettlementData, SettlementKey, SettlementTlc, TLCId, WatchChannelKeys,
};
use fnn::ckb::contracts::{get_script_by_contract, try_set_contracts_context, Contract};
use fnn::ckb::tests::test_utils::SIMULATION_MOCK_CONTEXT;
use fnn::fiber::onchain_tlc_reconcile::{
    parse_commitment_lock, verify_and_select_settlement_data_with_superseded,
};
use fnn::lsp_config::WatchtowerQuotas;
use fnn::store::open_store_with_migration;
use fnn::watchtower::WatchtowerStore;
use musig2::{secp::Point, CompactSignature, KeyAggContext};
use secp256k1::{PublicKey, Secp256k1, SecretKey};

use crate::mem_vfs::MemDisk;
use crate::prng::{ExpiryClock, HotColdPool, Ratio, SimPrng};

fn privkey_from_seed(tag: u8, idx: u8) -> (Privkey, Pubkey) {
    let secp = Secp256k1::new();
    let mut raw = [0u8; 32];
    raw[0] = tag;
    raw[31] = idx.saturating_add(1);
    let sk = SecretKey::from_slice(&raw).expect("valid sk");
    let pk = PublicKey::from_secret_key(&secp, &sk);
    (Privkey::from(sk), pk.into())
}

fn build_v2_commitment_lock(
    local_funding: &Pubkey,
    remote_funding: &Pubkey,
    for_remote: bool,
    commitment_number: u64,
    witness_hash: [u8; 20],
) -> Script {
    let pair = if for_remote {
        [*local_funding, *remote_funding]
    } else {
        [*remote_funding, *local_funding]
    };
    let ctx = KeyAggContext::new(pair).expect("valid key agg");
    let xonly = ctx.aggregated_pubkey::<Point>().serialize_xonly();
    let pubkey_hash = &blake2b_256(xonly)[0..20];
    let mut args = [0u8; 58];
    args[0..20].copy_from_slice(pubkey_hash);
    args[28..36].copy_from_slice(&commitment_number.to_be_bytes());
    args[36..56].copy_from_slice(&witness_hash);
    args[57] = ChannelFeatures::V2.bits();
    get_script_by_contract(Contract::CommitmentLock, &args)
}

#[derive(Clone)]
struct WatchedShadow {
    owner: NodeId,
    keys: WatchChannelKeys,
    revocation_num: Option<u64>,
    pending_num: u64,
    same_num_variants: usize,
}

/// Run `steps` stateful WatchtowerStore + on-chain commitment lock reconciliation transitions,
/// verifying quota enforcement, active + superseded + local snapshot reconciliation, 1-bit tamper
/// fail-closed, and 28-prefix SQLite invariants.
pub fn run_watchtower_reconcile_fuzz(seed: u64, steps: usize) -> Result<String> {
    let _ = try_set_contracts_context(
        SIMULATION_MOCK_CONTEXT
            .read()
            .unwrap()
            .contracts_context
            .clone(),
    );

    let mut rng = SimPrng::from_seed(seed).fork("watchtower_reconcile_fuzz");
    let dir = tempfile::tempdir().context("watchtower_reconcile_fuzz tempdir")?;
    let _disk = MemDisk::mount(dir.path());
    let store =
        open_store_with_migration(dir.path(), true, 0, Box::new(|_| true), Box::new(|_| {}))
            .map_err(|e| anyhow::anyhow!("open_store_with_migration: {e}"))?;

    let quotas = WatchtowerQuotas {
        max_channels_per_node: 4,
        max_channels_total: 8,
        max_preimages_per_node: 16,
        max_preimages_total: 32,
    };

    let owners: Vec<(Vec<u8>, NodeId)> = vec![
        (Vec::new(), NodeId::local()),
        (
            b"tenant-alpha".to_vec(),
            NodeId::from_bytes(b"tenant-alpha".to_vec()),
        ),
        (
            b"tenant-beta".to_vec(),
            NodeId::from_bytes(b"tenant-beta".to_vec()),
        ),
        (
            b"tenant-gamma".to_vec(),
            NodeId::from_bytes(b"tenant-gamma".to_vec()),
        ),
    ];
    let channel_ids: Vec<Hash256> = (0..12u8)
        .map(|i| {
            let mut b = [0u8; 32];
            b[0] = i.saturating_add(1);
            b[31] = 0x55;
            Hash256::from(b)
        })
        .collect();
    let cid_pool = HotColdPool::new(channel_ids, 4);

    let mut clock = ExpiryClock::new(1_700_000_000_000);
    let mut watched: BTreeMap<(Vec<u8>, Hash256), WatchedShadow> = BTreeMap::new();
    let mut verified_matches: u64 = 0;
    let mut superseded_matches: u64 = 0;
    let mut local_matches: u64 = 0;
    let mut tampered_rejects: u64 = 0;
    let mut quota_rejects: u64 = 0;
    let mut budget_rejects: u64 = 0;
    let mut revocations: u64 = 0;

    // Keep Swarm weight diversity while guaranteeing mandatory producer, updater, and verifier
    // ops remain active on every seed and keeping remove/revocation from starving superseded checks.
    let mut op_weights = rng.enum_weights::<6>(4);
    for mandatory in [0usize, 1, 3] {
        if op_weights[mandatory] == 0 {
            op_weights[mandatory] = rng.range_u64(3, 10);
        }
    }
    op_weights[1] = op_weights[1].max(4);
    op_weights[4] = op_weights[4].min(3);
    let audit_stride = (steps / 25).max(64);

    for step in 0..steps {
        match rng.choose_weighted(&op_weights) {
            0 => {
                let (owner_bytes, owner) = owners[rng.index(owners.len())].clone();
                let cid = *cid_pool.pick(&mut rng);
                let idx = cid.as_ref()[0];
                let (loc_settle_sk, _loc_settle_pk) = privkey_from_seed(0x11, idx);
                let (_, rem_settle_pk) = privkey_from_seed(0x22, idx);
                let (_, loc_fund_pk) = privkey_from_seed(0x33, idx);
                let (_, rem_fund_pk) = privkey_from_seed(0x44, idx);
                let keys = WatchChannelKeys {
                    local_settlement: SettlementKey::Local(loc_settle_sk),
                    remote_settlement: rem_settle_pk,
                    local_funding: loc_fund_pk,
                    remote_funding: rem_fund_pk,
                };
                let init_settlement = SettlementData {
                    local_amount: 500_000_000,
                    remote_amount: 500_000_000,
                    tlcs: vec![],
                };
                let key = (owner_bytes.clone(), cid);
                let already = watched.contains_key(&key);
                // Production `WatchtowerQuotaCounts` counts only remote tenants (`owner != NodeId::local()`).
                let owner_count = if owner_bytes.is_empty() {
                    0
                } else {
                    watched.keys().filter(|(o, _)| o == &owner_bytes).count()
                };
                let remote_total_count = watched.keys().filter(|(o, _)| !o.is_empty()).count();
                let res = store.insert_watch_channel_checked(
                    owner.clone(),
                    cid,
                    None,
                    keys.clone(),
                    init_settlement,
                    ChannelFeatures::V2,
                    &quotas,
                );
                if already {
                    ensure!(
                        res == Ok(false),
                        "watchtower_reconcile_fuzz step={step}: duplicate insert expected Ok(false), got {res:?}"
                    );
                } else if owner_count >= quotas.max_channels_per_node
                    || remote_total_count >= quotas.max_channels_total
                {
                    ensure!(
                        res.is_err(),
                        "watchtower_reconcile_fuzz step={step}: quota exceeded (owner={owner_count}, remote_total={remote_total_count}) but insert succeeded!"
                    );
                    quota_rejects += 1;
                } else {
                    ensure!(
                        res == Ok(true),
                        "watchtower_reconcile_fuzz step={step}: valid insert failed: {res:?}"
                    );
                    watched.insert(
                        key,
                        WatchedShadow {
                            owner,
                            keys,
                            revocation_num: None,
                            pending_num: 0,
                            same_num_variants: 1,
                        },
                    );
                }
            }
            1 => {
                if watched.is_empty() {
                    continue;
                }
                let pick = rng.index(watched.len());
                let ((_, cid), entry) = watched.iter_mut().nth(pick).unwrap();
                // Bias toward same-number updates when we have few variants so superseded
                // snapshots accumulate reliably, and advance commitment_number once budget nears
                // MAX_SETTLEMENT_VARIANTS (or randomly).
                let same_num = entry.same_num_variants < 16 && rng.chance(Ratio::new(2, 3));
                let target_num = if same_num {
                    entry.pending_num
                } else {
                    entry.pending_num.saturating_add(1)
                };
                let expiry = clock.now_ms() + rng.range_u64(10_000, 300_000);
                clock.track_deadline(expiry);
                let (tlc_sk, _) = privkey_from_seed(0x55, (step % 250) as u8);
                let (_, tlc_rem_pk) = privkey_from_seed(0x66, (step % 250) as u8);
                let mut ph = [0u8; 32];
                ph[0..8].copy_from_slice(&(step as u64).to_le_bytes());
                let tlc_amt = rng.range_u64(10_000, 100_000_000) as u128;
                let data = SettlementData {
                    local_amount: 500_000_000 - tlc_amt,
                    remote_amount: 500_000_000,
                    tlcs: vec![SettlementTlc {
                        tlc_id: TLCId::Offered(step as u64),
                        hash_algorithm: HashAlgorithm::CkbHash,
                        payment_amount: tlc_amt,
                        payment_hash: Hash256::from(ph),
                        expiry,
                        local_key: Some(tlc_sk),
                        local_key_pubkey: None,
                        local_key_commitment_number: None,
                        remote_key: tlc_rem_pk,
                    }],
                };
                let res = store.update_pending_remote_settlement(
                    entry.owner.clone(),
                    *cid,
                    target_num,
                    data,
                );
                match res {
                    Ok(()) => {
                        if target_num > entry.pending_num {
                            entry.pending_num = target_num;
                            entry.same_num_variants = 1;
                        } else {
                            entry.same_num_variants += 1;
                        }
                    }
                    Err(err) if err.contains("budget") => {
                        // Production MAX_SETTLEMENT_VARIANTS cap enforced cleanly.
                        budget_rejects += 1;
                    }
                    Err(err) => {
                        anyhow::bail!(
                            "watchtower_reconcile_fuzz step={step}: unexpected update_pending_remote_settlement error: {err}"
                        );
                    }
                }
            }
            2 => {
                if watched.is_empty() {
                    continue;
                }
                let pick = rng.index(watched.len());
                let ((_, cid), entry) = watched.iter_mut().nth(pick).unwrap();
                let next_rev = entry.revocation_num.map_or(0, |n| n + 1);
                let remote_sd = SettlementData {
                    local_amount: 450_000_000,
                    remote_amount: 550_000_000,
                    tlcs: vec![],
                };
                let rev = RevocationData {
                    commitment_number: next_rev,
                    aggregated_signature: CompactSignature::from_bytes(&[0x11; 64])
                        .expect("valid sig bytes"),
                    output: CellOutput::default(),
                    output_data: PackedBytes::default(),
                };
                store.update_revocation(entry.owner.clone(), *cid, rev, remote_sd);
                entry.revocation_num = Some(next_rev);
                if next_rev >= entry.pending_num {
                    entry.pending_num = next_rev + 1;
                    entry.same_num_variants = 1;
                }
                revocations += 1;
            }
            3 => {
                if watched.is_empty() {
                    continue;
                }
                let pick = rng.index(watched.len());
                let ((_, cid), entry) = watched.iter().nth(pick).unwrap();
                let ch_data = store
                    .get_watch_channel(&entry.owner, cid)
                    .with_context(|| format!("missing watched channel {cid} at step={step}"))?;
                let superseded = store.get_superseded_remote_settlements(&entry.owner, cid);

                // 3a. Reconcile active `pending_remote_settlement_data` (`for_remote = true`).
                let target_sd = ch_data.pending_remote_settlement_data.clone();
                let witness = settlement_data_witness(
                    &target_sd,
                    true,
                    ch_data.local_settlement_pubkey(),
                    ch_data.remote_settlement_key,
                )
                .map_err(|e| anyhow::anyhow!("settlement_data_witness: {e}"))?;
                let wh: [u8; 20] = blake160(&witness).into();
                let lock = build_v2_commitment_lock(
                    &entry.keys.local_funding,
                    &entry.keys.remote_funding,
                    true,
                    entry.pending_num,
                    wh,
                );
                let parsed = parse_commitment_lock(
                    &lock,
                    &entry.keys.local_funding,
                    &entry.keys.remote_funding,
                )
                .context("parse valid V2 commitment lock")?;
                ensure!(parsed.for_remote && parsed.commitment_number == entry.pending_num);
                let selected =
                    verify_and_select_settlement_data_with_superseded(&ch_data, &superseded, &lock);
                ensure!(
                    selected.is_some_and(|(is_rem, num, sd)| {
                        is_rem && num == entry.pending_num && *sd == target_sd
                    }),
                    "watchtower_reconcile_fuzz step={step}: valid pending remote lock failed to resolve"
                );
                verified_matches += 1;

                // 3b. Reconcile an older SUPERSEDED remote snapshot (prefer the picked channel,
                // or fall back to any watched channel that currently holds superseded snapshots).
                let sup_candidate = if let Some(sd) = superseded
                    .iter()
                    .find(|sd| **sd != target_sd && **sd != ch_data.remote_settlement_data)
                {
                    Some((ch_data.clone(), entry.keys.clone(), entry.pending_num, superseded.clone(), sd.clone()))
                } else {
                    watched.iter().find_map(|((_, other_cid), other_entry)| {
                        let other_ch = store.get_watch_channel(&other_entry.owner, other_cid)?;
                        let other_sup = store
                            .get_superseded_remote_settlements(&other_entry.owner, other_cid);
                        let sd = other_sup.iter().find(|sd| {
                            **sd != other_ch.pending_remote_settlement_data
                                && **sd != other_ch.remote_settlement_data
                        })?;
                        Some((
                            other_ch,
                            other_entry.keys.clone(),
                            other_entry.pending_num,
                            other_sup.clone(),
                            sd.clone(),
                        ))
                    })
                };
                if let Some((sup_ch, sup_keys, sup_num, sup_list, sup_sd)) = sup_candidate {
                    let sup_witness = settlement_data_witness(
                        &sup_sd,
                        true,
                        sup_ch.local_settlement_pubkey(),
                        sup_ch.remote_settlement_key,
                    )
                    .map_err(|e| anyhow::anyhow!("superseded witness: {e}"))?;
                    let sup_wh: [u8; 20] = blake160(&sup_witness).into();
                    let sup_lock = build_v2_commitment_lock(
                        &sup_keys.local_funding,
                        &sup_keys.remote_funding,
                        true,
                        sup_num,
                        sup_wh,
                    );
                    let sup_sel = verify_and_select_settlement_data_with_superseded(
                        &sup_ch,
                        &sup_list,
                        &sup_lock,
                    );
                    ensure!(
                        sup_sel.is_some_and(|(is_rem, num, sd)| {
                            is_rem && num == sup_num && *sd == sup_sd
                        }),
                        "watchtower_reconcile_fuzz step={step}: superseded snapshot num={sup_num} failed to resolve!"
                    );
                    // Also prove that passing an empty superseded slice misses it!
                    ensure!(
                        verify_and_select_settlement_data_with_superseded(
                            &sup_ch,
                            &[],
                            &sup_lock,
                        )
                        .is_none(),
                        "watchtower_reconcile_fuzz step={step}: superseded snapshot unexpectedly matched without superseded list"
                    );
                    superseded_matches += 1;
                }

                // 3c. Reconcile local commitment lock (`for_remote = false`).
                let local_sd = &ch_data.local_settlement_data;
                let local_num = entry.pending_num;
                let loc_witness = settlement_data_witness(
                    local_sd,
                    false,
                    ch_data.local_settlement_pubkey(),
                    ch_data.remote_settlement_key,
                )
                .map_err(|e| anyhow::anyhow!("local witness: {e}"))?;
                let loc_wh: [u8; 20] = blake160(&loc_witness).into();
                let loc_lock = build_v2_commitment_lock(
                    &entry.keys.local_funding,
                    &entry.keys.remote_funding,
                    false,
                    local_num,
                    loc_wh,
                );
                let loc_sel = verify_and_select_settlement_data_with_superseded(
                    &ch_data,
                    &superseded,
                    &loc_lock,
                );
                ensure!(
                    loc_sel.is_some_and(|(is_rem, num, sd)| {
                        !is_rem && num == local_num && sd == local_sd
                    }),
                    "watchtower_reconcile_fuzz step={step}: local commitment lock (for_remote=false) failed to resolve!"
                );
                local_matches += 1;

                // 3d. Tamper 1 bit of witness_hash -> MUST fail closed (`None`)!
                let mut bad_wh = wh;
                bad_wh[step % 20] ^= 1 << (step % 8);
                let bad_lock = build_v2_commitment_lock(
                    &entry.keys.local_funding,
                    &entry.keys.remote_funding,
                    true,
                    entry.pending_num,
                    bad_wh,
                );
                ensure!(
                    verify_and_select_settlement_data_with_superseded(
                        &ch_data,
                        &superseded,
                        &bad_lock
                    )
                    .is_none(),
                    "watchtower_reconcile_fuzz step={step}: 1-bit tampered witness_hash was unexpectedly accepted!"
                );
                tampered_rejects += 1;
            }
            4 => {
                if watched.is_empty() {
                    continue;
                }
                let pick = rng.index(watched.len());
                let (key, owner) = {
                    let (k, e) = watched.iter().nth(pick).unwrap();
                    (k.clone(), e.owner.clone())
                };
                let removed = store.remove_watch_channel(owner.clone(), key.1);
                ensure!(
                    removed,
                    "watchtower_reconcile_fuzz step={step}: remove_watch_channel returned false for watched channel"
                );
                watched.remove(&key);
                ensure!(
                    store.get_watch_channel(&owner, &key.1).is_none(),
                    "watchtower_reconcile_fuzz step={step}: removed channel still readable"
                );
            }
            _ => {
                let _ = clock.advance(&mut rng, 60_000);
            }
        }

        // Unconditional periodic 28-prefix store audit.
        if step > 0 && step % audit_stride == 0 {
            fnn::simulation::verify_all_store_invariants(&store)
                .map_err(|e| anyhow::anyhow!("step={step} store invariant failed: {e}"))?;
        }
    }

    fnn::simulation::verify_all_store_invariants(&store)
        .map_err(|e| anyhow::anyhow!("final watchtower store invariant failed: {e}"))?;
    let live_entries = store.get_watch_channels_with_nodes();
    let live_count = live_entries.len();
    let remote_live_count = live_entries
        .iter()
        .filter(|(owner, _)| *owner != NodeId::local())
        .count();
    ensure!(
        live_count == watched.len() && remote_live_count <= quotas.max_channels_total,
        "watchtower_reconcile_fuzz: live_count={live_count} != shadow {} (remote={remote_live_count}, max={})",
        watched.len(),
        quotas.max_channels_total
    );
    if steps >= 200 {
        ensure!(
            verified_matches > 0
                && superseded_matches > 0
                && local_matches > 0
                && tampered_rejects > 0,
            "watchtower_reconcile_fuzz anti-vacuity failed: verified={verified_matches} superseded={superseded_matches} local={local_matches} tampered={tampered_rejects}"
        );
    }

    let mut hasher = ckb_hash::new_blake2b();
    hasher.update(b"watchtower_reconcile_fuzz");
    for v in [
        verified_matches,
        superseded_matches,
        local_matches,
        tampered_rejects,
        quota_rejects,
        budget_rejects,
        revocations,
        live_count as u64,
    ] {
        hasher.update(&v.to_le_bytes());
    }
    let mut out = [0u8; 32];
    hasher.finalize(&mut out);
    Ok(hex::encode(out))
}
