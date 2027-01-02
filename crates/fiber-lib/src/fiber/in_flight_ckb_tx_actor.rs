use ckb_sdk::RpcError;
use ckb_types::{
    core::{tx_pool::TxStatus, TransactionView},
    packed::OutPoint,
};
use ractor::{concurrency::Duration, Actor, ActorProcessingErr, ActorRef};
use strum::AsRefStr;

use crate::{
    ckb::{
        client::CkbChainClient, CheckedTx, CkbChainMessage, CkbTxTracer, CkbTxTracingMask,
        CkbTxTracingResult,
    },
    fiber::{types::Pubkey, FiberActorEvent},
    utils::actor::ActorHandleLogGuard,
};

use super::{FiberActorMessage, FiberActorRef, ASSUME_NETWORK_ACTOR_ALIVE};
use fiber_types::Hash256;

/// Check if an RPC error is a permanent error that should not be retried.
fn is_permanent_error(err: &RpcError) -> bool {
    crate::ckb::is_permanent_send_tx_error(err)
}

/// Whether a send error ends this transaction's wait. A pool conflict ends a funding's (the other
/// transaction took an input, so the funding is failed at once, not at its timeout), but not a
/// closing's, which goes on as before.
fn reports_send_error(kind: &InFlightCkbTxKind, err: &RpcError) -> bool {
    is_permanent_error(err)
        && (matches!(kind, InFlightCkbTxKind::Funding(_)) || !crate::ckb::is_pool_conflict(err))
}

// tx index is not returned on older ckb version, using dummy tx index instead.
// Waiting for https://github.com/nervosnetwork/ckb/pull/4583/ to be released.
const DUMMY_FUNDING_TX_INDEX: u32 = 0;

#[derive(Clone, Debug)]
pub enum InFlightCkbTxKind {
    /// Funding(channel_id)
    Funding(Hash256),
    /// Closing(pubkey, channel_id, force_closing)
    Closing(Pubkey, Hash256, bool),
}

pub struct InFlightCkbTxActor<C> {
    pub chain_actor: ActorRef<CkbChainMessage>,
    pub chain_client: C,
    pub network_actor: FiberActorRef,
    pub tx_hash: Hash256,
    pub tx_kind: InFlightCkbTxKind,
    /// Number of blocks to wait to confirm the tx status
    pub confirmations: u64,
}

const ACTOR_HANDLE_WARN_THRESHOLD_MS: u64 = 15_000;
const BLOCK_TIMESTAMP_RETRY_INTERVAL: Duration = Duration::from_secs(2);

pub struct InFlightCkbTxActorArguments {
    pub transaction: Option<TransactionView>,
    pub watched_inputs: Vec<OutPoint>,
    pub only_abort_on_input_spent: bool,
}

pub struct InFlightCkbTxActorState {
    transaction: Option<TransactionView>,
    watched_inputs: Vec<OutPoint>,
    only_abort_on_input_spent: bool,
    result: Option<CkbTxTracingResult>,
    retry_report_scheduled: bool,
}

impl InFlightCkbTxActorState {
    fn tracer_mask(&self) -> CkbTxTracingMask {
        if self.only_abort_on_input_spent {
            CkbTxTracingMask::Committed | CkbTxTracingMask::WatchedInputSpent
        } else {
            CkbTxTracingMask::Committed | CkbTxTracingMask::Rejected
        }
    }
}

#[derive(Clone, Debug)]
pub enum InternalMessage {
    Start,
    /// Send the transaction to CKB and retry on failures.
    SendTx,
    ReportTracingResult(CkbTxTracingResult),
    RetryReportTracingResult,
}

#[derive(Clone, Debug, AsRefStr)]
pub enum InFlightCkbTxActorMessage {
    /// Send the transaction. The actor may start with only tx tracer first.
    SendTx {
        tx: TransactionView,
        only_abort_on_input_spent: bool,
    },
    /// Register funding inputs to watch for double-spends while the tx is unbroadcast.
    WatchInputs {
        inputs: Vec<OutPoint>,
        only_abort_on_input_spent: bool,
    },
    /// Message for the actor itself
    Internal(InternalMessage),
}

#[async_trait::async_trait]
impl<C> Actor for InFlightCkbTxActor<C>
where
    C: CkbChainClient + Send + Sync + 'static,
{
    type Msg = InFlightCkbTxActorMessage;
    type State = InFlightCkbTxActorState;
    type Arguments = InFlightCkbTxActorArguments;

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        args: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        let mut watched_inputs = args.watched_inputs;
        if matches!(self.tx_kind, InFlightCkbTxKind::Funding(_)) {
            if let Some(tx) = args.transaction.as_ref() {
                for input in tx.input_pts_iter() {
                    if !watched_inputs.contains(&input) {
                        watched_inputs.push(input);
                    }
                }
            }
        }
        Ok(InFlightCkbTxActorState {
            transaction: args.transaction,
            watched_inputs,
            only_abort_on_input_spent: args.only_abort_on_input_spent,
            result: None,
            retry_report_scheduled: false,
        })
    }

    async fn post_start(
        &self,
        myself: ActorRef<Self::Msg>,
        _state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        myself
            .send_message(InFlightCkbTxActorMessage::Internal(InternalMessage::Start))
            .map_err(Into::into)
    }

    async fn handle(
        &self,
        myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        let _handle_log_guard = ActorHandleLogGuard::new(
            "InFlightCkbTxActor",
            message.as_ref().to_string(),
            "fiber.in_flight_ckb_tx_actor",
            ACTOR_HANDLE_WARN_THRESHOLD_MS,
        );
        match message {
            InFlightCkbTxActorMessage::Internal(InternalMessage::Start) => {
                self.start(myself, state).await
            }
            InFlightCkbTxActorMessage::Internal(InternalMessage::SendTx) => {
                self.send_tx(myself, state).await
            }
            InFlightCkbTxActorMessage::Internal(InternalMessage::ReportTracingResult(result)) => {
                if state.only_abort_on_input_spent
                    && !matches!(result.tx_status, TxStatus::Committed(..))
                    && !result.watched_input_spent
                {
                    return Ok(());
                }
                state.result = Some(result.clone());
                self.report_tracing_result(myself, state, result).await
            }
            InFlightCkbTxActorMessage::Internal(InternalMessage::RetryReportTracingResult) => {
                state.retry_report_scheduled = false;
                if let Some(result) = state.result.as_ref().cloned() {
                    return self.report_tracing_result(myself, state, result).await;
                }
                Ok(())
            }
            InFlightCkbTxActorMessage::SendTx {
                tx,
                only_abort_on_input_spent,
            } => {
                let tx_hash: Hash256 = tx.hash().into();
                // ignore if the tx has does not match
                if tx_hash == self.tx_hash {
                    let should_send_tx = state.transaction.is_none();
                    if matches!(self.tx_kind, InFlightCkbTxKind::Funding(_)) {
                        self.register_watched_inputs(
                            &myself,
                            state,
                            tx.input_pts_iter().collect(),
                            only_abort_on_input_spent,
                        )?;
                    }
                    state.transaction = Some(tx);
                    if should_send_tx {
                        self.send_tx_interval(myself).await?;
                    }
                } else {
                    tracing::error!("expected tx hash {}, got {}", self.tx_hash, tx_hash);
                }
                Ok(())
            }
            InFlightCkbTxActorMessage::WatchInputs {
                inputs,
                only_abort_on_input_spent,
            } => {
                if matches!(self.tx_kind, InFlightCkbTxKind::Funding(_)) {
                    self.register_watched_inputs(
                        &myself,
                        state,
                        inputs,
                        only_abort_on_input_spent,
                    )?;
                }
                Ok(())
            }
        }
    }
}

impl<C> InFlightCkbTxActor<C>
where
    C: CkbChainClient,
{
    /// Computes interval to send tx based on the confirmation
    fn interval(&self) -> Duration {
        Duration::from_secs(self.confirmations.max(1) * 2 * 8)
    }

    /// Get timeout to call chain RPC
    fn timeout_ms(&self) -> u64 {
        8000
    }

    fn spawn_tracer(
        &self,
        myself: &ActorRef<InFlightCkbTxActorMessage>,
        mask: CkbTxTracingMask,
        watched_inputs: Vec<OutPoint>,
    ) -> Result<(), ActorProcessingErr> {
        let tracing_request = |tx| {
            CkbChainMessage::CreateTxTracer(CkbTxTracer {
                tx_hash: self.tx_hash,
                confirmations: self.confirmations,
                mask,
                watched_inputs,
                callback: tx,
            })
        };

        self.chain_actor.call_and_forward(
            tracing_request,
            myself,
            |tracing_result| {
                InFlightCkbTxActorMessage::Internal(InternalMessage::ReportTracingResult(
                    tracing_result,
                ))
            },
            None,
        )?;
        Ok(())
    }

    fn register_watched_inputs(
        &self,
        myself: &ActorRef<InFlightCkbTxActorMessage>,
        state: &mut InFlightCkbTxActorState,
        inputs: Vec<OutPoint>,
        only_abort_on_input_spent: bool,
    ) -> Result<(), ActorProcessingErr> {
        let mode_upgraded = only_abort_on_input_spent && !state.only_abort_on_input_spent;
        state.only_abort_on_input_spent |= only_abort_on_input_spent;
        let mut added = false;
        for input in inputs {
            if !state.watched_inputs.contains(&input) {
                state.watched_inputs.push(input);
                added = true;
            }
        }
        if (added || mode_upgraded) && state.result.is_none() {
            self.spawn_tracer(myself, state.tracer_mask(), state.watched_inputs.clone())?;
        }
        Ok(())
    }

    async fn start(
        &self,
        myself: ActorRef<InFlightCkbTxActorMessage>,
        state: &mut InFlightCkbTxActorState,
    ) -> Result<(), ActorProcessingErr> {
        tracing::debug!(
            "InFlightCkbTxActor starting: tx_hash={}, tx_kind={:?}, confirmations={}, will_broadcast={}",
            self.tx_hash,
            self.tx_kind,
            self.confirmations,
            state.transaction.is_some(),
        );
        // start tx tracer
        self.spawn_tracer(&myself, state.tracer_mask(), state.watched_inputs.clone())?;

        if state.transaction.is_some() {
            self.send_tx_interval(myself).await?;
        }

        Ok(())
    }

    async fn send_tx_interval(
        &self,
        myself: ActorRef<InFlightCkbTxActorMessage>,
    ) -> Result<(), ActorProcessingErr> {
        tracing::debug!("Executing send_tx_interval for tx {}", self.tx_hash);
        let message = InFlightCkbTxActorMessage::Internal(InternalMessage::SendTx);

        // send once immediately
        myself.send_message(message.clone())?;
        myself.send_interval(self.interval(), move || message.clone());

        Ok(())
    }

    async fn send_tx(
        &self,
        myself: ActorRef<InFlightCkbTxActorMessage>,
        state: &mut InFlightCkbTxActorState,
    ) -> Result<(), ActorProcessingErr> {
        if let Some(result) = state.result.as_ref().cloned() {
            // Already got the result, retry
            return self.report_tracing_result(myself, state, result).await;
        }

        let tx = match state.transaction.as_ref().cloned() {
            Some(tx) => tx,
            None => return Ok(()),
        };
        tracing::debug!(
            "Executing send_tx for {} ({:?})",
            self.tx_hash,
            self.tx_kind
        );

        // Check the current tx status before broadcasting. The tx may already
        // be committed on chain (e.g. after a restart of the node that
        // originally broadcast the funding transaction). Re-broadcasting an
        // already committed tx returns `-301 TransactionFailedToResolve` from
        // CKB because the inputs are already spent. Defer to the tracer for
        // status rather than re-broadcasting.
        match self.chain_client.get_transaction(self.tx_hash.into()).await {
            Ok(response) => match response.tx_status {
                TxStatus::Committed(..) | TxStatus::Rejected(_) => {
                    tracing::debug!(
                        "Skipping broadcast for tx {} ({:?}): already {:?}",
                        self.tx_hash,
                        self.tx_kind,
                        response.tx_status,
                    );
                    return Ok(());
                }
                TxStatus::Pending | TxStatus::Proposed | TxStatus::Unknown => {
                    // proceed with broadcast
                }
            },
            Err(err) => {
                tracing::warn!(
                    "failed to query tx status for {} before broadcasting: {}; will attempt broadcast anyway",
                    self.tx_hash,
                    err
                );
            }
        }

        let checked_tx = match &self.tx_kind {
            InFlightCkbTxKind::Funding(_) => CheckedTx::verify_funding(tx),
            InFlightCkbTxKind::Closing(_, _, true) => CheckedTx::verify_commitment(tx),
            InFlightCkbTxKind::Closing(_, _, false) => CheckedTx::verify_cooperative_close(tx),
        };
        let checked_tx = match checked_tx {
            Ok(checked) => checked,
            Err(err) => {
                tracing::error!(
                    "refusing to broadcast tx {} ({:?}): {}",
                    self.tx_hash,
                    self.tx_kind,
                    err
                );
                if state.only_abort_on_input_spent {
                    state.transaction = None;
                    return Ok(());
                }
                let _ = self
                    .chain_actor
                    .send_message(CkbChainMessage::RemoveTxTracers(self.tx_hash));
                let result =
                    CkbTxTracingResult::new(self.tx_hash, TxStatus::Rejected(err.to_string()));
                state.result = Some(result.clone());
                return self.report_tracing_result(myself, state, result).await;
            }
        };

        match ractor::call_t!(
            self.chain_actor,
            CkbChainMessage::SendTx,
            self.timeout_ms(),
            checked_tx
        ) {
            Ok(Ok(_)) => {
                // repeat sending the tx on success to let the CKB node broadcasts it
            }
            Ok(Err(err)) => {
                tracing::error!(
                    "failed to send tx {} because of rpc error: {}",
                    self.tx_hash,
                    err
                );
                if !state.only_abort_on_input_spent && reports_send_error(&self.tx_kind, &err) {
                    let _ = self
                        .chain_actor
                        .send_message(CkbChainMessage::ReportSendTxError(self.tx_hash, err));
                }
            }
            Err(err) => {
                tracing::error!(
                    "failed to send tx {} because of ractor error: {}",
                    self.tx_hash,
                    err
                )
            }
        }

        Ok(())
    }

    fn schedule_report_retry(
        &self,
        myself: &ActorRef<InFlightCkbTxActorMessage>,
        state: &mut InFlightCkbTxActorState,
    ) {
        if !state.retry_report_scheduled {
            state.retry_report_scheduled = true;
            myself.send_after(BLOCK_TIMESTAMP_RETRY_INTERVAL, || {
                InFlightCkbTxActorMessage::Internal(InternalMessage::RetryReportTracingResult)
            });
        }
    }

    async fn report_tracing_result(
        &self,
        myself: ActorRef<InFlightCkbTxActorMessage>,
        state: &mut InFlightCkbTxActorState,
        result: CkbTxTracingResult,
    ) -> Result<(), ActorProcessingErr> {
        tracing::debug!(
            "Reporting tracing result for tx {} ({:?}): status={:?}",
            self.tx_hash,
            self.tx_kind,
            result.tx_status,
        );
        let message = match (self.tx_kind.clone(), result.tx_status) {
            (
                InFlightCkbTxKind::Funding(..),
                TxStatus::Committed(block_number, block_hash, tx_index),
            ) => {
                let _ = self
                    .chain_actor
                    .send_message(CkbChainMessage::CommitFundingTx(self.tx_hash, block_number));
                match self
                    .chain_client
                    .get_block_timestamp(block_hash.clone().into())
                    .await
                {
                    Ok(Some(timestamp)) => FiberActorEvent::FundingTransactionConfirmed(
                        OutPoint::new(self.tx_hash.into(), DUMMY_FUNDING_TX_INDEX),
                        block_hash.clone(),
                        tx_index,
                        timestamp,
                    ),
                    Ok(None) => {
                        tracing::warn!(
                            "Block timestamp not yet available for funding tx {} (block {}); scheduling retry",
                            self.tx_hash,
                            block_hash
                        );
                        self.schedule_report_retry(&myself, state);
                        return Ok(());
                    }
                    Err(err) => {
                        tracing::warn!(
                            "Failed to fetch block timestamp for funding tx {} (block {}): {}; scheduling retry",
                            self.tx_hash,
                            block_hash,
                            err
                        );
                        self.schedule_report_retry(&myself, state);
                        return Ok(());
                    }
                }
            }
            (InFlightCkbTxKind::Funding(_channel_id), status) => {
                tracing::error!(
                    "Funding transaction {:?} failed to be confirmed with final status {:?} (watched_input_spent={})",
                    self.tx_hash,
                    status,
                    result.watched_input_spent,
                );
                FiberActorEvent::FundingTransactionFailed {
                    outpoint: OutPoint::new(self.tx_hash.into(), DUMMY_FUNDING_TX_INDEX),
                    input_spent: result.watched_input_spent,
                }
            }
            (
                InFlightCkbTxKind::Closing(pubkey, channel_id, force_closing),
                TxStatus::Committed(..),
            ) => {
                tracing::info!("Closing transaction {:?} confirmed", self.tx_hash);

                // set close_by_us if we broadcast a force close
                let close_by_us = force_closing;
                FiberActorEvent::ClosingTransactionConfirmed(
                    pubkey,
                    channel_id,
                    self.tx_hash.into(),
                    force_closing,
                    close_by_us,
                )
            }
            (InFlightCkbTxKind::Closing(pubkey, channel_id, _force_closing), status) => {
                tracing::error!(
                    "Closing transaction {:?} failed to be confirmed with final status {:?}",
                    self.tx_hash,
                    status
                );
                FiberActorEvent::ClosingTransactionFailed(pubkey, channel_id, self.tx_hash.into())
            }
        };

        self.network_actor
            .send_message(FiberActorMessage::new_event(message))
            .expect(ASSUME_NETWORK_ACTOR_ALIVE);

        // The actor has done its job
        myself.stop(Some("tx tracing result already fired".to_string()));
        Ok(())
    }
}
