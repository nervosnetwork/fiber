use crate::tests::TestChannelMessage;
use ckb_types::{
    core::FeeRate,
    packed::{Script, Transaction},
    prelude::{AsTransactionBuilder, Entity},
};
use fiber_json_types::{
    ChannelSigningStatus, ChannelSigningTransition, GetChannelSigningStatusParams,
    GetChannelSigningStatusResult, OpenChannelWithExternalFundingParams,
    OpenChannelWithExternalFundingResult, SubmitChannelSignatureParams,
    SubmitChannelSignatureResult, SubmitSignedFundingTxParams, SubmitSignedFundingTxResult,
};
use fiber_lsp_sdk::{
    ChannelKeyId, ChannelSignature, ChannelSigner, ChannelSigningContent, MemoryStore, RootKey,
    RootSigner,
};
use fiber_types::{ChannelState, Hash256, PaymentStatus, ShuttingDownFlags};

use crate::fiber::channel::{
    ChannelCommand, ChannelCommandWithId, ShutdownCommand, DEFAULT_COMMITMENT_FEE_RATE,
};
use crate::fiber::config::{DEFAULT_AUTO_ACCEPT_CHANNEL_CKB_FUNDING_AMOUNT, MIN_TLC_EXPIRY_DELTA};
use crate::fiber::network::{
    FiberActorCommand, NetworkActorMessage, OpenChannelWithExternalFundingCommand,
};
use crate::fiber::payment::SendPaymentCommand;
use crate::rpc::channel::to_rpc_channel_open_signer_material;
use crate::test_utils::{gen_rpc_config, init_tracing, NetworkNode, NetworkNodeConfigBuilder};
use crate::tests::test_utils::wait_until_async_timeout;
use crate::NetworkServiceEvent;
use ractor::{call, RpcReplyPort};
use std::sync::Mutex;
use std::time::Duration;

/// External signer with snapshot-based persistence and restart capability.
pub struct RestartableExternalSigner {
    root_key: [u8; 32],
    store: Mutex<MemoryStore>,
    channel_key_id: ChannelKeyId,
}

impl RestartableExternalSigner {
    pub async fn create() -> (Self, ChannelSigner<MemoryStore>) {
        let store = MemoryStore::default();
        let root_key = [42u8; 32];
        let root_signer = RootSigner::create(RootKey::import(root_key).unwrap(), store.clone())
            .await
            .unwrap();
        let signer = root_signer.create_channel().await.unwrap();
        let channel_key_id = signer.channel_key_id();
        (
            Self {
                root_key,
                store: Mutex::new(store),
                channel_key_id,
            },
            signer,
        )
    }

    pub async fn restart(&self) -> ChannelSigner<MemoryStore> {
        let snapshot = self.store.lock().unwrap().snapshot().unwrap();
        let restored_store = MemoryStore::from_snapshot(&snapshot).unwrap();
        let root_signer = RootSigner::open(
            RootKey::import(self.root_key).unwrap(),
            restored_store.clone(),
        )
        .await
        .unwrap();
        let signer = root_signer.open_channel(self.channel_key_id).await.unwrap();
        *self.store.lock().unwrap() = restored_store;
        signer
    }
}

fn mock_sign_external_funding_tx(unsigned_tx: &Transaction) -> Transaction {
    unsigned_tx
        .as_advanced_builder()
        .set_witnesses(vec![ckb_types::packed::Bytes::default()])
        .build()
        .data()
}

struct ExternalSignerHttpClient<'a> {
    node: &'a NetworkNode,
    signer: &'a ChannelSigner<MemoryStore>,
}

impl ExternalSignerHttpClient<'_> {
    async fn get_signing_status(&self, channel_id: Hash256) -> GetChannelSigningStatusResult {
        self.node
            .send_rpc_request(
                "get_channel_signing_status",
                GetChannelSigningStatusParams {
                    channel_id: channel_id.into(),
                },
            )
            .await
            .expect("get_channel_signing_status over HTTP")
    }

    async fn sign_observed_status(&self, channel_id: Hash256, status: ChannelSigningStatus) {
        // Sign only the snapshot the caller checked. Re-querying could consume a
        // newly arrived request that the caller intended to leave paused.
        if !matches!(status, ChannelSigningStatus::SignatureRequired { .. }) {
            return;
        }
        let submission = prepare_hosted_signature(self.signer, channel_id, status).await;
        let result = self
            .submit(submission)
            .await
            .expect("submit_channel_signature over HTTP");
        assert_eq!(result, SubmitChannelSignatureResult::Applied);
    }

    async fn submit(
        &self,
        params: SubmitChannelSignatureParams,
    ) -> Result<SubmitChannelSignatureResult, String> {
        let channel_id = params.channel_id.into();
        let result = self
            .node
            .send_rpc_request("submit_channel_signature", params)
            .await?;
        maybe_submit_fixture_funding(self.node, channel_id).await;
        Ok(result)
    }
}

/// Test transport calls the production RPC; the synthetic chain's wallet is a fixture.
pub(crate) struct TestOpeningRpc {
    client: jsonrpsee::http_client::HttpClient,
    saved: std::sync::Arc<std::sync::Mutex<Option<fiber_lsp_sdk::HostedSessionState>>>,
}

#[async_trait::async_trait]
impl fiber_lsp_sdk::TenantOpeningRpc for TestOpeningRpc {
    async fn open_channel_with_external_funding(
        &self,
        _token: &str,
        request: fiber_json_types::OpenChannelWithExternalFundingParams,
    ) -> Result<fiber_json_types::OpenChannelWithExternalFundingResult, fiber_lsp_sdk::SessionError>
    {
        use jsonrpsee::core::client::ClientT;
        self.client
            .request(
                "open_channel_with_external_funding",
                jsonrpsee::rpc_params![request],
            )
            .await
            .map_err(|e| fiber_lsp_sdk::SessionError::Invalid(e.to_string()))
    }
}

/// The mock chain owns all funding cells. Real wallets must independently resolve
/// inputs and enforce their debit/fee limits, as the external SDK agent does.
#[async_trait::async_trait]
impl fiber_lsp_sdk::FundingVerifier for TestOpeningRpc {
    async fn verify_funding(
        &self,
        _request: &fiber_json_types::OpenChannelWithExternalFundingParams,
        result: &fiber_json_types::OpenChannelWithExternalFundingResult,
    ) -> Result<Vec<ckb_types::packed::OutPoint>, fiber_lsp_sdk::SessionError> {
        let funding: Transaction = result.unsigned_funding_tx.clone().into();
        Ok(funding
            .raw()
            .inputs()
            .into_iter()
            .map(|i| i.previous_output())
            .collect())
    }
}

#[async_trait::async_trait]
impl fiber_lsp_sdk::OpeningPersistence for TestOpeningRpc {
    async fn save_session(
        &self,
        state: &fiber_lsp_sdk::HostedSessionState,
    ) -> Result<(), fiber_lsp_sdk::SessionError> {
        *self.saved.lock().unwrap() = Some(state.clone());
        Ok(())
    }
}

pub(crate) async fn open_rpc_channel(
    session: &mut fiber_lsp_sdk::HostedSession<MemoryStore>,
    client: jsonrpsee::http_client::HttpClient,
    request: fiber_json_types::OpenChannelWithExternalFundingParams,
    saved: std::sync::Arc<std::sync::Mutex<Option<fiber_lsp_sdk::HostedSessionState>>>,
) -> fiber_json_types::OpenChannelWithExternalFundingResult {
    let asset = request.funding_udt_type_script.clone().map(Into::into);
    let network = fiber_lsp_sdk::OpeningNetwork {
        funding_lock: crate::ckb::contracts::get_script_by_contract(
            crate::ckb::contracts::Contract::FundingLock,
            &[],
        ),
        commitment_lock: crate::ckb::contracts::get_script_by_contract(
            crate::ckb::contracts::Contract::CommitmentLock,
            &[],
        ),
        commitment_cell_deps: crate::ckb::contracts::get_cell_deps_count(
            vec![crate::ckb::contracts::Contract::FundingLock],
            &asset,
        ),
        epoch_duration_ms: crate::fiber::config::MILLI_SECONDS_PER_EPOCH,
        minimum_shutdown_fee: crate::fiber::config::DEFAULT_MIN_SHUTDOWN_FEE,
    };
    let adapter = TestOpeningRpc { client, saved };
    session
        .open_tenant_channel(request, &network, &adapter, &adapter, &adapter)
        .await
        .expect("SDK opens and verifies production opening context")
}

pub(crate) async fn approve_fixture_opening(
    signer: &ChannelSigner<MemoryStore>,
    funding: &Transaction,
    state: &crate::fiber::channel::ChannelActorState,
    local_view: bool,
) {
    let remote = if local_view {
        state.remote_channel_public_keys.as_ref().unwrap()
    } else {
        &state.local_channel_public_keys
    };
    let (local_amount, remote_amount, local_reserved, remote_reserved) = if local_view {
        (
            state.to_local_amount,
            state.to_remote_amount,
            state.local_reserved_ckb_amount,
            state.remote_reserved_ckb_amount,
        )
    } else {
        (
            state.to_remote_amount,
            state.to_local_amount,
            state.remote_reserved_ckb_amount,
            state.local_reserved_ckb_amount,
        )
    };
    let ckb = state.funding_udt_type_script.is_none();
    signer
        .approve_opening(
            funding,
            0,
            if local_view {
                state.get_local_shutdown_script()
            } else {
                state.get_remote_shutdown_script()
            },
            &funding
                .raw()
                .inputs()
                .into_iter()
                .map(|input| input.previous_output())
                .collect::<Vec<_>>(),
            fiber_lsp_sdk::CommitmentParameters {
                remote_shutdown_script: if local_view {
                    state.get_remote_shutdown_script()
                } else {
                    state.get_local_shutdown_script()
                },
                remote_funding_key: remote.funding_pubkey,
                remote_settlement_key: remote.tlc_base_key,
                commitment_lock: crate::ckb::contracts::get_script_by_contract(
                    crate::ckb::contracts::Contract::CommitmentLock,
                    &[],
                ),
                delay_epoch: ckb_sdk::Since::new(
                    ckb_sdk::SinceType::EpochNumberWithFraction,
                    state.commitment_delay_epoch,
                    true,
                )
                .value()
                .to_le_bytes(),
                epoch_duration_ms: crate::fiber::config::MILLI_SECONDS_PER_EPOCH,
                commitment_fee: crate::fiber::fee::checked_calculate_commitment_tx_fee(
                    state.commitment_fee_rate,
                    &state.funding_udt_type_script,
                )
                .unwrap(),
                local_amount: local_amount + if ckb { u128::from(local_reserved) } else { 0 },
                remote_amount: remote_amount + if ckb { u128::from(remote_reserved) } else { 0 },
                local_reserved_ckb_amount: local_reserved,
                remote_reserved_ckb_amount: remote_reserved,
            },
        )
        .await
        .unwrap();
    if state.is_public() {
        let mut keys = [
            state.local_channel_public_keys.funding_pubkey,
            state
                .remote_channel_public_keys
                .as_ref()
                .unwrap()
                .funding_pubkey,
        ];
        keys.sort();
        let ctx = musig2::KeyAggContext::new(keys).unwrap();
        let key: musig2::secp::Point = ctx.aggregated_pubkey();
        let mut nodes = [state.local_pubkey, state.remote_pubkey];
        nodes.sort();
        signer
            .approve_announcement(fiber_types::ChannelAnnouncement::new_unsigned(
                &nodes[0],
                &nodes[1],
                ckb_types::packed::OutPoint::new(funding.calc_tx_hash(), 0),
                crate::fiber::network::get_chain_hash(),
                &secp256k1::XOnlyPublicKey::from_slice(&key.serialize_xonly()).unwrap(),
                local_amount + remote_amount,
                state.funding_udt_type_script.clone(),
            ))
            .await
            .unwrap();
    }
}

// Secrets belong to the test driver; restarting the SDK restores only its verified ledger.
static FIXTURE_PREIMAGES: std::sync::LazyLock<Mutex<std::collections::HashMap<Hash256, Hash256>>> =
    std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

/// Authorize a payment created by the test driver, including its known preimage.
pub(crate) async fn approve_fixture_payment(
    signer: &ChannelSigner<MemoryStore>,
    hash: Hash256,
    preimage: Hash256,
    amount: u128,
    inbound: bool,
) {
    let now = crate::now_timestamp_as_millis_u64();
    let terms = fiber_lsp_sdk::PaymentAuthorization {
        payment_hash: hash,
        hash_algorithm: fiber_types::HashAlgorithm::CkbHash,
        inbound,
        amount,
        expires_at_ms: now + 120_000,
        min_tlc_expiry_delta_ms: 1,
        max_tlc_expiry_ms: u64::MAX,
    };
    if inbound {
        signer.authorize_invoice(terms, preimage).await.unwrap();
    } else {
        signer.authorize_payment(terms).await.unwrap();
    }
    FIXTURE_PREIMAGES.lock().unwrap().insert(hash, preimage);
}

pub(crate) async fn approve_fixture_keysend(
    signer: &ChannelSigner<MemoryStore>,
    sender: &NetworkNode,
    hash: Hash256,
    amount: u128,
    inbound: bool,
) {
    let preimage = sender
        .get_payment_session(hash)
        .unwrap()
        .request
        .preimage
        .unwrap();
    approve_fixture_payment(signer, hash, preimage, amount, inbound).await;
}
pub(crate) async fn prepare_hosted_signature(
    signer: &ChannelSigner<MemoryStore>,
    channel_id: Hash256,
    status: ChannelSigningStatus,
) -> SubmitChannelSignatureParams {
    Box::pin(prepare_hosted_signature_inner(signer, channel_id, status)).await
}

async fn prepare_hosted_signature_inner(
    signer: &ChannelSigner<MemoryStore>,
    channel_id: Hash256,
    status: ChannelSigningStatus,
) -> SubmitChannelSignatureParams {
    let ChannelSigningStatus::SignatureRequired {
        request_id,
        content,
        transition,
        settlement,
        session_evidence,
    } = status
    else {
        panic!("expected signing request")
    };
    let m = fiber_lsp_sdk::json::musig2_from_rpc(content).unwrap();
    let slot = m.slot;
    let content = ChannelSigningContent::Musig2(m);
    let session = fiber_lsp_sdk::json::session_evidence_from_rpc(session_evidence).unwrap();
    let now = crate::now_timestamp_as_millis_u64();
    let signature = match transition {
        ChannelSigningTransition::SendCommitmentSigned
        | ChannelSigningTransition::CompleteReceivedCommitment => {
            let (data, local_settlement_key, remote_settlement_key, for_remote) =
                fiber_lsp_sdk::json::settlement_from_rpc(&settlement.unwrap()).unwrap();
            let records = signer.recovery_records().await.unwrap();
            if let Some(previous) = records
                .iter()
                .rev()
                .find(|r| r.reference.for_remote == for_remote)
            {
                for old in &previous.settlement.data.tlcs {
                    if !data.tlcs.iter().any(|t| t.payment_hash == old.payment_hash) {
                        let preimage = FIXTURE_PREIMAGES
                            .lock()
                            .unwrap()
                            .get(&old.payment_hash)
                            .copied()
                            .expect("test driver owns fulfillment preimage");
                        signer
                            .authorize_fulfillment(old.payment_hash, preimage)
                            .await
                            .unwrap();
                    }
                }
            }
            let context = fiber_lsp_sdk::CommitmentContext {
                transition: if transition == ChannelSigningTransition::SendCommitmentSigned {
                    fiber_types::ChannelSigningTransition::SendCommitmentSigned
                } else {
                    fiber_types::ChannelSigningTransition::CompleteReceivedCommitment
                },
                session,
                settlement: fiber_lsp_sdk::OwnedSettlementBinding {
                    data,
                    local_settlement_key,
                    remote_settlement_key,
                    for_remote: Some(for_remote),
                },
            };
            let prepared = signer
                .prepare_commitment(content, context, now)
                .await
                .unwrap();
            signer.sign_commitment(prepared, now).await.unwrap()
        }
        ChannelSigningTransition::SendRevokeAndAck
        | ChannelSigningTransition::CompleteReceivedRevokeAndAck => {
            let receiving = transition == ChannelSigningTransition::CompleteReceivedRevokeAndAck;
            let records = signer.recovery_records().await.unwrap();
            let find = |version| {
                records
                    .iter()
                    .find(|r| r.reference.for_remote == receiving && r.reference.version == version)
                    .unwrap()
                    .reference
                    .clone()
            };
            let context = fiber_lsp_sdk::RevocationContext {
                transition: if receiving {
                    fiber_types::ChannelSigningTransition::CompleteReceivedRevokeAndAck
                } else {
                    fiber_types::ChannelSigningTransition::SendRevokeAndAck
                },
                session,
                revoked: find(slot.commitment_number - 1),
                replacement: find(slot.commitment_number),
            };
            let prepared = signer
                .prepare_revocation(content, context, now)
                .await
                .unwrap();
            signer.sign_revocation(prepared, now).await.unwrap()
        }
        ChannelSigningTransition::SendClosingSigned => {
            let prepared = signer.prepare_close(content, session).await.unwrap();
            signer.sign(prepared).await.unwrap()
        }
        ChannelSigningTransition::SignChannelAnnouncement => {
            let prepared = signer.prepare_announcement(content, session).await.unwrap();
            signer.sign(prepared).await.unwrap()
        }
    };
    let ChannelSignature::Musig2(signature) = signature else {
        panic!("expected MuSig2")
    };
    let next = signer.next_material(slot).await.unwrap();
    SubmitChannelSignatureParams {
        channel_id: channel_id.into(),
        request_id,
        partial_signature: signature.partial_signature.serialize(),
        next_material: Some(fiber_lsp_sdk::json::next_material_to_rpc(&next)),
    }
}

async fn wait_for_external_signer_recovery(
    node_a: &NetworkNode,
    node_b: &NetworkNode,
    signer: &ChannelSigner<MemoryStore>,
    channel_id: Hash256,
    payments: &[(&NetworkNode, Hash256)],
) -> bool {
    Box::pin(wait_for_external_signer_recovery_inner(
        node_a, node_b, signer, channel_id, payments,
    ))
    .await
}

async fn wait_for_external_signer_recovery_inner(
    node_a: &NetworkNode,
    node_b: &NetworkNode,
    signer: &ChannelSigner<MemoryStore>,
    channel_id: Hash256,
    payments: &[(&NetworkNode, Hash256)],
) -> bool {
    let sdk = ExternalSignerHttpClient {
        node: node_a,
        signer,
    };
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let status = sdk.get_signing_status(channel_id).await.status;
            sdk.sign_observed_status(channel_id, status).await;
            let state_a = node_a.get_channel_actor_state(channel_id);
            let state_b = node_b.get_channel_actor_state(channel_id);
            let mut payments_settled = true;
            for (node, payment_hash) in payments {
                if node.get_payment_status(*payment_hash).await != PaymentStatus::Success {
                    payments_settled = false;
                    break;
                }
            }
            if payments_settled
                && matches!(state_a.state, ChannelState::ChannelReady)
                && matches!(state_b.state, ChannelState::ChannelReady)
                && !state_a.reestablishing
                && !state_b.reestablishing
                && state_a.tlc_state.all_tlcs().count() == 0
                && state_b.tlc_state.all_tlcs().count() == 0
                && !state_a.tlc_state.waiting_ack
                && !state_b.tlc_state.waiting_ack
                && !state_a.signing_context.is_awaiting_signature()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok()
}

/// Helper function to set up an external-signer channel.
pub async fn setup_restartable_external_channel(
    is_public: bool,
    signer: &ChannelSigner<MemoryStore>,
) -> ([NetworkNode; 2], Hash256) {
    Box::pin(setup_restartable_external_channel_inner(is_public, signer)).await
}

async fn setup_restartable_external_channel_inner(
    is_public: bool,
    signer: &ChannelSigner<MemoryStore>,
) -> ([NetworkNode; 2], Hash256) {
    let ([node_a, node_b], channel_id, _) =
        Box::pin(setup_pending_external_channel(is_public, signer)).await;

    let sdk = ExternalSignerHttpClient {
        node: &node_a,
        signer,
    };

    if is_public {
        // Wait until entering SignChannelAnnouncement state.
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let status = sdk.get_signing_status(channel_id).await.status;
                if matches!(
                    status,
                    ChannelSigningStatus::SignatureRequired {
                        transition: ChannelSigningTransition::SignChannelAnnouncement,
                        ..
                    }
                ) {
                    break;
                }
                // Use the same snapshot as the stop condition above: an idle
                // channel can request its announcement signature between RPCs.
                sdk.sign_observed_status(channel_id, status).await;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("public channel pauses at SignChannelAnnouncement");
    } else {
        // Wait until channel reaches ChannelReady.
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let a_ready = matches!(
                    node_a.get_channel_actor_state(channel_id).state,
                    ChannelState::ChannelReady
                );
                let b_ready = node_b
                    .get_channel_actor_state_unchecked(channel_id)
                    .is_some_and(|state| matches!(state.state, ChannelState::ChannelReady));
                if a_ready && b_ready {
                    break;
                }
                let status = sdk.get_signing_status(channel_id).await.status;
                sdk.sign_observed_status(channel_id, status).await;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("channel reaches ChannelReady");

        // Seed payment from node_a to node_b to provide node_b with outbound liquidity for inbound tests.
        let seed_payment = node_a
            .send_payment_keysend(&node_b, 1_000_000, false)
            .await
            .expect("seed acceptor outbound liquidity");
        approve_fixture_keysend(signer, &node_a, seed_payment.payment_hash, 1_000_000, false).await;
        let settled = Box::pin(wait_for_external_signer_recovery(
            &node_a,
            &node_b,
            signer,
            channel_id,
            &[(&node_a, seed_payment.payment_hash)],
        ))
        .await;
        assert!(settled, "seed payment settles");
    }

    ([node_a, node_b], channel_id)
}

async fn setup_pending_external_channel(
    is_public: bool,
    signer: &ChannelSigner<MemoryStore>,
) -> ([NetworkNode; 2], Hash256, Transaction) {
    Box::pin(setup_pending_external_channel_inner(is_public, signer)).await
}

async fn setup_pending_external_channel_inner(
    is_public: bool,
    signer: &ChannelSigner<MemoryStore>,
) -> ([NetworkNode; 2], Hash256, Transaction) {
    let nodes = Box::pin(NetworkNode::new_n_interconnected_nodes_with_config(
        2,
        |index| {
            let mut builder = NetworkNodeConfigBuilder::new()
                .node_name(Some(format!("signer-restart-node-{index}")))
                .base_dir_prefix(&format!("signer-restart-node-{index}-"));
            if index == 0 {
                builder = builder.rpc_config(Some(gen_rpc_config()));
            } else {
                builder = builder.fiber_config_updater(|config| {
                    config.auto_accept_channel_ckb_funding_amount =
                        Some(DEFAULT_AUTO_ACCEPT_CHANNEL_CKB_FUNDING_AMOUNT);
                });
            }
            builder.build()
        },
    ))
    .await;
    let [node_a, node_b]: [NetworkNode; 2] = nodes.try_into().unwrap();
    let material = signer.channel_open_material(is_public).await.unwrap();

    let open: OpenChannelWithExternalFundingResult = node_a
        .send_rpc_request(
            "open_channel_with_external_funding",
            OpenChannelWithExternalFundingParams {
                pubkey: node_b.pubkey.into(),
                funding_amount: 100_000_000_000,
                public: Some(is_public),
                funding_udt_type_script: None,
                shutdown_script: Script::default().into(),
                funding_lock_script: Script::default().into(),
                funding_lock_script_cell_deps: None,
                commitment_delay_epoch: None,
                commitment_fee_rate: None,
                funding_fee_rate: None,
                tlc_expiry_delta: None,
                tlc_min_value: None,
                tlc_fee_proportional_millionths: None,
                max_tlc_value_in_flight: None,
                max_tlc_number_in_flight: None,
                external_channel_signer: Some(to_rpc_channel_open_signer_material(&material)),
            },
        )
        .await
        .unwrap();

    let channel_id: Hash256 = open.channel_id.into();
    let unsigned_tx: Transaction = open.unsigned_funding_tx.into();
    Box::pin(approve_fixture_opening(
        signer,
        &unsigned_tx,
        &node_a.get_channel_actor_state(channel_id),
        true,
    ))
    .await;
    // Funding input signatures are withheld until the SDK has completed both
    // initial owner lanes and the node has persisted our usable local exit.
    ([node_a, node_b], channel_id, unsigned_tx)
}

#[tokio::test]
async fn duplicate_public_external_signer_open_keeps_original_actor_and_reply() {
    init_tracing();
    let [mut opener, peer] = NetworkNode::new_n_interconnected_nodes().await;
    let (_restart, signer) = RestartableExternalSigner::create().await;
    let material = signer.channel_open_material(false).await.unwrap();
    let command = OpenChannelWithExternalFundingCommand {
        pubkey: peer.pubkey,
        funding_amount: 100_000_000_000,
        public: false,
        shutdown_script: Script::default(),
        funding_lock_script: Script::default(),
        funding_lock_script_cell_deps: Vec::new(),
        funding_udt_type_script: None,
        commitment_fee_rate: None,
        commitment_delay_epoch: None,
        funding_fee_rate: None,
        tlc_expiry_delta: None,
        tlc_min_value: None,
        tlc_fee_proportional_millionths: None,
        max_tlc_value_in_flight: None,
        max_tlc_number_in_flight: None,
        external_channel_signer: Some(material),
    };

    let (first_send, mut first_recv) = tokio::sync::oneshot::channel();
    opener
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::OpenChannelWithExternalFunding(
                command.clone(),
                RpcReplyPort::from(first_send),
            ),
        ))
        .expect("first open request accepted by public actor");
    let temp_id = opener
        .expect_to_process_event(|event| match event {
            NetworkServiceEvent::ChannelCreated(_, channel_id) => Some(*channel_id),
            _ => None,
        })
        .await;
    let original_actor = call!(opener.network_actor, |reply| {
        NetworkActorMessage::new_command(FiberActorCommand::GetChannelActor(temp_id, reply))
    })
    .expect("public actor is alive")
    .expect("original channel actor exists");

    let (retry_send, retry_recv) = tokio::sync::oneshot::channel();
    opener
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::OpenChannelWithExternalFunding(
                command,
                RpcReplyPort::from(retry_send),
            ),
        ))
        .expect("retry reached public actor");
    let retry = tokio::time::timeout(Duration::from_secs(3), retry_recv)
        .await
        .expect("duplicate open must be rejected before peer acceptance")
        .expect("retry reply is retained");
    let error = retry.expect_err("duplicate open must not spawn a second actor");
    assert!(error.contains("already in progress"), "{error}");

    let routed_actor = call!(opener.network_actor, |reply| {
        NetworkActorMessage::new_command(FiberActorCommand::GetChannelActor(temp_id, reply))
    })
    .expect("public actor is alive")
    .expect("channel route remains present");
    assert_eq!(routed_actor, original_actor);
    assert!(matches!(
        first_recv.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));

    call!(opener.network_actor, |reply| {
        NetworkActorMessage::new_command(FiberActorCommand::AbandonChannel(temp_id, reply))
    })
    .expect("public actor is alive")
    .expect("abandon original opening");
    let first = tokio::time::timeout(Duration::from_secs(3), first_recv)
        .await
        .expect("original RPC receives the channel-stop result")
        .expect("original reply port remains owned by public actor");
    assert!(first.is_err());
}

/// Exercise the mandatory SDK validator against real ChannelActor/RPC opening requests.
#[tokio::test]
async fn test_sdk_validates_real_opening_commitments() {
    // Keep the complete bidirectional SDK/actor lifecycle off the small default
    // libtest stack; all protocol checks below still execute unchanged.
    Box::pin(check_real_opening_commitments()).await;
}

async fn check_real_opening_commitments() {
    init_tracing();
    let (_restartable, signer) = RestartableExternalSigner::create().await;
    let ([node_a, node_b], channel_id, funding) =
        Box::pin(setup_pending_external_channel(false, &signer)).await;
    let before = node_a.get_channel_actor_state(channel_id);
    assert!(before.signer.is_none());
    assert!(before.latest_commitment_transaction().is_none());
    let premature: Result<SubmitSignedFundingTxResult, String> = node_a
        .send_rpc_request(
            "submit_signed_funding_tx",
            SubmitSignedFundingTxParams {
                channel_id: channel_id.into(),
                signed_funding_tx: mock_sign_external_funding_tx(&funding).into(),
            },
        )
        .await;
    assert!(
        premature.is_err(),
        "funding signatures must not be accepted before a usable exit"
    );
    assert!(
        !node_a
            .get_channel_actor_state(channel_id)
            .ephemeral_config
            .external_funding
            .signed_submitted
    );
    let mut verified = 0;
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if matches!(
                node_a.get_channel_actor_state(channel_id).state,
                ChannelState::ChannelReady
            ) && node_b
                .get_channel_actor_state_unchecked(channel_id)
                .is_some_and(|s| matches!(s.state, ChannelState::ChannelReady))
            {
                break;
            }
            if let ChannelSigningStatus::SignatureRequired {
                request_id,
                transition,
                content,
                settlement,
                session_evidence,
            } = get_signing_status(&node_a, channel_id)
                .await
                .unwrap()
                .status
            {
                let transition = match transition {
                    ChannelSigningTransition::SendCommitmentSigned => {
                        fiber_types::ChannelSigningTransition::SendCommitmentSigned
                    }
                    ChannelSigningTransition::CompleteReceivedCommitment => {
                        fiber_types::ChannelSigningTransition::CompleteReceivedCommitment
                    }
                    other => panic!("unexpected opening transition {other:?}"),
                };
                let (data, local_settlement_key, remote_settlement_key, for_remote) =
                    fiber_lsp_sdk::json::settlement_from_rpc(&settlement.unwrap()).unwrap();
                let context = fiber_lsp_sdk::CommitmentContext {
                    transition,
                    session: fiber_lsp_sdk::json::session_evidence_from_rpc(session_evidence)
                        .unwrap(),
                    settlement: fiber_lsp_sdk::OwnedSettlementBinding {
                        data,
                        local_settlement_key,
                        remote_settlement_key,
                        for_remote: Some(for_remote),
                    },
                };
                let content = fiber_lsp_sdk::json::musig2_from_rpc(content).unwrap();
                let slot = content.slot;
                let prepared = signer
                    .prepare_commitment(ChannelSigningContent::Musig2(content), context, 0)
                    .await
                    .unwrap();
                let ChannelSignature::Musig2(signature) =
                    signer.sign_commitment(prepared, 0).await.unwrap()
                else {
                    panic!()
                };
                let next = signer.next_material(slot).await.unwrap();
                submit_signature(
                    &node_a,
                    SubmitChannelSignatureParams {
                        channel_id: channel_id.into(),
                        request_id,
                        partial_signature: signature.partial_signature.serialize(),
                        next_material: Some(fiber_lsp_sdk::json::next_material_to_rpc(&next)),
                    },
                )
                .await
                .unwrap();
                verified += 1;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("verified opening reaches ChannelReady");
    assert_eq!(verified, 2);
    let snapshot = node_a.get_channel_actor_state(channel_id).core;
    fiber_types::channel_v2_validation::validate_channel_v2(&snapshot).unwrap();
    let mut corrupt = snapshot.clone();
    corrupt
        .signing_context
        .v2_allocations
        .iter_mut()
        .find(|r| r.signature.is_some())
        .unwrap()
        .signature = Some(musig2::PartialSignature::from_slice(&[1; 32]).unwrap());
    assert!(
        fiber_types::channel_v2_validation::validate_channel_v2(&corrupt).is_err(),
        "all external cached signatures must be verified at restore, not trusted"
    );
    let mut corrupt = snapshot;
    corrupt.signing_context.v2_allocations[0].seed = [1; 32];
    assert!(
        fiber_types::channel_v2_validation::validate_channel_v2(&corrupt).is_err(),
        "host must never retain a secret external nonce seed"
    );
    // Exercise all real commitment/revocation phases with mandatory SDK validation.
    for inbound in [false, true] {
        let (sender, receiver) = if inbound {
            (&node_b, &node_a)
        } else {
            (&node_a, &node_b)
        };
        let payment = sender
            .send_payment_keysend(receiver, 10_000, false)
            .await
            .unwrap();
        let preimage = sender
            .get_payment_session(payment.payment_hash)
            .unwrap()
            .request
            .preimage
            .unwrap();
        let now = crate::now_timestamp_as_millis_u64();
        let authorization = fiber_lsp_sdk::PaymentAuthorization {
            payment_hash: payment.payment_hash,
            hash_algorithm: fiber_types::HashAlgorithm::CkbHash,
            inbound,
            amount: 10_000,
            expires_at_ms: now + 60_000,
            min_tlc_expiry_delta_ms: 1,
            max_tlc_expiry_ms: u64::MAX,
        };
        if inbound {
            signer
                .authorize_invoice(authorization, preimage)
                .await
                .unwrap();
        } else {
            signer.authorize_payment(authorization).await.unwrap();
        }
        let mut resolved = false;
        let mut revocations = 0;
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let status = get_signing_status(&node_a, channel_id)
                    .await
                    .unwrap()
                    .status;
                if let ChannelSigningStatus::SignatureRequired {
                    request_id,
                    transition,
                    content,
                    settlement,
                    session_evidence,
                } = status
                {
                    let session =
                        fiber_lsp_sdk::json::session_evidence_from_rpc(session_evidence).unwrap();
                    let m = fiber_lsp_sdk::json::musig2_from_rpc(content).unwrap();
                    let slot = m.slot;
                    let content = ChannelSigningContent::Musig2(m);
                    let now = crate::now_timestamp_as_millis_u64();
                    let signature = if let Some(settlement) = settlement {
                        let (data, local_settlement_key, remote_settlement_key, for_remote) =
                            fiber_lsp_sdk::json::settlement_from_rpc(&settlement).unwrap();
                        if !resolved
                            && data.tlcs.is_empty()
                            && signer.recovery_records().await.unwrap().iter().any(|r| {
                                r.settlement
                                    .data
                                    .tlcs
                                    .iter()
                                    .any(|t| t.payment_hash == payment.payment_hash)
                            })
                        {
                            signer
                                .authorize_fulfillment(payment.payment_hash, preimage)
                                .await
                                .unwrap();
                            resolved = true;
                        }
                        let context = fiber_lsp_sdk::CommitmentContext {
                            transition: if for_remote {
                                fiber_types::ChannelSigningTransition::SendCommitmentSigned
                            } else {
                                fiber_types::ChannelSigningTransition::CompleteReceivedCommitment
                            },
                            session,
                            settlement: fiber_lsp_sdk::OwnedSettlementBinding {
                                data,
                                local_settlement_key,
                                remote_settlement_key,
                                for_remote: Some(for_remote),
                            },
                        };
                        let prepared = signer
                            .prepare_commitment(content, context, now)
                            .await
                            .unwrap();
                        signer.sign_commitment(prepared, now).await.unwrap()
                    } else {
                        let receiving =
                            transition == ChannelSigningTransition::CompleteReceivedRevokeAndAck;
                        assert!(
                            receiving || transition == ChannelSigningTransition::SendRevokeAndAck
                        );
                        let records = signer.recovery_records().await.unwrap();
                        let find = |v| {
                            records
                                .iter()
                                .find(|r| {
                                    r.reference.for_remote == receiving && r.reference.version == v
                                })
                                .unwrap()
                                .reference
                                .clone()
                        };
                        let context = fiber_lsp_sdk::RevocationContext {
                            transition: if receiving {
                                fiber_types::ChannelSigningTransition::CompleteReceivedRevokeAndAck
                            } else {
                                fiber_types::ChannelSigningTransition::SendRevokeAndAck
                            },
                            session,
                            revoked: find(slot.commitment_number - 1),
                            replacement: find(slot.commitment_number),
                        };
                        let prepared = signer
                            .prepare_revocation(content, context, now)
                            .await
                            .unwrap();
                        revocations += 1;
                        signer.sign_revocation(prepared, now).await.unwrap()
                    };
                    let ChannelSignature::Musig2(signature) = signature else {
                        panic!()
                    };
                    let next = signer.next_material(slot).await.unwrap();
                    submit_signature(
                        &node_a,
                        SubmitChannelSignatureParams {
                            channel_id: channel_id.into(),
                            request_id,
                            partial_signature: signature.partial_signature.serialize(),
                            next_material: Some(fiber_lsp_sdk::json::next_material_to_rpc(&next)),
                        },
                    )
                    .await
                    .unwrap();
                }
                let a = node_a.get_channel_actor_state(channel_id);
                let b = node_b.get_channel_actor_state(channel_id);
                if sender.get_payment_status(payment.payment_hash).await == PaymentStatus::Success
                    && a.tlc_state.all_tlcs().count() == 0
                    && b.tlc_state.all_tlcs().count() == 0
                    && !a.tlc_state.waiting_ack
                    && !b.tlc_state.waiting_ack
                    && !a.signing_context.is_awaiting_signature()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("checked payment and revocation lifecycle completes");
        assert!(revocations >= 2);
    }
}

/// Query channel external signing status.
pub async fn get_signing_status(
    node: &NetworkNode,
    channel_id: Hash256,
) -> Result<GetChannelSigningStatusResult, String> {
    node.send_rpc_request(
        "get_channel_signing_status",
        GetChannelSigningStatusParams {
            channel_id: channel_id.into(),
        },
    )
    .await
}

async fn maybe_submit_fixture_funding(node: &NetworkNode, channel_id: Hash256) {
    let state = node.get_channel_actor_state(channel_id);
    let funding = &state.ephemeral_config.external_funding;
    if funding.enabled
        && !funding.signed_submitted
        && state.latest_commitment_transaction().is_some()
        && matches!(state.state, ChannelState::SigningCommitment(flags)
            if flags.contains(fiber_types::SigningCommitmentFlags::COMMITMENT_SIGNED_SENT))
    {
        let signed = mock_sign_external_funding_tx(funding.unsigned_funding_tx.as_ref().unwrap());
        let _: SubmitSignedFundingTxResult = node
            .send_rpc_request(
                "submit_signed_funding_tx",
                SubmitSignedFundingTxParams {
                    channel_id: channel_id.into(),
                    signed_funding_tx: signed.into(),
                },
            )
            .await
            .unwrap();
    }
}

/// Submit an external channel signature to the node.
pub async fn submit_signature(
    node: &NetworkNode,
    params: SubmitChannelSignatureParams,
) -> Result<SubmitChannelSignatureResult, String> {
    let channel_id = params.channel_id.into();
    let result = node
        .send_rpc_request("submit_channel_signature", params)
        .await?;
    maybe_submit_fixture_funding(node, channel_id).await;
    Ok(result)
}

/// Prepare and submit a signature for the specified SignatureRequired status.
pub async fn sign_and_submit(
    node: &NetworkNode,
    signer: &ChannelSigner<MemoryStore>,
    channel_id: Hash256,
    status: ChannelSigningStatus,
) -> SubmitChannelSignatureResult {
    let submission = prepare_hosted_signature(signer, channel_id, status).await;
    submit_signature(node, submission).await.unwrap()
}

/// A stale idle snapshot must not consume a signing checkpoint that arrived later.
#[tokio::test]
async fn test_sign_observed_status_preserves_new_announcement_request() {
    init_tracing();
    let (restartable, signer) = RestartableExternalSigner::create().await;
    // Simulate a poll that returned before the announcement request was created.
    let observed_status = ChannelSigningStatus::NoSignatureRequired;
    let ([tenant, public_node], channel_id) =
        setup_restartable_external_channel(true, &signer).await;
    let sdk = ExternalSignerHttpClient {
        node: &tenant,
        signer: &signer,
    };
    let pending = sdk.get_signing_status(channel_id).await.status;
    assert!(matches!(
        pending,
        ChannelSigningStatus::SignatureRequired {
            transition: ChannelSigningTransition::SignChannelAnnouncement,
            ..
        }
    ));
    let signer_snapshot = restartable.store.lock().unwrap().snapshot().unwrap();

    // The real node now has a pending announcement, but this iteration only
    // observed an idle snapshot. A second query here would sign away the stop.
    sdk.sign_observed_status(channel_id, observed_status).await;
    assert_eq!(
        restartable.store.lock().unwrap().snapshot().unwrap(),
        signer_snapshot,
        "an idle snapshot must not mutate the external signer"
    );
    assert_eq!(
        serde_json::to_value(sdk.get_signing_status(channel_id).await.status).unwrap(),
        serde_json::to_value(&pending).unwrap(),
        "the exact announcement request must remain pending"
    );
    assert!(tenant
        .get_channel_actor_state(channel_id)
        .public_channel_info
        .as_ref()
        .unwrap()
        .local_channel_announcement_signature
        .is_none());

    // An explicitly observed request can still be signed and finish opening.
    sdk.sign_observed_status(channel_id, pending).await;
    assert!(
        wait_for_external_signer_recovery(&tenant, &public_node, &signer, channel_id, &[]).await,
        "signing the observed announcement must recover both peers"
    );
}

// =========================================================================
// Suite A: Tenant Process Restart Tests
// =========================================================================

/// A1: Tenant restarts while paused awaiting SendCommitmentSigned signature.
#[tokio::test]
async fn test_tenant_restart_send_commitment_signed() {
    init_tracing();
    let (_restartable, signer) = RestartableExternalSigner::create().await;
    let ([mut tenant, mut public_node], channel_id) =
        setup_restartable_external_channel(false, &signer).await;

    // 1. Start payment to trigger SendCommitmentSigned.
    let payment = tenant
        .send_payment_keysend(&public_node, 10_000, false)
        .await
        .expect("start keysend");
    approve_fixture_keysend(&signer, &tenant, payment.payment_hash, 10_000, false).await;

    // 2. State checkpoint: wait until entering SendCommitmentSigned.
    wait_until_async_timeout(|| async {
        matches!(
            get_signing_status(&tenant, channel_id)
                .await
                .map(|r| r.status),
            Ok(ChannelSigningStatus::SignatureRequired {
                transition: ChannelSigningTransition::SendCommitmentSigned,
                ..
            })
        )
    })
    .await;
    let pre_req = match get_signing_status(&tenant, channel_id)
        .await
        .unwrap()
        .status
    {
        ChannelSigningStatus::SignatureRequired { request_id, .. } => request_id,
        _ => unreachable!(),
    };

    // 3. Action: Tenant crashes and restarts.
    tenant.restart().await;

    // 4. Assert persisted state is recovered after restart.
    let post_status = get_signing_status(&tenant, channel_id)
        .await
        .unwrap()
        .status;
    match post_status {
        ChannelSigningStatus::SignatureRequired {
            request_id,
            transition,
            ..
        } => {
            assert_eq!(
                request_id, pre_req,
                "request_id must survive tenant restart"
            );
            assert_eq!(transition, ChannelSigningTransition::SendCommitmentSigned);
        }
        _ => panic!("tenant failed to restore SignatureRequired state"),
    }

    tenant.connect_to(&mut public_node).await;

    // 5. Submit signature to resume and verify settlement.
    let applied = sign_and_submit(&tenant, &signer, channel_id, post_status).await;
    assert_eq!(applied, SubmitChannelSignatureResult::Applied);

    let recovered = wait_for_external_signer_recovery(
        &tenant,
        &public_node,
        &signer,
        channel_id,
        &[(&tenant, payment.payment_hash)],
    )
    .await;
    assert!(recovered, "payment settles after tenant restart");
}

/// A2: Tenant restarts while paused awaiting CompleteReceivedCommitment signature.
#[tokio::test]
async fn test_tenant_restart_complete_received_commitment() {
    init_tracing();
    let (_restartable, signer) = RestartableExternalSigner::create().await;
    let ([mut tenant, mut public_node], channel_id) =
        setup_restartable_external_channel(false, &signer).await;

    // 1. Peer starts payment to trigger CompleteReceivedCommitment.
    let payment = public_node
        .send_payment_keysend(&tenant, 10_000, false)
        .await
        .expect("start inbound keysend");
    approve_fixture_keysend(&signer, &public_node, payment.payment_hash, 10_000, true).await;

    // 2. State checkpoint: wait until entering CompleteReceivedCommitment.
    wait_until_async_timeout(|| async {
        matches!(
            get_signing_status(&tenant, channel_id)
                .await
                .map(|r| r.status),
            Ok(ChannelSigningStatus::SignatureRequired {
                transition: ChannelSigningTransition::CompleteReceivedCommitment,
                ..
            })
        )
    })
    .await;
    let pre_req = match get_signing_status(&tenant, channel_id)
        .await
        .unwrap()
        .status
    {
        ChannelSigningStatus::SignatureRequired { request_id, .. } => request_id,
        _ => unreachable!(),
    };

    // 3. Action: Tenant crashes and restarts.
    tenant.restart().await;

    // 4. Assert state is recovered.
    let post_status = get_signing_status(&tenant, channel_id)
        .await
        .unwrap()
        .status;
    match post_status {
        ChannelSigningStatus::SignatureRequired {
            request_id,
            transition,
            ..
        } => {
            assert_eq!(request_id, pre_req);
            assert_eq!(
                transition,
                ChannelSigningTransition::CompleteReceivedCommitment
            );
        }
        _ => panic!("tenant failed to restore CompleteReceivedCommitment"),
    }

    tenant.connect_to(&mut public_node).await;

    // 5. Submit signature and complete revocation exchange.
    let applied = sign_and_submit(&tenant, &signer, channel_id, post_status).await;
    assert_eq!(applied, SubmitChannelSignatureResult::Applied);

    let recovered = wait_for_external_signer_recovery(
        &tenant,
        &public_node,
        &signer,
        channel_id,
        &[(&public_node, payment.payment_hash)],
    )
    .await;
    assert!(recovered, "inbound payment settles after tenant restart");
}

/// A3: Tenant restarts while paused awaiting SendRevokeAndAck signature.
#[tokio::test]
async fn test_tenant_restart_send_revoke_and_ack() {
    init_tracing();
    let (_restartable, signer) = RestartableExternalSigner::create().await;
    let ([mut tenant, mut public_node], channel_id) =
        setup_restartable_external_channel(false, &signer).await;

    let payment = public_node
        .send_payment_keysend(&tenant, 10_000, false)
        .await
        .expect("start inbound keysend");
    approve_fixture_keysend(&signer, &public_node, payment.payment_hash, 10_000, true).await;

    // Advance through CompleteReceivedCommitment and pause at SendRevokeAndAck.
    wait_until_async_timeout(|| async {
        matches!(
            get_signing_status(&tenant, channel_id)
                .await
                .map(|r| r.status),
            Ok(ChannelSigningStatus::SignatureRequired {
                transition: ChannelSigningTransition::CompleteReceivedCommitment,
                ..
            })
        )
    })
    .await;
    let status_1 = get_signing_status(&tenant, channel_id)
        .await
        .unwrap()
        .status;
    sign_and_submit(&tenant, &signer, channel_id, status_1).await;

    // State checkpoint: wait until entering SendRevokeAndAck.
    wait_until_async_timeout(|| async {
        matches!(
            get_signing_status(&tenant, channel_id)
                .await
                .map(|r| r.status),
            Ok(ChannelSigningStatus::SignatureRequired {
                transition: ChannelSigningTransition::SendRevokeAndAck,
                ..
            })
        )
    })
    .await;
    let pre_req = match get_signing_status(&tenant, channel_id)
        .await
        .unwrap()
        .status
    {
        ChannelSigningStatus::SignatureRequired { request_id, .. } => request_id,
        _ => unreachable!(),
    };

    // Action: Tenant crashes and restarts.
    tenant.restart().await;

    let post_status = get_signing_status(&tenant, channel_id)
        .await
        .unwrap()
        .status;
    match post_status {
        ChannelSigningStatus::SignatureRequired {
            request_id,
            transition,
            ..
        } => {
            assert_eq!(request_id, pre_req);
            assert_eq!(transition, ChannelSigningTransition::SendRevokeAndAck);
        }
        _ => panic!("tenant failed to restore SendRevokeAndAck"),
    }

    tenant.connect_to(&mut public_node).await;

    let applied = sign_and_submit(&tenant, &signer, channel_id, post_status).await;
    assert_eq!(applied, SubmitChannelSignatureResult::Applied);

    let recovered = wait_for_external_signer_recovery(
        &tenant,
        &public_node,
        &signer,
        channel_id,
        &[(&public_node, payment.payment_hash)],
    )
    .await;
    assert!(recovered, "channel completes revocation after restart");
}

/// A4: Tenant restarts while paused awaiting CompleteReceivedRevokeAndAck signature.
#[tokio::test]
async fn test_tenant_restart_complete_received_revoke_and_ack() {
    init_tracing();
    let (_restartable, signer) = RestartableExternalSigner::create().await;
    let ([mut tenant, mut public_node], channel_id) =
        setup_restartable_external_channel(false, &signer).await;

    // Start outbound payment and submit initial commitment signature, awaiting peer's RevokeAndAck.
    let payment = tenant
        .send_payment_keysend(&public_node, 10_000, false)
        .await
        .expect("start keysend");
    approve_fixture_keysend(&signer, &tenant, payment.payment_hash, 10_000, false).await;

    wait_until_async_timeout(|| async {
        matches!(
            get_signing_status(&tenant, channel_id)
                .await
                .map(|r| r.status),
            Ok(ChannelSigningStatus::SignatureRequired {
                transition: ChannelSigningTransition::SendCommitmentSigned,
                ..
            })
        )
    })
    .await;
    let status_1 = get_signing_status(&tenant, channel_id)
        .await
        .unwrap()
        .status;
    sign_and_submit(&tenant, &signer, channel_id, status_1).await;

    // State checkpoint: peer sends RevokeAndAck, local enters CompleteReceivedRevokeAndAck.
    wait_until_async_timeout(|| async {
        matches!(
            get_signing_status(&tenant, channel_id)
                .await
                .map(|r| r.status),
            Ok(ChannelSigningStatus::SignatureRequired {
                transition: ChannelSigningTransition::CompleteReceivedRevokeAndAck,
                ..
            })
        )
    })
    .await;
    let pre_req = match get_signing_status(&tenant, channel_id)
        .await
        .unwrap()
        .status
    {
        ChannelSigningStatus::SignatureRequired { request_id, .. } => request_id,
        _ => unreachable!(),
    };

    tenant.restart().await;

    let post_status = get_signing_status(&tenant, channel_id)
        .await
        .unwrap()
        .status;
    match post_status {
        ChannelSigningStatus::SignatureRequired {
            request_id,
            transition,
            ..
        } => {
            assert_eq!(request_id, pre_req);
            assert_eq!(
                transition,
                ChannelSigningTransition::CompleteReceivedRevokeAndAck
            );
        }
        _ => panic!("tenant failed to restore CompleteReceivedRevokeAndAck"),
    }

    tenant.connect_to(&mut public_node).await;

    let applied = sign_and_submit(&tenant, &signer, channel_id, post_status).await;
    assert_eq!(applied, SubmitChannelSignatureResult::Applied);

    let recovered = wait_for_external_signer_recovery(
        &tenant,
        &public_node,
        &signer,
        channel_id,
        &[(&tenant, payment.payment_hash)],
    )
    .await;
    assert!(
        recovered,
        "settlement succeeds after CompleteReceivedRevokeAndAck restart"
    );
}

/// A5: Tenant restarts while paused awaiting SendClosingSigned signature.
#[tokio::test]
async fn test_tenant_restart_send_closing_signed() {
    init_tracing();
    let (_restartable, signer) = RestartableExternalSigner::create().await;
    let ([mut tenant, mut public_node], channel_id) =
        setup_restartable_external_channel(false, &signer).await;

    // Initiate cooperative channel shutdown.
    let message = |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::ControlFiberChannel(
            ChannelCommandWithId {
                channel_id,
                command: ChannelCommand::Shutdown(
                    ShutdownCommand {
                        close_script: None,
                        fee_rate: Some(FeeRate::from_u64(DEFAULT_COMMITMENT_FEE_RATE)),
                        force: false,
                    },
                    rpc_reply,
                ),
            },
        ))
    };
    let opening = tenant.get_channel_actor_state(channel_id);
    let local_script = opening.get_local_shutdown_script();
    let remote_script = opening.get_remote_shutdown_script();
    let local_fee = crate::fiber::fee::checked_calculate_shutdown_tx_fee(
        0,
        &None,
        (remote_script.clone(), local_script.clone()),
    )
    .unwrap();
    let remote_fee = crate::fiber::fee::checked_calculate_shutdown_tx_fee(
        DEFAULT_COMMITMENT_FEE_RATE,
        &None,
        (local_script, remote_script),
    )
    .unwrap();
    signer
        .authorize_close(fiber_lsp_sdk::CloseAuthorization {
            fee: local_fee + remote_fee,
            local_fee_share: local_fee,
            remote_fee_share: remote_fee,
        })
        .await
        .unwrap();
    call!(public_node.network_actor, message).unwrap().unwrap();

    // State checkpoint: wait until entering SendClosingSigned.
    wait_until_async_timeout(|| async {
        matches!(
            get_signing_status(&tenant, channel_id)
                .await
                .map(|r| r.status),
            Ok(ChannelSigningStatus::SignatureRequired {
                transition: ChannelSigningTransition::SendClosingSigned,
                ..
            })
        )
    })
    .await;
    let pre_req = match get_signing_status(&tenant, channel_id)
        .await
        .unwrap()
        .status
    {
        ChannelSigningStatus::SignatureRequired { request_id, .. } => request_id,
        _ => unreachable!(),
    };

    tenant.restart().await;

    let post_status = get_signing_status(&tenant, channel_id)
        .await
        .unwrap()
        .status;
    match post_status {
        ChannelSigningStatus::SignatureRequired {
            request_id,
            transition,
            ..
        } => {
            assert_eq!(request_id, pre_req);
            assert_eq!(transition, ChannelSigningTransition::SendClosingSigned);
        }
        _ => panic!("tenant failed to restore SendClosingSigned"),
    }

    tenant.connect_to(&mut public_node).await;

    let applied = sign_and_submit(&tenant, &signer, channel_id, post_status).await;
    assert_eq!(applied, SubmitChannelSignatureResult::Applied);

    wait_until_async_timeout(|| async {
        let state = tenant.get_channel_actor_state(channel_id);
        matches!(
            state.state,
            ChannelState::ShuttingDown(ShuttingDownFlags::WAITING_COMMITMENT_CONFIRMATION)
                | ChannelState::Closed(_)
        )
    })
    .await;
}

/// A6: Tenant restarts while paused awaiting SignChannelAnnouncement signature.
#[tokio::test]
async fn test_tenant_restart_sign_channel_announcement() {
    init_tracing();
    let (_restartable, signer) = RestartableExternalSigner::create().await;
    // Establish a public channel.
    let ([mut tenant, mut public_node], channel_id) =
        setup_restartable_external_channel(true, &signer).await;

    // State checkpoint: wait until entering SignChannelAnnouncement.
    wait_until_async_timeout(|| async {
        matches!(
            get_signing_status(&tenant, channel_id)
                .await
                .map(|r| r.status),
            Ok(ChannelSigningStatus::SignatureRequired {
                transition: ChannelSigningTransition::SignChannelAnnouncement,
                ..
            })
        )
    })
    .await;
    let pre_req = match get_signing_status(&tenant, channel_id)
        .await
        .unwrap()
        .status
    {
        ChannelSigningStatus::SignatureRequired { request_id, .. } => request_id,
        _ => unreachable!(),
    };

    // The peer's announcement can only be queued while our external signature
    // is pending. Restart drops that runtime queue, so recovery must replay the
    // peer's cached signature rather than rely on a reply from a Ready channel.
    wait_until_async_timeout(|| async {
        public_node
            .get_channel_actor_state(channel_id)
            .public_channel_info
            .as_ref()
            .is_some_and(|info| info.local_channel_announcement_signature.is_some())
    })
    .await;
    let peer_signature = public_node
        .get_channel_actor_state(channel_id)
        .public_channel_info
        .as_ref()
        .unwrap()
        .local_channel_announcement_signature
        .clone()
        .expect("peer has a cached announcement signature to replay");
    assert!(tenant
        .get_channel_actor_state(channel_id)
        .public_channel_info
        .as_ref()
        .unwrap()
        .remote_channel_announcement_signature
        .is_none());

    tenant.restart().await;

    let post_status = get_signing_status(&tenant, channel_id)
        .await
        .unwrap()
        .status;
    match post_status {
        ChannelSigningStatus::SignatureRequired {
            request_id,
            transition,
            ..
        } => {
            assert_eq!(request_id, pre_req);
            assert_eq!(
                transition,
                ChannelSigningTransition::SignChannelAnnouncement
            );
        }
        _ => panic!("tenant failed to restore SignChannelAnnouncement"),
    }
    assert!(tenant
        .get_channel_actor_state(channel_id)
        .public_channel_info
        .as_ref()
        .unwrap()
        .remote_channel_announcement_signature
        .is_none());

    tenant.connect_to(&mut public_node).await;

    let applied = sign_and_submit(&tenant, &signer, channel_id, post_status).await;
    assert_eq!(applied, SubmitChannelSignatureResult::Applied);

    assert!(
        wait_for_external_signer_recovery(&tenant, &public_node, &signer, channel_id, &[]).await,
        "both peers must finish reestablishment and announcement signing"
    );
    for node in [&tenant, &public_node] {
        let state = node.get_channel_actor_state(channel_id);
        assert!(state
            .public_channel_info
            .as_ref()
            .and_then(|info| info.channel_announcement.as_ref())
            .is_some_and(|announcement| announcement.is_signed()));
        assert!(node.get_triggered_unexpected_events().await.is_empty());
    }
    assert_eq!(
        tenant
            .get_channel_actor_state(channel_id)
            .public_channel_info
            .as_ref()
            .unwrap()
            .remote_channel_announcement_signature,
        Some(peer_signature),
        "reconnect must recover the peer's cached announcement signature"
    );
}

// =========================================================================
// Suite B: External Signer Crash & Restart Tests
// =========================================================================

/// B1: Signer crashes and restarts during SendCommitmentSigned.
#[tokio::test]
async fn test_signer_restart_send_commitment_signed() {
    init_tracing();
    let (restartable, signer) = RestartableExternalSigner::create().await;
    let ([tenant, public_node], channel_id) =
        setup_restartable_external_channel(false, &signer).await;

    let payment = tenant
        .send_payment_keysend(&public_node, 10_000, false)
        .await
        .expect("start keysend");
    approve_fixture_keysend(&signer, &tenant, payment.payment_hash, 10_000, false).await;

    wait_until_async_timeout(|| async {
        matches!(
            get_signing_status(&tenant, channel_id)
                .await
                .map(|r| r.status),
            Ok(ChannelSigningStatus::SignatureRequired {
                transition: ChannelSigningTransition::SendCommitmentSigned,
                ..
            })
        )
    })
    .await;

    // Action: external signer service crashes.
    drop(signer);

    // Restart signer service from persistent snapshot.
    let restored_signer = restartable.restart().await;

    let status = get_signing_status(&tenant, channel_id)
        .await
        .unwrap()
        .status;
    let applied = sign_and_submit(&tenant, &restored_signer, channel_id, status).await;
    assert_eq!(applied, SubmitChannelSignatureResult::Applied);

    let recovered = wait_for_external_signer_recovery(
        &tenant,
        &public_node,
        &restored_signer,
        channel_id,
        &[(&tenant, payment.payment_hash)],
    )
    .await;
    assert!(recovered, "payment completes with restored signer");
}

/// B2: Signer crashes and restarts during CompleteReceivedCommitment.
#[tokio::test]
async fn test_signer_restart_complete_received_commitment() {
    init_tracing();
    let (restartable, signer) = RestartableExternalSigner::create().await;
    let ([tenant, public_node], channel_id) =
        setup_restartable_external_channel(false, &signer).await;

    let payment = public_node
        .send_payment_keysend(&tenant, 10_000, false)
        .await
        .expect("start inbound keysend");
    approve_fixture_keysend(&signer, &public_node, payment.payment_hash, 10_000, true).await;

    wait_until_async_timeout(|| async {
        matches!(
            get_signing_status(&tenant, channel_id)
                .await
                .map(|r| r.status),
            Ok(ChannelSigningStatus::SignatureRequired {
                transition: ChannelSigningTransition::CompleteReceivedCommitment,
                ..
            })
        )
    })
    .await;

    drop(signer);
    let restored_signer = restartable.restart().await;

    let status = get_signing_status(&tenant, channel_id)
        .await
        .unwrap()
        .status;
    let applied = sign_and_submit(&tenant, &restored_signer, channel_id, status).await;
    assert_eq!(applied, SubmitChannelSignatureResult::Applied);

    let recovered = wait_for_external_signer_recovery(
        &tenant,
        &public_node,
        &restored_signer,
        channel_id,
        &[(&public_node, payment.payment_hash)],
    )
    .await;
    assert!(recovered, "inbound payment completes with restored signer");
}

/// B3: Signer crashes and restarts during SendRevokeAndAck.
#[tokio::test]
async fn test_signer_restart_send_revoke_and_ack() {
    init_tracing();
    let (restartable, signer) = RestartableExternalSigner::create().await;
    let ([tenant, public_node], channel_id) =
        setup_restartable_external_channel(false, &signer).await;

    let payment = public_node
        .send_payment_keysend(&tenant, 10_000, false)
        .await
        .expect("start inbound keysend");
    approve_fixture_keysend(&signer, &public_node, payment.payment_hash, 10_000, true).await;

    wait_until_async_timeout(|| async {
        matches!(
            get_signing_status(&tenant, channel_id)
                .await
                .map(|r| r.status),
            Ok(ChannelSigningStatus::SignatureRequired {
                transition: ChannelSigningTransition::CompleteReceivedCommitment,
                ..
            })
        )
    })
    .await;
    let s1 = get_signing_status(&tenant, channel_id)
        .await
        .unwrap()
        .status;
    sign_and_submit(&tenant, &signer, channel_id, s1).await;

    wait_until_async_timeout(|| async {
        matches!(
            get_signing_status(&tenant, channel_id)
                .await
                .map(|r| r.status),
            Ok(ChannelSigningStatus::SignatureRequired {
                transition: ChannelSigningTransition::SendRevokeAndAck,
                ..
            })
        )
    })
    .await;

    drop(signer);
    let restored_signer = restartable.restart().await;

    let status = get_signing_status(&tenant, channel_id)
        .await
        .unwrap()
        .status;
    let applied = sign_and_submit(&tenant, &restored_signer, channel_id, status).await;
    assert_eq!(applied, SubmitChannelSignatureResult::Applied);

    let recovered = wait_for_external_signer_recovery(
        &tenant,
        &public_node,
        &restored_signer,
        channel_id,
        &[(&public_node, payment.payment_hash)],
    )
    .await;
    assert!(recovered, "revocation completes with restored signer");
}

/// B4: Signer crashes and restarts during CompleteReceivedRevokeAndAck.
#[tokio::test]
async fn test_signer_restart_complete_received_revoke_and_ack() {
    init_tracing();
    let (restartable, signer) = RestartableExternalSigner::create().await;
    let ([tenant, public_node], channel_id) =
        setup_restartable_external_channel(false, &signer).await;

    let payment = tenant
        .send_payment_keysend(&public_node, 10_000, false)
        .await
        .expect("start keysend");
    approve_fixture_keysend(&signer, &tenant, payment.payment_hash, 10_000, false).await;

    wait_until_async_timeout(|| async {
        matches!(
            get_signing_status(&tenant, channel_id)
                .await
                .map(|r| r.status),
            Ok(ChannelSigningStatus::SignatureRequired {
                transition: ChannelSigningTransition::SendCommitmentSigned,
                ..
            })
        )
    })
    .await;
    let s1 = get_signing_status(&tenant, channel_id)
        .await
        .unwrap()
        .status;
    sign_and_submit(&tenant, &signer, channel_id, s1).await;

    wait_until_async_timeout(|| async {
        matches!(
            get_signing_status(&tenant, channel_id)
                .await
                .map(|r| r.status),
            Ok(ChannelSigningStatus::SignatureRequired {
                transition: ChannelSigningTransition::CompleteReceivedRevokeAndAck,
                ..
            })
        )
    })
    .await;

    drop(signer);
    let restored_signer = restartable.restart().await;

    let status = get_signing_status(&tenant, channel_id)
        .await
        .unwrap()
        .status;
    let applied = sign_and_submit(&tenant, &restored_signer, channel_id, status).await;
    assert_eq!(applied, SubmitChannelSignatureResult::Applied);

    let recovered = wait_for_external_signer_recovery(
        &tenant,
        &public_node,
        &restored_signer,
        channel_id,
        &[(&tenant, payment.payment_hash)],
    )
    .await;
    assert!(
        recovered,
        "CompleteReceivedRevokeAndAck succeeds with restored signer"
    );
}

/// B5: Signer crashes and restarts during SendClosingSigned.
#[tokio::test]
async fn test_signer_restart_send_closing_signed() {
    init_tracing();
    let (restartable, signer) = RestartableExternalSigner::create().await;
    let ([tenant, public_node], channel_id) =
        setup_restartable_external_channel(false, &signer).await;

    let message = |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::ControlFiberChannel(
            ChannelCommandWithId {
                channel_id,
                command: ChannelCommand::Shutdown(
                    ShutdownCommand {
                        close_script: None,
                        fee_rate: Some(FeeRate::from_u64(DEFAULT_COMMITMENT_FEE_RATE)),
                        force: false,
                    },
                    rpc_reply,
                ),
            },
        ))
    };
    let opening = tenant.get_channel_actor_state(channel_id);
    let local_script = opening.get_local_shutdown_script();
    let remote_script = opening.get_remote_shutdown_script();
    let local_fee = crate::fiber::fee::checked_calculate_shutdown_tx_fee(
        0,
        &None,
        (remote_script.clone(), local_script.clone()),
    )
    .unwrap();
    let remote_fee = crate::fiber::fee::checked_calculate_shutdown_tx_fee(
        DEFAULT_COMMITMENT_FEE_RATE,
        &None,
        (local_script, remote_script),
    )
    .unwrap();
    signer
        .authorize_close(fiber_lsp_sdk::CloseAuthorization {
            fee: local_fee + remote_fee,
            local_fee_share: local_fee,
            remote_fee_share: remote_fee,
        })
        .await
        .unwrap();
    call!(public_node.network_actor, message).unwrap().unwrap();

    wait_until_async_timeout(|| async {
        matches!(
            get_signing_status(&tenant, channel_id)
                .await
                .map(|r| r.status),
            Ok(ChannelSigningStatus::SignatureRequired {
                transition: ChannelSigningTransition::SendClosingSigned,
                ..
            })
        )
    })
    .await;

    drop(signer);
    let restored_signer = restartable.restart().await;

    let status = get_signing_status(&tenant, channel_id)
        .await
        .unwrap()
        .status;
    let applied = sign_and_submit(&tenant, &restored_signer, channel_id, status).await;
    assert_eq!(applied, SubmitChannelSignatureResult::Applied);

    wait_until_async_timeout(|| async {
        let state = tenant.get_channel_actor_state(channel_id);
        matches!(
            state.state,
            ChannelState::ShuttingDown(ShuttingDownFlags::WAITING_COMMITMENT_CONFIRMATION)
                | ChannelState::Closed(_)
        )
    })
    .await;
}

/// B6: Signer crashes and restarts during SignChannelAnnouncement.
#[tokio::test]
async fn test_signer_restart_sign_channel_announcement() {
    init_tracing();
    let (restartable, signer) = RestartableExternalSigner::create().await;
    let ([tenant, _public_node], channel_id) =
        setup_restartable_external_channel(true, &signer).await;

    wait_until_async_timeout(|| async {
        matches!(
            get_signing_status(&tenant, channel_id)
                .await
                .map(|r| r.status),
            Ok(ChannelSigningStatus::SignatureRequired {
                transition: ChannelSigningTransition::SignChannelAnnouncement,
                ..
            })
        )
    })
    .await;

    drop(signer);
    let restored_signer = restartable.restart().await;

    let status = get_signing_status(&tenant, channel_id)
        .await
        .unwrap()
        .status;
    let applied = sign_and_submit(&tenant, &restored_signer, channel_id, status).await;
    assert_eq!(applied, SubmitChannelSignatureResult::Applied);

    wait_until_async_timeout(|| async {
        let state = tenant.get_channel_actor_state(channel_id);
        matches!(state.state, ChannelState::ChannelReady)
    })
    .await;
}

// A hand-driven actor makes the deadline/submission ordering deterministic: live
// nodes are stopped after the immutable signing checkpoint, before advancing time.
struct DeadlineChannelProbe;

#[async_trait::async_trait]
impl ractor::Actor for DeadlineChannelProbe {
    type Msg = crate::fiber::channel::ChannelActorMessage;
    type State = ();
    type Arguments = ();

    async fn pre_start(
        &self,
        _: ractor::ActorRef<Self::Msg>,
        _: (),
    ) -> Result<(), ractor::ActorProcessingErr> {
        Ok(())
    }
}

struct DeadlineNetworkProbe;

#[tokio::test]
async fn test_external_signer_buffer_overflow_disconnects_and_recovers() {
    use crate::fiber::channel::ChannelActorMessage;
    use crate::fiber::types::{FiberChannelMessage, TxAbort};
    use crate::NetworkServiceEvent;

    init_tracing();
    let (_restartable, signer) = RestartableExternalSigner::create().await;
    let ([mut tenant, mut public_node], channel_id) =
        setup_restartable_external_channel(false, &signer).await;
    let payment = tenant
        .send_payment_keysend(&public_node, 10_000, false)
        .await
        .unwrap();
    approve_fixture_keysend(&signer, &tenant, payment.payment_hash, 10_000, false).await;
    wait_until_async_timeout(|| async {
        matches!(
            get_signing_status(&tenant, channel_id)
                .await
                .unwrap()
                .status,
            ChannelSigningStatus::SignatureRequired {
                transition: ChannelSigningTransition::SendCommitmentSigned,
                ..
            }
        )
    })
    .await;
    let status = get_signing_status(&tenant, channel_id)
        .await
        .unwrap()
        .status;
    let submission = prepare_hosted_signature(&signer, channel_id, status).await;
    let actor = tenant.get_channel_actor(channel_id).await.unwrap();
    // The 257th message exceeds the 256-entry pending peer-message buffer.
    for _ in 0..257 {
        actor
            .send_message(ChannelActorMessage::PeerMessage(
                FiberChannelMessage::TxAbort(TxAbort {
                    channel_id,
                    message: vec![],
                }),
            ))
            .unwrap();
    }
    // Wait for the channel actor to process the overflow before starting the
    // peer-disconnect timeout. Coverage builds can take over five seconds to
    // drain the injected messages.
    let _ = call!(actor, |tx| ChannelActorMessage::Test(
        TestChannelMessage::GetPendingMessages(tx)
    ))
    .unwrap();
    // This exercises the production Channel -> Fiber actor -> P2P disconnect path.
    tenant
        .expect_event(|event| {
            matches!(event,
                NetworkServiceEvent::PeerDisConnected(pubkey, _) if *pubkey == public_node.pubkey
            )
        })
        .await;
    let buffered = call!(actor, |tx| ChannelActorMessage::Test(
        TestChannelMessage::GetPendingMessages(tx)
    ))
    .unwrap();
    assert_eq!(buffered.pending_peer_message_count, 0);
    let persisted = tenant.get_channel_actor_state(channel_id);
    assert!(persisted.reestablishing);
    assert_eq!(
        persisted.signing_context.awaiting_signature().unwrap().0 .0,
        fiber_types::Hash256::from(submission.request_id)
    );
    // The request survives the disconnect, including its original request ID.
    assert_eq!(
        submit_signature(&tenant, submission).await.unwrap(),
        SubmitChannelSignatureResult::Applied
    );
    tenant.connect_to(&mut public_node).await;
    assert!(
        wait_for_external_signer_recovery(
            &tenant,
            &public_node,
            &signer,
            channel_id,
            &[(&tenant, payment.payment_hash)],
        )
        .await,
        "overflow disconnect must allow signing and payment recovery after reconnect"
    );
}

/// Crash after accepting a signature, before running its protocol continuation.
#[tokio::test]
async fn test_tenant_restart_after_accepting_revoke_signature() {
    Box::pin(check_restart_after_accepting_signature(
        ChannelSigningTransition::SendRevokeAndAck,
    ))
    .await;
}

#[tokio::test]
async fn test_tenant_restart_after_accepting_commitment_signature() {
    Box::pin(check_restart_after_accepting_signature(
        ChannelSigningTransition::SendCommitmentSigned,
    ))
    .await;
}

#[tokio::test]
async fn test_tenant_restart_after_accepting_received_commitment_signature() {
    Box::pin(check_restart_after_accepting_signature(
        ChannelSigningTransition::CompleteReceivedCommitment,
    ))
    .await;
}

#[tokio::test]
async fn test_tenant_restart_after_accepting_received_revoke_signature() {
    Box::pin(check_restart_after_accepting_signature(
        ChannelSigningTransition::CompleteReceivedRevokeAndAck,
    ))
    .await;
}

async fn check_restart_after_accepting_signature(checkpoint: ChannelSigningTransition) {
    use crate::fiber::channel::{ChannelActor, ChannelActorStateStore};
    use crate::fiber::channel_signer::SignerNotification;
    use crate::fiber::FiberActorRef;
    use fiber_types::{NextChannelSignerMaterial, SignatureRequestId};
    use ractor::Actor;

    init_tracing();
    let (_restartable, signer) = RestartableExternalSigner::create().await;
    let ([mut tenant, mut public_node], channel_id) =
        setup_restartable_external_channel(false, &signer).await;
    let outbound = matches!(
        checkpoint,
        ChannelSigningTransition::SendCommitmentSigned
            | ChannelSigningTransition::CompleteReceivedRevokeAndAck
    );
    let payer = if outbound { &tenant } else { &public_node };
    let receiver = if outbound { &public_node } else { &tenant };
    let payment = payer
        .send_payment_keysend(receiver, 10_000, false)
        .await
        .unwrap();
    approve_fixture_keysend(&signer, payer, payment.payment_hash, 10_000, !outbound).await;
    wait_until_async_timeout(|| async {
        let status = get_signing_status(&tenant, channel_id)
            .await
            .unwrap()
            .status;
        if let ChannelSigningStatus::SignatureRequired { transition, .. } = &status {
            if *transition == checkpoint {
                return true;
            }
            sign_and_submit(&tenant, &signer, channel_id, status).await;
        }
        false
    })
    .await;
    let status = get_signing_status(&tenant, channel_id)
        .await
        .unwrap()
        .status;
    let submission = prepare_hosted_signature(&signer, channel_id, status).await;
    tenant.stop().await;
    let mut state = tenant.store.get_channel_actor_state(&channel_id).unwrap();
    let previous_numbers = state.commitment_numbers;
    let previous_ack = state.session.last_ack.clone();
    let (sender, _messages) = tokio::sync::mpsc::unbounded_channel();
    let (network, network_task) = Actor::spawn(None, DeadlineNetworkProbe, sender)
        .await
        .unwrap();
    let network_ref = FiberActorRef::from_network(&network);
    state.network = Some(network_ref.clone());
    let channel = ChannelActor::new(
        tenant.pubkey,
        public_node.pubkey,
        network_ref,
        tenant.store.clone(),
        None,
    );
    let (myself, actor_task) = Actor::spawn(None, DeadlineChannelProbe, ()).await.unwrap();
    let material = submission.next_material.clone().unwrap();
    let request_id = SignatureRequestId(submission.request_id.into());
    let notification = SignerNotification::ChannelSignatureReady {
        channel_id,
        request_id,
        signature: Ok(musig2::PartialSignature::from_slice(&submission.partial_signature).unwrap()),
        next_material: Some(NextChannelSignerMaterial {
            v2_nonces: material
                .v2_nonces
                .iter()
                .map(|n| musig2::PubNonce::from_bytes(n).unwrap())
                .collect(),
            commitment_points: material
                .commitment_points
                .iter()
                .map(|(n, p)| (*n, (*p).try_into().unwrap()))
                .collect(),
            next_commitment_point: material
                .next_commitment_point
                .map(|p| p.try_into().unwrap()),
            next_commitment_nonce: material
                .next_commitment_nonce
                .map(|n| musig2::PubNonce::from_bytes(&n).unwrap()),
            next_revocation_nonce: material
                .next_revocation_nonce
                .map(|n| musig2::PubNonce::from_bytes(&n).unwrap()),
        }),
        rpc_reply: None,
    };
    channel
        .validate_and_checkpoint_signer_notification(
            &myself,
            &mut state,
            notification,
            crate::now_timestamp_as_millis_u64(),
        )
        .await
        .unwrap()
        .unwrap();
    // Discard all runtime state at the exact persistence boundary.
    let persisted = tenant.store.get_channel_actor_state(&channel_id).unwrap();
    assert_eq!(persisted.commitment_numbers, previous_numbers);
    assert_eq!(
        persisted.session.last_ack.as_ref().map(|a| a.as_slice()),
        previous_ack.as_ref().map(|a| a.as_slice())
    );
    assert!(
        persisted.signing_context.is_awaiting_signature(),
        "accepted signature must retain its continuation until protocol state is durable"
    );
    assert_eq!(
        persisted.signing_context.last_applied().unwrap().request_id,
        request_id
    );
    drop(state);
    myself.stop(None);
    network.stop(None);
    actor_task.await.unwrap();
    network_task.await.unwrap();

    tenant.start().await;
    // Recovery must consume the saved signature without asking the phone to resubmit.
    wait_until_async_timeout(|| async {
        tenant
            .store
            .get_channel_actor_state(&channel_id)
            .is_some_and(|state| {
                state
                    .signing_context
                    .last_applied()
                    .is_some_and(|receipt| receipt.request_id == request_id)
                    && state
                        .signing_context
                        .pending_signature
                        .as_ref()
                        .is_none_or(|pending| pending.request_id != request_id)
            })
    })
    .await;
    assert_eq!(
        submit_signature(&tenant, submission).await.unwrap(),
        SubmitChannelSignatureResult::AlreadyApplied
    );
    let recovered = tenant.store.get_channel_actor_state(&channel_id).unwrap();
    assert_eq!(
        recovered.commitment_numbers.local,
        previous_numbers.local
            + u64::from(checkpoint == ChannelSigningTransition::CompleteReceivedRevokeAndAck)
    );
    assert_eq!(
        recovered.commitment_numbers.remote,
        previous_numbers.remote
            + u64::from(checkpoint == ChannelSigningTransition::SendRevokeAndAck)
    );
    tenant.connect_to(&mut public_node).await;
    assert!(
        wait_for_external_signer_recovery(
            &tenant,
            &public_node,
            &signer,
            channel_id,
            &[(
                if outbound { &tenant } else { &public_node },
                payment.payment_hash
            )],
        )
        .await,
        "accepted signature must recover and settle the payment"
    );
}

#[async_trait::async_trait]
impl ractor::Actor for DeadlineNetworkProbe {
    type Msg = NetworkActorMessage;
    type State = tokio::sync::mpsc::UnboundedSender<NetworkActorMessage>;
    type Arguments = Self::State;

    async fn pre_start(
        &self,
        _: ractor::ActorRef<Self::Msg>,
        sender: Self::Arguments,
    ) -> Result<Self::State, ractor::ActorProcessingErr> {
        Ok(sender)
    }

    async fn handle(
        &self,
        _: ractor::ActorRef<Self::Msg>,
        message: Self::Msg,
        sender: &mut Self::State,
    ) -> Result<(), ractor::ActorProcessingErr> {
        let _ = sender.send(message);
        Ok(())
    }
}

async fn check_signature_deadline(
    submit_first: bool,
    after_expiry: bool,
    checkpoint: ChannelSigningTransition,
) {
    use crate::fiber::channel::{ChannelActor, ChannelActorStateStore, ChannelEvent};
    use crate::fiber::channel_signer::SignerNotification;
    use crate::fiber::network::FiberActorEvent;
    use crate::fiber::{FiberActorMessage, FiberActorRef};
    use fiber_types::SignatureRequestId;
    use ractor::Actor;

    init_tracing();
    let (_restartable, signer) = RestartableExternalSigner::create().await;
    let ([mut tenant, mut public_node], channel_id) =
        setup_restartable_external_channel(false, &signer).await;
    let deadline_payment = public_node
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(tenant.pubkey),
            amount: Some(10_000),
            keysend: Some(true),
            max_fee_rate: Some(1000),
            final_tlc_expiry_delta: Some(MIN_TLC_EXPIRY_DELTA + 120_000),
            ..Default::default()
        })
        .await
        .expect("start inbound payment");
    approve_fixture_keysend(
        &signer,
        &public_node,
        deadline_payment.payment_hash,
        10_000,
        true,
    )
    .await;
    wait_until_async_timeout(|| async {
        let status = get_signing_status(&tenant, channel_id)
            .await
            .unwrap()
            .status;
        if let ChannelSigningStatus::SignatureRequired { transition, .. } = &status {
            if *transition == checkpoint {
                return true;
            }
            sign_and_submit(&tenant, &signer, channel_id, status).await;
        }
        false
    })
    .await;
    let status = get_signing_status(&tenant, channel_id)
        .await
        .unwrap()
        .status;
    let submission = prepare_hosted_signature(&signer, channel_id, status).await;
    tenant.stop().await;
    public_node.stop().await;
    let mut state = tenant.get_channel_actor_state(channel_id);
    let deadline = state.pending_tlc_signature_deadline().unwrap();
    assert!(!state.signature_tlc_deadline_reached(deadline - 1));
    assert!(state.signature_tlc_deadline_reached(deadline));
    let previous_tx = state.latest_commitment_transaction().unwrap();
    let previous_numbers = state.commitment_numbers;
    let (sender, mut messages) = tokio::sync::mpsc::unbounded_channel();
    let (network, network_task) = Actor::spawn(None, DeadlineNetworkProbe, sender)
        .await
        .unwrap();
    let network_ref = FiberActorRef::from_network(&network);
    state.network = Some(network_ref.clone());
    let channel = ChannelActor::new(
        tenant.pubkey,
        public_node.pubkey,
        network_ref,
        tenant.store.clone(),
        None,
    );
    let (myself, actor_task) = Actor::spawn(None, DeadlineChannelProbe, ()).await.unwrap();
    // A rejected shutdown must leave the immutable request available for retry.
    let ready_state = state.state;
    state.state = ChannelState::NegotiatingFunding(fiber_types::NegotiatingFundingFlags::empty());
    assert!(channel
        .handle_shutdown_command(
            &mut state,
            ShutdownCommand {
                close_script: None,
                fee_rate: None,
                force: true,
            }
        )
        .await
        .is_err());
    assert!(state.signing_context.is_awaiting_signature());
    state.state = ready_state;
    let saved_incoming = state.session.incoming.take();
    let saved_pending_incoming = state.session.pending_incoming.take();
    assert!(channel
        .handle_shutdown_command(
            &mut state,
            ShutdownCommand {
                close_script: None,
                fee_rate: None,
                force: true,
            }
        )
        .await
        .is_err());
    assert!(state.signing_context.is_awaiting_signature());
    state.session.incoming = saved_incoming;
    state.session.pending_incoming = saved_pending_incoming;

    let (reply, receive) = tokio::sync::oneshot::channel();
    let notification = SignerNotification::ChannelSignatureReady {
        channel_id,
        request_id: SignatureRequestId(submission.request_id.into()),
        signature: Ok(musig2::PartialSignature::from_slice(&submission.partial_signature).unwrap()),
        next_material: None,
        rpc_reply: Some(reply.into()),
    };
    if !submit_first {
        // Move only the stored TLC clock boundary for maintenance, which reads wall time.
        // The original signed commitment is retained and must be broadcast unchanged.
        for tlc in &mut state.tlc_state.received_tlcs.tlcs {
            tlc.expiry = 0;
        }
        channel
            .handle_event(&myself, &mut state, ChannelEvent::MaintainChannelTlcs)
            .await
            .unwrap();
    }
    let submitted_at = if after_expiry {
        state
            .tlc_state
            .received_tlcs
            .tlcs
            .iter()
            .map(|tlc| tlc.expiry)
            .min()
            .unwrap()
            .saturating_add(1)
    } else {
        deadline
    };
    let error = channel
        .handle_signer_notification_at(&myself, &mut state, notification, submitted_at)
        .await
        .unwrap_err();
    if submit_first {
        assert!(error.to_string().contains("signature request expired"));
    }
    assert!(receive.await.unwrap().is_err());
    assert!(matches!(
        state.state,
        ChannelState::ShuttingDown(ShuttingDownFlags::WAITING_COMMITMENT_CONFIRMATION)
    ));
    assert!(!state.signing_context.is_awaiting_signature());
    assert_eq!(state.commitment_numbers, previous_numbers);
    assert_eq!(
        state
            .latest_commitment_transaction()
            .as_ref()
            .unwrap()
            .as_slice(),
        previous_tx.as_slice()
    );
    assert!(!tenant
        .store
        .get_channel_actor_state(&channel_id)
        .unwrap()
        .signing_context
        .is_awaiting_signature());
    let closing_tx = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(NetworkActorMessage::Fiber(FiberActorMessage::Event(
                FiberActorEvent::ClosingTransactionPending(id, _, tx, true),
            ))) = messages.recv().await
            {
                assert_eq!(id, channel_id);
                break tx;
            }
        }
    })
    .await
    .expect("force close emits a transaction");
    assert_eq!(
        closing_tx.data().witnesses().as_slice(),
        previous_tx.witnesses().as_slice()
    );
    assert_eq!(
        closing_tx.data().raw().outputs().as_slice(),
        previous_tx.raw().outputs().as_slice()
    );
    assert_eq!(
        closing_tx.data().raw().inputs().as_slice(),
        previous_tx.raw().inputs().as_slice()
    );
    myself.stop(None);
    network.stop(None);
    actor_task.await.unwrap();
    network_task.await.unwrap();
}

#[tokio::test]
async fn test_signature_submitted_at_safety_deadline_before_maintenance() {
    Box::pin(check_signature_deadline(
        true,
        false,
        ChannelSigningTransition::CompleteReceivedCommitment,
    ))
    .await;
}

#[tokio::test]
async fn test_maintenance_before_signature_rejects_stale_request() {
    Box::pin(check_signature_deadline(
        false,
        false,
        ChannelSigningTransition::CompleteReceivedCommitment,
    ))
    .await;
}

#[tokio::test]
async fn test_signature_submitted_after_tlc_expiry_before_maintenance() {
    Box::pin(check_signature_deadline(
        true,
        true,
        ChannelSigningTransition::CompleteReceivedCommitment,
    ))
    .await;
}

#[tokio::test]
async fn test_signature_deadline_while_awaiting_send_revoke_uses_latest_commitment() {
    Box::pin(check_signature_deadline(
        true,
        false,
        ChannelSigningTransition::SendRevokeAndAck,
    ))
    .await;
}

#[tokio::test]
async fn test_signature_deadline_while_awaiting_send_commitment() {
    Box::pin(check_signature_deadline(
        true,
        false,
        ChannelSigningTransition::SendCommitmentSigned,
    ))
    .await;
}

#[tokio::test]
async fn test_signature_deadline_while_awaiting_received_revoke() {
    Box::pin(check_signature_deadline(
        true,
        false,
        ChannelSigningTransition::CompleteReceivedRevokeAndAck,
    ))
    .await;
}

#[tokio::test]
async fn test_internal_channel_maintenance_force_closes_stalled_local_announced_tlc() {
    use crate::fiber::channel::{ChannelActor, ChannelEvent};
    use crate::fiber::network::FiberActorEvent;
    use crate::fiber::{FiberActorMessage, FiberActorRef};
    use ractor::Actor;

    init_tracing();
    let (_restartable, signer) = RestartableExternalSigner::create().await;
    let ([mut tenant, mut public_node], channel_id) =
        setup_restartable_external_channel(false, &signer).await;

    let payment = public_node
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(tenant.pubkey),
            amount: Some(10_000),
            keysend: Some(true),
            max_fee_rate: Some(1000),
            final_tlc_expiry_delta: Some(MIN_TLC_EXPIRY_DELTA + 120_000),
            ..Default::default()
        })
        .await
        .expect("start inbound payment");
    approve_fixture_keysend(&signer, &public_node, payment.payment_hash, 10_000, true).await;

    // Wait until tenant pauses at external signing, leaving public_node's offered TLC
    // in LocalAnnounced + waiting_ack = true.
    wait_until_async_timeout(|| async {
        matches!(
            get_signing_status(&tenant, channel_id)
                .await
                .unwrap()
                .status,
            ChannelSigningStatus::SignatureRequired {
                transition: ChannelSigningTransition::CompleteReceivedCommitment,
                ..
            }
        )
    })
    .await;

    let mut public_state = public_node.get_channel_actor_state(channel_id);
    assert!(public_state.tlc_state.waiting_ack);
    assert!(public_state
        .tlc_state
        .offered_tlcs
        .tlcs
        .iter()
        .any(|tlc| tlc.outbound_status() == fiber_types::OutboundTlcStatus::LocalAnnounced));

    tenant.stop().await;
    public_node.stop().await;

    let previous_tx = public_state.latest_commitment_transaction().unwrap();
    public_state.ephemeral_config.is_internal_channel = true;
    for tlc in &mut public_state.tlc_state.offered_tlcs.tlcs {
        tlc.expiry = 0;
    }

    let (sender, mut messages) = tokio::sync::mpsc::unbounded_channel();
    let (network, network_task) = Actor::spawn(None, DeadlineNetworkProbe, sender)
        .await
        .unwrap();
    let network_ref = FiberActorRef::from_network(&network);
    public_state.network = Some(network_ref.clone());
    let channel = ChannelActor::new(
        public_node.pubkey,
        tenant.pubkey,
        network_ref,
        public_node.store.clone(),
        None,
    );
    let (myself, actor_task) = Actor::spawn(None, DeadlineChannelProbe, ()).await.unwrap();

    channel
        .handle_event(
            &myself,
            &mut public_state,
            ChannelEvent::MaintainChannelTlcs,
        )
        .await
        .unwrap();

    assert!(matches!(
        public_state.state,
        ChannelState::ShuttingDown(ShuttingDownFlags::WAITING_COMMITMENT_CONFIRMATION)
    ));
    let closing_tx = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(NetworkActorMessage::Fiber(FiberActorMessage::Event(
                FiberActorEvent::ClosingTransactionPending(id, _, tx, true),
            ))) = messages.recv().await
            {
                assert_eq!(id, channel_id);
                break tx;
            }
        }
    })
    .await
    .expect("internal channel force close emits closing transaction");
    assert_eq!(
        closing_tx.data().witnesses().as_slice(),
        previous_tx.witnesses().as_slice()
    );

    myself.stop(None);
    network.stop(None);
    actor_task.await.unwrap();
    network_task.await.unwrap();
}

#[tokio::test]
async fn test_slow_external_signer_during_received_revoke_does_not_trigger_peer_timeout() {
    Box::pin(async {
        use crate::fiber::channel::{ChannelActor, ChannelEvent, PEER_CHANNEL_RESPONSE_TIMEOUT};
        use crate::fiber::channel_signer::SignerNotification;
        use crate::fiber::{FiberActorMessage, FiberActorRef};
        use fiber_types::{NextChannelSignerMaterial, SignatureRequestId};
        use ractor::Actor;

        init_tracing();
        let (_restartable, signer) = RestartableExternalSigner::create().await;
        let ([mut tenant, mut public_node], channel_id) =
            setup_restartable_external_channel(false, &signer).await;

        let payment = tenant
            .send_payment_keysend(&public_node, 10_000, false)
            .await
            .expect("start keysend");
        approve_fixture_keysend(&signer, &tenant, payment.payment_hash, 10_000, false).await;

        wait_until_async_timeout(|| async {
            matches!(
                get_signing_status(&tenant, channel_id)
                    .await
                    .map(|r| r.status),
                Ok(ChannelSigningStatus::SignatureRequired {
                    transition: ChannelSigningTransition::SendCommitmentSigned,
                    ..
                })
            )
        })
        .await;
        let s1 = get_signing_status(&tenant, channel_id)
            .await
            .unwrap()
            .status;
        sign_and_submit(&tenant, &signer, channel_id, s1).await;

        wait_until_async_timeout(|| async {
            matches!(
                get_signing_status(&tenant, channel_id)
                    .await
                    .map(|r| r.status),
                Ok(ChannelSigningStatus::SignatureRequired {
                    transition: ChannelSigningTransition::CompleteReceivedRevokeAndAck,
                    ..
                })
            )
        })
        .await;

        let status = get_signing_status(&tenant, channel_id)
            .await
            .unwrap()
            .status;
        let submission = prepare_hosted_signature(&signer, channel_id, status).await;

        tenant.stop().await;
        public_node.stop().await;

        let mut state = tenant.get_channel_actor_state(channel_id);
        assert!(state.tlc_state.waiting_ack);
        assert!(state.peer_response_wait_v2().is_some());
        assert!(state.signing_context.is_awaiting_signature());

        let stale_started = crate::now_timestamp_as_millis_u64()
            .saturating_sub(PEER_CHANNEL_RESPONSE_TIMEOUT + 5_000);
        state
            .session
            .outgoing
            .as_mut()
            .unwrap()
            .peer_wait_started_at = stale_started;
        state.waiting_peer_response = Some(stale_started);
        assert!(
            !state.peer_does_not_reply_ack_in_time(),
            "peer timeout must not fire while awaiting local external signature"
        );

        let (sender, mut messages) = tokio::sync::mpsc::unbounded_channel();
        let (network, network_task) = Actor::spawn(None, DeadlineNetworkProbe, sender)
            .await
            .unwrap();
        let network_ref = FiberActorRef::from_network(&network);
        state.network = Some(network_ref.clone());
        let channel = ChannelActor::new(
            tenant.pubkey,
            public_node.pubkey,
            network_ref,
            tenant.store.clone(),
            None,
        );
        let (myself, actor_task) = Actor::spawn(None, DeadlineChannelProbe, ()).await.unwrap();

        channel
            .handle_event(&myself, &mut state, ChannelEvent::CheckActiveChannel)
            .await
            .unwrap();
        channel
            .handle_event(&myself, &mut state, ChannelEvent::MaintainChannelTlcs)
            .await
            .unwrap();
        assert!(matches!(state.state, ChannelState::ChannelReady));
        assert!(state.signing_context.is_awaiting_signature());
        while let Ok(msg) = messages.try_recv() {
            assert!(
                !matches!(
                    msg,
                    NetworkActorMessage::Fiber(FiberActorMessage::Command(
                        FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                            command: ChannelCommand::Shutdown(
                                ShutdownCommand { force: true, .. },
                                _
                            ),
                            ..
                        })
                    )) | NetworkActorMessage::Fiber(FiberActorMessage::Event(
                        crate::fiber::network::FiberActorEvent::ClosingTransactionPending(
                            _,
                            _,
                            _,
                            true
                        )
                    ))
                ),
                "unexpected force-close message while awaiting external signature: {msg:?}"
            );
        }

        let material = submission.next_material.clone().unwrap();
        let notification = SignerNotification::ChannelSignatureReady {
            channel_id,
            request_id: SignatureRequestId(submission.request_id.into()),
            signature: Ok(
                musig2::PartialSignature::from_slice(&submission.partial_signature).unwrap(),
            ),
            next_material: Some(NextChannelSignerMaterial {
                v2_nonces: material
                    .v2_nonces
                    .iter()
                    .map(|n| musig2::PubNonce::from_bytes(n).unwrap())
                    .collect(),
                commitment_points: material
                    .commitment_points
                    .iter()
                    .map(|(n, p)| (*n, (*p).try_into().unwrap()))
                    .collect(),
                next_commitment_point: material
                    .next_commitment_point
                    .map(|p| p.try_into().unwrap()),
                next_commitment_nonce: material
                    .next_commitment_nonce
                    .map(|n| musig2::PubNonce::from_bytes(&n).unwrap()),
                next_revocation_nonce: material
                    .next_revocation_nonce
                    .map(|n| musig2::PubNonce::from_bytes(&n).unwrap()),
            }),
            rpc_reply: None,
        };
        channel
            .handle_signer_notification(&myself, &mut state, notification)
            .await
            .unwrap();
        assert!(!state.tlc_state.waiting_ack);
        assert!(!state.signing_context.is_awaiting_signature());
        assert!(state.peer_response_wait_v2().is_none());

        myself.stop(None);
        network.stop(None);
        actor_task.await.unwrap();
        network_task.await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn test_external_signer_resume_refreshes_and_enforces_remaining_peer_wait() {
    Box::pin(async {
        use crate::fiber::channel::{ChannelActor, ChannelEvent, PEER_CHANNEL_RESPONSE_TIMEOUT};
        use crate::fiber::channel_signer::SignerNotification;
        use crate::fiber::{FiberActorMessage, FiberActorRef};
        use fiber_types::{NextChannelSignerMaterial, SignatureRequestId};
        use ractor::Actor;

        init_tracing();
        let (_restartable, signer) = RestartableExternalSigner::create().await;
        let ([mut tenant, mut public_node], channel_id) =
            setup_restartable_external_channel(false, &signer).await;

        let outbound_payment = tenant
            .send_payment_keysend(&public_node, 10_000, false)
            .await
            .expect("start outbound keysend");
        approve_fixture_keysend(
            &signer,
            &tenant,
            outbound_payment.payment_hash,
            10_000,
            false,
        )
        .await;
        wait_until_async_timeout(|| async {
            matches!(
                get_signing_status(&tenant, channel_id)
                    .await
                    .map(|r| r.status),
                Ok(ChannelSigningStatus::SignatureRequired {
                    transition: ChannelSigningTransition::SendCommitmentSigned,
                    ..
                })
            )
        })
        .await;
        let s1 = get_signing_status(&tenant, channel_id)
            .await
            .unwrap()
            .status;
        let sub1 = prepare_hosted_signature(&signer, channel_id, s1).await;

        let inbound_payment = public_node
            .send_payment_keysend(&tenant, 10_000, false)
            .await
            .expect("start inbound keysend");
        approve_fixture_keysend(
            &signer,
            &public_node,
            inbound_payment.payment_hash,
            10_000,
            true,
        )
        .await;
        wait_until_async_timeout(|| async {
            let tenant_actor = tenant.get_channel_actor(channel_id).await.unwrap();
            let pending = call!(
                tenant_actor,
                |tx| crate::fiber::channel::ChannelActorMessage::Test(
                    crate::tests::TestChannelMessage::GetPendingMessages(tx),
                )
            )
            .unwrap();
            pending.pending_peer_message_count >= 2
        })
        .await;

        assert_eq!(
            submit_signature(&tenant, sub1).await.unwrap(),
            SubmitChannelSignatureResult::Applied
        );
        wait_until_async_timeout(|| async {
            matches!(
                get_signing_status(&tenant, channel_id)
                    .await
                    .map(|r| r.status),
                Ok(ChannelSigningStatus::SignatureRequired {
                    transition: ChannelSigningTransition::CompleteReceivedCommitment,
                    ..
                })
            )
        })
        .await;
        let s2 = get_signing_status(&tenant, channel_id)
            .await
            .unwrap()
            .status;
        let sub2 = prepare_hosted_signature(&signer, channel_id, s2).await;

        tenant.stop().await;
        public_node.stop().await;

        let mut state = tenant.get_channel_actor_state(channel_id);
        assert!(state.tlc_state.waiting_ack);
        assert!(state.peer_response_wait_v2().is_some());
        assert!(state.signing_context.is_awaiting_signature());

        let stale_started =
            crate::now_timestamp_as_millis_u64().saturating_sub(PEER_CHANNEL_RESPONSE_TIMEOUT + 5_000);
        state.session.outgoing.as_mut().unwrap().peer_wait_started_at = stale_started;
        state.waiting_peer_response = Some(stale_started);
        assert!(!state.peer_does_not_reply_ack_in_time());

        let (sender, mut messages) = tokio::sync::mpsc::unbounded_channel();
        let (network, network_task) = Actor::spawn(None, DeadlineNetworkProbe, sender)
            .await
            .unwrap();
        let network_ref = FiberActorRef::from_network(&network);
        state.network = Some(network_ref.clone());
        let channel = ChannelActor::new(
            tenant.pubkey,
            public_node.pubkey,
            network_ref,
            tenant.store.clone(),
            None,
        );
        let (myself, actor_task) = Actor::spawn(None, DeadlineChannelProbe, ()).await.unwrap();

        let to_notification = |submission: SubmitChannelSignatureParams| {
            let material = submission.next_material.clone().unwrap();
            SignerNotification::ChannelSignatureReady {
                channel_id,
                request_id: SignatureRequestId(submission.request_id.into()),
                signature: Ok(
                    musig2::PartialSignature::from_slice(&submission.partial_signature).unwrap(),
                ),
                next_material: Some(NextChannelSignerMaterial {
                    v2_nonces: material
                        .v2_nonces
                        .iter()
                        .map(|n| musig2::PubNonce::from_bytes(n).unwrap())
                        .collect(),
                    commitment_points: material
                        .commitment_points
                        .iter()
                        .map(|(n, p)| (*n, (*p).try_into().unwrap()))
                        .collect(),
                    next_commitment_point: material
                        .next_commitment_point
                        .map(|p| p.try_into().unwrap()),
                    next_commitment_nonce: material
                        .next_commitment_nonce
                        .map(|n| musig2::PubNonce::from_bytes(&n).unwrap()),
                    next_revocation_nonce: material
                        .next_revocation_nonce
                        .map(|n| musig2::PubNonce::from_bytes(&n).unwrap()),
                }),
                rpc_reply: None,
            }
        };

        // CompleteReceivedCommitment transitions into SendRevokeAndAck without releasing wait.
        channel
            .handle_signer_notification(&myself, &mut state, to_notification(sub2))
            .await
            .unwrap();
        assert!(state.signing_context.is_awaiting_signature());
        assert!(!state.peer_does_not_reply_ack_in_time());

        // Prepare SendRevokeAndAck from the live signing request in state.
        let s3 = crate::rpc::channel::to_rpc_channel_signing_status(&state).unwrap();
        let sub3 = prepare_hosted_signature(&signer, channel_id, s3).await;

        let before_resume = crate::now_timestamp_as_millis_u64();
        channel
            .handle_signer_notification(&myself, &mut state, to_notification(sub3))
            .await
            .unwrap();
        assert!(!state.signing_context.is_awaiting_signature());
        assert!(state.tlc_state.waiting_ack);
        let refreshed = state
            .peer_response_wait_v2()
            .expect("peer wait remains active while awaiting RAA");
        assert!(
            refreshed >= before_resume,
            "external signer resume must refresh peer wait timestamp ({refreshed} < {before_resume})"
        );
        assert!(!state.peer_does_not_reply_ack_in_time());
        let persisted = tenant.get_channel_actor_state(channel_id);
        assert!(
            persisted.peer_response_wait_v2().unwrap() >= before_resume,
            "refreshed peer wait timestamp must be persisted"
        );

        // If peer truly stops responding after external signing resumes, 30s timeout still fires.
        let expired_started =
            crate::now_timestamp_as_millis_u64().saturating_sub(PEER_CHANNEL_RESPONSE_TIMEOUT + 5_000);
        state.session.outgoing.as_mut().unwrap().peer_wait_started_at = expired_started;
        state.waiting_peer_response = Some(expired_started);
        assert!(state.peer_does_not_reply_ack_in_time());

        channel
            .handle_event(&myself, &mut state, ChannelEvent::CheckActiveChannel)
            .await
            .unwrap();
        let shutdown_cmd = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(NetworkActorMessage::Fiber(FiberActorMessage::Command(
                    FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                        channel_id: id,
                        command: ChannelCommand::Shutdown(ShutdownCommand { force: true, .. }, _),
                    }),
                ))) = messages.recv().await
                {
                    assert_eq!(id, channel_id);
                    break;
                }
            }
        })
        .await;
        assert!(
            shutdown_cmd.is_ok(),
            "unresponsive peer after signer resume must trigger force shutdown"
        );

        myself.stop(None);
        network.stop(None);
        actor_task.await.unwrap();
        network_task.await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn test_restart_while_awaiting_replacement_commitment_signature_remains_restorable() {
    Box::pin(async {
        use crate::fiber::channel::{
            ChannelActor, ChannelActorStateStore, ChannelEphemeralConfig,
            ChannelInitializationOperation, ChannelInitializationParameter,
        };
        use crate::fiber::channel_signer::SignerNotification;
        use crate::fiber::types::ReestablishChannelV2;
        use crate::fiber::FiberActorRef;
        use fiber_types::{NextChannelSignerMaterial, SignatureRequestId};
        use ractor::Actor;

        init_tracing();
        let (_restartable, signer) = RestartableExternalSigner::create().await;
        let ([mut tenant, mut public_node], channel_id) =
            setup_restartable_external_channel(false, &signer).await;

        let outbound_payment = tenant
            .send_payment_keysend(&public_node, 10_000, false)
            .await
            .expect("start outbound keysend");
        approve_fixture_keysend(
            &signer,
            &tenant,
            outbound_payment.payment_hash,
            10_000,
            false,
        )
        .await;
        wait_until_async_timeout(|| async {
            matches!(
                get_signing_status(&tenant, channel_id)
                    .await
                    .map(|r| r.status),
                Ok(ChannelSigningStatus::SignatureRequired {
                    transition: ChannelSigningTransition::SendCommitmentSigned,
                    ..
                })
            )
        })
        .await;
        let initial_status = get_signing_status(&tenant, channel_id)
            .await
            .unwrap()
            .status;
        let initial_submission =
            prepare_hosted_signature(&signer, channel_id, initial_status).await;

        // Stop the peer before submitting our CS so the peer never accepts it.
        public_node.stop().await;
        assert_eq!(
            submit_signature(&tenant, initial_submission).await.unwrap(),
            SubmitChannelSignatureResult::Applied
        );
        tenant.stop().await;

        let mut tenant_state = tenant.get_channel_actor_state(channel_id);
        let peer_state = public_node.get_channel_actor_state(channel_id);
        assert!(tenant_state.tlc_state.waiting_ack);
        let local_number = tenant_state.get_local_commitment_number();
        assert_eq!(peer_state.get_remote_commitment_number(), local_number);
        let original_outgoing = tenant_state
            .session
            .outgoing
            .clone()
            .expect("original outgoing CS persisted");

        let (sender, _messages) = tokio::sync::mpsc::unbounded_channel();
        let (network, network_task) = Actor::spawn(None, DeadlineNetworkProbe, sender)
            .await
            .unwrap();
        let network_ref = FiberActorRef::from_network(&network);
        tenant_state.network = Some(network_ref.clone());
        let channel = ChannelActor::new(
            tenant.pubkey,
            public_node.pubkey,
            network_ref.clone(),
            tenant.store.clone(),
            None,
        );
        let (myself, actor_task) = Actor::spawn(None, DeadlineChannelProbe, ()).await.unwrap();

        // Peer reconnects with a rotated commitment nonce at the same commitment number,
        // forcing resign_outstanding_cs while awaiting external wallet approval.
        let rotated_peer_nonce = musig2::SecNonce::build([42u8; 32]).build().public_nonce();
        assert_ne!(
            Some(&rotated_peer_nonce),
            tenant_state.session.remote_nonce.as_ref()
        );
        tenant_state.mark_reestablishing_offline();
        let remote_number = tenant_state.get_remote_commitment_number();
        channel
            .handle_peer_message(
                &myself,
                &mut tenant_state,
                crate::fiber::types::FiberChannelMessage::ReestablishChannelV2(
                    ReestablishChannelV2 {
                        channel_id,
                        next_commitment_number: local_number,
                        next_ack_number: remote_number,
                        next_local_commitment_nonce: rotated_peer_nonce.clone(),
                    },
                ),
            )
            .await
            .expect("reestablish triggers replacement signing without error");

        assert!(tenant_state.signing_context.is_awaiting_signature());
        assert!(
            tenant_state.session.outgoing.is_some(),
            "session.outgoing must remain intact until replacement signing finishes"
        );
        assert!(tenant_state.tlc_state.waiting_ack);

        // Simulate restart before wallet approval: both store validation and actor restore must succeed.
        let reloaded = tenant
            .store
            .get_channel_actor_state(&channel_id)
            .expect("funded channel awaiting replacement signature must validate on restart");
        assert!(reloaded.signing_context.is_awaiting_signature());
        assert!(reloaded.session.outgoing.is_some());
        assert!(reloaded.tlc_state.waiting_ack);

        let (restored_actor, restored_handle) = Actor::spawn(
            None,
            ChannelActor::new(
                tenant.pubkey,
                public_node.pubkey,
                network_ref.clone(),
                tenant.store.clone(),
                None,
            ),
            ChannelInitializationParameter {
                operation: ChannelInitializationOperation::RestoreOfflineChannel(channel_id),
                ephemeral_config: ChannelEphemeralConfig::default(),
                private_key: tenant.private_key.clone(),
            },
        )
        .await
        .expect("channel actor must restore cleanly while awaiting replacement signature");
        restored_actor.stop(None);
        restored_handle.await.unwrap();

        // Now approve and submit the replacement signature after restart.
        let mut resumed = tenant.store.get_channel_actor_state(&channel_id).unwrap();
        resumed.network = Some(network_ref.clone());
        let replacement_status = crate::rpc::channel::to_rpc_channel_signing_status(&resumed)
            .expect("pending replacement signing status");
        assert!(matches!(
            replacement_status,
            ChannelSigningStatus::SignatureRequired {
                transition: ChannelSigningTransition::SendCommitmentSigned,
                ..
            }
        ));
        let replacement_submission =
            prepare_hosted_signature(&signer, channel_id, replacement_status).await;
        let material = replacement_submission.next_material.clone().unwrap();
        let notification = SignerNotification::ChannelSignatureReady {
            channel_id,
            request_id: SignatureRequestId(replacement_submission.request_id.into()),
            signature: Ok(musig2::PartialSignature::from_slice(
                &replacement_submission.partial_signature,
            )
            .unwrap()),
            next_material: Some(NextChannelSignerMaterial {
                v2_nonces: material
                    .v2_nonces
                    .iter()
                    .map(|n| musig2::PubNonce::from_bytes(n).unwrap())
                    .collect(),
                commitment_points: material
                    .commitment_points
                    .iter()
                    .map(|(n, p)| (*n, (*p).try_into().unwrap()))
                    .collect(),
                next_commitment_point: material
                    .next_commitment_point
                    .map(|p| p.try_into().unwrap()),
                next_commitment_nonce: material
                    .next_commitment_nonce
                    .map(|n| musig2::PubNonce::from_bytes(&n).unwrap()),
                next_revocation_nonce: material
                    .next_revocation_nonce
                    .map(|n| musig2::PubNonce::from_bytes(&n).unwrap()),
            }),
            rpc_reply: None,
        };
        channel
            .handle_signer_notification(&myself, &mut resumed, notification)
            .await
            .expect("replacement signature applies cleanly after restart");

        assert!(!resumed.signing_context.is_awaiting_signature());
        assert!(resumed.tlc_state.waiting_ack);
        let replaced = resumed
            .session
            .outgoing
            .as_ref()
            .expect("replacement outgoing CS persisted");
        assert_ne!(
            replaced.funding.public_nonce,
            original_outgoing.funding.public_nonce
        );
        assert_eq!(replaced.updates, original_outgoing.updates);
        assert!(
            tenant.store.get_channel_actor_state(&channel_id).is_some(),
            "persisted channel remains valid after replacement signature completes"
        );

        myself.stop(None);
        network.stop(None);
        actor_task.await.unwrap();
        network_task.await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn test_restart_after_tlc_safety_deadline_does_not_resume_accepted_revoke_and_ack() {
    Box::pin(async {
        use crate::fiber::channel::{
            ChannelActor, ChannelActorStateStore, ChannelEphemeralConfig,
            ChannelInitializationOperation, ChannelInitializationParameter,
        };
        use crate::fiber::channel_signer::SignerNotification;
        use crate::fiber::network::FiberActorEvent;
        use crate::fiber::{FiberActorMessage, FiberActorRef};
        use fiber_types::{NextChannelSignerMaterial, ShuttingDownFlags, SignatureRequestId};
        use ractor::Actor;

        init_tracing();
        let (_restartable, signer) = RestartableExternalSigner::create().await;
        let ([mut tenant, mut public_node], channel_id) =
            setup_restartable_external_channel(false, &signer).await;

        let deadline_payment = public_node
            .send_payment(SendPaymentCommand {
                target_pubkey: Some(tenant.pubkey),
                amount: Some(10_000),
                keysend: Some(true),
                max_fee_rate: Some(1000),
                final_tlc_expiry_delta: Some(MIN_TLC_EXPIRY_DELTA + 120_000),
                ..Default::default()
            })
            .await
            .expect("start inbound payment");
        approve_fixture_keysend(
            &signer,
            &public_node,
            deadline_payment.payment_hash,
            10_000,
            true,
        )
        .await;
        wait_until_async_timeout(|| async {
            let status = get_signing_status(&tenant, channel_id)
                .await
                .unwrap()
                .status;
            if let ChannelSigningStatus::SignatureRequired { transition, .. } = &status {
                if *transition == ChannelSigningTransition::SendRevokeAndAck {
                    return true;
                }
                sign_and_submit(&tenant, &signer, channel_id, status).await;
            }
            false
        })
        .await;

        let status = get_signing_status(&tenant, channel_id)
            .await
            .unwrap()
            .status;
        let submission = prepare_hosted_signature(&signer, channel_id, status).await;
        tenant.stop().await;
        public_node.stop().await;

        let mut state = tenant.get_channel_actor_state(channel_id);
        let deadline = state.pending_tlc_signature_deadline().unwrap();
        let previous_remote_number = state.get_remote_commitment_number();
        let previous_incoming_response = state
            .session
            .incoming
            .as_ref()
            .and_then(|incoming| incoming.response.as_ref().map(|r| r.as_slice().to_vec()));

        let (sender, mut messages) = tokio::sync::mpsc::unbounded_channel();
        let (network, network_task) = Actor::spawn(None, DeadlineNetworkProbe, sender)
            .await
            .unwrap();
        let network_ref = FiberActorRef::from_network(&network);
        state.network = Some(network_ref.clone());
        let channel = ChannelActor::new(
            tenant.pubkey,
            public_node.pubkey,
            network_ref.clone(),
            tenant.store.clone(),
            None,
        );
        let (myself, actor_task) = Actor::spawn(None, DeadlineChannelProbe, ()).await.unwrap();

        let material = submission.next_material.clone().unwrap();
        let notification = SignerNotification::ChannelSignatureReady {
            channel_id,
            request_id: SignatureRequestId(submission.request_id.into()),
            signature: Ok(
                musig2::PartialSignature::from_slice(&submission.partial_signature).unwrap(),
            ),
            next_material: Some(NextChannelSignerMaterial {
                v2_nonces: material
                    .v2_nonces
                    .iter()
                    .map(|n| musig2::PubNonce::from_bytes(n).unwrap())
                    .collect(),
                commitment_points: material
                    .commitment_points
                    .iter()
                    .map(|(n, p)| (*n, (*p).try_into().unwrap()))
                    .collect(),
                next_commitment_point: material
                    .next_commitment_point
                    .map(|p| p.try_into().unwrap()),
                next_commitment_nonce: material
                    .next_commitment_nonce
                    .map(|n| musig2::PubNonce::from_bytes(&n).unwrap()),
                next_revocation_nonce: material
                    .next_revocation_nonce
                    .map(|n| musig2::PubNonce::from_bytes(&n).unwrap()),
            }),
            rpc_reply: None,
        };

        // Checkpoint the valid SendRevokeAndAck signature before the deadline, simulating a crash
        // right before `resume_external_v2` runs.
        assert!(channel
            .validate_and_checkpoint_signer_notification(
                &myself,
                &mut state,
                notification,
                deadline.saturating_sub(1),
            )
            .await
            .unwrap()
            .is_some());
        assert!(state.signing_context.accepted_signature().is_some());

        // Advance the TLC past the safety deadline before restart.
        for tlc in &mut state.tlc_state.received_tlcs.tlcs {
            tlc.expiry = 0;
        }
        tenant.store.insert_channel_actor_state(state.clone());

        // Restart the channel actor: pre_start must force-close instead of resuming SendRevokeAndAck.
        let (restored_actor, restored_handle) = Actor::spawn(
            None,
            ChannelActor::new(
                tenant.pubkey,
                public_node.pubkey,
                network_ref.clone(),
                tenant.store.clone(),
                None,
            ),
            ChannelInitializationParameter {
                operation: ChannelInitializationOperation::RestoreOfflineChannel(channel_id),
                ephemeral_config: ChannelEphemeralConfig::default(),
                private_key: tenant.private_key.clone(),
            },
        )
        .await
        .expect("channel actor starts and force-closes expired accepted revocation");

        let mut saw_force_close = false;
        let deadline_wait = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(msg) = messages.recv().await {
                match msg {
                    NetworkActorMessage::Fiber(FiberActorMessage::Event(
                        FiberActorEvent::ClosingTransactionPending(id, _, _, true),
                    )) => {
                        assert_eq!(id, channel_id);
                        saw_force_close = true;
                        break;
                    }
                    NetworkActorMessage::Fiber(FiberActorMessage::Command(
                        FiberActorCommand::SendFiberMessage(
                            crate::fiber::network::FiberMessageWithTarget {
                                message:
                                    crate::fiber::types::FiberMessage::ChannelNormalOperation(
                                        crate::fiber::types::FiberChannelMessage::RevokeAndAckV2(_),
                                    ),
                                ..
                            },
                        ),
                    )) => {
                        panic!(
                            "pre_start must not transmit RevokeAndAckV2 past TLC safety deadline"
                        );
                    }
                    _ => {}
                }
            }
        })
        .await;
        assert!(deadline_wait.is_ok() && saw_force_close);

        let persisted = tenant.get_channel_actor_state(channel_id);
        assert_eq!(
            persisted.state,
            ChannelState::ShuttingDown(ShuttingDownFlags::WAITING_COMMITMENT_CONFIRMATION)
        );
        assert!(!persisted.signing_context.is_awaiting_signature());
        assert_eq!(
            persisted.get_remote_commitment_number(),
            previous_remote_number
        );
        assert_eq!(
            persisted
                .session
                .incoming
                .as_ref()
                .and_then(|incoming| { incoming.response.as_ref().map(|r| r.as_slice().to_vec()) }),
            previous_incoming_response,
            "expired restart must not record a new RevokeAndAckV2 response"
        );

        restored_actor.stop(None);
        restored_handle.await.unwrap();
        myself.stop(None);
        network.stop(None);
        actor_task.await.unwrap();
        network_task.await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn test_pending_commitment_signature_survives_three_peer_reconnects() {
    Box::pin(async {
        use crate::fiber::channel::ChannelActor;
        use crate::fiber::channel_signer::SignerNotification;
        use crate::fiber::types::{FiberChannelMessage, ReestablishChannelV2};
        use crate::fiber::FiberActorRef;
        use fiber_types::{NextChannelSignerMaterial, SignatureRequestId};
        use musig2::BinaryEncoding;
        use ractor::Actor;

        init_tracing();
        let (_restartable, signer) = RestartableExternalSigner::create().await;
        let ([mut tenant, mut public_node], channel_id) =
            setup_restartable_external_channel(false, &signer).await;

        let outbound_payment = tenant
            .send_payment_keysend(&public_node, 10_000, false)
            .await
            .expect("start outbound keysend");
        approve_fixture_keysend(
            &signer,
            &tenant,
            outbound_payment.payment_hash,
            10_000,
            false,
        )
        .await;
        wait_until_async_timeout(|| async {
            matches!(
                get_signing_status(&tenant, channel_id)
                    .await
                    .map(|r| r.status),
                Ok(ChannelSigningStatus::SignatureRequired {
                    transition: ChannelSigningTransition::SendCommitmentSigned,
                    ..
                })
            )
        })
        .await;

        tenant.stop().await;
        public_node.stop().await;

        let mut tenant_state = tenant.get_channel_actor_state(channel_id);
        let mut peer_state = public_node.get_channel_actor_state(channel_id);
        assert!(peer_state.signing_context.peer_external_funding);

        let (sender, _messages) = tokio::sync::mpsc::unbounded_channel();
        let (network, network_task) = Actor::spawn(None, DeadlineNetworkProbe, sender)
            .await
            .unwrap();
        let network_ref = FiberActorRef::from_network(&network);
        tenant_state.network = Some(network_ref.clone());
        peer_state.network = Some(network_ref.clone());
        let (myself, actor_task) = Actor::spawn(None, DeadlineChannelProbe, ()).await.unwrap();

        // Part A: An updated locally-signing peer with `peer_external_funding` does not rotate
        // its unused `session.own` across 4 reconnects, keeping the pending request valid.
        let original_peer_nonce = peer_state.session.own.public_nonce.clone();
        for _ in 0..4 {
            peer_state.mark_reestablishing_offline();
            peer_state.on_peer_reconnected();
        }
        assert_eq!(
            peer_state.session.own.public_nonce, original_peer_nonce,
            "unused verification nonce must stay pinned for external-funding peer across reconnects"
        );

        // Part B: Even if a peer DOES rotate its verification nonce 3 times (evicting the
        // original nonce from `own_retired`), the external-signing node rebinds its unsigned
        // `SendCommitmentSigned` request to the peer's latest live nonce.
        let channel = ChannelActor::new(
            tenant.pubkey,
            public_node.pubkey,
            network_ref.clone(),
            tenant.store.clone(),
            None,
        );
        let local_number = tenant_state.get_local_commitment_number();
        let remote_number = tenant_state.get_remote_commitment_number();
        let original_request_id = tenant_state
            .signing_context
            .awaiting_signature()
            .expect("awaiting SendCommitmentSigned")
            .0;

        let mut latest_peer_nonce = original_peer_nonce;
        for seed_byte in [51u8, 52u8, 53u8] {
            latest_peer_nonce = musig2::SecNonce::build([seed_byte; 32])
                .build()
                .public_nonce();
            tenant_state.mark_reestablishing_offline();
            channel
                .handle_peer_message(
                    &myself,
                    &mut tenant_state,
                    FiberChannelMessage::ReestablishChannelV2(ReestablishChannelV2 {
                        channel_id,
                        next_commitment_number: local_number,
                        next_ack_number: remote_number,
                        next_local_commitment_nonce: latest_peer_nonce.clone(),
                    }),
                )
                .await
                .expect("reestablish rebinds pending SendCommitmentSigned to rotated peer nonce");
        }
        assert_eq!(
            tenant_state.session.remote_nonce.as_ref(),
            Some(&latest_peer_nonce)
        );
        let rebound_request_id = tenant_state
            .signing_context
            .awaiting_signature()
            .expect("rebound SendCommitmentSigned request")
            .0;
        assert_ne!(rebound_request_id, original_request_id);

        // Sign the rebound request with the external signer and verify the resulting CS
        // verifies against the peer's latest rotated nonce (`latest_peer_nonce`).
        let rebound_status = crate::rpc::channel::to_rpc_channel_signing_status(&tenant_state)
            .expect("rebound signing status");
        let submission = prepare_hosted_signature(&signer, channel_id, rebound_status).await;
        let material = submission.next_material.clone().unwrap();
        let notification = SignerNotification::ChannelSignatureReady {
            channel_id,
            request_id: SignatureRequestId(submission.request_id.into()),
            signature: Ok(
                musig2::PartialSignature::from_slice(&submission.partial_signature).unwrap(),
            ),
            next_material: Some(NextChannelSignerMaterial {
                v2_nonces: material
                    .v2_nonces
                    .iter()
                    .map(|n| musig2::PubNonce::from_bytes(n).unwrap())
                    .collect(),
                commitment_points: material
                    .commitment_points
                    .iter()
                    .map(|(n, p)| (*n, (*p).try_into().unwrap()))
                    .collect(),
                next_commitment_point: material
                    .next_commitment_point
                    .map(|p| p.try_into().unwrap()),
                next_commitment_nonce: material
                    .next_commitment_nonce
                    .map(|n| musig2::PubNonce::from_bytes(&n).unwrap()),
                next_revocation_nonce: material
                    .next_revocation_nonce
                    .map(|n| musig2::PubNonce::from_bytes(&n).unwrap()),
            }),
            rpc_reply: None,
        };
        channel
            .handle_signer_notification(&myself, &mut tenant_state, notification)
            .await
            .expect("rebound commitment signature applies cleanly");
        assert!(!tenant_state.signing_context.is_awaiting_signature());
        let outgoing = tenant_state
            .session
            .outgoing
            .as_ref()
            .expect("signed outgoing commitment");
        let expected_agg = musig2::AggNonce::sum([
            outgoing.funding.public_nonce.clone(),
            latest_peer_nonce.clone(),
        ]);
        assert_eq!(
            outgoing
                .funding
                .context
                .as_ref()
                .and_then(|ctx| ctx.get(66..132)),
            Some(expected_agg.to_bytes().as_slice()),
            "signed commitment must bind to the peer's latest rotated nonce"
        );

        myself.stop(None);
        network.stop(None);
        actor_task.await.unwrap();
        network_task.await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn test_external_signer_diverged_local_counter_does_not_hit_lookahead_limit() {
    Box::pin(async {
        use crate::fiber::channel::ChannelActor;
        use crate::fiber::channel_signer::SignerNotification;
        use crate::fiber::FiberActorRef;
        use fiber_types::{NextChannelSignerMaterial, SignatureRequestId};
        use ractor::Actor;

        init_tracing();
        let (_restartable, signer) = RestartableExternalSigner::create().await;
        let ([mut tenant, mut public_node], channel_id) =
            setup_restartable_external_channel(false, &signer).await;

        let outbound_payment = tenant
            .send_payment_keysend(&public_node, 10_000, false)
            .await
            .expect("start outbound keysend");
        approve_fixture_keysend(
            &signer,
            &tenant,
            outbound_payment.payment_hash,
            10_000,
            false,
        )
        .await;
        wait_until_async_timeout(|| async {
            matches!(
                get_signing_status(&tenant, channel_id)
                    .await
                    .map(|r| r.status),
                Ok(ChannelSigningStatus::SignatureRequired {
                    transition: ChannelSigningTransition::SendCommitmentSigned,
                    ..
                })
            )
        })
        .await;

        let status = get_signing_status(&tenant, channel_id)
            .await
            .unwrap()
            .status;
        let submission = prepare_hosted_signature(&signer, channel_id, status).await;
        tenant.stop().await;
        public_node.stop().await;

        let mut state = tenant.get_channel_actor_state(channel_id);
        let (sender, _messages) = tokio::sync::mpsc::unbounded_channel();
        let (network, network_task) = Actor::spawn(None, DeadlineNetworkProbe, sender)
            .await
            .unwrap();
        let network_ref = FiberActorRef::from_network(&network);
        state.network = Some(network_ref.clone());
        let channel = ChannelActor::new(
            tenant.pubkey,
            public_node.pubkey,
            network_ref,
            tenant.store.clone(),
            None,
        );
        let (myself, actor_task) = Actor::spawn(None, DeadlineChannelProbe, ()).await.unwrap();

        // Simulate a SendCommitmentSigned response when `local` has diverged far ahead of
        // `remote`: the SDK omits local commitment points on remote-lane transitions and supplies
        // only a fresh V2 nonce, which must be accepted by the node.
        let material = submission.next_material.clone().unwrap();
        let notification = SignerNotification::ChannelSignatureReady {
            channel_id,
            request_id: SignatureRequestId(submission.request_id.into()),
            signature: Ok(
                musig2::PartialSignature::from_slice(&submission.partial_signature).unwrap(),
            ),
            next_material: Some(NextChannelSignerMaterial {
                v2_nonces: material
                    .v2_nonces
                    .iter()
                    .map(|n| musig2::PubNonce::from_bytes(n).unwrap())
                    .collect(),
                commitment_points: Vec::new(),
                next_commitment_point: None,
                next_commitment_nonce: None,
                next_revocation_nonce: None,
            }),
            rpc_reply: None,
        };
        channel
            .handle_signer_notification(&myself, &mut state, notification)
            .await
            .expect(
                "SendCommitmentSigned must accept nonce-only refill without local commitment points",
            );
        assert!(!state.signing_context.is_awaiting_signature());

        myself.stop(None);
        network.stop(None);
        actor_task.await.unwrap();
        network_task.await.unwrap();
    })
    .await;
}

/// Drive `ChannelActor`'s real `AcceptChannelV2` transition against `tenant.store` using a probe
/// network so the emitted `ChannelAcceptedForExternalFunding` event is never delivered to
/// `NetworkActor` (simulating a crash right after `ChannelActor`'s final-ID write).
async fn drive_external_funding_accept_before_network_event(
    tenant: &NetworkNode,
    peer_pubkey: crate::fiber::types::Pubkey,
    command: &OpenChannelWithExternalFundingCommand,
    material: fiber_types::ChannelOpenSignerMaterial,
) -> (Hash256, Hash256) {
    use crate::fiber::channel::{
        derive_temp_channel_id_from_tlc_key, ChannelActor, ChannelActorState,
        ChannelEphemeralConfig, ChannelInitializationOperation, ChannelInitializationParameter,
        ChannelOpenRecordStore, OpenChannelWithExternalFundingParameter, TenantChannelOpening,
    };
    use crate::fiber::channel_signer::ChannelSigner;
    use crate::fiber::network::{FiberActorEvent, FiberActorMessage};
    use crate::fiber::types::{AcceptChannelV2, FiberChannelMessage};
    use crate::fiber::FiberActorRef;
    use fiber_types::{ChannelOpenRecord, ChannelTlcInfo, InMemorySigner};
    use ractor::Actor;

    let temp_id = derive_temp_channel_id_from_tlc_key(&material.base_public_keys.tlc_base_key);
    tenant
        .store
        .put_tenant_channel_opening(TenantChannelOpening {
            command: command.clone(),
            channel_id: temp_id,
            result: None,
            terminated: false,
        });
    tenant
        .store
        .insert_channel_open_record(ChannelOpenRecord::new(
            temp_id,
            peer_pubkey,
            command.funding_amount,
        ));

    let (sender, mut messages) = tokio::sync::mpsc::unbounded_channel();
    let (probe_network, probe_network_task) = Actor::spawn(None, DeadlineNetworkProbe, sender)
        .await
        .unwrap();
    let network_ref = FiberActorRef::from_network(&probe_network);
    let (id_tx, id_rx) = tokio::sync::oneshot::channel();
    let channel_actor = ChannelActor::new(
        tenant.pubkey,
        peer_pubkey,
        network_ref,
        tenant.store.clone(),
        None,
    );
    let (myself, myself_task) = Actor::spawn(None, DeadlineChannelProbe, ()).await.unwrap();
    let mut state: ChannelActorState = Actor::pre_start(
        &channel_actor,
        myself.clone(),
        ChannelInitializationParameter {
            operation: ChannelInitializationOperation::OpenChannelWithExternalFunding(
                OpenChannelWithExternalFundingParameter {
                    funding_amount: command.funding_amount,
                    channel_signer: ChannelSigner::external(),
                    external_channel_signer: Some(material),
                    tlc_info: ChannelTlcInfo::new(
                        0,
                        MIN_TLC_EXPIRY_DELTA,
                        0,
                        crate::now_timestamp_as_millis_u64(),
                    ),
                    public_channel_info: None,
                    funding_udt_type_script: None,
                    shutdown_script: Script::default(),
                    funding_lock_script: Script::default(),
                    funding_lock_script_cell_deps: Vec::new(),
                    channel_id_sender: id_tx,
                    commitment_fee_rate: None,
                    commitment_delay_epoch: None,
                    funding_fee_rate: None,
                    max_tlc_value_in_flight: u128::MAX,
                    max_tlc_number_in_flight: 10,
                },
            ),
            ephemeral_config: ChannelEphemeralConfig::default(),
            private_key: tenant.private_key.clone(),
        },
    )
    .await
    .expect("initialize external-funding channel actor");
    assert_eq!(id_rx.await.unwrap(), temp_id);

    let peer_signer = InMemorySigner::generate_from_seed(&[0x55; 32]);
    let peer_pubkeys = peer_signer.get_base_public_keys();
    let peer_nonce = musig2::SecNonce::build([0x77; 32]).build().public_nonce();
    let accept = AcceptChannelV2 {
        channel_id: temp_id,
        funding_amount: 0,
        shutdown_script: Script::default(),
        reserved_ckb_amount: state.local_reserved_ckb_amount,
        max_tlc_value_in_flight: u128::MAX,
        max_tlc_number_in_flight: 10,
        funding_pubkey: peer_pubkeys.funding_pubkey,
        tlc_basepoint: peer_pubkeys.tlc_base_key,
        first_per_commitment_point: peer_signer.get_commitment_point(1),
        second_per_commitment_point: peer_signer.get_commitment_point(2),
        initial_commitment_nonce: peer_nonce,
        channel_features: 1,
        channel_announcement_nonce: None,
    };
    channel_actor
        .handle_peer_message(
            &myself,
            &mut state,
            FiberChannelMessage::AcceptChannelV2(accept),
        )
        .await
        .expect("ChannelActor accepts AcceptChannelV2");
    let crashed_final_id = state.get_id();
    assert_ne!(crashed_final_id, temp_id);

    let saw_accepted_event = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(msg) = messages.recv().await {
            if let NetworkActorMessage::Fiber(FiberActorMessage::Event(
                FiberActorEvent::ChannelAcceptedForExternalFunding {
                    new_channel_id,
                    old_channel_id,
                    ..
                },
            )) = msg
            {
                assert_eq!(old_channel_id, temp_id);
                assert_eq!(new_channel_id, crashed_final_id);
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(
        saw_accepted_event,
        "ChannelActor must emit ChannelAcceptedForExternalFunding"
    );

    myself.stop(None);
    probe_network.stop(None);
    myself_task.await.unwrap();
    probe_network_task.await.unwrap();

    (temp_id, crashed_final_id)
}

#[tokio::test]
async fn test_tenant_opening_restart_between_channel_actor_final_id_write_and_network_event() {
    Box::pin(async {
        use crate::fiber::channel::{ChannelActorStateStore, ChannelOpenRecordStore};
        use fiber_types::ChannelOpeningStatus;

        init_tracing();
        let nodes = NetworkNode::new_n_interconnected_nodes_with_config(2, |index| {
            let mut builder = NetworkNodeConfigBuilder::new()
                .node_name(Some(format!("tenant-open-restart-{index}")))
                .base_dir_prefix(&format!("tenant-open-restart-{index}-"));
            if index == 1 {
                builder = builder.fiber_config_updater(|config| {
                    config.auto_accept_channel_ckb_funding_amount =
                        Some(DEFAULT_AUTO_ACCEPT_CHANNEL_CKB_FUNDING_AMOUNT);
                });
            }
            builder.build()
        })
        .await;
        let [mut tenant, mut peer]: [NetworkNode; 2] = nodes.try_into().unwrap();
        let (_restartable, signer) = RestartableExternalSigner::create().await;
        let material = signer.channel_open_material(false).await.unwrap();
        let command = OpenChannelWithExternalFundingCommand {
            pubkey: peer.pubkey,
            funding_amount: 100_000_000_000,
            public: false,
            shutdown_script: Script::default(),
            funding_lock_script: Script::default(),
            funding_lock_script_cell_deps: Vec::new(),
            funding_udt_type_script: None,
            commitment_fee_rate: None,
            commitment_delay_epoch: None,
            funding_fee_rate: None,
            tlc_expiry_delta: None,
            tlc_min_value: None,
            tlc_fee_proportional_millionths: None,
            max_tlc_value_in_flight: None,
            max_tlc_number_in_flight: None,
            external_channel_signer: Some(material.clone()),
        };

        tenant.stop().await;
        let (temp_id, crashed_final_id) = drive_external_funding_accept_before_network_event(
            &tenant,
            peer.pubkey,
            &command,
            material,
        )
        .await;

        // Atomic persistence invariant: immediately after ChannelActor's move_channel_actor_state
        // (and before NetworkActor ever handles ChannelAcceptedForExternalFunding), channel state
        // AND both opening records must already be re-keyed to crashed_final_id and removed from temp_id.
        assert!(tenant.store.get_channel_actor_state(&temp_id).is_none());
        assert!(tenant
            .store
            .get_channel_actor_state(&crashed_final_id)
            .is_some());
        assert!(tenant.store.get_channel_open_record(&temp_id).is_none());
        assert_eq!(
            tenant
                .store
                .get_channel_open_record(&crashed_final_id)
                .expect("open record moved atomically")
                .status,
            ChannelOpeningStatus::FundingTxBuilding
        );
        assert!(tenant.store.get_tenant_channel_opening(&temp_id).is_none());
        assert_eq!(
            tenant
                .store
                .get_tenant_channel_opening(&crashed_final_id)
                .expect("tenant opening moved atomically")
                .channel_id,
            crashed_final_id
        );

        // Restart the tenant node, reconnect to peer, and retry the exact same opening request.
        tokio::time::sleep(Duration::from_secs(1)).await;
        tenant.start().await;
        tenant.connect_to(&mut peer).await;

        let (retry_tx, retry_rx) = tokio::sync::oneshot::channel();
        tenant
            .network_actor
            .send_message(NetworkActorMessage::new_command(
                FiberActorCommand::OpenTenantChannel {
                    command,
                    admission_error: None,
                    reply: RpcReplyPort::from(retry_tx),
                },
            ))
            .expect("send retry OpenTenantChannel");
        let recovered = tokio::time::timeout(Duration::from_secs(10), retry_rx)
            .await
            .expect("retry after crash must not strand/timeout under temp_id")
            .expect("reply port stays open")
            .expect("retry recovers cleanly with a live channel opening");
        let live_channel_id: Hash256 = recovered.channel_id.into();
        assert_ne!(live_channel_id, temp_id);
        assert_ne!(live_channel_id, crashed_final_id);
        assert!(tenant
            .store
            .get_channel_actor_state(&live_channel_id)
            .is_some());
        assert!(tenant.store.get_tenant_channel_opening(&temp_id).is_none());
        assert!(tenant
            .store
            .get_tenant_channel_opening(&live_channel_id)
            .is_some_and(|opening| opening.result.is_some()));
    })
    .await;
}

#[tokio::test]
async fn test_tenant_opening_restart_reconciles_split_temp_id_records() {
    Box::pin(async {
        use crate::fiber::channel::{
            derive_temp_channel_id_from_tlc_key, ChannelActorStateStore, ChannelOpenRecordStore,
            TenantChannelOpening,
        };
        use fiber_types::{ChannelOpenRecord, ChannelOpeningStatus};

        init_tracing();
        let nodes = NetworkNode::new_n_interconnected_nodes_with_config(2, |index| {
            let mut builder = NetworkNodeConfigBuilder::new()
                .node_name(Some(format!("tenant-split-reconcile-{index}")))
                .base_dir_prefix(&format!("tenant-split-reconcile-{index}-"));
            if index == 1 {
                builder = builder.fiber_config_updater(|config| {
                    config.auto_accept_channel_ckb_funding_amount =
                        Some(DEFAULT_AUTO_ACCEPT_CHANNEL_CKB_FUNDING_AMOUNT);
                });
            }
            builder.build()
        })
        .await;
        let [mut tenant, mut peer]: [NetworkNode; 2] = nodes.try_into().unwrap();

        // Case A: Split state where channel_actor_state at final_id already has unsigned_funding_tx,
        // while channel_open_record and tenant_channel_opening are stranded at temp_id.
        let (_restartable_a, signer_a) = RestartableExternalSigner::create().await;
        let material_a = signer_a.channel_open_material(false).await.unwrap();
        let temp_id_a =
            derive_temp_channel_id_from_tlc_key(&material_a.base_public_keys.tlc_base_key);
        let command_a = OpenChannelWithExternalFundingCommand {
            pubkey: peer.pubkey,
            funding_amount: 100_000_000_000,
            public: false,
            shutdown_script: Script::default(),
            funding_lock_script: Script::default(),
            funding_lock_script_cell_deps: Vec::new(),
            funding_udt_type_script: None,
            commitment_fee_rate: None,
            commitment_delay_epoch: None,
            funding_fee_rate: None,
            tlc_expiry_delta: None,
            tlc_min_value: None,
            tlc_fee_proportional_millionths: None,
            max_tlc_value_in_flight: None,
            max_tlc_number_in_flight: None,
            external_channel_signer: Some(material_a),
        };

        let (open_tx, open_rx) = tokio::sync::oneshot::channel();
        tenant
            .network_actor
            .send_message(NetworkActorMessage::new_command(
                FiberActorCommand::OpenTenantChannel {
                    command: command_a.clone(),
                    admission_error: None,
                    reply: RpcReplyPort::from(open_tx),
                },
            ))
            .expect("send initial OpenTenantChannel");
        let initial_a = tokio::time::timeout(Duration::from_secs(10), open_rx)
            .await
            .expect("initial OpenTenantChannel must not hang after atomic ChannelActor move")
            .expect("reply port open")
            .expect("initial OpenTenantChannel succeeds");
        let final_id_a: Hash256 = initial_a.channel_id.into();
        assert_ne!(final_id_a, temp_id_a);

        // Stop tenant and rewrite disk into a split state (channel at final_id_a,
        // open_record + tenant_opening stranded at temp_id_a).
        tenant.stop().await;
        tenant.store.delete_channel_open_record(&final_id_a);
        tenant.store.delete_tenant_channel_opening(&final_id_a);
        tenant
            .store
            .insert_channel_open_record(ChannelOpenRecord::new(
                temp_id_a,
                peer.pubkey,
                command_a.funding_amount,
            ));
        tenant
            .store
            .put_tenant_channel_opening(TenantChannelOpening {
                command: command_a.clone(),
                channel_id: temp_id_a,
                result: None,
                terminated: false,
            });

        // Restart tenant and retry: reconciliation must re-key records to final_id_a and
        // immediately return the persisted unsigned_funding_tx result without stranding.
        tokio::time::sleep(Duration::from_secs(1)).await;
        tenant.start().await;
        let (retry_a_tx, retry_a_rx) = tokio::sync::oneshot::channel();
        tenant
            .network_actor
            .send_message(NetworkActorMessage::new_command(
                FiberActorCommand::OpenTenantChannel {
                    command: command_a,
                    // A valid in-flight opening retry must still succeed even when watchtower
                    // admission quota is full.
                    admission_error: Some("watchtower channel quota exceeded".to_string()),
                    reply: RpcReplyPort::from(retry_a_tx),
                },
            ))
            .expect("send retry OpenTenantChannel for case A");
        let recovered_a = tokio::time::timeout(Duration::from_secs(5), retry_a_rx)
            .await
            .expect("case A retry must reconcile and reply immediately")
            .expect("reply port open")
            .expect("case A retry returns existing opening");
        assert_eq!(recovered_a.channel_id, initial_a.channel_id);
        assert_eq!(
            recovered_a.unsigned_funding_tx,
            initial_a.unsigned_funding_tx
        );
        assert!(tenant.store.get_channel_open_record(&temp_id_a).is_none());
        assert!(tenant
            .store
            .get_tenant_channel_opening(&temp_id_a)
            .is_none());
        assert!(tenant.store.get_channel_open_record(&final_id_a).is_some());
        assert!(tenant
            .store
            .get_tenant_channel_opening(&final_id_a)
            .is_some_and(|opening| opening.result.is_some()));

        // Case B: Split state where channel_actor_state at final_id_b is still in
        // NegotiatingFunding(INIT_SENT) with external_funding == None, while open_record +
        // tenant_opening are stranded at temp_id_b.
        tenant.stop().await;
        let (_restartable_b, signer_b) = RestartableExternalSigner::create().await;
        let material_b = signer_b.channel_open_material(false).await.unwrap();
        let command_b = OpenChannelWithExternalFundingCommand {
            pubkey: peer.pubkey,
            funding_amount: 100_000_000_000,
            public: false,
            shutdown_script: Script::default(),
            funding_lock_script: Script::default(),
            funding_lock_script_cell_deps: Vec::new(),
            funding_udt_type_script: None,
            commitment_fee_rate: None,
            commitment_delay_epoch: None,
            funding_fee_rate: None,
            tlc_expiry_delta: None,
            tlc_min_value: None,
            tlc_fee_proportional_millionths: None,
            max_tlc_value_in_flight: None,
            max_tlc_number_in_flight: None,
            external_channel_signer: Some(material_b.clone()),
        };
        let (temp_id_b, final_id_b) = drive_external_funding_accept_before_network_event(
            &tenant,
            peer.pubkey,
            &command_b,
            material_b,
        )
        .await;
        // Rewrite disk into the pre-fix split state (channel at final_id_b, records at temp_id_b).
        tenant.store.delete_channel_open_record(&final_id_b);
        tenant.store.delete_tenant_channel_opening(&final_id_b);
        tenant
            .store
            .insert_channel_open_record(ChannelOpenRecord::new(
                temp_id_b,
                peer.pubkey,
                command_b.funding_amount,
            ));
        tenant
            .store
            .put_tenant_channel_opening(TenantChannelOpening {
                command: command_b.clone(),
                channel_id: temp_id_b,
                result: None,
                terminated: false,
            });

        tokio::time::sleep(Duration::from_secs(1)).await;
        tenant.start().await;
        tenant.connect_to(&mut peer).await;

        let (retry_b_tx, retry_b_rx) = tokio::sync::oneshot::channel();
        tenant
            .network_actor
            .send_message(NetworkActorMessage::new_command(
                FiberActorCommand::OpenTenantChannel {
                    command: command_b.clone(),
                    admission_error: None,
                    reply: RpcReplyPort::from(retry_b_tx),
                },
            ))
            .expect("send retry OpenTenantChannel for case B");
        let recovered_b = tokio::time::timeout(Duration::from_secs(10), retry_b_rx)
            .await
            .expect("case B retry must not strand/timeout under temp_id")
            .expect("reply port open")
            .expect("case B retry cleans up unrecoverable pre-funding channel and opens cleanly");
        let live_id_b: Hash256 = recovered_b.channel_id.into();
        assert_ne!(live_id_b, temp_id_b);
        assert_ne!(live_id_b, final_id_b);
        // Wait for the stopped stale ChannelActor at final_id_b to exit cleanly and for
        // on_channel_actor_stopped to delete its persisted record without leaving a half-record.
        wait_until_async_timeout(|| async {
            tenant.store.get_channel_actor_state(&final_id_b).is_none()
        })
        .await;
        assert!(tenant.store.get_channel_actor_state(&live_id_b).is_some());
        assert_eq!(
            tenant
                .store
                .get_channel_open_record(&final_id_b)
                .expect("aborted pre-funding open record marked failed")
                .status,
            ChannelOpeningStatus::Failed
        );

        // Restart again and confirm the store loads cleanly without a mutable-only half-record
        // panic (catches deleting channel_actor_state before the live actor handles Stop).
        tenant.stop().await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        tenant.start().await;
        assert!(tenant.store.get_channel_actor_state(&final_id_b).is_none());
        assert!(tenant.store.get_channel_actor_state(&live_id_b).is_some());

        // Case C: A Failed opening at temp_id must NOT hijack an earlier closed channel's
        // ChannelOpenRecord (already keyed at its own final_id with preserved failure detail).
        tenant.stop().await;
        let mut closed_channel = tenant
            .store
            .get_channel_actor_state(&live_id_b)
            .expect("live channel state");
        closed_channel.state = ChannelState::Closed(fiber_types::CloseFlags::UNCOOPERATIVE_LOCAL);
        tenant
            .store
            .insert_channel_actor_state_for_test(closed_channel);
        let mut closed_record =
            ChannelOpenRecord::new(live_id_b, peer.pubkey, command_b.funding_amount);
        closed_record.fail("earlier closed channel failure".to_string());
        tenant
            .store
            .insert_channel_open_record(closed_record.clone());
        tenant.store.delete_tenant_channel_opening(&live_id_b);

        let mut failed_temp_record =
            ChannelOpenRecord::new(temp_id_b, peer.pubkey, command_b.funding_amount);
        failed_temp_record.fail("temporary attempt failed".to_string());
        tenant.store.insert_channel_open_record(failed_temp_record);
        tenant
            .store
            .put_tenant_channel_opening(TenantChannelOpening {
                command: command_b.clone(),
                channel_id: temp_id_b,
                result: None,
                terminated: false,
            });

        // Also seed an orphaned non-final WaitingForPeer opening (no ChannelActorState):
        // restart must fail its open record and delete the orphaned TenantChannelOpening so it
        // cannot deadlock watchtower admission quota after recovery.
        let orphan_id = Hash256::from([0x9d; 32]);
        tenant
            .store
            .insert_channel_open_record(ChannelOpenRecord::new(
                orphan_id,
                peer.pubkey,
                command_b.funding_amount,
            ));
        let mut orphan_command = command_b.clone();
        orphan_command.external_channel_signer = None;
        tenant
            .store
            .put_tenant_channel_opening(TenantChannelOpening {
                command: orphan_command,
                channel_id: orphan_id,
                result: None,
                terminated: false,
            });

        tokio::time::sleep(Duration::from_secs(1)).await;
        tenant.start().await;
        assert_eq!(
            tenant
                .store
                .get_channel_open_record(&live_id_b)
                .expect("earlier closed channel open record preserved")
                .failure_detail,
            closed_record.failure_detail
        );
        assert_eq!(
            tenant
                .store
                .get_tenant_channel_opening(&temp_id_b)
                .expect("failed temp opening not moved onto earlier closed channel")
                .channel_id,
            temp_id_b
        );
        assert!(
            tenant
                .store
                .get_tenant_channel_opening(&orphan_id)
                .is_none(),
            "orphaned non-final opening must be deleted on restart"
        );
        assert_eq!(
            tenant
                .store
                .get_channel_open_record(&orphan_id)
                .expect("orphaned open record retained as Failed")
                .status,
            ChannelOpeningStatus::Failed
        );

        // With `admission_error` set, retrying a Failed opening (`temp_id_b`), an orphaned opening,
        // or a brand-new opening must be rejected by `open_tenant_channel_inner` without creating
        // a new `TenantChannelOpening`.
        let (failed_tx, failed_rx) = tokio::sync::oneshot::channel();
        tenant
            .network_actor
            .send_message(NetworkActorMessage::new_command(
                FiberActorCommand::OpenTenantChannel {
                    command: command_b.clone(),
                    admission_error: Some("watchtower channel quota exceeded".to_string()),
                    reply: RpcReplyPort::from(failed_tx),
                },
            ))
            .expect("send OpenTenantChannel for failed opening");
        let failed_err = tokio::time::timeout(Duration::from_secs(5), failed_rx)
            .await
            .expect("failed opening admission rejection replies promptly")
            .expect("reply port open")
            .expect_err("failed opening must not bypass admission_error");
        assert!(failed_err.contains("quota exceeded"), "{failed_err}");
        assert!(tenant
            .store
            .get_tenant_channel_opening(&temp_id_b)
            .is_none());

        // Seed an orphaned opening while actor is live and verify `admission_error` rejects it too.
        let (_restartable_orphan, signer_orphan) = RestartableExternalSigner::create().await;
        let mat_orphan_live = signer_orphan.channel_open_material(false).await.unwrap();
        let orphan_live_id =
            derive_temp_channel_id_from_tlc_key(&mat_orphan_live.base_public_keys.tlc_base_key);
        let mut command_orphan_live = command_b.clone();
        command_orphan_live.external_channel_signer = Some(mat_orphan_live);
        tenant
            .store
            .insert_channel_open_record(ChannelOpenRecord::new(
                orphan_live_id,
                peer.pubkey,
                command_orphan_live.funding_amount,
            ));
        tenant
            .store
            .put_tenant_channel_opening(TenantChannelOpening {
                command: command_orphan_live.clone(),
                channel_id: orphan_live_id,
                result: None,
                terminated: false,
            });
        let (orphan_tx, orphan_rx) = tokio::sync::oneshot::channel();
        tenant
            .network_actor
            .send_message(NetworkActorMessage::new_command(
                FiberActorCommand::OpenTenantChannel {
                    command: command_orphan_live,
                    admission_error: Some("watchtower channel quota exceeded".to_string()),
                    reply: RpcReplyPort::from(orphan_tx),
                },
            ))
            .expect("send OpenTenantChannel for orphaned opening");
        let orphan_err = tokio::time::timeout(Duration::from_secs(5), orphan_rx)
            .await
            .expect("orphaned opening admission rejection replies promptly")
            .expect("reply port open")
            .expect_err("orphaned opening must not bypass admission_error");
        assert!(orphan_err.contains("quota exceeded"), "{orphan_err}");
        assert!(tenant
            .store
            .get_tenant_channel_opening(&orphan_live_id)
            .is_none());

        // Brand-new opening with `admission_error` must also be rejected cleanly.
        let (_restartable_fresh, signer_fresh) = RestartableExternalSigner::create().await;
        let mat_fresh = signer_fresh.channel_open_material(false).await.unwrap();
        let fresh_id =
            derive_temp_channel_id_from_tlc_key(&mat_fresh.base_public_keys.tlc_base_key);
        let mut command_fresh = command_b;
        command_fresh.external_channel_signer = Some(mat_fresh);
        let (fresh_tx, fresh_rx) = tokio::sync::oneshot::channel();
        tenant
            .network_actor
            .send_message(NetworkActorMessage::new_command(
                FiberActorCommand::OpenTenantChannel {
                    command: command_fresh,
                    admission_error: Some("watchtower channel quota exceeded".to_string()),
                    reply: RpcReplyPort::from(fresh_tx),
                },
            ))
            .expect("send OpenTenantChannel for fresh opening");
        let fresh_err = tokio::time::timeout(Duration::from_secs(5), fresh_rx)
            .await
            .expect("fresh opening admission rejection replies promptly")
            .expect("reply port open")
            .expect_err("fresh opening must be rejected by admission_error");
        assert!(fresh_err.contains("quota exceeded"), "{fresh_err}");
        assert!(tenant.store.get_tenant_channel_opening(&fresh_id).is_none());
    })
    .await;
}

#[tokio::test]
async fn test_remote_force_close_cancels_pending_signature_rejects_submission_and_restarts_cleanly()
{
    Box::pin(async {
        use crate::fiber::channel::{
            ChannelActor, ChannelActorStateStore, ChannelEphemeralConfig, ChannelEvent,
            ChannelInitializationOperation, ChannelInitializationParameter,
        };
        use crate::fiber::channel_signer::SignerNotification;
        use crate::fiber::network::FiberActorEvent;
        use crate::fiber::{FiberActorMessage, FiberActorRef};
        use crate::signing::notifications::{SigningChange, SigningScope};
        use fiber_types::{
            ChannelState, CloseFlags, NextChannelSignerMaterial, SignatureRequestId,
        };
        use ractor::{Actor, RpcReplyPort};

        init_tracing();
        let (_restartable, signer) = RestartableExternalSigner::create().await;
        let ([mut tenant, mut public_node], channel_id) =
            setup_restartable_external_channel(false, &signer).await;

        let inbound_payment = public_node
            .send_payment(SendPaymentCommand {
                target_pubkey: Some(tenant.pubkey),
                amount: Some(10_000),
                keysend: Some(true),
                max_fee_rate: Some(1000),
                final_tlc_expiry_delta: Some(MIN_TLC_EXPIRY_DELTA + 120_000),
                ..Default::default()
            })
            .await
            .expect("start inbound payment");
        approve_fixture_keysend(
            &signer,
            &public_node,
            inbound_payment.payment_hash,
            10_000,
            true,
        )
        .await;

        let last_applied_submission = std::sync::Arc::new(parking_lot::Mutex::new(None));
        wait_until_async_timeout(|| {
            let tenant_ref = &tenant;
            let signer_ref = &signer;
            let last_applied_slot = std::sync::Arc::clone(&last_applied_submission);
            async move {
                let status = get_signing_status(tenant_ref, channel_id)
                    .await
                    .unwrap()
                    .status;
                if let ChannelSigningStatus::SignatureRequired { transition, .. } = &status {
                    if *transition == ChannelSigningTransition::SendRevokeAndAck {
                        return true;
                    }
                    let submission = prepare_hosted_signature(signer_ref, channel_id, status).await;
                    assert_eq!(
                        submit_signature(tenant_ref, submission.clone())
                            .await
                            .unwrap(),
                        SubmitChannelSignatureResult::Applied
                    );
                    *last_applied_slot.lock() = Some(submission);
                }
                false
            }
        })
        .await;
        let prev_submission = last_applied_submission
            .lock()
            .take()
            .expect("CompleteReceivedCommitment submission applied");

        let pending_status = get_signing_status(&tenant, channel_id)
            .await
            .unwrap()
            .status;
        assert!(matches!(
            pending_status,
            ChannelSigningStatus::SignatureRequired {
                transition: ChannelSigningTransition::SendRevokeAndAck,
                ..
            }
        ));
        let pending_submission = prepare_hosted_signature(&signer, channel_id, pending_status).await;
        tenant.stop().await;
        public_node.stop().await;

        let to_notification =
            |submission: &SubmitChannelSignatureParams,
             rpc_reply: Option<RpcReplyPort<Result<fiber_types::SubmitSignatureOutcome, String>>>| {
                let material = submission.next_material.clone().unwrap();
                SignerNotification::ChannelSignatureReady {
                    channel_id,
                    request_id: SignatureRequestId(submission.request_id.into()),
                    signature: Ok(musig2::PartialSignature::from_slice(
                        &submission.partial_signature,
                    )
                    .unwrap()),
                    next_material: Some(NextChannelSignerMaterial {
                        v2_nonces: material
                            .v2_nonces
                            .iter()
                            .map(|n| musig2::PubNonce::from_bytes(n).unwrap())
                            .collect(),
                        commitment_points: material
                            .commitment_points
                            .iter()
                            .map(|(n, p)| (*n, (*p).try_into().unwrap()))
                            .collect(),
                        next_commitment_point: material
                            .next_commitment_point
                            .map(|p| p.try_into().unwrap()),
                        next_commitment_nonce: material
                            .next_commitment_nonce
                            .map(|n| musig2::PubNonce::from_bytes(&n).unwrap()),
                        next_revocation_nonce: material
                            .next_revocation_nonce
                            .map(|n| musig2::PubNonce::from_bytes(&n).unwrap()),
                    }),
                    rpc_reply,
                }
            };

        let mut state = tenant.get_channel_actor_state(channel_id);
        let deadline = state.pending_tlc_signature_deadline().unwrap();
        assert!(state.signing_context.is_awaiting_signature());

        let (sender, mut messages) = tokio::sync::mpsc::unbounded_channel();
        let (network, network_task) = Actor::spawn(None, DeadlineNetworkProbe, sender)
            .await
            .unwrap();
        let network_ref = FiberActorRef::from_network(&network);
        state.network = Some(network_ref.clone());

        let mut signing_changes = tenant
            .signing_events
            .hub
            .subscribe(SigningScope::Channel(None));
        let channel = ChannelActor::new(
            tenant.pubkey,
            public_node.pubkey,
            network_ref.clone(),
            tenant.store.clone(),
            None,
        )
        .with_signing_events(tenant.signing_events.channels(None));
        let (myself, actor_task) = Actor::spawn(None, DeadlineChannelProbe, ()).await.unwrap();

        // Snapshot a copy with an accepted signature before remote force-close so we can
        // also verify pre_start recovery of a closed channel carrying a stale accepted request.
        let mut stale_accepted_state = state.clone();
        assert!(channel
            .validate_and_checkpoint_signer_notification(
                &myself,
                &mut stale_accepted_state,
                to_notification(&pending_submission, None),
                deadline.saturating_sub(1),
            )
            .await
            .unwrap()
            .is_some());
        assert!(stale_accepted_state.signing_context.accepted_signature().is_some());
        // Restore the pre-checkpoint state into the store before testing remote force-close.
        tenant.store.insert_channel_actor_state(state.clone());

        // 1. Remote force-close confirmation must cancel the pending external signing request
        // and publish NoSignatureRequired on signing_events.
        let close_tx_hash = ckb_types::H256([0xAB; 32]);
        channel
            .handle_event(
                &myself,
                &mut state,
                ChannelEvent::ClosingTransactionConfirmed(close_tx_hash.clone(), true, false),
            )
            .await
            .expect("remote force-close confirmation succeeds");
        assert_eq!(
            state.state,
            ChannelState::Closed(
                CloseFlags::UNCOOPERATIVE_REMOTE | CloseFlags::WAITING_ONCHAIN_SETTLEMENT
            )
        );
        assert!(
            !state.signing_context.is_awaiting_signature(),
            "remote force-close must cancel pending signing request"
        );
        assert_eq!(
            crate::rpc::channel::to_rpc_channel_signing_status(&state).unwrap(),
            ChannelSigningStatus::NoSignatureRequired
        );
        let persisted_after_close = tenant.store.get_channel_actor_state(&channel_id).unwrap();
        assert!(persisted_after_close.is_closed());
        assert_eq!(
            crate::rpc::channel::to_rpc_channel_signing_status(&persisted_after_close).unwrap(),
            ChannelSigningStatus::NoSignatureRequired
        );
        let signing_event = tokio::time::timeout(Duration::from_secs(5), signing_changes.recv())
            .await
            .expect("signing event published on remote force-close")
            .expect("signing event channel open");
        match signing_event.as_ref() {
            SigningChange::Channel {
                channel_id: event_channel_id,
                status,
            } => {
                assert_eq!(*event_channel_id, channel_id);
                assert_eq!(
                    status.as_ref().unwrap(),
                    &ChannelSigningStatus::NoSignatureRequired
                );
            }
            other => panic!("unexpected signing event: {other:?}"),
        }

        // 2. Submitting either the cancelled pending signature or replaying a previously applied
        // signature must be rejected once the channel is closed.
        for submission in [&pending_submission, &prev_submission] {
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            let err = channel
                .handle_signer_notification(
                    &myself,
                    &mut state,
                    to_notification(submission, Some(RpcReplyPort::from(reply_tx))),
                )
                .await
                .expect_err("closed channel must reject signer notification");
            assert!(
                err.to_string().contains("closed channel"),
                "unexpected error: {err}"
            );
            let rpc_err = reply_rx
                .await
                .expect("rpc reply delivered")
                .expect_err("rpc reply must be Err for closed channel");
            assert!(
                rpc_err.contains("closed channel"),
                "unexpected rpc error: {rpc_err}"
            );
        }

        // 3a. Restarting the cleanly closed channel actor succeeds.
        let (restored_actor, restored_handle) = Actor::spawn(
            None,
            ChannelActor::new(
                tenant.pubkey,
                public_node.pubkey,
                network_ref.clone(),
                tenant.store.clone(),
                None,
            )
            .with_signing_events(tenant.signing_events.channels(None)),
            ChannelInitializationParameter {
                operation: ChannelInitializationOperation::RestoreOfflineChannel(channel_id),
                ephemeral_config: ChannelEphemeralConfig::default(),
                private_key: tenant.private_key.clone(),
            },
        )
        .await
        .expect("closed channel actor must restore cleanly");
        restored_actor.stop(None);
        restored_handle.await.unwrap();

        // 3b. Restarting a persisted closed channel that still carried a stale accepted signature
        // (both past and before the TLC safety deadline) must cancel the stale request cleanly in
        // pre_start without invoking force_close_expired_signature or resume_external_v2.
        for tlc_expiry in [0u64, u64::MAX] {
            let mut closed_with_stale_request = stale_accepted_state.clone();
            closed_with_stale_request.state = ChannelState::Closed(
                CloseFlags::UNCOOPERATIVE_REMOTE | CloseFlags::WAITING_ONCHAIN_SETTLEMENT,
            );
            closed_with_stale_request.shutdown_transaction_hash = Some(close_tx_hash.clone());
            for tlc in &mut closed_with_stale_request.tlc_state.received_tlcs.tlcs {
                tlc.expiry = tlc_expiry;
            }
            assert!(closed_with_stale_request
                .signing_context
                .is_awaiting_signature());
            assert!(closed_with_stale_request
                .signing_context
                .accepted_signature()
                .is_some());
            tenant
                .store
                .insert_channel_actor_state(closed_with_stale_request);

            let (restored_actor, restored_handle) = Actor::spawn(
                None,
                ChannelActor::new(
                    tenant.pubkey,
                    public_node.pubkey,
                    network_ref.clone(),
                    tenant.store.clone(),
                    None,
                )
                .with_signing_events(tenant.signing_events.channels(None)),
                ChannelInitializationParameter {
                    operation: ChannelInitializationOperation::RestoreOfflineChannel(channel_id),
                    ephemeral_config: ChannelEphemeralConfig::default(),
                    private_key: tenant.private_key.clone(),
                },
            )
            .await
            .expect("closed channel with stale accepted signature must start cleanly");

            let cleaned = tenant.store.get_channel_actor_state(&channel_id).unwrap();
            assert!(cleaned.is_closed());
            assert!(!cleaned.signing_context.is_awaiting_signature());
            assert!(cleaned.signing_context.accepted_signature().is_none());
            assert_eq!(
                crate::rpc::channel::to_rpc_channel_signing_status(&cleaned).unwrap(),
                ChannelSigningStatus::NoSignatureRequired
            );
            let event = tokio::time::timeout(Duration::from_secs(5), signing_changes.recv())
                .await
                .expect("pre_start publishes NoSignatureRequired when cancelling stale request")
                .expect("signing event channel open");
            assert!(matches!(
                event.as_ref(),
                SigningChange::Channel {
                    channel_id: event_channel_id,
                    status: Ok(ChannelSigningStatus::NoSignatureRequired),
                } if *event_channel_id == channel_id
            ));

            while let Ok(msg) = messages.try_recv() {
                assert!(
                    !matches!(
                        msg,
                        NetworkActorMessage::Fiber(FiberActorMessage::Event(
                            FiberActorEvent::ClosingTransactionPending(..)
                        )) | NetworkActorMessage::Fiber(FiberActorMessage::Command(
                            FiberActorCommand::SendFiberMessage(
                                crate::fiber::network::FiberMessageWithTarget {
                                    message: crate::fiber::types::FiberMessage::ChannelNormalOperation(
                                        crate::fiber::types::FiberChannelMessage::RevokeAndAckV2(_)
                                    ),
                                    ..
                                }
                            )
                        ))
                    ),
                    "pre_start on closed channel must not force-close or send RevokeAndAckV2: {msg:?}"
                );
            }

            restored_actor.stop(None);
            restored_handle.await.unwrap();
        }

        myself.stop(None);
        network.stop(None);
        actor_task.await.unwrap();
        network_task.await.unwrap();
    })
    .await;
}
