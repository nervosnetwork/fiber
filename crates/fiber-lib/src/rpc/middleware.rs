use std::borrow::Cow;
use std::future::Future;
use std::sync::Arc;

use anyhow::{anyhow, bail, Error, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use biscuit_auth::{
    error::{RunLimit, Token as BiscuitError},
    Biscuit,
};
use hyper::header::{HeaderValue, AUTHORIZATION, SEC_WEBSOCKET_PROTOCOL};
use hyper::HeaderMap;
use jsonrpsee::core::middleware::{Batch, BatchEntry, BatchEntryErr, Notification};
use jsonrpsee::server::middleware::rpc::RpcServiceT;
use jsonrpsee::types::error::INVALID_PARAMS_CODE;
use jsonrpsee::types::{ErrorObject, ErrorObjectOwned, Request};
use jsonrpsee::MethodResponse;

use crate::rpc::biscuit::extract_token_metadata;
use crate::rpc::tenant::{enforce_tenant_method_allowlist, AuthenticatedTenant};

use fiber_json_types::RpcContext;
use fiber_types::NodeId;

use super::biscuit::{AuthRule, BiscuitAuth};

const BEARER_PREFIX: &str = "Bearer ";
pub(super) const BROWSER_WS_PROTOCOL: &str = "fiber-rpc";
const BROWSER_BEARER_PREFIX: &str = "base64url.bearer.authorization.fiber.";
const SERDE_JSON_RAW_VALUE_TOKEN: &str = "$serde_json::private::RawValue";

/// Normalize browser credentials on the dedicated WS listener into ordinary Bearer auth.
/// The credential protocol is removed before upgrading so it cannot be echoed back.
pub(super) fn prepare_browser_websocket(headers: &mut HeaderMap) -> Result<bool> {
    let mut supported = false;
    let mut token = None;
    for value in headers.get_all(SEC_WEBSOCKET_PROTOCOL) {
        for protocol in value.to_str()?.split(',').map(str::trim) {
            if protocol == BROWSER_WS_PROTOCOL {
                supported = true;
            } else if let Some(credential) = protocol.strip_prefix(BROWSER_BEARER_PREFIX) {
                if token.is_some() {
                    bail!("multiple WebSocket credentials");
                }
                if credential.is_empty() {
                    bail!("empty WebSocket credential");
                }
                // Check the subprotocol's encoding; ordinary RPC auth verifies the token.
                URL_SAFE_NO_PAD.decode(credential)?;
                token = Some(credential.to_owned());
            }
        }
    }
    if let Some(token) = token {
        if !supported || headers.contains_key(AUTHORIZATION) {
            bail!("missing WebSocket protocol or conflicting credentials");
        }
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("{BEARER_PREFIX}{token}"))?,
        );
    }
    if supported {
        headers.insert(
            SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static(BROWSER_WS_PROTOCOL),
        );
    }
    Ok(supported)
}

/// Server-derived credentials, also retained by handlers that must recheck access.
#[derive(Clone)]
pub(crate) struct RpcAuthorization {
    pub(crate) auth: Arc<BiscuitAuth>,
    pub(crate) token: Option<String>,
}

impl RpcAuthorization {
    /// Apply the ordinary method policy and tenant allowlist, or return None for local RPC.
    pub(crate) fn authorize(&self, method: &str) -> Result<Option<(Biscuit, &AuthRule)>> {
        let Some(token) = &self.token else {
            return Ok(None);
        };
        let (token, rule) = self.auth.check_permission(method, token)?;
        enforce_tenant_method_allowlist(method, &token)?;
        Ok(Some((token, rule)))
    }
}

#[derive(Clone)]
pub struct BiscuitAuthMiddleware<S> {
    pub headers: HeaderMap,
    pub inner: S,
    pub auth: Arc<BiscuitAuth>,
    pub enable_auth: bool,
}

pub(super) fn extract_bearer_token(headers: &HeaderMap) -> Result<String> {
    let auth_str = headers
        .get(AUTHORIZATION)
        .ok_or_else(|| anyhow!("no authorization header"))?
        .to_str()?;
    let token = auth_str
        .strip_prefix(BEARER_PREFIX)
        .ok_or_else(|| anyhow!("invalid authorization header"))?;
    Ok(token.to_string())
}

impl<S> BiscuitAuthMiddleware<S> {
    fn auth_token(&self) -> Result<String> {
        extract_bearer_token(&self.headers)
    }

    fn extract_params(&self, params: serde_json::Value) -> Option<serde_json::Value> {
        params.as_array()?.first().cloned()
    }

    fn inject_rpc_context(
        &self,
        req: &mut Request<'_>,
        ctx: RpcContext,
    ) -> std::result::Result<(), ErrorObjectOwned> {
        let body = req
            .params()
            .parse::<serde_json::Value>()
            .unwrap_or_default();

        let params = self.extract_params(body).unwrap_or_default();
        if contains_reserved_raw_value_key(&params) {
            return Err(invalid_params_error(
                &req.method,
                "invalid reserved serde_json RawValue key in params",
            ));
        }
        let raw = serde_json::value::to_raw_value(&[serde_json::json!(ctx), params])
            .map_err(|err| invalid_params_error(&req.method, err))?;
        req.params = Some(Cow::Owned(raw));
        tracing::trace!("Injected req params {:?}", &req.params);
        Ok(())
    }

    fn authorization(&self) -> Result<RpcAuthorization> {
        Ok(RpcAuthorization {
            auth: self.auth.clone(),
            token: self.enable_auth.then(|| self.auth_token()).transpose()?,
        })
    }

    /// Authorize the request
    fn auth_call(&self, req: &mut Request<'_>) -> std::result::Result<(), ErrorObjectOwned> {
        let authorization = self
            .authorization()
            .map_err(|err| auth_reject_error(&req.method, &err))?;
        if let Some((token, rule)) = authorization
            .authorize(&req.method)
            .map_err(|err| auth_reject_error(&req.method, &err))?
        {
            let meta = extract_token_metadata(&token)
                .map_err(|err| auth_reject_error(&req.method, &err))?;
            let tenant_scoped = meta.tenant_id.is_some();
            if let Some(tenant_id) = meta.tenant_id {
                req.extensions_mut().insert(AuthenticatedTenant(tenant_id));
            }
            if rule.require_rpc_context {
                let node_id = match (tenant_scoped, meta.node_id) {
                    (true, Some(node_id)) if node_id != NodeId::local() => Ok(node_id),
                    (true, Some(_)) => Err(anyhow!(
                        "tenant token cannot access the host watchtower namespace"
                    )),
                    (true, None) => Err(anyhow!("tenant token is missing a node fact")),
                    (false, Some(node_id)) => Ok(node_id),
                    (false, None) => Ok(NodeId::local()),
                }
                .map_err(|err| auth_reject_error(&req.method, &err))?;
                let ctx = RpcContext {
                    node_id: node_id.to_string(),
                    tenant_scoped,
                };
                self.inject_rpc_context(req, ctx)?;
            }
        } else {
            // local rpc, auth token is none
            match self.auth.get_rule(&req.method) {
                Ok(rule) => {
                    if rule.require_rpc_context {
                        let node_id = NodeId::local();

                        // Inject RpcContext as first param (node_id as String)
                        let ctx = RpcContext {
                            node_id: node_id.to_string(),
                            tenant_scoped: false,
                        };
                        self.inject_rpc_context(req, ctx)?;
                    }
                }
                Err(err) => {
                    tracing::debug!("Failed get_rule #{err:?}");
                    // no auth rule, but allow local rpc to proceed.
                }
            }
        }
        req.extensions_mut().insert(authorization);
        Ok(())
    }

    /// Authorize the notification
    fn auth_notify(&self, notify: &mut Notification<'_>) -> Result<()> {
        let authorization = self.authorization()?;
        if let Some((token, rule)) = authorization.authorize(notify.method_name())? {
            if rule.require_rpc_context {
                bail!("JSON-RPC notifications are not supported for context-scoped RPC methods");
            }
            if let Some(tenant_id) = extract_token_metadata(&token)?.tenant_id {
                notify
                    .extensions_mut()
                    .insert(AuthenticatedTenant(tenant_id));
            }
        } else if let Ok(rule) = self.auth.get_rule(notify.method_name()) {
            if rule.require_rpc_context {
                bail!("JSON-RPC notifications are not supported for context-scoped RPC methods");
            }
        }
        notify.extensions_mut().insert(authorization);
        Ok(())
    }
}

impl<S> RpcServiceT for BiscuitAuthMiddleware<S>
where
    S: RpcServiceT<
            MethodResponse = MethodResponse,
            BatchResponse = MethodResponse,
            NotificationResponse = MethodResponse,
        > + Send
        + Sync
        + Clone
        + 'static,
{
    type MethodResponse = S::MethodResponse;
    type BatchResponse = S::BatchResponse;
    type NotificationResponse = S::NotificationResponse;

    fn call<'a>(
        &self,
        mut req: Request<'a>,
    ) -> impl Future<Output = Self::MethodResponse> + Send + 'a {
        let this = self.clone();
        let auth_error = this.auth_call(&mut req).err();

        async move {
            if let Some(err) = auth_error {
                return MethodResponse::error(req.id, err);
            }
            this.inner.call(req).await
        }
    }

    fn batch<'a>(&self, batch: Batch<'a>) -> impl Future<Output = Self::BatchResponse> + Send + 'a {
        let batch_was_non_empty = !batch.is_empty();
        let entries: Vec<_> = batch
            .into_iter()
            .filter_map(|entry| match entry {
                Ok(BatchEntry::Call(mut req)) => match self.auth_call(&mut req) {
                    Ok(()) => Some(Ok(BatchEntry::Call(req))),
                    Err(rpc_error) => Some(Err(BatchEntryErr::new(req.id, rpc_error))),
                },
                Ok(BatchEntry::Notification(mut notif)) => {
                    // ignore permissionless or unsupported notification
                    match self.auth_notify(&mut notif) {
                        Ok(()) => Some(Ok(BatchEntry::Notification(notif))),
                        Err(err) => {
                            log_auth_rejection(notif.method_name(), &err);
                            None
                        }
                    }
                }
                Err(err) => Some(Err(err)),
            })
            .collect();

        let this = self.clone();
        async move {
            // If a non-empty batch contained only rejected notifications, return a silent
            // notification response rather than forwarding an empty batch (`Invalid request`).
            if batch_was_non_empty && entries.is_empty() {
                return MethodResponse::notification();
            }
            this.inner.batch(Batch::from(entries)).await
        }
    }

    fn notification<'a>(
        &self,
        mut n: Notification<'a>,
    ) -> impl Future<Output = Self::NotificationResponse> + Send + 'a {
        let this = self.clone();
        let rejected = match this.auth_notify(&mut n) {
            Ok(()) => false,
            Err(err) => {
                log_auth_rejection(n.method_name(), &err);
                true
            }
        };

        async move {
            if rejected {
                return MethodResponse::notification();
            }
            this.inner.notification(n).await
        }
    }
}

fn auth_reject_message(error: &Error) -> &'static str {
    match error.downcast_ref::<BiscuitError>() {
        Some(BiscuitError::RunLimit(RunLimit::Timeout)) => {
            "Unauthorized: Biscuit authorization timed out"
        }
        Some(BiscuitError::RunLimit(RunLimit::TooManyFacts)) => {
            "Unauthorized: Biscuit authorization generated too many facts"
        }
        Some(BiscuitError::RunLimit(RunLimit::TooManyIterations)) => {
            "Unauthorized: Biscuit authorization exceeded the iteration limit"
        }
        Some(BiscuitError::RunLimit(RunLimit::UnexpectedQueryResult(_, _))) => {
            "Unauthorized: Biscuit authorization returned unexpected query results"
        }
        _ => "Unauthorized",
    }
}

fn log_auth_rejection(method: &str, error: &Error) {
    match error.downcast_ref::<BiscuitError>() {
        Some(BiscuitError::RunLimit(limit)) => {
            tracing::warn!(
                rpc_method = method,
                run_limit = ?limit,
                "Biscuit authorization failed"
            );
        }
        _ => {
            tracing::debug!(
                rpc_method = method,
                error = %error,
                "Biscuit authorization failed"
            );
        }
    }
}

fn contains_reserved_raw_value_key(value: &serde_json::Value) -> bool {
    let mut stack = vec![value];
    while let Some(current) = stack.pop() {
        match current {
            serde_json::Value::Object(map) => {
                if map.contains_key(SERDE_JSON_RAW_VALUE_TOKEN) {
                    return true;
                }
                stack.extend(map.values());
            }
            serde_json::Value::Array(items) => {
                stack.extend(items.iter());
            }
            _ => {}
        }
    }
    false
}

fn invalid_params_error(method: &str, error: impl std::fmt::Display) -> ErrorObjectOwned {
    tracing::debug!(
        rpc_method = method,
        error = %error,
        "Rejected RPC request with invalid parameters during RpcContext injection"
    );
    ErrorObject::owned(INVALID_PARAMS_CODE, "Invalid params", None::<()>)
}

fn auth_reject_error(method: &str, error: &Error) -> ErrorObjectOwned {
    log_auth_rejection(method, error);
    ErrorObject::owned(-32999, auth_reject_message(error), None::<()>)
}

#[cfg(test)]
mod tests;
