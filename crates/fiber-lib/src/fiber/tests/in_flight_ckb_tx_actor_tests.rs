use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use ckb_jsonrpc_types::JsonBytes;
use ckb_sdk::rpc::ckb_indexer::{Cell, Order, Pagination, SearchKey};
use ckb_sdk::RpcError;
use ckb_types::core::{tx_pool::TxStatus, TransactionView};
use ckb_types::prelude::*;
use ckb_types::H256;
use fiber_types::Hash256;
use ractor::{concurrency::Duration, Actor, ActorProcessingErr, ActorRef};
use tokio::sync::mpsc;
use tokio::time::{timeout, Duration as TokioDuration};

use crate::ckb::client::{CkbChainClient, GetShutdownTxResponse, GetTxResponse};
use crate::ckb::{
    CkbChainMessage, CkbTxTracingActor, CkbTxTracingArguments, CkbTxTracingMessage,
    CkbTxTracingResult,
};
use crate::fiber::{
    FiberActorEvent, FiberActorMessage, FiberActorRef, InFlightCkbTxActor,
    InFlightCkbTxActorArguments, InFlightCkbTxActorMessage, InFlightCkbTxKind, NetworkActorMessage,
};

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
}

#[async_trait::async_trait]
impl CkbChainClient for MockChainClient {
    async fn get_transaction(&self, _hash: H256) -> Result<GetTxResponse, anyhow::Error> {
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
    let (chain_actor, _) = Actor::spawn(
        None,
        TestChainActor,
        TestChainState {
            tracing_actor,
            send_tx_error,
            send_tx_calls: send_tx_calls.clone(),
            report_send_tx_error_calls: report_send_tx_error_calls.clone(),
        },
    )
    .await
    .expect("spawn chain actor");

    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let (network_actor, _) = Actor::spawn(None, TestNetworkActor, event_tx)
        .await
        .expect("spawn network actor");

    let tx = match &tx_kind {
        InFlightCkbTxKind::Funding(_) => TransactionView::new_advanced_builder()
            .input(
                ckb_types::packed::CellInput::new_builder()
                    .previous_output(ckb_types::packed::OutPoint::default())
                    .build(),
            )
            .output(
                ckb_types::packed::CellOutput::new_builder()
                    .capacity(200_000_000_000u64)
                    .lock(
                        ckb_types::packed::Script::new_builder()
                            .args(vec![0u8; 20].pack())
                            .build(),
                    )
                    .build(),
            )
            .output_data(ckb_types::packed::Bytes::default())
            .build(),
        InFlightCkbTxKind::Closing(_, _, true) => {
            let mut output_lock_args = vec![0u8; 58];
            let delay_since = ckb_sdk::Since::new(
                ckb_sdk::SinceType::EpochNumberWithFraction,
                ckb_types::core::EpochNumberWithFraction::new(1, 0, 1).full_value(),
                true,
            )
            .value();
            output_lock_args[20..28].copy_from_slice(&delay_since.to_le_bytes());
            output_lock_args[56] = 0x00;
            output_lock_args[57] = fiber_types::ChannelFeatures::V2.bits();
            TransactionView::new_advanced_builder()
                .input(
                    ckb_types::packed::CellInput::new_builder()
                        .previous_output(ckb_types::packed::OutPoint::default())
                        .build(),
                )
                .output(
                    ckb_types::packed::CellOutput::new_builder()
                        .capacity(200_000_000_000u64)
                        .lock(
                            ckb_types::packed::Script::new_builder()
                                .args(output_lock_args.pack())
                                .build(),
                        )
                        .build(),
                )
                .output_data(ckb_types::packed::Bytes::default())
                .build()
        }
        InFlightCkbTxKind::Closing(_, _, false) => TransactionView::new_advanced_builder()
            .input(
                ckb_types::packed::CellInput::new_builder()
                    .previous_output(ckb_types::packed::OutPoint::default())
                    .build(),
            )
            .output(
                ckb_types::packed::CellOutput::new_builder()
                    .capacity(100_000_000_000u64)
                    .lock(
                        ckb_types::packed::Script::new_builder()
                            .args(vec![1u8; 20].pack())
                            .build(),
                    )
                    .build(),
            )
            .output_data(ckb_types::packed::Bytes::default())
            .output(
                ckb_types::packed::CellOutput::new_builder()
                    .capacity(100_000_000_000u64)
                    .lock(
                        ckb_types::packed::Script::new_builder()
                            .args(vec![2u8; 20].pack())
                            .build(),
                    )
                    .build(),
            )
            .output_data(ckb_types::packed::Bytes::default())
            .build(),
    };
    let tx_hash: Hash256 = tx.hash().into();
    let (in_flight_actor, _) = Actor::spawn(
        None,
        InFlightCkbTxActor {
            chain_actor,
            chain_client: MockChainClient {
                tx_status: tx_status.clone(),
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

    (
        in_flight_actor,
        event_rx,
        send_tx_calls,
        report_send_tx_error_calls,
        tracing_actor_for_test,
        tx_hash,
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
