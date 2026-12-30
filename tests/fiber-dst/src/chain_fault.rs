//! Per-node chain fault injection for simulated CKB actor, client, and watchtower calls.

use std::sync::{Arc, Mutex, RwLock as StdRwLock};
use std::time::Duration;

use fnn::ckb::tests::test_utils::{MockChainActorMiddleware, MockChainActorState, MockChainState};
use fnn::ckb::CkbChainMessage;
use fnn::simulation::SimulatedChainClientHook;
use ractor::{ActorProcessingErr, ActorRef};
use tokio::sync::watch;

use crate::tx_mutator::OnChainTxMutator;

/// Faults affecting one node's access to the simulated chain.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChainFault {
    /// The chain is reachable.
    #[default]
    Healthy,
    /// A request takes this much additional virtual time.
    Slow(Duration),
    /// A request returns no response after this much virtual time.
    Timeout(Duration),
    /// Requests remain pending until the test restores access.
    Offline,
    /// Caller observes a stale CKB tip / indexer view lagging behind by `blocks`.
    IndexerLag(u64),
}

/// A caller of the shared chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChainEndpoint {
    /// Funding, signing, and transaction tracing commands.
    Actor,
    /// Direct CKB RPC-style queries.
    Client,
    /// The watchtower reads or submits a transaction.
    Watchtower,
}

/// A request that encountered a simulated chain fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChainFaultHit {
    /// Which chain integration path made the request.
    pub endpoint: ChainEndpoint,
    /// Name of the command or query.
    pub request: &'static str,
    /// The fault observed by the request.
    pub fault: ChainFault,
}

type ExternalFundingInput = (ckb_types::packed::OutPoint, ckb_types::packed::CellDepVec);

type TxMutatorHook = (Arc<StdRwLock<MockChainState>>, OnChainTxMutator);

/// Per-node fault control for a chain shared by multiple nodes.
#[derive(Clone, Debug)]
pub struct SimulatedChainAccess {
    fault: watch::Sender<ChainRule>,
    hits: Arc<Mutex<Vec<ChainFaultHit>>>,
    external_funding_input: Arc<Mutex<Option<ExternalFundingInput>>>,
    tx_mutator: Arc<Mutex<Option<TxMutatorHook>>>,
}

#[derive(Clone, Copy, Debug, Default)]
struct ChainRule {
    fault: ChainFault,
    target: Option<(ChainEndpoint, &'static str)>,
}

impl ChainRule {
    fn for_request(self, endpoint: ChainEndpoint, request: &str) -> ChainFault {
        if self
            .target
            .is_none_or(|target| target == (endpoint, request))
        {
            self.fault
        } else {
            ChainFault::Healthy
        }
    }
}

impl Default for SimulatedChainAccess {
    fn default() -> Self {
        Self {
            fault: watch::Sender::new(ChainRule::default()),
            hits: Arc::default(),
            external_funding_input: Arc::default(),
            tx_mutator: Arc::default(),
        }
    }
}

impl SimulatedChainAccess {
    /// Change the fault for subsequent and blocked chain requests.
    pub fn set(&self, fault: ChainFault) {
        self.fault.send_replace(ChainRule {
            fault,
            target: None,
        });
    }

    /// Target one named request while other chain operations proceed normally.
    pub fn set_for(&self, endpoint: ChainEndpoint, request: &'static str, fault: ChainFault) {
        self.fault.send_replace(ChainRule {
            fault,
            target: Some((endpoint, request)),
        });
    }

    /// Return whether a non-healthy fault is currently targeting `(endpoint, request)`.
    pub fn has_targeted_fault(&self, endpoint: ChainEndpoint, request: &'static str) -> bool {
        let rule = *self.fault.borrow();
        rule.fault != ChainFault::Healthy && rule.target == Some((endpoint, request))
    }

    /// Return the active per-caller CKB indexer/tip lag in blocks (`0` when caught up).
    pub fn indexer_lag_blocks(&self) -> u64 {
        match self.fault.borrow().fault {
            ChainFault::IndexerLag(blocks) => blocks,
            _ => 0,
        }
    }

    /// Attach the shared on-chain tx mutator so node `SendTx` messages undergo
    /// probabilistic hash-preserving witness mutation and companion lock-prefix spam.
    pub fn attach_tx_mutator(
        &self,
        state: Arc<StdRwLock<MockChainState>>,
        mutator: OnChainTxMutator,
    ) {
        *self.tx_mutator.lock().expect("tx mutator attach lock") = Some((state, mutator));
    }

    /// Configure an optional live input and cell deps to inject into `BuildUnsignedFundingTx`
    /// so external-funding simulations exercise real UTXO input tracking and double-spend aborts.
    pub fn set_external_funding_input(
        &self,
        input: Option<(ckb_types::packed::OutPoint, ckb_types::packed::CellDepVec)>,
    ) {
        *self
            .external_funding_input
            .lock()
            .expect("external funding input lock") = input;
    }

    /// Drain observed faults for the deterministic trace.
    pub fn take_hits(&self) -> Vec<ChainFaultHit> {
        std::mem::take(&mut *self.hits.lock().expect("chain fault hits"))
    }

    pub(crate) async fn before(
        &self,
        endpoint: ChainEndpoint,
        request: &'static str,
    ) -> anyhow::Result<()> {
        let mut rule = self.fault.subscribe();
        let initial = rule.borrow_and_update().for_request(endpoint, request);
        if initial == ChainFault::Offline {
            self.record(endpoint, request, initial);
        }
        let active = if initial == ChainFault::Offline {
            rule.wait_for(|rule| rule.for_request(endpoint, request) != ChainFault::Offline)
                .await?
                .for_request(endpoint, request)
        } else {
            initial
        };
        match active {
            ChainFault::Slow(duration) => {
                self.record(endpoint, request, active);
                tokio::time::sleep(duration).await;
            }
            ChainFault::Timeout(duration) => {
                tokio::time::sleep(duration).await;
                self.record(endpoint, request, active);
                if endpoint == ChainEndpoint::Actor && request == "CreateTxTracer" {
                    // `CreateTxTracer` is an in-process registration (not a CKB RPC call);
                    // delay it under Timeout, but never silently drop the registration.
                    return Ok(());
                }
                anyhow::bail!("simulated CKB {request} timed out");
            }
            ChainFault::IndexerLag(_) => {
                self.record(endpoint, request, active);
            }
            _ => {}
        }
        Ok(())
    }

    fn record(&self, endpoint: ChainEndpoint, request: &'static str, fault: ChainFault) {
        self.hits
            .lock()
            .expect("chain fault hits")
            .push(ChainFaultHit {
                endpoint,
                request,
                fault,
            });
    }
}

#[async_trait::async_trait]
impl SimulatedChainClientHook for SimulatedChainAccess {
    async fn before_client_request(&self, request: &'static str) -> anyhow::Result<()> {
        self.before(ChainEndpoint::Client, request).await
    }

    fn indexer_lag_blocks(&self) -> u64 {
        SimulatedChainAccess::indexer_lag_blocks(self)
    }
}

#[async_trait::async_trait]
impl MockChainActorMiddleware for SimulatedChainAccess {
    async fn handle(
        &mut self,
        _: ActorRef<CkbChainMessage>,
        message: CkbChainMessage,
        _: &mut MockChainActorState,
    ) -> Result<Option<CkbChainMessage>, ActorProcessingErr> {
        let request = match &message {
            CkbChainMessage::Fund(..) => "Fund",
            CkbChainMessage::BuildUnsignedFundingTx { .. } => "BuildUnsignedFundingTx",
            CkbChainMessage::VerifyFundingTx { .. } => "VerifyFundingTx",
            CkbChainMessage::Sign(..) => "Sign",
            CkbChainMessage::SendTx(..) => "SendTx",
            CkbChainMessage::CreateTxTracer(..) => "CreateTxTracer",
            _ => return Ok(Some(message)),
        };
        // A timed-out actor command drops its RPC reply port or tracing callback.
        if self.before(ChainEndpoint::Actor, request).await.is_err() {
            return Ok(None);
        }
        let message = match message {
            CkbChainMessage::BuildUnsignedFundingTx {
                mut funding_tx,
                request,
                funding_source_lock_script,
                funding_source_lock_script_cell_deps,
                funding_cell_lock_script,
                reply,
            } => {
                let injected = self
                    .external_funding_input
                    .lock()
                    .expect("external funding input lock")
                    .clone();
                if let Some((outpoint, cell_deps)) = injected {
                    let tx_builder = funding_tx
                        .take()
                        .map(|tx| tx.as_advanced_builder())
                        .unwrap_or_default()
                        .cell_deps(cell_deps)
                        .input(ckb_types::packed::CellInput::new(outpoint, 0));
                    funding_tx.update_for_self(tx_builder.build());
                }
                CkbChainMessage::BuildUnsignedFundingTx {
                    funding_tx,
                    request,
                    funding_source_lock_script,
                    funding_source_lock_script_cell_deps,
                    funding_cell_lock_script,
                    reply,
                }
            }
            CkbChainMessage::SendTx(tx, reply) => {
                let tx = if let Some((state, mutator)) = self
                    .tx_mutator
                    .lock()
                    .expect("tx mutator attach lock")
                    .clone()
                {
                    let mut guard = state.write().unwrap();
                    mutator.mutate_send_tx_preserving_hash(&mut guard, tx)
                } else {
                    tx
                };
                CkbChainMessage::SendTx(tx, reply)
            }
            other => other,
        };
        Ok(Some(message))
    }

    fn clone_box(&self) -> Box<dyn MockChainActorMiddleware> {
        Box::new(self.clone())
    }
}
