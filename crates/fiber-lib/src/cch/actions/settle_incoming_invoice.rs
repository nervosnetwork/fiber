use anyhow::{anyhow, Result};
use lnd_grpc_tonic_client::invoicesrpc;
use ractor::ActorRef;

use crate::{
    cch::{
        actions::{
            backend_dispatchers::{dispatch_invoice_handler, InvoiceHandlerType},
            ActionExecutor,
        },
        actor::CchState,
        trackers::{CchTrackingEvent, InvoiceSource, LndConnectionInfo},
        CchFiberAgentRef, CchFiberSettleInvoiceError, CchMessage, CchOrderStore,
    },
    invoice::CkbInvoiceStatus,
};
use fiber_types::{CchOrder, CchOrderStatus, Hash256};

pub struct SettleIncomingInvoiceDispatcher;

pub struct SettleFiberIncomingInvoiceExecutor {
    payment_hash: Hash256,
    payment_preimage: Hash256,
    cch_actor_ref: ActorRef<CchMessage>,
    fiber_agent_ref: CchFiberAgentRef,
}

#[async_trait::async_trait]
impl ActionExecutor for SettleFiberIncomingInvoiceExecutor {
    async fn execute(self: Box<Self>) -> Result<()> {
        let payment_hash = self.payment_hash;
        let payment_preimage = self.payment_preimage;

        match self
            .fiber_agent_ref
            .call_settle_invoice(payment_hash, payment_preimage)
            .await
        {
            Ok(()) => Ok(()),
            Err(CchFiberSettleInvoiceError::AlreadyPaid) => {
                self.cch_actor_ref.send_message(CchMessage::TrackingEvent(
                    CchTrackingEvent::InvoiceChanged {
                        payment_hash,
                        source: InvoiceSource::Fiber,
                        status: CkbInvoiceStatus::Paid,
                        failure_reason: None,
                    },
                ))?;
                Ok(())
            }
            Err(CchFiberSettleInvoiceError::Permanent(err)) => {
                self.cch_actor_ref.send_message(CchMessage::TrackingEvent(
                    CchTrackingEvent::InvoiceChanged {
                        payment_hash,
                        source: InvoiceSource::Fiber,
                        status: CkbInvoiceStatus::Cancelled,
                        failure_reason: Some(format!(
                            "SettleFiberIncomingInvoiceExecutor permanent failure: {}",
                            err
                        )),
                    },
                ))?;
                Ok(())
            }
            Err(CchFiberSettleInvoiceError::Transient(err)) => {
                Err(anyhow!("SettleFiberIncomingInvoiceExecutor error: {}", err))
            }
        }
    }
}

pub struct SettleLightningIncomingInvoiceExecutor {
    payment_hash: Hash256,
    payment_preimage: Hash256,
    lnd_connection: LndConnectionInfo,
    #[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
    simulated_lnd: Option<std::sync::Arc<dyn crate::cch::SimulatedLndBackend>>,
    cch_actor_ref: ActorRef<CchMessage>,
}

#[async_trait::async_trait]
impl ActionExecutor for SettleLightningIncomingInvoiceExecutor {
    async fn execute(self: Box<Self>) -> Result<()> {
        #[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
        if let Some(backend) = self.simulated_lnd {
            return backend
                .settle_invoice(self.payment_hash, self.payment_preimage)
                .await;
        }
        // settle the lnd invoice
        let req = invoicesrpc::SettleInvoiceMsg {
            preimage: self.payment_preimage.into(),
        };
        tracing::debug!(
            "SettleLightningIncomingInvoiceExecutor request payment_hash={:x} has_preimage=true",
            self.payment_hash
        );

        let mut client = self.lnd_connection.create_invoices_client().await?;
        // TODO: set a fee
        match client.settle_invoice(req).await {
            Ok(resp) => {
                let _resp = resp.into_inner();
                tracing::debug!(
                    "SettleLightningIncomingInvoiceExecutor response payment_hash={:x} settled=true",
                    self.payment_hash
                );
                Ok(())
            }
            Err(err) => {
                let failure_reason =
                    format!("SettleLightningIncomingInvoiceExecutor error: {:?}", err);
                if Self::is_permanent_error(err) {
                    self.cch_actor_ref.send_message(CchMessage::TrackingEvent(
                        CchTrackingEvent::InvoiceChanged {
                            payment_hash: self.payment_hash,
                            source: InvoiceSource::Lightning,
                            status: CkbInvoiceStatus::Cancelled,
                            failure_reason: Some(failure_reason),
                        },
                    ))?;
                    Ok(())
                } else {
                    Err(anyhow!(failure_reason))
                }
            }
        }
    }
}

impl SettleLightningIncomingInvoiceExecutor {
    fn is_permanent_error(status: tonic::Status) -> bool {
        status.code() == tonic::Code::InvalidArgument
    }
}

impl SettleIncomingInvoiceDispatcher {
    pub fn should_dispatch(order: &CchOrder) -> bool {
        order.status == CchOrderStatus::OutgoingSuccess
    }

    pub fn dispatch<S: CchOrderStore>(
        state: &CchState<S>,
        cch_actor_ref: &ActorRef<CchMessage>,
        order: &CchOrder,
        _retry_count: u32,
    ) -> Option<Box<dyn ActionExecutor>> {
        if !Self::should_dispatch(order) {
            return None;
        }
        let payment_preimage = order.payment_preimage?;

        match dispatch_invoice_handler(order) {
            // `CchActor` will track all fiber invoices, so there's nothing to do here to track a single invoice.
            InvoiceHandlerType::Fiber => Some(Box::new(SettleFiberIncomingInvoiceExecutor {
                payment_preimage,
                payment_hash: order.payment_hash,
                fiber_agent_ref: state.fiber_agent_ref.clone(),
                cch_actor_ref: cch_actor_ref.clone(),
            })),
            InvoiceHandlerType::Lightning => {
                Some(Box::new(SettleLightningIncomingInvoiceExecutor {
                    payment_preimage,
                    payment_hash: order.payment_hash,
                    lnd_connection: state.lnd_connection.clone(),
                    #[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
                    simulated_lnd: state.simulated_lnd.clone(),
                    cch_actor_ref: cch_actor_ref.clone(),
                }))
            }
        }
    }
}
