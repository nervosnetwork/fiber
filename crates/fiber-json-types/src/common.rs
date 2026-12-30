//! Shared JSON-RPC types used across multiple RPC modules.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Sort order for paginated listing RPCs.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SortOrder {
    /// Newest records first (descending creation time, then descending payment hash).
    #[default]
    Desc,
    /// Oldest records first (ascending creation time, then ascending payment hash).
    Asc,
}
