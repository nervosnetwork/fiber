use super::contracts::{get_script_by_contract, Contract};
#[cfg(not(target_arch = "wasm32"))]
use crate::utils::encrypt_decrypt_file::{decrypt_from_file, encrypt_to_file};
use crate::Result;
#[cfg(not(target_arch = "wasm32"))]
use ckb_sdk::IndexerRpcAsyncClient;
use ckb_sdk::{
    traits::{
        DefaultCellCollector, DefaultHeaderDepResolver, DefaultTransactionDependencyProvider,
    },
    CkbRpcAsyncClient,
};
use ckb_types::packed::Script;
use ckb_types::prelude::Pack;
use clap_serde_derive::clap::{self};
use clap_serde_derive::ClapSerde;
use fiber_types::{UdtArgInfo, UdtCfgInfos};
use secp256k1::SecretKey;
#[cfg(not(target_arch = "wasm32"))]
use std::fs;
#[cfg(not(target_arch = "wasm32"))]
use tracing::info;
use {ckb_hash::blake2b_256, secp256k1::SECP256K1};

use std::path::PathBuf;

/// Default subdirectory name under the node base directory for CKB actor files.
pub const DEFAULT_CKB_BASE_DIR_NAME: &str = "ckb";
/// Default fee rate (in shannons/KB) used by the watchtower when building revocation and settlement transactions.
pub const DEFAULT_WATCHTOWER_FEE_RATE: u64 = 1000;
/// Default setting for whether automatic CPFP fee bumping (sweeper) is enabled.
pub const DEFAULT_SWEEPER_ENABLED: bool = true;
/// Default percentage increase in effective package fee rate applied on each CPFP/RBF bump.
pub const DEFAULT_SWEEPER_FEE_BUMP_PERCENT: u64 = 20;
/// Default minimum interval (in seconds) between consecutive CPFP fee bumps for the same parent transaction.
pub const DEFAULT_SWEEPER_BUMP_INTERVAL_SECONDS: u64 = 60;
/// Default maximum effective package fee rate (in shannons/KB) the sweeper is allowed to pay.
pub const DEFAULT_SWEEPER_MAX_FEE_RATE: u64 = 20_000;
const DEFAULT_CKB_NODE_RPC_URL: &str = "http://127.0.0.1:8114";
#[cfg(not(target_arch = "wasm32"))]
const ENV_FIBER_SECRET_KEY_PASSWORD: &str = "FIBER_SECRET_KEY_PASSWORD";

#[derive(ClapSerde, Debug, Clone)]
pub struct CkbConfig {
    /// ckb base directory
    #[arg(
        name = "CKB_BASE_DIR",
        long = "ckb-base-dir",
        env,
        help = format!("base directory for ckb actor [default: $BASE_DIR/{}]", DEFAULT_CKB_BASE_DIR_NAME)
    )]
    pub base_dir: Option<PathBuf>,

    #[default(DEFAULT_CKB_NODE_RPC_URL.to_string())]
    #[arg(
        name = "CKB_NODE_RPC_URL",
        long = "ckb-node-rpc-url",
        env,
        help = "rpc url to connect the ckb node [default: http://127.0.0.1:8114]"
    )]
    pub rpc_url: String,

    #[arg(
        name = "CKB_UDT_WHITELIST",
        long = "ckb-udt-whitelist",
        env,
        help = "a list of supported UDT scripts"
    )]
    pub udt_whitelist: Option<UdtCfgInfos>,

    #[default(4000)]
    #[arg(
        name = "CKB_TX_TRACING_POLLING_INTERVAL_MS",
        long = "ckb-tx-tracing-polling-interval-ms",
        env,
        help = "polling interval for ckb tx tracing actor in milliseconds [default: 4000]"
    )]
    pub tx_tracing_polling_interval_ms: u64,

    /// Fee rate (in shannons/KB) used by the watchtower when building revocation and settlement transactions.
    #[default(DEFAULT_WATCHTOWER_FEE_RATE)]
    #[arg(
        name = "CKB_WATCHTOWER_FEE_RATE",
        long = "ckb-watchtower-fee-rate",
        env,
        help = "fee rate in shannons/KB for watchtower transactions [default: 1000]"
    )]
    pub watchtower_fee_rate: u64,

    /// Whether to enable automatic CPFP fee bumping (sweeper) for unconfirmed transactions.
    #[default(DEFAULT_SWEEPER_ENABLED)]
    #[arg(
        name = "CKB_SWEEPER_ENABLED",
        long = "ckb-sweeper-enabled",
        env,
        help = "enable automatic CPFP fee bumping (sweeper) for unconfirmed transactions [default: true]"
    )]
    pub sweeper_enabled: bool,

    /// Percentage to increase the effective package fee rate on each CPFP/RBF bump.
    #[default(DEFAULT_SWEEPER_FEE_BUMP_PERCENT)]
    #[arg(
        name = "CKB_SWEEPER_FEE_BUMP_PERCENT",
        long = "ckb-sweeper-fee-bump-percent",
        env,
        help = "percentage increase in effective package fee rate per CPFP bump [default: 20]"
    )]
    pub sweeper_fee_bump_percent: u64,

    /// Minimum interval (in seconds) between consecutive CPFP fee bumps for the same transaction.
    #[default(DEFAULT_SWEEPER_BUMP_INTERVAL_SECONDS)]
    #[arg(
        name = "CKB_SWEEPER_BUMP_INTERVAL_SECONDS",
        long = "ckb-sweeper-bump-interval-seconds",
        env,
        help = "interval in seconds between CPFP fee bumps [default: 60]"
    )]
    pub sweeper_bump_interval_seconds: u64,

    /// Maximum effective fee rate (in shannons/KB) the sweeper is allowed to pay.
    #[default(DEFAULT_SWEEPER_MAX_FEE_RATE)]
    #[arg(
        name = "CKB_SWEEPER_MAX_FEE_RATE",
        long = "ckb-sweeper-max-fee-rate",
        env,
        help = "maximum effective fee rate in shannons/KB for sweeper CPFP bumps [default: 20000]"
    )]
    pub sweeper_max_fee_rate: u64,

    /// Use an external shell command to build funding tx.
    ///
    /// The command is executed by `cmd /C` in Windows, and by `sh -c` in other systems.
    ///
    /// The command receives a JSON object from stdin with following keys:
    /// - `tx`: The current `Transaction`. This can be `null` for the first funding request.
    /// - `request`: The `FundingRequest` to fulfil.
    /// - `rpc_url`: RPC URL to connect the CKB node.
    /// - `funding_source_lock_script`: The lock script who provides input cells for funding.
    ///
    /// Example:
    ///
    /// ```json
    /// ```
    ///
    /// The command MUST use non-zero exit status to indicate failures and print error message to stderr.
    /// It MUST print Transaction in JSON to stdout on success building.
    #[arg(
        name = "FIBER_FUNDING_TX_SHELL_BUILDER",
        long = "fiber-funding-tx-shell-builder",
        env,
        help = "Use an external shell command to build funding tx. [default: None]"
    )]
    #[cfg(not(target_arch = "wasm32"))]
    pub funding_tx_shell_builder: Option<String>,

    #[arg(skip)]
    #[cfg(target_arch = "wasm32")]
    pub wasm_secret_key: Option<SecretKey>,
}

impl CkbConfig {
    pub fn base_dir(&self) -> &PathBuf {
        self.base_dir.as_ref().expect("have set base dir")
    }

    pub fn create_base_dir(&self) -> Result<()> {
        if !self.base_dir().exists() {
            std::fs::create_dir_all(self.base_dir()).map_err(Into::into)
        } else {
            Ok(())
        }
    }

    pub fn ckb_rpc_client(&self) -> CkbRpcAsyncClient {
        new_ckb_rpc_async_client(&self.rpc_url)
    }

    #[cfg(target_arch = "wasm32")]
    pub fn read_secret_key(&self) -> Result<SecretKey> {
        Ok(self.wasm_secret_key.expect("SecretKey not found on wasm"))
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub fn read_secret_key(&self) -> Result<SecretKey> {
        self.create_base_dir()?;
        let password = std::env::var(ENV_FIBER_SECRET_KEY_PASSWORD).map_err(|_| {
            crate::Error::SecretKeyFileError(format!(
                "please set {} environment variable to encrypt and decrypt the secret key",
                ENV_FIBER_SECRET_KEY_PASSWORD
            ))
        })?;
        let password_bytes = password.as_bytes();

        let path = self.base_dir().join("key");
        if let Ok(plain_key_hex) = fs::read_to_string(&path) {
            let trimmed = plain_key_hex.trim();
            if trimmed.starts_with("0x") || trimmed.starts_with("0X") {
                return Err(crate::Error::SecretKeyFileError(
                    "key file appears to be plaintext but has an unsupported 0x prefix, please remove it".to_string(),
                ));
            }
            if let Ok(plain_key) = hex::decode(trimmed) {
                info!("secret key is using plain key format, start migrating to encrypted format");
                encrypt_to_file(&path, plain_key.as_ref(), password_bytes)
                    .map_err(crate::Error::SecretKeyFileError)?;
                info!("secret key migration done");
            }
        }

        let key_bin =
            decrypt_from_file(&path, password_bytes).map_err(crate::Error::SecretKeyFileError)?;
        SecretKey::from_slice(&key_bin).map_err(|err| {
            crate::Error::SecretKeyFileError(format!("invalid secret key data, error: {}", err))
        })
    }

    pub fn get_default_funding_lock_script(&self) -> Result<Script> {
        let secret_key = self.read_secret_key()?;
        let pubkey_hash = blake2b_256(secret_key.public_key(SECP256K1).serialize());
        Ok(get_script_by_contract(
            Contract::Secp256k1Lock,
            &pubkey_hash[0..20],
        ))
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn funding_tx_shell_builder_as_deref(&self) -> Option<&str> {
        self.funding_tx_shell_builder.as_deref()
    }

    #[cfg(target_arch = "wasm32")]
    #[doc(hidden)]
    pub fn funding_tx_shell_builder_as_deref(&self) -> Option<&str> {
        None
    }
}

pub trait UdtCfgInfosExt {
    fn find_matching_udt(&self, udt_script: &Script) -> Option<&UdtArgInfo>;
}

impl UdtCfgInfosExt for UdtCfgInfos {
    /// Find a matching UDT info by script (code_hash, hash_type, and args pattern)
    fn find_matching_udt(&self, udt_script: &Script) -> Option<&UdtArgInfo> {
        use regex::Regex;
        for udt in &self.0 {
            if let Ok(hash_type) = udt_script.hash_type().try_into() {
                if udt.script.code_hash.pack() == udt_script.code_hash()
                    && udt.script.hash_type == hash_type
                {
                    let args = format!("0x{:x}", udt_script.args().raw_data());
                    let pattern = match Regex::new(&udt.script.args) {
                        Ok(p) => p,
                        Err(e) => {
                            tracing::warn!(
                                "Invalid UDT regex pattern '{}': {e}, skipping",
                                udt.script.args
                            );
                            continue;
                        }
                    };
                    if pattern.is_match(&args) {
                        return Some(udt);
                    }
                }
            }
        }
        None
    }
}

pub const CKB_RPC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

pub fn new_ckb_rpc_async_client(rpc_url: &str) -> CkbRpcAsyncClient {
    #[cfg(not(target_arch = "wasm32"))]
    return CkbRpcAsyncClient::with_builder(rpc_url, |builder| {
        builder.timeout(CKB_RPC_TIMEOUT).no_proxy()
    })
    .expect("create ckb rpc client should not fail");
    #[cfg(target_arch = "wasm32")]
    return CkbRpcAsyncClient::new(rpc_url);
}

pub fn new_default_cell_collector(rpc_url: &str) -> DefaultCellCollector {
    #[cfg(not(target_arch = "wasm32"))]
    return DefaultCellCollector {
        indexer_client: IndexerRpcAsyncClient::with_builder(rpc_url, |builder| {
            builder.timeout(CKB_RPC_TIMEOUT).no_proxy()
        })
        .expect("create ckb indexer rpc client should not fail"),
        ckb_client: new_ckb_rpc_async_client(rpc_url),
        offchain: Default::default(),
        acceptable_indexer_leftbehind: 1,
    };
    #[cfg(target_arch = "wasm32")]
    return DefaultCellCollector::new(rpc_url);
}

pub fn new_default_header_dep_resolver(rpc_url: &str) -> DefaultHeaderDepResolver {
    DefaultHeaderDepResolver {
        ckb_client: new_ckb_rpc_async_client(rpc_url),
    }
}

pub async fn new_default_transaction_dependency_provider(
    rpc_url: &str,
    cache_capacity: usize,
) -> DefaultTransactionDependencyProvider {
    let provider = DefaultTransactionDependencyProvider::new(rpc_url, cache_capacity);
    #[cfg(not(target_arch = "wasm32"))]
    {
        provider.inner.lock().await.rpc_client = new_ckb_rpc_async_client(rpc_url);
    }
    provider
}
