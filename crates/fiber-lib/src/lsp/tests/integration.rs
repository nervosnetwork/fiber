use std::{
    collections::HashMap,
    str::FromStr,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use async_trait::async_trait;
use biscuit_auth::{macros::biscuit, KeyPair};
use ckb_types::{
    packed::{Bytes, Script, Transaction},
    prelude::AsTransactionBuilder,
};
use hyper::{
    header::{HeaderValue, AUTHORIZATION},
    HeaderMap,
};
use jsonrpsee::{
    core::client::ClientT,
    http_client::{HttpClient, HttpClientBuilder},
    rpc_params,
    server::ServerHandle,
};
use ractor::{Actor, ActorRef};
use secp256k1::SECP256K1;
use tempfile::{tempdir, TempDir};

use super::{lsp_config, NoopNetworkActor};
#[cfg(feature = "watchtower")]
use crate::watchtower::WatchtowerStore;
use crate::{
    ckb::{client::CkbRpcClient, config::CkbConfig},
    fiber::{
        graph::NetworkGraph,
        network::{
            AcceptChannelCommand, FiberActorCommand, FiberActorMessage, FiberActorRef,
            NetworkActorMessage, PublicNetworkCommand,
        },
        payment::SendPaymentCommand,
    },
    fiber_types::{HashAlgorithm, PaymentStatus, Privkey, RemoveTlcReason, TLCId, TlcErrorCode},
    gen_rand_sha256_hash,
    invoice::{CkbInvoiceStatus, Currency, InvoiceBuilder},
    lsp::{
        tenant_watchtower_node_id, BiscuitTokenIssuer, FiberTenantRuntimeFactory,
        HostedTenantRecord, HostedTenantRpcContext, HostedTenantRuntime, LspInvoiceStore,
        LspPaymentDeliveryStore, LspService, LspServiceArgs, LspServiceMessage, TenantId,
        TenantRuntimeFactory,
    },
    rpc::{
        channel::{
            to_rpc_channel_open_signer_material, GetChannelSigningStatusParams,
            GetChannelSigningStatusResult, OpenChannelWithExternalFundingParams,
            OpenChannelWithExternalFundingResult, SubmitChannelSignatureParams,
            SubmitChannelSignatureResult, SubmitSignedFundingTxParams, SubmitSignedFundingTxResult,
        },
        lsp::{
            ListLspTenantsResult, LspPaymentDelivery, LspPaymentDeliveryStatus,
            LspPaymentHashParams, LspServiceStatus, LspTenantParams, LspTenantRuntimeStatus,
            RegisterLspTenantParams, RegisterLspTenantResult,
        },
        payment::{GetPaymentCommandResult, SendPaymentCommandParams},
        server::start_rpc,
    },
    store::NodeNamespace,
    tests::{
        create_n_nodes_network_with_visibility, establish_channel_between_nodes, gen_rpc_config,
        get_test_root_actor, init_tracing, wait_until_async_timeout,
        wait_until_node_supports_trampoline_routing, ChannelParameters, NetworkNode,
        NetworkNodeConfig, HUGE_CKB_AMOUNT, MIN_RESERVED_CKB,
    },
    NetworkServiceEvent,
};
use fiber_lsp_sdk::{ChannelKeyId, ChannelSigner, MemoryStore, RootKey, RootSigner};

const TENANT_ID: &str = "u1";
const BUFFER_DURATION_MS: u64 = 120_000;

pub(super) fn authenticated_client(rpc_addr: std::net::SocketAddr, token: &str) -> HttpClient {
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {token}")).expect("valid authorization header"),
    );
    HttpClientBuilder::default()
        .set_headers(headers)
        .build(format!("http://{rpc_addr}"))
        .expect("build authenticated LSP RPC client")
}

async fn register_root_signer_tenant(
    client: &HttpClient,
    lsp_node_id: crate::fiber_types::Pubkey,
    root_signer_key: &crate::fiber_types::Privkey,
) -> Result<RegisterLspTenantResult, jsonrpsee::core::ClientError> {
    let root_signer_pubkey = root_signer_key.pubkey();
    let request_id = crate::gen_rand_sha256_hash();
    let signed_at = crate::now_timestamp_as_millis_u64();
    let payload = crate::fiber_types::TenantRegistryPayload::new(
        lsp_node_id,
        root_signer_pubkey,
        request_id.into(),
        signed_at,
    );
    let signature = SECP256K1.sign_ecdsa(
        &secp256k1::Message::from_digest(payload.digest()),
        &root_signer_key.0,
    );
    client
        .request(
            "lsp_register_tenant",
            rpc_params![RegisterLspTenantParams {
                root_signer_pubkey: root_signer_pubkey.into(),
                request_id: request_id.into(),
                signed_at,
                signature: hex::encode(signature.serialize_compact()),
            }],
        )
        .await
}

async fn register_authenticated_network_tenant(
    actor: &ActorRef<LspServiceMessage>,
    lsp_node_id: crate::fiber_types::Pubkey,
    root_signer_key: &Privkey,
) -> (TenantId, String) {
    let root_signer_pubkey = root_signer_key.pubkey();
    let payload = crate::fiber_types::TenantRegistryPayload::new(
        lsp_node_id,
        root_signer_pubkey,
        crate::gen_rand_sha256_hash().into(),
        crate::now_timestamp_as_millis_u64(),
    );
    let signature = crate::fiber_types::TenantRegistrySignature(
        SECP256K1
            .sign_ecdsa(
                &secp256k1::Message::from_digest(payload.digest()),
                &root_signer_key.0,
            )
            .serialize_compact(),
    );
    let registration = ractor::call!(actor, |reply| {
        LspServiceMessage::RegisterAuthenticatedTenant {
            payload,
            signature,
            reply,
        }
    })
    .expect("register tenant actor reply")
    .expect("register authenticated tenant");
    (
        registration.status.record.tenant_id,
        registration.access_token,
    )
}

fn test_root_signer_for_name(name: &str) -> Privkey {
    let mut secret = [0u8; 32];
    secret[0] = match name {
        "u1" => 21,
        "u2" => 22,
        _ => 23,
    };
    secret[1] = name.len() as u8;
    Privkey::from(&secret)
}

struct ExistingRuntime {
    record: HostedTenantRecord,
    network_actor: ActorRef<NetworkActorMessage>,
    rpc_context: Option<HostedTenantRpcContext>,
}

struct ExistingRuntimeFactory {
    runtimes: HashMap<TenantId, ExistingRuntime>,
    starts: Arc<AtomicUsize>,
}

impl ExistingRuntimeFactory {
    fn single(
        record: HostedTenantRecord,
        network_actor: ActorRef<NetworkActorMessage>,
        rpc_context: Option<HostedTenantRpcContext>,
        starts: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            runtimes: HashMap::from([(
                record.tenant_id.clone(),
                ExistingRuntime {
                    record,
                    network_actor,
                    rpc_context,
                },
            )]),
            starts,
        }
    }
}

#[async_trait]
impl TenantRuntimeFactory for ExistingRuntimeFactory {
    fn provision(&self, tenant_id: &TenantId) -> Result<HostedTenantRecord, String> {
        self.runtimes
            .get(tenant_id)
            .map(|runtime| runtime.record.clone())
            .ok_or_else(|| format!("unknown integration-test tenant {tenant_id}"))
    }

    async fn start(&self, record: &HostedTenantRecord) -> Result<HostedTenantRuntime, String> {
        let existing = self
            .runtimes
            .get(&record.tenant_id)
            .ok_or_else(|| format!("unknown integration-test tenant {}", record.tenant_id))?;
        if record.tenant_pubkey != existing.record.tenant_pubkey {
            return Err("tenant record changed after registration".to_string());
        }
        self.starts.fetch_add(1, Ordering::Relaxed);
        let runtime = HostedTenantRuntime::network_backed(
            record.tenant_pubkey,
            existing.network_actor.clone(),
        );
        Ok(match &existing.rpc_context {
            Some(rpc_context) => runtime.with_rpc_context(rpc_context.clone()),
            None => runtime,
        })
    }
}

async fn register_in_process_endpoint(
    local: &NetworkNode,
    remote_pubkey: crate::fiber_types::Pubkey,
    endpoint: FiberActorRef,
) {
    ractor::call_t!(
        local.network_actor,
        |reply| NetworkActorMessage::new_command(FiberActorCommand::RegisterInProcessPeer {
            pubkey: remote_pubkey,
            actor: endpoint,
            features: crate::fiber::config::FiberConfig::default().gen_node_features(),
            reply,
        },),
        5_000
    )
    .expect("register in-process peer reply")
    .expect("register in-process peer");
}

async fn activate_in_process_peer(local: &NetworkNode, remote: &NetworkNode) {
    ractor::call_t!(
        local.network_actor,
        |reply| NetworkActorMessage::new_command(FiberActorCommand::ActivateInProcessPeer(
            remote.pubkey,
            reply,
        )),
        5_000
    )
    .expect("activate in-process peer reply")
    .expect("activate in-process peer");
}

async fn connect_in_process(left: &NetworkNode, right: &NetworkNode) {
    register_in_process_endpoint(
        left,
        right.pubkey,
        FiberActorRef::from_network(&right.network_actor),
    )
    .await;
    register_in_process_endpoint(
        right,
        left.pubkey,
        FiberActorRef::from_network(&left.network_actor),
    )
    .await;
    activate_in_process_peer(left, right).await;
    activate_in_process_peer(right, left).await;
}

fn disconnect_in_process(left: &NetworkNode, right: &NetworkNode) {
    left.network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::UnregisterInProcessPeer(right.pubkey),
        ))
        .expect("unregister right in-process peer");
    right
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::UnregisterInProcessPeer(left.pubkey),
        ))
        .expect("unregister left in-process peer");
}

async fn wait_for_tenant_channel(client: &HttpClient, tenant_id: &TenantId, expected_online: bool) {
    wait_until_async_timeout(|| async {
        let result: ListLspTenantsResult = client
            .request("lsp_list_tenants", rpc_params![])
            .await
            .expect("list hosted tenants");
        result.tenants.iter().any(|tenant| {
            tenant.tenant_id == tenant_id.as_str()
                && tenant.channels.iter().any(|channel| channel.online) == expected_online
        })
    })
    .await;
}

async fn wait_for_delivery_status(
    client: &HttpClient,
    payment_hash: crate::fiber_types::Hash256,
    expected: LspPaymentDeliveryStatus,
) -> LspPaymentDelivery {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let result: Result<LspPaymentDelivery, _> = client
                .request(
                    "lsp_get_payment_delivery",
                    rpc_params![LspPaymentHashParams {
                        payment_hash: payment_hash.into(),
                        tenant_id: None,
                    }],
                )
                .await;
            if let Ok(delivery) = result {
                if std::mem::discriminant(&delivery.status) == std::mem::discriminant(&expected) {
                    return delivery;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("delivery reached expected status")
}

pub(super) struct HostedTenantTestNode {
    pub(super) name: String,
    pub(super) tenant_id: TenantId,
    pub(super) lsp_node_index: usize,
    pub(super) node: NetworkNode,
    pub(super) private_channel_id: crate::fiber_types::Hash256,
    pub(super) client: HttpClient,
}

pub(super) struct LspTestService {
    pub(super) node_index: usize,
    pub(super) client: HttpClient,
    pub(super) rpc_handle: ServerHandle,
    pub(super) actor: ActorRef<LspServiceMessage>,
    pub(super) rpc_addr: std::net::SocketAddr,
    pub(super) biscuit_private_key: String,
}

pub(super) struct LspTestNetwork {
    pub(super) nodes: Vec<NetworkNode>,
    pub(super) channel_ids: Vec<crate::fiber_types::Hash256>,
    pub(super) tenants: Vec<HostedTenantTestNode>,
    pub(super) lsp_services: Vec<LspTestService>,
    pub(super) _root: TempDir,
}

impl LspTestNetwork {
    pub(super) fn lsp(&self, node_index: usize) -> &LspTestService {
        self.lsp_services
            .iter()
            .find(|lsp| lsp.node_index == node_index)
            .unwrap_or_else(|| panic!("network node {node_index} is not an LSP"))
    }

    pub(super) fn tenant(&self, lsp_node_index: usize, name: &str) -> &HostedTenantTestNode {
        self.tenants
            .iter()
            .find(|tenant| tenant.lsp_node_index == lsp_node_index && tenant.name == name)
            .unwrap_or_else(|| panic!("unknown hosted tenant {name} on LSP node {lsp_node_index}"))
    }

    pub(super) fn tenant_lsp(&self, lsp_node_index: usize, tenant_id: &str) -> &LspTestService {
        self.lsp(self.tenant(lsp_node_index, tenant_id).lsp_node_index)
    }

    async fn send_payment(
        &self,
        lsp_node_index: usize,
        tenant_id: &str,
        command: SendPaymentCommand,
    ) -> Result<GetPaymentCommandResult, jsonrpsee::core::ClientError> {
        let payment = SendPaymentCommandParams {
            target_pubkey: command.target_pubkey.map(Into::into),
            amount: command.amount,
            payment_hash: command.payment_hash.map(Into::into),
            final_tlc_expiry_delta: command.final_tlc_expiry_delta,
            tlc_expiry_limit: command.tlc_expiry_limit,
            invoice: command.invoice,
            timeout: command.timeout,
            max_fee_amount: command.max_fee_amount,
            max_fee_rate: command.max_fee_rate,
            max_parts: command.max_parts,
            trampoline_hops: command
                .trampoline_hops
                .map(|hops| hops.into_iter().map(Into::into).collect()),
            keysend: command.keysend,
            udt_type_script: command.udt_type_script.map(Into::into),
            allow_self_payment: command.allow_self_payment.then_some(true),
            custom_records: command.custom_records.map(Into::into),
            hop_hints: command.hop_hints.map(|hints| {
                hints
                    .into_iter()
                    .map(|hint| fiber_json_types::HopHint {
                        pubkey: hint.pubkey.into(),
                        channel_outpoint: hint.channel_outpoint,
                        fee_rate: hint.fee_rate,
                        tlc_expiry_delta: hint.tlc_expiry_delta,
                    })
                    .collect()
            }),
            dry_run: command.dry_run.then_some(true),
        };
        self.tenant(lsp_node_index, tenant_id)
            .client
            .request("send_payment", rpc_params![payment])
            .await
    }

    pub(super) async fn stop(self) {
        for lsp in self.lsp_services {
            lsp.rpc_handle.stop().expect("stop LSP RPC server");
            lsp.rpc_handle.stopped().await;
            lsp.actor
                .stop(Some("integration test complete".to_string()));
        }
    }
}

struct RestartableExternalSigner {
    root_key: [u8; 32],
    store: MemoryStore,
    channel_key_id: ChannelKeyId,
}

impl RestartableExternalSigner {
    async fn create() -> (Self, ChannelSigner<MemoryStore>) {
        let store = MemoryStore::default();
        let created = RootSigner::create_random(store.clone())
            .await
            .expect("create external RootSigner");
        let root_key = created.root_key_backup.expose_secret();
        let signer = created
            .root_signer
            .create_channel()
            .await
            .expect("create external channel signer");
        let channel_key_id = signer.channel_key_id();
        (
            Self {
                root_key,
                store,
                channel_key_id,
            },
            signer,
        )
    }

    async fn restart(&self) -> ChannelSigner<MemoryStore> {
        let snapshot = self
            .store
            .snapshot()
            .expect("snapshot external signer store");
        let store = MemoryStore::from_snapshot(&snapshot).expect("restore external signer store");
        RootSigner::open(
            RootKey::import(self.root_key).expect("restore external signer root key"),
            store,
        )
        .await
        .expect("restart external RootSigner")
        .open_channel(self.channel_key_id)
        .await
        .expect("reopen external channel signer")
    }
}

async fn open_hosted_external_channel(
    client: &HttpClient,
    tenant_node_id: crate::fiber_types::Pubkey,
    public_node: &mut NetworkNode,
    signer: &ChannelSigner<MemoryStore>,
    restart: &RestartableExternalSigner,
) -> crate::fiber_types::Hash256 {
    let material = signer
        .channel_open_material(false)
        .await
        .expect("external channel open material");
    let request = OpenChannelWithExternalFundingParams {
        pubkey: public_node.private_key.pubkey().into(),
        public: Some(false),
        funding_amount: HUGE_CKB_AMOUNT,
        funding_udt_type_script: None,
        shutdown_script: Script::default().into(),
        funding_lock_script: Script::default().into(),
        funding_lock_script_cell_deps: None,
        commitment_delay_epoch: Some(
            ckb_types::core::EpochNumberWithFraction::new(1, 0, 1)
                .full_value()
                .into(),
        ),
        commitment_fee_rate: Some(1000),
        funding_fee_rate: None,
        tlc_expiry_delta: None,
        tlc_min_value: None,
        tlc_fee_proportional_millionths: None,
        max_tlc_value_in_flight: None,
        max_tlc_number_in_flight: None,
        external_channel_signer: Some(to_rpc_channel_open_signer_material(&material)),
    };
    for (bad, message) in [
        (
            {
                let mut bad = request.clone();
                bad.pubkey = tenant_node_id.into();
                bad
            },
            "tenant channel peer must be the LSP public node",
        ),
        (
            {
                let mut bad = request.clone();
                bad.public = None;
                bad
            },
            "tenant channel requires public: false",
        ),
        (
            {
                let mut bad = request.clone();
                bad.public = Some(true);
                bad
            },
            "tenant channel requires public: false",
        ),
        (
            {
                let mut bad = request.clone();
                bad.external_channel_signer = None;
                bad
            },
            "tenant channel requires external_channel_signer",
        ),
    ] {
        let error = client
            .request::<OpenChannelWithExternalFundingResult, _>(
                "open_channel_with_external_funding",
                rpc_params![bad],
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains(message), "{error}");
    }
    let retry_request = request.clone();
    let root = RootSigner::open(
        RootKey::import(restart.root_key).unwrap(),
        restart.store.clone(),
    )
    .await
    .unwrap();
    let mut session =
        fiber_lsp_sdk::HostedSession::new(root).with_state(fiber_lsp_sdk::HostedSessionState {
            pending: Some(restart.channel_key_id),
            tenant_token: Some("client already carries tenant token".into()),
            ..Default::default()
        });
    let saved = std::sync::Arc::new(std::sync::Mutex::new(None));
    let saved_before_disconnect = saved.clone();
    let open_client = client.clone();
    let open_task = tokio::spawn(async move {
        crate::fiber::tests::external_signer_restart::open_rpc_channel(
            &mut session,
            open_client,
            request,
            saved_before_disconnect,
        )
        .await
    });
    let temporary_channel_id = public_node
        .expect_to_process_event(|event| match event {
            NetworkServiceEvent::ChannelPendingToBeAccepted(pubkey, channel_id)
                if pubkey == &tenant_node_id =>
            {
                Some(*channel_id)
            }
            _ => None,
        })
        .await;
    // Losing the original HTTP caller must not release the tenant's opening slot.
    open_task.abort();
    let resumed_client = client.clone();
    let resumed_request = retry_request.clone();
    let root = RootSigner::open(
        RootKey::import(restart.root_key).unwrap(),
        restart.store.clone(),
    )
    .await
    .unwrap();
    let mut restored_session =
        fiber_lsp_sdk::HostedSession::new(root).with_state(saved.lock().unwrap().clone().unwrap());
    let open_task = tokio::spawn(async move {
        crate::fiber::tests::external_signer_restart::open_rpc_channel(
            &mut restored_session,
            resumed_client,
            resumed_request,
            saved,
        )
        .await
    });
    let concurrent_client = client.clone();
    let concurrent_request = retry_request.clone();
    let concurrent_open = tokio::spawn(async move {
        concurrent_client
            .request::<OpenChannelWithExternalFundingResult, _>(
                "open_channel_with_external_funding",
                rpc_params![concurrent_request],
            )
            .await
            .unwrap()
    });
    ractor::call!(public_node.network_actor, |reply| {
        NetworkActorMessage::new_command(FiberActorCommand::AcceptChannel(
            AcceptChannelCommand {
                temp_channel_id: temporary_channel_id,
                funding_amount: HUGE_CKB_AMOUNT,
                shutdown_script: None,
                max_tlc_number_in_flight: None,
                max_tlc_value_in_flight: None,
                min_tlc_value: None,
                tlc_fee_proportional_millionths: None,
                tlc_expiry_delta: None,
            },
            reply,
        ))
    })
    .expect("Public T accepts hosted external channel")
    .expect("accept hosted external channel");
    let open = open_task
        .await
        .expect("join hosted external channel open request");
    let concurrent_result = concurrent_open.await.unwrap();
    assert_eq!(
        serde_json::to_value(&open).unwrap(),
        serde_json::to_value(concurrent_result).unwrap()
    );
    let channel_id: crate::fiber_types::Hash256 = open.channel_id.into();
    let repeated: OpenChannelWithExternalFundingResult = client
        .request(
            "open_channel_with_external_funding",
            rpc_params![retry_request.clone()],
        )
        .await
        .expect("idempotent retry");
    assert_eq!(
        serde_json::to_value(&open).unwrap(),
        serde_json::to_value(&repeated).unwrap()
    );
    let mut conflicting = retry_request;
    conflicting.funding_amount += 1;
    // AcceptChannel has already replaced the temporary id with the final id.
    // A changed intent must still be rejected for this signer, not start a
    // second negotiation that merely times out waiting for Public T to accept.
    let error = tokio::time::timeout(
        Duration::from_secs(5),
        client.request::<OpenChannelWithExternalFundingResult, _>(
            "open_channel_with_external_funding",
            rpc_params![conflicting],
        ),
    )
    .await
    .expect("conflicting opening must be rejected without peer cooperation")
    .expect_err("reject a changed intent for the same channel signer");
    assert!(
        error
            .to_string()
            .contains("different channel opening for this signer"),
        "{error}"
    );
    // Leave the first signing request pending for the isolation/replay checks.
    // Wallet funding signatures are submitted only after both opening lanes.
    channel_id
}

async fn open_hosted_external_channel_direct(
    client: &HttpClient,
    tenant_node_id: crate::fiber_types::Pubkey,
    public_node: &mut NetworkNode,
    signer: &ChannelSigner<MemoryStore>,
) -> crate::fiber_types::Hash256 {
    let material = signer
        .channel_open_material(false)
        .await
        .expect("external channel open material");
    let request = OpenChannelWithExternalFundingParams {
        pubkey: public_node.private_key.pubkey().into(),
        public: Some(false),
        funding_amount: HUGE_CKB_AMOUNT,
        funding_udt_type_script: None,
        shutdown_script: Script::default().into(),
        funding_lock_script: Script::default().into(),
        funding_lock_script_cell_deps: None,
        commitment_delay_epoch: Some(
            ckb_types::core::EpochNumberWithFraction::new(1, 0, 1)
                .full_value()
                .into(),
        ),
        commitment_fee_rate: Some(1000),
        funding_fee_rate: None,
        tlc_expiry_delta: None,
        tlc_min_value: None,
        tlc_fee_proportional_millionths: None,
        max_tlc_value_in_flight: None,
        max_tlc_number_in_flight: None,
        external_channel_signer: Some(to_rpc_channel_open_signer_material(&material)),
    };
    let open_client = client.clone();
    let open_task = tokio::spawn(async move {
        open_client
            .request::<OpenChannelWithExternalFundingResult, _>(
                "open_channel_with_external_funding",
                rpc_params![request],
            )
            .await
            .expect("open hosted external channel")
    });
    let temporary_channel_id = public_node
        .expect_to_process_event(|event| match event {
            NetworkServiceEvent::ChannelPendingToBeAccepted(pubkey, channel_id)
                if pubkey == &tenant_node_id =>
            {
                Some(*channel_id)
            }
            _ => None,
        })
        .await;
    ractor::call!(public_node.network_actor, |reply| {
        NetworkActorMessage::new_command(FiberActorCommand::AcceptChannel(
            AcceptChannelCommand {
                temp_channel_id: temporary_channel_id,
                funding_amount: HUGE_CKB_AMOUNT,
                shutdown_script: None,
                max_tlc_number_in_flight: None,
                max_tlc_value_in_flight: None,
                min_tlc_value: None,
                tlc_fee_proportional_millionths: None,
                tlc_expiry_delta: None,
            },
            reply,
        ))
    })
    .expect("Public T accepts hosted external channel")
    .expect("accept hosted external channel");
    let open = open_task
        .await
        .expect("join hosted external channel open request");
    assert!(
        open.opening_context.is_some(),
        "tenant opening response must include opening_context"
    );
    let channel_id: crate::fiber_types::Hash256 = open.channel_id.into();
    let unsigned_tx: Transaction = open.unsigned_funding_tx.into();
    crate::fiber::tests::external_signer_restart::approve_fixture_opening(
        signer,
        &unsigned_tx,
        &public_node.get_channel_actor_state(channel_id),
        false,
    )
    .await;
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let status = get_hosted_signing_status(client, channel_id)
                .await
                .unwrap()
                .status;
            if matches!(
                status,
                fiber_json_types::ChannelSigningStatus::SignatureRequired { .. }
            ) {
                let submission = prepare_hosted_signature(signer, channel_id, status).await;
                assert_eq!(
                    submit_hosted_signature(client, submission).await.unwrap(),
                    SubmitChannelSignatureResult::Applied
                );
            }
            if submit_opening_funding_if_safe(client, signer, channel_id, &unsigned_tx).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("both opening lanes complete before wallet funding signatures");
    channel_id
}

/// Release wallet signatures only after the SDK owns both initial lanes and a usable local exit.
pub(super) async fn submit_opening_funding_if_safe(
    client: &HttpClient,
    signer: &ChannelSigner<MemoryStore>,
    channel_id: crate::fiber_types::Hash256,
    unsigned_tx: &Transaction,
) -> bool {
    let records = signer.recovery_records().await.unwrap();
    if !records
        .iter()
        .any(|r| !r.reference.for_remote && r.complete_signature.is_some())
        || !records.iter().any(|r| r.reference.for_remote)
        || !matches!(
            get_hosted_signing_status(client, channel_id)
                .await
                .unwrap()
                .status,
            fiber_json_types::ChannelSigningStatus::NoSignatureRequired
        )
    {
        return false;
    }
    let signed_tx = unsigned_tx
        .as_advanced_builder()
        .set_witnesses(vec![Bytes::from([9u8; 65])])
        .build()
        .data();
    let _: SubmitSignedFundingTxResult = client
        .request(
            "submit_signed_funding_tx",
            rpc_params![SubmitSignedFundingTxParams {
                channel_id: channel_id.into(),
                signed_funding_tx: signed_tx.into(),
            }],
        )
        .await
        .expect("submit funding only after verified usable opening commitments");
    true
}

async fn get_hosted_signing_status(
    client: &HttpClient,
    channel_id: crate::fiber_types::Hash256,
) -> Result<GetChannelSigningStatusResult, jsonrpsee::core::ClientError> {
    client
        .request(
            "get_channel_signing_status",
            rpc_params![GetChannelSigningStatusParams {
                channel_id: channel_id.into(),
            }],
        )
        .await
}

async fn prepare_hosted_signature(
    signer: &ChannelSigner<MemoryStore>,
    channel_id: crate::fiber_types::Hash256,
    status: fiber_json_types::ChannelSigningStatus,
) -> SubmitChannelSignatureParams {
    crate::fiber::tests::external_signer_restart::prepare_hosted_signature(
        signer, channel_id, status,
    )
    .await
}

async fn submit_hosted_signature(
    client: &HttpClient,
    params: SubmitChannelSignatureParams,
) -> Result<SubmitChannelSignatureResult, jsonrpsee::core::ClientError> {
    client
        .request("submit_channel_signature", rpc_params![params])
        .await
}

fn persisted_signer_state(node: &NetworkNode, channel_id: crate::fiber_types::Hash256) -> Vec<u8> {
    bincode::serialize(&node.get_channel_actor_state(channel_id).signing_context)
        .expect("serialize persisted signer state")
}

#[tokio::test]
async fn hosted_tenant_can_open_multiple_channels() {
    init_tracing();

    let mut network = create_lsp_test_network_inner(
        &[((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT), true)],
        2,
        &[((0, TENANT_ID), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT))],
        false,
    )
    .await;
    let client = network.tenant(0, TENANT_ID).client.clone();
    let tenant_node_id = network.tenant(0, TENANT_ID).node.pubkey;
    let (_, first_signer) = RestartableExternalSigner::create().await;
    let (_, second_signer) = RestartableExternalSigner::create().await;

    let first_channel = open_hosted_external_channel_direct(
        &client,
        tenant_node_id,
        &mut network.nodes[0],
        &first_signer,
    )
    .await;
    let second_channel = open_hosted_external_channel_direct(
        &client,
        tenant_node_id,
        &mut network.nodes[0],
        &second_signer,
    )
    .await;
    assert_ne!(first_channel, second_channel);

    wait_until_async_timeout(|| {
        let client = client.clone();
        async move {
            let channels: fiber_json_types::ListChannelsResult = client
                .request(
                    "list_channels",
                    rpc_params![fiber_json_types::ListChannelsParams {
                        pubkey: None,
                        include_closed: None,
                        only_pending: None,
                    }],
                )
                .await
                .expect("list tenant channels");
            channels.channels.len() >= 2
        }
    })
    .await;

    let channels: fiber_json_types::ListChannelsResult = client
        .request(
            "list_channels",
            rpc_params![fiber_json_types::ListChannelsParams {
                pubkey: None,
                include_closed: None,
                only_pending: None,
            }],
        )
        .await
        .expect("list tenant channels");
    let channel_ids: std::collections::HashSet<_> = channels
        .channels
        .iter()
        .map(|channel| channel.channel_id)
        .collect();
    assert!(channel_ids.contains(&first_channel.into()));
    assert!(channel_ids.contains(&second_channel.into()));
}

#[tokio::test]
async fn hosted_signer_requests_are_isolated_across_concurrent_tenants() {
    init_tracing();

    let mut network = create_lsp_test_network_inner(
        &[((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT), true)],
        2,
        &[
            ((0, "u1"), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((0, "u2"), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
        false,
    )
    .await;
    let u1_client = network.tenant(0, "u1").client.clone();
    let u1_node_id = network.tenant(0, "u1").node.pubkey;
    let u2_client = network.tenant(0, "u2").client.clone();
    let u2_node_id = network.tenant(0, "u2").node.pubkey;
    let (u1_restart, u1_signer) = RestartableExternalSigner::create().await;
    let (u2_restart, u2_signer) = RestartableExternalSigner::create().await;
    let u1_channel_id = open_hosted_external_channel(
        &u1_client,
        u1_node_id,
        &mut network.nodes[0],
        &u1_signer,
        &u1_restart,
    )
    .await;
    let u2_channel_id = open_hosted_external_channel(
        &u2_client,
        u2_node_id,
        &mut network.nodes[0],
        &u2_signer,
        &u2_restart,
    )
    .await;
    let u1 = network.tenant(0, "u1");
    let u2 = network.tenant(0, "u2");

    wait_until_async_timeout(|| async {
        matches!(
            get_hosted_signing_status(&u1.client, u1_channel_id)
                .await
                .map(|result| result.status),
            Ok(fiber_json_types::ChannelSigningStatus::SignatureRequired { .. })
        ) && matches!(
            get_hosted_signing_status(&u2.client, u2_channel_id)
                .await
                .map(|result| result.status),
            Ok(fiber_json_types::ChannelSigningStatus::SignatureRequired { .. })
        )
    })
    .await;

    let u1_status = get_hosted_signing_status(&u1.client, u1_channel_id)
        .await
        .expect("U1 reads its pending signer request")
        .status;
    let u2_status = get_hosted_signing_status(&u2.client, u2_channel_id)
        .await
        .expect("U2 reads its pending signer request")
        .status;
    let (u1_submission, u2_submission) = tokio::join!(
        prepare_hosted_signature(&u1_signer, u1_channel_id, u1_status),
        prepare_hosted_signature(&u2_signer, u2_channel_id, u2_status),
    );
    let u1_before = persisted_signer_state(&u1.node, u1_channel_id);
    let u2_before = persisted_signer_state(&u2.node, u2_channel_id);

    get_hosted_signing_status(&u1.client, u2_channel_id)
        .await
        .expect_err("U1 token must not query U2 channel");
    submit_hosted_signature(&u1.client, u2_submission.clone())
        .await
        .expect_err("U1 token must not submit a signature for U2 channel");

    let mut u2_with_u1_request = u2_submission.clone();
    u2_with_u1_request.request_id = u1_submission.request_id;
    submit_hosted_signature(&u2.client, u2_with_u1_request)
        .await
        .expect_err("U1 request id must not resume U2 channel");

    assert_eq!(
        persisted_signer_state(&u1.node, u1_channel_id),
        u1_before,
        "cross-tenant attempts must not mutate U1 signer state"
    );
    assert_eq!(
        persisted_signer_state(&u2.node, u2_channel_id),
        u2_before,
        "cross-tenant attempts must not mutate U2 signer state"
    );

    drop(u1_signer);
    drop(u2_signer);
    let (u1_signer, u2_signer) = tokio::join!(u1_restart.restart(), u2_restart.restart());
    let (u1_after_restart, u2_after_restart) = tokio::join!(
        get_hosted_signing_status(&u1.client, u1_channel_id),
        get_hosted_signing_status(&u2.client, u2_channel_id),
    );
    assert!(matches!(
        u1_after_restart.expect("U1 signer status after restart").status,
        fiber_json_types::ChannelSigningStatus::SignatureRequired { request_id, .. }
            if request_id == u1_submission.request_id
    ));
    assert!(matches!(
        u2_after_restart.expect("U2 signer status after restart").status,
        fiber_json_types::ChannelSigningStatus::SignatureRequired { request_id, .. }
            if request_id == u2_submission.request_id
    ));

    let (u1_applied, u2_applied) = tokio::join!(
        submit_hosted_signature(&u1.client, u1_submission),
        submit_hosted_signature(&u2.client, u2_submission),
    );
    assert_eq!(
        u1_applied.expect("apply restored U1 signature"),
        SubmitChannelSignatureResult::Applied
    );
    assert_eq!(
        u2_applied.expect("apply restored U2 signature"),
        SubmitChannelSignatureResult::Applied
    );

    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let u1_ready = matches!(
                u1.node.get_channel_actor_state(u1_channel_id).state,
                crate::fiber_types::ChannelState::ChannelReady
            );
            let u2_ready = matches!(
                u2.node.get_channel_actor_state(u2_channel_id).state,
                crate::fiber_types::ChannelState::ChannelReady
            );
            if u1_ready && u2_ready {
                break;
            }
            for (client, signer, node, channel_id) in [
                (&u1.client, &u1_signer, &u1.node, u1_channel_id),
                (&u2.client, &u2_signer, &u2.node, u2_channel_id),
            ] {
                let status = get_hosted_signing_status(client, channel_id)
                    .await
                    .expect("read hosted signer status while resuming")
                    .status;
                if matches!(
                    status,
                    fiber_json_types::ChannelSigningStatus::SignatureRequired { .. }
                ) {
                    let submission = prepare_hosted_signature(signer, channel_id, status).await;
                    assert_eq!(
                        submit_hosted_signature(client, submission)
                            .await
                            .expect("submit hosted signature while resuming"),
                        SubmitChannelSignatureResult::Applied
                    );
                }
                let funding = node
                    .get_channel_actor_state(channel_id)
                    .ephemeral_config
                    .external_funding;
                if !funding.signed_submitted {
                    submit_opening_funding_if_safe(
                        client,
                        signer,
                        channel_id,
                        funding.unsigned_funding_tx.as_ref().unwrap(),
                    )
                    .await;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("both hosted external-signer channels recover concurrently");

    network.stop().await;
}

/// Builds an ordinary Fiber network, starts an LSP service on every network
/// node referenced by `tenant_channels`, and connects each hosted tenant to
/// its selected LSP with a private channel.
///
/// `network_channels` uses the same `(node indexes, funding amounts, visibility)`
/// shape as `create_n_nodes_network_with_visibility`. Each tenant entry is
/// `((lsp_node_index, tenant_id), (lsp_funding, tenant_funding))`.
#[allow(clippy::type_complexity)]
async fn create_lsp_test_network(
    network_channels: &[((usize, usize), (u128, u128), bool)],
    node_count: usize,
    tenant_channels: &[((usize, &str), (u128, u128))],
) -> LspTestNetwork {
    create_lsp_test_network_inner(network_channels, node_count, tenant_channels, true).await
}

#[allow(clippy::type_complexity)]
pub(super) async fn create_lsp_test_network_inner(
    network_channels: &[((usize, usize), (u128, u128), bool)],
    node_count: usize,
    tenant_channels: &[((usize, &str), (u128, u128))],
    establish_tenant_channels: bool,
) -> LspTestNetwork {
    assert!(node_count >= 2);
    assert!(!tenant_channels.is_empty());

    let (mut nodes, channel_ids) =
        create_n_nodes_network_with_visibility(network_channels, node_count).await;
    let mut tenants = Vec::<(TenantId, usize, NetworkNode, String, Privkey)>::with_capacity(
        tenant_channels.len(),
    );
    let mut runtimes_by_lsp = HashMap::<usize, HashMap<TenantId, ExistingRuntime>>::new();

    for ((lsp_node_index, tenant_name), _) in tenant_channels {
        assert!(
            *lsp_node_index < nodes.len(),
            "LSP node index {lsp_node_index} is out of bounds"
        );
        let root_signer = test_root_signer_for_name(tenant_name);
        let tenant_id = TenantId::from_root_signer_pubkey(&root_signer.pubkey());
        assert!(
            !tenants
                .iter()
                .any(|(registered_id, registered_lsp, _, _, _)| {
                    registered_lsp == lsp_node_index && registered_id == &tenant_id
                }),
            "duplicate test tenant id {tenant_id} on LSP node {lsp_node_index}"
        );
        // Cold queries read the host's tenant namespace without starting a runtime,
        // so the fixture must initialize the same schema layout as production.
        let tenant_store = nodes[*lsp_node_index]
            .store
            .namespaced(NodeNamespace::hosted_tenant(tenant_id.as_str()));
        tenant_store
            .ensure_current_schema()
            .expect("initialize hosted tenant schema");
        let tenant = NetworkNode::new_with_config(
            NetworkNodeConfig::builder()
                .node_name(Some(format!("lsp-tenant-{tenant_name}")))
                .build()
                .with_store(tenant_store),
        )
        .await;
        // Match the production hosted runtime: tenants route using only their
        // own channels, not the public graph of the NetworkNode test helper.
        *tenant.network_graph.write().await = NetworkGraph::new_owned_channels(
            tenant.store.clone(),
            tenant.pubkey,
            nodes[*lsp_node_index].pubkey,
        );
        connect_in_process(&nodes[*lsp_node_index], &tenant).await;
        let record = HostedTenantRecord {
            tenant_id: tenant_id.clone(),
            root_signer_pubkey: Some(root_signer.pubkey()),
            tenant_pubkey: tenant.pubkey,
            created_at: crate::now_timestamp_as_millis_u64(),
            token_epoch: 0,
        };
        runtimes_by_lsp.entry(*lsp_node_index).or_default().insert(
            tenant_id.clone(),
            ExistingRuntime {
                record,
                network_actor: tenant.network_actor.clone(),
                rpc_context: Some(HostedTenantRpcContext {
                    tenant_id: tenant_id.clone(),
                    config: tenant.fiber_config.clone(),
                    fiber_actor: FiberActorRef::from_network(&tenant.network_actor),
                    public_node_id: nodes[*lsp_node_index].pubkey,
                    store: tenant.store.clone(),
                    runtime_lease: None,
                }),
            },
        );
        tenants.push((
            tenant_id,
            *lsp_node_index,
            tenant,
            tenant_name.to_string(),
            root_signer,
        ));
    }

    let root = tempdir().expect("temporary LSP directory");
    let root_actor = get_test_root_actor().await;
    let mut lsp_node_indexes = runtimes_by_lsp.keys().copied().collect::<Vec<_>>();
    lsp_node_indexes.sort_unstable();
    let mut lsp_services = Vec::with_capacity(lsp_node_indexes.len());
    for lsp_node_index in lsp_node_indexes {
        let config = lsp_config(root.path().join(format!("lsp-{lsp_node_index}")));
        let runtime_factory = Arc::new(ExistingRuntimeFactory {
            runtimes: runtimes_by_lsp
                .remove(&lsp_node_index)
                .expect("runtime group for LSP"),
            starts: Arc::new(AtomicUsize::new(0)),
        });
        let biscuit_root = KeyPair::new();
        let token_issuer = BiscuitTokenIssuer::from_private_key(
            &biscuit_root.private().to_prefixed_string(),
            &biscuit_root.public().to_string(),
        )
        .expect("build LSP test token issuer");
        let lsp_actor = Actor::spawn_linked(
            None,
            LspService,
            LspServiceArgs {
                config,
                public_node_id: nodes[lsp_node_index].pubkey,
                public_network_actor: nodes[lsp_node_index].network_actor.clone(),
                store: nodes[lsp_node_index]
                    .store
                    .namespaced(NodeNamespace::lsp_metadata()),
                runtime_factory,
                signing_key: nodes[lsp_node_index].private_key.clone(),
                token_issuer,
                watchtower_store: nodes[lsp_node_index].store.clone(),
                signing_events: nodes[lsp_node_index].signing_events.clone(),
            },
            root_actor.get_cell(),
        )
        .await
        .expect("start LSP service")
        .0;
        nodes[lsp_node_index]
            .network_actor
            .send_message(NetworkActorMessage::new_command(
                PublicNetworkCommand::SetDeliveryPort(crate::lsp::LspDeliveryPort::new(
                    lsp_actor.clone(),
                    nodes[lsp_node_index].store.clone(),
                )),
            ))
            .expect("attach LSP service to public node");

        let mut rpc_config = gen_rpc_config();
        rpc_config.biscuit_public_key = Some(biscuit_root.public().to_string());
        rpc_config.enabled_modules = vec![
            "channel".to_string(),
            "invoice".to_string(),
            "lsp".to_string(),
            "payment".to_string(),
        ];
        let crate::rpc::server::RpcServer {
            handle: rpc_handle,
            http_address: rpc_addr,
            ..
        } = start_rpc(
            rpc_config,
            None,
            Some(nodes[lsp_node_index].fiber_config.clone()),
            Some(nodes[lsp_node_index].network_actor.clone()),
            None,
            Some(lsp_actor.clone()),
            nodes[lsp_node_index].store.clone(),
            None,
            None,
            root_actor.get_cell(),
            None,
            nodes[lsp_node_index].signing_events.clone(),
            #[cfg(debug_assertions)]
            None,
            #[cfg(debug_assertions)]
            None,
        )
        .await
        .expect("start LSP RPC server");
        let admin_token = biscuit!(
            r#"
                read("lsp");
                write("lsp");
            "#
        )
        .build(&biscuit_root)
        .expect("build LSP admin token")
        .to_base64()
        .expect("encode LSP admin token");
        let client = authenticated_client(rpc_addr, &admin_token);
        lsp_services.push(LspTestService {
            node_index: lsp_node_index,
            client,
            rpc_handle,
            actor: lsp_actor,
            rpc_addr,
            biscuit_private_key: biscuit_root.private().to_prefixed_string(),
        });
    }

    let mut tenant_tokens = HashMap::new();
    for (tenant_id, lsp_node_index, _, _, root_signer) in &tenants {
        let service = lsp_services
            .iter()
            .find(|lsp| lsp.node_index == *lsp_node_index)
            .expect("LSP service for tenant");
        let (registered, access_token) = register_authenticated_network_tenant(
            &service.actor,
            nodes[*lsp_node_index].pubkey,
            root_signer,
        )
        .await;
        assert_eq!(&registered, tenant_id);
        ractor::call!(service.actor, |reply| {
            LspServiceMessage::EnsureTenant(tenant_id.clone(), reply)
        })
        .unwrap()
        .expect("activate hosted tenant before channel open");
        tenant_tokens.insert((*lsp_node_index, tenant_id.clone()), access_token);
    }

    let mut hosted_tenants = Vec::with_capacity(tenants.len());
    for ((tenant_id, lsp_node_index, mut tenant, name, _), (_, funding)) in
        tenants.into_iter().zip(tenant_channels)
    {
        let private_channel_id = if establish_tenant_channels {
            establish_channel_between_nodes(
                &mut nodes[lsp_node_index],
                &mut tenant,
                ChannelParameters {
                    public: false,
                    node_a_funding_amount: funding.0,
                    node_b_funding_amount: funding.1,
                    ..Default::default()
                },
            )
            .await
            .0
        } else {
            Default::default()
        };
        let client = &lsp_services
            .iter()
            .find(|lsp| lsp.node_index == lsp_node_index)
            .expect("LSP service for tenant")
            .client;
        if establish_tenant_channels {
            wait_for_tenant_channel(client, &tenant_id, true).await;
        }
        let tenant_token = tenant_tokens
            .remove(&(lsp_node_index, tenant_id.clone()))
            .expect("registered tenant token");
        let tenant_client = authenticated_client(
            lsp_services
                .iter()
                .find(|lsp| lsp.node_index == lsp_node_index)
                .expect("LSP service for tenant")
                .rpc_addr,
            &tenant_token,
        );
        hosted_tenants.push(HostedTenantTestNode {
            name,
            tenant_id,
            lsp_node_index,
            node: tenant,
            private_channel_id,
            client: tenant_client,
        });
    }

    LspTestNetwork {
        nodes,
        channel_ids,
        tenants: hosted_tenants,
        lsp_services,
        _root: root,
    }
}

#[cfg(feature = "watchtower")]
#[tokio::test]
async fn hosted_private_channel_registers_host_watch_and_survives_evict() {
    init_tracing();

    let network = create_lsp_test_network(
        &[((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT), true)],
        2,
        &[((0, TENANT_ID), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT))],
    )
    .await;
    let tenant = network.tenant(0, TENANT_ID);
    let node_id = tenant_watchtower_node_id(&tenant.node.pubkey);
    let watched = network.nodes[0]
        .store
        .get_watch_channel(&node_id, &tenant.private_channel_id)
        .expect("host must watch the hosted private channel");
    assert_eq!(watched.channel_id, tenant.private_channel_id);

    let evicted: crate::rpc::lsp::LspTenantStatus = network
        .lsp(0)
        .client
        .request(
            "lsp_evict_tenant",
            rpc_params![LspTenantParams {
                tenant_id: tenant.tenant_id.as_str().to_string(),
            }],
        )
        .await
        .expect("evict hosted tenant");
    assert!(matches!(
        evicted.runtime_status,
        LspTenantRuntimeStatus::Cold
    ));
    let watched = network.nodes[0]
        .store
        .get_watch_channel(&node_id, &tenant.private_channel_id)
        .expect("evict must not remove the host watch");
    assert_eq!(watched.channel_id, tenant.private_channel_id);

    network.stop().await;
}

#[tokio::test]
async fn tenant_key_file_error_does_not_stop_shared_lsp_service() {
    init_tracing();

    let public_t = NetworkNode::new_with_node_name("lsp-tenant-key-error").await;
    let root = tempdir().expect("temporary LSP directory");
    let config = lsp_config(root.path().join("lsp"));
    let broken_signer = test_root_signer_for_name("broken-tenant-key");
    let broken_id = TenantId::from_root_signer_pubkey(&broken_signer.pubkey());
    std::fs::create_dir_all(config.tenant_store_root()).expect("create tenant root");
    std::fs::write(
        config.tenant_store_root().join(broken_id.as_str()),
        b"not a directory",
    )
    .expect("block tenant key directory");

    let ckb_config = CkbConfig {
        base_dir: Some(root.path().join("ckb")),
        rpc_url: "http://127.0.0.1:8114".to_string(),
        udt_whitelist: None,
        tx_tracing_polling_interval_ms: 4_000,
        funding_tx_shell_builder: None,
        ..Default::default()
    };
    let root_actor = get_test_root_actor().await;
    let runtime_factory = Arc::new(FiberTenantRuntimeFactory::new(
        public_t.signing_events.clone(),
        config.clone(),
        public_t.fiber_config.clone(),
        CkbRpcClient::new(&ckb_config),
        public_t.chain_actor.clone(),
        public_t.network_actor.clone(),
        public_t.store.clone(),
        root_actor.get_cell(),
        Script::default(),
    ));
    let lsp_actor = Actor::spawn_linked(
        None,
        LspService,
        LspServiceArgs {
            config: config.clone(),
            public_node_id: public_t.pubkey,
            public_network_actor: public_t.network_actor.clone(),
            store: public_t.store.namespaced(NodeNamespace::lsp_metadata()),
            runtime_factory,
            signing_key: public_t.private_key.clone(),
            token_issuer: super::test_token_issuer(),
            watchtower_store: public_t.store.clone(),
            signing_events: public_t.signing_events.clone(),
        },
        root_actor.get_cell(),
    )
    .await
    .expect("start shared LSP service")
    .0;

    let broken_payload = super::registration_payload(
        &public_t.private_key,
        &broken_signer,
        super::fresh_registration_request_id(),
        crate::now_timestamp_as_millis_u64(),
    );
    let broken_result = ractor::call_t!(
        lsp_actor,
        |reply| LspServiceMessage::RegisterAuthenticatedTenant {
            signature: super::sign_tenant_registry_payload(&broken_signer, &broken_payload),
            payload: broken_payload,
            reply,
        },
        3_000
    )
    .expect("key-file error must produce a registration reply");
    let registration_error = broken_result.expect_err("broken tenant key must reject registration");
    assert!(
        registration_error.contains("failed to read or generate key for tenant"),
        "{registration_error}"
    );

    let healthy_signer = test_root_signer_for_name("healthy-tenant-key");
    let (healthy_id, _) =
        register_authenticated_network_tenant(&lsp_actor, public_t.pubkey, &healthy_signer).await;
    assert_ne!(healthy_id, broken_id);

    let healthy_key = config
        .tenant_store_root()
        .join(healthy_id.as_str())
        .join("sk");
    std::fs::remove_file(&healthy_key).expect("remove test tenant key");
    std::fs::create_dir(&healthy_key).expect("make tenant key unreadable");
    let activation = ractor::call_t!(
        lsp_actor,
        |reply| LspServiceMessage::EnsureTenant(healthy_id, reply),
        3_000
    )
    .expect("key-file error must produce an activation reply");
    let activation_error = activation.expect_err("broken tenant key must reject activation");
    assert!(
        activation_error.contains("failed to read key for tenant"),
        "{activation_error}"
    );
    ractor::call_t!(lsp_actor, LspServiceMessage::GetStatus, 3_000)
        .expect("shared LSP service remains available");
}

#[tokio::test]
async fn production_factory_activates_one_tenant_runtime_via_rpc() {
    init_tracing();

    let public_t = NetworkNode::new_with_node_name("lsp-production-public-t").await;
    let root = tempdir().expect("temporary LSP directory");
    let config = lsp_config(root.path().join("lsp"));
    let ckb_config = CkbConfig {
        base_dir: Some(root.path().join("ckb")),
        rpc_url: "http://127.0.0.1:8114".to_string(),
        udt_whitelist: None,
        tx_tracing_polling_interval_ms: 4_000,
        funding_tx_shell_builder: None,
        ..Default::default()
    };
    let root_actor = get_test_root_actor().await;
    let runtime_factory = Arc::new(FiberTenantRuntimeFactory::new(
        public_t.signing_events.clone(),
        config.clone(),
        public_t.fiber_config.clone(),
        CkbRpcClient::new(&ckb_config),
        public_t.chain_actor.clone(),
        public_t.network_actor.clone(),
        public_t.store.clone(),
        root_actor.get_cell(),
        Script::default(),
    ));
    let root_signer = test_root_signer_for_name(TENANT_ID);
    let tenant_id = TenantId::from_root_signer_pubkey(&root_signer.pubkey());
    let expected_tenant = runtime_factory
        .provision(&tenant_id)
        .expect("provision hosted tenant identity");
    assert_ne!(expected_tenant.tenant_pubkey, public_t.pubkey);

    let public_network_actor_id = public_t.network_actor.get_id();
    let lsp_actor = Actor::spawn_linked(
        None,
        LspService,
        LspServiceArgs {
            config,
            public_node_id: public_t.pubkey,
            public_network_actor: public_t.network_actor.clone(),
            store: public_t.store.namespaced(NodeNamespace::lsp_metadata()),
            runtime_factory,
            signing_key: public_t.private_key.clone(),
            token_issuer: super::test_token_issuer(),
            watchtower_store: public_t.store.clone(),
            signing_events: public_t.signing_events.clone(),
        },
        root_actor.get_cell(),
    )
    .await
    .expect("start LSP service with production runtime factory")
    .0;

    let mut rpc_config = gen_rpc_config();
    rpc_config.enabled_modules = vec!["lsp".to_string()];
    let crate::rpc::server::RpcServer {
        handle: rpc_handle,
        http_address: rpc_addr,
        ..
    } = start_rpc(
        rpc_config,
        None,
        None,
        None,
        None,
        Some(lsp_actor.clone()),
        public_t.store.clone(),
        None,
        None,
        root_actor.get_cell(),
        None,
        public_t.signing_events.clone(),
        #[cfg(debug_assertions)]
        None,
        #[cfg(debug_assertions)]
        None,
    )
    .await
    .expect("start LSP RPC server");
    let client = HttpClientBuilder::default()
        .build(format!("http://{rpc_addr}"))
        .expect("build LSP RPC client");

    let (registered_id, _) =
        register_authenticated_network_tenant(&lsp_actor, public_t.pubkey, &root_signer).await;
    assert_eq!(registered_id, tenant_id);
    let registered = ractor::call!(lsp_actor, LspServiceMessage::ListTenants)
        .expect("list tenants")
        .expect("listed")
        .into_iter()
        .find(|status| status.record.tenant_id == tenant_id)
        .expect("registered tenant");
    assert_eq!(
        registered.record.tenant_pubkey,
        expected_tenant.tenant_pubkey
    );
    assert!(matches!(
        registered.runtime_status,
        crate::lsp::TenantRuntimeStatus::Cold
    ));

    let ensured: crate::rpc::lsp::LspTenantStatus = client
        .request(
            "lsp_ensure_tenant",
            rpc_params![LspTenantParams {
                tenant_id: tenant_id.as_str().to_string(),
            }],
        )
        .await
        .expect("activate hosted tenant");
    assert!(matches!(
        ensured.runtime_status,
        LspTenantRuntimeStatus::Active
    ));

    let status: LspServiceStatus = client
        .request("lsp_get_status", rpc_params![])
        .await
        .expect("get active LSP status");
    assert_eq!(status.registered_tenants, 1);
    assert_eq!(status.active_tenants, 1);
    assert_eq!(public_t.network_actor.get_id(), public_network_actor_id);
    let tenant_rpc_context = ractor::call_t!(
        lsp_actor,
        |reply| LspServiceMessage::GetTenantRpcContext(tenant_id.clone(), reply),
        5_000
    )
    .expect("get hosted tenant RPC context")
    .expect("hosted tenant RPC context");
    let tenant_actor_name = tenant_rpc_context
        .fiber_actor
        .get_name()
        .expect("hosted tenant actor has a name");
    assert!(tenant_actor_name.starts_with("HostedTenant "));
    assert!(!tenant_actor_name.starts_with("Network "));
    let activity = ractor::call_t!(
        tenant_rpc_context.fiber_actor.clone(),
        |reply| FiberActorMessage::new_command(FiberActorCommand::GetHostedTenantActivity(reply)),
        5_000
    )
    .expect("hosted tenant accepts Fiber core commands");
    assert!(activity.is_idle());

    // Funding and closing transaction tracers are linked children which stop normally once their
    // result is delivered. Their termination must not cascade into the hosted tenant runtime.
    let (completed_child, completed_child_handle) = Actor::spawn_linked(
        None,
        NoopNetworkActor,
        (),
        tenant_rpc_context.fiber_actor.get_cell(),
    )
    .await
    .expect("start hosted tenant child");
    completed_child.stop(Some("test child completed".to_string()));
    completed_child_handle
        .await
        .expect("join completed hosted tenant child");
    let activity = ractor::call_t!(
        tenant_rpc_context.fiber_actor.clone(),
        |reply| FiberActorMessage::new_command(FiberActorCommand::GetHostedTenantActivity(reply)),
        5_000
    )
    .expect("hosted tenant survives linked child termination");
    assert!(activity.is_idle());
    drop(tenant_rpc_context);

    let impostor = Actor::spawn(None, NoopNetworkActor, ())
        .await
        .expect("start impostor endpoint")
        .0;
    let duplicate = ractor::call_t!(
        public_t.network_actor,
        |reply| NetworkActorMessage::new_command(FiberActorCommand::RegisterInProcessPeer {
            pubkey: expected_tenant.tenant_pubkey,
            actor: crate::fiber::FiberActorRef::from_network(&impostor),
            features: crate::fiber::config::FiberConfig::default().gen_node_features(),
            reply,
        },),
        5_000
    )
    .expect("duplicate in-process peer reply");
    assert_eq!(
        duplicate.unwrap_err(),
        format!(
            "in-process peer {:?} is already owned by another actor",
            expected_tenant.tenant_pubkey
        )
    );

    let ensured_again: crate::rpc::lsp::LspTenantStatus = client
        .request(
            "lsp_ensure_tenant",
            rpc_params![LspTenantParams {
                tenant_id: tenant_id.as_str().to_string(),
            }],
        )
        .await
        .expect("ensure active tenant again");
    assert!(matches!(
        ensured_again.runtime_status,
        LspTenantRuntimeStatus::Active
    ));
    let status: LspServiceStatus = client
        .request("lsp_get_status", rpc_params![])
        .await
        .expect("get idempotent LSP status");
    assert_eq!(status.active_tenants, 1);

    let evicted: crate::rpc::lsp::LspTenantStatus = client
        .request(
            "lsp_evict_tenant",
            rpc_params![LspTenantParams {
                tenant_id: tenant_id.as_str().to_string(),
            }],
        )
        .await
        .expect("evict hosted tenant");
    assert!(matches!(
        evicted.runtime_status,
        LspTenantRuntimeStatus::Cold
    ));
    let status: LspServiceStatus = client
        .request("lsp_get_status", rpc_params![])
        .await
        .expect("get cold LSP status");
    assert_eq!(status.active_tenants, 0);

    rpc_handle.stop().expect("stop LSP RPC server");
    rpc_handle.stopped().await;
    lsp_actor.stop(Some("integration test complete".to_string()));
}

#[tokio::test]
async fn biscuit_tenant_context_routes_standard_rpc_to_hosted_runtime() {
    init_tracing();

    let public_t = NetworkNode::new_with_node_name("lsp-auth-public-t").await;
    let root = tempdir().expect("temporary LSP directory");
    let mut config = lsp_config(root.path().join("lsp"));
    config.max_buffer_duration_ms = BUFFER_DURATION_MS / 2;
    let ckb_config = CkbConfig {
        base_dir: Some(root.path().join("ckb")),
        rpc_url: "http://127.0.0.1:8114".to_string(),
        udt_whitelist: None,
        tx_tracing_polling_interval_ms: 4_000,
        funding_tx_shell_builder: None,
        ..Default::default()
    };
    let root_actor = get_test_root_actor().await;
    let runtime_factory = Arc::new(FiberTenantRuntimeFactory::new(
        public_t.signing_events.clone(),
        config.clone(),
        public_t.fiber_config.clone(),
        CkbRpcClient::new(&ckb_config),
        public_t.chain_actor.clone(),
        public_t.network_actor.clone(),
        public_t.store.clone(),
        root_actor.get_cell(),
        Script::default(),
    ));
    let root_signer_key = Privkey::from(&[42; 32]);
    let tenant_id = TenantId::from_root_signer_pubkey(&root_signer_key.pubkey());
    let expected_tenant = runtime_factory
        .provision(&tenant_id)
        .expect("provision hosted tenant identity");
    let biscuit_root = KeyPair::new();
    let token_issuer = crate::lsp::BiscuitTokenIssuer::from_private_key(
        &biscuit_root.private().to_prefixed_string(),
        &biscuit_root.public().to_string(),
    )
    .expect("configure test Biscuit issuer");
    let lsp_actor = Actor::spawn_linked(
        None,
        LspService,
        LspServiceArgs {
            config,
            public_node_id: public_t.pubkey,
            public_network_actor: public_t.network_actor.clone(),
            store: public_t.store.namespaced(NodeNamespace::lsp_metadata()),
            runtime_factory,
            signing_key: public_t.private_key.clone(),
            token_issuer,
            watchtower_store: public_t.store.clone(),
            signing_events: public_t.signing_events.clone(),
        },
        root_actor.get_cell(),
    )
    .await
    .expect("start authenticated LSP service")
    .0;
    let admin_token = biscuit!(
        r#"
            read("lsp");
            write("lsp");
        "#
    )
    .build(&biscuit_root)
    .unwrap()
    .to_base64()
    .unwrap();
    let public_invoice_token = biscuit!(
        r#"
            read("invoices");
            write("invoices");
        "#
    )
    .build(&biscuit_root)
    .unwrap()
    .to_base64()
    .unwrap();

    let mut rpc_config = gen_rpc_config();
    rpc_config.biscuit_public_key = Some(biscuit_root.public().to_string());
    let biscuit_private_key_path = root.path().join("biscuit-private-key");
    std::fs::write(
        &biscuit_private_key_path,
        biscuit_root.private().to_prefixed_string(),
    )
    .expect("write Biscuit private key");
    rpc_config.biscuit_private_key_path = Some(biscuit_private_key_path);
    rpc_config.enabled_modules = vec![
        "channel".to_string(),
        "invoice".to_string(),
        "lsp".to_string(),
        "payment".to_string(),
    ];
    let crate::rpc::server::RpcServer {
        handle: rpc_handle,
        http_address: rpc_addr,
        ..
    } = start_rpc(
        rpc_config,
        None,
        Some(public_t.fiber_config.clone()),
        Some(public_t.network_actor.clone()),
        None,
        Some(lsp_actor.clone()),
        public_t.store.clone(),
        None,
        Some(public_t.network_graph.clone()),
        root_actor.get_cell(),
        None,
        public_t.signing_events.clone(),
        #[cfg(debug_assertions)]
        None,
        #[cfg(debug_assertions)]
        None,
    )
    .await
    .expect("start authenticated LSP RPC server");
    let admin_client = authenticated_client(rpc_addr, &admin_token);
    let public_client = authenticated_client(rpc_addr, &public_invoice_token);

    assert!(public_client
        .request::<RegisterLspTenantResult, _>(
            "lsp_register_tenant",
            rpc_params![RegisterLspTenantParams {
                root_signer_pubkey: root_signer_key.pubkey().into(),
                request_id: fiber_json_types::Hash256([9; 32]),
                signed_at: crate::now_timestamp_as_millis_u64(),
                signature: String::new(),
            }],
        )
        .await
        .is_err());

    let registered = register_root_signer_tenant(&admin_client, public_t.pubkey, &root_signer_key)
        .await
        .expect("register RootSigner tenant");
    assert_eq!(registered.tenant.tenant_id, tenant_id.as_str());
    assert_eq!(
        registered.tenant.root_signer_pubkey,
        Some(root_signer_key.pubkey().into())
    );
    assert!(matches!(
        registered.tenant.runtime_status,
        LspTenantRuntimeStatus::Cold
    ));
    // A new client-generated request refreshes the existing tenant rather than
    // being treated as a replay.
    let refreshed = register_root_signer_tenant(&admin_client, public_t.pubkey, &root_signer_key)
        .await
        .expect("refresh RootSigner tenant credentials through RPC");
    assert_eq!(refreshed.tenant.tenant_id, registered.tenant.tenant_id);
    assert_eq!(
        refreshed.tenant.root_signer_pubkey,
        registered.tenant.root_signer_pubkey
    );
    let tenant_token = refreshed.access_token;
    let tenant_client = authenticated_client(rpc_addr, &tenant_token);

    let channels: fiber_json_types::ListChannelsResult = tenant_client
        .request(
            "list_channels",
            rpc_params![fiber_json_types::ListChannelsParams {
                pubkey: None,
                include_closed: None,
                only_pending: None,
            }],
        )
        .await
        .expect("list tenant channels through the standard RPC");
    assert!(channels.channels.is_empty());
    let payments: fiber_json_types::ListPaymentsResult = tenant_client
        .request(
            "list_payments",
            rpc_params![fiber_json_types::ListPaymentsParams::default()],
        )
        .await
        .expect("list tenant payments through the standard RPC");
    assert!(payments.payments.is_empty());

    let active: LspServiceStatus = admin_client
        .request("lsp_get_status", rpc_params![])
        .await
        .expect("get active LSP status");
    assert_eq!(active.active_tenants, 1);

    let open_channel_error = match tenant_client
        .request::<fiber_json_types::OpenChannelResult, _>(
            "open_channel",
            rpc_params![fiber_json_types::OpenChannelParams {
                pubkey: public_t.pubkey.into(),
                funding_amount: 1_000,
                one_way: None,
                public: Some(false),
                shutdown_script: None,
                commitment_delay_epoch: None,
                funding_udt_type_script: None,
                commitment_fee_rate: None,
                funding_fee_rate: None,
                tlc_expiry_delta: None,
                tlc_min_value: None,
                tlc_fee_proportional_millionths: None,
                max_tlc_value_in_flight: None,
                max_tlc_number_in_flight: None,
            }],
        )
        .await
    {
        Ok(_) => panic!("tenant token must not call open_channel"),
        Err(error) => error,
    };
    assert!(
        open_channel_error.to_string().contains("Unauthorized"),
        "open_channel should be unauthorized for tenant tokens, got {open_channel_error}"
    );

    let invoice_preimage = crate::fiber_types::Hash256::from([0x42; 32]);
    let invoice_hash = crate::fiber_types::HashAlgorithm::CkbHash.hash(invoice_preimage);
    let invoice: fiber_json_types::InvoiceResult = tenant_client
        .request(
            "new_invoice",
            rpc_params![fiber_json_types::NewInvoiceParams {
                amount: 1_000,
                description: Some("tenant-scoped RPC invoice".to_string()),
                currency: fiber_json_types::Currency::Fibd,
                payment_preimage: None,
                payment_hash: Some(crate::fiber_types::Hash256::from(invoice_hash).into()),
                expiry: Some(60 * 60),
                fallback_address: None,
                final_expiry_delta: None,
                udt_type_script: None,
                hash_algorithm: None,
                allow_mpp: None,
                allow_trampoline_routing: Some(true),
            }],
        )
        .await
        .expect("create hosted invoice through tenant-scoped new_invoice");

    let missing_channel = crate::fiber_types::Hash256::from([0x11; 32]);
    let signing_status_error = match tenant_client
        .request::<fiber_json_types::GetChannelSigningStatusResult, _>(
            "get_channel_signing_status",
            rpc_params![fiber_json_types::GetChannelSigningStatusParams {
                channel_id: missing_channel.into(),
            }],
        )
        .await
    {
        Ok(_) => panic!("unknown tenant channel must not have signing status"),
        Err(error) => error,
    };
    assert!(
        signing_status_error.to_string().contains("not found"),
        "allowlisted signing RPC should reach the tenant handler, got {signing_status_error}"
    );

    let decoded = crate::invoice::CkbInvoice::from_str(&invoice.invoice_address)
        .expect("decode hosted invoice");
    let expected_tenant_pubkey: secp256k1::PublicKey = expected_tenant.tenant_pubkey.into();
    assert_eq!(decoded.payee_pub_key(), Some(&expected_tenant_pubkey));
    assert_eq!(
        decoded.trampoline_route_hint(),
        Some(&secp256k1::PublicKey::from(public_t.pubkey))
    );
    let payment_hash = decoded.payment_hash();
    let registration = public_t
        .store
        .namespaced(NodeNamespace::lsp_metadata())
        .get_lsp_invoice(&expected_tenant.tenant_pubkey, payment_hash)
        .expect("read hosted invoice registration")
        .expect("tenant new_invoice should register the hosted invoice");
    assert_eq!(registration.tenant_id, tenant_id);
    assert_eq!(registration.invoice.to_string(), invoice.invoice_address);
    assert_eq!(registration.hint.payload.lsp_node_id, public_t.pubkey);
    assert_eq!(registration.hint.payload.payment_hash, *payment_hash);
    assert_eq!(
        registration.hint.payload.buffer_duration_ms,
        BUFFER_DURATION_MS / 2
    );

    let tenant_invoice: fiber_json_types::GetInvoiceResult = tenant_client
        .request(
            "get_invoice",
            rpc_params![fiber_json_types::InvoiceParams {
                payment_hash: (*payment_hash).into(),
            }],
        )
        .await
        .expect("read tenant invoice from its namespace");
    assert_eq!(tenant_invoice.invoice_address, invoice.invoice_address);
    if public_client
        .request::<fiber_json_types::GetInvoiceResult, _>(
            "get_invoice",
            rpc_params![fiber_json_types::InvoiceParams {
                payment_hash: (*payment_hash).into(),
            }],
        )
        .await
        .is_ok()
    {
        panic!("public node must not see a tenant invoice");
    }

    // The method must reach the tenant actor, but cannot settle the public namespace.
    let settle = || fiber_json_types::SettleInvoiceParams {
        payment_hash: (*payment_hash).into(),
        payment_preimage: invoice_preimage.into(),
    };
    let own_error = tenant_client
        .request::<fiber_json_types::SettleInvoiceResult, _>(
            "settle_invoice",
            rpc_params![settle()],
        )
        .await
        .expect_err("unreceived tenant invoice must stay open");
    assert!(
        own_error.to_string().contains("Invoice is still open"),
        "{own_error}"
    );
    let public_error = public_client
        .request::<fiber_json_types::SettleInvoiceResult, _>(
            "settle_invoice",
            rpc_params![settle()],
        )
        .await
        .expect_err("public actor must not see tenant invoice");
    assert!(
        public_error.to_string().contains("Invoice not found"),
        "{public_error}"
    );

    let public_preimage = crate::fiber_types::Hash256::from([0x43; 32]);
    let public_hash = crate::fiber_types::Hash256::from(
        crate::fiber_types::HashAlgorithm::CkbHash.hash(public_preimage),
    );
    let _: fiber_json_types::InvoiceResult = public_client
        .request(
            "new_invoice",
            rpc_params![fiber_json_types::NewInvoiceParams {
                amount: 1_000,
                currency: fiber_json_types::Currency::Fibd,
                payment_hash: Some(public_hash.into()),
                ..Default::default()
            }],
        )
        .await
        .expect("create public hold invoice");
    let tenant_error = tenant_client
        .request::<fiber_json_types::SettleInvoiceResult, _>(
            "settle_invoice",
            rpc_params![fiber_json_types::SettleInvoiceParams {
                payment_hash: public_hash.into(),
                payment_preimage: public_preimage.into(),
            }],
        )
        .await
        .expect_err("tenant actor must not see public invoice");
    assert!(
        tenant_error.to_string().contains("Invoice not found"),
        "{tenant_error}"
    );

    rpc_handle
        .stop()
        .expect("stop authenticated LSP RPC server");
    rpc_handle.stopped().await;
    lsp_actor.stop(Some("integration test complete".to_string()));
}

#[tokio::test]
async fn hosted_payment_buffers_offline_private_channel_and_resumes_via_rpc() {
    init_tracing();

    // Keep the payer connected only to Public T. U is reachable solely through
    // the private T-U channel, matching the hosted LSP topology.
    let mut payer = NetworkNode::new_with_node_name("lsp-payer").await;
    let mut public_t = NetworkNode::new_with_node_name("lsp-public-t").await;
    payer.connect_to(&mut public_t).await;
    let root_signer = test_root_signer_for_name(TENANT_ID);
    let tenant_id = TenantId::from_root_signer_pubkey(&root_signer.pubkey());
    let mut tenant = NetworkNode::new_with_config(
        NetworkNodeConfig::builder()
            .node_name(Some("lsp-tenant-u1".to_owned()))
            .build()
            .with_store(
                public_t
                    .store
                    .namespaced(NodeNamespace::hosted_tenant(tenant_id.as_str())),
            ),
    )
    .await;
    connect_in_process(&public_t, &tenant).await;
    let replacement = ractor::call_t!(
        public_t.network_actor,
        |reply| NetworkActorMessage::new_command(FiberActorCommand::RegisterInProcessPeer {
            pubkey: tenant.pubkey,
            actor: crate::fiber::FiberActorRef::from_network(&payer.network_actor),
            features: crate::fiber::config::FiberConfig::default().gen_node_features(),
            reply,
        },),
        5_000
    )
    .expect("in-process replacement reply");
    assert_eq!(
        replacement.unwrap_err(),
        format!(
            "in-process peer {:?} is already owned by another actor",
            tenant.pubkey
        )
    );

    let root = tempdir().expect("temporary LSP directory");
    let config = lsp_config(root.path().join("lsp"));
    let lsp_store = public_t.store.namespaced(NodeNamespace::lsp_metadata());
    let starts = Arc::new(AtomicUsize::new(0));
    let tenant_record = HostedTenantRecord {
        tenant_id: tenant_id.clone(),
        root_signer_pubkey: Some(root_signer.pubkey()),
        tenant_pubkey: tenant.pubkey,
        created_at: crate::now_timestamp_as_millis_u64(),
        token_epoch: 0,
    };
    let runtime_factory = Arc::new(ExistingRuntimeFactory::single(
        tenant_record,
        tenant.network_actor.clone(),
        None,
        starts.clone(),
    ));
    let root_actor = get_test_root_actor().await;
    let lsp_actor = Actor::spawn_linked(
        None,
        LspService,
        LspServiceArgs {
            config,
            public_node_id: public_t.pubkey,
            public_network_actor: public_t.network_actor.clone(),
            store: lsp_store,
            runtime_factory,
            signing_key: public_t.private_key.clone(),
            token_issuer: super::test_token_issuer(),
            watchtower_store: public_t.store.clone(),
            signing_events: public_t.signing_events.clone(),
        },
        root_actor.get_cell(),
    )
    .await
    .expect("start LSP service")
    .0;
    public_t
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            PublicNetworkCommand::SetDeliveryPort(crate::lsp::LspDeliveryPort::new(
                lsp_actor.clone(),
                public_t.store.clone(),
            )),
        ))
        .expect("attach LSP service to Public T");

    let mut rpc_config = gen_rpc_config();
    rpc_config.enabled_modules = vec!["lsp".to_string()];
    let crate::rpc::server::RpcServer {
        handle: rpc_handle,
        http_address: rpc_addr,
        ..
    } = start_rpc(
        rpc_config,
        None,
        None,
        None,
        None,
        Some(lsp_actor.clone()),
        public_t.store.clone(),
        None,
        None,
        root_actor.get_cell(),
        None,
        Default::default(),
        #[cfg(debug_assertions)]
        None,
        #[cfg(debug_assertions)]
        None,
    )
    .await
    .expect("start LSP RPC server");
    let client = HttpClientBuilder::default()
        .build(format!("http://{rpc_addr}"))
        .expect("build LSP RPC client");

    let status: LspServiceStatus = client
        .request("lsp_get_status", rpc_params![])
        .await
        .expect("get LSP status");
    assert_eq!(status.public_node_id, public_t.pubkey.into());
    assert_eq!(status.registered_tenants, 0);
    assert_eq!(status.active_tenants, 0);

    register_authenticated_network_tenant(&lsp_actor, public_t.pubkey, &root_signer).await;
    let registered: ListLspTenantsResult = client
        .request("lsp_list_tenants", rpc_params![])
        .await
        .expect("list registered hosted tenant");
    let registered = registered.tenants.first().expect("registered tenant");
    assert_eq!(registered.invoice_pubkey, tenant.pubkey.into());
    assert!(registered.channels.is_empty());
    assert!(matches!(
        registered.runtime_status,
        LspTenantRuntimeStatus::Cold
    ));
    assert!(registered.channels.iter().all(|channel| !channel.online));

    establish_channel_between_nodes(
        &mut payer,
        &mut public_t,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    let (private_channel_id, _) = establish_channel_between_nodes(
        &mut public_t,
        &mut tenant,
        ChannelParameters {
            public: false,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    wait_until_node_supports_trampoline_routing(&payer, &public_t).await;
    // The tenant runtime is still Cold here (`starts == 0`), so the channel binding is
    // persisted while `online` remains false until the tenant is activated.
    wait_until_async_timeout(|| async {
        let result: ListLspTenantsResult = client
            .request("lsp_list_tenants", rpc_params![])
            .await
            .expect("list hosted tenants");
        result.tenants.iter().any(|t| {
            t.tenant_id == tenant_id.as_str()
                && t.channels
                    .iter()
                    .any(|ch| ch.channel_id == private_channel_id.into())
        })
    })
    .await;
    let tenants: ListLspTenantsResult = client
        .request("lsp_list_tenants", rpc_params![])
        .await
        .expect("list hosted tenant after channel binding");
    assert_eq!(
        tenants.tenants[0].channels[0].channel_id,
        private_channel_id.into()
    );

    let amount = 1_000;
    let preimage = gen_rand_sha256_hash();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(amount))
        .payment_preimage(preimage)
        .payee_pub_key(tenant.pubkey.into())
        .expiry_time(Duration::from_secs(60 * 60))
        .trampoline_route_hint(public_t.pubkey.into())
        .build_with_sign(|message| SECP256K1.sign_ecdsa_recoverable(message, &tenant.private_key.0))
        .expect("build hosted invoice");
    tenant.insert_invoice(invoice.clone(), Some(preimage));
    let payment_hash = *invoice.payment_hash();

    let registration = ractor::call!(lsp_actor, |reply| LspServiceMessage::RegisterInvoice {
        tenant_id: tenant_id.clone(),
        invoice: invoice.clone(),
        buffer_duration_ms: Some(BUFFER_DURATION_MS),
        reply,
    })
    .expect("register hosted invoice reply")
    .expect("register hosted invoice");
    assert_eq!(registration.tenant_id, tenant_id);
    assert_eq!(registration.hint.payload.lsp_node_id, public_t.pubkey);
    assert_eq!(registration.hint.payload.payment_hash, payment_hash);
    assert_eq!(
        registration.hint.payload.buffer_duration_ms,
        BUFFER_DURATION_MS
    );

    let stored_registration = public_t
        .store
        .namespaced(NodeNamespace::lsp_metadata())
        .get_lsp_invoice(&tenant.pubkey, &payment_hash)
        .expect("read hosted invoice registration")
        .expect("hosted invoice should be persisted");
    assert_eq!(stored_registration, registration);

    disconnect_in_process(&public_t, &tenant);
    public_t
        .expect_event(|event| {
            matches!(event, NetworkServiceEvent::ChannelOffline(pubkey, channel_id, _) if pubkey == &tenant.pubkey && channel_id == &private_channel_id)
        })
        .await;
    tenant
        .expect_event(|event| {
            matches!(event, NetworkServiceEvent::ChannelOffline(pubkey, channel_id, _) if pubkey == &public_t.pubkey && channel_id == &private_channel_id)
        })
        .await;
    wait_for_tenant_channel(&client, &tenant_id, false).await;

    let response = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(500),
            ..Default::default()
        })
        .await
        .expect("start hosted payment");
    assert_eq!(response.payment_hash, payment_hash);
    let deferred =
        wait_for_delivery_status(&client, payment_hash, LspPaymentDeliveryStatus::Deferred).await;
    assert_eq!(deferred.tenant_id, tenant_id.as_str());
    assert_eq!(deferred.private_channel_id, private_channel_id.into());
    assert!(deferred.buffer_deadline > crate::now_timestamp_as_millis_u64());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(starts.load(Ordering::Relaxed), 0);

    let ensured: crate::rpc::lsp::LspTenantStatus = client
        .request(
            "lsp_ensure_tenant",
            rpc_params![LspTenantParams {
                tenant_id: tenant_id.as_str().to_string(),
            }],
        )
        .await
        .expect("activate hosted tenant after signer reconnect");
    assert!(matches!(
        ensured.runtime_status,
        LspTenantRuntimeStatus::Active
    ));
    wait_until_async_timeout(|| async { starts.load(Ordering::Relaxed) == 1 }).await;

    let tenants: ListLspTenantsResult = client
        .request("lsp_list_tenants", rpc_params![])
        .await
        .expect("list active hosted tenant");
    assert!(matches!(
        tenants.tenants[0].runtime_status,
        LspTenantRuntimeStatus::Active
    ));
    assert!(tenants.tenants[0]
        .channels
        .iter()
        .all(|channel| !channel.online));

    connect_in_process(&public_t, &tenant).await;
    public_t
        .expect_event(|event| {
            matches!(event, NetworkServiceEvent::ChannelOnline(pubkey, channel_id, _) if pubkey == &tenant.pubkey && channel_id == &private_channel_id)
        })
        .await;
    tenant
        .expect_event(|event| {
            matches!(event, NetworkServiceEvent::ChannelOnline(pubkey, channel_id, _) if pubkey == &public_t.pubkey && channel_id == &private_channel_id)
        })
        .await;
    wait_for_tenant_channel(&client, &tenant_id, true).await;

    payer.wait_until_success(payment_hash).await;
    wait_for_delivery_status(&client, payment_hash, LspPaymentDeliveryStatus::Succeeded).await;
    wait_until_async_timeout(|| async {
        tenant.get_invoice_status(&payment_hash) == Some(CkbInvoiceStatus::Paid)
    })
    .await;

    rpc_handle.stop().expect("stop LSP RPC server");
    rpc_handle.stopped().await;
    lsp_actor.stop(Some("integration test complete".to_string()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hosted_tenant_new_invoice_rejects_mpp_before_registration() {
    init_tracing();

    let network = create_lsp_test_network(
        &[((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT), true)],
        2,
        &[((0, TENANT_ID), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT))],
    )
    .await;
    let public_t = &network.nodes[0];
    let tenant = network.tenant(0, TENANT_ID);
    let rejected_payment_hash = gen_rand_sha256_hash();
    let error = tenant
        .client
        .request::<fiber_json_types::InvoiceResult, _>(
            "new_invoice",
            rpc_params![fiber_json_types::NewInvoiceParams {
                amount: 1_000_000,
                description: Some("hosted incoming MPP rejection".to_string()),
                currency: fiber_json_types::Currency::Fibd,
                payment_preimage: None,
                payment_hash: Some(rejected_payment_hash.into()),
                expiry: Some(60 * 60),
                fallback_address: None,
                final_expiry_delta: None,
                udt_type_script: None,
                hash_algorithm: None,
                allow_mpp: Some(true),
                allow_trampoline_routing: Some(true),
            }],
        )
        .await
        .expect_err("hosted tenant must not create an MPP invoice");
    assert!(
        error
            .to_string()
            .contains("hosted tenant invoices do not support MPP"),
        "unexpected hosted MPP invoice error: {error}"
    );
    assert_eq!(tenant.node.get_invoice_status(&rejected_payment_hash), None);
    assert!(public_t
        .store
        .namespaced(NodeNamespace::lsp_metadata())
        .get_lsp_invoice(&tenant.node.pubkey, &rejected_payment_hash)
        .expect("read rejected hosted invoice registration")
        .is_none());

    let accepted_payment_hash = gen_rand_sha256_hash();
    let invoice: fiber_json_types::InvoiceResult = tenant
        .client
        .request(
            "new_invoice",
            rpc_params![fiber_json_types::NewInvoiceParams {
                amount: 1_000_000,
                description: Some("hosted single-part invoice".to_string()),
                currency: fiber_json_types::Currency::Fibd,
                payment_preimage: None,
                payment_hash: Some(accepted_payment_hash.into()),
                expiry: Some(60 * 60),
                fallback_address: None,
                final_expiry_delta: None,
                udt_type_script: None,
                hash_algorithm: None,
                allow_mpp: Some(false),
                allow_trampoline_routing: Some(true),
            }],
        )
        .await
        .expect("create hosted single-part invoice");
    assert_eq!(
        invoice.invoice.data.payment_hash,
        accepted_payment_hash.into()
    );
    assert_eq!(
        tenant.node.get_invoice_status(&accepted_payment_hash),
        Some(CkbInvoiceStatus::Open)
    );
    assert!(public_t
        .store
        .namespaced(NodeNamespace::lsp_metadata())
        .get_lsp_invoice(&tenant.node.pubkey, &accepted_payment_hash)
        .expect("read accepted hosted invoice registration")
        .is_some());

    network.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hosted_tenant_new_invoice_validation_failure_does_not_consume_payment_hash_and_partial_registration_is_retryable(
) {
    init_tracing();

    let network = create_lsp_test_network(
        &[((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT), true)],
        2,
        &[((0, TENANT_ID), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT))],
    )
    .await;
    let public_t = &network.nodes[0];
    let lsp = network.lsp(0);
    let tenant = network.tenant(0, TENANT_ID);

    // 1. Missing expiry is rejected before inserting into the tenant store, so
    //    retrying with the same payment_hash and a valid expiry succeeds.
    let payment_hash = gen_rand_sha256_hash();
    let missing_expiry_err = tenant
        .client
        .request::<fiber_json_types::InvoiceResult, _>(
            "new_invoice",
            rpc_params![fiber_json_types::NewInvoiceParams {
                amount: 1_000_000,
                description: Some("hosted invoice missing expiry".to_string()),
                currency: fiber_json_types::Currency::Fibd,
                payment_preimage: None,
                payment_hash: Some(payment_hash.into()),
                expiry: None,
                fallback_address: None,
                final_expiry_delta: None,
                udt_type_script: None,
                hash_algorithm: None,
                allow_mpp: None,
                allow_trampoline_routing: Some(true),
            }],
        )
        .await
        .expect_err("hosted invoice without finite expiry must fail");
    assert!(
        missing_expiry_err
            .to_string()
            .contains("hosted invoice must have a finite expiry"),
        "unexpected missing-expiry error: {missing_expiry_err}"
    );
    assert_eq!(tenant.node.get_invoice_status(&payment_hash), None);
    assert!(public_t
        .store
        .namespaced(NodeNamespace::lsp_metadata())
        .get_lsp_invoice(&tenant.node.pubkey, &payment_hash)
        .expect("read rejected hosted invoice registration")
        .is_none());

    let zero_expiry_err = tenant
        .client
        .request::<fiber_json_types::InvoiceResult, _>(
            "new_invoice",
            rpc_params![fiber_json_types::NewInvoiceParams {
                amount: 1_000_000,
                description: Some("hosted invoice zero expiry".to_string()),
                currency: fiber_json_types::Currency::Fibd,
                payment_preimage: None,
                payment_hash: Some(payment_hash.into()),
                expiry: Some(0),
                fallback_address: None,
                final_expiry_delta: None,
                udt_type_script: None,
                hash_algorithm: None,
                allow_mpp: None,
                allow_trampoline_routing: Some(true),
            }],
        )
        .await
        .expect_err("hosted invoice with zero expiry must fail");
    assert!(
        zero_expiry_err
            .to_string()
            .contains("hosted invoice has already expired"),
        "unexpected zero-expiry error: {zero_expiry_err}"
    );
    assert_eq!(tenant.node.get_invoice_status(&payment_hash), None);
    assert!(public_t
        .store
        .namespaced(NodeNamespace::lsp_metadata())
        .get_lsp_invoice(&tenant.node.pubkey, &payment_hash)
        .expect("read zero-expiry hosted invoice registration")
        .is_none());

    let retry_params = fiber_json_types::NewInvoiceParams {
        amount: 1_000_000,
        description: Some("hosted invoice valid retry".to_string()),
        currency: fiber_json_types::Currency::Fibd,
        payment_preimage: None,
        payment_hash: Some(payment_hash.into()),
        expiry: Some(60 * 60),
        fallback_address: None,
        final_expiry_delta: None,
        udt_type_script: None,
        hash_algorithm: None,
        allow_mpp: None,
        allow_trampoline_routing: Some(true),
    };
    let created: fiber_json_types::InvoiceResult = tenant
        .client
        .request("new_invoice", rpc_params![retry_params.clone()])
        .await
        .expect("retrying the same payment hash with a finite expiry must succeed");
    assert_eq!(created.invoice.data.payment_hash, payment_hash.into());
    assert_eq!(
        tenant.node.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Open)
    );
    let stored_reg = public_t
        .store
        .namespaced(NodeNamespace::lsp_metadata())
        .get_lsp_invoice(&tenant.node.pubkey, &payment_hash)
        .expect("read registered hosted invoice")
        .expect("hosted invoice should be in LSP registry");
    assert_eq!(stored_reg.invoice.to_string(), created.invoice_address);

    // 2. A duplicate call for an already-completed invoice is still rejected.
    let duplicate_err = tenant
        .client
        .request::<fiber_json_types::InvoiceResult, _>("new_invoice", rpc_params![retry_params])
        .await
        .expect_err("duplicate hosted invoice must still be rejected");
    assert!(
        duplicate_err.to_string().contains("invoice already exists"),
        "unexpected duplicate error: {duplicate_err}"
    );

    // 3. Partial registration (persisted in LSP registry, missing from tenant
    //    store) recovers cleanly on retry with matching terms while still
    //    rejecting conflicting terms and subsequent duplicates.
    let partial_hash = gen_rand_sha256_hash();
    let partial_invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(1_000_000))
        .payment_hash(partial_hash)
        .description("partial hosted invoice".to_string())
        .expiry_time(Duration::from_secs(60 * 60))
        .allow_trampoline_routing(true)
        .trampoline_route_hint(public_t.pubkey.into())
        .final_expiry_delta(crate::fiber::config::MIN_TLC_EXPIRY_DELTA)
        .payee_pub_key(tenant.node.pubkey.into())
        .build_with_sign(|message| {
            SECP256K1.sign_ecdsa_recoverable(message, &tenant.node.private_key.0)
        })
        .expect("build partial hosted invoice");
    let pre_registered = ractor::call!(lsp.actor, |reply| LspServiceMessage::RegisterInvoice {
        tenant_id: tenant.tenant_id.clone(),
        invoice: partial_invoice.clone(),
        buffer_duration_ms: None,
        reply,
    })
    .expect("register partial invoice reply")
    .expect("pre-register partial invoice in LSP");
    assert_eq!(tenant.node.get_invoice_status(&partial_hash), None);

    tokio::time::sleep(Duration::from_millis(2)).await;

    let mismatch_err = tenant
        .client
        .request::<fiber_json_types::InvoiceResult, _>(
            "new_invoice",
            rpc_params![fiber_json_types::NewInvoiceParams {
                amount: 2_000_000,
                description: Some("partial hosted invoice".to_string()),
                currency: fiber_json_types::Currency::Fibd,
                payment_preimage: None,
                payment_hash: Some(partial_hash.into()),
                expiry: Some(60 * 60),
                fallback_address: None,
                final_expiry_delta: None,
                udt_type_script: None,
                hash_algorithm: None,
                allow_mpp: None,
                allow_trampoline_routing: Some(true),
            }],
        )
        .await
        .expect_err("partial registration retry with conflicting terms must fail");
    assert!(
        mismatch_err
            .to_string()
            .contains("payment hash is already registered to another hosted invoice"),
        "unexpected mismatch error: {mismatch_err}"
    );
    assert_eq!(tenant.node.get_invoice_status(&partial_hash), None);

    let partial_retry_params = fiber_json_types::NewInvoiceParams {
        amount: 1_000_000,
        description: Some("partial hosted invoice".to_string()),
        currency: fiber_json_types::Currency::Fibd,
        payment_preimage: None,
        payment_hash: Some(partial_hash.into()),
        expiry: Some(60 * 60),
        fallback_address: None,
        final_expiry_delta: None,
        udt_type_script: None,
        hash_algorithm: None,
        allow_mpp: None,
        allow_trampoline_routing: Some(true),
    };
    let recovered: fiber_json_types::InvoiceResult = tenant
        .client
        .request("new_invoice", rpc_params![partial_retry_params.clone()])
        .await
        .expect("retrying partial registration with matching terms must recover");
    assert_eq!(
        recovered.invoice_address,
        pre_registered.invoice.to_string()
    );
    assert_eq!(
        tenant.node.get_invoice_status(&partial_hash),
        Some(CkbInvoiceStatus::Open)
    );
    let stored_partial_reg = public_t
        .store
        .namespaced(NodeNamespace::lsp_metadata())
        .get_lsp_invoice(&tenant.node.pubkey, &partial_hash)
        .expect("read recovered hosted invoice registration")
        .expect("recovered hosted invoice should stay in LSP registry");
    assert_eq!(stored_partial_reg, pre_registered);

    let post_recovery_dup = tenant
        .client
        .request::<fiber_json_types::InvoiceResult, _>(
            "new_invoice",
            rpc_params![partial_retry_params],
        )
        .await
        .expect_err("duplicate after recovery must be rejected");
    assert!(
        post_recovery_dup
            .to_string()
            .contains("invoice already exists"),
        "unexpected post-recovery duplicate error: {post_recovery_dup}"
    );

    network.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hosted_invoice_rejects_second_payer_without_settling_first() {
    init_tracing();

    // P1 --\
    //        Public T -private- Hosted U
    // P2 --/
    //
    // Both payers use the same single-part invoice. Public T must reject the
    // second execution without changing the first buffered upstream TLC.
    let network = create_lsp_test_network(
        &[
            ((1, 0), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT), true),
            ((2, 0), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT), true),
        ],
        3,
        &[((0, TENANT_ID), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT))],
    )
    .await;
    let public_t = &network.nodes[0];
    let payer_1 = &network.nodes[1];
    let payer_2 = &network.nodes[2];
    let tenant = network.tenant(0, TENANT_ID);
    wait_until_node_supports_trampoline_routing(payer_1, public_t).await;
    wait_until_node_supports_trampoline_routing(payer_2, public_t).await;

    let payment_preimage = gen_rand_sha256_hash();
    let invoice: fiber_json_types::InvoiceResult = tenant
        .client
        .request(
            "new_invoice",
            rpc_params![fiber_json_types::NewInvoiceParams {
                amount: 1_000_000,
                description: Some("hosted duplicate payment rejection".to_string()),
                currency: fiber_json_types::Currency::Fibd,
                payment_preimage: Some(payment_preimage.into()),
                payment_hash: None,
                expiry: Some(60 * 60),
                fallback_address: None,
                final_expiry_delta: None,
                udt_type_script: None,
                hash_algorithm: None,
                allow_mpp: Some(false),
                allow_trampoline_routing: Some(true),
            }],
        )
        .await
        .expect("create hosted single-part invoice");
    let invoice = crate::invoice::CkbInvoice::from_str(&invoice.invoice_address)
        .expect("decode hosted single-part invoice");
    let payment_hash = *invoice.payment_hash();

    disconnect_in_process(public_t, &tenant.node);
    wait_for_tenant_channel(&network.lsp(0).client, &tenant.tenant_id, false).await;

    let payment = SendPaymentCommand {
        invoice: Some(invoice.to_string()),
        max_fee_amount: Some(100_000),
        trampoline_hops: Some(vec![public_t.pubkey]),
        ..Default::default()
    };
    payer_1
        .send_payment(payment.clone())
        .await
        .expect("start first hosted payment");
    let first = wait_for_delivery_status(
        &network.lsp(0).client,
        payment_hash,
        LspPaymentDeliveryStatus::Deferred,
    )
    .await;
    let first_channel_id: crate::fiber_types::Hash256 = first.incoming_channel_id.into();
    let first_tlc_id = first.incoming_tlc_id;
    let first_upstream = public_t
        .get_channel_actor_state(first_channel_id)
        .tlc_state
        .get(&TLCId::Received(first_tlc_id))
        .cloned()
        .expect("first upstream TLC remains on Public T");
    assert!(first_upstream.removed_reason.is_none());
    assert_eq!(
        payer_1.get_payment_status(payment_hash).await,
        PaymentStatus::Inflight
    );

    payer_2
        .send_payment(payment)
        .await
        .expect("start duplicate hosted payment");
    payer_2.wait_until_failed(payment_hash).await;
    let second = payer_2
        .get_payment_session(payment_hash)
        .expect("second payer payment session");
    let second_attempt = second
        .attempts()
        .next()
        .cloned()
        .expect("second payer attempted the hosted payment");
    let second_upstream = payer_2
        .get_channel_actor_state(network.channel_ids[1])
        .tlc_state
        .offered_tlcs
        .tlcs
        .iter()
        .find(|tlc| tlc.payment_hash == payment_hash)
        .cloned()
        .expect("second upstream TLC remains in channel history");
    let RemoveTlcReason::RemoveTlcFail(packet) = second_upstream
        .removed_reason
        .expect("second upstream TLC is deterministically failed")
    else {
        panic!("second upstream TLC must not be fulfilled");
    };
    let failure = packet
        .decode(
            &second_attempt.session_key,
            second_attempt.hops_public_keys(),
        )
        .expect("decode second upstream TLC failure");
    assert_eq!(failure.error.error_code, TlcErrorCode::TemporaryNodeFailure);

    let deliveries = public_t
        .store
        .namespaced(NodeNamespace::lsp_metadata())
        .list_lsp_payment_deliveries_by_payment_hash(&payment_hash)
        .expect("list hosted payment deliveries");
    assert_eq!(
        deliveries.len(),
        1,
        "the rejected duplicate must not be persisted"
    );
    assert_eq!(deliveries[0].key().incoming_channel_id, first_channel_id);
    assert_eq!(deliveries[0].key().incoming_tlc_id, first_tlc_id);
    assert!(matches!(
        deliveries[0].status,
        crate::lsp::LspPaymentDeliveryStatus::Deferred
    ));
    let first_upstream = public_t
        .get_channel_actor_state(first_channel_id)
        .tlc_state
        .get(&TLCId::Received(first_tlc_id))
        .cloned()
        .expect("first upstream TLC survives duplicate rejection");
    assert!(first_upstream.removed_reason.is_none());
    assert_eq!(
        payer_1.get_payment_status(payment_hash).await,
        PaymentStatus::Inflight
    );

    network.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hosted_tenant_pays_ordinary_node_through_lsp_with_mpp() {
    init_tracing();

    // Hosted U reaches the network only through its private channel to Public T.
    // Neither T -> receiver channel can carry the full payment, so Public T must
    // split the downstream trampoline payment across both channels.
    let network = create_lsp_test_network(
        &[
            (
                (0, 1),
                (MIN_RESERVED_CKB + 1_000_000_000, MIN_RESERVED_CKB),
                false,
            ),
            (
                (0, 1),
                (MIN_RESERVED_CKB + 1_000_000_000, MIN_RESERVED_CKB),
                false,
            ),
        ],
        2,
        &[
            ((0, TENANT_ID), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((0, "u2"), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
    )
    .await;
    assert_eq!(network.tenants.len(), 2);
    assert_ne!(
        network.tenant(0, TENANT_ID).private_channel_id,
        network.tenant(0, "u2").private_channel_id
    );
    tokio::time::sleep(Duration::from_secs(2)).await;

    let public_t = &network.nodes[0];
    let tenant = network.tenant(0, TENANT_ID);
    let receiver = &network.nodes[1];
    let amount = 1_500_000_000;
    let preimage = gen_rand_sha256_hash();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(amount))
        .payment_preimage(preimage)
        .allow_trampoline_routing(true)
        .allow_mpp(true)
        .payee_pub_key(receiver.pubkey.into())
        .description("hosted tenant trampoline MPP".to_string())
        .payment_secret(gen_rand_sha256_hash())
        .build_with_sign(|message| {
            SECP256K1.sign_ecdsa_recoverable(message, &receiver.private_key.0)
        })
        .expect("build receiver invoice");
    receiver.insert_invoice(invoice.clone(), Some(preimage));
    let payment_hash = *invoice.payment_hash();

    let response = network
        .send_payment(
            0,
            TENANT_ID,
            SendPaymentCommand {
                invoice: Some(invoice.to_string()),
                max_fee_amount: Some(2_000_000),
                trampoline_hops: Some(vec![public_t.pubkey]),
                ..Default::default()
            },
        )
        .await
        .expect("send hosted tenant payment through LSP RPC");
    assert_eq!(response.payment_hash, payment_hash.into());

    tenant.node.wait_until_success(payment_hash).await;
    wait_until_async_timeout(|| async {
        receiver.get_invoice_status(&payment_hash) == Some(CkbInvoiceStatus::Paid)
    })
    .await;

    let public_t_payment = public_t.get_payment_result(payment_hash).await;
    assert_eq!(public_t_payment.routers.len(), 2);
    let used_channels = public_t
        .routers_used_channels(&public_t_payment.routers, &network.channel_ids)
        .await;
    assert_eq!(used_channels.len(), 2);
    assert_eq!(
        public_t_payment
            .routers
            .iter()
            .map(|route| route.receiver_amount())
            .sum::<u128>(),
        amount
    );
    assert!(public_t
        .store
        .namespaced(NodeNamespace::lsp_metadata())
        .get_lsp_invoice(&receiver.pubkey, &payment_hash)
        .expect("read LSP invoice registrations")
        .is_none());

    network.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn public_lsp_pays_own_online_tenant_with_invoice_hint() {
    init_tracing();

    let network = create_lsp_test_network(
        &[((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT), true)],
        2,
        &[((0, "u1"), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT))],
    )
    .await;
    let public_t = &network.nodes[0];
    let tenant = network.tenant(0, "u1");
    let preimage = gen_rand_sha256_hash();
    let invoice: fiber_json_types::InvoiceResult = tenant
        .client
        .request(
            "new_invoice",
            rpc_params![fiber_json_types::NewInvoiceParams {
                amount: 1_000_000,
                description: Some("public LSP pays hosted tenant".to_string()),
                currency: fiber_json_types::Currency::Fibd,
                payment_preimage: Some(preimage.into()),
                payment_hash: None,
                expiry: Some(60 * 60),
                fallback_address: None,
                final_expiry_delta: None,
                udt_type_script: None,
                hash_algorithm: None,
                allow_mpp: None,
                allow_trampoline_routing: Some(true),
            }],
        )
        .await
        .expect("create hosted invoice");
    let decoded = crate::invoice::CkbInvoice::from_str(&invoice.invoice_address)
        .expect("decode hosted invoice");
    assert_eq!(
        decoded.trampoline_route_hint(),
        Some(&secp256k1::PublicKey::from(public_t.pubkey))
    );
    let payment_hash = *decoded.payment_hash();

    public_t
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.invoice_address.clone()),
            max_fee_amount: Some(100_000),
            ..Default::default()
        })
        .await
        .expect("pay own tenant without an explicit trampoline hop");
    public_t.wait_until_success(payment_hash).await;
    wait_until_async_timeout(|| async {
        tenant.node.get_invoice_status(&payment_hash) == Some(CkbInvoiceStatus::Paid)
    })
    .await;

    // The local payment did not create a hosted delivery. The tenant invoice
    // is the only record that tells T not to accept a second payer's TLC.
    let payer = &network.nodes[1];
    wait_until_node_supports_trampoline_routing(payer, public_t).await;
    payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.invoice_address),
            max_fee_amount: Some(100_000),
            ..Default::default()
        })
        .await
        .expect("start a second payment through Public T");
    payer.wait_until_failed(payment_hash).await;
    assert_eq!(
        payer
            .get_payment_result(payment_hash)
            .await
            .failed_error_code,
        Some(TlcErrorCode::IncorrectOrUnknownPaymentDetails)
    );
    assert!(public_t
        .store
        .namespaced(NodeNamespace::lsp_metadata())
        .list_lsp_payment_deliveries_by_payment_hash(&payment_hash)
        .unwrap()
        .is_empty());

    network.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hosted_tenant_pays_hosted_tenant_across_two_lsps() {
    init_tracing();

    let payment_preimage = gen_rand_sha256_hash();
    let expected_payment_hash: crate::fiber_types::Hash256 = HashAlgorithm::CkbHash
        .hash(payment_preimage.as_ref())
        .into();

    // U1 -> LSP1 -> N2 -> N3 -> LSP2 -> U2
    let network = create_lsp_test_network(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT), true),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT), true),
            ((2, 3), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT), true),
        ],
        4,
        &[
            ((0, "u1"), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
            ((3, "u2"), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT)),
        ],
    )
    .await;
    assert_eq!(network.lsp_services.len(), 2);
    assert_eq!(network.tenant(0, "u1").lsp_node_index, 0);
    assert_eq!(network.tenant(3, "u2").lsp_node_index, 3);
    wait_until_node_supports_trampoline_routing(&network.nodes[0], &network.nodes[3]).await;
    wait_until_node_supports_trampoline_routing(&network.nodes[3], &network.nodes[0]).await;

    let invoice: fiber_json_types::InvoiceResult = network
        .tenant(3, "u2")
        .client
        .request(
            "new_invoice",
            rpc_params![fiber_json_types::NewInvoiceParams {
                amount: 1_000_000,
                description: Some("cross LSP hosted payment".to_string()),
                currency: fiber_json_types::Currency::Fibd,
                payment_preimage: None,
                payment_hash: Some(expected_payment_hash.into()),
                expiry: Some(60 * 60),
                fallback_address: None,
                final_expiry_delta: None,
                udt_type_script: None,
                hash_algorithm: None,
                allow_mpp: None,
                allow_trampoline_routing: Some(true),
            }],
        )
        .await
        .expect("create U2 hosted invoice with its tenant token");
    let decoded = crate::invoice::CkbInvoice::from_str(&invoice.invoice_address)
        .expect("decode U2 hosted invoice");
    assert_eq!(
        decoded.trampoline_route_hint(),
        Some(&secp256k1::PublicKey::from(network.nodes[3].pubkey))
    );
    let payment_hash = *decoded.payment_hash();
    assert_eq!(payment_hash, expected_payment_hash);
    assert_eq!(
        network
            .tenant(3, "u2")
            .node
            .get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Open),
        "U2 must persist the hosted invoice in its own store"
    );

    let response = network
        .send_payment(
            0,
            "u1",
            SendPaymentCommand {
                invoice: Some(invoice.invoice_address),
                max_fee_amount: Some(100_000),
                max_fee_rate: Some(1_000),
                ..Default::default()
            },
        )
        .await
        .expect("send U1 payment through LSP1 and LSP2");
    assert_eq!(response.payment_hash, payment_hash.into());

    wait_until_async_timeout(|| async {
        network
            .tenant(3, "u2")
            .node
            .get_invoice_status(&payment_hash)
            == Some(CkbInvoiceStatus::Received)
    })
    .await;
    network
        .tenant(3, "u2")
        .node
        .settle_invoice(&payment_hash, payment_preimage)
        .await
        .expect("settle U2 hosted hold invoice");
    network
        .tenant(0, "u1")
        .node
        .wait_until_success(payment_hash)
        .await;
    wait_until_async_timeout(|| async {
        network
            .tenant(3, "u2")
            .node
            .get_invoice_status(&payment_hash)
            == Some(CkbInvoiceStatus::Paid)
    })
    .await;
    let delivery = wait_for_delivery_status(
        &network.tenant_lsp(3, "u2").client,
        payment_hash,
        LspPaymentDeliveryStatus::Succeeded,
    )
    .await;
    assert_eq!(
        delivery.tenant_id,
        network.tenant(3, "u2").tenant_id.as_str()
    );
    assert_eq!(
        delivery.private_channel_id,
        network.tenant(3, "u2").private_channel_id.into()
    );

    let u1_payment = network
        .tenant(0, "u1")
        .node
        .get_payment_result(payment_hash)
        .await;
    assert_eq!(u1_payment.routers.len(), 1);
    let u1_used_channels = network
        .tenant(0, "u1")
        .node
        .routers_used_channels(
            &u1_payment.routers,
            &[network.tenant(0, "u1").private_channel_id],
        )
        .await;
    assert_eq!(u1_used_channels.len(), 1);

    let lsp1_payment = network.nodes[0].get_payment_result(payment_hash).await;
    assert_eq!(lsp1_payment.routers.len(), 1);
    let route_pubkeys = lsp1_payment.routers[0]
        .nodes
        .iter()
        .map(|hop| hop.pubkey)
        .collect::<Vec<_>>();
    assert!(route_pubkeys.contains(&network.nodes[1].pubkey));
    assert!(route_pubkeys.contains(&network.nodes[2].pubkey));
    assert!(route_pubkeys.contains(&network.nodes[3].pubkey));

    network.stop().await;
}

#[tokio::test]
async fn hosted_tenant_restart_resumes_persisted_inflight_payment() {
    use crate::fiber::graph::NetworkGraphStateStore;
    use crate::fiber::payment::SendPaymentDataBuilder;
    use crate::fiber_types::{AttemptStatus, PaymentHopData, PaymentSession};
    use crate::tests::gen_rand_fiber_public_key;

    init_tracing();

    let public_t = NetworkNode::new_with_node_name("lsp-payment-recovery-public-t").await;
    let root = tempdir().expect("temporary LSP directory");
    let config = lsp_config(root.path().join("lsp"));
    let ckb_config = CkbConfig {
        base_dir: Some(root.path().join("ckb")),
        rpc_url: "http://127.0.0.1:8114".to_string(),
        udt_whitelist: None,
        tx_tracing_polling_interval_ms: 4_000,
        funding_tx_shell_builder: None,
        ..Default::default()
    };
    let root_actor = get_test_root_actor().await;
    let runtime_factory = Arc::new(FiberTenantRuntimeFactory::new(
        public_t.signing_events.clone(),
        config.clone(),
        public_t.fiber_config.clone(),
        CkbRpcClient::new(&ckb_config),
        public_t.chain_actor.clone(),
        public_t.network_actor.clone(),
        public_t.store.clone(),
        root_actor.get_cell(),
        Script::default(),
    ));
    let root_signer = test_root_signer_for_name("payment-recovery-tenant");
    let tenant_id = TenantId::from_root_signer_pubkey(&root_signer.pubkey());
    let expected_tenant = runtime_factory
        .provision(&tenant_id)
        .expect("provision hosted tenant identity");

    let lsp_actor = Actor::spawn_linked(
        None,
        LspService,
        LspServiceArgs {
            config,
            public_node_id: public_t.pubkey,
            public_network_actor: public_t.network_actor.clone(),
            store: public_t.store.namespaced(NodeNamespace::lsp_metadata()),
            runtime_factory,
            signing_key: public_t.private_key.clone(),
            token_issuer: super::test_token_issuer(),
            watchtower_store: public_t.store.clone(),
            signing_events: public_t.signing_events.clone(),
        },
        root_actor.get_cell(),
    )
    .await
    .expect("start LSP service with production runtime factory")
    .0;

    let mut rpc_config = gen_rpc_config();
    rpc_config.enabled_modules = vec!["lsp".to_string()];
    let crate::rpc::server::RpcServer {
        handle: rpc_handle,
        http_address: rpc_addr,
        ..
    } = start_rpc(
        rpc_config,
        None,
        None,
        None,
        None,
        Some(lsp_actor.clone()),
        public_t.store.clone(),
        None,
        None,
        root_actor.get_cell(),
        None,
        public_t.signing_events.clone(),
        #[cfg(debug_assertions)]
        None,
        #[cfg(debug_assertions)]
        None,
    )
    .await
    .expect("start LSP RPC server");
    let client = HttpClientBuilder::default()
        .build(format!("http://{rpc_addr}"))
        .expect("build LSP RPC client");

    register_authenticated_network_tenant(&lsp_actor, public_t.pubkey, &root_signer).await;

    let ensured: crate::rpc::lsp::LspTenantStatus = client
        .request(
            "lsp_ensure_tenant",
            rpc_params![LspTenantParams {
                tenant_id: tenant_id.as_str().to_string(),
            }],
        )
        .await
        .expect("activate hosted tenant");
    assert!(matches!(
        ensured.runtime_status,
        LspTenantRuntimeStatus::Active
    ));
    let tenant_rpc_context = ractor::call_t!(
        lsp_actor,
        |reply| LspServiceMessage::GetTenantRpcContext(tenant_id.clone(), reply),
        5_000
    )
    .expect("get hosted tenant RPC context")
    .expect("hosted tenant RPC context");
    assert!(tenant_rpc_context
        .fiber_actor
        .get_name()
        .expect("hosted tenant actor name")
        .starts_with("HostedTenant "));
    drop(tenant_rpc_context);

    // Evict the hosted tenant so we can persist an in-flight payment that needs
    // startup re-drive when HostedTenantActor restarts.
    let evicted: crate::rpc::lsp::LspTenantStatus = client
        .request(
            "lsp_evict_tenant",
            rpc_params![LspTenantParams {
                tenant_id: tenant_id.as_str().to_string(),
            }],
        )
        .await
        .expect("evict hosted tenant");
    assert!(matches!(
        evicted.runtime_status,
        LspTenantRuntimeStatus::Cold
    ));

    let tenant_store = public_t
        .store
        .namespaced(NodeNamespace::hosted_tenant(tenant_id.as_str()));
    let payment_hash = gen_rand_sha256_hash();
    let target = gen_rand_fiber_public_key();
    let funding_hash = gen_rand_sha256_hash();
    let mut session = PaymentSession {
        request: SendPaymentDataBuilder::new(target, 1_000, payment_hash)
            .max_fee_amount(Some(100))
            .allow_mpp(true)
            .max_parts(Some(2))
            .build()
            .expect("build payment request"),
        status: PaymentStatus::Inflight,
        last_error: None,
        last_error_code: None,
        try_limit: 3,
        created_at: 0,
        last_updated_at: 0,
        cached_attempts: vec![],
    };
    let mut inflight_attempt = session.new_attempt(
        1,
        expected_tenant.tenant_pubkey,
        target,
        vec![
            PaymentHopData {
                amount: 500,
                next_hop: Some(target),
                funding_tx_hash: funding_hash,
                ..Default::default()
            },
            PaymentHopData {
                amount: 500,
                ..Default::default()
            },
        ],
    );
    inflight_attempt.status = AttemptStatus::Inflight;
    inflight_attempt.tried_times = 1;
    let mut failed_attempt = session.new_attempt(
        2,
        expected_tenant.tenant_pubkey,
        target,
        vec![
            PaymentHopData {
                amount: 500,
                next_hop: Some(target),
                funding_tx_hash: funding_hash,
                ..Default::default()
            },
            PaymentHopData {
                amount: 500,
                ..Default::default()
            },
        ],
    );
    failed_attempt.status = AttemptStatus::Failed;
    failed_attempt.tried_times = 2;
    session.append_attempt(inflight_attempt.clone());
    session.append_attempt(failed_attempt.clone());
    tenant_store.insert_payment_session(session);
    tenant_store.insert_attempt(inflight_attempt);
    tenant_store.insert_attempt(failed_attempt);

    assert_eq!(
        tenant_store.get_persisted_payment_status(payment_hash),
        Some(PaymentStatus::Inflight)
    );
    assert_eq!(
        tenant_store
            .get_payment_session(payment_hash)
            .expect("persisted inflight payment before restart")
            .status,
        PaymentStatus::Inflight
    );

    // Restart HostedTenantActor: post_start must re-drive the persisted Inflight
    // payment via PaymentTlcUpdated so it reaches a final status instead of staying stuck.
    let restarted: crate::rpc::lsp::LspTenantStatus = client
        .request(
            "lsp_ensure_tenant",
            rpc_params![LspTenantParams {
                tenant_id: tenant_id.as_str().to_string(),
            }],
        )
        .await
        .expect("restart hosted tenant");
    assert!(matches!(
        restarted.runtime_status,
        LspTenantRuntimeStatus::Active
    ));

    wait_until_async_timeout(|| async {
        tenant_store
            .get_payment_session(payment_hash)
            .is_some_and(|session| session.status == PaymentStatus::Failed)
    })
    .await;

    let final_session = tenant_store
        .get_payment_session(payment_hash)
        .expect("recovered payment session");
    assert_eq!(final_session.status, PaymentStatus::Failed);

    rpc_handle.stop().expect("stop LSP RPC server");
    rpc_handle.stopped().await;
    lsp_actor.stop(Some("integration test complete".to_string()));
}

#[tokio::test]
async fn non_hosted_trampoline_forward_succeeds_while_lsp_actor_is_stalled() {
    init_tracing();

    struct StallingRuntimeFactory {
        tenant_pubkey: crate::fiber_types::Pubkey,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl TenantRuntimeFactory for StallingRuntimeFactory {
        fn provision(&self, tenant_id: &TenantId) -> Result<HostedTenantRecord, String> {
            Ok(HostedTenantRecord {
                tenant_id: tenant_id.clone(),
                root_signer_pubkey: None,
                tenant_pubkey: self.tenant_pubkey,
                created_at: 42,
                token_epoch: 0,
            })
        }

        async fn start(&self, record: &HostedTenantRecord) -> Result<HostedTenantRuntime, String> {
            self.entered.notify_one();
            self.release.notified().await;
            let (actor, _) = Actor::spawn(None, super::NoopNetworkActor, ())
                .await
                .map_err(|e| e.to_string())?;
            Ok(HostedTenantRuntime::network_backed(
                record.tenant_pubkey,
                actor,
            ))
        }
    }

    // 3-node topology: Alice (0) <-> Public T (1) <-> Bob (2), all non-hosted peers.
    let (nodes, _channels) = create_n_nodes_network_with_visibility(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT), true),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT), true),
        ],
        3,
    )
    .await;
    let alice = &nodes[0];
    let public_t = &nodes[1];
    let bob = &nodes[2];

    wait_until_node_supports_trampoline_routing(alice, public_t).await;

    let root_actor = get_test_root_actor().await;
    let lsp_dir = tempfile::tempdir().expect("lsp tempdir");
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let lsp_actor = Actor::spawn_linked(
        None,
        LspService,
        LspServiceArgs {
            config: super::lsp_config(lsp_dir.path().join("lsp")),
            public_node_id: public_t.pubkey,
            public_network_actor: public_t.network_actor.clone(),
            store: public_t.store.namespaced(NodeNamespace::lsp_metadata()),
            runtime_factory: Arc::new(StallingRuntimeFactory {
                tenant_pubkey: Privkey::from(&[0x51; 32]).pubkey(),
                entered: entered.clone(),
                release: release.clone(),
            }),
            signing_key: public_t.private_key.clone(),
            token_issuer: super::test_token_issuer(),
            watchtower_store: public_t.store.clone(),
            signing_events: public_t.signing_events.clone(),
        },
        root_actor.get_cell(),
    )
    .await
    .expect("start LSP service")
    .0;

    public_t
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            PublicNetworkCommand::SetDeliveryPort(crate::lsp::LspDeliveryPort::new(
                lsp_actor.clone(),
                public_t.store.clone(),
            )),
        ))
        .expect("attach LSP delivery port to Public T");

    let tenant_id = super::register_authenticated_test_tenant(
        &lsp_actor,
        &public_t.private_key,
        &super::test_root_signer(),
    )
    .await;

    // Wedge LspService's mailbox inside EnsureTenant -> TenantRuntimeFactory::start.
    let ensure_actor = lsp_actor.clone();
    let ensure_tenant = tenant_id.clone();
    let ensure_task = tokio::spawn(async move {
        let _ = ractor::call!(ensure_actor, |reply| {
            LspServiceMessage::EnsureTenant(ensure_tenant, reply)
        });
    });
    entered.notified().await;

    // Confirm LspService really is blocked and cannot answer actor messages.
    assert!(
        ractor::call_t!(lsp_actor, LspServiceMessage::GetStatus, 200).is_err(),
        "LspService actor must be stalled before forwarding non-hosted trampoline"
    );

    // Alice forwards an unrelated non-hosted trampoline payment to Bob through Public T.
    // Because Bob's invoice is not hosted, both accept_trampoline_delivery and
    // decide_payment_outcome bypass the stalled LspService actor and succeed immediately.
    let (invoice, _preimage) = bob.gen_basic_invoice(1_000_000);
    let payment_hash = *invoice.payment_hash();
    let payment = alice
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(100_000),
            trampoline_hops: Some(vec![public_t.pubkey]),
            ..Default::default()
        })
        .await
        .expect("start non-hosted trampoline payment");
    assert_eq!(payment.payment_hash, payment_hash);
    alice.wait_until_success(payment_hash).await;
    assert_eq!(
        bob.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Paid)
    );

    // LspService is still blocked throughout the entire non-hosted trampoline payment.
    assert!(
        ractor::call_t!(lsp_actor, LspServiceMessage::GetStatus, 200).is_err(),
        "LspService actor should still be stalled after non-hosted trampoline settled"
    );

    release.notify_one();
    ensure_task.await.unwrap();
    lsp_actor.stop(Some("integration test complete".to_string()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hosted_tenant_auto_falls_back_to_hosted_lsp_for_unhinted_external_payee() {
    init_tracing();

    let network = create_lsp_test_network(
        &[((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT), true)],
        2,
        &[((0, TENANT_ID), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT))],
    )
    .await;

    let tenant = network.tenant(0, TENANT_ID);
    let receiver = &network.nodes[1];
    let (invoice, _preimage) = receiver.gen_basic_invoice(1_000_000);
    assert!(
        invoice.trampoline_route_hint().is_none(),
        "external payee invoice must not carry a trampoline_route_hint"
    );
    let payment_hash = *invoice.payment_hash();

    // Hosted tenant has empty `default_trampoline_nodes` and passes `trampoline_hops: None`.
    // It must automatically route through its configured `hosted_lsp` via `in_process_peers`.
    let response = network
        .send_payment(
            0,
            TENANT_ID,
            SendPaymentCommand {
                invoice: Some(invoice.to_string()),
                max_fee_amount: Some(100_000),
                trampoline_hops: None,
                ..Default::default()
            },
        )
        .await
        .expect("hosted tenant should auto-fallback to hosted_lsp for unhinted external payee");
    assert_eq!(response.payment_hash, payment_hash.into());

    tenant.node.wait_until_success(payment_hash).await;
    wait_until_async_timeout(|| async {
        receiver.get_invoice_status(&payment_hash) == Some(CkbInvoiceStatus::Paid)
    })
    .await;

    network.stop().await;
}

#[tokio::test]
async fn ordinary_node_excludes_in_process_peer_from_default_trampoline_nodes() {
    init_tracing();

    let mut in_process_peer = NetworkNode::new_with_node_name("in-process-peer").await;
    let in_process_pubkey = in_process_peer.pubkey;

    let public_config = crate::NetworkNodeConfigBuilder::new()
        .node_name(Some("public-node".to_string()))
        .base_dir_prefix("test-ordinary-excludes-in-process-")
        .fiber_config_updater(move |config| {
            config.sync_network_graph = Some(false);
            config.default_trampoline_nodes = vec![in_process_pubkey];
        })
        .build();
    let mut public_node = NetworkNode::new_with_config(public_config).await;

    // Connect ONLY via `in_process_peers` (no P2P session, so absent from `p2p_peer_features`).
    connect_in_process(&public_node, &in_process_peer).await;
    establish_channel_between_nodes(
        &mut public_node,
        &mut in_process_peer,
        ChannelParameters {
            public: false,
            node_a_funding_amount: MIN_RESERVED_CKB + 1_000_000,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    wait_until_async_timeout(|| async {
        !public_node.get_network_graph_channels().await.is_empty()
    })
    .await;

    let unreachable_target = crate::gen_rand_fiber_public_key();
    let err = public_node
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(unreachable_target),
            amount: Some(10_000),
            keysend: Some(true),
            max_fee_amount: Some(500),
            trampoline_hops: None,
            dry_run: true,
            ..Default::default()
        })
        .await
        .expect_err("ordinary node must ignore in_process_peers for default_trampoline_nodes");
    assert!(
        err.to_string().contains("no path found"),
        "expected no path found, got: {err}"
    );
}

#[path = "same_hash.rs"]
mod same_hash;
