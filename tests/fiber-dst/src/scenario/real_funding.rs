use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use ckb_chain_spec::ChainSpec;
use ckb_jsonrpc_types::{JsonBytes, Uint32};
use ckb_resource::Resource;
use ckb_sdk::rpc::ckb_indexer::{Cell, Order, Pagination, ScriptType, SearchKey};
use ckb_types::core::{EpochNumberWithFraction, FeeRate, TransactionView};
use ckb_types::packed::{CellOutput, OutPoint, Script};
use ckb_types::prelude::*;
use fnn::ckb::contracts::{get_script_by_contract, Contract, ContractsContext};
use fnn::ckb::{
    CkbChainActor, CkbChainMessage, CkbConfig, FundingError, FundingRequest, FundingTx,
};
use fnn::fiber::{Hash256, Privkey};
use jsonrpsee::server::{RpcModule, Server, ServerHandle};
use ractor::{Actor, ActorRef};
use serde_json::json;
use tokio::task::JoinHandle;

const CKB: u64 = 100_000_000;
const CELL_CAPACITY: u64 = 1_000 * CKB;
const AMOUNT: u64 = 500 * CKB;
const RESERVED: u64 = 100 * CKB;
const FEE_RATE: u64 = 1_000;

struct FundingWallet {
    actor: ActorRef<CkbChainMessage>,
    task: JoinHandle<()>,
    lock: Script,
}

impl FundingWallet {
    async fn start(name: &str, dir: &Path, key: [u8; 32], rpc_url: &str) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        if !dir.join("key").exists() {
            std::fs::write(dir.join("key"), hex::encode(key))?;
        }
        let (actor, task) = Actor::spawn(
            Some(name.to_owned()),
            CkbChainActor {},
            CkbConfig {
                base_dir: Some(dir.to_path_buf()),
                rpc_url: rpc_url.to_owned(),
                ..Default::default()
            },
        )
        .await?;
        let lock = ractor::call!(actor, CkbChainMessage::GetFundingSourceLockScript)?
            .context("wallet has no funding lock")?;
        Ok(Self { actor, task, lock })
    }

    async fn fund(
        &self,
        tx: FundingTx,
        request: FundingRequest,
    ) -> Result<Result<FundingTx, FundingError>> {
        Ok(ractor::call!(self.actor, |reply| CkbChainMessage::Fund(
            tx, request, reply
        ))?)
    }

    async fn remove(&self, tx: &TransactionView) -> Result<()> {
        self.actor
            .cast(CkbChainMessage::RemoveFundingTx(tx.hash().into()))?;
        // Ensure the mailbox processed the release before a different actor probes the UTXOs.
        ractor::call!(self.actor, CkbChainMessage::GetFundingSourceLockScript)?;
        Ok(())
    }

    async fn stop(self) -> Result<()> {
        self.actor.stop(None);
        self.task.await?;
        Ok(())
    }
}

fn request(tag: u8) -> FundingRequest {
    FundingRequest {
        script: get_script_by_contract(Contract::FundingLock, &[tag; 20]),
        local_amount: AMOUNT.into(),
        remote_amount: AMOUNT.into(),
        local_reserved_ckb_amount: RESERVED,
        remote_reserved_ckb_amount: RESERVED,
        funding_fee_rate: FEE_RATE,
        ..Default::default()
    }
}

/// The actor and SDK use their normal CKB clients. Only the loopback node's chain data is simulated.
async fn start_funding_rpc(
    consensus: ckb_chain_spec::consensus::Consensus,
    cells: Vec<Cell>,
) -> Result<(String, ServerHandle)> {
    let genesis = consensus.genesis_block().clone();
    let tip = genesis
        .header()
        .as_advanced_builder()
        .number(100u64)
        .epoch(EpochNumberWithFraction::new(0, 0, 1))
        .build();
    let epoch = json!(ckb_jsonrpc_types::EpochView::from_ext(
        consensus.genesis_epoch_ext().pack()
    ));
    let consensus = json!(ckb_jsonrpc_types::Consensus::from(consensus));
    let genesis = json!(ckb_jsonrpc_types::BlockView::from(genesis));
    let tip = json!(ckb_jsonrpc_types::HeaderView::from(tip));
    let mut rpc = RpcModule::new(cells);
    rpc.register_method("get_consensus", move |_, _, _| consensus.clone())?;
    rpc.register_method("get_block_by_number", move |params, _, _| {
        let number = params.sequence().next::<ckb_jsonrpc_types::Uint64>()?;
        Ok::<_, jsonrpsee::types::ErrorObjectOwned>((number.value() == 0).then(|| genesis.clone()))
    })?;
    rpc.register_method("get_tip_header", move |_, _, _| tip.clone())?;
    rpc.register_method("get_epoch_by_number", move |params, _, _| {
        let number = params.sequence().next::<ckb_jsonrpc_types::Uint64>()?;
        Ok::<_, jsonrpsee::types::ErrorObjectOwned>((number.value() == 0).then(|| epoch.clone()))
    })?;
    rpc.register_method("get_tip_block_number", |_, _, _| json!("0x64"))?;
    rpc.register_method(
        "get_indexer_tip",
        |_, _, _| json!({ "block_number": "0x64", "block_hash": ckb_types::H256::default() }),
    )?;
    rpc.register_method("get_live_cell", |params, cells, _| {
        let mut params = params.sequence();
        let outpoint = params.next::<ckb_jsonrpc_types::OutPoint>()?;
        let with_data = params.next::<bool>()?;
        let cell = cells.iter().find(|cell| cell.out_point == outpoint);
        let result = match cell {
            Some(cell) => json!({
                "status": "live",
                "cell": {
                    "output": cell.output,
                    "data": with_data.then(|| json!({
                        "content": cell.output_data,
                        "hash": ckb_types::H256::default(),
                    })),
                }
            }),
            None => json!({ "status": "unknown", "cell": null }),
        };
        Ok::<_, jsonrpsee::types::ErrorObjectOwned>(result)
    })?;
    rpc.register_method("get_cells", |params, cells, _| {
        let mut params = params.sequence();
        let key = params.next::<SearchKey>()?;
        let order = params.next::<Order>()?;
        let limit = params.next::<Uint32>()?.value() as usize;
        let cursor = params.optional_next::<JsonBytes>()?;
        let offset = cursor
            .and_then(|cursor| cursor.as_bytes().try_into().ok())
            .map(u32::from_le_bytes)
            .unwrap_or(0) as usize;
        let mut matches: Vec<_> = cells
            .iter()
            .filter(|cell| {
                matches!(key.script_type, ScriptType::Lock) && key.script == cell.output.lock
            })
            .cloned()
            .collect();
        if matches!(order, Order::Desc) {
            matches.reverse();
        }
        let objects: Vec<_> = matches.into_iter().skip(offset).take(limit).collect();
        let last_cursor = JsonBytes::from_bytes(
            ((offset + objects.len()) as u32)
                .to_le_bytes()
                .to_vec()
                .into(),
        );
        Ok::<_, jsonrpsee::types::ErrorObjectOwned>(json!(Pagination {
            objects,
            last_cursor
        }))
    })?;
    let server = Server::builder().build("127.0.0.1:0").await?;
    let url = format!("http://{}", server.local_addr()?);
    Ok((url, server.start(rpc)))
}

fn check_capacity(tx: &TransactionView, inputs: usize, contribution: u64) -> Result<()> {
    ensure!(
        tx.inputs().len() == inputs,
        "unexpected funding input count"
    );
    ensure!(
        tx.outputs().len() == inputs + 1,
        "expected wallet change for each party"
    );
    ensure!(
        tx.output(0)
            .is_some_and(|output| u64::from(output.capacity()) == contribution),
        "unexpected funding output capacity"
    );
    let output_capacity: u64 = tx
        .outputs()
        .into_iter()
        .map(|output| u64::from(output.capacity()))
        .sum();
    let fee = (inputs as u64 * CELL_CAPACITY)
        .checked_sub(output_capacity)
        .context("funding transaction created capacity")?;
    let minimum = FeeRate::from_u64(FEE_RATE)
        .fee(tx.data().serialized_size_in_block() as u64)
        .as_u64();
    ensure!(
        (minimum..=minimum + 150).contains(&fee),
        "unexpected funding fee {fee}, expected about {minimum}"
    );
    Ok(())
}

async fn run_reservations(path: &Path, seed: u64) -> Result<(Vec<String>, String)> {
    let chain_spec = ChainSpec::load_from(&Resource::bundled("specs/dev.toml".to_owned()))
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    let consensus = chain_spec
        .build_consensus()
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    let secp_context = ContractsContext::try_new(
        consensus.genesis_block().clone(),
        Vec::new(),
        Default::default(),
        None,
    )
    .await?;
    let mut contracts = fnn::ckb::tests::test_utils::MOCK_CONTEXT
        .read()
        .unwrap()
        .contracts_context
        .clone();
    contracts.contracts.contract_default_scripts.insert(
        Contract::Secp256k1Lock,
        secp_context.contracts.contract_default_scripts[&Contract::Secp256k1Lock].clone(),
    );
    fnn::ckb::contracts::try_set_contracts_context(contracts)
        .context("run the real funding fixture in a fresh process")?;

    let private_keys = [[0x61; 32], [0x62; 32]];
    let mut cells = Vec::new();
    for (wallet, bytes) in private_keys.iter().enumerate() {
        let signer = fnn::ckb::LocalSigner::new(Privkey::from(*bytes).into());
        let lock = get_script_by_contract(Contract::Secp256k1Lock, signer.pubkey_hash());
        let mut tx_hash = [wallet as u8 + 1; 32];
        tx_hash[..8].copy_from_slice(&seed.to_le_bytes());
        for index in 0..2 {
            cells.push(Cell {
                output: CellOutput::new_builder()
                    .capacity(CELL_CAPACITY)
                    .lock(lock.clone())
                    .build()
                    .into(),
                output_data: Some(JsonBytes::default()),
                out_point: OutPoint::new(Hash256::from(tx_hash).into(), index).into(),
                block_number: 1u64.into(),
                tx_index: 1u32.into(),
            });
        }
    }
    let (url, server) = start_funding_rpc(consensus, cells).await?;
    let a =
        FundingWallet::start("funding-a", &path.join("wallet-a"), private_keys[0], &url).await?;
    let b =
        FundingWallet::start("funding-b", &path.join("wallet-b"), private_keys[1], &url).await?;
    let probe = FundingWallet::start(
        "funding-probe",
        &path.join("wallet-a"),
        private_keys[0],
        &url,
    )
    .await?;

    // The messages overlap while each actor serializes allocation from its own two-cell wallet.
    let (first, second) = tokio::join!(
        a.fund(FundingTx::new(), request(1)),
        a.fund(FundingTx::new(), request(2)),
    );
    let first = first?
        .context("build first local funding transaction")?
        .into_inner()
        .context("missing first funding transaction")?;
    let second = second?
        .context("build second local funding transaction")?
        .into_inner()
        .context("missing second funding transaction")?;
    let local = [first, second];

    let (first, second) = tokio::join!(
        b.fund(local[0].data().into(), request(1)),
        b.fund(local[1].data().into(), request(2)),
    );
    let first = first?
        .context("build first peer contribution")?
        .into_inner()
        .context("missing first peer contribution")?;
    let second = second?
        .context("build second peer contribution")?
        .into_inner()
        .context("missing second peer contribution")?;
    let bilateral = [first, second];
    let mut inputs = BTreeSet::new();
    for (old, new) in local.iter().zip(&bilateral) {
        check_capacity(old, 1, AMOUNT + RESERVED)?;
        check_capacity(new, 2, 2 * (AMOUNT + RESERVED))?;
        ensure!(
            old.output(1).is_some_and(|output| output.lock() == a.lock)
                && new.output(2).is_some_and(|output| output.lock() == b.lock),
            "funding change did not return to both wallets"
        );
        ensure!(
            old.hash() != new.hash(),
            "peer update did not change transaction hash"
        );
        for input in new.input_pts_iter() {
            ensure!(
                inputs.insert(input),
                "concurrent bilateral openings reused a UTXO"
            );
        }
        ractor::call!(a.actor, |reply| CkbChainMessage::VerifyFundingTx {
            local_tx: old.data(),
            remote_tx: new.data(),
            funding_cell_lock_script: new.output(0).expect("checked funding output").lock(),
            funding_udt_type_script: None,
            funding_source_lock_script: None,
            funding_fee_rate: FEE_RATE,
            reply,
        })??;
        // Leave exactly one reservation owner so this witnesses A's migration independently.
        b.remove(new).await?;
    }

    a.remove(&local[0]).await?;
    let excluded = probe.fund(FundingTx::new(), request(3)).await?;
    ensure!(
        matches!(excluded, Err(FundingError::CkbTxBuilderError(
            ckb_sdk::tx_builder::TxBuilderError::BalanceCapacity(
                ckb_sdk::tx_builder::BalanceTxCapacityError::CapacityNotEnough(_)
            )
        ))),
        "old hash removal released migrated reservations, or wallet probe failed unexpectedly: {excluded:?}"
    );

    // Abort via the new hash of the second flow, whose old hash has never been removed manually.
    a.remove(&bilateral[1]).await?;
    let reused = probe
        .fund(FundingTx::new(), request(4))
        .await?
        .context("aborted funding did not release its inputs")?
        .into_inner()
        .context("aborted funding did not release its inputs")?;
    ensure!(
        reused.input_pts_iter().eq(local[1].input_pts_iter()),
        "abort released the wrong wallet UTXO"
    );
    probe.remove(&reused).await?;
    a.remove(&bilateral[0]).await?;

    let all_wallet_inputs = |tag| FundingRequest {
        local_amount: (2 * AMOUNT + CKB).into(),
        ..request(tag)
    };
    let mut recovered = BTreeSet::new();
    for (wallet, tag) in [(&probe, 5), (&b, 6)] {
        let tx = wallet
            .fund(FundingTx::new(), all_wallet_inputs(tag))
            .await??
            .into_inner()
            .context("missing final reservation probe")?;
        recovered.extend(tx.input_pts_iter());
        wallet.remove(&tx).await?;
    }
    ensure!(
        recovered == inputs,
        "a reservation survived funding abort or cleanup"
    );

    probe.stop().await?;
    b.stop().await?;
    a.stop().await?;
    server.stop()?;
    server.stopped().await;

    let wallet_inputs = recovered
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    let state_digest = crate::oracle::digest_lines(&wallet_inputs);
    Ok((
        vec![
            format!(
                "bilateral transactions allocated disjoint inputs: {:?}",
                bilateral.each_ref().map(|tx| tx.hash())
            ),
            format!(
                "verified peer hash migration: {:?} -> {:?}",
                local.each_ref().map(|tx| tx.hash()),
                bilateral.each_ref().map(|tx| tx.hash())
            ),
            format!(
                "funding reservations released; all {} wallet inputs reusable",
                recovered.len()
            ),
        ],
        state_digest,
    ))
}

pub(super) fn funding_reservations(seed: u64) -> Result<(Vec<String>, String)> {
    let dir = tempfile::tempdir()?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(180), run_reservations(dir.path(), seed)).await?
    })
}
