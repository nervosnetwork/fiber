mod config;
#[cfg(all(not(debug_assertions), feature = "debug-add-tlc"))]
compile_error!("debug-add-tlc must not be enabled in release builds");
// A native build needs a concrete store backend. Without one every `fiber_store::Store` import
// fails, and none of those errors names the missing feature.
#[cfg(all(
    not(target_arch = "wasm32"),
    not(feature = "rocksdb"),
    not(feature = "sqlite")
))]
compile_error!(
    "a native build needs a store backend: enable the `rocksdb` feature (the default in fiber-bin) or the `sqlite` feature"
);

#[cfg(feature = "metrics")]
pub mod metrics;
pub use config::Config;

#[cfg(any(test, feature = "bench"))]
pub mod tests;

use fiber_types::Hash256;
use rand::Rng;
#[cfg(any(test, feature = "bench"))]
pub use tests::*;

pub mod ckb;
pub mod fiber;
pub use fiber::{start_network, FiberConfig, NetworkServiceEvent};
#[cfg(not(target_arch = "wasm32"))]
pub mod cch;
#[cfg(not(target_arch = "wasm32"))]
pub use cch::{CchActor, CchConfig};

#[cfg(not(target_arch = "wasm32"))]
pub mod lsp_config;
pub(crate) mod rpc_scope;
#[cfg(not(target_arch = "wasm32"))]
pub use lsp_config::LspConfig;
#[cfg(all(not(target_arch = "wasm32"), feature = "lsp"))]
pub mod lsp;
#[cfg(all(target_arch = "wasm32", feature = "lsp"))]
pub(crate) mod lsp;

pub mod invoice;
pub mod rpc;
pub mod signing;
pub mod store;
#[cfg(feature = "watchtower")]
pub mod watchtower;

mod errors;
pub use errors::{Error, Result};

pub mod actors;

pub mod event_handler;
pub use event_handler::ExitMessage;

pub mod tasks;

pub mod utils;
pub use fiber_types;

use git_version::git_version;

const GIT_VERSION: &str = git_version!(fallback = "unknown");

pub fn get_git_version() -> &'static str {
    GIT_VERSION
}

pub fn get_git_commit_info() -> String {
    format!(
        "{} {}",
        option_env!("GIT_COMMIT_HASH").unwrap_or("unknown"),
        option_env!("GIT_COMMIT_DATE").unwrap_or("unknown")
    )
}

pub fn get_node_prefix() -> &'static str {
    static INSTANCE: once_cell::sync::OnceCell<String> = once_cell::sync::OnceCell::new();
    INSTANCE.get_or_init(|| std::env::var("LOG_PREFIX").unwrap_or_else(|_| "".to_string()))
}
pub fn now_timestamp_as_millis_u64() -> u64 {
    time::SystemTime::now()
        .duration_since(time::UNIX_EPOCH)
        .expect("Duration since unix epoch")
        .as_millis() as u64
}

/// Returns a strictly monotonic Unix timestamp in milliseconds relative to `prev`
/// within the gossip future-drift window (`MAX_BROADCAST_MESSAGE_TIMESTAMP_DRIFT_MILLIS`).
///
/// - If `prev` is ahead of `now` such that `prev + 1 <= now + MAX_BROADCAST_MESSAGE_TIMESTAMP_DRIFT_MILLIS`
///   (e.g. a small NTP step-back after peers already accepted `prev`), advances to `prev + 1`
///   so newly signed messages supersede `prev` instead of being discarded as stale.
/// - If `prev + 1` would exceed `now + MAX_BROADCAST_MESSAGE_TIMESTAMP_DRIFT_MILLIS` (e.g. the
///   host recovered from a large forward clock skew where peers already rejected `prev`),
///   falls back to `now` rather than emitting un-gossipable future timestamps.
pub(crate) fn next_monotonic_timestamp_ms(prev: Option<u64>) -> u64 {
    next_monotonic_timestamp_ms_at(now_timestamp_as_millis_u64(), prev)
}

pub(crate) fn next_monotonic_timestamp_ms_at(now: u64, prev: Option<u64>) -> u64 {
    let max_ts = now.saturating_add(fiber::gossip::MAX_BROADCAST_MESSAGE_TIMESTAMP_DRIFT_MILLIS);
    match prev {
        Some(prev) if prev > 0 => match prev.checked_add(1) {
            Some(next) => {
                let candidate = now.max(next);
                if candidate <= max_ts {
                    candidate
                } else {
                    now
                }
            }
            None => now,
        },
        _ => now,
    }
}

/// Returns a strictly monotonic parity-aligned `ChannelUpdate` timestamp in milliseconds.
///
/// `UPDATE_OF_NODE1` forces even timestamps (`& !1`) and `UPDATE_OF_NODE2` forces odd
/// timestamps (`| 1`). Computing parity *before* comparing against the inclusive drift
/// ceiling `now + MAX_BROADCAST_MESSAGE_TIMESTAMP_DRIFT_MILLIS` ensures:
/// - `UPDATE_OF_NODE1` never masks `prev + 1` back onto an even `prev`, and
/// - `UPDATE_OF_NODE2` never overshoots `now + MAX_BROADCAST_MESSAGE_TIMESTAMP_DRIFT_MILLIS`
///   into `MessageTooNew`.
pub(crate) fn next_monotonic_channel_update_timestamp_ms(prev: Option<u64>, is_node1: bool) -> u64 {
    next_monotonic_channel_update_timestamp_ms_at(now_timestamp_as_millis_u64(), prev, is_node1)
}

pub(crate) fn next_monotonic_channel_update_timestamp_ms_at(
    now: u64,
    prev: Option<u64>,
    is_node1: bool,
) -> u64 {
    let max_ts = now.saturating_add(fiber::gossip::MAX_BROADCAST_MESSAGE_TIMESTAMP_DRIFT_MILLIS);
    let now_with_parity = if is_node1 { now & !1u64 } else { now | 1u64 };
    match prev {
        Some(prev) if prev > 0 => {
            let next_with_parity = if is_node1 {
                prev.checked_add(2).map(|t| t & !1u64)
            } else {
                prev.checked_add(1).map(|t| t | 1u64)
            };
            match next_with_parity {
                Some(next) => {
                    let candidate = now_with_parity.max(next);
                    if candidate <= max_ts {
                        candidate
                    } else {
                        now_with_parity
                    }
                }
                None => now_with_parity,
            }
        }
        _ => now_with_parity,
    }
}

#[cfg(test)]
thread_local! {
    static MOCKED_TIME: std::cell::RefCell<Option<u64>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub fn mock_timestamp_as_millis_u64() -> u64 {
    MOCKED_TIME.with(|time| {
        let t = time.borrow();
        match *t {
            Some(mocked_time) => mocked_time,
            None => now_timestamp_as_millis_u64(),
        }
    })
}

#[cfg(test)]
pub fn set_mocked_time(time: u64) {
    MOCKED_TIME.with(|t| {
        *t.borrow_mut() = Some(time);
    });
}

#[cfg(test)]
pub fn clear_mocked_time() {
    MOCKED_TIME.with(|t| {
        *t.borrow_mut() = None;
    });
}

pub fn gen_rand_sha256_hash() -> Hash256 {
    let mut rng = rand::rng();
    let mut result = [0u8; 32];
    rng.fill(&mut result[..]);
    result.into()
}

pub mod macros {
    #[macro_export]
    macro_rules! unwrap_or_return {
        ($expr:expr, $msg:expr) => {
            match $expr {
                Ok(val) => val,
                Err(err) => {
                    error!("{}: {:?}", $msg, err);
                    return;
                }
            }
        };
        ($expr:expr) => {
            match $expr {
                Ok(val) => val,
                Err(err) => {
                    error!("{:?}", err);
                    return;
                }
            }
        };
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn block_in_place<F, R>(f: F) -> R
where
    F: FnOnce() -> R,
{
    tokio::task::block_in_place(f)
}
#[cfg(target_arch = "wasm32")]
pub fn block_in_place<F, R>(f: F) -> R
where
    F: FnOnce() -> R,
{
    f()
}

#[cfg(not(target_arch = "wasm32"))]
use std::time;
#[cfg(target_arch = "wasm32")]
use web_time as time;

#[cfg(all(test, target_arch = "wasm32"))]
wasm_bindgen_test::wasm_bindgen_test_configure!(run_in_browser);
