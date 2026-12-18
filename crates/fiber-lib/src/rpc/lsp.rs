//! JSON-RPC administration for the multi-tenant hosted LSP service.

use jsonrpsee::{proc_macros::rpc, types::ErrorObjectOwned};
use ractor::{call, ActorRef};

use crate::lsp::{
    HostedTenantStatus as InternalTenantStatus, LspPaymentDelivery as InternalPaymentDelivery,
    LspPaymentDeliveryStatus as InternalPaymentDeliveryStatus, LspServiceMessage,
    LspServiceStatus as InternalServiceStatus, TenantId,
    TenantRuntimeStatus as InternalTenantRuntimeStatus,
};
use crate::rpc::utils::{rpc_error, RpcResultExt};

pub use fiber_json_types::{
    GetInvoiceResult, GetPaymentCommandResult, ListLspTenantsResult, LspPaymentDelivery,
    LspPaymentDeliveryStatus, LspPaymentHashParams, LspServiceStatus, LspTenantChannel,
    LspTenantParams, LspTenantRuntimeStatus, LspTenantStatus, RegisterLspTenantParams,
    RegisterLspTenantResult, RevokeLspTenantTokensResult,
};

/// RPC module for hosted LSP tenant and payment-delivery administration.
#[rpc(server)]
trait LspRpc {
    /// Returns a summary of the hosted LSP service.
    #[method(name = "lsp_get_status")]
    async fn lsp_get_status(&self) -> Result<LspServiceStatus, ErrorObjectOwned>;

    /// Registers a hosted tenant or refreshes its token without starting its Fiber runtime.
    /// The hosting provider calls this with an operator token and the client's proof.
    /// The RootSigner signs a v2 payload binding the LSP identity, a fresh client-generated
    /// request ID, and `signed_at` in Unix milliseconds. Proofs may be at most five minutes
    /// old or thirty seconds in the future. A request ID is consumed durably and cannot
    /// be reused, including after restart; use a fresh proof if a response is lost.
    #[method(name = "lsp_register_tenant")]
    async fn lsp_register_tenant(
        &self,
        params: RegisterLspTenantParams,
    ) -> Result<RegisterLspTenantResult, ErrorObjectOwned>;

    /// Starts a registered tenant execution context if it is currently cold.
    #[method(name = "lsp_ensure_tenant")]
    async fn lsp_ensure_tenant(
        &self,
        params: LspTenantParams,
    ) -> Result<LspTenantStatus, ErrorObjectOwned>;

    /// Stops a tenant execution context while retaining its persistent state and keys.
    #[method(name = "lsp_evict_tenant")]
    async fn lsp_evict_tenant(
        &self,
        params: LspTenantParams,
    ) -> Result<LspTenantStatus, ErrorObjectOwned>;

    /// Revokes all previously issued access tokens for a hosted tenant by advancing its token epoch.
    #[method(name = "lsp_revoke_tenant_tokens")]
    async fn lsp_revoke_tenant_tokens(
        &self,
        params: LspTenantParams,
    ) -> Result<RevokeLspTenantTokensResult, ErrorObjectOwned>;

    /// Lists all persistently registered hosted tenants.
    #[method(name = "lsp_list_tenants")]
    async fn lsp_list_tenants(&self) -> Result<ListLspTenantsResult, ErrorObjectOwned>;

    /// Retrieves durable delivery state for a hosted incoming payment.
    ///
    /// Returns the active incoming-TLC execution when present, otherwise the
    /// most recently updated final execution for the payment hash. When multiple
    /// tenants share a payment hash, pass `tenant_id` to scope the lookup to a
    /// specific hosted tenant.
    #[method(name = "lsp_get_payment_delivery")]
    async fn lsp_get_payment_delivery(
        &self,
        params: LspPaymentHashParams,
    ) -> Result<LspPaymentDelivery, ErrorObjectOwned>;
}

/// JSON-RPC adapter for an active hosted LSP service actor.
pub struct LspRpcServerImpl {
    actor: ActorRef<LspServiceMessage>,
    public_node_id: tokio::sync::OnceCell<crate::fiber_types::Pubkey>,
}

impl LspRpcServerImpl {
    /// Construct an LSP RPC server backed by `actor`.
    pub fn new(actor: ActorRef<LspServiceMessage>) -> Self {
        Self {
            actor,
            public_node_id: tokio::sync::OnceCell::new(),
        }
    }
}

#[async_trait::async_trait]
impl LspRpcServer for LspRpcServerImpl {
    async fn lsp_get_status(&self) -> Result<LspServiceStatus, ErrorObjectOwned> {
        call!(self.actor, LspServiceMessage::GetStatus)
            .rpc_err()
            .map(Into::into)
    }

    async fn lsp_register_tenant(
        &self,
        params: RegisterLspTenantParams,
    ) -> Result<RegisterLspTenantResult, ErrorObjectOwned> {
        let root_signer_pubkey =
            crate::fiber_types::Pubkey::from_slice(&params.root_signer_pubkey.0).rpc_err()?;
        let request_id: crate::fiber_types::Hash256 = params.request_id.into();
        let signature_bytes = hex::decode(params.signature.trim_start_matches("0x")).rpc_err()?;
        let signature =
            crate::fiber_types::TenantRegistrySignature::from_slice(&signature_bytes).rpc_err()?;
        let public_node_id = *self
            .public_node_id
            .get_or_try_init(|| async {
                call!(self.actor, LspServiceMessage::GetPublicNodeId).rpc_err()
            })
            .await?;
        let payload = crate::fiber_types::TenantRegistryPayload::new(
            public_node_id,
            root_signer_pubkey,
            request_id.into(),
            params.signed_at,
        );
        let registration = call!(self.actor, |reply| {
            LspServiceMessage::RegisterAuthenticatedTenant {
                payload,
                signature,
                reply,
            }
        })
        .rpc_err()?
        .rpc_err()?;
        Ok(RegisterLspTenantResult {
            tenant: registration.status.into(),
            access_token: registration.access_token,
            expires_at_ms: registration.expires_at_ms,
        })
    }

    async fn lsp_ensure_tenant(
        &self,
        params: LspTenantParams,
    ) -> Result<LspTenantStatus, ErrorObjectOwned> {
        let tenant_id = TenantId::new(params.tenant_id).rpc_err()?;
        call!(self.actor, LspServiceMessage::EnsureTenant, tenant_id)
            .rpc_err()?
            .rpc_err()
            .map(Into::into)
    }

    async fn lsp_evict_tenant(
        &self,
        params: LspTenantParams,
    ) -> Result<LspTenantStatus, ErrorObjectOwned> {
        let tenant_id = TenantId::new(params.tenant_id).rpc_err()?;
        call!(self.actor, LspServiceMessage::EvictTenant, tenant_id)
            .rpc_err()?
            .rpc_err()
            .map(Into::into)
    }

    async fn lsp_revoke_tenant_tokens(
        &self,
        params: LspTenantParams,
    ) -> Result<RevokeLspTenantTokensResult, ErrorObjectOwned> {
        let tenant_id = TenantId::new(params.tenant_id).rpc_err()?;
        let token_epoch = call!(
            self.actor,
            LspServiceMessage::RevokeTenantTokens,
            tenant_id.clone()
        )
        .rpc_err()?
        .rpc_err()?;
        Ok(RevokeLspTenantTokensResult {
            tenant_id: tenant_id.to_string(),
            token_epoch,
        })
    }

    async fn lsp_list_tenants(&self) -> Result<ListLspTenantsResult, ErrorObjectOwned> {
        call!(self.actor, LspServiceMessage::ListTenants)
            .rpc_err()?
            .rpc_err()
            .map(|tenants| ListLspTenantsResult {
                tenants: tenants.into_iter().map(Into::into).collect(),
            })
    }

    async fn lsp_get_payment_delivery(
        &self,
        params: LspPaymentHashParams,
    ) -> Result<LspPaymentDelivery, ErrorObjectOwned> {
        let payment_hash = params.payment_hash.into();
        let tenant_id = params.tenant_id.map(TenantId::new).transpose().rpc_err()?;
        call!(self.actor, |reply| LspServiceMessage::GetPaymentDelivery {
            payment_hash,
            tenant_id,
            reply,
        })
        .rpc_err()?
        .rpc_err()?
        .map(Into::into)
        .ok_or_else(|| rpc_error("hosted payment delivery not found"))
    }
}

impl From<InternalServiceStatus> for LspServiceStatus {
    fn from(status: InternalServiceStatus) -> Self {
        Self {
            public_node_id: status.public_node_id.into(),
            tenant_store_root: status.tenant_store_root.display().to_string(),
            registered_tenants: status.registered_tenants as u64,
            active_tenants: status.active_tenants as u64,
        }
    }
}

impl From<InternalTenantStatus> for LspTenantStatus {
    fn from(status: InternalTenantStatus) -> Self {
        let runtime_status = match status.runtime_status {
            InternalTenantRuntimeStatus::Cold => LspTenantRuntimeStatus::Cold,
            InternalTenantRuntimeStatus::Active => LspTenantRuntimeStatus::Active,
        };
        Self {
            tenant_id: status.record.tenant_id.to_string(),
            root_signer_pubkey: status.record.root_signer_pubkey.map(Into::into),
            invoice_pubkey: status.record.tenant_pubkey.into(),
            channels: status
                .channels
                .into_iter()
                .map(|channel| LspTenantChannel {
                    channel_id: channel.channel.channel_id.into(),
                    funding_udt_type_script: channel
                        .channel
                        .funding_udt_type_script
                        .map(Into::into),
                    online: channel.online,
                })
                .collect(),
            created_at: status.record.created_at,
            runtime_status,
        }
    }
}

impl From<InternalPaymentDelivery> for LspPaymentDelivery {
    fn from(delivery: InternalPaymentDelivery) -> Self {
        let upstream_tlc_key = delivery.key();
        let (status, failure_reason) = match delivery.status {
            InternalPaymentDeliveryStatus::Deferred => (LspPaymentDeliveryStatus::Deferred, None),
            InternalPaymentDeliveryStatus::Dispatching => {
                (LspPaymentDeliveryStatus::Dispatching, None)
            }
            InternalPaymentDeliveryStatus::InFlight => (LspPaymentDeliveryStatus::InFlight, None),
            InternalPaymentDeliveryStatus::SettlingUpstream { .. } => {
                (LspPaymentDeliveryStatus::SettlingUpstream, None)
            }
            InternalPaymentDeliveryStatus::Succeeded => (LspPaymentDeliveryStatus::Succeeded, None),
            InternalPaymentDeliveryStatus::Failed { reason } => {
                (LspPaymentDeliveryStatus::Failed, Some(reason))
            }
        };
        Self {
            payment_hash: delivery.payment_hash.into(),
            incoming_channel_id: upstream_tlc_key.incoming_channel_id.into(),
            incoming_tlc_id: upstream_tlc_key.incoming_tlc_id,
            tenant_id: delivery.tenant_id.to_string(),
            private_channel_id: delivery.private_channel_id.into(),
            buffer_deadline: delivery.buffer_deadline,
            status,
            attempt_count: delivery.attempt_count,
            last_error: delivery.last_error,
            failure_reason,
            created_at: delivery.created_at,
            updated_at: delivery.updated_at,
        }
    }
}
