use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use ckb_jsonrpc_types::JsonBytes;
use ckb_sdk::rpc::ckb_indexer::{Cell, Order, Pagination, SearchKey};
use ckb_sdk::RpcError;
use ckb_types::core::{tx_pool::TxStatus, TransactionView};
use ckb_types::packed::{CellDep, CellInput, CellOutput, OutPoint, Script};
use ckb_types::prelude::*;
use ckb_types::H256;
use fiber_types::{channel_v2_validation::XUDT_COMPATIBLE_WITNESS, Hash256};
use ractor::{concurrency::Duration, Actor, ActorProcessingErr, ActorRef, ActorStatus};
use secp256k1::{Keypair, SecretKey, SECP256K1};
use tokio::sync::mpsc;
use tokio::time::{timeout, Duration as TokioDuration};

use crate::ckb::client::{CkbChainClient, GetShutdownTxResponse, GetTxResponse};
use crate::ckb::{
    CkbChainMessage, CkbTxTracingActor, CkbTxTracingArguments, CkbTxTracingMessage,
    CkbTxTracingResult,
};
use crate::fiber::in_flight_ckb_tx_actor::InternalMessage;
use crate::fiber::{
    FiberActorEvent, FiberActorMessage, FiberActorRef, InFlightCkbTxActor,
    InFlightCkbTxActorArguments, InFlightCkbTxActorMessage, InFlightCkbTxKind, NetworkActorMessage,
};
use crate::utils::tx::compute_tx_message;

/// CKB's PoolRejectedRBF: another transaction in the pool spends an input.
fn pool_conflict() -> RpcError {
    RpcError::Rpc(jsonrpc_core::Error {
        code: jsonrpc_core::ErrorCode::ServerError(-1111),
        message: "PoolRejectedRBF: RBF rejected".to_string(),
        data: None,
    })
}

fn permanent_send_tx_error() -> RpcError {
    RpcError::Other(anyhow::anyhow!(
        "TransactionFailedToResolve: Unknown(OutPoint)"
    ))
}

struct MockChainClient {
    tx_status: TxStatus,
    get_transaction_calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl CkbChainClient for MockChainClient {
    async fn get_transaction(&self, _hash: H256) -> Result<GetTxResponse, anyhow::Error> {
        self.get_transaction_calls.fetch_add(1, Ordering::SeqCst);
        Ok(GetTxResponse {
            transaction: None,
            tx_status: self.tx_status.clone(),
        })
    }

    async fn get_cells(
        &self,
        _search_key: SearchKey,
        _order: Order,
        _limit: u32,
        _after: Option<JsonBytes>,
    ) -> Result<Pagination<Cell>, anyhow::Error> {
        Ok(Pagination {
            objects: vec![],
            last_cursor: JsonBytes::from_bytes(ckb_types::bytes::Bytes::new()),
        })
    }

    async fn get_transactions(
        &self,
        _search_key: SearchKey,
        _order: Order,
        _limit: u32,
        _after: Option<JsonBytes>,
    ) -> Result<Pagination<ckb_sdk::rpc::ckb_indexer::Tx>, anyhow::Error> {
        Ok(Pagination {
            objects: vec![],
            last_cursor: JsonBytes::from_bytes(ckb_types::bytes::Bytes::new()),
        })
    }

    async fn get_block_timestamp(
        &self,
        _block_hash: Hash256,
    ) -> Result<Option<u64>, anyhow::Error> {
        Ok(None)
    }

    async fn get_shutdown_tx(
        &self,
        _funding_lock_script: ckb_types::packed::Script,
    ) -> Result<Option<GetShutdownTxResponse>, anyhow::Error> {
        Ok(None)
    }

    async fn get_live_cell(
        &self,
        _out_point: ckb_types::packed::OutPoint,
        _with_data: bool,
    ) -> Result<ckb_jsonrpc_types::CellWithStatus, anyhow::Error> {
        Err(anyhow::anyhow!("get_live_cell not configured"))
    }
}

struct TestChainState {
    tracing_actor: ActorRef<CkbTxTracingMessage>,
    send_tx_error: Option<fn() -> RpcError>,
    send_tx_calls: Arc<AtomicUsize>,
    report_send_tx_error_calls: Arc<AtomicUsize>,
    remove_tx_tracers_calls: Arc<AtomicUsize>,
}

struct TestChainActor;

#[async_trait::async_trait]
impl Actor for TestChainActor {
    type Msg = CkbChainMessage;
    type State = TestChainState;
    type Arguments = TestChainState;

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        args: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        Ok(args)
    }

    async fn handle(
        &self,
        _myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        match message {
            CkbChainMessage::SendTx(_tx, reply_port) => {
                state.send_tx_calls.fetch_add(1, Ordering::SeqCst);
                let result = match state.send_tx_error {
                    Some(error) => Err(error()),
                    None => Ok(()),
                };
                let _ = reply_port.send(result);
            }
            CkbChainMessage::CreateTxTracer(tracer) => {
                state
                    .tracing_actor
                    .send_message(CkbTxTracingMessage::CreateTracer(tracer))?;
            }
            CkbChainMessage::RemoveTxTracers(tx_hash) => {
                state.remove_tx_tracers_calls.fetch_add(1, Ordering::SeqCst);
                state
                    .tracing_actor
                    .send_message(CkbTxTracingMessage::RemoveTracers(tx_hash))?;
            }
            CkbChainMessage::ReportSendTxError(tx_hash, err) => {
                state
                    .report_send_tx_error_calls
                    .fetch_add(1, Ordering::SeqCst);
                state
                    .tracing_actor
                    .send_message(CkbTxTracingMessage::ReportSendTxError(tx_hash, err))?;
            }
            _ => {}
        }
        Ok(())
    }
}

struct TestNetworkActor;

#[async_trait::async_trait]
impl Actor for TestNetworkActor {
    type Msg = NetworkActorMessage;
    type State = mpsc::UnboundedSender<FiberActorEvent>;
    type Arguments = mpsc::UnboundedSender<FiberActorEvent>;

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        sender: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        Ok(sender)
    }

    async fn handle(
        &self,
        _myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        sender: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        if let NetworkActorMessage::Fiber(FiberActorMessage::Event(event)) = message {
            let _ = sender.send(event);
        }
        Ok(())
    }
}

async fn spawn_test_actors(
    tx_status: TxStatus,
    send_tx_should_fail: bool,
) -> (
    ActorRef<InFlightCkbTxActorMessage>,
    mpsc::UnboundedReceiver<FiberActorEvent>,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
    ActorRef<CkbTxTracingMessage>,
    Hash256,
) {
    let error = send_tx_should_fail.then_some(permanent_send_tx_error as fn() -> RpcError);
    spawn_test_actors_with(
        tx_status,
        error,
        InFlightCkbTxKind::Funding(Hash256::from([1; 32])),
        false,
    )
    .await
}

fn sign_funding_spend_tx(tx: TransactionView) -> TransactionView {
    let sk = SecretKey::from_slice(&[0x11; 32]).expect("valid secret key");
    let keypair = Keypair::from_secret_key(SECP256K1, &sk);
    let (xonly, _) = keypair.x_only_public_key();
    let msg = compute_tx_message(&tx);
    let sig = SECP256K1.sign_schnorr_no_aux_rand(&msg, &keypair);
    let mut witness = Vec::with_capacity(XUDT_COMPATIBLE_WITNESS.len() + 32 + 64);
    witness.extend_from_slice(&XUDT_COMPATIBLE_WITNESS);
    witness.extend_from_slice(&xonly.serialize());
    witness.extend_from_slice(sig.as_ref());
    tx.as_advanced_builder()
        .set_witnesses(vec![witness.pack()])
        .build()
}

fn valid_tx_for_kind(tx_kind: &InFlightCkbTxKind) -> TransactionView {
    match tx_kind {
        InFlightCkbTxKind::Funding(_) => TransactionView::new_advanced_builder()
            .cell_dep(CellDep::default())
            .input(
                CellInput::new_builder()
                    .previous_output(OutPoint::default())
                    .build(),
            )
            .output(
                CellOutput::new_builder()
                    .capacity(200_000_000_000u64)
                    .lock(Script::new_builder().args([0u8; 20].pack()).build())
                    .build(),
            )
            .output_data(ckb_types::packed::Bytes::default())
            .build(),
        InFlightCkbTxKind::Closing(_, _, true) => {
            let mut output_lock_args = [0u8; 58];
            let delay_since = ckb_sdk::Since::new(
                ckb_sdk::SinceType::EpochNumberWithFraction,
                ckb_types::core::EpochNumberWithFraction::new(1, 0, 1).full_value(),
                true,
            )
            .value();
            output_lock_args[20..28].copy_from_slice(&delay_since.to_le_bytes());
            output_lock_args[56] = 0x00;
            output_lock_args[57] = fiber_types::ChannelFeatures::V2.bits();
            let tx = TransactionView::new_advanced_builder()
                .cell_dep(CellDep::default())
                .input(
                    CellInput::new_builder()
                        .previous_output(OutPoint::default())
                        .build(),
                )
                .output(
                    CellOutput::new_builder()
                        .capacity(200_000_000_000u64)
                        .lock(Script::new_builder().args(output_lock_args.pack()).build())
                        .build(),
                )
                .output_data(ckb_types::packed::Bytes::default())
                .build();
            sign_funding_spend_tx(tx)
        }
        InFlightCkbTxKind::Closing(_, _, false) => {
            let tx = TransactionView::new_advanced_builder()
                .cell_dep(CellDep::default())
                .input(
                    CellInput::new_builder()
                        .previous_output(OutPoint::default())
                        .build(),
                )
                .output(
                    CellOutput::new_builder()
                        .capacity(100_000_000_000u64)
                        .lock(Script::new_builder().args([1u8; 20].pack()).build())
                        .build(),
                )
                .output_data(ckb_types::packed::Bytes::default())
                .output(
                    CellOutput::new_builder()
                        .capacity(100_000_000_000u64)
                        .lock(Script::new_builder().args([2u8; 20].pack()).build())
                        .build(),
                )
                .output_data(ckb_types::packed::Bytes::default())
                .build();
            sign_funding_spend_tx(tx)
        }
    }
}

struct SpawnedTestActors {
    in_flight_actor: ActorRef<InFlightCkbTxActorMessage>,
    in_flight_handle: ractor::concurrency::JoinHandle<()>,
    event_rx: mpsc::UnboundedReceiver<FiberActorEvent>,
    send_tx_calls: Arc<AtomicUsize>,
    report_send_tx_error_calls: Arc<AtomicUsize>,
    remove_tx_tracers_calls: Arc<AtomicUsize>,
    get_transaction_calls: Arc<AtomicUsize>,
    tracing_actor: ActorRef<CkbTxTracingMessage>,
    tx_hash: Hash256,
}

async fn spawn_test_actors_with_tx(
    tx_status: TxStatus,
    send_tx_error: Option<fn() -> RpcError>,
    tx_kind: InFlightCkbTxKind,
    only_abort_on_input_spent: bool,
    tx: TransactionView,
) -> SpawnedTestActors {
    let (tracing_actor, _) = Actor::spawn(
        None,
        CkbTxTracingActor::new(),
        CkbTxTracingArguments {
            rpc_url: "http://127.0.0.1:0".to_string(),
            polling_interval: Duration::from_secs(3600),
        },
    )
    .await
    .expect("spawn tracing actor");

    let tracing_actor_for_test = tracing_actor.clone();
    let send_tx_calls = Arc::new(AtomicUsize::new(0));
    let report_send_tx_error_calls = Arc::new(AtomicUsize::new(0));
    let remove_tx_tracers_calls = Arc::new(AtomicUsize::new(0));
    let get_transaction_calls = Arc::new(AtomicUsize::new(0));
    let (chain_actor, _) = Actor::spawn(
        None,
        TestChainActor,
        TestChainState {
            tracing_actor,
            send_tx_error,
            send_tx_calls: send_tx_calls.clone(),
            report_send_tx_error_calls: report_send_tx_error_calls.clone(),
            remove_tx_tracers_calls: remove_tx_tracers_calls.clone(),
        },
    )
    .await
    .expect("spawn chain actor");

    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let (network_actor, _) = Actor::spawn(None, TestNetworkActor, event_tx)
        .await
        .expect("spawn network actor");

    let tx_hash: Hash256 = tx.hash().into();
    let (in_flight_actor, in_flight_handle) = Actor::spawn(
        None,
        InFlightCkbTxActor {
            chain_actor,
            chain_client: MockChainClient {
                tx_status: tx_status.clone(),
                get_transaction_calls: get_transaction_calls.clone(),
            },
            network_actor: FiberActorRef::from_network(&network_actor),
            tx_hash,
            tx_kind,
            confirmations: 1,
        },
        InFlightCkbTxActorArguments {
            transaction: Some(tx),
            watched_inputs: Vec::new(),
            only_abort_on_input_spent,
        },
    )
    .await
    .expect("spawn in flight actor");

    SpawnedTestActors {
        in_flight_actor,
        in_flight_handle,
        event_rx,
        send_tx_calls,
        report_send_tx_error_calls,
        remove_tx_tracers_calls,
        get_transaction_calls,
        tracing_actor: tracing_actor_for_test,
        tx_hash,
    }
}

async fn spawn_test_actors_with(
    tx_status: TxStatus,
    send_tx_error: Option<fn() -> RpcError>,
    tx_kind: InFlightCkbTxKind,
    only_abort_on_input_spent: bool,
) -> (
    ActorRef<InFlightCkbTxActorMessage>,
    mpsc::UnboundedReceiver<FiberActorEvent>,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
    ActorRef<CkbTxTracingMessage>,
    Hash256,
) {
    let tx = valid_tx_for_kind(&tx_kind);
    let spawned = spawn_test_actors_with_tx(
        tx_status,
        send_tx_error,
        tx_kind,
        only_abort_on_input_spent,
        tx,
    )
    .await;
    (
        spawned.in_flight_actor,
        spawned.event_rx,
        spawned.send_tx_calls,
        spawned.report_send_tx_error_calls,
        spawned.tracing_actor,
        spawned.tx_hash,
    )
}

async fn poll_unknown_with_tip(
    tracing_actor: &ActorRef<CkbTxTracingMessage>,
    tx_hash: Hash256,
    tip_block_number: u64,
) {
    tracing_actor
        .send_message(CkbTxTracingMessage::report_tracing_result(
            CkbTxTracingResult::unknown(tx_hash),
            tip_block_number,
        ))
        .expect("report unknown poll");
}

#[tokio::test]
async fn permanent_send_tx_error_on_unknown_tx_emits_funding_transaction_failed() {
    let (_in_flight_actor, mut event_rx, send_tx_calls, report_calls, tracing_actor, tx_hash) =
        spawn_test_actors(TxStatus::Unknown, true).await;

    tokio::time::sleep(TokioDuration::from_millis(100)).await;
    assert!(report_calls.load(Ordering::SeqCst) >= 1);

    poll_unknown_with_tip(&tracing_actor, tx_hash, 100).await;
    poll_unknown_with_tip(&tracing_actor, tx_hash, 101).await;

    let event = timeout(TokioDuration::from_secs(1), event_rx.recv())
        .await
        .expect("should receive network event within timeout")
        .expect("network event channel open");
    assert!(matches!(
        event,
        FiberActorEvent::FundingTransactionFailed {
            input_spent: false,
            ..
        }
    ));
    assert_eq!(send_tx_calls.load(Ordering::SeqCst), 1);
    assert!(report_calls.load(Ordering::SeqCst) >= 1);
}

#[tokio::test]
async fn committed_preflight_skips_send_tx_and_error_reporting() {
    let (_in_flight_actor, mut event_rx, send_tx_calls, report_calls, ..) =
        spawn_test_actors(TxStatus::Committed(0, H256::default(), 0), true).await;

    let recv_result = timeout(TokioDuration::from_millis(200), event_rx.recv()).await;
    assert!(
        recv_result.is_err(),
        "committed preflight should not emit funding failure"
    );
    assert_eq!(send_tx_calls.load(Ordering::SeqCst), 0);
    assert_eq!(report_calls.load(Ordering::SeqCst), 0);
}

/// A funding whose input another transaction in the pool spends fails at the next poll, not at
/// its timeout (LSP2, 2026-10-28: a watchtower settlement had taken one of its cells).
#[tokio::test]
async fn a_pool_conflict_fails_a_funding_at_once() {
    let (_in_flight_actor, mut event_rx, send_tx_calls, report_calls, tracing_actor, tx_hash) =
        spawn_test_actors_with(
            TxStatus::Unknown,
            Some(pool_conflict),
            InFlightCkbTxKind::Funding(Hash256::from([1; 32])),
            false,
        )
        .await;

    tokio::time::sleep(TokioDuration::from_millis(100)).await;
    assert!(report_calls.load(Ordering::SeqCst) >= 1);

    poll_unknown_with_tip(&tracing_actor, tx_hash, 100).await;
    poll_unknown_with_tip(&tracing_actor, tx_hash, 101).await;

    let event = timeout(TokioDuration::from_secs(1), event_rx.recv())
        .await
        .expect("should receive network event within timeout")
        .expect("network event channel open");
    assert!(matches!(
        event,
        FiberActorEvent::FundingTransactionFailed {
            input_spent: false,
            ..
        }
    ));
    assert_eq!(send_tx_calls.load(Ordering::SeqCst), 1);
}

/// A closing that meets a pool conflict goes on as before: nothing reported, no failure.
#[tokio::test]
async fn a_pool_conflict_leaves_a_closing_as_before() {
    let pubkey = fiber_types::Privkey::from([7u8; 32]).pubkey();
    let (_in_flight_actor, mut event_rx, send_tx_calls, report_calls, tracing_actor, tx_hash) =
        spawn_test_actors_with(
            TxStatus::Unknown,
            Some(pool_conflict),
            InFlightCkbTxKind::Closing(pubkey, Hash256::from([2; 32]), true),
            false,
        )
        .await;

    tokio::time::sleep(TokioDuration::from_millis(100)).await;
    poll_unknown_with_tip(&tracing_actor, tx_hash, 100).await;
    poll_unknown_with_tip(&tracing_actor, tx_hash, 101).await;

    let recv_result = timeout(TokioDuration::from_millis(300), event_rx.recv()).await;
    assert!(
        recv_result.is_err(),
        "no closing failure for a pool conflict"
    );
    assert_eq!(send_tx_calls.load(Ordering::SeqCst), 1);
    assert_eq!(report_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn only_abort_on_input_spent_ignores_non_spent_rejection_and_fires_on_spent_input() {
    let (_in_flight_actor, mut event_rx, send_tx_calls, report_calls, tracing_actor, tx_hash) =
        spawn_test_actors_with(
            TxStatus::Unknown,
            Some(pool_conflict),
            InFlightCkbTxKind::Funding(Hash256::from([3; 32])),
            true,
        )
        .await;

    tokio::time::sleep(TokioDuration::from_millis(100)).await;
    assert_eq!(send_tx_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        report_calls.load(Ordering::SeqCst),
        0,
        "only_abort_on_input_spent must not synthesize SendTx errors into rejections"
    );

    // Non-double-spend `Rejected` polls across multiple blocks must not fire or stop the actor.
    for tip in [100, 105, 110] {
        tracing_actor
            .send_message(CkbTxTracingMessage::report_tracing_result(
                CkbTxTracingResult::new(tx_hash, TxStatus::Rejected("PoolRejectedRBF".to_string())),
                tip,
            ))
            .expect("report pool rejection");
    }
    let recv_result = timeout(TokioDuration::from_millis(150), event_rx.recv()).await;
    assert!(
        recv_result.is_err(),
        "non-input-spent Rejected status must not emit FundingTransactionFailed"
    );

    // Once a watched input is confirmed spent on-chain, the actor emits input_spent=true.
    tracing_actor
        .send_message(CkbTxTracingMessage::report_tracing_result(
            CkbTxTracingResult::watched_input_spent(tx_hash),
            120,
        ))
        .expect("report input spent at tip 120");
    tracing_actor
        .send_message(CkbTxTracingMessage::report_tracing_result(
            CkbTxTracingResult::watched_input_spent(tx_hash),
            121,
        ))
        .expect("report input spent at tip 121");

    let event = timeout(TokioDuration::from_secs(1), event_rx.recv())
        .await
        .expect("should emit FundingTransactionFailed once input spend confirms")
        .expect("network event channel open");
    assert!(matches!(
        event,
        FiberActorEvent::FundingTransactionFailed {
            input_spent: true,
            ..
        }
    ));
}

async fn assert_invalid_tx_aborts(
    kind: InFlightCkbTxKind,
    invalid_tx: TransactionView,
) -> (FiberActorEvent, Hash256) {
    let mut spawned =
        spawn_test_actors_with_tx(TxStatus::Unknown, None, kind, false, invalid_tx).await;
    let event = timeout(TokioDuration::from_secs(1), spawned.event_rx.recv())
        .await
        .expect("should emit failure event on invariant violation")
        .expect("network event channel open");
    timeout(TokioDuration::from_secs(1), spawned.in_flight_handle)
        .await
        .expect("in-flight actor should stop after invariant violation")
        .expect("actor task join");
    assert_eq!(spawned.in_flight_actor.get_status(), ActorStatus::Stopped);
    assert_eq!(spawned.send_tx_calls.load(Ordering::SeqCst), 0);
    assert_eq!(spawned.remove_tx_tracers_calls.load(Ordering::SeqCst), 1);
    (event, spawned.tx_hash)
}

#[tokio::test]
async fn invalid_funding_tx_aborts_removes_tracer_and_stops_actor() {
    // Funding output[0] lock args length != 20 violates CheckedTx::verify_funding.
    let invalid_funding_tx = TransactionView::new_advanced_builder()
        .cell_dep(CellDep::default())
        .input(
            CellInput::new_builder()
                .previous_output(OutPoint::default())
                .build(),
        )
        .output(
            CellOutput::new_builder()
                .capacity(200_000_000_000u64)
                .lock(Script::new_builder().args([0u8; 19].pack()).build())
                .build(),
        )
        .output_data(ckb_types::packed::Bytes::default())
        .build();

    let (event, _) = assert_invalid_tx_aborts(
        InFlightCkbTxKind::Funding(Hash256::from([4; 32])),
        invalid_funding_tx,
    )
    .await;
    assert!(matches!(
        event,
        FiberActorEvent::FundingTransactionFailed {
            input_spent: false,
            ..
        }
    ));
}

#[tokio::test]
async fn invalid_external_funding_tx_stops_resending_and_waits_for_input_spent() {
    // Signed external funding (only_abort_on_input_spent = true) failing verify_funding
    // must NOT emit FundingTransactionFailed { input_spent: false }, must clear state.transaction
    // so periodic SendTx stops, and must still emit input_spent = true when watched input is spent.
    let invalid_funding_tx = TransactionView::new_advanced_builder()
        .cell_dep(CellDep::default())
        .input(
            CellInput::new_builder()
                .previous_output(OutPoint::default())
                .build(),
        )
        .output(
            CellOutput::new_builder()
                .capacity(200_000_000_000u64)
                .lock(Script::new_builder().args([0u8; 19].pack()).build())
                .build(),
        )
        .output_data(ckb_types::packed::Bytes::default())
        .build();

    let mut spawned = spawn_test_actors_with_tx(
        TxStatus::Unknown,
        None,
        InFlightCkbTxKind::Funding(Hash256::from([5; 32])),
        true,
        invalid_funding_tx,
    )
    .await;

    tokio::time::sleep(TokioDuration::from_millis(100)).await;
    assert_eq!(spawned.send_tx_calls.load(Ordering::SeqCst), 0);
    assert_eq!(spawned.remove_tx_tracers_calls.load(Ordering::SeqCst), 0);
    assert_eq!(spawned.get_transaction_calls.load(Ordering::SeqCst), 1);
    assert_eq!(spawned.in_flight_actor.get_status(), ActorStatus::Running);

    let recv_result = timeout(TokioDuration::from_millis(150), spawned.event_rx.recv()).await;
    assert!(
        recv_result.is_err(),
        "external funding invariant violation must not emit FundingTransactionFailed {{ input_spent: false }}"
    );

    // Trigger another SendTx tick; because state.transaction was cleared to None,
    // send_tx must return early without re-querying CKB or re-verifying.
    spawned
        .in_flight_actor
        .send_message(InFlightCkbTxActorMessage::Internal(InternalMessage::SendTx))
        .expect("send manual SendTx tick");
    tokio::time::sleep(TokioDuration::from_millis(100)).await;
    assert_eq!(
        spawned.get_transaction_calls.load(Ordering::SeqCst),
        1,
        "state.transaction should be cleared so periodic SendTx stops"
    );
    assert_eq!(spawned.send_tx_calls.load(Ordering::SeqCst), 0);

    // Tracer remains armed: once watched input is spent, FundingTransactionFailed { input_spent: true } fires.
    spawned
        .tracing_actor
        .send_message(CkbTxTracingMessage::report_tracing_result(
            CkbTxTracingResult::watched_input_spent(spawned.tx_hash),
            120,
        ))
        .expect("report input spent at tip 120");
    spawned
        .tracing_actor
        .send_message(CkbTxTracingMessage::report_tracing_result(
            CkbTxTracingResult::watched_input_spent(spawned.tx_hash),
            121,
        ))
        .expect("report input spent at tip 121");

    let event = timeout(TokioDuration::from_secs(1), spawned.event_rx.recv())
        .await
        .expect("should emit FundingTransactionFailed once input spend confirms")
        .expect("network event channel open");
    assert!(matches!(
        event,
        FiberActorEvent::FundingTransactionFailed {
            input_spent: true,
            ..
        }
    ));
}

#[tokio::test]
async fn invalid_cooperative_close_tx_aborts_removes_tracer_and_stops_actor() {
    let pubkey = fiber_types::Privkey::from([8u8; 32]).pubkey();
    let channel_id = Hash256::from([6; 32]);
    // Sub-occupied output capacity (1 shannon) violates CheckedTx::verify_cooperative_close.
    let invalid_coop_close_tx = sign_funding_spend_tx(
        TransactionView::new_advanced_builder()
            .cell_dep(CellDep::default())
            .input(
                CellInput::new_builder()
                    .previous_output(OutPoint::default())
                    .build(),
            )
            .output(
                CellOutput::new_builder()
                    .capacity(1u64)
                    .lock(Script::new_builder().args([1u8; 20].pack()).build())
                    .build(),
            )
            .output_data(ckb_types::packed::Bytes::default())
            .output(
                CellOutput::new_builder()
                    .capacity(100_000_000_000u64)
                    .lock(Script::new_builder().args([2u8; 20].pack()).build())
                    .build(),
            )
            .output_data(ckb_types::packed::Bytes::default())
            .build(),
    );

    let (event, tx_hash) = assert_invalid_tx_aborts(
        InFlightCkbTxKind::Closing(pubkey, channel_id, false),
        invalid_coop_close_tx,
    )
    .await;
    assert!(matches!(
        event,
        FiberActorEvent::ClosingTransactionFailed(pk, cid, hash)
            if pk == pubkey && cid == channel_id && hash == tx_hash.into()
    ));
}

#[tokio::test]
async fn invalid_commitment_tx_aborts_removes_tracer_and_stops_actor() {
    let pubkey = fiber_types::Privkey::from([9u8; 32]).pubkey();
    let channel_id = Hash256::from([7; 32]);
    // Commitment output[0] with invalid lock args length (20 instead of 57/58) violates verify_commitment.
    let invalid_commitment_tx = sign_funding_spend_tx(
        TransactionView::new_advanced_builder()
            .cell_dep(CellDep::default())
            .input(
                CellInput::new_builder()
                    .previous_output(OutPoint::default())
                    .build(),
            )
            .output(
                CellOutput::new_builder()
                    .capacity(200_000_000_000u64)
                    .lock(Script::new_builder().args([0u8; 20].pack()).build())
                    .build(),
            )
            .output_data(ckb_types::packed::Bytes::default())
            .build(),
    );

    let (event, tx_hash) = assert_invalid_tx_aborts(
        InFlightCkbTxKind::Closing(pubkey, channel_id, true),
        invalid_commitment_tx,
    )
    .await;
    assert!(matches!(
        event,
        FiberActorEvent::ClosingTransactionFailed(pk, cid, hash)
            if pk == pubkey && cid == channel_id && hash == tx_hash.into()
    ));
}

type TimestampResponses =
    Arc<std::sync::Mutex<std::collections::VecDeque<Result<Option<u64>, anyhow::Error>>>>;

struct SequenceTimestampChainClient {
    responses: TimestampResponses,
    get_block_timestamp_calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl CkbChainClient for SequenceTimestampChainClient {
    async fn get_transaction(&self, _hash: H256) -> Result<GetTxResponse, anyhow::Error> {
        Ok(GetTxResponse {
            transaction: None,
            tx_status: TxStatus::Unknown,
        })
    }

    async fn get_cells(
        &self,
        _search_key: SearchKey,
        _order: Order,
        _limit: u32,
        _after: Option<JsonBytes>,
    ) -> Result<Pagination<Cell>, anyhow::Error> {
        Ok(Pagination {
            objects: vec![],
            last_cursor: JsonBytes::from_bytes(ckb_types::bytes::Bytes::new()),
        })
    }

    async fn get_transactions(
        &self,
        _search_key: SearchKey,
        _order: Order,
        _limit: u32,
        _after: Option<JsonBytes>,
    ) -> Result<Pagination<ckb_sdk::rpc::ckb_indexer::Tx>, anyhow::Error> {
        Ok(Pagination {
            objects: vec![],
            last_cursor: JsonBytes::from_bytes(ckb_types::bytes::Bytes::new()),
        })
    }

    async fn get_block_timestamp(
        &self,
        _block_hash: Hash256,
    ) -> Result<Option<u64>, anyhow::Error> {
        self.get_block_timestamp_calls
            .fetch_add(1, Ordering::SeqCst);
        self.responses
            .lock()
            .expect("lock timestamp responses")
            .pop_front()
            .unwrap_or(Ok(None))
    }

    async fn get_shutdown_tx(
        &self,
        _funding_lock_script: ckb_types::packed::Script,
    ) -> Result<Option<GetShutdownTxResponse>, anyhow::Error> {
        Ok(None)
    }

    async fn get_live_cell(
        &self,
        _out_point: ckb_types::packed::OutPoint,
        _with_data: bool,
    ) -> Result<ckb_jsonrpc_types::CellWithStatus, anyhow::Error> {
        Err(anyhow::anyhow!("get_live_cell not configured"))
    }
}

#[tokio::test]
async fn trace_only_funding_retries_after_get_block_timestamp_failure_and_none() {
    let (tracing_actor, _) = Actor::spawn(
        None,
        CkbTxTracingActor::new(),
        CkbTxTracingArguments {
            rpc_url: "http://127.0.0.1:0".to_string(),
            polling_interval: Duration::from_secs(3600),
        },
    )
    .await
    .expect("spawn tracing actor");

    let (chain_actor, _) = Actor::spawn(
        None,
        TestChainActor,
        TestChainState {
            tracing_actor,
            send_tx_error: None,
            send_tx_calls: Arc::new(AtomicUsize::new(0)),
            report_send_tx_error_calls: Arc::new(AtomicUsize::new(0)),
            remove_tx_tracers_calls: Arc::new(AtomicUsize::new(0)),
        },
    )
    .await
    .expect("spawn chain actor");

    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let (network_actor, _) = Actor::spawn(None, TestNetworkActor, event_tx)
        .await
        .expect("spawn network actor");

    let tx_hash = Hash256::from([0xab; 32]);
    let block_hash = H256::from([0xcd; 32]);
    let expected_timestamp = 1_700_000_000_000_u64;
    let get_block_timestamp_calls = Arc::new(AtomicUsize::new(0));
    let responses = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from([
        Err(anyhow::anyhow!("transient rpc timeout")),
        Ok(None),
        Ok(Some(expected_timestamp)),
    ])));

    let (in_flight_actor, in_flight_handle) = Actor::spawn(
        None,
        InFlightCkbTxActor {
            chain_actor,
            chain_client: SequenceTimestampChainClient {
                responses,
                get_block_timestamp_calls: get_block_timestamp_calls.clone(),
            },
            network_actor: FiberActorRef::from_network(&network_actor),
            tx_hash,
            tx_kind: InFlightCkbTxKind::Funding(Hash256::from([1; 32])),
            confirmations: 1,
        },
        InFlightCkbTxActorArguments {
            transaction: None,
            watched_inputs: Vec::new(),
            only_abort_on_input_spent: true,
        },
    )
    .await
    .expect("spawn trace-only in flight actor");

    // Deliver the one-shot Committed tracing result without ever sending SendTx.
    in_flight_actor
        .send_message(InFlightCkbTxActorMessage::Internal(
            InternalMessage::ReportTracingResult(CkbTxTracingResult::new(
                tx_hash,
                TxStatus::Committed(42, block_hash.clone(), 0),
            )),
        ))
        .expect("deliver committed tracing result");

    let event = timeout(TokioDuration::from_secs(10), event_rx.recv())
        .await
        .expect("trace-only actor must retry get_block_timestamp and emit confirmation")
        .expect("network event channel open");
    match event {
        FiberActorEvent::FundingTransactionConfirmed(
            outpoint,
            confirmed_block_hash,
            tx_index,
            timestamp,
        ) => {
            assert_eq!(outpoint, OutPoint::new(tx_hash.into(), 0));
            assert_eq!(confirmed_block_hash, block_hash);
            assert_eq!(tx_index, 0);
            assert_eq!(timestamp, expected_timestamp);
        }
        other => panic!("expected FundingTransactionConfirmed, got {:?}", other),
    }

    assert_eq!(get_block_timestamp_calls.load(Ordering::SeqCst), 3);
    timeout(TokioDuration::from_secs(2), in_flight_handle)
        .await
        .expect("actor should stop after emitting confirmation")
        .expect("actor join");
    assert_eq!(in_flight_actor.get_status(), ActorStatus::Stopped);
}
