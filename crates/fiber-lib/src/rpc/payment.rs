use crate::fiber::graph::NetworkGraphStateStore;
use crate::fiber::network::BuildRouterCommand;
use crate::fiber::payment::SendPaymentWithRouterCommand;
use crate::fiber::{
    channel::ChannelActorStateStore, payment::SendPaymentCommand, FiberActorCommand,
    FiberActorMessage, FiberActorRef, NetworkActorMessage,
};
use crate::rpc::utils::{
    decode_payment_list_cursor, encode_payment_list_cursor, rpc_error, RpcResultExt,
};
use crate::rpc_scope::{BackendResolver, RpcBackendStore, ScopedBackend};
use crate::{handle_actor_call, log_and_error};
#[cfg(debug_assertions)]
use fiber_json_types::SessionRoute as JsonSessionRoute;
use fiber_json_types::{
    PaymentCustomRecords as JsonPaymentCustomRecords, RouterHop as JsonRouterHop,
};
use std::collections::HashSet;

#[cfg(not(target_arch = "wasm32"))]
use jsonrpsee::proc_macros::rpc;
use jsonrpsee::types::ErrorObjectOwned;
#[cfg(not(target_arch = "wasm32"))]
use jsonrpsee::Extensions;

use ractor::{call, ActorRef};

pub use fiber_json_types::{
    BuildPaymentRouterResult, BuildRouterParams, GetPaymentCommandParams, GetPaymentCommandResult,
    HopHint, ListPaymentsParams, ListPaymentsResult, PaymentCustomRecords,
    SendPaymentCommandParams, SendPaymentWithRouterParams, SortOrder,
};

/// RPC module for channel management.
#[cfg(not(target_arch = "wasm32"))]
#[rpc(server)]
trait PaymentRpc {
    /// Sends a payment to a peer.
    #[method(name = "send_payment", with_extensions)]
    async fn send_payment(
        &self,
        params: SendPaymentCommandParams,
    ) -> Result<GetPaymentCommandResult, ErrorObjectOwned>;

    /// Retrieves a payment.
    #[method(name = "get_payment", with_extensions)]
    async fn get_payment(
        &self,
        params: GetPaymentCommandParams,
    ) -> Result<GetPaymentCommandResult, ErrorObjectOwned>;

    /// Builds a router with a list of pubkeys and required channels.
    #[method(name = "build_router", with_extensions)]
    async fn build_router(
        &self,
        params: BuildRouterParams,
    ) -> Result<BuildPaymentRouterResult, ErrorObjectOwned>;

    /// Sends a payment to a peer with specified router.
    /// This method differs from SendPayment in that it allows users to specify a full route manually.
    ///
    /// A typical use case is **channel rebalancing**: you can construct a circular route
    /// (your node -> intermediate nodes -> your node) to shift liquidity between your channels.
    ///
    /// To rebalance, follow these steps:
    ///
    /// 1. Call `build_router` with `hops_info` defining the circular route you want,
    ///    e.g. your_node -> peer_A -> peer_B -> your_node.
    /// 2. Call `send_payment_with_router` with the returned `router_hops` and `keysend: true`.
    ///
    /// Only routing fees are deducted; your total balance across channels remains the same.
    #[method(name = "send_payment_with_router", with_extensions)]
    async fn send_payment_with_router(
        &self,
        params: SendPaymentWithRouterParams,
    ) -> Result<GetPaymentCommandResult, ErrorObjectOwned>;

    /// Lists payments ordered by creation time (`desc` newest first by default, or `asc`
    /// oldest first), breaking timestamp ties by payment hash. Time-range bounds
    /// (`created_at_start` and `created_at_end`) seek directly in the creation-time index.
    /// Each call examines at most 1,000 payments. Keep the same filters and `order` and
    /// pass `last_cursor` as `after` until the cursor is null, even when a page has no matches.
    #[method(name = "list_payments", with_extensions)]
    async fn list_payments(
        &self,
        params: ListPaymentsParams,
    ) -> Result<ListPaymentsResult, ErrorObjectOwned>;
}

pub struct PaymentRpcServerImpl<S> {
    backend: BackendResolver<S>,
}

impl<S: RpcBackendStore> PaymentRpcServerImpl<S> {
    pub fn new(actor: ActorRef<NetworkActorMessage>, store: S) -> Self {
        Self::new_fiber(FiberActorRef::from_network(&actor), store)
    }

    pub(crate) fn new_fiber(actor: FiberActorRef, store: S) -> Self {
        PaymentRpcServerImpl {
            backend: BackendResolver::new(Some(actor), store, None),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn with_lsp_actor(mut self, lsp_actor: crate::rpc::tenant::LspActorHandle) -> Self {
        self.backend = self.backend.with_lsp_actor(lsp_actor);
        self
    }

    /// Resolve the caller's tenant and wrap it for the handler bodies.
    #[cfg(not(target_arch = "wasm32"))]
    async fn backend_for(
        &self,
        extensions: &Extensions,
    ) -> Result<PaymentBackend<S>, ErrorObjectOwned> {
        Ok(PaymentBackend(self.backend.resolve(extensions).await?))
    }

    /// Resolve a query target that may name a tenant explicitly.
    #[cfg(not(target_arch = "wasm32"))]
    async fn backend_for_query(
        &self,
        extensions: &Extensions,
        requested_tenant: Option<&str>,
    ) -> Result<PaymentBackend<S>, ErrorObjectOwned> {
        Ok(PaymentBackend(
            self.backend
                .resolve_query(extensions, requested_tenant)
                .await?,
        ))
    }

    /// Resolve a store-only query target without activating cold tenant runtimes.
    #[cfg(not(target_arch = "wasm32"))]
    async fn backend_for_store_query(
        &self,
        extensions: &Extensions,
        requested_tenant: Option<&str>,
    ) -> Result<PaymentBackend<S>, ErrorObjectOwned> {
        Ok(PaymentBackend(
            self.backend
                .resolve_store_query(extensions, requested_tenant)
                .await?,
        ))
    }

    /// The public backend, for callers that hold no request (wasm bindings).
    ///
    /// Not available to handlers: they must resolve the request's tenant first.
    #[cfg(any(test, target_arch = "wasm32"))]
    pub fn public_handler(&self) -> PaymentBackend<S> {
        PaymentBackend(self.backend.public_scope())
    }
}

/// Everything a payment handler runs against.
///
/// A thin view over the resolved [`ScopedBackend`]; the bodies live here, so the
/// registered RPC type holds no actor at all.
#[doc(hidden)]
pub struct PaymentBackend<S>(ScopedBackend<S>);

impl<S> std::ops::Deref for PaymentBackend<S> {
    type Target = ScopedBackend<S>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[async_trait::async_trait]
impl<S> PaymentRpcServer for PaymentRpcServerImpl<S>
where
    S: ChannelActorStateStore + NetworkGraphStateStore + RpcBackendStore + Send + Sync + 'static,
{
    /// Sends a payment to a peer.
    async fn send_payment(
        &self,
        extensions: &Extensions,
        params: SendPaymentCommandParams,
    ) -> Result<GetPaymentCommandResult, ErrorObjectOwned> {
        self.backend_for(extensions)
            .await?
            .send_payment(params)
            .await
    }

    /// Retrieves a payment.
    async fn get_payment(
        &self,
        extensions: &Extensions,
        params: GetPaymentCommandParams,
    ) -> Result<GetPaymentCommandResult, ErrorObjectOwned> {
        let backend = self
            .backend_for_query(extensions, params.tenant_id.as_deref())
            .await?;
        let params = GetPaymentCommandParams {
            payment_hash: params.payment_hash,
            tenant_id: None,
        };
        backend.get_payment(params).await
    }

    /// Builds a router with a list of pubkeys and required channels.
    async fn build_router(
        &self,
        extensions: &Extensions,
        params: BuildRouterParams,
    ) -> Result<BuildPaymentRouterResult, ErrorObjectOwned> {
        self.backend_for(extensions)
            .await?
            .build_router(params)
            .await
    }

    /// Sends a payment to a peer with specified router.
    /// This method differs from SendPayment in that it allows users to specify a full route manually.
    /// This can be used for things like channel rebalancing.
    async fn send_payment_with_router(
        &self,
        extensions: &Extensions,
        params: SendPaymentWithRouterParams,
    ) -> Result<GetPaymentCommandResult, ErrorObjectOwned> {
        self.backend_for(extensions)
            .await?
            .send_payment_with_router(params)
            .await
    }

    /// Lists payments ordered by creation time, optionally filtered by statuses and time range.
    async fn list_payments(
        &self,
        extensions: &Extensions,
        params: ListPaymentsParams,
    ) -> Result<ListPaymentsResult, ErrorObjectOwned> {
        validate_list_payments_params(&params)?;
        let backend = self
            .backend_for_store_query(extensions, params.tenant_id.as_deref())
            .await?;
        let params = ListPaymentsParams {
            tenant_id: None,
            ..params
        };
        backend.list_payments(params).await
    }
}

/// Helper to convert an internal SendPaymentResponse to the JSON result type.
fn send_payment_response_to_json(
    response: &crate::fiber::network::SendPaymentResponse,
) -> GetPaymentCommandResult {
    GetPaymentCommandResult {
        payment_hash: response.payment_hash.into(),
        payment_preimage: response.payment_preimage.map(Into::into),
        status: response.status.into(),
        created_at: response.created_at,
        last_updated_at: response.last_updated_at,
        failed_error: response.failed_error.clone(),
        fee: response.fee,
        custom_records: response
            .custom_records
            .as_ref()
            .cloned()
            .map(JsonPaymentCustomRecords::from),
        #[cfg(debug_assertions)]
        routers: response
            .routers
            .iter()
            .cloned()
            .map(JsonSessionRoute::from)
            .collect(),
    }
}

impl<S> PaymentBackend<S>
where
    S: ChannelActorStateStore + NetworkGraphStateStore + Send + Sync + 'static,
{
    pub async fn send_payment(
        &self,
        params: SendPaymentCommandParams,
    ) -> Result<GetPaymentCommandResult, ErrorObjectOwned> {
        let target_pubkey = params
            .target_pubkey
            .map(fiber_types::Pubkey::try_from)
            .transpose()
            .rpc_err()?;
        let payment_hash = params.payment_hash.map(fiber_types::Hash256::from);
        let trampoline_hops = params
            .trampoline_hops
            .as_ref()
            .map(|hops| {
                hops.iter()
                    .copied()
                    .map(fiber_types::Pubkey::try_from)
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()
            .rpc_err()?;
        let custom_records = params
            .custom_records
            .clone()
            .map(fiber_types::PaymentCustomRecords::from);
        let hop_hints = params
            .hop_hints
            .as_ref()
            .map(|hints| {
                hints
                    .iter()
                    .cloned()
                    .map(fiber_types::HopHint::try_from)
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()
            .rpc_err()?;

        let message = |rpc_reply| -> FiberActorMessage {
            FiberActorMessage::new_command(FiberActorCommand::SendPayment(
                SendPaymentCommand {
                    target_pubkey,
                    amount: params.amount,
                    payment_hash,
                    final_tlc_expiry_delta: params.final_tlc_expiry_delta,
                    tlc_expiry_limit: params.tlc_expiry_limit,
                    invoice: params.invoice.clone(),
                    timeout: params.timeout,
                    max_fee_amount: params.max_fee_amount,
                    max_fee_rate: params.max_fee_rate,
                    max_parts: params.max_parts,
                    trampoline_hops,
                    keysend: params.keysend,
                    udt_type_script: params.udt_type_script.clone().map(|s| s.into()),
                    allow_self_payment: params.allow_self_payment.unwrap_or(false),
                    custom_records,
                    hop_hints,
                    dry_run: params.dry_run.unwrap_or(false),
                },
                rpc_reply,
            ))
        };
        handle_actor_call!(self.actor()?, message, params)
            .map(|response| send_payment_response_to_json(&response))
    }

    pub async fn get_payment(
        &self,
        params: GetPaymentCommandParams,
    ) -> Result<GetPaymentCommandResult, ErrorObjectOwned> {
        if params.tenant_id.is_some() {
            return Err(rpc_error(
                "tenant_id is only supported by the native get_payment RPC",
            ));
        }
        let payment_hash: crate::fiber_types::Hash256 = params.payment_hash.into();
        let message = |rpc_reply| -> FiberActorMessage {
            FiberActorMessage::new_command(FiberActorCommand::GetPayment(
                payment_hash.into(),
                rpc_reply,
            ))
        };
        handle_actor_call!(self.actor()?, message, params)
            .map(|response| send_payment_response_to_json(&response))
    }

    pub async fn build_router(
        &self,
        params: BuildRouterParams,
    ) -> Result<BuildPaymentRouterResult, ErrorObjectOwned> {
        let hops_info: Vec<_> = params
            .hops_info
            .iter()
            .cloned()
            .map(fiber_types::HopRequire::try_from)
            .collect::<Result<Vec<_>, _>>()
            .rpc_err()?;

        let message = |rpc_reply| -> FiberActorMessage {
            FiberActorMessage::new_command(FiberActorCommand::BuildPaymentRouter(
                BuildRouterCommand {
                    amount: params.amount,
                    hops_info,
                    udt_type_script: params.udt_type_script.clone().map(|x| x.into()),
                    final_tlc_expiry_delta: params.final_tlc_expiry_delta,
                },
                rpc_reply,
            ))
        };

        handle_actor_call!(self.actor()?, message, params).map(|response| {
            BuildPaymentRouterResult {
                router_hops: response
                    .router_hops
                    .into_iter()
                    .map(JsonRouterHop::from)
                    .collect(),
            }
        })
    }

    pub async fn send_payment_with_router(
        &self,
        params: SendPaymentWithRouterParams,
    ) -> Result<GetPaymentCommandResult, ErrorObjectOwned> {
        let payment_hash = params.payment_hash.map(fiber_types::Hash256::from);
        let router: Vec<_> = params
            .router
            .iter()
            .cloned()
            .map(fiber_types::RouterHop::try_from)
            .collect::<Result<Vec<_>, _>>()
            .rpc_err()?;
        let custom_records = params
            .custom_records
            .clone()
            .map(fiber_types::PaymentCustomRecords::from);

        let message = |rpc_reply| -> FiberActorMessage {
            FiberActorMessage::new_command(FiberActorCommand::SendPaymentWithRouter(
                SendPaymentWithRouterCommand {
                    payment_hash,
                    router,
                    invoice: params.invoice.clone(),
                    keysend: params.keysend,
                    udt_type_script: params.udt_type_script.clone().map(|s| s.into()),
                    custom_records,
                    dry_run: params.dry_run.unwrap_or(false),
                },
                rpc_reply,
            ))
        };
        handle_actor_call!(self.actor()?, message, params)
            .map(|response| send_payment_response_to_json(&response))
    }

    pub async fn list_payments(
        &self,
        params: ListPaymentsParams,
    ) -> Result<ListPaymentsResult, ErrorObjectOwned> {
        const BATCH_SIZE: usize = 100;
        const MAX_SCAN: usize = 1_000;
        if params.tenant_id.is_some() {
            return Err(rpc_error(
                "tenant_id is only supported by the native list_payments RPC",
            ));
        }
        let (limit, statuses, order, mut after) = validate_list_payments_params(&params)?;
        let descending = order == SortOrder::Desc;

        // PaymentSession.created_at is stored as u64 milliseconds. If the requested
        // lower bound exceeds u64::MAX, no payment can fall within the range.
        let created_at_start = match params.created_at_start {
            Some(start) if start > u64::MAX as u128 => {
                return Ok(ListPaymentsResult {
                    payments: Vec::new(),
                    last_cursor: None,
                });
            }
            Some(start) => Some(start as u64),
            None => None,
        };
        let created_at_end = params
            .created_at_end
            .map(|end| end.min(u64::MAX as u128) as u64);

        let filtered = statuses.is_some();
        let mut payments = Vec::with_capacity(limit);
        for _ in 0..MAX_SCAN / BATCH_SIZE {
            let remaining = limit - payments.len();
            // When unfiltered, fetch one extra entry on the final batch so an
            // exact-limit page can detect EOF and return `last_cursor: None`.
            let scan_limit = if filtered {
                BATCH_SIZE
            } else if remaining <= BATCH_SIZE {
                remaining + 1
            } else {
                BATCH_SIZE
            };
            let (batch, last_scanned, exhausted) = self.store.scan_payment_sessions_by_created_at(
                scan_limit,
                remaining,
                created_at_start,
                created_at_end,
                after,
                descending,
                statuses.as_ref(),
            );
            if let Some(cursor) = last_scanned {
                after = Some(cursor);
            }
            for session in batch {
                let status = session.status;
                let response = crate::fiber::network::SendPaymentResponse::from_session_with_status(
                    session, status,
                );
                payments.push(send_payment_response_to_json(&response));
            }
            if exhausted {
                after = None;
                break;
            }
            if payments.len() == limit {
                break;
            }
        }

        Ok(ListPaymentsResult {
            payments,
            last_cursor: after
                .map(|(created_at, hash)| encode_payment_list_cursor(order, created_at, hash)),
        })
    }
}

#[allow(clippy::type_complexity)]
fn validate_list_payments_params(
    params: &ListPaymentsParams,
) -> Result<
    (
        usize,
        Option<HashSet<fiber_types::PaymentStatus>>,
        SortOrder,
        Option<(u64, fiber_types::Hash256)>,
    ),
    ErrorObjectOwned,
> {
    let limit = params.limit.unwrap_or(15).min(500) as usize;
    if limit == 0 {
        return Err(rpc_error("limit must be positive"));
    }
    if let (Some(start), Some(end)) = (params.created_at_start, params.created_at_end) {
        if start > end {
            return Err(rpc_error("created_at_start must not exceed created_at_end"));
        }
    }
    let statuses = params.statuses.as_ref().map(|values| {
        values
            .iter()
            .copied()
            .map(fiber_types::PaymentStatus::from)
            .collect::<HashSet<_>>()
    });
    if statuses.as_ref().is_some_and(HashSet::is_empty) {
        return Err(rpc_error("statuses must not be empty"));
    }
    let order = params.order.unwrap_or_default();
    let after = params
        .after
        .as_ref()
        .map(|cursor| decode_payment_list_cursor(cursor, order))
        .transpose()?;
    Ok((limit, statuses, order, after))
}
