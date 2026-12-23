//! Scoped JSON-RPC subscriptions over a dedicated WebSocket listener.

mod service;
mod transport;

#[cfg(feature = "lsp")]
use anyhow::bail;
use anyhow::{anyhow, Result};
use fiber_json_types::{SubscriptionOptions, SubscriptionTopic};
use fiber_types::NodeId;
use jsonrpsee::{
    core::SubscriptionResult, proc_macros::rpc, types::ErrorObjectOwned, Extensions,
    PendingSubscriptionSink,
};

#[cfg(feature = "lsp")]
use crate::lsp::LspServiceMessage;
use crate::rpc::{
    middleware::RpcAuthorization, server::RpcServerStore, tenant::scoped_rpc_node_id,
};

use service::{EventStream, Source, SubscriptionService};

/// RPC module for WebSocket signing subscriptions.
///
/// Subscribe to signing status over WebSocket on the dedicated `rpc.ws_listening_addr` listener.
/// Ordinary RPC calls can use the same connection. The original `rpc.listening_addr`
/// listener retains its existing RPCs and CCH subscriptions, but does not expose
/// these general signing subscriptions. Omit `ws_listening_addr` to disable them.
///
/// Authenticate the WebSocket upgrade with the ordinary
/// `Authorization: Bearer <Biscuit>` header. Tokens in URL parameters are not supported.
/// A connection keeps one credential; reconnect to use a refreshed token.
/// When RPC authentication is enabled, both `subscribe` and `unsubscribe` require
/// `write("subscriptions")`, using the ordinary RPC authorization rules. Subscribing
/// also requires the selected topic's read permission. Tokens issued by hosted
/// tenant registration include the subscription capability; existing tokens without
/// it must be reissued.
///
/// Tenant and node identities come from verified token authority facts, rather than
/// subscription parameters. Tenant subscribers receive only their authorized tenant
/// data. Non-tenant subscribers follow host query permissions and cannot access all
/// tenant stores. Without RPC authentication, subscriptions use the local host scope.
///
/// #### Browser authentication
///
/// Browsers cannot set an `Authorization` header with the native WebSocket API.
/// On the dedicated listener, offer the `fiber-rpc` subprotocol and a second
/// subprotocol named `base64url.bearer.authorization.fiber.<token>`.
/// Tenant registration issues unpadded base64url Biscuit tokens, which can be used
/// directly without encoding or padding conversion. For older tokens with trailing
/// `=` padding, remove it before using the token as a browser subprotocol.
/// Bearer headers continue to accept both padded and unpadded tokens.
/// This uses the same Biscuit permissions as the Bearer header. The server selects
/// only `fiber-rpc` in its response and never echoes the credential protocol.
/// Do not combine this credential with an `Authorization` header. Multiple tokens,
/// malformed encodings, or a missing `fiber-rpc` protocol reject the handshake.
///
/// For example, with `rpc.ws_listening_addr` set to `127.0.0.1:8229` and both signing
/// topics enabled and authorized:
///
/// ```javascript
/// // token is the Biscuit token string returned by tenant registration.
/// const socket = new WebSocket("ws://127.0.0.1:8229", [
///   "fiber-rpc",
///   `base64url.bearer.authorization.fiber.${token}`,
/// ]);
/// socket.onopen = () => {
///   const topics = ["channel_signing", "watchtower_signing"];
///   topics.forEach((topic, index) => socket.send(JSON.stringify({
///     jsonrpc: "2.0", id: index + 1, method: "subscribe", params: [topic],
///   })));
/// };
/// socket.onmessage = ({ data }) => console.log(JSON.parse(data));
/// ```
///
/// Use `wss://` when connecting over TLS. Reconnect with a refreshed token when
/// needed; credentials cannot be replaced on an existing connection.
///
/// #### Unsubscribe
///
/// Cancel a subscription created on the same WebSocket connection.
/// Requires a valid token granting `write("subscriptions")` when RPC authentication
/// is enabled. An expired token cannot cancel a subscription; disconnecting still
/// releases the connection's subscriptions.
///
/// ##### Params
///
/// * `subscription_id` - The opaque string or number returned by `subscribe`.
///
/// ##### Returns
///
/// A boolean: `true` if the subscription was cancelled, `false` if the ID does not
/// identify an active subscription on this connection. Another connection cannot
/// cancel it. Multiple subscribers for the same tenant are independent.
///
/// ##### Examples
///
/// ```json
/// {"jsonrpc":"2.0","id":3,"method":"unsubscribe","params":["0xabc"]}
/// ```
///
/// ```json
/// {"jsonrpc":"2.0","id":3,"result":true}
/// ```
///
#[rpc(server)]
pub(crate) trait SubscriptionRpc {
    /// Subscribe to a topic and return an ID for subsequent notifications and cancellation.
    ///
    /// ##### Request
    ///
    /// * `topic` - String, one of the topics below. In addition to `write("subscriptions")`,
    ///   each topic requires the same complete read policy as its corresponding query
    ///   RPC, including alternative capabilities. Missing permissions reject the
    ///   subscription before it is established.
    /// * `options` - Optional object with a single field, `channel_ids`, an optional array
    ///   of [Hash256](#type-hash256). Omission selects all authorized channels; an empty
    ///   array selects none. At most 256 IDs are allowed. Unknown fields are rejected.
    ///
    /// | Topic | Read permission | Scope |
    /// | --- | --- | --- |
    /// | `channel_signing` | [get_channel_signing_status](#channel-get_channel_signing_status) | Host or authenticated tenant channels |
    /// | `watchtower_signing` | [get_watchtower_signing_status](#watchtower-get_watchtower_signing_status) | Watchtower channels for the authorized `node(...)` |
    ///
    /// A topic is available only when its corresponding RPC module is enabled.
    /// `watchtower_signing` also requires the watchtower build feature. A tenant token's
    /// watchtower node identity must match that tenant's registered watchtower identity.
    ///
    /// ##### Response
    ///
    /// An opaque subscription ID (string or number). Preserve its value and JSON type
    /// when passing it to `unsubscribe` or matching notifications.
    ///
    /// ##### Examples
    ///
    /// Subscribe to all accessible channel signing requests:
    ///
    /// ```json
    /// {"jsonrpc":"2.0","id":1,"method":"subscribe","params":["channel_signing"]}
    /// ```
    ///
    /// ```json
    /// {"jsonrpc":"2.0","id":1,"result":"0xabc"}
    /// ```
    ///
    /// Subscribe to one channel (replace the example ID with an accessible channel ID):
    ///
    /// ```json
    /// {"jsonrpc":"2.0","id":2,"method":"subscribe","params":["channel_signing",{"channel_ids":["0x0000000000000000000000000000000000000000000000000000000000000001"]}]}
    /// ```
    ///
    /// ##### Notifications
    ///
    /// Notifications use method `subscribe`. `params.subscription` identifies the
    /// subscription, and `params.result` contains a typed update:
    ///
    /// ```json
    /// {
    ///   "jsonrpc": "2.0",
    ///   "method": "subscribe",
    ///   "params": {
    ///     "subscription": "0xabc",
    ///     "result": {
    ///       "type": "channel_signing",
    ///       "data": {
    ///         "channel_id": "0x0000000000000000000000000000000000000000000000000000000000000001",
    ///         "status": {"type": "NoSignatureRequired"}
    ///       }
    ///     }
    ///   }
    /// }
    /// ```
    ///
    /// * `channel_signing`: `data` is the result of `get_channel_signing_status`, with
    ///   `channel_id` and `status` ([ChannelSigningStatus](#type-channelsigningstatus)).
    /// * `watchtower_signing`: `data` is the result of `get_watchtower_signing_status`,
    ///   with `channel_id` and `status` ([WatchtowerSigningStatus](#type-watchtowersigningstatus)).
    /// * `removed`: a previously visible channel was removed. `data` contains its
    ///   `channel_id`, for example:
    ///
    /// ```json
    /// {"type":"removed","data":{"channel_id":"0x0000000000000000000000000000000000000000000000000000000000000001"}}
    /// ```
    ///
    /// ##### Pending requests and reconnection
    ///
    /// Signing subscriptions always send currently pending requests when established,
    /// then send status changes, including transitions to no pending request. Initial
    /// requests use the same pending status and notification format as live requests
    /// (`SignatureRequired` for `channel_signing` and `ExternalFundingRequired` for
    /// `watchtower_signing`). There is no separate completion marker or option to enable
    /// this replay.
    /// The initial read is ordered with writes in the selected topic and authorized
    /// scope, so live updates follow it without a gap. Database reads happen only
    /// during subscription setup; live filtering and deduplication use memory.
    ///
    /// Unchanged states are deduplicated per subscription. This API reports current
    /// state, with no historical cursor or
    /// exactly-once guarantee. Subscriptions end on disconnect, cancellation,
    /// delivery failure, or server shutdown. Reconnect and subscribe again to
    /// receive pending requests. Deduplicate signing work by request ID and submit
    /// signatures through the existing signature-submission RPCs.
    ///
    /// ##### Limits and errors
    ///
    /// Each listener allows 16,384 active general subscriptions, with at most 32 per
    /// WebSocket connection. The connection output buffer holds 64 messages. A queue
    /// that remains full for five seconds terminates the affected subscription;
    /// reconnect and subscribe again to recover pending requests. Subscribers in the
    /// same topic and authorized scope also share a bounded buffer of 1,024 state
    /// events. Falling behind that buffer terminates the subscription and requires
    /// reconnection; it does not trigger a database reload.
    ///
    /// Subscription and topic permissions are checked when establishing the subscription.
    /// The resulting tenant/node scope is fixed for its lifetime. Updates do not
    /// revalidate the token; token expiry does not terminate an established subscription.
    /// New `subscribe` and `unsubscribe` requests still require valid credentials.
    ///
    /// Invalid topics or options, disabled topics, excessive filters, and exhausted
    /// subscription capacity reject the request. A missing channel and a channel
    /// outside the authorized scope both return `channel not found`.
    ///
    /// The wire response is the subscription ID shown above. `SubscriptionResult`
    /// in the generated type summary is the server handler's completion type.
    #[subscription(name = "subscribe", unsubscribe = "unsubscribe", item = fiber_json_types::SubscriptionEvent, with_extensions)]
    async fn subscribe(
        &self,
        topic: SubscriptionTopic,
        options: Option<SubscriptionOptions>,
    ) -> SubscriptionResult;
}

#[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
#[derive(Clone)]
pub struct SubscriptionRpcServerImpl<S> {
    events: crate::signing::SigningEvents,
    store: S,
    // Only the tenant-scoped branch reads it; empty when the `lsp` feature is off.
    #[cfg_attr(not(feature = "lsp"), allow(dead_code))]
    lsp: crate::rpc::tenant::LspActorHandle,
    service: SubscriptionService,
}

#[cfg(not(all(feature = "simulation", not(target_arch = "wasm32"))))]
#[derive(Clone)]
pub(crate) struct SubscriptionRpcServerImpl<S> {
    events: crate::signing::SigningEvents,
    store: S,
    // Only the tenant-scoped branch reads it; empty when the `lsp` feature is off.
    #[cfg_attr(not(feature = "lsp"), allow(dead_code))]
    lsp: crate::rpc::tenant::LspActorHandle,
    service: SubscriptionService,
}

impl<S: RpcServerStore + Clone + Send + Sync + 'static> SubscriptionRpcServerImpl<S> {
    pub(crate) fn new(
        events: crate::signing::SigningEvents,
        store: S,
        // Only the tenant-scoped branch reads it; empty when the `lsp` feature is off.
        #[cfg_attr(not(feature = "lsp"), allow(dead_code))] lsp: crate::rpc::tenant::LspActorHandle,
        channels_enabled: bool,
        watchtower_enabled: bool,
    ) -> Self {
        Self {
            events,
            store,
            lsp,
            service: SubscriptionService::new(channels_enabled, watchtower_enabled),
        }
    }

    /// Build a `jsonrpsee::RpcModule` exposing production signing subscriptions for simulation.
    #[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
    pub fn into_simulation_rpc_module(
        events: crate::signing::SigningEvents,
        store: S,
        lsp: crate::rpc::tenant::LspActorHandle,
        channels_enabled: bool,
        watchtower_enabled: bool,
    ) -> jsonrpsee::RpcModule<Self> {
        Self::new(events, store, lsp, channels_enabled, watchtower_enabled).into_rpc()
    }

    async fn stream(
        &self,
        extensions: &Extensions,
        topic: SubscriptionTopic,
        options: SubscriptionOptions,
    ) -> Result<(EventStream, Option<transport::RevocationWatch>)> {
        // The middleware has already checked write("subscriptions"). Only the
        // selected topic's read policy and scope are resolved here, once.
        let method = match topic {
            SubscriptionTopic::ChannelSigning => "get_channel_signing_status",
            SubscriptionTopic::WatchtowerSigning => "get_watchtower_signing_status",
        };
        let (tenant, node, revocation) = {
            let authorization = extensions
                .get::<RpcAuthorization>()
                .ok_or_else(|| anyhow!("RPC authorization missing"))?;
            match authorization
                .authorize(method)
                .map_err(|_| anyhow!("Unauthorized"))?
            {
                Some((biscuit, _)) => {
                    let meta = crate::rpc::biscuit::extract_token_metadata(&biscuit)?;
                    let node = if topic == SubscriptionTopic::WatchtowerSigning {
                        scoped_rpc_node_id(&biscuit)?
                    } else {
                        NodeId::local()
                    };
                    let revocation = meta.tenant_id.as_ref().and_then(|tenant_id| {
                        authorization.auth.tenant_token_epochs().map(|epochs| {
                            transport::RevocationWatch::new(
                                tenant_id.clone(),
                                meta.token_epoch.map(|e| e.0).unwrap_or(0),
                                epochs.clone(),
                            )
                        })
                    });
                    (meta.tenant_id, node, revocation)
                }
                None => (None, NodeId::local(), None),
            }
        };
        #[cfg(not(feature = "lsp"))]
        let _ = tenant;
        #[cfg(feature = "lsp")]
        if let Some(tenant) = tenant {
            let actor = self
                .lsp
                .as_ref()
                .ok_or_else(|| anyhow!("hosted LSP service is not enabled"))?;
            let context = ractor::call_t!(
                actor,
                LspServiceMessage::GetTenantSubscriptionContext,
                5_000,
                tenant.clone()
            )
            .map_err(|_| anyhow!("hosted LSP service unavailable"))?
            .map_err(anyhow::Error::msg)?;
            if topic == SubscriptionTopic::WatchtowerSigning && node != context.node_id {
                bail!("watchtower identity does not match tenant");
            }
            let stream = self
                .service
                .clone()
                .subscribe_async(
                    Source {
                        events: self.events.clone(),
                        tenant: Some(tenant.to_string()),
                        channels: context.store,
                        #[cfg(feature = "watchtower")]
                        watchtower: context.watchtower_store,
                        node,
                    },
                    topic,
                    options,
                )
                .await?;
            return Ok((stream, revocation));
        }
        let stream = self
            .service
            .clone()
            .subscribe_async(
                Source {
                    events: self.events.clone(),
                    tenant: None,
                    channels: self.store.clone(),
                    #[cfg(feature = "watchtower")]
                    watchtower: self.store.clone(),
                    node,
                },
                topic,
                options,
            )
            .await?;
        Ok((stream, revocation))
    }
}

#[async_trait::async_trait]
impl<S: RpcServerStore + Clone + Send + Sync + 'static> SubscriptionRpcServer
    for SubscriptionRpcServerImpl<S>
{
    async fn subscribe(
        &self,
        pending: PendingSubscriptionSink,
        extensions: &Extensions,
        topic: SubscriptionTopic,
        options: Option<SubscriptionOptions>,
    ) -> SubscriptionResult {
        let stream = self
            .stream(extensions, topic, options.unwrap_or_default())
            .await;
        let (stream, revocation) = match stream {
            Ok(pair) => pair,
            Err(error) => {
                pending
                    .reject(ErrorObjectOwned::owned(
                        -32001,
                        error.to_string(),
                        None::<()>,
                    ))
                    .await;
                return Ok(());
            }
        };
        // Credentials and RPC extensions are not retained by the event stream.
        let sink = pending.accept().await?;
        transport::forward(sink, stream, revocation)
            .await
            .map_err(|error| error.to_string().into())
    }
}

#[cfg(test)]
mod tests;
