use serde::{Deserialize, Serialize};

use crate::{Hash256, Pubkey};

/// JIT open and queue links that must survive a process restart.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedJit {
    pub opens: Vec<PersistedJitOpen>,
    pub queued: Vec<PersistedJitQueue>,
    pub reserved: Vec<PersistedJitReservation>,
    pub sponsored_opens: Vec<PersistedJitSponsoredOpen>,
    pub sponsored_total_ckb: u64,
    #[serde(default)]
    pub carve_outs: Vec<PersistedJitCarveOut>,
}

/// Idempotent carve-out amounts recorded per JIT channel open so retries never double-deduct.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedJitCarveOut {
    pub channel_id: Hash256,
    pub payment_hash: Hash256,
    pub original_amount: u128,
    pub open_fee_carve_out: u128,
    pub reserve_carve_out: u64,
}

/// One in-flight sponsored JIT channel open and its reserved CKB cap.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedJitSponsoredOpen {
    pub peer: Pubkey,
    pub channel_id: Hash256,
    pub reserve_ckb: u64,
}

/// One JIT channel open and the payment it was sized for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedJitOpen {
    pub peer: Pubkey,
    pub channel_id: Hash256,
    pub payment_hash: Hash256,
}

/// Payments waiting for an earlier open to the same receiver to finish.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedJitQueue {
    pub peer: Pubkey,
    pub payments: Vec<Hash256>,
}

/// A ready channel whose outbound balance belongs to one payment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedJitReservation {
    pub peer: Pubkey,
    pub channel_id: Hash256,
    pub payment_hash: Hash256,
}

/// LSP-side crash-recovery record for a pre-broadcast JIT reserve-carve-out open.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedPreBroadcastJit {
    pub channel_id: Hash256,
    pub peer: Pubkey,
    pub payment_hash: Hash256,
    pub reserve_ckb: u64,
    pub broadcast_authorized: bool,
    #[serde(default)]
    pub broadcast_started: bool,
    #[serde(default)]
    pub open_fee_carve_out: u128,
}

/// Receiver-side crash-recovery record for a JIT reserve-carve-out channel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedJitReserveCredit {
    pub channel_id: Hash256,
    pub reserve_credit_remaining: u64,
    pub awaiting_funding_confirmation: bool,
    #[serde(default)]
    pub reserved_tlc: Option<(u64, Hash256)>,
    #[serde(default)]
    pub applied_credit: Option<(u64, Hash256, u64)>,
}
