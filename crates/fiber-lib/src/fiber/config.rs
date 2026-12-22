use crate::fiber::gossip_policy::GossipPolicyConfig;
use crate::fiber::peer_message_policy::PeerMessagePolicyConfig;
#[cfg(target_arch = "wasm32")]
use crate::fiber::KeyPair;
#[cfg(not(target_arch = "wasm32"))]
use crate::fiber::{onion_service::OnionConfig, proxy::ProxyConfig};
use crate::{ckb::contracts::Contract, invoice::Currency, Error, Result};
use ckb_jsonrpc_types::{CellDep, Script};
use ckb_types::packed::Script as PackedScript;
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
use std::{collections::HashSet, fs, path::PathBuf, str::FromStr};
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

    /// Hex pubkey of the liquidity node this receiver registers with for JIT channels.
    #[arg(
        name = "FIBER_JIT_LSP_PUBKEY",
        long = "fiber-jit-lsp-pubkey",
        env,
        help = "Hex pubkey of the liquidity node this receiver registers with for JIT channels"
    )]
    pub jit_lsp_pubkey: Option<String>,

    /// Enable serving just-in-time channels to registered receivers.
    #[arg(
        name = "FIBER_JIT_SERVICE_ENABLED",
        long = "fiber-jit-service-enabled",
        env,
        help = "Enable serving just-in-time channels to registered receivers [default: false]"
    )]
    pub jit_service_enabled: Option<bool>,

    /// CKB fee, in shannons, charged for opening a JIT CKB channel.
    ///
    /// UDT JIT channels always charge 0 and do not use this value. The fee is
    /// never added to a UDT payment amount.
    #[arg(
        name = "FIBER_JIT_OPEN_FEE",
        long = "fiber-jit-open-fee",
        env,
        help = "CKB fee, in shannons, charged for opening a JIT CKB channel. Required when jit_max_funding is set; unset refuses funded CKB opens. Explicit 0 charges nothing. UDT JIT channels always charge 0 and do not use this value"
    )]
    pub jit_open_fee: Option<u128>,

    /// Smallest CKB payment, in shannons, this node will open a JIT channel for.
    ///
    /// Not applied to UDT payments.
    #[arg(
        name = "FIBER_JIT_MIN_AMOUNT",
        long = "fiber-jit-min-amount",
        env,
        help = "Smallest CKB payment, in shannons, this node will open a JIT channel for. Not applied to UDT payments [default: 0]"
    )]
    pub jit_min_amount: Option<u128>,

    /// Largest CKB funding amount this node will put into a JIT channel, in shannons. 0 funds nothing.
    #[arg(
        name = "FIBER_JIT_MAX_FUNDING",
        long = "fiber-jit-max-funding",
        env,
        help = "Largest CKB funding amount this node will put into a JIT channel, in shannons. 0 funds nothing [default: 0]"
    )]
    pub jit_max_funding: Option<u128>,

    /// Extra CKB, in shannons, locked beyond a JIT CKB payment. 0 leaves no spare inbound.
    ///
    /// This cushion is not applied to UDT channels and is never treated as a token amount.
    #[arg(
        name = "FIBER_JIT_INBOUND_CUSHION",
        long = "fiber-jit-inbound-cushion",
        env,
        help = "Extra CKB, in shannons, locked beyond a JIT CKB payment so the receiver can accept another CKB payment on the same channel. 0 leaves no spare inbound. The total is capped by jit_max_funding. Not applied to UDT channels [default: 0]"
    )]
    pub jit_inbound_cushion: Option<u128>,

    /// UDT type script this node registers or funds, as a JSON script.
    ///
    /// Unset registers or funds CKB. A receiver registers this one script for the
    /// session. A liquidity node only funds a UDT whose script matches.
    #[arg(
        name = "FIBER_JIT_UDT_TYPE_SCRIPT",
        long = "fiber-jit-udt-type-script",
        env,
        help = "UDT type script for JIT channels, as JSON (code_hash, hash_type, args). Unset means CKB. A receiver registers this script. A liquidity node only funds this script"
    )]
    pub jit_udt_type_script: Option<String>,

    /// Smallest UDT payment, in that token's units, this node will open a JIT UDT channel for.
    ///
    /// Not applied to CKB payments, and not a shannon amount.
    #[arg(
        name = "FIBER_JIT_UDT_MIN_AMOUNT",
        long = "fiber-jit-udt-min-amount",
        env,
        help = "Smallest UDT payment, in that UDT's own units, this node will open a JIT UDT channel for. Not applied to CKB payments [default: 0]"
    )]
    pub jit_udt_min_amount: Option<u128>,

    /// Largest UDT amount, in that token's units, this node will put into a JIT UDT channel.
    ///
    /// This is not a shannon amount and is not added to the CKB cell capacity.
    #[arg(
        name = "FIBER_JIT_UDT_MAX_FUNDING",
        long = "fiber-jit-udt-max-funding",
        env,
        help = "Largest UDT amount this node will put into a JIT UDT channel, in that UDT's own units, not shannons. 0 funds nothing [default: 0]"
    )]
    pub jit_udt_max_funding: Option<u128>,

    /// Most CKB, in shannons, this node will lock as its reserved capacity on a JIT UDT cell.
    ///
    /// The open uses the same reserved capacity as any UDT channel. The open is
    /// refused when that reserve is larger than this value.
    #[arg(
        name = "FIBER_JIT_UDT_CKB_CAPACITY",
        long = "fiber-jit-udt-ckb-capacity",
        env,
        help = "Maximum CKB, in shannons, this node will lock as its reserved capacity on a JIT UDT funding cell. The open uses the protocol reserved capacity and refuses when that reserve is larger than this value. 0 funds no UDT cell [default: 0]"
    )]
    pub jit_udt_ckb_capacity: Option<u64>,

    /// Largest inbound amount this receiver will accept on a JIT channel.
    ///
    /// Shannons above the cell reserve for a CKB registration. The UDT's own
    /// units when [`Self::jit_udt_type_script`] is set. Unset refuses JIT opens.
    #[arg(
        name = "FIBER_JIT_MAX_AMOUNT",
        long = "fiber-jit-max-amount",
        env,
        help = "Largest inbound amount this receiver will accept on a JIT channel. Shannons above the cell reserve for CKB, or the UDT's own units when fiber-jit-udt-type-script is set. Unset refuses JIT opens"
    )]
    pub jit_max_amount: Option<u128>,

    /// Largest open fee this receiver will quote on a JIT invoice. Unset accepts only 0.
    #[arg(
        name = "FIBER_JIT_MAX_OPEN_FEE",
        long = "fiber-jit-max-open-fee",
        env,
        help = "Largest JIT open fee this receiver will quote. Unset accepts only 0"
    )]
    pub jit_max_open_fee: Option<u128>,

    /// Maximum number of JIT channels this node will open at the same time.
    #[arg(
        name = "FIBER_JIT_MAX_INFLIGHT_OPENS",
        long = "fiber-jit-max-inflight-opens",
        env,
        help = "Maximum number of JIT channels this node will open at the same time (> 0 when jit_service_enabled is true) [default: 8]"
    )]
    pub jit_max_inflight_opens: Option<usize>,

    /// Whether this JIT liquidity node sponsors a 0-CKB receiver's reserved channel capacity on open.
    #[arg(
        name = "FIBER_JIT_SPONSOR_RECEIVER_RESERVE",
        long = "fiber-jit-sponsor-receiver-reserve",
        env,
        help = "Sponsor a 0-CKB receiver's reserved channel capacity when opening a JIT channel [default: false]"
    )]
    pub jit_sponsor_receiver_reserve: Option<bool>,

    /// Optional allowlist of receiver hex pubkeys eligible for sponsored channel reserve.
    #[arg(
        name = "FIBER_JIT_SPONSOR_ALLOWED_PEERS",
        long = "fiber-jit-sponsor-allowed-peers",
        env,
        value_parser = parse_comma_separated_strings,
        help = "Comma-separated receiver hex pubkeys allowed to receive sponsored channel reserves (required non-empty on mainnet and testnet when jit_sponsor_receiver_reserve is true)"
    )]
    pub jit_sponsor_allowed_peers: Option<Vec<String>>,

    /// Maximum cumulative CKB shannons committed to sponsored receiver reserves.
    #[arg(
        name = "FIBER_JIT_SPONSOR_MAX_TOTAL_CKB",
        long = "fiber-jit-sponsor-max-total-ckb",
        env,
        help = "Maximum cumulative shannons across all sponsored receiver reserves (required > 0 on mainnet and testnet when jit_sponsor_receiver_reserve is true)"
    )]
    pub jit_sponsor_max_total_ckb: Option<u64>,

    /// Funding negotiation timeout for JIT channel opens, in seconds.
    #[arg(
        name = "FIBER_JIT_FUNDING_TIMEOUT_SECONDS",
        long = "fiber-jit-funding-timeout-seconds",
        env,
        help = "Funding negotiation timeout for JIT channel opens, in seconds [default: 180]"
    )]
    pub jit_funding_timeout_seconds: Option<u64>,

    /// Base cooldown after a failed or aborted JIT channel open for the same peer, in seconds.
    #[arg(
        name = "FIBER_JIT_OPEN_FAILURE_COOLDOWN_SECONDS",
        long = "fiber-jit-open-failure-cooldown-seconds",
        env,
        help = "Base cooldown in seconds before reopening a JIT channel to a peer after open failure (0 disables) [default: 30]"
    )]
    pub jit_open_failure_cooldown_seconds: Option<u64>,

    /// Enable permissionless preimage-first JIT opens where the receiver's first CKB payment funds its own refundable reserve.
    #[arg(
        name = "FIBER_JIT_SELF_FUNDED_RESERVE",
        long = "fiber-jit-self-funded-reserve",
        env,
        help = "Carve a 0-CKB receiver's refundable channel reserve out of its first incoming CKB payment after preimage reveal (no allowlist required) [default: false]"
    )]
    pub jit_self_funded_reserve: Option<bool>,

    /// Timeout in seconds to wait for a pre-broadcast JIT receiver to fulfill with the payment preimage.
    #[arg(
        name = "FIBER_JIT_PREIMAGE_TIMEOUT_SECONDS",
        long = "fiber-jit-preimage-timeout-seconds",
        env,
        help = "Seconds to wait for a preimage reveal on a pre-broadcast JIT channel before aborting without broadcast [default: 15]"
    )]
    pub jit_preimage_timeout_seconds: Option<u64>,

    /// Maximum concurrent in-flight JIT opens allowed per peer IP address.
    #[arg(
        name = "FIBER_JIT_MAX_INFLIGHT_OPENS_PER_IP",
        long = "fiber-jit-max-inflight-opens-per-ip",
        env,
        help = "Maximum concurrent in-flight JIT opens allowed from one IP address [default: 2]"
    )]
    pub jit_max_inflight_opens_per_ip: Option<usize>,

    /// The expiry delta to forward a tlc, in milliseconds. [default: 86400000 (1 day)]
    #[arg(
        name = "FIBER_TLC_EXPIRY_DELTA",
        long = "fiber-tlc-expiry-delta",
        env,
        help = "The expiry delta to forward a tlc, in milliseconds. [default: 86400000 (1 day)]"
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
        config.jit_lsp_pubkey = None;
        config.jit_service_enabled = None;
        config.jit_open_fee = None;
        config.jit_min_amount = None;
        config.jit_max_funding = None;
        config.jit_inbound_cushion = None;
        config.jit_udt_type_script = None;
        config.jit_udt_min_amount = None;
        config.jit_udt_max_funding = None;
        config.jit_udt_ckb_capacity = None;
        config.jit_max_amount = None;
        config.jit_max_open_fee = None;
        config.jit_max_inflight_opens = None;
        config.jit_sponsor_receiver_reserve = None;
        config.jit_sponsor_allowed_peers = None;
        config.jit_sponsor_max_total_ckb = None;
        config.jit_funding_timeout_seconds = None;
        config.jit_open_failure_cooldown_seconds = None;
        config.jit_self_funded_reserve = None;
        config.jit_preimage_timeout_seconds = None;
        config.jit_max_inflight_opens_per_ip = None;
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
        if let Some(raw) = &self.jit_lsp_pubkey {
            parse_jit_pubkey(raw).map_err(|err| format!("invalid fiber-jit-lsp-pubkey: {err}"))?;
        }
        if let Some(raw) = &self.jit_udt_type_script {
            parse_jit_udt_script(raw)
                .map_err(|err| format!("invalid fiber-jit-udt-type-script: {err}"))?;
        }
        if let Some(peers) = &self.jit_sponsor_allowed_peers {
            for raw in peers {
                parse_jit_pubkey(raw)
                    .map_err(|err| format!("invalid fiber-jit-sponsor-allowed-peers: {err}"))?;
            }
        }
        if self.jit_sponsor_receiver_reserve()
            && matches!(self.currency(), Currency::Fibb | Currency::Fibt)
        {
            let has_allowlist = self
                .jit_sponsor_allowed_peers
                .as_ref()
                .is_some_and(|peers| !peers.is_empty());
            if !has_allowlist {
                return Err(format!(
                    "jit_sponsor_receiver_reserve on {} requires a non-empty jit_sponsor_allowed_peers allowlist",
                    self.chain
                ));
            }
            if self.jit_sponsor_max_total_ckb.is_none_or(|cap| cap == 0) {
                return Err(format!(
                    "jit_sponsor_receiver_reserve on {} requires jit_sponsor_max_total_ckb > 0",
                    self.chain
                ));
            }
        }
        if self
            .jit_max_open_fee
            .is_some_and(|fee| fee > u128::from(u64::MAX))
        {
            return Err("jit_max_open_fee must fit in u64".to_string());
        }
        if self
            .jit_open_fee
            .is_some_and(|fee| fee > u128::from(u64::MAX))
        {
            return Err("jit_open_fee must fit in u64".to_string());
        }
        if self.jit_udt_type_script.is_none()
            && self
                .jit_max_amount
                .is_some_and(|max| max > u128::from(u64::MAX))
        {
            return Err("jit_max_amount for CKB must fit in u64".to_string());
        }
        if self.jit_service_enabled() {
            if self.jit_max_inflight_opens() == 0 {
                return Err("jit_max_inflight_opens must be > 0".to_string());
            }
            if self.jit_max_inflight_opens_per_ip() == 0 {
                return Err("jit_max_inflight_opens_per_ip must be > 0".to_string());
            }
            if self.jit_funding_timeout_seconds() == 0 {
                return Err("jit_funding_timeout_seconds must be > 0".to_string());
            }
            if self.jit_max_funding() > u128::from(u64::MAX) {
                return Err("jit_max_funding must fit in u64".to_string());
            }
            if self.jit_min_amount() > u128::from(u64::MAX) {
                return Err("jit_min_amount must fit in u64".to_string());
            }
            if self.jit_inbound_cushion() > u128::from(u64::MAX) {
                return Err("jit_inbound_cushion must fit in u64".to_string());
            }
        }
        if self.jit_self_funded_reserve() {
            if !self.jit_service_enabled() {
                return Err(
                    "jit_self_funded_reserve requires jit_service_enabled = true".to_string(),
                );
            }
            if self.jit_sponsor_receiver_reserve() {
                return Err(
                    "jit_self_funded_reserve conflicts with jit_sponsor_receiver_reserve"
                        .to_string(),
                );
            }
            if self.jit_open_fee.is_none() {
                return Err("jit_self_funded_reserve requires explicit jit_open_fee".to_string());
            }
            let min_reserve = u128::from(DEFAULT_AUTO_ACCEPT_CHANNEL_CKB_FUNDING_AMOUNT);
            let open_fee = self.jit_open_fee.unwrap_or(0);
            if open_fee.saturating_add(min_reserve) > u128::from(u64::MAX) {
                return Err(
                    "jit_self_funded_reserve requires jit_open_fee + channel reserve to fit in u64"
                        .to_string(),
                );
            }
            let min_required = min_reserve
                .saturating_add(open_fee)
                .saturating_add(self.tlc_min_value().max(1));
            if self.jit_min_amount() < min_required {
                return Err(format!(
                    "jit_self_funded_reserve requires jit_min_amount ({}) >= channel reserve + jit_open_fee + tlc_min_value ({})",
                    self.jit_min_amount(),
                    min_required
                ));
            }
            let min_max_funding = min_reserve
                .saturating_add(self.jit_min_amount())
                .saturating_sub(open_fee);
            if self.jit_max_funding() <= min_reserve * 2 {
                return Err(format!(
                    "jit_self_funded_reserve requires jit_max_funding ({}) > 2x channel reserve ({})",
                    self.jit_max_funding(),
                    min_reserve * 2
                ));
            }
            if self.jit_max_funding() < min_max_funding {
                return Err(format!(
                    "jit_self_funded_reserve requires jit_max_funding ({}) >= channel reserve + jit_min_amount - jit_open_fee ({})",
                    self.jit_max_funding(),
                    min_max_funding
                ));
            }
            if self.jit_preimage_timeout_seconds() == 0 {
                return Err("jit_preimage_timeout_seconds must be > 0".to_string());
            }
        }
        Ok(())
    }

    pub fn jit_lsp_pubkey(&self) -> Option<Pubkey> {
        let raw = self.jit_lsp_pubkey.as_deref()?;
        parse_jit_pubkey(raw).ok()
    }

    pub fn jit_service_enabled(&self) -> bool {
        self.jit_service_enabled.unwrap_or(false)
    }

    /// Configured CKB JIT open fee, in shannons. `None` means the operator did not set one.
    /// Unset refuses a funded CKB open. Explicit 0 charges nothing.
    /// UDT JIT channels do not use this fee.
    pub fn jit_open_fee(&self) -> Option<u128> {
        self.jit_open_fee
    }

    /// Smallest CKB payment, in shannons, that opens a JIT channel. Not applied to UDT.
    pub fn jit_min_amount(&self) -> u128 {
        self.jit_min_amount.unwrap_or(0)
    }

    /// Largest CKB funding amount, in shannons, including the cell reserve.
    pub fn jit_max_funding(&self) -> u128 {
        self.jit_max_funding.unwrap_or(0)
    }

    /// Extra CKB, in shannons, locked beyond a JIT CKB payment. Not applied to UDT.
    pub fn jit_inbound_cushion(&self) -> u128 {
        self.jit_inbound_cushion.unwrap_or(0)
    }

    /// UDT type script this node registers or funds. `None` means CKB.
    ///
    /// A script that does not parse returns `None`. [`Self::validate`] reports that as a config error.
    pub fn jit_udt_type_script(&self) -> Option<PackedScript> {
        let raw = self.jit_udt_type_script.as_deref()?;
        parse_jit_udt_script(raw).ok()
    }

    /// Smallest JIT UDT payment, in that UDT's own units. Not applied to CKB.
    pub fn jit_udt_min_amount(&self) -> u128 {
        self.jit_udt_min_amount.unwrap_or(0)
    }

    /// Largest JIT UDT funding amount, in that UDT's own units. Not shannons.
    pub fn jit_udt_max_funding(&self) -> u128 {
        self.jit_udt_max_funding.unwrap_or(0)
    }

    /// Most CKB, in shannons, this node will lock as reserved capacity on a JIT UDT cell.
    pub fn jit_udt_ckb_capacity(&self) -> u64 {
        self.jit_udt_ckb_capacity.unwrap_or(0)
    }

    pub fn jit_max_inflight_opens(&self) -> usize {
        self.jit_max_inflight_opens
            .unwrap_or(DEFAULT_JIT_MAX_INFLIGHT_OPENS)
    }

    pub fn jit_sponsor_receiver_reserve(&self) -> bool {
        self.jit_sponsor_receiver_reserve.unwrap_or(false)
    }

    pub fn jit_sponsor_allowed_peers(&self) -> Option<HashSet<Pubkey>> {
        self.jit_sponsor_allowed_peers.as_ref().map(|peers| {
            peers
                .iter()
                .filter_map(|raw| parse_jit_pubkey(raw).ok())
                .collect()
        })
    }

    pub fn jit_sponsor_max_total_ckb(&self) -> Option<u64> {
        self.jit_sponsor_max_total_ckb
    }

    pub fn jit_funding_timeout_seconds(&self) -> u64 {
        self.jit_funding_timeout_seconds
            .unwrap_or(DEFAULT_JIT_FUNDING_TIMEOUT_SECONDS)
    }

    pub fn jit_open_failure_cooldown_seconds(&self) -> u64 {
        self.jit_open_failure_cooldown_seconds
            .unwrap_or(DEFAULT_JIT_OPEN_FAILURE_COOLDOWN_SECONDS)
    }

    pub fn jit_self_funded_reserve(&self) -> bool {
        self.jit_self_funded_reserve.unwrap_or(false)
    }

    pub fn jit_preimage_timeout_seconds(&self) -> u64 {
        self.jit_preimage_timeout_seconds
            .unwrap_or(DEFAULT_JIT_PREIMAGE_TIMEOUT_SECONDS)
    }

    pub fn jit_max_inflight_opens_per_ip(&self) -> usize {
        self.jit_max_inflight_opens_per_ip
            .unwrap_or(DEFAULT_JIT_MAX_INFLIGHT_OPENS_PER_IP)
    }

    /// Receiver cap advertised in `JitChannelRegister`. `None` refuses JIT opens.
    ///
    /// Shannons above the cell reserve for CKB. The UDT's own units when
    /// [`Self::jit_udt_type_script`] is set.
    pub fn jit_max_amount(&self) -> Option<u128> {
        self.jit_max_amount
    }

    /// Largest open fee this receiver will accept from its liquidity node.
    /// `None` accepts only 0.
    pub fn jit_max_open_fee(&self) -> Option<u128> {
        self.jit_max_open_fee
    }

    pub fn jit_channel_advertised(&self) -> bool {
        self.jit_lsp_pubkey().is_some() || self.jit_service_enabled()
    }

    pub fn jit_channel_config(&self) -> JitChannelConfig {
        JitChannelConfig {
            lsp_pubkey: self.jit_lsp_pubkey(),
            service_enabled: self.jit_service_enabled(),
            open_fee: self.jit_open_fee,
            min_amount: self.jit_min_amount(),
            max_funding: self.jit_max_funding(),
            inbound_cushion: self.jit_inbound_cushion(),
            udt_type_script: self.jit_udt_type_script(),
            udt_min_amount: self.jit_udt_min_amount(),
            udt_max_funding: self.jit_udt_max_funding(),
            udt_ckb_capacity: self.jit_udt_ckb_capacity(),
            max_amount: self.jit_max_amount(),
            max_open_fee: self.jit_max_open_fee(),
            max_inflight_opens: self.jit_max_inflight_opens(),
            sponsor_receiver_reserve: self.jit_sponsor_receiver_reserve(),
            sponsor_allowed_peers: self.jit_sponsor_allowed_peers(),
            sponsor_max_total_ckb: self.jit_sponsor_max_total_ckb(),
            funding_timeout_seconds: self.jit_funding_timeout_seconds(),
            open_failure_cooldown_seconds: self.jit_open_failure_cooldown_seconds(),
            self_funded_reserve: self.jit_self_funded_reserve(),
            preimage_timeout_seconds: self.jit_preimage_timeout_seconds(),
            max_inflight_opens_per_ip: self.jit_max_inflight_opens_per_ip(),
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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JitChannelConfig {
    pub lsp_pubkey: Option<Pubkey>,
    pub service_enabled: bool,
    pub open_fee: Option<u128>,
    pub min_amount: u128,
    pub max_funding: u128,
    pub inbound_cushion: u128,
    /// Empty means this node registers or funds CKB. Set means that one UDT.
    pub udt_type_script: Option<PackedScript>,
    /// Smallest JIT UDT payment, in that UDT's own units.
    pub udt_min_amount: u128,
    /// Largest JIT UDT funding amount, in that UDT's own units.
    pub udt_max_funding: u128,
    /// Most CKB, in shannons, locked as this node's reserved capacity on a JIT UDT cell.
    pub udt_ckb_capacity: u64,
    pub max_amount: Option<u128>,
    pub max_open_fee: Option<u128>,
    pub max_inflight_opens: usize,
    pub sponsor_receiver_reserve: bool,
    pub sponsor_allowed_peers: Option<HashSet<Pubkey>>,
    pub sponsor_max_total_ckb: Option<u64>,
    pub funding_timeout_seconds: u64,
    pub open_failure_cooldown_seconds: u64,
    pub self_funded_reserve: bool,
    pub preimage_timeout_seconds: u64,
    pub max_inflight_opens_per_ip: usize,
}

impl JitChannelConfig {
    /// Unset is 0. Callers that fund an open check [`Self::open_fee_required`] first.
    pub fn open_fee_amount(&self) -> u128 {
        self.open_fee.unwrap_or(0)
    }

    pub fn open_fee_required(&self) -> bool {
        self.service_enabled && self.max_funding > 0 && self.open_fee.is_none()
    }
}

fn parse_comma_separated_strings(
    raw: &str,
) -> std::result::Result<Vec<String>, std::convert::Infallible> {
    Ok(raw
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_string)
        .collect())
}

fn parse_jit_udt_script(raw: &str) -> Result<PackedScript> {
    let script: Script = serde_json::from_str(raw)
        .map_err(|err| Error::InvalidParameter(format!("script JSON: {err}")))?;
    Ok(script.into())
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
