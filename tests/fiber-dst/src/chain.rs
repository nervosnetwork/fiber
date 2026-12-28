//! Shared in-memory CKB chain wrapper and inspection helpers for Fiber DST.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock as StdRwLock};

use ckb_jsonrpc_types::{
    BlockNumber, CellWithStatus, HeaderView, JsonBytes, OutPoint as JsonOutPoint, OutputsValidator,
    Timestamp, Transaction as JsonTransaction, TransactionWithStatusResponse, Uint32,
};
use ckb_sdk::{
    rpc::ckb_indexer::{Cell, Order, Pagination, SearchKey, Tx},
    traits::CellCollector,
    RpcError,
};
use ckb_types::{
    core::{tx_pool::TxStatus, TransactionView},
    packed::{CellDep, CellOutput, OutPoint, Script, Transaction},
    prelude::{Builder, Entity, IntoTransactionView, Unpack},
    H256,
};
use fnn::ckb::contracts::{get_cell_deps, get_cell_deps_count, get_script_by_contract, Contract};
use fnn::ckb::signer::LocalSigner;
use fnn::ckb::tests::test_utils::MockChainState;
use fnn::fiber::onchain_tlc_reconcile::verify_and_select_settlement_data_with_superseded;
use fnn::fiber::{FiberConfig, Privkey};
use fnn::fiber_types::{Hash256, NodeId};
use fnn::simulation::SimulatedNode;
use fnn::store::Store;
use fnn::watchtower::{WatchtowerActor, WatchtowerChain, WatchtowerMessage, WatchtowerStore};
use ractor::{Actor, ActorRef};

use crate::chain_fault::{ChainEndpoint, SimulatedChainAccess};
use crate::tx_mutator::{OnChainTxMutator, TxMutatorStats};
use crate::watchtower_chain::{
    live_cells, SimulatedChainClock, SimulatedNodeCkbBackend, SimulatedWatchtowerChain,
};

/// Chain state shared by all simulated nodes and retained across host crashes.
#[derive(Clone)]
pub struct SimulatedChain {
    state: Arc<StdRwLock<MockChainState>>,
    clock: Arc<SimulatedChainClock>,
    mempool_delay_steps: Arc<AtomicUsize>,
    watchtower_rbf_probe_enabled: bool,
    watchtower_rbf_rejection: Arc<Mutex<Option<WatchtowerRbfRejection>>>,
    rbf_storm_remaining: Arc<AtomicUsize>,
    tx_mutator: OnChainTxMutator,
    funded_wallets: Arc<Mutex<BTreeSet<[u8; 20]>>>,
    auto_topup: Arc<AtomicBool>,
    stage_next_watchtower_tx: Arc<AtomicBool>,
    peak_min_fee_rate: Arc<AtomicU64>,
}

impl Default for SimulatedChain {
    fn default() -> Self {
        let clock = Arc::new(SimulatedChainClock::default());
        let mut state = MockChainState::default();
        let initial_min_fee_rate = state.min_fee_rate;
        state.driver = Some(clock.clone());
        Self {
            state: Arc::new(StdRwLock::new(state)),
            clock,
            mempool_delay_steps: Arc::new(AtomicUsize::new(0)),
            watchtower_rbf_probe_enabled: false,
            watchtower_rbf_rejection: Arc::default(),
            rbf_storm_remaining: Arc::new(AtomicUsize::new(0)),
            tx_mutator: OnChainTxMutator::default(),
            funded_wallets: Arc::default(),
            auto_topup: Arc::new(AtomicBool::new(true)),
            stage_next_watchtower_tx: Arc::new(AtomicBool::new(false)),
            peak_min_fee_rate: Arc::new(AtomicU64::new(initial_min_fee_rate)),
        }
    }
}

impl SimulatedChain {
    /// Enable probabilistic, contract-gated on-chain transaction mutation for this run.
    pub fn enable_tx_mutator(&self, seed: u64) {
        self.tx_mutator.enable(seed);
    }

    pub fn tx_mutator(&self) -> &OnChainTxMutator {
        &self.tx_mutator
    }

    pub fn tx_mutator_stats(&self) -> TxMutatorStats {
        self.tx_mutator.stats()
    }

    /// Take or mint a spendable adversary wallet cell on the simulated chain.
    pub fn take_or_mint_adversary_cell(&self, min_shannons: u64) -> (OutPoint, u64) {
        self.clock.activate();
        crate::tx_mutator::take_or_mint_adversary_cell(
            &mut self.state.write().unwrap(),
            min_shannons,
        )
    }

    /// Control automatic wallet UTXO top-up in the simulated cell collector.
    /// Disabling this allows extreme tests to intentionally exhaust wallet UTXOs.
    #[allow(dead_code)]
    pub fn set_auto_topup(&self, enabled: bool) {
        self.auto_topup.store(enabled, Ordering::Relaxed);
    }

    /// Current simulated CKB block tip height (read-only, poison-safe for failure diagnostics).
    pub fn tip_number(&self) -> u64 {
        use fnn::ckb::tests::test_utils::SimulatedChainDriver;
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        self.clock.current_tip(&state).number()
    }

    /// Harness-only coinbase/faucet mint helper that injects initial UTXOs into
    /// `MockChainState` without bypassing `submit_transaction` script checks.
    pub fn mint_genesis_tx(&self, tx: TransactionView) -> Hash256 {
        let hash: Hash256 = tx.hash().into();
        self.clock.activate();
        self.state.write().unwrap().mint_genesis_tx(tx);
        hash
    }

    /// Deterministically pre-fund a `Secp256k1Lock` wallet with spendable CKB UTXOs
    /// (idempotent per 20-byte pubkey hash so node restarts do not double-mint).
    pub fn ensure_wallet_funded(&self, lock: &Script) {
        use ckb_types::core::{Capacity, TransactionBuilder};
        use ckb_types::prelude::Pack;

        let args = lock.args().raw_data();
        if args.len() == 20 {
            let mut hash = [0u8; 20];
            hash.copy_from_slice(&args);
            if !self
                .funded_wallets
                .lock()
                .expect("funded wallets lock")
                .insert(hash)
            {
                return;
            }
        }
        self.clock.activate();
        let mut state = self.state.write().unwrap();
        let nonce = state.txs.len() as u64;
        let mut builder = TransactionBuilder::default();
        for _ in 0..16 {
            builder = builder
                .output(
                    CellOutput::new_builder()
                        .capacity(Capacity::shannons(500_000 * 100_000_000).pack())
                        .lock(lock.clone())
                        .build(),
                )
                .output_data(ckb_types::packed::Bytes::default());
        }
        let tx = builder
            .witness(ckb_types::bytes::Bytes::from(nonce.to_le_bytes().to_vec()).pack())
            .build();
        state.mint_genesis_tx(tx);
    }

    /// Sign all `Secp256k1Lock` inputs matching `key` in `tx` using real
    /// `secp256k1_blake160_sighash_all` signatures.
    pub fn sign_secp256k1_tx(
        &self,
        tx: TransactionView,
        key: &Privkey,
    ) -> anyhow::Result<TransactionView> {
        let state = self.state.read().unwrap();
        crate::tx_mutator::resign_secp256k1_inputs(&state, tx, key)
            .ok_or_else(|| anyhow::anyhow!("failed to sign secp256k1 inputs"))
    }

    /// Start a Fiber node connected to this shared simulated chain.
    /// Every node runs the real production `CkbChainActor` + `CkbTxTracingActor`
    /// backed by `SimulatedNodeCkbBackend`.
    #[allow(clippy::too_many_arguments)]
    pub async fn start_node(
        &self,
        config: FiberConfig,
        private_key: Privkey,
        entropy: [u8; 32],
        store: Store,
        access: SimulatedChainAccess,
        control: Arc<dyn fnn::fiber::network::P2pServiceControl>,
        gossip_transport: Option<Arc<dyn fnn::fiber::gossip::SimulatedGossipTransport>>,
    ) -> anyhow::Result<SimulatedNode> {
        self.clock.activate();
        let wallet_lock = Self::wallet_lock_script(private_key.clone());
        self.ensure_wallet_funded(&wallet_lock);
        access.attach_tx_mutator(self.state.clone(), self.tx_mutator.clone());
        let actor_backend = Arc::new(SimulatedNodeCkbBackend::new(
            self.state.clone(),
            self.clock.clone(),
            access.clone(),
            self.tx_mutator.clone(),
            private_key.clone(),
            self.auto_topup.clone(),
        ));
        fnn::simulation::start_node(
            config,
            private_key,
            entropy,
            store,
            self.state.clone(),
            actor_backend,
            Arc::new(access),
            control,
            gossip_transport,
        )
        .await
    }

    /// Start the real watchtower using in-memory CKB RPC. An observer with
    /// `can_submit = false` verifies witnesses without funding or spending cells.
    pub async fn start_watchtower(
        &self,
        store: Store,
        signer: Privkey,
        access: SimulatedChainAccess,
        can_submit: bool,
        signing_events: fnn::signing::SigningEvents,
    ) -> anyhow::Result<(ActorRef<WatchtowerMessage>, tokio::task::JoinHandle<()>)> {
        let chain = SimulatedWatchtowerChain::new(
            self.state.clone(),
            self.clock.clone(),
            access.clone(),
            signer,
            self.tx_mutator.clone(),
            can_submit,
            self.stage_next_watchtower_tx.clone(),
        )?;
        let signer = chain.signer();
        let chain: Arc<dyn WatchtowerChain> = if can_submit {
            Arc::new(RbfWatchtowerChain {
                chain,
                state: self.state.clone(),
                access,
                rejection: self.watchtower_rbf_rejection.clone(),
                rbf_storm_remaining: self.rbf_storm_remaining.clone(),
                signer: *signer.pubkey_hash(),
            })
        } else {
            Arc::new(chain)
        };
        let actor = WatchtowerActor::new(store)
            .with_signing_events(signing_events)
            .with_signer(signer)
            .with_chain(chain);
        Ok(Actor::spawn(None, actor, Default::default()).await?)
    }

    /// Verify CKB `since` maturity for all `inputs` against the simulated chain clock & UTXO set.
    pub fn verify_inputs_maturity(
        &self,
        inputs: &[ckb_types::packed::CellInput],
    ) -> anyhow::Result<()> {
        let state = self.state.read().unwrap();
        self.clock.verify_inputs_maturity(&state, inputs)
    }

    /// Arm a one-shot hook causing the next watchtower `send_transaction` to stage the tx in
    /// `TxStatus::Pending` instead of immediately committing it to a block.
    pub fn arm_stage_next_watchtower_tx(&self) {
        self.stage_next_watchtower_tx.store(true, Ordering::Release);
    }

    /// Return the hash of a non-committed (`Pending`/`Proposed`) transaction spending `outpoint`.
    pub fn pending_tx_spending(&self, outpoint: &OutPoint) -> Option<Hash256> {
        let state = self.state.read().unwrap();
        state.txs.iter().find_map(|(hash, record)| {
            (!matches!(record.tx_status, TxStatus::Committed(..))
                && record
                    .transaction
                    .as_ref()
                    .is_some_and(|tx| tx.input_pts_iter().any(|op| op == *outpoint)))
            .then_some(*hash)
        })
    }

    /// Stage a transaction in `Pending` mempool state before proposal and confirmation.
    pub fn stage_pending_tx(&self, tx: TransactionView) {
        self.record_competing_spend(&tx);
        self.clock.activate();
        self.state.write().unwrap().stage_pending_tx(tx);
    }

    /// Advance a `Pending` mempool transaction to `Proposed`.
    pub fn propose_staged_tx(&self, hash: Hash256) -> bool {
        self.state.write().unwrap().propose_staged_tx(hash)
    }

    /// Confirm a `Pending` or `Proposed` transaction into a simulated committed block.
    pub fn commit_staged_tx(&self, hash: Hash256) -> Result<(), ckb_sdk::RpcError> {
        self.clock.activate();
        self.state.write().unwrap().commit_staged_tx(hash)
    }

    /// Insert a synthetic committed transaction directly into mock chain state
    /// (bypassing script verification) for adversarial on-chain observation tests.
    pub fn inject_committed_tx_unchecked(&self, tx: TransactionView) {
        self.clock.activate();
        let hash: Hash256 = tx.hash().into();
        let mut state = self.state.write().unwrap();
        let block_num = state.txs.len() as u64 + 1;
        state.txs.insert(
            hash,
            fnn::ckb::client::GetTxResponse {
                transaction: Some(tx),
                tx_status: TxStatus::Committed(block_num, Hash256::from([0xee; 32]).into(), 0),
            },
        );
    }

    /// Simulate a 1-block chain reorg rolling a committed transaction back to `Pending`.
    pub fn reorg_committed_tx(&self, hash: Hash256) -> bool {
        self.state.write().unwrap().reorg_committed_tx(hash)
    }

    /// Simulate a deep multi-block chain reorg rolling back `depth` blocks (e.g. 4-6 blocks):
    /// rolls all transactions committed above `tip - depth` back to `Pending`, un-consumes their
    /// spent inputs, and decrements the chain tip by `depth`.
    pub fn reorg_depth_blocks(&self, depth: u64) -> Vec<Hash256> {
        let mut state = self.state.write().unwrap();
        let current_tip = state
            .txs
            .values()
            .filter_map(|record| match record.tx_status {
                TxStatus::Committed(block_num, _, _) => Some(block_num),
                _ => None,
            })
            .max()
            .unwrap_or(0);
        let cutoff = current_tip.saturating_sub(depth);
        let mut rolled_back: Vec<(u64, Hash256)> = state
            .txs
            .iter()
            .filter_map(|(&hash, record)| match record.tx_status {
                TxStatus::Committed(block_num, _, _) if block_num > cutoff => {
                    Some((block_num, hash))
                }
                _ => None,
            })
            .collect();
        // Roll back newest blocks first so dependent spends release inputs in reverse order.
        rolled_back.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let mut hashes = Vec::with_capacity(rolled_back.len());
        for (_, hash) in rolled_back {
            if state.reorg_committed_tx(hash) {
                hashes.push(hash);
            }
        }
        hashes
    }

    /// Arm a consecutive multi-RBF `-1111` (`PoolRejectedRBF`) storm on watchtower submissions.
    pub fn arm_rbf_storm(&self, rejections: usize) {
        self.rbf_storm_remaining.store(rejections, Ordering::SeqCst);
    }

    /// Return how many RBF storm rejections remain armed.
    pub fn rbf_storm_remaining(&self) -> usize {
        self.rbf_storm_remaining.load(Ordering::SeqCst)
    }

    /// Set the simulated CKB mempool minimum fee rate in shannons/KB (`0` disables `-1104`
    /// fee-rate rejection; e.g. `1000` is CKB's default, `2000..=5000` simulates fee spikes).
    pub fn set_min_fee_rate(&self, rate_shannons_per_kb: u64) {
        self.state.write().unwrap().min_fee_rate = rate_shannons_per_kb;
        self.peak_min_fee_rate
            .fetch_max(rate_shannons_per_kb, Ordering::Relaxed);
    }

    /// Return the current simulated mempool minimum fee rate in shannons/KB.
    pub fn min_fee_rate(&self) -> u64 {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .min_fee_rate
    }

    /// Return the peak simulated mempool minimum fee rate observed during this run (shannons/KB).
    pub fn peak_min_fee_rate(&self) -> u64 {
        self.peak_min_fee_rate.load(Ordering::Relaxed)
    }

    /// Return the cumulative count of `-1104` (`PoolRejectedTransactionByMinFeeRate`) rejections.
    pub fn min_fee_rate_rejections(&self) -> u64 {
        self.state.read().unwrap().min_fee_rate_rejections
    }

    /// Stage a transaction directly in `TxStatus::Rejected(reason)` in the simulated tx-pool
    /// (hidden from `get_transaction` `only_committed = true`, visible via `get_transaction_status`).
    pub fn stage_rejected_tx(&self, tx: ckb_types::core::TransactionView, reason: &str) {
        let hash: Hash256 = tx.hash().into();
        self.state.write().unwrap().txs.insert(
            hash,
            fnn::ckb::client::GetTxResponse {
                transaction: Some(tx),
                tx_status: TxStatus::Rejected(reason.to_owned()),
            },
        );
    }

    /// Evict a non-committed (`Pending`, `Proposed`, or `Rejected`) transaction from the
    /// simulated mempool so `get_transaction` returns `Unknown` and competing transactions
    /// spending the same inputs can replace it.
    pub fn drop_reorged_tx(&self, tx_hash: Hash256) -> bool {
        let mut state = self.state.write().unwrap();
        let can_drop = state
            .txs
            .get(&tx_hash)
            .is_some_and(|record| !matches!(record.tx_status, TxStatus::Committed(..)));
        if !can_drop {
            return false;
        }
        state.txs.remove(&tx_hash);
        state
            .tx_notifications
            .send(fnn::ckb::tests::test_utils::MockTxNotification::Tx(
                fnn::ckb::CkbTxTracingResult::new(tx_hash, TxStatus::Unknown),
            ));
        true
    }

    /// Reorg a committed transaction (un-consuming its inputs) and evict it from the
    /// mempool so a competing transaction spending the same funding outpoint can confirm.
    pub fn reorg_and_evict_tx(&self, tx_hash: Hash256) -> bool {
        self.reorg_committed_tx(tx_hash) && self.drop_reorged_tx(tx_hash)
    }

    /// Configure the opt-in deterministic mempool confirmation delay (in steps) used when
    /// staging competing or delayed transactions before proposal and commitment.
    pub fn set_mempool_delay_steps(&self, steps: usize) {
        self.mempool_delay_steps.store(steps, Ordering::Relaxed);
    }

    /// Return the configured opt-in deterministic mempool confirmation delay (in steps).
    pub fn mempool_delay_steps(&self) -> usize {
        self.mempool_delay_steps.load(Ordering::Relaxed)
    }

    /// Advance a staged mempool transaction by one deterministic step:
    /// - while `*remaining_steps > 1`, keeps it `Pending` and decrements `*remaining_steps`;
    /// - when `*remaining_steps == 1`, promotes it to `Proposed` and sets `*remaining_steps = 0`;
    /// - when `*remaining_steps == 0`, commits it on chain and returns `Ok(true)`.
    pub fn advance_mempool_step(
        &self,
        tx_hash: Hash256,
        remaining_steps: &mut usize,
    ) -> Result<bool, ckb_sdk::RpcError> {
        if *remaining_steps > 1 {
            *remaining_steps -= 1;
            return Ok(false);
        }
        if *remaining_steps == 1 {
            *remaining_steps = 0;
            let _ = self.propose_staged_tx(tx_hash);
            return Ok(false);
        }
        self.commit_staged_tx(tx_hash)?;
        Ok(true)
    }

    /// Enable the scoped one-shot settlement rejection for this simulation.
    pub(crate) fn enable_watchtower_rbf_probe(&mut self) {
        self.watchtower_rbf_probe_enabled = true;
    }

    /// Reject the first watchtower submission spending this commitment output.
    /// Dropping the returned guard disarms the rejection on every exit path.
    pub(crate) fn arm_watchtower_rbf_rejection(
        &self,
        commitment: Hash256,
    ) -> anyhow::Result<Option<WatchtowerRbfGuard>> {
        if !self.watchtower_rbf_probe_enabled {
            return Ok(None);
        }
        let mut slot = self.watchtower_rbf_rejection.lock().unwrap();
        anyhow::ensure!(slot.is_none(), "watchtower RBF rejection already armed");
        *slot = Some(WatchtowerRbfRejection {
            outpoint: OutPoint::new(commitment.into(), 0),
            rejected: None,
            retry: None,
        });
        Ok(Some(WatchtowerRbfGuard {
            rejection: self.watchtower_rbf_rejection.clone(),
        }))
    }

    /// Arm a `-1111` tx-pool duplicate/conflict RPC rejection for the next submission of `hash`.
    pub fn arm_tx_pool_conflict(&self, hash: Hash256) {
        self.state.write().unwrap().arm_tx_pool_conflict(hash);
    }

    /// Submit a transaction directly through `MockChainState::submit_transaction`
    /// (passing through the probabilistic contract-gated tx mutator when enabled).
    pub fn submit_tx(&self, tx: TransactionView) -> Result<(), ckb_sdk::RpcError> {
        self.record_competing_spend(&tx);
        let mut state = self.state.write().unwrap();
        self.tx_mutator.submit_with_mutation(&mut state, tx, None)?;
        Ok(())
    }

    /// Submit a transaction directly without further mutator wrapping (used by
    /// already-mutated adversarial settlement builders that record their own telemetry).
    pub fn submit_tx_raw(&self, tx: TransactionView) -> Result<(), ckb_sdk::RpcError> {
        self.record_competing_spend(&tx);
        self.state.write().unwrap().submit_transaction(tx)
    }

    /// Record a candidate spend transaction in the `CompetingSpendGraph` for future reorg
    /// switching without immediately submitting it on chain.
    pub fn record_competing_spend(&self, tx: &TransactionView) {
        self.clock.record_competing_spend(tx);
    }

    /// Return all ever-recorded competing spend transaction hashes for `outpoint` in
    /// deterministic `Hash256` order.
    pub fn competing_spends_for(&self, outpoint: &OutPoint) -> Vec<Hash256> {
        self.clock.competing_spends_for(outpoint)
    }

    /// Atomically reorg away the currently confirmed spend of `outpoint` (if any and distinct
    /// from `replacement_tx`) and confirm the recorded `replacement_tx` instead.
    /// Returns `Ok(previous_confirmed_tx)` on switch, or `Ok(None)` if `replacement_tx` is
    /// already the confirmed spend.
    pub fn reorg_to_competing_spend(
        &self,
        outpoint: &OutPoint,
        replacement_tx: Hash256,
    ) -> Result<Option<Hash256>, ckb_sdk::RpcError> {
        let replacement = self
            .clock
            .competing_spend_tx(replacement_tx)
            .ok_or_else(|| {
                ckb_sdk::RpcError::Other(anyhow::anyhow!(
                    "replacement tx {replacement_tx} not recorded in CompetingSpendGraph"
                ))
            })?;
        let current = self.confirmed_spend(outpoint);
        if current == Some(replacement_tx) {
            return Ok(None);
        }
        if let Some(prev_tx) = current {
            let evicted = self.reorg_and_evict_tx(prev_tx);
            if !evicted {
                return Err(ckb_sdk::RpcError::Other(anyhow::anyhow!(
                    "failed to reorg and evict current spend {prev_tx} of {outpoint:?}"
                )));
            }
        }
        self.submit_tx_raw(replacement)?;
        Ok(current)
    }

    /// Query the current `TxStatus` of `hash` on the simulated chain.
    pub fn tx_status(&self, hash: Hash256) -> Option<TxStatus> {
        self.state
            .read()
            .unwrap()
            .txs
            .get(&hash)
            .map(|r| r.tx_status.clone())
    }

    /// Query live cells via the simulated CKB indexer pagination cursor (`limit`, `after`).
    pub fn query_cells_paginated(
        &self,
        key: &ckb_sdk::rpc::ckb_indexer::SearchKey,
        limit: u32,
        after: Option<ckb_jsonrpc_types::JsonBytes>,
    ) -> ckb_sdk::rpc::ckb_indexer::Pagination<ckb_sdk::rpc::ckb_indexer::Cell> {
        let state = self.state.read().unwrap();
        use fnn::ckb::tests::test_utils::SimulatedChainDriver as _;
        self.clock.query_cells(
            &state,
            key,
            ckb_sdk::rpc::ckb_indexer::Order::Asc,
            limit,
            after,
            None,
        )
    }

    /// Sum the live CKB in the test wallet that funds Watchtower fees and receives payouts.
    pub fn watchtower_wallet_capacity(&self, key: Privkey) -> u128 {
        let signer = LocalSigner::new(key.into());
        let lock = get_script_by_contract(Contract::Secp256k1Lock, signer.pubkey_hash());
        self.lock_capacity(&lock)
    }

    /// Sum the live native CKB capacity held by `lock` on the simulated chain.
    pub fn lock_capacity(&self, lock: &Script) -> u128 {
        live_cells(&self.state.read().unwrap())
            .into_iter()
            .filter(|cell| cell.output.lock() == *lock && cell.output.type_().is_none())
            .map(|cell| u128::from(Unpack::<u64>::unpack(&cell.output.capacity())))
            .sum()
    }

    /// Sum the live UDT token balance held by `lock` for `udt_type` on the simulated chain.
    pub fn lock_udt_balance(&self, lock: &Script, udt_type: &Script) -> u128 {
        live_cells(&self.state.read().unwrap())
            .into_iter()
            .filter(|cell| {
                cell.output.lock() == *lock
                    && cell.output.type_().to_opt().as_ref() == Some(udt_type)
            })
            .filter_map(|cell| {
                let bytes: [u8; 16] = cell.output_data.get(..16)?.try_into().ok()?;
                Some(u128::from_le_bytes(bytes))
            })
            .sum()
    }

    /// Return the first confirmed settlement spend of a commitment transaction.
    pub fn commitment_spend(&self, commitment: Hash256) -> Option<Hash256> {
        let outpoint = OutPoint::new(commitment.into(), 0);
        self.confirmed_spend(&outpoint)
    }

    /// Return a confirmed transaction by hash if present on the simulated chain.
    pub fn confirmed_transaction(&self, tx_hash: Hash256) -> Option<TransactionView> {
        let state = self.state.read().unwrap();
        let record = state.txs.get(&tx_hash)?;
        matches!(record.tx_status, TxStatus::Committed(..))
            .then(|| record.transaction.clone())
            .flatten()
    }

    /// Return the confirmed spend of the channel's funding output.
    pub fn funding_spend(&self, funding_tx: Hash256) -> Option<Hash256> {
        self.confirmed_spend(&OutPoint::new(funding_tx.into(), 0))
    }

    /// Return `true` iff `tx_hash` is confirmed on chain and none of its outputs uses
    /// `CommitmentLock` (distinguishing a cooperative close from a force-close commitment tx).
    pub fn is_cooperative_close_tx(&self, tx_hash: Hash256) -> bool {
        let Some(tx) = self.confirmed_transaction(tx_hash) else {
            return false;
        };
        let commit_code_hash = get_script_by_contract(Contract::CommitmentLock, &[]).code_hash();
        !tx.outputs()
            .into_iter()
            .any(|out| out.lock().code_hash() == commit_code_hash)
    }

    /// Collect all confirmed transactions spending a confirmed `CommitmentLock` cell at any
    /// input index, returning `(tx_hash, input_index, prev_output, prev_output_data, tx)`
    /// ordered deterministically by `(tx_hash, input_index)`.
    pub fn confirmed_commitment_settlement_spends(
        &self,
    ) -> Vec<(Hash256, usize, CellOutput, Vec<u8>, TransactionView)> {
        let state = self.state.read().unwrap();
        let commit_code_hash = get_script_by_contract(Contract::CommitmentLock, &[]).code_hash();
        let mut ordered: BTreeMap<(Hash256, usize), (CellOutput, Vec<u8>, TransactionView)> =
            BTreeMap::new();
        for (&tx_hash, record) in &state.txs {
            if !matches!(record.tx_status, TxStatus::Committed(..)) {
                continue;
            }
            let Some(tx) = record.transaction.as_ref() else {
                continue;
            };
            for (input_idx, input) in tx.inputs().into_iter().enumerate() {
                let prev_op = input.previous_output();
                let prev_hash: Hash256 = prev_op.tx_hash().into();
                let prev_idx: u32 = prev_op.index().unpack();
                let Some(prev_tx) = state
                    .txs
                    .get(&prev_hash)
                    .filter(|r| matches!(r.tx_status, TxStatus::Committed(..)))
                    .and_then(|r| r.transaction.as_ref())
                else {
                    continue;
                };
                let Some(prev_out) = prev_tx.outputs().get(prev_idx as usize) else {
                    continue;
                };
                if prev_out.lock().code_hash() != commit_code_hash {
                    continue;
                }
                let prev_data = prev_tx
                    .outputs_data()
                    .get(prev_idx as usize)
                    .map(|d| d.raw_data().to_vec())
                    .unwrap_or_default();
                ordered.insert((tx_hash, input_idx), (prev_out, prev_data, tx.clone()));
            }
        }
        ordered
            .into_iter()
            .map(|((h, idx), (o, d, tx))| (h, idx, o, d, tx))
            .collect()
    }

    /// List confirmed settlements that consumed this commitment or its successor cells.
    pub fn commitment_settlements(&self, commitment: Hash256) -> BTreeSet<Hash256> {
        let state = self.state.read().unwrap();
        let mut settlements = BTreeSet::new();
        let Some(lock) = confirmed_commitment_lock(&state, commitment) else {
            return settlements;
        };
        let args = lock.args().raw_data();
        let Some(prefix) = args.get(..36) else {
            return settlements;
        };
        let mut queue = std::collections::VecDeque::new();
        if let Some(commit_tx) = state
            .txs
            .get(&commitment)
            .filter(|r| matches!(r.tx_status, TxStatus::Committed(..)))
            .and_then(|r| r.transaction.as_ref())
        {
            for (idx, output) in commit_tx.outputs().into_iter().enumerate() {
                let out_lock = output.lock();
                if out_lock.code_hash() == lock.code_hash()
                    && out_lock.hash_type() == lock.hash_type()
                    && out_lock.args().raw_data().starts_with(prefix)
                {
                    queue.push_back(OutPoint::new(commitment.into(), idx as u32));
                }
            }
        }
        while let Some(outpoint) = queue.pop_front() {
            for (&hash, record) in &state.txs {
                if !matches!(record.tx_status, TxStatus::Committed(..)) {
                    continue;
                }
                let Some(tx) = record.transaction.as_ref() else {
                    continue;
                };
                if !tx.input_pts_iter().any(|input| input == outpoint) {
                    continue;
                }
                if !settlements.insert(hash) {
                    continue;
                }
                for (idx, output) in tx.outputs().into_iter().enumerate() {
                    let next = output.lock();
                    if next.code_hash() == lock.code_hash()
                        && next.hash_type() == lock.hash_type()
                        && next.args().raw_data().starts_with(prefix)
                    {
                        queue.push_back(OutPoint::new(hash.into(), idx as u32));
                    }
                }
            }
        }
        settlements
    }

    /// Check that this tower's durable snapshot matches the confirmed commitment.
    pub fn watchtower_matches_commitment(
        &self,
        store: &Store,
        channel_id: &Hash256,
        commitment: Hash256,
    ) -> bool {
        let Some(lock) = confirmed_commitment_lock(&self.state.read().unwrap(), commitment) else {
            return false;
        };
        let node = NodeId::local();
        let Some((_, channel)) = store
            .get_watch_channels_with_nodes()
            .into_iter()
            .find(|(owner, channel)| *owner == node && channel.channel_id == *channel_id)
        else {
            return false;
        };
        let superseded = store.get_superseded_remote_settlements(&node, channel_id);
        verify_and_select_settlement_data_with_superseded(&channel, &superseded, &lock).is_some()
    }

    /// Whether the commitment and all successor cells have been spent.
    pub fn commitment_settled(&self, commitment: Hash256) -> bool {
        let state = self.state.read().unwrap();
        let Some(commitment_lock) = confirmed_commitment_lock(&state, commitment) else {
            return false;
        };
        let args = commitment_lock.args().raw_data();
        let Some(prefix) = args.get(..36) else {
            return false;
        };
        !state.txs.values().any(|record| {
            if !matches!(record.tx_status, TxStatus::Committed(..)) {
                return false;
            }
            let Some(tx) = record.transaction.as_ref() else {
                return false;
            };
            let tx_hash = tx.hash();
            tx.outputs().into_iter().enumerate().any(|(idx, output)| {
                let outpoint = OutPoint::new(tx_hash.clone(), idx as u32);
                if state.cell_status.contains_key(&outpoint)
                    || self.tx_mutator.is_spam_outpoint(&outpoint)
                {
                    return false;
                }
                let lock = output.lock();
                lock.code_hash() == commitment_lock.code_hash()
                    && lock.hash_type() == commitment_lock.hash_type()
                    && lock.args().raw_data().starts_with(prefix)
            })
        })
    }

    /// Return the confirmed transaction that consumed this cell.
    pub fn confirmed_spend(&self, outpoint: &OutPoint) -> Option<Hash256> {
        self.state
            .read()
            .unwrap()
            .txs
            .iter()
            .find_map(|(hash, record)| {
                (matches!(record.tx_status, TxStatus::Committed(..))
                    && record
                        .transaction
                        .as_ref()
                        .is_some_and(|tx| tx.input_pts_iter().any(|input| &input == outpoint)))
                .then_some(*hash)
            })
    }

    /// List transactions that created an output with this funding lock and whether each committed.
    pub fn funding_transactions(&self, lock: &Script) -> BTreeMap<Hash256, bool> {
        self.state
            .read()
            .expect("shared simulated chain")
            .txs
            .iter()
            .filter(|(_, response)| {
                response.transaction.as_ref().is_some_and(|tx| {
                    tx.outputs().into_iter().enumerate().any(|(idx, output)| {
                        output.lock() == *lock
                            && !self
                                .tx_mutator
                                .is_spam_outpoint(&OutPoint::new(tx.hash(), idx as u32))
                    })
                })
            })
            .map(|(hash, response)| (*hash, matches!(response.tx_status, TxStatus::Committed(..))))
            .collect()
    }

    /// Look up a live cell on the simulated chain for independent wallet verification.
    pub fn live_cell(&self, outpoint: &OutPoint) -> Option<(CellOutput, Vec<u8>)> {
        let state = self.state.read().unwrap();
        if state.cell_status.contains_key(outpoint) {
            return None;
        }
        let tx_hash = Hash256::from(outpoint.tx_hash());
        let record = state.txs.get(&tx_hash)?;
        if !matches!(record.tx_status, TxStatus::Committed(..)) {
            return None;
        }
        let tx = record.transaction.as_ref()?;
        let index: u32 = outpoint.index().unpack();
        let output = tx.output(index as usize)?;
        let data = tx
            .outputs_data()
            .get(index as usize)
            .map(|d| d.raw_data().to_vec())
            .unwrap_or_default();
        Some((output, data))
    }

    /// Look up any confirmed cell output (live or spent) created by a committed transaction.
    pub fn cell_output(&self, outpoint: &OutPoint) -> Option<CellOutput> {
        let state = self.state.read().unwrap();
        let tx_hash = Hash256::from(outpoint.tx_hash());
        let record = state.txs.get(&tx_hash)?;
        if !matches!(record.tx_status, TxStatus::Committed(..)) {
            return None;
        }
        let index: u32 = outpoint.index().unpack();
        record.transaction.as_ref()?.output(index as usize)
    }

    /// Deterministic digest summary over all committed transactions and live UTXOs on chain.
    pub fn digest_summary(&self) -> String {
        let state = self.state.read().unwrap();
        let mut out = String::new();
        let mut committed: Vec<Hash256> = state
            .txs
            .iter()
            .filter_map(|(hash, record)| {
                matches!(record.tx_status, TxStatus::Committed(..)).then_some(*hash)
            })
            .collect();
        committed.sort();
        for hash in committed {
            out.push_str(&format!("chain_tx:{hash:?}\n"));
        }
        let mut cells: Vec<(Hash256, u32, u64, Hash256, Option<Hash256>)> = live_cells(&state)
            .into_iter()
            .map(|cell| {
                let tx_hash = Hash256::from(cell.out_point.tx_hash());
                let idx: u32 = cell.out_point.index().unpack();
                let cap: u64 = cell.output.capacity().unpack();
                let lock = Hash256::from(cell.output.lock().calc_script_hash());
                let ty = cell
                    .output
                    .type_()
                    .to_opt()
                    .map(|t| Hash256::from(t.calc_script_hash()));
                (tx_hash, idx, cap, lock, ty)
            })
            .collect();
        cells.sort();
        for (tx_hash, idx, cap, lock, ty) in cells {
            out.push_str(&format!(
                "utxo:{tx_hash:?}:{idx} cap:{cap} lock:{lock:?} type:{ty:?}\n"
            ));
        }
        out
    }

    /// Verify that `outpoint` is the source commitment or a confirmed settlement descendant.
    pub fn verify_commitment_lineage(
        &self,
        source: Hash256,
        outpoint: &OutPoint,
    ) -> Result<(), String> {
        let onchain_tx_hash = {
            let state = self.state.read().unwrap();
            if state
                .txs
                .get(&source)
                .is_some_and(|record| matches!(record.tx_status, TxStatus::Committed(..)))
            {
                Some(source)
            } else {
                // On-chain commitment transactions attach FundingLock cell_deps at broadcast time,
                // whereas SDK RecoveryRecord::reference::tx_hash is computed over the pre-broadcast
                // commitment template with empty cell_deps.
                state.txs.iter().find_map(|(hash, record)| {
                    if !matches!(record.tx_status, TxStatus::Committed(..)) {
                        return None;
                    }
                    let tx = record.transaction.as_ref()?;
                    let stripped = tx
                        .data()
                        .raw()
                        .as_builder()
                        .cell_deps(ckb_types::packed::CellDepVec::default())
                        .build();
                    (Hash256::from(stripped.calc_tx_hash()) == source).then_some(*hash)
                })
            }
        }
        .ok_or_else(|| format!("source commitment {source} is not committed"))?;

        let tx_hash: Hash256 = outpoint.tx_hash().into();
        if tx_hash == onchain_tx_hash
            || self
                .commitment_settlements(onchain_tx_hash)
                .contains(&tx_hash)
        {
            Ok(())
        } else {
            Err(format!(
                "outpoint tx {tx_hash} does not descend from commitment {source}"
            ))
        }
    }

    /// Cell dependencies used by simulated commitment settlement transactions.
    pub async fn settlement_cell_deps(&self) -> Vec<CellDep> {
        get_cell_deps(vec![Contract::CommitmentLock], &None)
            .await
            .expect("simulated settlement cell deps")
            .into_iter()
            .collect()
    }

    /// Trusted lock scripts and commitment dep count for SDK opening validation.
    pub fn opening_network_scripts(&self) -> (Script, Script, usize) {
        (
            get_script_by_contract(Contract::FundingLock, &[]),
            get_script_by_contract(Contract::CommitmentLock, &[]),
            get_cell_deps_count(vec![Contract::FundingLock], &None),
        )
    }

    /// Standard secp256k1 lock script for a simulated wallet key.
    pub fn wallet_lock_script(key: Privkey) -> Script {
        let signer = LocalSigner::new(key.into());
        get_script_by_contract(Contract::Secp256k1Lock, signer.pubkey_hash())
    }

    /// Submit a raw signed transaction directly to the shared simulated chain.
    #[allow(dead_code)]
    pub fn submit_raw_transaction(&self, tx: TransactionView) -> anyhow::Result<Hash256> {
        let orig_hash: Hash256 = tx.hash().into();
        self.clock.activate();
        let committed = self
            .tx_mutator
            .submit_with_mutation(&mut self.state.write().unwrap(), tx, None)
            .map_err(|error| anyhow::anyhow!("submit_raw_transaction({orig_hash}): {error}"))?;
        Ok(committed.hash().into())
    }

    /// Consume a live `Secp256k1Lock` cell in a competing confirmed transaction (for testing
    /// UTXO double-spend / `FundingInputSpent` races against unconfirmed funding transactions).
    #[allow(dead_code)]
    pub async fn spend_outpoint_conflict(
        &self,
        outpoint: OutPoint,
        signer_key: Privkey,
        payout_lock: Script,
    ) -> anyhow::Result<Hash256> {
        use ckb_sdk::traits::TransactionDependencyProvider;
        use ckb_types::core::TransactionBuilder;
        use ckb_types::packed::{Bytes, CellInput, WitnessArgs};
        use ckb_types::prelude::Pack;
        use fnn::ckb::FundingTx;

        let (input_cell, input_data) = self
            .live_cell(&outpoint)
            .ok_or_else(|| anyhow::anyhow!("outpoint {outpoint:?} is not live"))?;
        let input_capacity: u64 = input_cell.capacity().unpack();
        let fee: u64 = 1_000;
        let output_capacity = input_capacity
            .checked_sub(fee)
            .ok_or_else(|| anyhow::anyhow!("cell capacity {input_capacity} below fee {fee}"))?;
        let output = CellOutput::new_builder()
            .capacity(output_capacity)
            .lock(payout_lock)
            .type_(input_cell.type_())
            .build();
        let secp_deps = get_cell_deps(vec![Contract::Secp256k1Lock], &None)
            .await
            .map_err(|err| anyhow::anyhow!("secp256k1 cell deps: {err}"))?;
        let witness = WitnessArgs::new_builder()
            .lock(Some(ckb_types::bytes::Bytes::from(vec![0u8; 65])).pack())
            .build();
        let unsigned = TransactionBuilder::default()
            .cell_deps(secp_deps)
            .input(CellInput::new(outpoint.clone(), 0))
            .output(output)
            .output_data(Bytes::from(input_data))
            .witness(witness.as_bytes().pack())
            .build();

        struct ChainDepProvider(Arc<StdRwLock<MockChainState>>);
        #[async_trait::async_trait]
        impl TransactionDependencyProvider for ChainDepProvider {
            async fn get_transaction_async(
                &self,
                tx_hash: &ckb_types::packed::Byte32,
            ) -> Result<TransactionView, ckb_sdk::traits::TransactionDependencyError> {
                let hash = Hash256::from(tx_hash.clone());
                self.0
                    .read()
                    .unwrap()
                    .txs
                    .get(&hash)
                    .and_then(|record| record.transaction.clone())
                    .ok_or_else(|| {
                        ckb_sdk::traits::TransactionDependencyError::NotFound(format!(
                            "tx {hash} not found"
                        ))
                    })
            }

            async fn get_cell_async(
                &self,
                out_point: &OutPoint,
            ) -> Result<CellOutput, ckb_sdk::traits::TransactionDependencyError> {
                let tx = self.get_transaction_async(&out_point.tx_hash()).await?;
                let index: u32 = out_point.index().unpack();
                tx.output(index as usize).ok_or_else(|| {
                    ckb_sdk::traits::TransactionDependencyError::NotFound(format!(
                        "cell {out_point:?} not found"
                    ))
                })
            }

            async fn get_cell_data_async(
                &self,
                out_point: &OutPoint,
            ) -> Result<ckb_types::bytes::Bytes, ckb_sdk::traits::TransactionDependencyError>
            {
                let tx = self.get_transaction_async(&out_point.tx_hash()).await?;
                let index: u32 = out_point.index().unpack();
                tx.outputs_data()
                    .get(index as usize)
                    .map(|data| data.raw_data())
                    .ok_or_else(|| {
                        ckb_sdk::traits::TransactionDependencyError::NotFound(format!(
                            "cell data {out_point:?} not found"
                        ))
                    })
            }

            async fn get_header_async(
                &self,
                _block_hash: &ckb_types::packed::Byte32,
            ) -> Result<ckb_types::core::HeaderView, ckb_sdk::traits::TransactionDependencyError>
            {
                Err(ckb_sdk::traits::TransactionDependencyError::NotFound(
                    "headers unavailable in SimulatedChain".to_owned(),
                ))
            }

            async fn get_block_extension_async(
                &self,
                _block_hash: &ckb_types::packed::Byte32,
            ) -> Result<Option<ckb_types::packed::Bytes>, ckb_sdk::traits::TransactionDependencyError>
            {
                Ok(None)
            }
        }

        let signer = LocalSigner::new(signer_key.into());
        let local_lock = get_script_by_contract(Contract::Secp256k1Lock, signer.pubkey_hash());
        let mut funding_tx = FundingTx::new();
        funding_tx.update_for_self(unsigned);
        let signed = signer
            .sign_funding_tx_with_provider(
                funding_tx,
                &ChainDepProvider(self.state.clone()),
                &local_lock,
                None,
            )
            .await
            .map_err(|err| anyhow::anyhow!("sign conflict tx: {err}"))?
            .into_inner()
            .ok_or_else(|| anyhow::anyhow!("signed conflict tx absent"))?;
        self.submit_raw_transaction(signed)
    }
}

#[async_trait::async_trait]
impl fnn::ckb::client::CkbChainClient for SimulatedChain {
    async fn get_transaction(
        &self,
        hash: ckb_types::H256,
    ) -> Result<fnn::ckb::client::GetTxResponse, anyhow::Error> {
        let key = Hash256::from(hash);
        let state = self.state.read().unwrap();
        // Match real CkbRpcClient::get_transaction (`only_committed = true`): non-committed
        // mempool transactions (`Pending`/`Proposed`/`Rejected`) return `TxStatus::Unknown`.
        Ok(state
            .txs
            .get(&key)
            .filter(|resp| matches!(resp.tx_status, TxStatus::Committed(..)))
            .cloned()
            .unwrap_or_default())
    }

    async fn get_transaction_status(
        &self,
        hash: ckb_types::H256,
    ) -> Result<fnn::ckb::client::GetTxResponse, anyhow::Error> {
        let key = Hash256::from(hash);
        let state = self.state.read().unwrap();
        Ok(state
            .txs
            .get(&key)
            .map(|resp| fnn::ckb::client::GetTxResponse {
                transaction: None,
                tx_status: resp.tx_status.clone(),
            })
            .unwrap_or_default())
    }

    async fn get_cells(
        &self,
        _search_key: ckb_sdk::rpc::ckb_indexer::SearchKey,
        _order: ckb_sdk::rpc::ckb_indexer::Order,
        _limit: u32,
        _after: Option<ckb_jsonrpc_types::JsonBytes>,
    ) -> Result<ckb_sdk::rpc::ckb_indexer::Pagination<ckb_sdk::rpc::ckb_indexer::Cell>, anyhow::Error>
    {
        Ok(ckb_sdk::rpc::ckb_indexer::Pagination {
            objects: self.state.read().unwrap().indexer_cells.clone(),
            last_cursor: ckb_jsonrpc_types::JsonBytes::default(),
        })
    }

    async fn get_block_timestamp(&self, block_hash: Hash256) -> Result<Option<u64>, anyhow::Error> {
        Ok(Some(
            fnn::ckb::tests::test_utils::get_block_timestamp(block_hash.into()).await,
        ))
    }

    async fn get_shutdown_tx(
        &self,
        _funding_lock_script: Script,
    ) -> Result<Option<fnn::ckb::client::GetShutdownTxResponse>, anyhow::Error> {
        Ok(None)
    }

    async fn get_transactions(
        &self,
        search_key: ckb_sdk::rpc::ckb_indexer::SearchKey,
        order: ckb_sdk::rpc::ckb_indexer::Order,
        limit: u32,
        after: Option<ckb_jsonrpc_types::JsonBytes>,
    ) -> Result<ckb_sdk::rpc::ckb_indexer::Pagination<ckb_sdk::rpc::ckb_indexer::Tx>, anyhow::Error>
    {
        let state = self.state.read().unwrap();
        Ok(crate::watchtower_chain::simulated_transactions(
            &state,
            &search_key,
            order,
            limit,
            after,
            None,
        ))
    }

    async fn get_live_cell(
        &self,
        out_point: OutPoint,
        with_data: bool,
    ) -> Result<ckb_jsonrpc_types::CellWithStatus, anyhow::Error> {
        let state = self.state.read().unwrap();
        let tx_hash: Hash256 = out_point.tx_hash().into();
        let output_index: u32 = out_point.index().unpack();
        let unknown = || ckb_jsonrpc_types::CellWithStatus {
            cell: None,
            status: "unknown".to_owned(),
            block_hash: None,
        };
        let Some(response) = state.txs.get(&tx_hash) else {
            return Ok(unknown());
        };
        let TxStatus::Committed(_, block_hash, _) = &response.tx_status else {
            return Ok(unknown());
        };
        let Some(tx) = &response.transaction else {
            return Ok(unknown());
        };
        let Some(output) = tx.outputs().get(output_index as usize) else {
            return Ok(unknown());
        };
        let spent_committed = state.txs.values().any(|resp| {
            matches!(resp.tx_status, TxStatus::Committed(..))
                && resp
                    .transaction
                    .as_ref()
                    .is_some_and(|t| t.input_pts_iter().any(|input| input == out_point))
        });
        if spent_committed {
            return Ok(unknown());
        }
        let data = if with_data {
            tx.outputs_data().get(output_index as usize).map(|data| {
                let content = data.raw_data();
                ckb_jsonrpc_types::CellData {
                    hash: ckb_types::packed::CellOutput::calc_data_hash(&content).unpack(),
                    content: ckb_jsonrpc_types::JsonBytes::from_vec(content.to_vec()),
                }
            })
        } else {
            None
        };
        Ok(ckb_jsonrpc_types::CellWithStatus {
            cell: Some(ckb_jsonrpc_types::CellInfo {
                output: output.clone().into(),
                data,
            }),
            status: "live".to_owned(),
            block_hash: Some(block_hash.clone()),
        })
    }

    async fn get_tip_block_number(&self) -> Result<u64, anyhow::Error> {
        use fnn::ckb::tests::test_utils::SimulatedChainDriver;
        self.clock.activate();
        let state = self.state.read().unwrap();
        Ok(self.clock.current_tip(&state).number())
    }
}

struct WatchtowerRbfRejection {
    outpoint: OutPoint,
    rejected: Option<(Hash256, [u8; 20])>,
    retry: Option<Hash256>,
}

/// A scoped rejection and its observed retry at the submitting watchtower RPC boundary.
pub(crate) struct WatchtowerRbfGuard {
    rejection: Arc<Mutex<Option<WatchtowerRbfRejection>>>,
}

impl WatchtowerRbfGuard {
    /// Verify that the tower that received `-1111` also submitted the confirmed spend.
    pub(crate) fn verify_retry(&self, confirmed_spend: Hash256) -> anyhow::Result<Hash256> {
        let slot = self.rejection.lock().unwrap();
        let probe = slot.as_ref().expect("live watchtower RBF guard");
        let (rejected, _) = probe.rejected.ok_or_else(|| {
            anyhow::anyhow!(
                "watchtower RBF rejection did not fire for {}",
                probe.outpoint
            )
        })?;
        anyhow::ensure!(
            probe.retry == Some(confirmed_spend),
            "watchtower did not retry rejected settlement {rejected} and confirm {confirmed_spend}"
        );
        Ok(rejected)
    }
}

impl Drop for WatchtowerRbfGuard {
    fn drop(&mut self) {
        self.rejection.lock().unwrap().take();
    }
}

/// Intercept broadcasts from submitting watchtowers at the simulated RPC boundary.
struct RbfWatchtowerChain {
    chain: SimulatedWatchtowerChain,
    state: Arc<StdRwLock<MockChainState>>,
    access: SimulatedChainAccess,
    rejection: Arc<Mutex<Option<WatchtowerRbfRejection>>>,
    rbf_storm_remaining: Arc<AtomicUsize>,
    signer: [u8; 20],
}

#[async_trait::async_trait]
impl WatchtowerChain for RbfWatchtowerChain {
    fn cell_collector(&self) -> Box<dyn CellCollector + Send> {
        self.chain.cell_collector()
    }

    async fn get_transaction(
        &self,
        hash: H256,
    ) -> Result<Option<TransactionWithStatusResponse>, RpcError> {
        self.chain.get_transaction(hash).await
    }

    async fn get_tip_header(&self) -> Result<HeaderView, RpcError> {
        self.chain.get_tip_header().await
    }

    async fn get_header_by_number(
        &self,
        number: BlockNumber,
    ) -> Result<Option<HeaderView>, RpcError> {
        self.chain.get_header_by_number(number).await
    }

    async fn get_block_median_time(&self, hash: H256) -> Result<Option<Timestamp>, RpcError> {
        self.chain.get_block_median_time(hash).await
    }

    async fn get_live_cell(
        &self,
        outpoint: JsonOutPoint,
        with_data: bool,
    ) -> Result<CellWithStatus, RpcError> {
        self.chain.get_live_cell(outpoint, with_data).await
    }

    async fn get_cells(
        &self,
        key: SearchKey,
        order: Order,
        limit: Uint32,
        after: Option<JsonBytes>,
    ) -> Result<Pagination<Cell>, RpcError> {
        self.chain.get_cells(key, order, limit, after).await
    }

    async fn get_transactions(
        &self,
        key: SearchKey,
        order: Order,
        limit: Uint32,
        after: Option<JsonBytes>,
    ) -> Result<Pagination<Tx>, RpcError> {
        self.chain.get_transactions(key, order, limit, after).await
    }

    async fn send_transaction(
        &self,
        tx_json: JsonTransaction,
        outputs_validator: Option<OutputsValidator>,
    ) -> Result<H256, RpcError> {
        let tx = Transaction::from(tx_json.clone()).into_view();
        let hash = Hash256::from(tx.hash());
        let storm_hit = self
            .rbf_storm_remaining
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        if storm_hit {
            self.access
                .before(ChainEndpoint::Watchtower, "send_transaction")
                .await
                .map_err(RpcError::Other)?;
            let mut state = self.state.write().unwrap();
            state.arm_tx_pool_conflict(hash);
            let result = state.submit_transaction(tx);
            result?;
            return Ok(hash.into());
        }

        let matches_probe = {
            let slot = self.rejection.lock().unwrap();
            slot.as_ref().map(|probe| {
                (
                    tx.input_pts_iter().any(|input| input == probe.outpoint),
                    probe.rejected.is_none(),
                )
            })
        };
        match matches_probe {
            Some((true, true)) => {
                // First submission spending the armed commitment outpoint: inject one-shot
                // PoolRejectedRBF (-1111) conflict under the chain lock.
                self.access
                    .before(ChainEndpoint::Watchtower, "send_transaction")
                    .await
                    .map_err(RpcError::Other)?;
                let injected = {
                    let mut state = self.state.write().unwrap();
                    let mut slot = self.rejection.lock().unwrap();
                    if let Some(probe) = slot.as_mut().filter(|probe| {
                        probe.rejected.is_none()
                            && tx.input_pts_iter().any(|input| input == probe.outpoint)
                    }) {
                        state.arm_tx_pool_conflict(hash);
                        let result = state.submit_transaction(tx);
                        if matches!(&result, Err(RpcError::Rpc(error)) if error.code.code() == -1111)
                        {
                            probe.rejected = Some((hash, self.signer));
                        }
                        Some(result)
                    } else {
                        None
                    }
                };
                if let Some(result) = injected {
                    result?;
                    return Ok(hash.into());
                }
                self.chain
                    .send_transaction(tx_json, outputs_validator)
                    .await
            }
            Some((true, false)) => {
                // Retry after -1111: delegate through `SimulatedWatchtowerChain` so
                // `OnChainTxMutator` and `access.before` apply uniformly.
                let already_committed = {
                    let state = self.state.read().unwrap();
                    state
                        .txs
                        .get(&hash)
                        .is_some_and(|record| matches!(record.tx_status, TxStatus::Committed(..)))
                };
                let committed = self
                    .chain
                    .send_transaction(tx_json, outputs_validator)
                    .await?;
                if !already_committed {
                    let mut slot = self.rejection.lock().unwrap();
                    if let Some(probe) = slot
                        .as_mut()
                        .filter(|probe| probe.rejected.is_some_and(|(_, s)| s == self.signer))
                    {
                        probe.retry.get_or_insert(committed.clone().into());
                    }
                }
                Ok(committed)
            }
            _ => {
                self.chain
                    .send_transaction(tx_json, outputs_validator)
                    .await
            }
        }
    }
}

fn confirmed_commitment_lock(state: &MockChainState, commitment: Hash256) -> Option<Script> {
    let record = state.txs.get(&commitment)?;
    if !matches!(record.tx_status, TxStatus::Committed(..)) {
        return None;
    }
    Some(record.transaction.as_ref()?.output(0)?.lock())
}

#[cfg(test)]
mod tests {
    use ckb_types::core::TransactionBuilder;
    use ckb_types::packed::{Bytes, CellOutput, OutPoint};
    use ckb_types::prelude::*;
    use fnn::fiber::Privkey;

    use super::SimulatedChain;

    #[test]
    fn simulated_chain_spend_outpoint_conflict_consumes_live_cell() {
        fnn::simulation::run(
            1,
            || Some(1_700_000_000_000),
            || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(async {
                    let chain = SimulatedChain::default();
                    let owner_key = Privkey::from([0x41u8; 32]);
                    let payout_key = Privkey::from([0x42u8; 32]);
                    let owner_lock = SimulatedChain::wallet_lock_script(owner_key.clone());
                    let payout_lock = SimulatedChain::wallet_lock_script(payout_key);

                    let genesis = TransactionBuilder::default()
                        .output(
                            CellOutput::new_builder()
                                .capacity(1_000 * 100_000_000u64)
                                .lock(owner_lock)
                                .build(),
                        )
                        .output_data(Bytes::default())
                        .build();
                    let genesis_hash = chain.mint_genesis_tx(genesis);
                    let outpoint = OutPoint::new(genesis_hash.into(), 0);
                    assert!(chain.live_cell(&outpoint).is_some());

                    let conflict_hash = chain
                        .spend_outpoint_conflict(outpoint.clone(), owner_key, payout_lock.clone())
                        .await
                        .expect("competing conflict tx must verify and commit");
                    assert_eq!(chain.confirmed_spend(&outpoint), Some(conflict_hash));
                    assert!(chain.live_cell(&outpoint).is_none());
                    assert_eq!(
                        chain.lock_capacity(&payout_lock),
                        1_000 * 100_000_000 - 1_000
                    );
                });
            },
        );
    }

    #[test]
    fn simulated_chain_reorg_and_evict_allows_competing_spend_with_mempool_delay() {
        use ckb_types::core::tx_pool::TxStatus;

        let _ = fnn::ckb::contracts::try_set_contracts_context(
            fnn::ckb::tests::test_utils::SIMULATION_MOCK_CONTEXT
                .read()
                .expect("read simulation mock contracts context")
                .contracts_context
                .clone(),
        );
        fnn::simulation::run(
            1,
            || Some(1_700_000_000_000),
            || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(async {
                    let chain = SimulatedChain::default();
                    let owner_key = Privkey::from([0x51u8; 32]);
                    let payout_a = SimulatedChain::wallet_lock_script(Privkey::from([0x52u8; 32]));
                    let payout_b = SimulatedChain::wallet_lock_script(Privkey::from([0x53u8; 32]));
                    let owner_lock = SimulatedChain::wallet_lock_script(owner_key.clone());

                    let genesis = TransactionBuilder::default()
                        .output(
                            CellOutput::new_builder()
                                .capacity(1_000 * 100_000_000u64)
                                .lock(owner_lock)
                                .build(),
                        )
                        .output_data(Bytes::default())
                        .build();
                    let genesis_hash = chain.mint_genesis_tx(genesis);
                    let outpoint = OutPoint::new(genesis_hash.into(), 0);

                    let tx_a = chain
                        .spend_outpoint_conflict(outpoint.clone(), owner_key.clone(), payout_a)
                        .await
                        .expect("tx_a commits");
                    assert_eq!(chain.confirmed_spend(&outpoint), Some(tx_a));
                    assert!(chain.live_cell(&outpoint).is_none());

                    // Reorg and evict tx_a: funding cell becomes live again and tx_a is gone.
                    assert!(chain.reorg_and_evict_tx(tx_a));
                    assert!(chain.tx_status(tx_a).is_none());
                    assert!(chain.confirmed_spend(&outpoint).is_none());
                    assert!(chain.live_cell(&outpoint).is_some());

                    // Competing tx_b can now spend the same outpoint, exercising mempool delay.
                    let tx_b_hash = chain
                        .spend_outpoint_conflict(outpoint.clone(), owner_key, payout_b.clone())
                        .await
                        .expect("competing tx_b commits");
                    assert_ne!(tx_a, tx_b_hash);
                    let tx_b = chain.confirmed_transaction(tx_b_hash).unwrap();
                    assert!(chain.reorg_and_evict_tx(tx_b_hash));

                    chain.set_mempool_delay_steps(2);
                    assert_eq!(chain.mempool_delay_steps(), 2);
                    chain.stage_pending_tx(tx_b);
                    let mut remaining = chain.mempool_delay_steps();
                    assert!(!chain
                        .advance_mempool_step(tx_b_hash, &mut remaining)
                        .unwrap());
                    assert_eq!(chain.tx_status(tx_b_hash), Some(TxStatus::Pending));
                    assert!(!chain
                        .advance_mempool_step(tx_b_hash, &mut remaining)
                        .unwrap());
                    assert_eq!(chain.tx_status(tx_b_hash), Some(TxStatus::Proposed));
                    assert!(chain
                        .advance_mempool_step(tx_b_hash, &mut remaining)
                        .unwrap());
                    assert!(matches!(
                        chain.tx_status(tx_b_hash),
                        Some(TxStatus::Committed(..))
                    ));
                    assert_eq!(chain.confirmed_spend(&outpoint), Some(tx_b_hash));
                    assert_eq!(chain.lock_capacity(&payout_b), 1_000 * 100_000_000 - 1_000);
                });
            },
        );
    }

    #[test]
    fn simulated_chain_get_transaction_enforces_only_committed_vs_status() {
        use super::{Hash256, TxStatus};
        use fnn::ckb::client::CkbChainClient;
        let chain = SimulatedChain::default();
        let tx = ckb_types::core::TransactionBuilder::default().build();
        let hash: Hash256 = tx.hash().into();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            // Pending: get_transaction (only_committed=true) returns Unknown;
            // get_transaction_status returns Pending with transaction=None.
            chain.stage_pending_tx(tx.clone());
            let committed_only = chain.get_transaction(hash.into()).await.unwrap();
            assert_eq!(committed_only.tx_status, TxStatus::Unknown);
            assert!(committed_only.transaction.is_none());
            let pool_status = chain.get_transaction_status(hash.into()).await.unwrap();
            assert_eq!(pool_status.tx_status, TxStatus::Pending);
            assert!(pool_status.transaction.is_none());

            // Proposed: still hidden from get_transaction, visible via get_transaction_status.
            assert!(chain.propose_staged_tx(hash));
            assert_eq!(
                chain.get_transaction(hash.into()).await.unwrap().tx_status,
                TxStatus::Unknown
            );
            assert_eq!(
                chain
                    .get_transaction_status(hash.into())
                    .await
                    .unwrap()
                    .tx_status,
                TxStatus::Proposed
            );

            // Rejected: hidden from get_transaction (only_committed=true), visible via
            // get_transaction_status with transaction=None.
            {
                let mut state = chain.state.write().unwrap();
                state.txs.insert(
                    hash,
                    fnn::ckb::client::GetTxResponse {
                        transaction: Some(tx.clone()),
                        tx_status: TxStatus::Rejected("PoolRejectedRBF".to_string()),
                    },
                );
            }
            let rejected_committed_only = chain.get_transaction(hash.into()).await.unwrap();
            assert_eq!(rejected_committed_only.tx_status, TxStatus::Unknown);
            assert!(rejected_committed_only.transaction.is_none());
            let rejected_status = chain.get_transaction_status(hash.into()).await.unwrap();
            assert_eq!(
                rejected_status.tx_status,
                TxStatus::Rejected("PoolRejectedRBF".to_string())
            );
            assert!(rejected_status.transaction.is_none());

            // Committed: visible in both, with full transaction only in get_transaction.
            chain.inject_committed_tx_unchecked(tx.clone());
            let committed = chain.get_transaction(hash.into()).await.unwrap();
            assert!(matches!(committed.tx_status, TxStatus::Committed(..)));
            assert!(committed.transaction.is_some());
            let status_committed = chain.get_transaction_status(hash.into()).await.unwrap();
            assert!(matches!(
                status_committed.tx_status,
                TxStatus::Committed(..)
            ));
            assert!(status_committed.transaction.is_none());
        });
    }

    #[test]
    fn simulated_chain_enforces_dynamic_min_fee_rate_1104() {
        use super::{Hash256, LocalSigner, MockChainState};
        use ckb_types::core::tx_pool::TxStatus;
        use ckb_types::packed::{CellInput, WitnessArgs};
        use fnn::ckb::contracts::{get_cell_deps_by_contracts, get_script_by_contract, Contract};
        use fnn::ckb::FundingTx;

        let _ = fnn::ckb::contracts::try_set_contracts_context(
            fnn::ckb::tests::test_utils::SIMULATION_MOCK_CONTEXT
                .read()
                .expect("read simulation mock contracts context")
                .contracts_context
                .clone(),
        );
        fnn::simulation::run(
            1,
            || Some(1_700_000_000_000),
            || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(async {
                    let chain = SimulatedChain::default();
                    let owner_key = Privkey::from([0x42u8; 32]);
                    let owner_lock = SimulatedChain::wallet_lock_script(owner_key.clone());
                    let input_cap = 1_000 * 100_000_000u64;
                    let genesis = TransactionBuilder::default()
                        .output(
                            CellOutput::new_builder()
                                .capacity(input_cap)
                                .lock(owner_lock.clone())
                                .build(),
                        )
                        .output_data(Bytes::default())
                        .build();
                    let genesis_hash = chain.mint_genesis_tx(genesis);
                    let outpoint = OutPoint::new(genesis_hash.into(), 0);

                    struct TestDepProvider(std::sync::Arc<std::sync::RwLock<MockChainState>>);
                    #[async_trait::async_trait]
                    impl ckb_sdk::traits::TransactionDependencyProvider for TestDepProvider {
                        async fn get_transaction_async(
                            &self,
                            tx_hash: &ckb_types::packed::Byte32,
                        ) -> Result<
                            ckb_types::core::TransactionView,
                            ckb_sdk::traits::TransactionDependencyError,
                        > {
                            let hash = Hash256::from(tx_hash.clone());
                            self.0
                                .read()
                                .unwrap()
                                .txs
                                .get(&hash)
                                .and_then(|r| r.transaction.clone())
                                .ok_or_else(|| {
                                    ckb_sdk::traits::TransactionDependencyError::NotFound(format!(
                                        "{hash}"
                                    ))
                                })
                        }
                        async fn get_cell_async(
                            &self,
                            out_point: &OutPoint,
                        ) -> Result<CellOutput, ckb_sdk::traits::TransactionDependencyError>
                        {
                            let tx = self.get_transaction_async(&out_point.tx_hash()).await?;
                            let idx: u32 = out_point.index().unpack();
                            tx.output(idx as usize).ok_or_else(|| {
                                ckb_sdk::traits::TransactionDependencyError::NotFound(format!(
                                    "{out_point:?}"
                                ))
                            })
                        }
                        async fn get_cell_data_async(
                            &self,
                            out_point: &OutPoint,
                        ) -> Result<
                            ckb_types::bytes::Bytes,
                            ckb_sdk::traits::TransactionDependencyError,
                        > {
                            let tx = self.get_transaction_async(&out_point.tx_hash()).await?;
                            let idx: u32 = out_point.index().unpack();
                            tx.outputs_data()
                                .get(idx as usize)
                                .map(|d| d.raw_data())
                                .ok_or_else(|| {
                                    ckb_sdk::traits::TransactionDependencyError::NotFound(format!(
                                        "{out_point:?}"
                                    ))
                                })
                        }
                        async fn get_header_async(
                            &self,
                            _block_hash: &ckb_types::packed::Byte32,
                        ) -> Result<
                            ckb_types::core::HeaderView,
                            ckb_sdk::traits::TransactionDependencyError,
                        > {
                            Err(ckb_sdk::traits::TransactionDependencyError::NotFound(
                                "headers unavailable".to_owned(),
                            ))
                        }
                        async fn get_block_extension_async(
                            &self,
                            _block_hash: &ckb_types::packed::Byte32,
                        ) -> Result<
                            Option<ckb_types::packed::Bytes>,
                            ckb_sdk::traits::TransactionDependencyError,
                        > {
                            Ok(None)
                        }
                    }

                    let sign_spend = |out_cap: u64| {
                        let chain_state = chain.state.clone();
                        let outpoint = outpoint.clone();
                        let owner_key = owner_key.clone();
                        let owner_lock = owner_lock.clone();
                        async move {
                            let secp_deps =
                                get_cell_deps_by_contracts(vec![Contract::Secp256k1Lock])
                                    .await
                                    .expect("secp256k1 deps");
                            let witness = WitnessArgs::new_builder()
                                .lock(Some(ckb_types::bytes::Bytes::from(vec![0u8; 65])).pack())
                                .build();
                            let unsigned = TransactionBuilder::default()
                                .cell_deps(secp_deps)
                                .input(CellInput::new(outpoint, 0))
                                .output(
                                    CellOutput::new_builder()
                                        .capacity(out_cap)
                                        .lock(owner_lock)
                                        .build(),
                                )
                                .output_data(Bytes::default())
                                .witness(witness.as_bytes().pack())
                                .build();
                            let signer = LocalSigner::new(owner_key.into());
                            let local_lock = get_script_by_contract(
                                Contract::Secp256k1Lock,
                                signer.pubkey_hash(),
                            );
                            let mut ftx = FundingTx::new();
                            ftx.update_for_self(unsigned);
                            signer
                                .sign_funding_tx_with_provider(
                                    ftx,
                                    &TestDepProvider(chain_state),
                                    &local_lock,
                                    None,
                                )
                                .await
                                .expect("sign spend tx")
                                .into_inner()
                                .expect("signed spend tx")
                        }
                    };

                    // 1. Raise mempool min_fee_rate to 5000 shannons/KB: an under-fee signed tx
                    // must pass RISC-V verification and then be rejected with CKB RPC -1104
                    // without consuming its input or recording a Committed status.
                    chain.set_min_fee_rate(5_000);
                    assert_eq!(chain.min_fee_rate(), 5_000);
                    assert_eq!(chain.min_fee_rate_rejections(), 0);
                    let under_fee_tx = sign_spend(input_cap - 100).await;
                    let err = chain
                        .state
                        .write()
                        .unwrap()
                        .submit_transaction(under_fee_tx)
                        .expect_err("under-fee tx must be rejected with -1104");
                    match err {
                        ckb_sdk::RpcError::Rpc(rpc_err) => {
                            assert_eq!(rpc_err.code.code(), -1104);
                            assert!(rpc_err
                                .message
                                .contains("PoolRejectedTransactionByMinFeeRate"));
                        }
                        other => panic!("expected RpcError::Rpc(-1104), got {other:?}"),
                    }
                    assert_eq!(chain.min_fee_rate_rejections(), 1);
                    assert!(
                        chain.live_cell(&outpoint).is_some(),
                        "rejected -1104 tx must not consume its input"
                    );

                    // 2. Inflation tx (output_capacity > input_capacity) must NOT be misclassified
                    // as -1104 and must NOT commit.
                    let inflation_tx = sign_spend(input_cap + 1_000).await;
                    let inflation_err = chain
                        .state
                        .write()
                        .unwrap()
                        .submit_transaction(inflation_tx)
                        .expect_err("inflation tx must be rejected");
                    assert!(
                        !matches!(&inflation_err, ckb_sdk::RpcError::Rpc(e) if e.code.code() == -1104),
                        "inflation tx must not be misclassified as -1104: {inflation_err:?}"
                    );
                    assert_eq!(chain.min_fee_rate_rejections(), 1);
                    assert!(chain.live_cell(&outpoint).is_some());

                    // 3. Lowering min_fee_rate (or paying >= floor(size * rate / 1000)) allows a
                    // real RISC-V verified tx to commit and consume the input.
                    chain.set_min_fee_rate(1_000);
                    let sufficient_fee_tx = sign_spend(input_cap - 10_000).await;
                    let tx_hash: Hash256 = sufficient_fee_tx.hash().into();
                    chain
                        .state
                        .write()
                        .unwrap()
                        .submit_transaction(sufficient_fee_tx)
                        .expect("sufficient-fee signed tx must verify and commit");
                    assert!(matches!(
                        chain.tx_status(tx_hash),
                        Some(TxStatus::Committed(..))
                    ));
                    assert!(chain.live_cell(&outpoint).is_none());
                    assert_eq!(chain.confirmed_spend(&outpoint), Some(tx_hash));
                });
            },
        );
    }

    #[test]
    fn competing_spend_graph_switches_confirmed_spends_deterministically() {
        use ckb_types::packed::{CellInput, Script, WitnessArgs};
        use fnn::ckb::contracts::{get_cell_deps_by_contracts, Contract};
        use fnn::fiber::Hash256;

        let _ = fnn::ckb::contracts::try_set_contracts_context(
            fnn::ckb::tests::test_utils::SIMULATION_MOCK_CONTEXT
                .read()
                .expect("read simulation mock contracts context")
                .contracts_context
                .clone(),
        );
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio rt");
        fnn::simulation::run(
            42,
            || Some(1_700_000_000_000),
            || {
                rt.block_on(async {
                    let chain = SimulatedChain::default();
                    let owner_key = Privkey::from([0x61u8; 32]);
                    let owner_lock = SimulatedChain::wallet_lock_script(owner_key.clone());
                    let dest_a = SimulatedChain::wallet_lock_script(Privkey::from([0x62u8; 32]));
                    let dest_b = SimulatedChain::wallet_lock_script(Privkey::from([0x63u8; 32]));
                    let input_cap = 200_000_000_000u64;
                    let genesis = TransactionBuilder::default()
                        .output(
                            CellOutput::new_builder()
                                .capacity(input_cap)
                                .lock(owner_lock)
                                .build(),
                        )
                        .output_data(Bytes::default())
                        .build();
                    let genesis_hash = chain.mint_genesis_tx(genesis);
                    let outpoint = OutPoint::new(genesis_hash.into(), 0);
                    let secp_deps = get_cell_deps_by_contracts(vec![Contract::Secp256k1Lock])
                        .await
                        .expect("secp256k1 deps");

                    let make_spend = |dest: Script| {
                        let unsigned = TransactionBuilder::default()
                            .cell_deps(secp_deps.clone())
                            .input(CellInput::new(outpoint.clone(), 0))
                            .output(
                                CellOutput::new_builder()
                                    .capacity(input_cap - 10_000)
                                    .lock(dest)
                                    .build(),
                            )
                            .output_data(Bytes::default())
                            .witness(
                                WitnessArgs::new_builder()
                                    .lock(Some(ckb_types::bytes::Bytes::from(vec![0u8; 65])).pack())
                                    .build()
                                    .as_bytes()
                                    .pack(),
                            )
                            .build();
                        chain.sign_secp256k1_tx(unsigned, &owner_key)
                    };

                    let tx_a = make_spend(dest_a).expect("sign tx_a");
                    let tx_b = make_spend(dest_b).expect("sign tx_b");
                    let hash_a: Hash256 = tx_a.hash().into();
                    let hash_b: Hash256 = tx_b.hash().into();

                    chain.record_competing_spend(&tx_b);
                    chain.submit_tx_raw(tx_a).expect("commit tx_a");
                    assert_eq!(chain.confirmed_spend(&outpoint), Some(hash_a));
                    assert_eq!(chain.competing_spends_for(&outpoint).len(), 2);

                    // Atomically switch confirmed spend from tx_a -> tx_b.
                    let prev = chain
                        .reorg_to_competing_spend(&outpoint, hash_b)
                        .expect("reorg to tx_b");
                    assert_eq!(prev, Some(hash_a));
                    assert_eq!(chain.confirmed_spend(&outpoint), Some(hash_b));

                    // Atomically switch back tx_b -> tx_a.
                    let prev2 = chain
                        .reorg_to_competing_spend(&outpoint, hash_a)
                        .expect("reorg back to tx_a");
                    assert_eq!(prev2, Some(hash_b));
                    assert_eq!(chain.confirmed_spend(&outpoint), Some(hash_a));
                });
            },
        );
    }
}
