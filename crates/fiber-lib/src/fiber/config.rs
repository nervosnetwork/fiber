use crate::fiber::gossip_policy::GossipPolicyConfig;
use crate::fiber::peer_message_policy::PeerMessagePolicyConfig;
#[cfg(target_arch = "wasm32")]
use crate::fiber::KeyPair;
#[cfg(not(target_arch = "wasm32"))]
use crate::fiber::{onion_service::OnionConfig, proxy::ProxyConfig};
use crate::{ckb::contracts::Contract, invoice::Currency, Error, Result};
use ckb_jsonrpc_types::{CellDep, Script};
use ckb_types::packed::Script as PackedScript;
use ckb_types::prelude::{Builder, Entity, Pack};
use clap_serde_derive::{
    clap::{self},
    ClapSerde,
};
use fiber_types::protocol::AnnouncedNodeName;
use fiber_types::Pubkey;
pub use fiber_types::DEFAULT_FINAL_TLC_EXPIRY_DELTA;
#[cfg(not(any(test, feature = "bench")))]
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::PathBuf,
    str::FromStr,
};
use tentacle::secio::{PublicKey, SecioKeyPair};

use fiber_types::FeatureVector;

pub const CKB_SHANNONS: u64 = 100_000_000; // 1 CKB = 10 ^ 8 shannons
pub const DEFAULT_MIN_SHUTDOWN_FEE: u64 = CKB_SHANNONS; // 1 CKB prepared for shutdown transaction fee

/// By default, listen to any tcp port allocated by the kernel.
pub const DEFAULT_LISTENING_ADDR: &str = "/ip4/0.0.0.0/tcp/0";

const MIN_OCCUPIED_CAPACITY: u64 = 99 * CKB_SHANNONS; // 99 CKB for V2 commitment lock occupied capacity

/// Default ckb funding amount when auto accepting an open channel request.
pub const DEFAULT_AUTO_ACCEPT_CHANNEL_CKB_FUNDING_AMOUNT: u64 =
    MIN_OCCUPIED_CAPACITY + DEFAULT_MIN_SHUTDOWN_FEE;

/// Default minimum ckb funding amount for auto accepting an open channel request.
pub const DEFAULT_OPEN_CHANNEL_AUTO_ACCEPT_MIN_CKB_FUNDING_AMOUNT: u64 = 100 * CKB_SHANNONS;

/// Default number of JIT channels a liquidity node will open at the same time.
pub const DEFAULT_JIT_MAX_INFLIGHT_OPENS: usize = 8;

/// Default funding negotiation timeout for JIT channel opens, in seconds.
pub const DEFAULT_JIT_FUNDING_TIMEOUT_SECONDS: u64 = 180;

/// Default per-peer cooldown after a failed or aborted JIT channel open, in seconds.
pub const DEFAULT_JIT_OPEN_FAILURE_COOLDOWN_SECONDS: u64 = 30;

/// Default timeout waiting for a receiver to reveal the payment preimage on a pre-broadcast JIT open, in seconds.
pub const DEFAULT_JIT_PREIMAGE_TIMEOUT_SECONDS: u64 = 15;

/// Default maximum number of concurrent in-flight JIT opens allowed from the same peer IP address.
pub const DEFAULT_JIT_MAX_INFLIGHT_OPENS_PER_IP: usize = 2;

/// Default maximum time to hold an incoming trampoline payment for an offline JIT peer (0 disables).
pub const DEFAULT_JIT_OFFLINE_HOLD_SECONDS: u64 = 0;

/// Maximum configurable offline hold duration (7 days).
pub const MAX_JIT_OFFLINE_HOLD_SECONDS: u64 = 7 * 24 * 60 * 60;

/// Default TTL for persisted JIT peer registrations (14 days).
pub const DEFAULT_JIT_REGISTRATION_TTL_SECONDS: u64 = 14 * 24 * 60 * 60;

/// Maximum configurable TTL for persisted JIT peer registrations (90 days).
pub const MAX_JIT_REGISTRATION_TTL_SECONDS: u64 = 90 * 24 * 60 * 60;

// The default commitment delay is 1 epochs.
pub const DEFAULT_COMMITMENT_DELAY_EPOCHS: u64 = 1;

/// The expiry delta to forward a tlc, in milliseconds, default to 4 hours.
pub const DEFAULT_TLC_EXPIRY_DELTA: u64 = 4 * 60 * 60 * 1000;

/// 4 hours for each epoch
#[cfg(not(debug_assertions))]
pub const MILLI_SECONDS_PER_EPOCH: u64 = 4 * 60 * 60 * 1000;
#[cfg(debug_assertions)]
// 2 seconds for testing environment, so default 2/3 commitment_delay_epoch is 6 * 2/3 * 2 = 8 seconds
// we need to make sure 2/3 commitment_delay_epoch is greater than MIN_TLC_EXPIRY_DELTA
pub const MILLI_SECONDS_PER_EPOCH: u64 = 2 * 1000;

/// The minimal expiry delta to forward a tlc, in milliseconds, 160 minutes.
/// expect it >= 2/3 commitment_delay_epoch, default DEFAULT_COMMITMENT_DELAY_EPOCHS is 1 epoch
pub const MIN_TLC_EXPIRY_DELTA: u64 =
    DEFAULT_COMMITMENT_DELAY_EPOCHS * MILLI_SECONDS_PER_EPOCH * 2 / 3;

/// The maximum expiry delta for a payment, in milliseconds. 2 weeks
pub const MAX_PAYMENT_TLC_EXPIRY_LIMIT: u64 = 14 * 24 * 60 * 60 * 1000; // 2 weeks

/// The minimal value of a tlc. 0 means no minimal value.
pub const DEFAULT_TLC_MIN_VALUE: u128 = 0;

/// The fee for forwarding peer tlcs. Proportional to the amount of the forwarded tlc.
/// The unit is millionths of the amount. 1000 means 0.1%.
pub const DEFAULT_TLC_FEE_PROPORTIONAL_MILLIONTHS: u128 = 1000;

/// Whether to automatically announce the node on startup. false means not announcing.
pub const DEFAULT_AUTO_ANNOUNCE_NODE: bool = true;

/// The interval to reannounce NodeAnnouncement, in seconds.
pub const DEFAULT_ANNOUNCE_NODE_INTERVAL_SECONDS: u64 = 3600;

/// The maximum time to hold a tlc, in milliseconds.
#[cfg(not(debug_assertions))]
pub const DEFAULT_HOLD_TLC_TIMEOUT: u64 = 120 * 1000;
#[cfg(debug_assertions)]
pub const DEFAULT_HOLD_TLC_TIMEOUT: u64 = 20 * 1000;

/// The interval to maintain the gossip network, in milli-seconds.
#[cfg(not(any(test, feature = "bench")))]
pub const DEFAULT_GOSSIP_NETWORK_MAINTENANCE_INTERVAL_MS: u64 = 1000 * 60;
#[cfg(any(test, feature = "bench"))]
// This config is needed for the timely processing of gossip messages.
// Without this, some tests may fail due to the delay in processing gossip messages.
pub const DEFAULT_GOSSIP_NETWORK_MAINTENANCE_INTERVAL_MS: u64 = 50;

/// Maximal number of inbound connections.
pub const DEFAULT_MAX_INBOUND_PEERS: usize = 16;

/// Minimal number of outbound connections.
pub const DEFAULT_MIN_OUTBOUND_PEERS: usize = 8;

/// Funding timeout in seconds since the channel is created.
pub const DEFAULT_FUNDING_TIMEOUT_SECONDS: u64 = 60 * 60 * 24; // 1 day

/// External funding timeout in seconds (how long to wait for user to submit signed funding tx).
pub const DEFAULT_EXTERNAL_FUNDING_TIMEOUT_SECONDS: u64 = 60 * 5; // 5 minutes

/// The interval to maintain the gossip network, in milli-seconds.
#[cfg(not(any(test, feature = "bench")))]
pub const DEFAULT_GOSSIP_STORE_MAINTENANCE_INTERVAL_MS: u64 = 20 * 1000;
#[cfg(any(test, feature = "bench"))]
// This config is needed for the timely processing of gossip messages.
// Without this, some tests may fail due to the delay in processing gossip messages.
pub const DEFAULT_GOSSIP_STORE_MAINTENANCE_INTERVAL_MS: u64 = 50;

/// Whether to sync the network graph from the network. true means syncing.
pub const DEFAULT_SYNC_NETWORK_GRAPH: bool = true;

/// Whether every store write waits for the disk before it returns.
pub const DEFAULT_STORE_SYNC_WRITES: bool = false;

/// How many channel states are kept in the in-memory read cache. 0 disables the cache.
pub const DEFAULT_STORE_CHANNEL_CACHE_CAPACITY: usize = 4096;

pub const PAYMENT_MAX_PARTS_LIMIT: u64 = 24;

// See comment in `LdkConfig` for why do we need to specify both name and long,
// and prefix them with `ckb-`/`CKB_`.
#[derive(ClapSerde, Debug, Clone)]
pub struct FiberConfig {
    /// ckb base directory
    #[arg(
        name = "FIBER_BASE_DIR",
        long = "fiber-base-dir",
        env,
        help = "base directory for fiber [default: $BASE_DIR/fiber]"
    )]
    pub(crate) base_dir: Option<PathBuf>,

    /// listening address for fiber network [default: "/ip4/0.0.0.0/tcp/0" (random tcp port)]
    #[arg(name = "FIBER_LISTENING_ADDR", long = "fiber-listening-addr", env)]
    pub(crate) listening_addr: Option<String>,

    /// additional listening addresses for fiber network, merged with `listening_addr`
    #[arg(
        name = "FIBER_LISTENING_ADDRS",
        long = "fiber-listening-addrs",
        env,
        value_parser,
        num_args = 0..,
        value_delimiter = ','
    )]
    pub(crate) listening_addrs: Vec<String>,

    /// whether to announce listening address [default: false]
    #[arg(
        name = "FIBER_ANNOUNCE_LISTENING_ADDR",
        long = "fiber-announce-listening-addr",
        env
    )]
    pub(crate) announce_listening_addr: Option<bool>,

    /// whether to announce or process private address, this should be set to false unless you are running a private network or testing [default: false]
    #[arg(
        name = "FIBER_ANNOUNCE_PRIVATE_ADDR",
        long = "fiber-announce-private-addr",
        env
    )]
    pub(crate) announce_private_addr: Option<bool>,

    /// addresses to be announced to fiber network (separated by `,`)
    #[arg(name = "FIBER_ANNOUNCED_ADDRS", long = "fiber-announced-addrs", env, value_parser, num_args = 0.., value_delimiter = ',')]
    pub(crate) announced_addrs: Vec<String>,

    /// bootstrap node addresses to be connected at startup (separated by `,`)
    #[arg(name = "FIBER_BOOTNODE_ADDRS", long = "fiber-bootnode-addrs", env, value_parser, num_args = 0.., value_delimiter = ',')]
    pub bootnode_addrs: Vec<String>,

    /// node name to be announced to fiber network
    #[arg(
        name = "FIBER_ANNOUNCED_NODE_NAME",
        long = "fiber-announced-node-name",
        env
    )]
    pub(crate) announced_node_name: Option<AnnouncedNodeName>,

    /// chain spec file path, can be "mainnet", "testnet", or a file path to a custom chain spec
    #[arg(name = "FIBER_CHAIN", long = "fiber-chain", env)]
    pub chain: String,

    /// lock script configurations related to fiber network
    #[arg(name = "FIBER_SCRIPTS", long = "fiber-scripts", env, value_parser, num_args = 0.., value_delimiter = ',')]
    pub scripts: Vec<FiberScript>,

    /// minimum ckb funding amount for auto accepting an open channel requests, unit: shannons [default: 10000000000 shannons]
    #[arg(
        name = "FIBER_OPEN_CHANNEL_AUTO_ACCEPT_MIN_CKB_FUNDING_AMOUNT",
        long = "fiber-open-channel-auto-accept-min-ckb-funding-amount",
        env,
        help = "minimum ckb funding amount for auto accepting an open channel requests, unit: shannons [default: 10000000000 shannons]"
    )]
    pub open_channel_auto_accept_min_ckb_funding_amount: Option<u64>,
    /// whether to accept open channel requests with ckb funding amount automatically, unit: shannons [default: 10000000000 shannons], if this is set to zero, it means to disable auto accept
    #[arg(
        name = "FIBER_AUTO_ACCEPT_CHANNEL_CKB_FUNDING_AMOUNT",
        long = "fiber-auto-accept-channel-ckb-funding-amount",
        env,
        help = "whether to accept open channel requests with ckb funding amount automatically, unit: shannons [default: 10000000000 shannons], if this is set to zero, it means to disable auto accept"
    )]
    pub auto_accept_channel_ckb_funding_amount: Option<u64>,

    /// Just-in-time (JIT) channel configuration. Loaded from config files.
    #[arg(skip)]
    #[serde(default)]
    #[default(JitConfig::default())]
    pub jit: JitConfig,

    /// The expiry delta to forward a tlc, in milliseconds. [default: 14400000 (4 hours)]
    #[arg(
        name = "FIBER_TLC_EXPIRY_DELTA",
        long = "fiber-tlc-expiry-delta",
        env,
        help = "The expiry delta to forward a tlc, in milliseconds. [default: 14400000 (4 hours)]"
    )]
    pub tlc_expiry_delta: Option<u64>,

    /// The minimal value of a tlc. [default: 0 (no minimal value)]
    #[arg(
        name = "FIBER_TLC_MIN_VALUE",
        long = "fiber-tlc-min-value",
        env,
        help = "The minimal value of a tlc. [default: 0 (no minimal value)]"
    )]
    pub tlc_min_value: Option<u128>,

    /// The fee for forwarding peer tlcs. Proportional to the amount of the forwarded tlc. The unit is millionths of the amount. [default: 1000 (0.1%)]
    #[arg(
        name = "FIBER_TLC_FEE_PROPORTIONAL_MILLIONTHS",
        long = "fiber-tlc-fee-proportional-millionths",
        env,
        help = "The fee for forwarding peer tlcs. Proportional to the amount of the forwarded tlc. The unit is millionths of the amount. [default: 1000 (0.1%)]"
    )]
    pub tlc_fee_proportional_millionths: Option<u128>,

    /// Whether to automatically announce the node on startup. [default: true]
    #[arg(
        name = "FIBER_AUTO_ANNOUNCE_NODE",
        long = "fiber-auto-announce-node",
        env,
        help = "Whether to automatically announce the node on startup. [default: true]"
    )]
    pub auto_announce_node: Option<bool>,

    // TODO: the more sensible default value for this option is a reasonable interval like one day
    // if this node has public channels, otherwise don't reannounce (or announce) at all.
    /// The interval to reannounce NodeAnnouncement, in seconds. 0 means never reannounce. [default: 3600 (1 hour)]
    #[arg(
        name = "FIBER_ANNOUNCE_NODE_INTERVAL_SECONDS",
        long = "fiber-announce-node-interval-seconds",
        env,
        help = "The interval to reannounce NodeAnnouncement, in seconds. 0 means never reannounce. [default: 3600 (1 hour)]"
    )]
    pub(crate) announce_node_interval_seconds: Option<u64>,

    /// Gossip network maintenance interval, in milli-seconds. [default: 60000]
    /// This is the interval to maintain the gossip network, including connecting to more peers, etc.
    #[arg(
        name = "FIBER_GOSSIP_NETWORK_MAINTENANCE_INTERVAL_MS",
        long = "fiber-gossip-network-maintenance-interval-ms",
        env,
        help = "Gossip network maintenance interval, in milli-seconds. [default: 60000]"
    )]
    pub(crate) gossip_network_maintenance_interval_ms: Option<u64>,

    /// Maximal number of inbound connections. The node will disconnect inbound connections
    /// when the number of inbound connection exceeds this number. [default: 16]
    #[arg(
        name = "FIBER_MAX_INBOUND_PEERS",
        long = "fiber-max-inbound-peers",
        env,
        help = "Maximal number of inbound connections. The node will disconnect inbound connections when the number of inbound connection exceeds this number. [default: 16]"
    )]
    pub(crate) max_inbound_peers: Option<usize>,

    /// Minimal number of outbound connections. The node will try to connect to more peers
    /// when the number of outbound connection is less than this number. [default: 8]
    #[arg(
        name = "FIBER_MIN_OUTBOUND_PEERS",
        long = "fiber-min-outbound-peers",
        env,
        help = "Minimal number of outbound connections. The node will try to connect to more peers when the number of outbound connection is less than this number. [default: 8]"
    )]
    pub(crate) min_outbound_peers: Option<usize>,

    /// Whether to automatically schedule reconnect backoff for peers with active channels. [default: true]
    #[arg(
        name = "FIBER_ENABLE_PEER_RECONNECT_BACKOFF",
        long = "fiber-enable-peer-reconnect-backoff",
        env,
        help = "Whether to automatically schedule reconnect backoff for peers with active channels. [default: true]"
    )]
    pub(crate) enable_peer_reconnect_backoff: Option<bool>,

    /// Gossip store maintenance interval, in milli-seconds. [default: 20000]
    /// This is the interval to maintain the gossip store, including saving messages whose complete dependencies
    /// are available, etc.
    #[arg(
        name = "FIBER_GOSSIP_STORE_MAINTENANCE_INTERVAL_MS",
        long = "fiber-gossip-store-maintenance-interval-ms",
        env,
        help = "Gossip store maintenance interval, in milli-seconds. [default: 20000]"
    )]
    pub(crate) gossip_store_maintenance_interval_ms: Option<u64>,

    /// Gossip policy configuration. This is loaded from config files only and is intentionally
    /// not configurable via command-line flags or environment variables.
    #[arg(skip)]
    #[serde(default)]
    #[default(GossipPolicyConfig::default())]
    pub(crate) gossip_policy: GossipPolicyConfig,

    /// Peer message policy configuration. This is loaded from config files only and is
    /// intentionally not configurable via command-line flags or environment variables.
    /// Limits are disabled by setting the corresponding fields to 0; see
    /// `PeerMessagePolicyConfig` for details.
    #[arg(skip)]
    #[serde(default)]
    #[default(PeerMessagePolicyConfig::default())]
    pub(crate) peer_message_policy: PeerMessagePolicyConfig,

    /// Gossip network num targeted active syncing peers. [default: None]
    /// This is the number of peers to target for active syncing. This is the number of peers that we will
    /// send GetBroadcastMessages message to obtain the gossip messages that we missed during the time we
    /// were offiline. A larger number means more peers to receive updates from, but also more bandwidth usage.
    /// If None, it will use the default value.
    #[arg(
        name = "FIBER_GOSSIP_NETWORK_NUM_TARGETED_ACTIVE_SYNCING_PEERS",
        long = "fiber-gossip-network-num-targeted-active-syncing-peers",
        env,
        help = "Gossip network num targeted active syncing peers. [default: None]"
    )]
    pub(crate) gossip_network_num_targeted_active_syncing_peers: Option<usize>,

    /// Gossip network num targeted outbound passive syncing peers. [default: None]
    /// This is the number of peers to target for outbound passive syncing. This is the number of outbound peers
    /// that we will send BroadcastMessageFilter to receive updates from them. A larger number means more
    /// peers to receive updates from, but also more bandwidth usage. We only count the outbound peers here,
    /// because outbound peers are less likely to be malicious, and we want to receive updates from them.
    /// If None, it will use the default value.
    #[arg(
        name = "FIBER_GOSSIP_NETWORK_NUM_TARGETED_OUTBOUND_PASSIVE_SYNCING_PEERS",
        long = "fiber-gossip-network-num-targeted-outbound-passive-syncing-peers",
        env,
        help = "Gossip network num targeted outbound passive syncing peers. [default: None]"
    )]
    pub(crate) gossip_network_num_targeted_outbound_passive_syncing_peers: Option<usize>,

    /// Whether to sync the network graph from the network. [default: true]
    #[arg(
        name = "FIBER_SYNC_NETWORK_GRAPH",
        long = "fiber-sync-network-graph",
        env,
        help = "Whether to sync the network graph from the network. [default: true]"
    )]
    pub(crate) sync_network_graph: Option<bool>,

    /// Whether every store write waits for the disk before it returns. Off is faster, but a
    /// power loss or a hard reboot can lose the last writes and bring the node back with an
    /// older channel state. A node that holds others' funds should turn it on. [default: false]
    #[arg(
        name = "FIBER_STORE_SYNC_WRITES",
        long = "fiber-store-sync-writes",
        env,
        help = "Whether every store write waits for the disk before it returns. Off is faster, but a power loss can lose the last writes; a node that holds others' funds should turn it on. [default: false]"
    )]
    pub(crate) store_sync_writes: Option<bool>,

    /// How many channel states are kept in the in-memory read cache. Reads then answer from
    /// memory instead of decoding the stored record; 0 disables the cache and always reads the
    /// database. Only effective while a single process owns the database. [default: 4096]
    #[arg(
        name = "FIBER_STORE_CHANNEL_CACHE_CAPACITY",
        long = "fiber-store-channel-cache-capacity",
        env,
        help = "How many channel states are kept in the in-memory read cache; 0 disables it. [default: 4096]"
    )]
    pub(crate) store_channel_cache_capacity: Option<usize>,

    /// The interval to check watchtower, in seconds. 0 means never check. [default: 60 (1 minute)]
    #[arg(
        name = "FIBER_WATCHTOWER_CHECK_INTERVAL_SECONDS",
        long = "fiber-watchtower-check-interval-seconds",
        env,
        help = "The interval to check watchtower, in seconds. 0 means never check. [default: 60 (1 minute)]"
    )]
    pub watchtower_check_interval_seconds: Option<u64>,

    /// The url of the standalone watchtower rpc server. [default: None]
    #[arg(
        name = "FIBER_STANDALONE_WATCHTOWER_RPC_URL",
        long = "fiber-standalone-watchtower-rpc-url",
        env,
        help = "The url of the standalone watchtower rpc server. [default: None]"
    )]
    pub standalone_watchtower_rpc_url: Option<String>,

    /// The RPC token of the standalone watchtower. [default: None]
    #[arg(
        name = "FIBER_STANDALONE_WATCHTOWER_TOKEN",
        long = "fiber-standalone-watchtower-token",
        env,
        help = "The RPC token of the standalone watchtower. [default: None]"
    )]
    pub standalone_watchtower_token: Option<String>,

    /// Disable built-in watchtower actor. [default: false]
    #[arg(
        name = "FIBER_DISABLE_BUILT_IN_WATCHTOWER",
        long = "fiber-disable-built-in-watchtower",
        env,
        help = "Disable built-in watchtower actor. [default: false]"
    )]
    pub disable_built_in_watchtower: Option<bool>,
    #[cfg(target_arch = "wasm32")]
    #[arg(skip)]
    pub wasm_key_pair: Option<KeyPair>,

    /// Max allowed number of pending channel openings from one peer. [default: 20]
    #[arg(
        name = "FIBER_TO_BE_ACCEPTED_CHANNELS_NUMBER_LIMIT",
        long = "fiber-to-be-accepted-channels-number-limit",
        env,
        help = "Max allowed number of pending channel openings from one peer. [default: 20]"
    )]
    pub to_be_accepted_channels_number_limit: Option<usize>,

    /// Max allowed storage bytes of channels to be accepted from one peer. [default: 50KB]
    #[arg(
        name = "FIBER_TO_BE_ACCEPTED_CHANNELS_BYTESS_LIMIT",
        long = "fiber-to-be-accepted-channels-bytes-limit",
        env,
        help = "Max allowed bytes of channels to be accepted from one peer. [default: 50KB]"
    )]
    pub to_be_accepted_channels_bytes_limit: Option<usize>,

    /// Max allowed number of pending channel openings globally. [default: 100]
    #[arg(
        name = "FIBER_PENDING_CHANNELS_NUMBER_LIMIT",
        long = "fiber-pending-channels-number-limit",
        env,
        help = "Max allowed number of pending channel openings globally. [default: 100]"
    )]
    pub pending_channels_number_limit: Option<usize>,

    /// Default timeout to auto close a funding channel. [default: 1 day]
    #[arg(
        name = "FIBER_FUNDING_TIMEOUT_SECONDS",
        long = "fiber-funding-timeout-seconds",
        env,
        help = "Default timeout to auto close a funding channel. [default: 1 day]"
    )]
    #[default(DEFAULT_FUNDING_TIMEOUT_SECONDS)]
    pub funding_timeout_seconds: u64,

    /// Timeout to abort external funding channel while waiting for signed tx. [default: 5 minutes]
    #[arg(
        name = "FIBER_EXTERNAL_FUNDING_TIMEOUT_SECONDS",
        long = "fiber-external-funding-timeout-seconds",
        env,
        help = "Timeout to abort external funding channel while waiting for signed tx. [default: 5 minutes]"
    )]
    #[default(DEFAULT_EXTERNAL_FUNDING_TIMEOUT_SECONDS)]
    pub external_funding_timeout_seconds: u64,

    /// Listen to WebSocket on the same TCP port
    #[arg(
        name = "FIBER_REUSE_PORT_FOR_WEBSOCKET",
        long = "fiber-reuse-port-for-websocket",
        env,
        help = "Whether to re-use the same TCP port to listen for WebSocket [default: true]"
    )]
    #[default(true)]
    pub reuse_port_for_websocket: bool,

    /// Metrics address
    #[cfg(feature = "metrics")]
    #[arg(
        name = "FIBER_METRICS_ADDR",
        long = "fiber-metrics-addr",
        env,
        help = "Address for metrics endpoint (e.g., 127.0.0.1:9090). Requires binary to be compiled with RUSTFLAGS=\"--cfg tokio_unstable\" and metrics feature enabled"
    )]
    pub metrics_addr: Option<String>,

    /// SOCKS5 proxy configuration
    #[cfg(not(target_arch = "wasm32"))]
    #[arg(skip)]
    #[serde(default)]
    pub proxy: ProxyConfig,

    /// Tor onion hidden service configuration
    #[cfg(not(target_arch = "wasm32"))]
    #[arg(skip)]
    #[serde(default)]
    pub onion: OnionConfig,
}

#[cfg(not(any(test, feature = "bench")))]
static FIBER_SECRET_KEYS: Lazy<
    parking_lot::Mutex<std::collections::HashMap<PathBuf, super::KeyPair>>,
> = Lazy::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

impl FiberConfig {
    /// Returns the CKB invoice currency corresponding to the configured chain.
    pub fn currency(&self) -> Currency {
        match self.chain.as_str() {
            "mainnet" => Currency::Fibb,
            "testnet" => Currency::Fibt,
            _ => Currency::Fibd,
        }
    }

    pub fn base_dir(&self) -> &PathBuf {
        self.base_dir.as_ref().expect("have set base dir")
    }

    pub fn create_base_dir(&self) -> Result<()> {
        if !self.base_dir().exists() {
            fs::create_dir_all(self.base_dir())?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(self.base_dir(), fs::Permissions::from_mode(0o700));
        }
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn inner_read_or_generate_secret_key(&self) -> Result<super::KeyPair> {
        self.create_base_dir()?;
        super::key::KeyPair::read_or_generate(&self.base_dir().join("sk")).map_err(Into::into)
    }

    #[cfg(target_arch = "wasm32")]
    fn inner_read_or_generate_secret_key(&self) -> Result<super::KeyPair> {
        return Ok(self
            .wasm_key_pair
            .clone()
            .expect("SecretKey on wasm not found!"));
    }

    // `OnceCell` will make all actors in UI tests use the same secret key.
    // which is not what we want. So we disable it in tests.
    #[cfg(any(test, feature = "bench"))]
    pub fn read_or_generate_secret_key(&self) -> Result<super::KeyPair> {
        self.inner_read_or_generate_secret_key()
    }

    #[cfg(not(any(test, feature = "bench")))]
    pub fn read_or_generate_secret_key(&self) -> Result<super::KeyPair> {
        let key_path = self.base_dir().join("sk");
        let mut keys = FIBER_SECRET_KEYS.lock();
        if let Some(key) = keys.get(&key_path) {
            return Ok(key.clone());
        }
        let key = self.inner_read_or_generate_secret_key()?;
        keys.insert(key_path, key.clone());
        Ok(key)
    }

    pub fn store_path(&self) -> PathBuf {
        let path = self.base_dir().join("store");
        #[cfg(not(target_arch = "wasm32"))]
        {
            if !path.exists() {
                fs::create_dir_all(&path).expect("create store directory");
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o700));
            }
        }
        path
    }

    /// Derive a local-only, non-gossiping Fiber execution context for one
    /// hosted tenant while preserving chain, script and channel policy settings.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn hosted_tenant_config(&self, base_dir: PathBuf) -> Self {
        let mut config = self.clone();
        config.base_dir = Some(base_dir);
        config.listening_addr = Some("/ip4/127.0.0.1/tcp/0".to_string());
        config.announce_listening_addr = Some(false);
        config.announce_private_addr = Some(false);
        config.announced_addrs.clear();
        config.bootnode_addrs.clear();
        config.auto_announce_node = Some(false);
        config.announce_node_interval_seconds = Some(0);
        config.sync_network_graph = Some(false);
        config.min_outbound_peers = Some(0);
        config.reuse_port_for_websocket = false;
        // Isolate hosted tenants from host JIT service settings.
        config.jit = JitConfig::default();
        config
    }

    pub fn listening_addr(&self) -> &str {
        self.listening_addr
            .as_deref()
            .unwrap_or(DEFAULT_LISTENING_ADDR)
    }

    /// Returns the effective listening addresses. The legacy `listening_addr` is always first,
    /// followed by all entries from `listening_addrs`.
    pub fn listening_addrs(&self) -> Vec<&str> {
        std::iter::once(self.listening_addr())
            .chain(self.listening_addrs.iter().map(String::as_str))
            .collect()
    }

    pub fn announce_listening_addr(&self) -> bool {
        self.announce_listening_addr.unwrap_or(false)
    }

    pub fn announce_private_addr(&self) -> bool {
        self.announce_private_addr.unwrap_or(false)
    }

    pub fn open_channel_auto_accept_min_ckb_funding_amount(&self) -> u64 {
        self.open_channel_auto_accept_min_ckb_funding_amount
            .unwrap_or(DEFAULT_OPEN_CHANNEL_AUTO_ACCEPT_MIN_CKB_FUNDING_AMOUNT)
    }

    pub fn auto_accept_channel_ckb_funding_amount(&self) -> u64 {
        self.auto_accept_channel_ckb_funding_amount
            .unwrap_or(DEFAULT_AUTO_ACCEPT_CHANNEL_CKB_FUNDING_AMOUNT)
    }

    /// Validate parsed JIT config fields and mainnet/testnet safety invariants.
    pub fn validate(&self) -> std::result::Result<(), String> {
        if let Some(raw) = &self.jit.lsp_pubkey {
            parse_jit_pubkey(raw).map_err(|err| format!("invalid fiber.jit.lsp_pubkey: {err}"))?;
        }
        let mut seen_udt_names = HashSet::new();
        for entry in &self.jit.udts {
            let name = entry.name.trim();
            if name.is_empty() {
                return Err("invalid fiber.jit.udts: entry name must not be empty".to_string());
            }
            if !seen_udt_names.insert(entry.name.as_str()) {
                return Err(format!(
                    "invalid fiber.jit.udts: duplicate UDT entry '{}'",
                    entry.name
                ));
            }
        }
        if let Some(peers) = &self.jit.sponsor_allowed_peers {
            for raw in peers {
                parse_jit_pubkey(raw)
                    .map_err(|err| format!("invalid fiber.jit.sponsor_allowed_peers: {err}"))?;
            }
        }
        if self.jit_sponsor_receiver_reserve()
            && matches!(self.currency(), Currency::Fibb | Currency::Fibt)
        {
            let has_allowlist = self
                .jit
                .sponsor_allowed_peers
                .as_ref()
                .is_some_and(|peers| !peers.is_empty());
            if !has_allowlist {
                return Err(format!(
                    "jit.sponsor_receiver_reserve on {} requires a non-empty jit.sponsor_allowed_peers allowlist",
                    self.chain
                ));
            }
            if self.jit.sponsor_max_total_ckb.is_none_or(|cap| cap == 0) {
                return Err(format!(
                    "jit.sponsor_receiver_reserve on {} requires jit.sponsor_max_total_ckb > 0",
                    self.chain
                ));
            }
        }
        if self
            .jit
            .max_open_fee
            .is_some_and(|fee| fee > u128::from(u64::MAX))
        {
            return Err("jit.max_open_fee must fit in u64".to_string());
        }
        if self
            .jit
            .open_fee
            .is_some_and(|fee| fee > u128::from(u64::MAX))
        {
            return Err("jit.open_fee must fit in u64".to_string());
        }
        if self
            .jit
            .max_amount
            .is_some_and(|max| max > u128::from(u64::MAX))
        {
            return Err("jit.max_amount for CKB must fit in u64".to_string());
        }
        if self.jit_service_enabled() {
            if self.jit_max_inflight_opens() == 0 {
                return Err("jit.max_inflight_opens must be > 0".to_string());
            }
            if self.jit_max_funding() > u128::from(u64::MAX) {
                return Err("jit.max_funding must fit in u64".to_string());
            }
            if self.jit_min_amount() > u128::from(u64::MAX) {
                return Err("jit.min_amount must fit in u64".to_string());
            }
            if self.jit_inbound_cushion() > u128::from(u64::MAX) {
                return Err("jit.inbound_cushion must fit in u64".to_string());
            }
        }
        if self.jit_self_funded_reserve() {
            if !self.jit_service_enabled() {
                return Err(
                    "jit.self_funded_reserve requires jit.service_enabled = true".to_string(),
                );
            }
            if self.jit_sponsor_receiver_reserve() {
                return Err(
                    "jit.self_funded_reserve conflicts with jit.sponsor_receiver_reserve"
                        .to_string(),
                );
            }
            if self.jit.open_fee.is_none() {
                return Err("jit.self_funded_reserve requires explicit jit.open_fee".to_string());
            }
            let min_reserve = u128::from(DEFAULT_AUTO_ACCEPT_CHANNEL_CKB_FUNDING_AMOUNT);
            let open_fee = self.jit.open_fee.unwrap_or(0);
            if open_fee.saturating_add(min_reserve) > u128::from(u64::MAX) {
                return Err(
                    "jit.self_funded_reserve requires jit.open_fee + channel reserve to fit in u64"
                        .to_string(),
                );
            }
            let min_required = min_reserve
                .saturating_add(open_fee)
                .saturating_add(self.tlc_min_value().max(1));
            if self.jit_min_amount() < min_required {
                return Err(format!(
                    "jit.self_funded_reserve requires jit.min_amount ({}) >= channel reserve + jit.open_fee + tlc_min_value ({})",
                    self.jit_min_amount(),
                    min_required
                ));
            }
            let min_max_funding = min_reserve
                .saturating_add(self.jit_min_amount())
                .saturating_sub(open_fee);
            if self.jit_max_funding() <= min_reserve * 2 {
                return Err(format!(
                    "jit.self_funded_reserve requires jit.max_funding ({}) > 2x channel reserve ({})",
                    self.jit_max_funding(),
                    min_reserve * 2
                ));
            }
            if self.jit_max_funding() < min_max_funding {
                return Err(format!(
                    "jit.self_funded_reserve requires jit.max_funding ({}) >= channel reserve + jit.min_amount - jit.open_fee ({})",
                    self.jit_max_funding(),
                    min_max_funding
                ));
            }
        }
        if self.jit_offline_hold_seconds() > MAX_JIT_OFFLINE_HOLD_SECONDS {
            return Err(format!(
                "jit.offline_hold_seconds ({}) must be <= {MAX_JIT_OFFLINE_HOLD_SECONDS}",
                self.jit_offline_hold_seconds()
            ));
        }
        if self.jit_offline_hold_seconds() > 0 && !self.jit_service_enabled() {
            return Err("jit.offline_hold_seconds requires jit.service_enabled = true".to_string());
        }
        if self.jit.registration_ttl_seconds == Some(0) {
            return Err("jit.registration_ttl_seconds must be > 0".to_string());
        }
        if self.jit_registration_ttl_seconds() > MAX_JIT_REGISTRATION_TTL_SECONDS {
            return Err(format!(
                "jit.registration_ttl_seconds ({}) must be <= {MAX_JIT_REGISTRATION_TTL_SECONDS}",
                self.jit_registration_ttl_seconds()
            ));
        }
        Ok(())
    }

    pub fn jit_lsp_pubkey(&self) -> Option<Pubkey> {
        let raw = self.jit.lsp_pubkey.as_deref()?;
        parse_jit_pubkey(raw).ok()
    }

    pub fn jit_service_enabled(&self) -> bool {
        self.jit.service_enabled.unwrap_or(false)
    }

    /// Configured CKB JIT open fee, in shannons. `None` means the operator did not set one.
    /// Unset refuses a funded CKB open. Explicit 0 charges nothing.
    /// UDT JIT channels do not use this fee.
    pub fn jit_open_fee(&self) -> Option<u128> {
        self.jit.open_fee
    }

    /// Smallest CKB payment, in shannons, that opens a JIT channel. Not applied to UDT.
    pub fn jit_min_amount(&self) -> u128 {
        self.jit.min_amount.unwrap_or(0)
    }

    /// Largest CKB funding amount, in shannons, including the cell reserve.
    pub fn jit_max_funding(&self) -> u128 {
        self.jit.max_funding.unwrap_or(0)
    }

    /// Extra CKB, in shannons, locked beyond a JIT CKB payment. Not applied to UDT.
    pub fn jit_inbound_cushion(&self) -> u128 {
        self.jit.inbound_cushion.unwrap_or(0)
    }

    /// Configured per-UDT JIT entries referencing `ckb.udt_whitelist` by name.
    pub fn jit_udts(&self) -> &[JitUdtConfig] {
        &self.jit.udts
    }

    pub fn jit_max_inflight_opens(&self) -> usize {
        self.jit
            .max_inflight_opens
            .unwrap_or(DEFAULT_JIT_MAX_INFLIGHT_OPENS)
    }

    pub fn jit_sponsor_receiver_reserve(&self) -> bool {
        self.jit.sponsor_receiver_reserve.unwrap_or(false)
    }

    pub fn jit_sponsor_allowed_peers(&self) -> Option<HashSet<Pubkey>> {
        self.jit.sponsor_allowed_peers.as_ref().map(|peers| {
            peers
                .iter()
                .filter_map(|raw| parse_jit_pubkey(raw).ok())
                .collect()
        })
    }

    pub fn jit_sponsor_max_total_ckb(&self) -> Option<u64> {
        self.jit.sponsor_max_total_ckb
    }

    pub fn jit_open_failure_cooldown_seconds(&self) -> u64 {
        self.jit
            .open_failure_cooldown_seconds
            .unwrap_or(DEFAULT_JIT_OPEN_FAILURE_COOLDOWN_SECONDS)
    }

    pub fn jit_self_funded_reserve(&self) -> bool {
        self.jit.self_funded_reserve.unwrap_or(false)
    }

    pub fn jit_offline_hold_seconds(&self) -> u64 {
        self.jit
            .offline_hold_seconds
            .unwrap_or(DEFAULT_JIT_OFFLINE_HOLD_SECONDS)
    }

    pub fn jit_registration_ttl_seconds(&self) -> u64 {
        self.jit
            .registration_ttl_seconds
            .unwrap_or(DEFAULT_JIT_REGISTRATION_TTL_SECONDS)
    }

    /// Receiver CKB cap advertised in `JitChannelRegister`. `None` refuses CKB JIT opens.
    ///
    /// Shannons above the cell reserve for CKB. Per-UDT caps live on `jit.udts`.
    pub fn jit_max_amount(&self) -> Option<u128> {
        self.jit.max_amount
    }

    /// Largest open fee this receiver will accept from its liquidity node.
    /// `None` accepts only 0.
    pub fn jit_max_open_fee(&self) -> Option<u128> {
        self.jit.max_open_fee
    }

    pub fn jit_channel_advertised(&self) -> bool {
        self.jit_lsp_pubkey().is_some() || self.jit_service_enabled()
    }

    pub fn jit_channel_config(&self) -> JitChannelConfig {
        self.jit_channel_config_with_whitelist(&fiber_types::UdtCfgInfos::default())
    }

    pub fn jit_channel_config_with_whitelist(
        &self,
        whitelist: &fiber_types::UdtCfgInfos,
    ) -> JitChannelConfig {
        let udts = self.jit.resolve_udts_lenient(whitelist);
        JitChannelConfig {
            lsp_pubkey: self.jit_lsp_pubkey(),
            service_enabled: self.jit_service_enabled(),
            open_fee: self.jit.open_fee,
            min_amount: self.jit_min_amount(),
            max_funding: self.jit_max_funding(),
            inbound_cushion: self.jit_inbound_cushion(),
            udts,
            has_configured_udts: !self.jit.udts.is_empty(),
            max_amount: self.jit_max_amount(),
            max_open_fee: self.jit_max_open_fee(),
            max_inflight_opens: self.jit_max_inflight_opens(),
            sponsor_receiver_reserve: self.jit_sponsor_receiver_reserve(),
            sponsor_allowed_peers: self.jit_sponsor_allowed_peers(),
            sponsor_max_total_ckb: self.jit_sponsor_max_total_ckb(),
            open_failure_cooldown_seconds: self.jit_open_failure_cooldown_seconds(),
            self_funded_reserve: self.jit_self_funded_reserve(),
            offline_hold_seconds: self.jit_offline_hold_seconds(),
            registration_ttl_seconds: self.jit_registration_ttl_seconds(),
        }
    }

    pub fn tlc_expiry_delta(&self) -> u64 {
        self.tlc_expiry_delta.unwrap_or(DEFAULT_TLC_EXPIRY_DELTA)
    }

    pub fn tlc_min_value(&self) -> u128 {
        self.tlc_min_value.unwrap_or(DEFAULT_TLC_MIN_VALUE)
    }

    pub fn tlc_fee_proportional_millionths(&self) -> u128 {
        self.tlc_fee_proportional_millionths
            .unwrap_or(DEFAULT_TLC_FEE_PROPORTIONAL_MILLIONTHS)
    }

    pub fn auto_announce_node(&self) -> bool {
        self.auto_announce_node
            .unwrap_or(DEFAULT_AUTO_ANNOUNCE_NODE)
    }

    pub fn announce_node_interval_seconds(&self) -> u64 {
        self.announce_node_interval_seconds
            .unwrap_or(DEFAULT_ANNOUNCE_NODE_INTERVAL_SECONDS)
    }

    /// Reads or creates the node key and returns its public key.
    pub fn try_public_key(&self) -> Result<PublicKey> {
        let secio_kp: SecioKeyPair = self.read_or_generate_secret_key()?.into();
        Ok(secio_kp.public_key())
    }

    pub fn public_key(&self) -> PublicKey {
        self.try_public_key().expect("read or generate secret key")
    }

    pub fn gossip_network_maintenance_interval_ms(&self) -> u64 {
        self.gossip_network_maintenance_interval_ms
            .unwrap_or(DEFAULT_GOSSIP_NETWORK_MAINTENANCE_INTERVAL_MS)
    }

    pub fn max_inbound_peers(&self) -> usize {
        self.max_inbound_peers.unwrap_or(DEFAULT_MAX_INBOUND_PEERS)
    }

    pub fn min_outbound_peers(&self) -> usize {
        self.min_outbound_peers
            .unwrap_or(DEFAULT_MIN_OUTBOUND_PEERS)
    }

    pub fn enable_peer_reconnect_backoff(&self) -> bool {
        self.enable_peer_reconnect_backoff.unwrap_or(true)
    }

    pub fn gossip_store_maintenance_interval_ms(&self) -> u64 {
        self.gossip_store_maintenance_interval_ms
            .unwrap_or(DEFAULT_GOSSIP_STORE_MAINTENANCE_INTERVAL_MS)
    }

    pub fn sync_network_graph(&self) -> bool {
        self.sync_network_graph
            .unwrap_or(DEFAULT_SYNC_NETWORK_GRAPH)
    }

    pub fn store_sync_writes(&self) -> bool {
        self.store_sync_writes.unwrap_or(DEFAULT_STORE_SYNC_WRITES)
    }

    /// How many channel states the store keeps in its in-memory read cache; `0` disables it.
    pub fn store_channel_cache_capacity(&self) -> usize {
        self.store_channel_cache_capacity
            .unwrap_or(DEFAULT_STORE_CHANNEL_CACHE_CAPACITY)
    }

    pub fn gen_node_features(&self) -> FeatureVector {
        // TODO: override default features from config settings
        // ...
        let mut fv = FeatureVector::default();
        // Channel V2 combines independent nonce sessions and full on-chain hashes.
        fv.set_channel_v2_required();
        if self.jit_channel_advertised() {
            fv.set_jit_channel_optional();
        }
        fv
    }
}

/// Per-UDT JIT channel policy referencing an entry in `ckb.udt_whitelist` by `name`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct JitUdtConfig {
    /// Name of the UDT entry in `ckb.udt_whitelist`.
    pub name: String,
    /// Smallest UDT payment, in token units, this LSP will open a JIT channel for.
    pub min_amount: Option<u128>,
    /// Largest UDT amount, in token units, this LSP will put into a JIT channel.
    pub max_funding: Option<u128>,
    /// Maximum CKB, in shannons, this LSP will lock as reserved capacity on a JIT UDT cell.
    pub ckb_capacity: Option<u64>,
    /// Largest inbound UDT amount, in token units, this receiver will accept on a JIT channel.
    pub max_amount: Option<u128>,
}

/// Structured JIT channel configuration under `fiber.jit`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct JitConfig {
    /// Hex pubkey of the liquidity node this receiver registers with for JIT channels.
    pub lsp_pubkey: Option<String>,
    /// Enable serving just-in-time channels to registered receivers.
    pub service_enabled: Option<bool>,
    /// CKB fee, in shannons, charged for opening a JIT CKB channel.
    pub open_fee: Option<u128>,
    /// Smallest CKB payment, in shannons, this node will open a JIT channel for.
    pub min_amount: Option<u128>,
    /// Largest CKB funding amount this node will put into a JIT channel, in shannons.
    pub max_funding: Option<u128>,
    /// Extra CKB, in shannons, locked beyond a JIT CKB payment.
    pub inbound_cushion: Option<u128>,
    /// Largest inbound CKB amount this receiver will accept on a JIT channel, in shannons.
    pub max_amount: Option<u128>,
    /// Largest open fee this receiver will quote on a JIT invoice.
    pub max_open_fee: Option<u128>,
    /// Maximum number of JIT channels this node will open at the same time.
    pub max_inflight_opens: Option<usize>,
    /// Whether this JIT liquidity node sponsors a 0-CKB receiver's reserved channel capacity on open.
    pub sponsor_receiver_reserve: Option<bool>,
    /// Optional allowlist of receiver hex pubkeys eligible for sponsored channel reserve.
    pub sponsor_allowed_peers: Option<Vec<String>>,
    /// Maximum cumulative CKB shannons committed to sponsored receiver reserves.
    pub sponsor_max_total_ckb: Option<u64>,
    /// Base cooldown after a failed or aborted JIT channel open for the same peer, in seconds.
    pub open_failure_cooldown_seconds: Option<u64>,
    /// Enable permissionless preimage-first JIT opens where the receiver's first CKB payment funds its own refundable reserve.
    pub self_funded_reserve: Option<bool>,
    /// Maximum time to hold an incoming trampoline payment while a JIT or private-channel receiver is offline, in seconds (0 disables).
    pub offline_hold_seconds: Option<u64>,
    /// TTL for persisted JIT peer registrations, in seconds.
    pub registration_ttl_seconds: Option<u64>,
    /// Per-UDT JIT policies referencing `ckb.udt_whitelist` entries by name.
    pub udts: Vec<JitUdtConfig>,
}

/// Resolved runtime JIT policy for one whitelisted UDT script.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JitUdtPolicy {
    pub min_amount: u128,
    pub max_funding: u128,
    pub ckb_capacity: u64,
    pub max_amount: Option<u128>,
}

/// Converts a `UdtScript` into an exact `PackedScript`, rejecting regex/wildcard `args`.
pub fn udt_script_to_exact_packed_script(
    script: &fiber_types::UdtScript,
) -> std::result::Result<PackedScript, String> {
    let raw_args = script.args.strip_prefix("0x").ok_or_else(|| {
        format!(
            "script args '{}' must be concrete lowercase hex starting with 0x (regex patterns and uppercase hex are not supported for JIT)",
            script.args
        )
    })?;
    if !raw_args.len().is_multiple_of(2)
        || !raw_args
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(format!(
            "script args '{}' must be concrete even-length lowercase hex (regex patterns and uppercase hex are not supported for JIT)",
            script.args
        ));
    }
    let args_bytes = hex::decode(raw_args)
        .map_err(|err| format!("failed to decode script args '{}': {err}", script.args))?;
    Ok(PackedScript::new_builder()
        .code_hash(script.code_hash.pack())
        .hash_type(script.hash_type)
        .args(args_bytes.pack())
        .build())
}

impl JitConfig {
    fn resolve_single_udt(
        entry: &JitUdtConfig,
        whitelist: &fiber_types::UdtCfgInfos,
    ) -> std::result::Result<(PackedScript, JitUdtPolicy), String> {
        let name = entry.name.trim();
        if name.is_empty() {
            return Err("invalid fiber.jit.udts: entry name must not be empty".to_string());
        }
        let matches: Vec<_> = whitelist
            .0
            .iter()
            .filter(|info| info.name == entry.name)
            .collect();
        let matched = match matches.as_slice() {
            [] => {
                return Err(format!(
                    "invalid fiber.jit.udts: unknown UDT '{}' (must match an entry in ckb.udt_whitelist)",
                    entry.name
                ));
            }
            [single] => *single,
            _ => {
                return Err(format!(
                    "invalid fiber.jit.udts: ambiguous duplicate UDT name '{}' in ckb.udt_whitelist",
                    entry.name
                ));
            }
        };
        let script = udt_script_to_exact_packed_script(&matched.script)
            .map_err(|err| format!("invalid fiber.jit.udts entry '{}': {err}", entry.name))?;
        if crate::ckb::config::UdtCfgInfosExt::find_matching_udt(whitelist, &script).is_none() {
            return Err(format!(
                "invalid fiber.jit.udts entry '{}': script does not match ckb.udt_whitelist at runtime",
                entry.name
            ));
        }
        let policy = JitUdtPolicy {
            min_amount: entry.min_amount.unwrap_or(0),
            max_funding: entry.max_funding.unwrap_or(0),
            ckb_capacity: entry.ckb_capacity.unwrap_or(0),
            max_amount: entry.max_amount,
        };
        Ok((script, policy))
    }

    /// Resolve all configured `fiber.jit.udts` entries against `ckb.udt_whitelist`.
    pub fn resolve_udts(
        &self,
        whitelist: &fiber_types::UdtCfgInfos,
    ) -> std::result::Result<HashMap<PackedScript, JitUdtPolicy>, String> {
        let mut seen_names = HashSet::new();
        let mut resolved = HashMap::new();
        for entry in &self.udts {
            if !seen_names.insert(entry.name.as_str()) {
                return Err(format!(
                    "invalid fiber.jit.udts: duplicate UDT entry '{}'",
                    entry.name
                ));
            }
            let (script, policy) = Self::resolve_single_udt(entry, whitelist)?;
            if resolved.insert(script, policy).is_some() {
                return Err(format!(
                    "invalid fiber.jit.udts: entry '{}' resolves to a duplicate UDT type script",
                    entry.name
                ));
            }
        }
        Ok(resolved)
    }

    /// Resolve configured `fiber.jit.udts` entries, logging and skipping invalid entries.
    ///
    /// Startup validation uses [`Self::resolve_udts`] to fail fast; this lenient variant
    /// is used when constructing runtime state directly (e.g. in tests that bypass `Config::parse`).
    pub fn resolve_udts_lenient(
        &self,
        whitelist: &fiber_types::UdtCfgInfos,
    ) -> HashMap<PackedScript, JitUdtPolicy> {
        let mut seen_names = HashSet::new();
        let mut resolved = HashMap::new();
        for entry in &self.udts {
            if !seen_names.insert(entry.name.as_str()) {
                tracing::warn!(
                    udt_name = %entry.name,
                    "Skipping duplicate fiber.jit.udts entry"
                );
                continue;
            }
            match Self::resolve_single_udt(entry, whitelist) {
                Ok((script, policy)) => {
                    if let std::collections::hash_map::Entry::Vacant(e) = resolved.entry(script) {
                        e.insert(policy);
                    } else {
                        tracing::warn!(
                            udt_name = %entry.name,
                            "Skipping fiber.jit.udts entry with duplicate resolved script"
                        );
                    }
                }
                Err(err) => {
                    tracing::warn!(%err, "Skipping invalid fiber.jit.udts entry");
                }
            }
        }
        resolved
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JitChannelConfig {
    pub lsp_pubkey: Option<Pubkey>,
    pub service_enabled: bool,
    pub open_fee: Option<u128>,
    pub min_amount: u128,
    pub max_funding: u128,
    pub inbound_cushion: u128,
    /// Per-UDT JIT policies resolved from `fiber.jit.udts` against `ckb.udt_whitelist`.
    pub udts: HashMap<PackedScript, JitUdtPolicy>,
    /// True when the operator listed at least one entry in `fiber.jit.udts`.
    pub has_configured_udts: bool,
    pub max_amount: Option<u128>,
    pub max_open_fee: Option<u128>,
    pub max_inflight_opens: usize,
    pub sponsor_receiver_reserve: bool,
    pub sponsor_allowed_peers: Option<HashSet<Pubkey>>,
    pub sponsor_max_total_ckb: Option<u64>,
    pub open_failure_cooldown_seconds: u64,
    pub self_funded_reserve: bool,
    pub offline_hold_seconds: u64,
    pub registration_ttl_seconds: u64,
}

impl JitChannelConfig {
    pub fn offline_hold_enabled(&self) -> bool {
        self.service_enabled && self.offline_hold_seconds > 0
    }

    pub fn offline_hold_ms(&self) -> u64 {
        self.offline_hold_seconds.saturating_mul(1_000)
    }

    pub fn registration_ttl_ms(&self) -> u64 {
        self.registration_ttl_seconds.saturating_mul(1_000)
    }

    /// Unset is 0. Callers that fund an open check [`Self::open_fee_required`] first.
    pub fn open_fee_amount(&self) -> u128 {
        self.open_fee.unwrap_or(0)
    }

    pub fn open_fee_required(&self) -> bool {
        self.service_enabled && self.max_funding > 0 && self.open_fee.is_none()
    }

    pub fn udt_policy(&self, script: &PackedScript) -> Option<&JitUdtPolicy> {
        self.udts.get(script)
    }

    pub fn has_udt_config(&self) -> bool {
        self.has_configured_udts || !self.udts.is_empty()
    }

    pub fn serves_ckb(&self) -> bool {
        self.service_enabled && self.max_funding > 0
    }

    pub fn receiver_max_amount(&self, asset: &Option<PackedScript>) -> Option<u128> {
        match asset {
            None => self.max_amount.filter(|&m| m > 0),
            Some(script) => self
                .udts
                .get(script)
                .and_then(|policy| policy.max_amount)
                .filter(|&m| m > 0),
        }
    }

    pub fn receiver_configured_assets(&self) -> Vec<Option<PackedScript>> {
        let mut assets = Vec::new();
        if self.max_amount.is_some_and(|m| m > 0) {
            assets.push(None);
        }
        let mut udt_scripts: Vec<_> = self
            .udts
            .iter()
            .filter_map(|(script, policy)| policy.max_amount.filter(|&m| m > 0).map(|_| script))
            .collect();
        udt_scripts.sort_by_key(|script| script.as_slice());
        for script in udt_scripts {
            assets.push(Some(script.clone()));
        }
        assets
    }

    pub fn receiver_expects_jit_for_asset(&self, asset: &Option<PackedScript>) -> bool {
        if self.lsp_pubkey.is_none() {
            return false;
        }
        if self.receiver_max_amount(asset).is_some() {
            return true;
        }
        match asset {
            Some(script) => {
                // Dual-role LSP+receiver nodes may configure LSP-only UDT policies
                // with `max_amount: None`; explicit `max_amount: Some(0)` disables
                // receiving for that asset.
                !self.service_enabled
                    && self
                        .udts
                        .get(script)
                        .is_some_and(|policy| policy.max_amount.is_none())
            }
            None => !self.service_enabled && self.max_amount.is_none() && !self.has_udt_config(),
        }
    }
}

fn parse_jit_pubkey(raw: &str) -> Result<Pubkey> {
    let hex_str = raw
        .strip_prefix("0x")
        .or_else(|| raw.strip_prefix("0X"))
        .unwrap_or(raw);
    let bytes = hex::decode(hex_str).map_err(|err| Error::InvalidParameter(err.to_string()))?;
    Pubkey::from_slice(&bytes).map_err(|err| Error::InvalidParameter(err.to_string()))
}

#[derive(Serialize, Deserialize, Clone, Debug, Eq, PartialEq, Hash)]
pub struct ScriptCellDep {
    #[serde(default)]
    pub cell_dep: Option<CellDep>,
    #[serde(default)]
    pub type_id: Option<Script>,
}

impl ScriptCellDep {
    pub fn with_cell_dep(cell_dep: CellDep) -> Self {
        Self {
            cell_dep: Some(cell_dep),
            type_id: None,
        }
    }

    pub fn with_type_id(type_id: Script) -> Self {
        Self {
            cell_dep: None,
            type_id: Some(type_id),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct FiberScript {
    pub name: Contract,
    pub script: Script,
    /// Type ID of the cell deps
    pub cell_deps: Vec<ScriptCellDep>,
}

impl FromStr for FiberScript {
    type Err = serde_json::Error;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        serde_json::from_str(s)
    }
}
