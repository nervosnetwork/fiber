// #[cfg(not(target_arch = "wasm32"))]
// use crate::watchtower::WatchtowerStore;
use crate::fiber::{
    channel::{ChannelCommand, ChannelCommandWithId, RemoveTlcCommand},
    FiberActorCommand, FiberActorMessage, FiberActorRef, NetworkActorMessage,
};
use crate::rpc::utils::rpc_error;
use ckb_sdk::util::blake160;
use ckb_types::core::TransactionView;
use ckb_types::prelude::{Entity, Unpack};
use fiber_json_types::serde_utils::Hash256 as JsonHash256;
use fiber_types::{
    AddTlcCommand, Hash256, HashAlgorithm, RemoveTlcFulfill, TlcErr, TlcErrPacket, TlcErrorCode,
    NO_SHARED_SECRET,
};
#[cfg(not(target_arch = "wasm32"))]
use jsonrpsee::proc_macros::rpc;
use jsonrpsee::types::ErrorObjectOwned;
#[cfg(not(target_arch = "wasm32"))]
use jsonrpsee::Extensions;

use ractor::call;
use std::str::FromStr;
use std::{collections::HashMap, sync::Arc};

use ractor::{call_t, ActorRef};
use tokio::sync::RwLock;

use crate::{
    ckb::CkbChainMessage, fiber::network::DEFAULT_CHAIN_ACTOR_TIMEOUT, handle_actor_call,
    log_and_error,
};

pub use fiber_json_types::{
    AddTlcParams, AddTlcResult, CheckChannelShutdownParams, CommitmentSignedParams,
    RemoveTlcParams, RemoveTlcReason, SignExternalFundingTxParams, SignExternalFundingTxResult,
    SubmitCommitmentTransactionParams, SubmitCommitmentTransactionResult,
};

/// RPC module for development purposes, this module is not intended to be used in production.
/// This module will be disabled in release build.
#[cfg(not(target_arch = "wasm32"))]
#[rpc(server)]
trait DevRpc {
    /// Sends a commitment_signed message to the peer.
    #[method(name = "commitment_signed")]
    async fn commitment_signed(
        &self,
        params: CommitmentSignedParams,
    ) -> Result<(), ErrorObjectOwned>;

    /// Adds a TLC to a channel.
    #[method(name = "add_tlc")]
    async fn add_tlc(&self, params: AddTlcParams) -> Result<AddTlcResult, ErrorObjectOwned>;

    /// Removes a TLC from a channel.
    #[method(name = "remove_tlc")]
    async fn remove_tlc(&self, params: RemoveTlcParams) -> Result<(), ErrorObjectOwned>;

    /// Submit a commitment transaction to the chain
    #[method(name = "submit_commitment_transaction")]
    async fn submit_commitment_transaction(
        &self,
        params: SubmitCommitmentTransactionParams,
    ) -> Result<SubmitCommitmentTransactionResult, ErrorObjectOwned>;

    /// Manually trigger CheckShutdownTx on a channel.
    ///
    /// A tenant Biscuit routes this to the hosted tenant Fiber; other
    /// callers hit the public host node.
    #[method(name = "check_channel_shutdown", with_extensions)]
    async fn check_channel_shutdown(
        &self,
        params: CheckChannelShutdownParams,
    ) -> Result<(), ErrorObjectOwned>;

    /// Sign an external funding transaction with a provided private key.
    ///
    /// This is a development-only RPC that signs an unsigned funding transaction
    /// (returned from `open_channel_with_external_funding`) using the provided private key.
    /// The signed transaction can then be submitted via `submit_signed_funding_tx`.
    #[method(name = "sign_external_funding_tx")]
    async fn sign_external_funding_tx(
        &self,
        params: SignExternalFundingTxParams,
    ) -> Result<SignExternalFundingTxResult, ErrorObjectOwned>;
}

/// Development-only RPC module.
///
/// Unlike the channel/payment/invoice modules this one holds no scoped backend:
/// its handlers run on the host's CKB and network handles by design (they are all
/// operator-only except `check_channel_shutdown`, which resolves the calling
/// tenant's actor before using it).
pub struct DevRpcServerImpl {
    ckb_rpc_url: String,
    ckb_chain_actor: ActorRef<CkbChainMessage>,
    network_actor: ActorRef<NetworkActorMessage>,
    commitment_txs: Arc<RwLock<HashMap<(Hash256, u64), TransactionView>>>,
    #[cfg(not(target_arch = "wasm32"))]
    lsp_actor: crate::rpc::tenant::LspActorHandle,
}

impl DevRpcServerImpl {
    pub fn new(
        ckb_rpc_url: String,
        ckb_chain_actor: ActorRef<CkbChainMessage>,
        network_actor: ActorRef<NetworkActorMessage>,
        commitment_txs: Arc<RwLock<HashMap<(Hash256, u64), TransactionView>>>,
    ) -> Self {
        Self {
            ckb_rpc_url,
            ckb_chain_actor,
            network_actor,
            commitment_txs,
            #[cfg(not(target_arch = "wasm32"))]
            lsp_actor: None,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn with_lsp_actor(mut self, lsp_actor: crate::rpc::tenant::LspActorHandle) -> Self {
        self.lsp_actor = lsp_actor;
        self
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[async_trait::async_trait]
impl DevRpcServer for DevRpcServerImpl {
    /// Sends a commitment_signed message to the peer.
    async fn commitment_signed(
        &self,
        params: CommitmentSignedParams,
    ) -> Result<(), ErrorObjectOwned> {
        self.commitment_signed(params).await
    }

    /// Adds a TLC to a channel.
    async fn add_tlc(&self, params: AddTlcParams) -> Result<AddTlcResult, ErrorObjectOwned> {
        self.add_tlc(params).await
    }

    /// Removes a TLC from a channel.
    async fn remove_tlc(&self, params: RemoveTlcParams) -> Result<(), ErrorObjectOwned> {
        self.remove_tlc(params).await
    }

    /// Submit a commitment transaction to the chain
    async fn submit_commitment_transaction(
        &self,
        params: SubmitCommitmentTransactionParams,
    ) -> Result<SubmitCommitmentTransactionResult, ErrorObjectOwned> {
        self.submit_commitment_transaction(params).await
    }

    async fn check_channel_shutdown(
        &self,
        extensions: &Extensions,
        params: CheckChannelShutdownParams,
    ) -> Result<(), ErrorObjectOwned> {
        self.check_channel_shutdown(extensions, params).await
    }

    async fn sign_external_funding_tx(
        &self,
        params: SignExternalFundingTxParams,
    ) -> Result<SignExternalFundingTxResult, ErrorObjectOwned> {
        self.sign_external_funding_tx(params).await
    }
}
impl DevRpcServerImpl {
    pub async fn commitment_signed(
        &self,
        params: CommitmentSignedParams,
    ) -> Result<(), ErrorObjectOwned> {
        let channel_id = params.channel_id.into();
        let message = |rpc_reply| {
            NetworkActorMessage::new_command(FiberActorCommand::ControlFiberChannel(
                ChannelCommandWithId {
                    channel_id,
                    command: ChannelCommand::CommitmentSigned(Some(rpc_reply)),
                },
            ))
        };
        handle_actor_call!(self.network_actor, message, params)
    }

    pub async fn add_tlc(&self, params: AddTlcParams) -> Result<AddTlcResult, ErrorObjectOwned> {
        let channel_id = params.channel_id.into();
        let payment_hash = params.payment_hash.into();
        let hash_algorithm = params
            .hash_algorithm
            .map(HashAlgorithm::from)
            .unwrap_or_default();

        let message = |rpc_reply| -> NetworkActorMessage {
            NetworkActorMessage::new_command(FiberActorCommand::ControlFiberChannel(
                ChannelCommandWithId {
                    channel_id,
                    command: ChannelCommand::AddTlc(
                        AddTlcCommand {
                            upstream_tlc_key: None,
                            amount: params.amount,
                            payment_hash,
                            attempt_id: None,
                            expiry: params.expiry,
                            hash_algorithm,
                            onion_packet: None,
                            shared_secret: NO_SHARED_SECRET,
                            is_trampoline_hop: false,
                            previous_tlc: None,
                        },
                        rpc_reply,
                    ),
                },
            ))
        };
        handle_actor_call!(self.network_actor, message, params).map(|response| AddTlcResult {
            tlc_id: response.tlc_id,
        })
    }

    pub async fn remove_tlc(&self, params: RemoveTlcParams) -> Result<(), ErrorObjectOwned> {
        let channel_id = params.channel_id.into();
        let err_code = match &params.reason {
            RemoveTlcReason::RemoveTlcFail { error_code } => {
                let Ok(err) = TlcErrorCode::from_str(error_code) else {
                    return log_and_error!(params, format!("invalid error code: {}", error_code));
                };
                Some(err)
            }
            _ => None,
        };
        let reason = match &params.reason {
            RemoveTlcReason::RemoveTlcFulfill { payment_preimage } => {
                let preimage = (*payment_preimage).into();
                crate::fiber::types::RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
                    payment_preimage: preimage,
                })
            }
            RemoveTlcReason::RemoveTlcFail { .. } => {
                // TODO: maybe we should remove this PRC or move add_tlc and remove_tlc to `test` module?
                crate::fiber::types::RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(
                    TlcErr::new(err_code.expect("expect error code")),
                    // TODO: use tlc id to look up the shared secret in the store
                    &NO_SHARED_SECRET,
                ))
            }
        };
        let message = |rpc_reply| -> NetworkActorMessage {
            NetworkActorMessage::new_command(FiberActorCommand::ControlFiberChannel(
                ChannelCommandWithId {
                    channel_id,
                    command: ChannelCommand::RemoveTlc(
                        RemoveTlcCommand {
                            id: params.tlc_id,
                            reason,
                        },
                        rpc_reply,
                    ),
                },
            ))
        };

        handle_actor_call!(self.network_actor, message, params)
    }

    pub async fn submit_commitment_transaction(
        &self,
        params: SubmitCommitmentTransactionParams,
    ) -> Result<SubmitCommitmentTransactionResult, ErrorObjectOwned> {
        let channel_id = params.channel_id.into();
        if let Some(tx) = self
            .commitment_txs
            .read()
            .await
            .get(&(channel_id, params.commitment_number))
        {
            let checked_tx = crate::ckb::CheckedTx::verify_commitment(tx.clone())
                .map_err(|err| rpc_error(err.to_string()))?;
            if let Err(err) = call_t!(
                &self.ckb_chain_actor,
                CkbChainMessage::SendTx,
                DEFAULT_CHAIN_ACTOR_TIMEOUT,
                checked_tx
            )
            .unwrap()
            {
                Err(rpc_error(err.to_string()))
            } else {
                Ok(SubmitCommitmentTransactionResult {
                    tx_hash: JsonHash256(
                        tx.hash().as_slice().try_into().expect("Byte32 is 32 bytes"),
                    ),
                })
            }
        } else {
            Err(rpc_error("Commitment transaction not found".to_string()))
        }
    }

    pub async fn check_channel_shutdown(
        &self,
        #[cfg(not(target_arch = "wasm32"))] extensions: &Extensions,
        params: CheckChannelShutdownParams,
    ) -> Result<(), ErrorObjectOwned> {
        let channel_id = params.channel_id.into();
        #[cfg(not(target_arch = "wasm32"))]
        let tenant_context =
            crate::rpc::tenant::resolve_tenant_rpc_context(extensions, &self.lsp_actor).await?;
        #[cfg(not(target_arch = "wasm32"))]
        let actor = tenant_context
            .as_ref()
            .map(|context| context.fiber_actor.clone())
            .unwrap_or_else(|| FiberActorRef::from_network(&self.network_actor));
        #[cfg(target_arch = "wasm32")]
        let actor = FiberActorRef::from_network(&self.network_actor);
        let message = |rpc_reply| {
            FiberActorMessage::new_command(FiberActorCommand::CheckChannelShutdown(
                channel_id, rpc_reply,
            ))
        };

        let result = handle_actor_call!(actor, message, params);
        #[cfg(not(target_arch = "wasm32"))]
        drop(tenant_context);
        result
    }

    pub async fn sign_external_funding_tx(
        &self,
        params: SignExternalFundingTxParams,
    ) -> Result<SignExternalFundingTxResult, ErrorObjectOwned> {
        use ckb_sdk::{
            traits::{SecpCkbRawKeySigner, Signer},
            types::ScriptGroup,
            unlock::generate_message,
        };
        use ckb_types::{
            bytes::Bytes,
            packed::{self, WitnessArgs},
            prelude::{Builder, Entity, IntoTransactionView, Pack},
        };
        use secp256k1::SecretKey;
        use std::collections::hash_map::Entry;

        // Parse the private key
        let private_key_hex = params
            .private_key
            .strip_prefix("0x")
            .unwrap_or(&params.private_key);
        let private_key_bytes = hex::decode(private_key_hex)
            .map_err(|e| rpc_error(format!("invalid private key hex: {}", e)))?;
        if private_key_bytes.len() != 32 {
            return Err(rpc_error(format!(
                "invalid private key length: expected 32 bytes, got {}",
                private_key_bytes.len()
            )));
        }
        let secret_key = SecretKey::from_slice(&private_key_bytes)
            .map_err(|e| rpc_error(format!("invalid private key: {}", e)))?;

        // Convert the JSON transaction to a packed transaction
        let packed_tx: ckb_types::packed::Transaction = params.unsigned_funding_tx.clone().into();
        let tx_view = packed_tx.into_view();

        // Create signer for secp256k1 sighash
        let signer = SecpCkbRawKeySigner::new_with_secret_keys(vec![std::str::FromStr::from_str(
            hex::encode(secret_key.as_ref()).as_ref(),
        )
        .map_err(|e| rpc_error(format!("failed to create signer: {}", e)))?]);

        let pubkey_hash = blake160(
            secret_key
                .public_key(secp256k1::SECP256K1)
                .serialize()
                .as_ref(),
        );
        let ckb_client = crate::ckb::config::new_ckb_rpc_async_client(&self.ckb_rpc_url);

        // Resolve each input's previous output lock and keep only the secp sighash locks
        // owned by the provided private key. Inputs sharing the same lock script must be
        // signed as one script group.
        let mut signing_groups: Vec<ScriptGroup> = Vec::new();
        let mut group_index_by_lock: HashMap<Vec<u8>, usize> = HashMap::new();
        for (input_idx, input) in tx_view.inputs().into_iter().enumerate() {
            let previous_output = input.previous_output();
            let tx_hash: ckb_types::H256 = previous_output.tx_hash().unpack();
            let output_index: u32 = previous_output.index().unpack();
            let output_index = output_index as usize;
            let previous_tx = ckb_client
                .get_transaction(tx_hash.clone())
                .await
                .map_err(|e| rpc_error(format!("failed to fetch previous transaction: {}", e)))?;
            let previous_tx = previous_tx.and_then(|response| {
                response.transaction.map(|tx| match tx.inner {
                    ckb_jsonrpc_types::Either::Left(json) => {
                        let packed_tx: packed::Transaction = json.inner.into();
                        packed_tx.into_view()
                    }
                    ckb_jsonrpc_types::Either::Right(_) => {
                        panic!("bytes response format not used");
                    }
                })
            });
            let previous_tx = previous_tx.ok_or_else(|| {
                rpc_error(format!(
                    "previous transaction not found for input {}: {}",
                    input_idx, tx_hash
                ))
            })?;
            let previous_output = previous_tx.outputs().get(output_index).ok_or_else(|| {
                rpc_error(format!(
                    "previous output index {} out of bounds for input {}",
                    output_index, input_idx
                ))
            })?;
            let lock_script = previous_output.lock();
            if lock_script.args().raw_data().as_ref() != pubkey_hash.as_bytes() {
                continue;
            }

            let lock_script_key = lock_script.as_slice().to_vec();
            match group_index_by_lock.entry(lock_script_key) {
                Entry::Occupied(entry) => {
                    signing_groups[*entry.get()].input_indices.push(input_idx);
                }
                Entry::Vacant(entry) => {
                    let mut script_group = ScriptGroup::from_lock_script(&lock_script);
                    script_group.input_indices.push(input_idx);
                    let group_index = signing_groups.len();
                    signing_groups.push(script_group);
                    entry.insert(group_index);
                }
            }
        }

        if signing_groups.is_empty() {
            return Err(rpc_error(
                "no transaction inputs matched the provided private key".to_string(),
            ));
        }

        let mut witnesses: Vec<packed::Bytes> = tx_view.witnesses().into_iter().collect();
        for script_group in signing_groups {
            let input_idx = *script_group
                .input_indices
                .first()
                .expect("script group should contain at least one input");
            let zero_lock = Bytes::from(vec![0u8; 65]);
            let message = generate_message(&tx_view, &script_group, zero_lock)
                .map_err(|e| rpc_error(format!("failed to generate sighash message: {}", e)))?;

            let signature = signer
                .sign(pubkey_hash.as_bytes(), &message, true, &tx_view)
                .map_err(|e| rpc_error(format!("failed to sign message: {}", e)))?;

            while witnesses.len() <= input_idx {
                witnesses.push(Default::default());
            }

            let witness_data = witnesses[input_idx].raw_data();
            let witness: WitnessArgs = WitnessArgs::from_slice(&witness_data).unwrap_or_default();

            let updated_witness = witness.as_builder().lock(Some(signature).pack()).build();
            witnesses[input_idx] = updated_witness.as_bytes().pack();
        }

        // Build the signed transaction
        let signed_tx = tx_view
            .as_advanced_builder()
            .set_witnesses(witnesses)
            .build();

        // Convert back to JSON transaction
        let signed_funding_tx = ckb_jsonrpc_types::Transaction::from(signed_tx.data());

        Ok(SignExternalFundingTxResult { signed_funding_tx })
    }
}
