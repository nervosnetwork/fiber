//! Channel-related types: state flags, TLC status, channel state enum.

use crate::crate_time::SystemTime;
use crate::gen::fiber as molecule_fiber;
use crate::invoice::HashAlgorithm;
use crate::onion::{PaymentOnionPacket, TlcErrPacket, TlcErrPacketError};
use crate::protocol::{ChannelAnnouncement, ChannelUpdate, EcdsaSignature};
use crate::serde_utils::PartialSignatureAsBytes;
use crate::serde_utils::PubNonceAsBytes;
use crate::EntityHex;
use crate::Hash256;
use crate::Privkey;
use crate::Pubkey;
use crate::RevocationData;
use crate::SettlementData;
use bitflags::bitflags;
use ckb_types::packed::Script;
use ckb_types::packed::Transaction;
use ckb_types::prelude::{Pack, Unpack};
use ckb_types::H256;
use molecule::prelude::{Builder, Entity};
use musig2::secp::{Point, Scalar};
use musig2::BinaryEncoding;
use musig2::PartialSignature;
use musig2::PubNonce;
use serde::{Deserialize, Serialize};
use serde_with::serde_as;
use std::collections::{HashMap, VecDeque};
use std::fmt::{Debug, Formatter};

bitflags! {
    #[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(transparent)]
    pub struct ChannelFlags: u8 {
        const PUBLIC = 1;
        const ONE_WAY = 1 << 1;
        const EXTERNAL_FUNDING = 1 << 2;
    }

    #[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
    #[serde(transparent)]
    pub struct ChannelUpdateChannelFlags: u32 {
        const DISABLED = 1;
    }

    #[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
    #[serde(transparent)]
    pub struct ChannelUpdateMessageFlags: u32 {
        const UPDATE_OF_NODE1 = 0;
        const UPDATE_OF_NODE2 = 1;
    }

    #[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(transparent)]
    pub struct NegotiatingFundingFlags: u32 {
        const OUR_INIT_SENT = 1;
        const THEIR_INIT_SENT = 1 << 1;
        const INIT_SENT = NegotiatingFundingFlags::OUR_INIT_SENT.bits() | NegotiatingFundingFlags::THEIR_INIT_SENT.bits();
        const AWAITING_EXTERNAL_FUNDING = 1 << 2;
    }

    #[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(transparent)]
    pub struct CollaboratingFundingTxFlags: u32 {
        const AWAITING_REMOTE_TX_COLLABORATION_MSG = 1;
        const PREPARING_LOCAL_TX_COLLABORATION_MSG = 1 << 1;
        const OUR_TX_COMPLETE_SENT = 1 << 2;
        const THEIR_TX_COMPLETE_SENT = 1 << 3;
        const COLLABORATION_COMPLETED = CollaboratingFundingTxFlags::OUR_TX_COMPLETE_SENT.bits() | CollaboratingFundingTxFlags::THEIR_TX_COMPLETE_SENT.bits();
    }

    #[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(transparent)]
    pub struct SigningCommitmentFlags: u32 {
        const OUR_COMMITMENT_SIGNED_SENT = 1;
        const THEIR_COMMITMENT_SIGNED_SENT = 1 << 1;
        const COMMITMENT_SIGNED_SENT = SigningCommitmentFlags::OUR_COMMITMENT_SIGNED_SENT.bits() | SigningCommitmentFlags::THEIR_COMMITMENT_SIGNED_SENT.bits();
    }

    #[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(transparent)]
    pub struct AwaitingTxSignaturesFlags: u32 {
        const OUR_TX_SIGNATURES_SENT = 1;
        const THEIR_TX_SIGNATURES_SENT = 1 << 1;
        const TX_SIGNATURES_SENT = AwaitingTxSignaturesFlags::OUR_TX_SIGNATURES_SENT.bits() | AwaitingTxSignaturesFlags::THEIR_TX_SIGNATURES_SENT.bits();
    }

    #[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(transparent)]
    pub struct AwaitingChannelReadyFlags: u32 {
        const OUR_CHANNEL_READY = 1;
        const THEIR_CHANNEL_READY = 1 << 1;
        const CHANNEL_READY = AwaitingChannelReadyFlags::OUR_CHANNEL_READY.bits() | AwaitingChannelReadyFlags::THEIR_CHANNEL_READY.bits();
    }

    #[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(transparent)]
    pub struct ShuttingDownFlags: u32 {
        const OUR_SHUTDOWN_SENT = 1;
        const THEIR_SHUTDOWN_SENT = 1 << 1;
        const AWAITING_PENDING_TLCS = ShuttingDownFlags::OUR_SHUTDOWN_SENT.bits() | ShuttingDownFlags::THEIR_SHUTDOWN_SENT.bits();
        const DROPPING_PENDING = 1 << 2;
        const WAITING_COMMITMENT_CONFIRMATION = 1 << 3;
    }

    #[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(transparent)]
    pub struct CloseFlags: u32 {
        const COOPERATIVE = 1;
        const UNCOOPERATIVE_LOCAL = 1 << 1;
        const ABANDONED = 1 << 2;
        const FUNDING_ABORTED = 1 << 3;
        const UNCOOPERATIVE_REMOTE = 1 << 4;
        const WAITING_ONCHAIN_SETTLEMENT = 1 << 5;
        /// The on-chain settlement spend has been confirmed.
        const ONCHAIN_SETTLEMENT_CONFIRMED = 1 << 6;
    }

    #[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
    #[serde(transparent)]
    pub struct AppliedFlags: u8 {
        const ADD = 1;
        const REMOVE = 1 << 1;
    }
}

/// The id of a tlc, it can be either offered or received.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize, PartialOrd, Ord, Hash)]
pub enum TLCId {
    /// Offered tlc id
    Offered(u64),
    /// Received tlc id
    Received(u64),
}

impl From<TLCId> for u64 {
    fn from(id: TLCId) -> u64 {
        match id {
            TLCId::Offered(id) => id,
            TLCId::Received(id) => id,
        }
    }
}

impl TLCId {
    pub fn is_offered(&self) -> bool {
        matches!(self, TLCId::Offered(_))
    }

    pub fn is_received(&self) -> bool {
        !self.is_offered()
    }

    pub fn flip(&self) -> Self {
        match self {
            TLCId::Offered(id) => TLCId::Received(*id),
            TLCId::Received(id) => TLCId::Offered(*id),
        }
    }

    pub fn flip_mut(&mut self) {
        *self = self.flip();
    }
}

/// The status of an outbound tlc
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
pub enum OutboundTlcStatus {
    // Offered tlc created and sent to remote party
    LocalAnnounced,
    // Received ACK from remote party for this offered tlc
    Committed,
    // Remote party removed this tlc
    RemoteRemoved,
    // We received another RemoveTlc message from peer when we are waiting for the ack of the last one.
    // So we need another ACK to confirm the removal.
    RemoveWaitPrevAck,
    // We have sent commitment signed to peer and waiting ACK for confirming this RemoveTlc
    RemoveWaitAck,
    // We have received the ACK for the RemoveTlc, it's safe to remove this tlc
    RemoveAckConfirmed,
}

/// The status of an inbound tlc
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
pub enum InboundTlcStatus {
    // Received tlc from remote party, but not committed yet
    RemoteAnnounced,
    // We received another AddTlc peer message when we are waiting for the ack of the last one.
    // So we need another ACK to confirm the addition.
    AnnounceWaitPrevAck,
    // We have sent commitment signed to peer and waiting ACK for confirming this AddTlc
    AnnounceWaitAck,
    // We have received ACK from peer and Committed this tlc
    Committed,
    // We have removed this tlc, but haven't received ACK from peer
    LocalRemoved,
    // We have received the ACK for the RemoveTlc, it's safe to remove this tlc
    RemoveAckConfirmed,
}

/// The status of a tlc
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
pub enum TlcStatus {
    /// Outbound tlc
    Outbound(OutboundTlcStatus),
    /// Inbound tlc
    Inbound(InboundTlcStatus),
}

impl TlcStatus {
    pub fn as_outbound_status(&self) -> OutboundTlcStatus {
        match self {
            TlcStatus::Outbound(status) => status.clone(),
            _ => {
                unreachable!("unexpected status")
            }
        }
    }

    pub fn as_inbound_status(&self) -> InboundTlcStatus {
        match self {
            TlcStatus::Inbound(status) => status.clone(),
            _ => {
                unreachable!("unexpected status ")
            }
        }
    }
}

/// The state of a channel.
///
/// Note: fiber-lib uses default serde (bincode-compatible), while fiber-json-types
/// uses `#[serde(tag = "state_name", content = "state_flags")]` for JSON.
/// This definition uses the default (bincode-compatible) representation.
/// The JSON-specific tagged version is defined in fiber-json-types.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChannelState {
    /// We are negotiating the parameters required for the channel prior to funding it.
    /// For channels opened with external funding, this state is also used together with
    /// `NegotiatingFundingFlags::AWAITING_EXTERNAL_FUNDING` to indicate that we are waiting
    /// for the user to sign and submit the funding transaction externally.
    NegotiatingFunding(NegotiatingFundingFlags),
    /// We're collaborating with the other party on the funding transaction.
    CollaboratingFundingTx(CollaboratingFundingTxFlags),
    /// We have collaborated over the funding and are now waiting for CommitmentSigned messages.
    SigningCommitment(SigningCommitmentFlags),
    /// We've received and sent `commitment_signed` and are now waiting for both
    /// party to collaborate on creating a valid funding transaction.
    AwaitingTxSignatures(AwaitingTxSignaturesFlags),
    /// We've received/sent `funding_created` and `funding_signed` and are thus now waiting on the
    /// funding transaction to confirm.
    AwaitingChannelReady(AwaitingChannelReadyFlags),
    /// Both we and our counterparty consider the funding transaction confirmed and the channel is
    /// now operational.
    ChannelReady,
    /// We've successfully negotiated a `closing_signed` dance.
    ShuttingDown(ShuttingDownFlags),
    /// This channel is closed.
    Closed(CloseFlags),
    /// The channel state is potentially outdated (e.g., after a database restore).
    /// We must perform a passive audit with the peer before resuming operations.
    Stale,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChannelConnectivityState {
    Online,
    Offline,
    Syncing,
}

#[serde_as]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExternalFundingPersistState {
    #[serde_as(as = "EntityHex")]
    pub funding_lock_script: Script,
    #[serde_as(as = "Vec<EntityHex>")]
    pub funding_lock_script_cell_deps: Vec<ckb_types::packed::CellDep>,
    #[serde_as(as = "EntityHex")]
    pub unsigned_funding_tx: Transaction,
    pub started_at_ms: u64,
    pub signed_submitted: bool,
    pub peer_commitment_signed_received: bool,
}

impl ChannelState {
    pub fn is_awaiting_external_funding(&self) -> bool {
        matches!(
            self,
            ChannelState::NegotiatingFunding(flags)
                if flags.contains(NegotiatingFundingFlags::AWAITING_EXTERNAL_FUNDING)
        )
    }

    pub fn is_closed(&self) -> bool {
        matches!(
            self,
            ChannelState::Closed(_)
                | ChannelState::ShuttingDown(ShuttingDownFlags::WAITING_COMMITMENT_CONFIRMATION)
        )
    }

    /// Whether the channel moved past opening, so [`ChannelImmutableData`] is final.
    pub fn is_established(&self) -> bool {
        matches!(
            self,
            ChannelState::ChannelReady
                | ChannelState::ShuttingDown(_)
                | ChannelState::Closed(_)
                | ChannelState::Stale
        )
    }

    pub fn can_abort_funding(&self) -> bool {
        match self {
            ChannelState::NegotiatingFunding(_)
            | ChannelState::CollaboratingFundingTx(_)
            | ChannelState::SigningCommitment(_) => true,
            ChannelState::AwaitingTxSignatures(flags)
                if !flags.contains(AwaitingTxSignaturesFlags::OUR_TX_SIGNATURES_SENT) =>
            {
                true
            }
            _ => false,
        }
    }
}

impl ShuttingDownFlags {
    pub fn is_ok_for_commitment_operation(&self) -> bool {
        !self.contains(ShuttingDownFlags::DROPPING_PENDING)
            && !self.contains(ShuttingDownFlags::WAITING_COMMITMENT_CONFIRMATION)
    }
}

/// The initial commitment number for a channel.
pub const INITIAL_COMMITMENT_NUMBER: u64 = 0;

/// Tracks the local and remote commitment numbers.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitmentNumbers {
    pub local: u64,
    pub remote: u64,
}

impl Default for CommitmentNumbers {
    fn default() -> Self {
        Self::new()
    }
}

impl CommitmentNumbers {
    pub fn new() -> Self {
        Self {
            local: INITIAL_COMMITMENT_NUMBER,
            remote: INITIAL_COMMITMENT_NUMBER,
        }
    }

    pub fn get_local(&self) -> u64 {
        self.local
    }

    pub fn get_remote(&self) -> u64 {
        self.remote
    }

    pub fn increment_local(&mut self) {
        self.local += 1;
    }

    pub fn increment_remote(&mut self) {
        self.remote += 1;
    }
}

/// Channel constraints for TLC value and number limits accepted by a participant.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Default)]
pub struct ChannelConstraints {
    /// The maximum total value of pending TLCs this participant will accept.
    pub max_tlc_value_in_flight: u128,
    /// The maximum number of pending TLCs this participant will accept.
    pub max_tlc_number_in_flight: u64,
}

impl ChannelConstraints {
    pub fn new(max_tlc_value_in_flight: u128, max_tlc_number_in_flight: u64) -> Self {
        Self {
            max_tlc_value_in_flight,
            max_tlc_number_in_flight,
        }
    }
}

/// TLC-related information for a channel.
/// We can update this information through the channel update message.
#[derive(Default, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ChannelTlcInfo {
    /// The timestamp when the following information is updated.
    pub timestamp: u64,

    /// Whether this channel is enabled for TLC forwarding or not.
    pub enabled: bool,

    /// The fee rate for TLC transfers. We only have these values set when
    /// this is a public channel. Both sides may set this value differently.
    /// This is a fee that is paid by the sender of the TLC.
    /// The detailed calculation for the fee of forwarding TLCs is
    /// `fee = round_above(tlc_fee_proportional_millionths * tlc_value / 1,000,000)`.
    pub tlc_fee_proportional_millionths: u128,

    /// The expiry delta timestamp, in milliseconds, for the TLC.
    pub tlc_expiry_delta: u64,

    /// The minimal TLC value we can receive in relay TLC.
    pub tlc_minimum_value: u128,
}

impl ChannelTlcInfo {
    /// Create a new `ChannelTlcInfo` with the given parameters.
    pub fn new(
        tlc_minimum_value: u128,
        tlc_expiry_delta: u64,
        tlc_fee_proportional_millionths: u128,
        timestamp: u64,
    ) -> Self {
        Self {
            tlc_minimum_value,
            tlc_expiry_delta,
            tlc_fee_proportional_millionths,
            enabled: true,
            timestamp,
        }
    }
}

/// One counterparty's public keys which do not change over the life of a channel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelBasePublicKeys {
    /// The public key which is used to sign all commitment transactions, as it appears in the
    /// on-chain channel lock-in 2-of-2 multisig output.
    pub funding_pubkey: Pubkey,
    /// The base point which is used (with derive_public_key) to derive a per-commitment public key
    /// which is used to encumber HTLC-in-flight outputs.
    pub tlc_base_key: Pubkey,
}

/// When we are forwarding a TLC, we need to know the previous TLC information.
/// This struct keeps the information of the previous TLC.
#[derive(Debug, Copy, Clone, Serialize, Deserialize, Eq, PartialEq, Hash)]
pub struct PrevTlcInfo {
    pub prev_channel_id: Hash256,
    /// The TLC is always a received TLC because we are forwarding it.
    pub prev_tlc_id: u64,
    pub forwarding_fee: u128,
    pub shared_secret: Option<[u8; 32]>,
}

impl PrevTlcInfo {
    pub fn new_with_shared_secret(
        prev_channel_id: Hash256,
        prev_tlc_id: u64,
        forwarding_fee: u128,
        shared_secret: [u8; 32],
    ) -> Self {
        Self {
            prev_channel_id,
            prev_tlc_id,
            forwarding_fee,
            shared_secret: Some(shared_secret),
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Eq, PartialEq)]
pub struct TlcInfo {
    pub status: TlcStatus,
    pub tlc_id: TLCId,
    pub amount: u128,
    pub payment_hash: Hash256,
    /// bolt04 total amount of the payment, must exist if payment secret is set
    pub total_amount: Option<u128>,
    /// bolt04 payment secret, only exists for last hop in multi-path payment
    pub payment_secret: Option<Hash256>,
    /// The attempt id associate with the tlc, only on outbound tlc
    /// only exists for first hop in multi-path payment
    pub attempt_id: Option<u64>,
    pub expiry: u64,
    pub hash_algorithm: HashAlgorithm,
    // the onion packet for multi-hop payment
    pub onion_packet: Option<PaymentOnionPacket>,
    /// Shared secret used in forwarding.
    ///
    /// Save it to backward errors. Use all zeros when no shared secrets are available.
    pub shared_secret: [u8; 32],
    /// Compatibility field retained for persisted channel state.
    ///
    /// This used to mark a trampoline-boundary TLC for channel-level error wrapping. Trampoline
    /// payment failures are now resolved at the network/payment layer instead, so this field should
    /// not be used for new error attribution logic. Removing it requires a storage migration.
    #[serde(default)]
    pub is_trampoline_hop: bool,
    pub created_at: CommitmentNumbers,
    pub removed_reason: Option<RemoveTlcReason>,

    /// Note: `forwarding_tlc` is used to track the tlc chain for a multi-tlc payment.
    ///
    /// For an outbound tlc, this field records the previous (upstream) tlc,
    /// so we can walk backward when removing tlcs.
    ///
    /// For an inbound tlc, this field records the next (downstream) tlc,
    /// so we can continue tracking the forwarding path.
    ///
    /// Example:
    ///
    ///   Node A ---------> Node B ------------> Node C ------------> Node D
    ///   tlc_1  ---------> tlc_1(in) ---------> tlc_2(in) ---------> tlc_3
    ///                     tlc_2(out)           tlc_3(out)
    ///                forwarding_tlc        forwarding_tlc
    ///
    ///   forwarding_tlc relations:
    ///
    ///   - Node B:
    ///     - inbound: tlc_1.forwarding_tlc = Some((channel_BC, tlc2_id))
    ///     - outbound: tlc_2.forwarding_tlc = Some((channel_AB, tlc1_id))
    ///
    ///   - Node C:
    ///     - inbound: tlc_2.forwarding_tlc = Some((channel_CD, tlc3_id))
    ///     - outbound: tlc_3.forwarding_tlc = Some((channel_BC, tlc2_id))
    ///
    pub forwarding_tlc: Option<(Hash256, u64)>,
    pub removed_confirmed_at: Option<u64>,
    pub applied_flags: AppliedFlags,
    /// Local payment execution ownership, never sent over the wire.
    pub upstream_tlc_key: Option<crate::payment::UpstreamTlcKey>,
}

use std::fmt;
use std::time::Duration;

impl fmt::Debug for TlcInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlcInfo")
            .field("status", &self.status)
            .field("tlc_id", &self.tlc_id)
            .field("amount", &self.amount)
            .field("payment_hash", &self.payment_hash)
            .field("expiry", &self.expiry)
            .field("created_at", &self.created_at)
            .field("removed_reason", &self.removed_reason)
            .field("applied_flags", &self.applied_flags)
            .finish()
    }
}

impl TlcInfo {
    /// Hosted payment execution owning this TLC.
    pub fn session_key(&self) -> crate::payment::PaymentSessionKey {
        crate::payment::PaymentSessionKey {
            payment_hash: self.payment_hash,
            upstream_tlc_key: self.upstream_tlc_key,
        }
    }
    pub fn log(&self) -> String {
        format!(
            "id: {:?} status: {:?} amount: {:?} removed: {:?} hash: {:?} ",
            &self.tlc_id, self.status, self.amount, self.removed_reason, self.payment_hash,
        )
    }

    pub fn id(&self) -> u64 {
        self.tlc_id.into()
    }

    pub fn is_offered(&self) -> bool {
        self.tlc_id.is_offered()
    }

    pub fn is_received(&self) -> bool {
        !self.is_offered()
    }

    pub fn get_commitment_numbers(&self) -> CommitmentNumbers {
        self.created_at
    }

    pub fn flip_mut(&mut self) {
        self.tlc_id.flip_mut();
    }

    pub fn outbound_status(&self) -> OutboundTlcStatus {
        self.status.as_outbound_status()
    }

    pub fn inbound_status(&self) -> InboundTlcStatus {
        self.status.as_inbound_status()
    }

    pub fn is_fail_remove_confirmed(&self) -> bool {
        matches!(self.removed_reason, Some(RemoveTlcReason::RemoveTlcFail(_)))
            && matches!(
                self.status,
                TlcStatus::Outbound(OutboundTlcStatus::RemoveAckConfirmed)
                    | TlcStatus::Outbound(OutboundTlcStatus::RemoveWaitAck)
                    | TlcStatus::Inbound(InboundTlcStatus::RemoveAckConfirmed)
            )
    }

    /// Get the value for the field `htlc_type` in commitment lock witness.
    /// - Lowest 1 bit: 0 if the tlc is offered by the remote party, 1 otherwise.
    /// - High 7 bits:
    ///     - 0: ckb hash
    ///     - 1: sha256
    pub fn get_htlc_type(&self) -> u8 {
        let offered_flag = if self.is_offered() { 0u8 } else { 1u8 };
        ((self.hash_algorithm as u8) << 1) + offered_flag
    }
}

/// A collection of pending TLCs.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Default)]
pub struct PendingTlcs {
    pub tlcs: Vec<TlcInfo>,
    pub next_tlc_id: u64,
}

impl PendingTlcs {
    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut TlcInfo> {
        self.tlcs.iter_mut()
    }

    pub fn get_next_id(&self) -> u64 {
        self.next_tlc_id
    }

    pub fn increment_next_id(&mut self) {
        self.next_tlc_id += 1;
    }

    pub fn add_tlc(&mut self, tlc: TlcInfo) {
        self.tlcs.push(tlc);
    }
}

/// The state of all TLCs for a channel.
#[derive(Default, Clone, Debug, Serialize, Deserialize)]
pub struct TlcState {
    pub offered_tlcs: PendingTlcs,
    pub received_tlcs: PendingTlcs,
    pub waiting_ack: bool,
}

impl TlcState {
    pub fn info(&self) -> String {
        format!(
            "offer_tlcs: {:?} received_tlcs: {:?}",
            self.offered_tlcs.tlcs.len(),
            self.received_tlcs.tlcs.len(),
        )
    }

    #[cfg(debug_assertions)]
    pub fn debug(&self) {
        let format_tlc_list = |tlcs: &[TlcInfo]| -> String {
            if tlcs.is_empty() {
                "    <none>".to_string()
            } else {
                tlcs.iter()
                    .map(|tlc| format!("    {}", tlc.log()))
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        };

        let offered_str = format_tlc_list(&self.offered_tlcs.tlcs);
        let received_str = format_tlc_list(&self.received_tlcs.tlcs);

        if offered_str.contains("<none>") && received_str.contains("<none>") {
            tracing::info!("TlcState: <none>");
        } else {
            tracing::info!(
                "TlcState:\n  Offered:\n{}\n  Received:\n{}",
                offered_str,
                received_str
            );
        }
    }

    pub fn get_mut(&mut self, tlc_id: &TLCId) -> Option<&mut TlcInfo> {
        self.offered_tlcs
            .tlcs
            .iter_mut()
            .find(|tlc| tlc.tlc_id == *tlc_id)
            .or_else(|| {
                self.received_tlcs
                    .tlcs
                    .iter_mut()
                    .find(|tlc| tlc.tlc_id == *tlc_id)
            })
    }

    pub fn get(&self, tlc_id: &TLCId) -> Option<&TlcInfo> {
        if tlc_id.is_offered() {
            self.offered_tlcs
                .tlcs
                .iter()
                .find(|tlc| tlc.tlc_id == *tlc_id)
        } else {
            self.received_tlcs
                .tlcs
                .iter()
                .find(|tlc| tlc.tlc_id == *tlc_id)
        }
    }

    pub fn get_committed_received_tlcs(&self) -> impl Iterator<Item = &TlcInfo> + '_ {
        self.received_tlcs.tlcs.iter().filter(|tlc| {
            debug_assert!(tlc.is_received());
            matches!(tlc.inbound_status(), InboundTlcStatus::Committed)
        })
    }

    pub fn get_expired_offered_tlcs(
        &self,
        expect_expiry: u64,
    ) -> impl Iterator<Item = &TlcInfo> + '_ {
        self.offered_tlcs.tlcs.iter().filter(move |tlc| {
            tlc.outbound_status() != OutboundTlcStatus::LocalAnnounced
                && tlc.removed_confirmed_at.is_none()
                && tlc.expiry < expect_expiry
        })
    }

    pub fn get_next_offering(&self) -> u64 {
        self.offered_tlcs.get_next_id()
    }

    pub fn get_next_received(&self) -> u64 {
        self.received_tlcs.get_next_id()
    }

    pub fn increment_offering(&mut self) {
        self.offered_tlcs.increment_next_id();
    }

    pub fn increment_received(&mut self) {
        self.received_tlcs.increment_next_id();
    }

    pub fn set_waiting_ack(&mut self, waiting_ack: bool) {
        self.waiting_ack = waiting_ack;
    }

    pub fn all_tlcs(&self) -> impl Iterator<Item = &TlcInfo> + '_ {
        self.offered_tlcs
            .tlcs
            .iter()
            .chain(self.received_tlcs.tlcs.iter())
    }

    pub fn apply_remove_tlc(&mut self, tlc_id: TLCId) {
        if tlc_id.is_offered() {
            self.offered_tlcs.tlcs.retain(|tlc| tlc.tlc_id != tlc_id);
        } else {
            self.received_tlcs.tlcs.retain(|tlc| tlc.tlc_id != tlc_id);
        }
    }

    pub fn add_offered_tlc(&mut self, tlc: TlcInfo) {
        self.offered_tlcs.add_tlc(tlc);
    }

    pub fn add_received_tlc(&mut self, tlc: TlcInfo) {
        self.received_tlcs.add_tlc(tlc);
    }

    /// Mark a received TLC removed, including an on-chain resolution before the previous ack.
    pub fn set_received_tlc_removed(&mut self, tlc_id: u64, reason: RemoveTlcReason) -> Hash256 {
        let tlc = self.get_mut(&TLCId::Received(tlc_id)).expect("get tlc");
        assert!(matches!(
            tlc.inbound_status(),
            InboundTlcStatus::AnnounceWaitPrevAck
                | InboundTlcStatus::AnnounceWaitAck
                | InboundTlcStatus::Committed
        ));
        tlc.removed_reason = Some(reason);
        tlc.status = TlcStatus::Inbound(InboundTlcStatus::LocalRemoved);
        tlc.payment_hash
    }

    pub fn set_offered_tlc_removed(&mut self, tlc_id: u64, reason: RemoveTlcReason) -> Hash256 {
        let tlc = self.get_mut(&TLCId::Offered(tlc_id)).expect("get tlc");
        assert!(matches!(
            tlc.outbound_status(),
            OutboundTlcStatus::LocalAnnounced | OutboundTlcStatus::Committed
        ));
        tlc.removed_reason = Some(reason);
        tlc.status = TlcStatus::Outbound(OutboundTlcStatus::RemoteRemoved);
        tlc.payment_hash
    }

    pub fn commitment_signed_tlcs(&self, for_remote: bool) -> impl Iterator<Item = &TlcInfo> + '_ {
        self.offered_tlcs
            .tlcs
            .iter()
            .filter(move |tlc| match tlc.outbound_status() {
                OutboundTlcStatus::LocalAnnounced => for_remote,
                OutboundTlcStatus::Committed => true,
                OutboundTlcStatus::RemoteRemoved => for_remote,
                OutboundTlcStatus::RemoveWaitPrevAck => for_remote,
                OutboundTlcStatus::RemoveWaitAck => false,
                OutboundTlcStatus::RemoveAckConfirmed => false,
            })
            .chain(
                self.received_tlcs
                    .tlcs
                    .iter()
                    .filter(move |tlc| match tlc.inbound_status() {
                        InboundTlcStatus::RemoteAnnounced => !for_remote,
                        InboundTlcStatus::AnnounceWaitPrevAck => !for_remote,
                        InboundTlcStatus::AnnounceWaitAck => true,
                        InboundTlcStatus::Committed => true,
                        InboundTlcStatus::LocalRemoved => !for_remote,
                        InboundTlcStatus::RemoveAckConfirmed => false,
                    }),
            )
    }

    /// Content rule for V2 channels: Lightning's "two-part" rule.
    ///
    /// A commitment contains the updates its owner received, plus the updates its owner sent that
    /// the counterparty has already acknowledged. Fiber's status ladder defers an update by one
    /// round when a `CommitmentSigned` was already in flight (`*PrevAck`), which makes the answer
    /// depend on *local* round ordering and lets the two peers disagree. V2 treats those rungs
    /// like their `*WaitAck` counterparts, so both peers derive the same content from the same
    /// acknowledged history (see `docs/notes/channel-v2-commitment-rounds.md`).
    pub fn commitment_signed_tlcs_v2(
        &self,
        for_remote: bool,
    ) -> impl Iterator<Item = &TlcInfo> + '_ {
        self.offered_tlcs
            .tlcs
            .iter()
            .filter(move |tlc| match tlc.outbound_status() {
                // Updates we sent apply to the peer's commitment on delivery and to our own only
                // after the peer acknowledges them.
                OutboundTlcStatus::LocalAnnounced => for_remote,
                OutboundTlcStatus::Committed => true,
                OutboundTlcStatus::RemoteRemoved => for_remote,
                OutboundTlcStatus::RemoveWaitPrevAck | OutboundTlcStatus::RemoveWaitAck => false,
                OutboundTlcStatus::RemoveAckConfirmed => false,
            })
            .chain(
                self.received_tlcs
                    .tlcs
                    .iter()
                    .filter(move |tlc| match tlc.inbound_status() {
                        // Updates we received are in our own commitment immediately and in the
                        // peer's commitment once we acknowledge them.
                        InboundTlcStatus::RemoteAnnounced => !for_remote,
                        InboundTlcStatus::AnnounceWaitPrevAck
                        | InboundTlcStatus::AnnounceWaitAck => true,
                        InboundTlcStatus::Committed => true,
                        InboundTlcStatus::LocalRemoved => !for_remote,
                        InboundTlcStatus::RemoveAckConfirmed => false,
                    }),
            )
    }

    pub fn update_for_commitment_signed(&mut self) -> bool {
        for tlc in self.offered_tlcs.tlcs.iter_mut() {
            if tlc.outbound_status() == OutboundTlcStatus::RemoteRemoved {
                let status = if self.waiting_ack {
                    OutboundTlcStatus::RemoveWaitPrevAck
                } else {
                    OutboundTlcStatus::RemoveWaitAck
                };
                tlc.status = TlcStatus::Outbound(status);
            }
        }
        for tlc in self.received_tlcs.tlcs.iter_mut() {
            if tlc.inbound_status() == InboundTlcStatus::RemoteAnnounced {
                let status = if self.waiting_ack {
                    InboundTlcStatus::AnnounceWaitPrevAck
                } else {
                    InboundTlcStatus::AnnounceWaitAck
                };
                tlc.status = TlcStatus::Inbound(status)
            }
        }
        self.need_another_commitment_signed()
    }

    pub fn update_for_revoke_and_ack(&mut self, commitment_number: CommitmentNumbers) {
        for tlc in self.offered_tlcs.tlcs.iter_mut() {
            match tlc.outbound_status() {
                OutboundTlcStatus::LocalAnnounced => {
                    tlc.status = TlcStatus::Outbound(OutboundTlcStatus::Committed);
                }
                OutboundTlcStatus::RemoveWaitPrevAck => {
                    tlc.status = TlcStatus::Outbound(OutboundTlcStatus::RemoveWaitAck);
                }
                OutboundTlcStatus::RemoveWaitAck => {
                    tlc.status = TlcStatus::Outbound(OutboundTlcStatus::RemoveAckConfirmed);
                    tlc.removed_confirmed_at = Some(commitment_number.get_local());
                }
                _ => {}
            }
        }

        for tlc in self.received_tlcs.tlcs.iter_mut() {
            match tlc.inbound_status() {
                InboundTlcStatus::AnnounceWaitPrevAck => {
                    tlc.status = TlcStatus::Inbound(InboundTlcStatus::AnnounceWaitAck);
                }
                InboundTlcStatus::AnnounceWaitAck => {
                    tlc.status = TlcStatus::Inbound(InboundTlcStatus::Committed);
                }
                InboundTlcStatus::LocalRemoved => {
                    tlc.status = TlcStatus::Inbound(InboundTlcStatus::RemoveAckConfirmed);
                    tlc.removed_confirmed_at = Some(commitment_number.get_remote());
                }
                _ => {}
            }
        }
    }

    pub fn need_another_commitment_signed(&self) -> bool {
        self.offered_tlcs.tlcs.iter().any(|tlc| {
            let status = tlc.outbound_status();
            matches!(
                status,
                OutboundTlcStatus::LocalAnnounced
                    | OutboundTlcStatus::RemoteRemoved
                    | OutboundTlcStatus::RemoveWaitPrevAck
                    | OutboundTlcStatus::RemoveWaitAck
            )
        }) || self.received_tlcs.tlcs.iter().any(|tlc| {
            let status = tlc.inbound_status();
            matches!(
                status,
                InboundTlcStatus::RemoteAnnounced
                    | InboundTlcStatus::AnnounceWaitPrevAck
                    | InboundTlcStatus::AnnounceWaitAck
            )
        })
    }
}

/// Command to add a new TLC to a channel.
#[derive(Clone, Serialize, Deserialize, Eq, PartialEq, Hash)]
pub struct AddTlcCommand {
    pub amount: u128,
    pub payment_hash: Hash256,
    /// The attempt id associated with the TLC.
    pub attempt_id: Option<u64>,
    pub expiry: u64,
    pub hash_algorithm: HashAlgorithm,
    /// Onion packet for the next node.
    pub onion_packet: Option<PaymentOnionPacket>,
    /// Shared secret used in forwarding.
    /// Save it for outbound (offered) TLC to backward errors.
    /// Use all zeros when no shared secrets are available.
    pub shared_secret: [u8; 32],
    /// Compatibility field retained for serialized retryable TLC operations.
    ///
    /// This used to mark a trampoline-boundary TLC for channel-level error wrapping. Trampoline
    /// payment failures are now resolved at the network/payment layer instead, so this field should
    /// not be used for new error attribution logic. Removing it requires a storage migration.
    pub is_trampoline_hop: bool,
    pub previous_tlc: Option<PrevTlcInfo>,
    /// Local payment execution ownership, never sent over the wire.
    pub upstream_tlc_key: Option<crate::payment::UpstreamTlcKey>,
}

impl AddTlcCommand {
    /// Hosted payment execution owning this command.
    pub fn session_key(&self) -> crate::payment::PaymentSessionKey {
        crate::payment::PaymentSessionKey {
            payment_hash: self.payment_hash,
            upstream_tlc_key: self.upstream_tlc_key,
        }
    }
}

impl fmt::Debug for AddTlcCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AddTlcCommand")
            .field("amount", &self.amount)
            .field("payment_hash", &self.payment_hash)
            .field("attempt_id", &self.attempt_id)
            .field("expiry", &self.expiry)
            .field("hash_algorithm", &self.hash_algorithm)
            .field("is_trampoline_hop", &self.is_trampoline_hop)
            .field("previous_tlc", &self.previous_tlc)
            .finish()
    }
}

/// A retryable TLC operation that may need to be replayed after reconnection.
#[derive(Clone, Serialize, Deserialize, Eq, PartialEq, Debug, Hash)]
pub enum RetryableTlcOperation {
    RemoveTlc(TLCId, RemoveTlcReason),
    AddTlc(AddTlcCommand),
}

/// Message to add a TLC to the channel.
#[derive(Clone, Serialize, Deserialize, Eq, PartialEq, Hash)]
pub struct AddTlc {
    pub channel_id: Hash256,
    pub tlc_id: u64,
    pub amount: u128,
    pub payment_hash: Hash256,
    pub expiry: u64,
    pub hash_algorithm: HashAlgorithm,
    pub onion_packet: Option<PaymentOnionPacket>,
}

impl fmt::Debug for AddTlc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AddTlc")
            .field("channel_id", &self.channel_id)
            .field("tlc_id", &self.tlc_id)
            .field("amount", &self.amount)
            .field("payment_hash", &self.payment_hash)
            .field("expiry", &self.expiry)
            .field("hash_algorithm", &self.hash_algorithm)
            .finish()
    }
}

impl From<AddTlc> for molecule_fiber::AddTlc {
    fn from(add_tlc: AddTlc) -> Self {
        molecule_fiber::AddTlc::new_builder()
            .channel_id(add_tlc.channel_id.into())
            .tlc_id(add_tlc.tlc_id.pack())
            .amount(add_tlc.amount.pack())
            .payment_hash(add_tlc.payment_hash.into())
            .expiry(add_tlc.expiry.pack())
            .hash_algorithm(molecule::prelude::Byte::new(add_tlc.hash_algorithm as u8))
            .onion_packet(
                add_tlc
                    .onion_packet
                    .map(|p| p.into_bytes())
                    .unwrap_or_default()
                    .pack(),
            )
            .build()
    }
}

impl TryFrom<molecule_fiber::AddTlc> for AddTlc {
    type Error = anyhow::Error;

    fn try_from(add_tlc: molecule_fiber::AddTlc) -> Result<Self, Self::Error> {
        let onion_packet_bytes: Vec<u8> = add_tlc.onion_packet().unpack();
        let onion_packet =
            (!onion_packet_bytes.is_empty()).then(|| PaymentOnionPacket::new(onion_packet_bytes));
        Ok(AddTlc {
            onion_packet,
            channel_id: add_tlc.channel_id().into(),
            tlc_id: add_tlc.tlc_id().unpack(),
            amount: add_tlc.amount().unpack(),
            payment_hash: add_tlc.payment_hash().into(),
            expiry: add_tlc.expiry().unpack(),
            hash_algorithm: add_tlc
                .hash_algorithm()
                .try_into()
                .map_err(|e: crate::invoice::UnknownHashAlgorithmError| anyhow::anyhow!(e))?,
        })
    }
}

/// Message to remove a TLC from the channel.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Hash)]
pub struct RemoveTlc {
    pub channel_id: Hash256,
    pub tlc_id: u64,
    pub reason: RemoveTlcReason,
}

impl From<RemoveTlc> for molecule_fiber::RemoveTlc {
    fn from(remove_tlc: RemoveTlc) -> Self {
        molecule_fiber::RemoveTlc::new_builder()
            .channel_id(remove_tlc.channel_id.into())
            .tlc_id(remove_tlc.tlc_id.pack())
            .reason(
                molecule_fiber::RemoveTlcReason::new_builder()
                    .set(remove_tlc.reason)
                    .build(),
            )
            .build()
    }
}

impl TryFrom<molecule_fiber::RemoveTlc> for RemoveTlc {
    type Error = anyhow::Error;

    fn try_from(remove_tlc: molecule_fiber::RemoveTlc) -> Result<Self, Self::Error> {
        Ok(RemoveTlc {
            channel_id: remove_tlc.channel_id().into(),
            tlc_id: remove_tlc.tlc_id().unpack(),
            reason: remove_tlc.reason().into(),
        })
    }
}

/// TLC update message to resend during channel reestablishment.
#[derive(Clone, Serialize, Deserialize, Eq, PartialEq, Debug, Hash)]
pub enum TlcReplayUpdate {
    Add(AddTlc),
    Remove(RemoveTlc),
}

/// Information about a channel shutdown.
#[serde_as]
#[derive(Clone, Serialize, Deserialize, Eq, PartialEq, Debug)]
pub struct ShutdownInfo {
    #[serde_as(as = "EntityHex")]
    pub close_script: Script,
    pub fee_rate: u64,
    #[serde_as(as = "Option<PartialSignatureAsBytes>")]
    pub signature: Option<PartialSignature>,
}

// This struct holds the channel information that are only relevant when the channel
// is public. The information includes signatures to the channel announcement message,
// our config for the channel that will be published to the network (via ChannelUpdate).
// For ChannelUpdate config, only information on our side are saved here because we have no
// control to the config on the counterparty side. And they will publish
// the config to the network via another ChannelUpdate message.
#[serde_as]
#[derive(Default, Clone, Debug, Serialize, Deserialize)]
pub struct PublicChannelInfo {
    /// Channel announcement signatures, may be empty for private channel.
    #[serde_as(as = "Option<(_, PartialSignatureAsBytes)>")]
    pub local_channel_announcement_signature: Option<(EcdsaSignature, PartialSignature)>,
    #[serde_as(as = "Option<(_, PartialSignatureAsBytes)>")]
    pub remote_channel_announcement_signature: Option<(EcdsaSignature, PartialSignature)>,
    #[serde_as(as = "Option<PubNonceAsBytes>")]
    pub remote_channel_announcement_nonce: Option<PubNonce>,
    pub channel_announcement: Option<ChannelAnnouncement>,
    pub channel_update: Option<ChannelUpdate>,
}

impl PublicChannelInfo {
    pub fn new() -> Self {
        Default::default()
    }
}

/// A simple implementation of a channel signer that keeps the private keys in memory.
///
/// This implementation performs no policy checks and is insufficient by itself as
/// a secure external signer.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct InMemorySigner {
    /// Holder secret key in the 2-of-2 multisig script of a channel.
    pub funding_key: Privkey,
    /// Holder HTLC secret key used in commitment transaction HTLC outputs.
    pub tlc_base_key: Privkey,
    /// SecNonce used to generate valid signature in musig.
    pub musig2_base_nonce: Privkey,
    /// Seed to derive above keys (per commitment).
    pub commitment_seed: [u8; 32],
}

impl fmt::Debug for InMemorySigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InMemorySigner")
            .field("funding_key", &"[REDACTED]")
            .field("tlc_base_key", &"[REDACTED]")
            .field("musig2_base_nonce", &"[REDACTED]")
            .field("commitment_seed", &"[REDACTED]")
            .finish()
    }
}

/// Hash data with a salt using blake2b.
pub fn blake2b_hash_with_salt(data: &[u8], salt: &[u8]) -> [u8; 32] {
    let mut hasher = ckb_hash::new_blake2b();
    hasher.update(salt);
    hasher.update(data);
    let mut result = [0u8; 32];
    hasher.finalize(&mut result);
    result
}

/// Compute a tweak value from a commitment point using blake2b.
pub fn get_tweak_by_commitment_point(commitment_point: &Pubkey) -> [u8; 32] {
    let mut hasher = ckb_hash::new_blake2b();
    hasher.update(&commitment_point.serialize());
    let mut result = [0u8; 32];
    hasher.finalize(&mut result);
    result
}

/// Derive a private key by tweaking a secret with a commitment point.
pub fn derive_private_key(secret: &Privkey, commitment_point: &Pubkey) -> Privkey {
    secret.tweak(get_tweak_by_commitment_point(commitment_point))
}

/// Derive a public key by tweaking a base key with a commitment point.
#[deprecated(note = "use `try_derive_public_key` instead to avoid panicking on invalid keys")]
pub fn derive_public_key(base_key: &Pubkey, commitment_point: &Pubkey) -> Pubkey {
    base_key.tweak(get_tweak_by_commitment_point(commitment_point))
}

/// Fallibly derive a public key by tweaking a base key with a commitment point.
pub fn try_derive_public_key(
    base_key: &Pubkey,
    commitment_point: &Pubkey,
) -> Result<Pubkey, String> {
    base_key.try_tweak(get_tweak_by_commitment_point(commitment_point))
}

/// Derive the TLC public key from a base key and commitment point.
#[deprecated(note = "use `try_derive_tlc_pubkey` instead to avoid panicking on invalid keys")]
pub fn derive_tlc_pubkey(base_key: &Pubkey, commitment_point: &Pubkey) -> Pubkey {
    #[allow(deprecated)]
    derive_public_key(base_key, commitment_point)
}

/// Fallibly derive the TLC public key from a base key and commitment point.
pub fn try_derive_tlc_pubkey(
    base_key: &Pubkey,
    commitment_point: &Pubkey,
) -> Result<Pubkey, String> {
    try_derive_public_key(base_key, commitment_point)
}

/// Check if the TLC key derivation for a given base key and commitment point
/// would produce a valid (non-infinity) result.
///
/// This is used to validate peer-provided keys before accepting them,
/// preventing a malicious peer from crafting key pairs that would cause
/// `derive_tlc_pubkey` to panic with "valid public key" due to infinity.
pub fn is_tlc_key_derivation_safe(base_key: &Pubkey, commitment_point: &Pubkey) -> bool {
    let tweak = get_tweak_by_commitment_point(commitment_point);
    let Ok(scalar) = Scalar::from_slice(&tweak) else {
        return false;
    };
    let base_point = Point::from(base_key);
    let result = base_point + scalar.base_point_mul();
    result.not_inf().is_ok()
}

/// Derive the commitment secret for a given commitment number from a seed.
///
/// The commitment number should be in the range \[0, 2^48).
pub fn get_commitment_secret(commitment_seed: &[u8; 32], commitment_number: u64) -> [u8; 32] {
    let mut res: [u8; 32] = *commitment_seed;
    for i in 0..48 {
        let bitpos = 47 - i;
        if commitment_number & (1 << bitpos) == (1 << bitpos) {
            res[bitpos / 8] ^= 1 << (bitpos & 7);
            res = ckb_hash::blake2b_256(res);
        }
    }
    res
}

/// Derive the commitment point (public key) for a given commitment number from a seed.
pub fn get_commitment_point(commitment_seed: &[u8; 32], commitment_number: u64) -> Pubkey {
    Privkey::from(&get_commitment_secret(commitment_seed, commitment_number)).pubkey()
}

impl InMemorySigner {
    /// Generate an `InMemorySigner` from a seed.
    pub fn generate_from_seed(params: &[u8]) -> InMemorySigner {
        let seed = ckb_hash::blake2b_256(params);

        let commitment_seed = {
            let mut hasher = ckb_hash::new_blake2b();
            hasher.update(&seed);
            hasher.update(&b"commitment seed"[..]);
            let mut result = [0u8; 32];
            hasher.finalize(&mut result);
            result
        };

        let key_derive = |seed: &[u8], info: &[u8]| {
            let result = blake2b_hash_with_salt(seed, info);
            Privkey::from_slice(&result)
        };

        let funding_key = key_derive(&seed, b"funding key");
        let tlc_base_key = key_derive(funding_key.as_ref(), b"HTLC base key");
        let musig2_base_nonce = key_derive(tlc_base_key.as_ref(), b"musig nocne");

        InMemorySigner {
            funding_key,
            tlc_base_key,
            musig2_base_nonce,
            commitment_seed,
        }
    }

    /// Get the base public keys for this signer.
    pub fn get_base_public_keys(&self) -> ChannelBasePublicKeys {
        ChannelBasePublicKeys {
            funding_pubkey: self.funding_key.pubkey(),
            tlc_base_key: self.tlc_base_key.pubkey(),
        }
    }

    /// Returns the commitment point for the given commitment number.
    ///
    /// The commitment point is the public key derived from the commitment seed
    /// and the commitment number. It is used to derive the pubkeys used in
    /// TLC (htlc and revocation outputs).
    pub fn get_commitment_point(&self, commitment_number: u64) -> Pubkey {
        get_commitment_point(&self.commitment_seed, commitment_number)
    }

    /// Returns the commitment secret for the given commitment number.
    pub fn get_commitment_secret(&self, commitment_number: u64) -> [u8; 32] {
        get_commitment_secret(&self.commitment_seed, commitment_number)
    }

    /// Derive the TLC key for the given commitment number.
    pub fn derive_tlc_key(&self, new_commitment_number: u64) -> Privkey {
        let per_commitment_point = self.get_commitment_point(new_commitment_number);
        derive_private_key(&self.tlc_base_key, &per_commitment_point)
    }
}

/// The status of a channel opening operation initiated by the local node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChannelOpeningStatus {
    /// The `open_channel` RPC has been submitted and the `OpenChannel` message has been sent
    /// to the peer. We are waiting for the peer to respond with an `AcceptChannel` message.
    WaitingForPeer,
    /// The peer accepted the channel. We are now collaborating on the funding transaction.
    FundingTxBuilding,
    /// The funding transaction has been submitted to the chain and is awaiting confirmation.
    FundingTxBroadcasted,
    /// The funding transaction has been confirmed and the channel is fully open.
    ChannelReady,
    /// The channel opening failed. The `failure_detail` field contains the reason.
    Failed,
}

/// A record that tracks a channel-opening attempt — either outbound (initiated by us)
/// or inbound (initiated by a remote peer and pending local acceptance).
///
/// Outbound records are created when `open_channel` is called.
/// Inbound records are created when an `OpenChannel` message is received from a peer.
#[serde_as]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChannelOpenRecord {
    /// The channel ID. For outbound channels this is initially the temporary ID; it is
    /// updated to the final channel ID once the peer sends `AcceptChannel`. For inbound
    /// channels, the temp ID is replaced by the computed new ID when `accept_channel` is
    /// called.
    pub channel_id: Hash256,
    /// The remote peer public key.
    pub pubkey: Pubkey,
    /// Whether the local node is the accepting side (received the `OpenChannel` request).
    pub is_acceptor: bool,
    /// Current status of the opening process.
    pub status: ChannelOpeningStatus,
    /// The local node's funding amount for the channel.
    /// For outbound channels this is what the initiator contributes.
    /// For inbound channels this is set to the remote peer's funding amount.
    pub funding_amount: u128,
    /// Human-readable description of why the opening failed, set only when `status == Failed`.
    pub failure_detail: Option<String>,
    /// Timestamp (milliseconds since UNIX epoch) when the record was created.
    pub created_at: u64,
    /// Timestamp (milliseconds since UNIX epoch) of the last status update.
    pub last_updated_at: u64,
    /// Channel feature bitmap selected when the channel-open request was received or sent.
    #[serde(default)]
    pub channel_features: ChannelFeatures,
}

/// Domain separation for a V2 nonce allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NoncePurposeV2 {
    /// Funding-cell signature for an owner's commitment.
    Commitment,
    /// Commitment-cell revocation signature.
    Revocation,
    /// Dedicated cooperative funding-cell close signature.
    Closing,
    /// One-off public channel announcement.
    ChannelAnnouncement,
}

/// One fresh nonce and its immutable, exact signing context.
#[serde_as]
#[derive(Clone, Serialize, Deserialize)]
pub struct SigningNonceV2 {
    /// Random seed, retained for exact recovery only.
    pub seed: [u8; 32],
    /// Channel identity at allocation (the opening temporary ID may be used).
    pub channel_id: Hash256,
    /// Funding public key of the commitment owner, never a peer-relative label.
    pub owner: Pubkey,
    /// New commitment number; revocation signs its predecessor.
    pub number: u64,
    /// Independent signing purpose.
    pub purpose: NoncePurposeV2,
    /// Nonce that may be advertised to the peer.
    #[serde_as(as = "PubNonceAsBytes")]
    pub public_nonce: PubNonce,
    /// Exact ordered keys, aggregate nonce and message bytes, fixed before signing.
    pub context: Option<Vec<u8>>,
    /// Cached local partial signature, including local aggregation signatures.
    #[serde_as(as = "Option<PartialSignatureAsBytes>")]
    pub signature: Option<PartialSignature>,
}

impl fmt::Debug for SigningNonceV2 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SigningNonceV2")
            .field("seed", &"[REDACTED]")
            .field("channel_id", &self.channel_id)
            .field("owner", &self.owner)
            .field("number", &self.number)
            .field("purpose", &self.purpose)
            .field("public_nonce", &self.public_nonce)
            .finish_non_exhaustive()
    }
}

/// Packed cached V2 CS, distinct from the public wire domain type.
pub type PackedCommitmentSignedV2 = molecule_fiber::CommitmentSignedV2;

/// Packed cached V2 ACK, distinct from the public wire domain type.
pub type PackedRevokeAndAckV2 = molecule_fiber::RevokeAndAckV2;

/// Packed bootstrap Ready retained to reject late nonce reactivation.
pub type PackedChannelReadyV2 = molecule_fiber::ChannelReadyV2;

/// Packed exact cooperative shutdown advertisement.
pub type PackedShutdownV2 = molecule_fiber::ShutdownV2;

/// Packed exact cooperative closing signature response.
pub type PackedClosingSignedV2 = molecule_fiber::ClosingSignedV2;

/// Immutable revocation signing message and outputs fixed with its CS session.
#[serde_as]
#[derive(Clone, Serialize, Deserialize)]
pub struct RevocationContextV2 {
    /// Exact hash signed by both revocation participants.
    pub message: [u8; 32],
    /// Original revocation output.
    #[serde_as(as = "EntityHex")]
    pub output: ckb_types::packed::CellOutput,
    /// Original output data.
    #[serde_as(as = "EntityHex")]
    pub output_data: ckb_types::packed::Bytes,
}

/// An outgoing CS, including the original update sequence and nonce contexts.
#[serde_as]
#[derive(Clone, Serialize, Deserialize)]
pub struct OutgoingCommitmentV2 {
    /// Original ACK wait start; exact CS replay and restart must not extend it.
    pub peer_wait_started_at: u64,
    /// Exact transmitted CS.
    #[serde_as(as = "EntityHex")]
    pub request: PackedCommitmentSignedV2,
    /// Original unsigned commitment transaction.
    #[serde_as(as = "EntityHex")]
    pub transaction: Transaction,
    /// Settlement snapshot associated with the exact transaction.
    pub settlement: SettlementData,
    /// Original ordered updates for recovery replay.
    pub updates: Vec<TlcReplayUpdate>,
    /// JIT commitment funding signer nonce.
    pub funding: SigningNonceV2,
    /// Separate local revocation verifier nonce; absent during opening.
    pub revocation: Option<SigningNonceV2>,
    /// Original predecessor revocation context; never rebuilt during ACK recovery.
    pub revocation_context: Option<RevocationContextV2>,
}

/// Most recently accepted incoming CS and exact durable response.
#[serde_as]
#[derive(Clone, Serialize, Deserialize)]
pub struct IncomingCommitmentV2 {
    /// Exact accepted request for duplicate/conflict rejection.
    #[serde_as(as = "EntityHex")]
    pub request: PackedCommitmentSignedV2,
    /// Local funding signature and consumed verification nonce.
    pub funding: SigningNonceV2,
    /// Fresh local revocation signer nonce; absent during opening.
    pub revocation: Option<SigningNonceV2>,
    /// Original predecessor revocation context fixed before incoming aggregation.
    pub revocation_context: Option<RevocationContextV2>,
    /// Usable commitment persisted before revoking its predecessor.
    #[serde_as(as = "EntityHex")]
    pub transaction: Transaction,
    /// Settlement snapshot associated with the exact transaction.
    pub settlement: SettlementData,
    /// Exact RAA; initial commitment signing has no RAA.
    #[serde_as(as = "Option<EntityHex>")]
    pub response: Option<PackedRevokeAndAckV2>,
}

/// Maximum distinct settlements retained for one commitment number, including the current one.
pub const MAX_SETTLEMENT_VARIANTS: usize = 33;

/// Persisted V2 sessions with completely independent commitment-owner directions.
#[serde_as]
#[derive(Clone, Serialize, Deserialize)]
pub struct ChannelSessionV2 {
    /// Exactly one active own commitment verification nonce.
    pub own: SigningNonceV2,
    /// Previously advertised own verification nonces, newest first. A reconnect rotates `own`
    /// (`next_local_nonces`), but a commitment the peer signed before it saw the rotation still
    /// verifies against the older public nonce, so the latest retired entries are retained.
    #[serde(default)]
    pub own_retired: Vec<SigningNonceV2>,
    /// The remote owner's advertised verification nonce and number.
    #[serde_as(as = "Option<PubNonceAsBytes>")]
    pub remote_nonce: Option<PubNonce>,
    /// Number associated with the remote owner's advertised nonce.
    pub remote_number: u64,
    /// Immutable remote bootstrap advertisement, including late TxComplete duplicates.
    #[serde_as(as = "Option<PubNonceAsBytes>")]
    pub bootstrap_remote_nonce: Option<PubNonce>,
    /// Exact accepted bootstrap Ready; duplicates never reset the active remote nonce.
    #[serde_as(as = "Option<EntityHex>")]
    pub remote_ready: Option<PackedChannelReadyV2>,
    /// Outstanding outgoing CS; initial request retained through opening.
    pub outgoing: Option<OutgoingCommitmentV2>,
    /// Most recent incoming CS with usable transaction and response.
    pub incoming: Option<IncomingCommitmentV2>,
    /// Bound incoming request before local aggregation; its transaction is unsigned.
    pub pending_incoming: Option<IncomingCommitmentV2>,
    /// Exact ACK bound before local revocation aggregation.
    #[serde_as(as = "Option<EntityHex>")]
    pub pending_ack: Option<PackedRevokeAndAckV2>,
    /// Exact accepted ACK for idempotent duplicate rejection.
    #[serde_as(as = "Option<EntityHex>")]
    pub last_ack: Option<PackedRevokeAndAckV2>,
    /// Latest accepted revocation effect; retained after enqueue because observers
    /// have no durable receipt protocol. A newer revocation supersedes this snapshot.
    pub revocation_effect: Option<(RevocationData, SettlementData)>,
    /// Original opening settlement for idempotent watchtower registration replay.
    pub bootstrap_settlement: Option<SettlementData>,
    /// Removed offered TLC effects waiting for durable payer/upstream receipt.
    /// The execution count prevents a delayed replay from failing a newer retry.
    pub remove_effects: Vec<(TlcInfo, Option<u32>)>,
    /// Dedicated cooperative closing session, retained for exact replay.
    pub closing: Option<ClosingSessionV2>,
    /// Replaced settlements still needed to replay watchtower updates after recovery.
    pub superseded_settlements: Vec<(u64, SettlementData)>,
}

/// Immutable cooperative closing intent and exact cached wire responses.
#[serde_as]
#[derive(Clone, Serialize, Deserialize)]
pub struct ClosingSessionV2 {
    /// Original peer-response wait start, retained across duplicates and restarts.
    pub peer_wait_started_at: u64,
    /// Force close supersedes cooperative publication without deleting its history.
    pub superseded_by_force_close: bool,
    /// Fresh local closing nonce, independent of commitment and revocation.
    pub own: SigningNonceV2,
    /// Exact own shutdown advertisement, persisted before publication.
    #[serde_as(as = "EntityHex")]
    pub shutdown: PackedShutdownV2,
    /// Exact accepted remote advertisement (including its dedicated nonce).
    #[serde_as(as = "Option<EntityHex>")]
    pub remote_shutdown: Option<PackedShutdownV2>,
    /// Fixed original unsigned closing transaction.
    #[serde_as(as = "Option<EntityHex>")]
    pub transaction: Option<Transaction>,
    /// Exact own partial signature response, persisted before publication.
    #[serde_as(as = "Option<EntityHex>")]
    pub response: Option<PackedClosingSignedV2>,
    /// Exact accepted remote partial signature.
    #[serde_as(as = "Option<EntityHex>")]
    pub remote_response: Option<PackedClosingSignedV2>,
}

impl ChannelOpenRecord {
    /// Create a new outbound record in the `WaitingForPeer` state.
    pub fn new(channel_id: Hash256, pubkey: Pubkey, funding_amount: u128) -> Self {
        let now = crate::now_timestamp_as_millis_u64();
        Self {
            channel_id,
            pubkey,
            is_acceptor: false,
            status: ChannelOpeningStatus::WaitingForPeer,
            funding_amount,
            failure_detail: None,
            created_at: now,
            last_updated_at: now,
            channel_features: ChannelFeatures::default(),
        }
    }

    /// Create a new inbound record in the `WaitingForPeer` state.
    /// Used when a remote peer's `OpenChannel` request is queued for local acceptance.
    pub fn new_inbound(channel_id: Hash256, pubkey: Pubkey, remote_funding_amount: u128) -> Self {
        let mut record = Self::new(channel_id, pubkey, remote_funding_amount);
        record.is_acceptor = true;
        record
    }

    /// Transition to a new status.
    pub fn update_status(&mut self, status: ChannelOpeningStatus) {
        self.status = status;
        self.last_updated_at = crate::now_timestamp_as_millis_u64();
    }

    /// Transition to `Failed` and record the reason.
    pub fn fail(&mut self, reason: String) {
        self.status = ChannelOpeningStatus::Failed;
        self.failure_detail = Some(reason);
        self.last_updated_at = crate::now_timestamp_as_millis_u64();
    }
}

/// Store trait for persisting and querying outbound channel-opening records.
pub trait ChannelOpenRecordStore {
    /// Return all stored channel-opening records.
    fn get_channel_open_records(&self) -> Vec<ChannelOpenRecord>;
    /// Return the record for the given channel ID, if any.
    fn get_channel_open_record(&self, channel_id: &Hash256) -> Option<ChannelOpenRecord>;
    /// Persist (insert or overwrite) a channel-opening record.
    fn insert_channel_open_record(&self, record: ChannelOpenRecord);
    /// Delete the record for the given channel ID.
    fn delete_channel_open_record(&self, channel_id: &Hash256);
}

/// A TLC that is pending notification for settlement.
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct PendingNotifySettleTlc {
    pub payment_hash: Hash256,
    pub tlc_id: u64,
    /// The expire time if the TLC should be held.
    pub hold_expire_at: Option<u64>,
}

impl PendingNotifySettleTlc {
    /// Check if a PendingNotifySettleTlc should be held.
    pub fn pending_notify_should_hold(&self) -> bool {
        self.hold_expire_at.is_some()
    }

    /// Get the remaining hold expiry duration for a PendingNotifySettleTlc.
    pub fn pending_notify_hold_expiry_duration(
        &self,
        now_millis_since_unix_epoch: u64,
    ) -> Duration {
        Duration::from_millis(
            self.hold_expire_at
                .unwrap_or_default()
                .saturating_sub(now_millis_since_unix_epoch),
        )
    }
}

/// Validated feature byte for the supported commitment-lock format.
///
/// Only bit 0 is supported, appended to the 58-byte commitment-lock args.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct ChannelFeatures(u8);

impl ChannelFeatures {
    /// Channel V2 nonce sessions and full 32-byte TLC payment hashes on-chain.
    pub const V2: Self = Self(1);

    /// Accept only feature combinations supported by the current channel protocol.
    pub fn from_bits(bits: u8) -> Result<Self, String> {
        match bits {
            1 => Ok(Self(bits)),
            _ => Err(format!("unsupported channel features: 0x{bits:x}")),
        }
    }

    /// Decode only the V2 commitment-lock argument layout; V1 is unsupported.
    pub fn from_lock_args(args: &[u8]) -> Result<Self, String> {
        if args.len() != Self::LOCK_ARGS_LEN {
            return Err("invalid V2 commitment lock argument length".into());
        }
        Self::from_bits(args[57])
    }

    /// Return the byte stored with the channel and appended to upgraded args.
    pub fn bits(self) -> u8 {
        self.0
    }

    /// Length of the supported commitment-lock args.
    pub const LOCK_ARGS_LEN: usize = 58;

    /// Length of the complete TLC payment hash in settlement witnesses.
    pub const PAYMENT_HASH_LEN: usize = 32;
}

impl Default for ChannelFeatures {
    fn default() -> Self {
        Self::V2
    }
}

impl<'de> Deserialize<'de> for ChannelFeatures {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::from_bits(u8::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

/// The core serializable state of a channel actor.
///
/// This struct contains all the persistable fields of a channel.
/// Runtime-only fields (like actor references) are managed separately in fiber-lib.
#[serde_as]
#[derive(Clone, Serialize, Deserialize)]
pub struct ChannelActorData {
    pub state: ChannelState,
    /// The data below are only relevant if the channel is public.
    pub public_channel_info: Option<PublicChannelInfo>,

    pub local_tlc_info: ChannelTlcInfo,
    pub remote_tlc_info: Option<ChannelTlcInfo>,

    /// The local public key used to establish p2p network connection.
    pub local_pubkey: Pubkey,
    /// The remote public key used to establish p2p network connection.
    pub remote_pubkey: Pubkey,

    pub id: Hash256,
    #[serde_as(as = "Option<EntityHex>")]
    pub funding_tx: Option<Transaction>,

    pub funding_tx_confirmed_at: Option<(H256, u32, u64)>,

    #[serde_as(as = "Option<EntityHex>")]
    pub funding_udt_type_script: Option<Script>,

    /// Is this channel initially inbound?
    /// An inbound channel is one where the counterparty is the funder of the channel.
    pub is_acceptor: bool,

    /// Is this channel one-way?
    /// Combines with is_acceptor to determine if the channel able to send payment to the counterparty or not.
    pub is_one_way: bool,

    /// The amount of CKB/UDT that we own in the channel.
    /// This value will only change after we have resolved a tlc.
    pub to_local_amount: u128,
    /// The amount of CKB/UDT that the remote owns in the channel.
    /// This value will only change after we have resolved a tlc.
    pub to_remote_amount: u128,

    /// These two amounts used to keep the minimal ckb amount for the two parties.
    /// TLC operations will not affect these two amounts, only used to keep the commitment transactions
    /// to be valid, so that any party can close the channel at any time.
    pub local_reserved_ckb_amount: u64,
    pub remote_reserved_ckb_amount: u64,

    /// The commitment fee rate is used to calculate the fee for the commitment transactions.
    /// The side who want to submit the commitment transaction will pay fee.
    pub commitment_fee_rate: u64,

    /// The delay time for the commitment transaction, this value is set by the initiator of the channel.
    /// It must be a relative EpochNumberWithFraction in u64 format.
    pub commitment_delay_epoch: u64,

    /// The fee rate used for funding transaction, the initiator may set it as `funding_fee_rate` option,
    /// if it's not set, DEFAULT_FEE_RATE will be used as default value, two sides will use the same fee rate.
    pub funding_fee_rate: u64,

    /// Signer is used to sign the commitment transactions.
    pub signer: Option<InMemorySigner>,

    /// Durable external signing requests and public-only V2 nonce allocations.
    pub signing_context: crate::ChannelSigningContext,

    /// Cached channel public keys for easier of access.
    pub local_channel_public_keys: ChannelBasePublicKeys,

    /// Commitment numbers that are used to derive keys.
    /// This value is guaranteed to be 0 when channel is just created.
    pub commitment_numbers: CommitmentNumbers,

    pub local_constraints: ChannelConstraints,
    pub remote_constraints: ChannelConstraints,

    /// All the TLC related information.
    pub tlc_state: TlcState,

    /// The retryable tlc operations that are waiting to be processed.
    pub retryable_tlc_operations: VecDeque<RetryableTlcOperation>,
    pub waiting_forward_tlc_tasks: HashMap<TLCId, [u8; 32]>,

    /// The remote lock script for close channel, setup during the channel establishment.
    #[serde_as(as = "Option<EntityHex>")]
    pub remote_shutdown_script: Option<Script>,
    /// The local lock script for close channel.
    #[serde_as(as = "EntityHex")]
    pub local_shutdown_script: Script,

    /// All the commitment point that are sent from the counterparty.
    /// We need to save all these points to derive the keys for the commitment transactions.
    pub remote_commitment_points: Vec<(u64, Pubkey)>,
    pub remote_channel_public_keys: Option<ChannelBasePublicKeys>,

    /// The shutdown info for both local and remote, setup by the shutdown command or message.
    pub local_shutdown_info: Option<ShutdownInfo>,
    pub remote_shutdown_info: Option<ShutdownInfo>,

    /// Transaction hash of the shutdown transaction.
    /// The shutdown transaction can be COOPERATIVE or UNCOOPERATIVE.
    pub shutdown_transaction_hash: Option<H256>,

    /// A flag to indicate whether the channel is reestablishing,
    /// we won't process any messages until the channel is reestablished.
    pub reestablishing: bool,

    pub created_at: SystemTime,

    /// TLC updates awaiting the next local CommitmentSigned, in wire order.
    /// V2 publishes them only after the outgoing commitment is stored.
    #[serde(default)]
    pub pending_replay_updates: Vec<TlcReplayUpdate>,

    /// Tracks whether the last outbound sync message was RevokeAndAck.
    #[serde(default)]
    pub last_was_revoke: bool,

    /// Runtime connectivity state persisted for restart recovery.
    pub connectivity_state: ChannelConnectivityState,

    /// Persisted state for an in-progress external funding flow.
    #[serde(default)]
    pub external_funding: Option<ExternalFundingPersistState>,

    /// Channel features decided once at channel-open and never changed.
    #[serde(default)]
    pub channel_features: ChannelFeatures,
    /// Independent owner signing sessions.
    pub session: ChannelSessionV2,
}

/// Channel fields that no message can change after the channel is established.
///
/// Stored under its own key so that message-time persistence only serializes
/// [`ChannelMutableData`]. The store only rewrites this block while the channel
/// is still opening (`!ChannelState::is_established`), so every field here must
/// be final by `ChannelReady`. `remote_tlc_info` is excluded for that reason:
/// `UpdateTlcInfo` can arrive on a live channel.
#[serde_as]
#[derive(Clone, Serialize, Deserialize)]
pub struct ChannelImmutableData {
    pub id: Hash256,

    /// The local public key used to establish p2p network connection.
    pub local_pubkey: Pubkey,
    /// The remote public key used to establish p2p network connection.
    pub remote_pubkey: Pubkey,

    #[serde_as(as = "Option<EntityHex>")]
    pub funding_tx: Option<Transaction>,

    #[serde_as(as = "Option<EntityHex>")]
    pub funding_udt_type_script: Option<Script>,

    /// Is this channel initially inbound?
    /// An inbound channel is one where the counterparty is the funder of the channel.
    pub is_acceptor: bool,

    /// Is this channel one-way?
    /// Combines with is_acceptor to determine if the channel able to send payment to the counterparty or not.
    pub is_one_way: bool,

    /// These two amounts used to keep the minimal ckb amount for the two parties.
    /// TLC operations will not affect these two amounts, only used to keep the commitment transactions
    /// to be valid, so that any party can close the channel at any time.
    pub local_reserved_ckb_amount: u64,
    pub remote_reserved_ckb_amount: u64,

    /// The commitment fee rate is used to calculate the fee for the commitment transactions.
    /// The side who want to submit the commitment transaction will pay fee.
    pub commitment_fee_rate: u64,

    /// The delay time for the commitment transaction, this value is set by the initiator of the channel.
    /// It must be a relative EpochNumberWithFraction in u64 format.
    pub commitment_delay_epoch: u64,

    /// The fee rate used for funding transaction, the initiator may set it as `funding_fee_rate` option,
    /// if it's not set, DEFAULT_FEE_RATE will be used as default value, two sides will use the same fee rate.
    pub funding_fee_rate: u64,

    /// Signer is used to sign the commitment transactions.
    pub signer: Option<InMemorySigner>,

    /// Cached channel public keys for easier of access.
    pub local_channel_public_keys: ChannelBasePublicKeys,
    pub remote_channel_public_keys: Option<ChannelBasePublicKeys>,

    pub local_constraints: ChannelConstraints,
    pub remote_constraints: ChannelConstraints,

    /// The remote lock script for close channel, setup during the channel establishment.
    #[serde_as(as = "Option<EntityHex>")]
    pub remote_shutdown_script: Option<Script>,
    /// The local lock script for close channel.
    #[serde_as(as = "EntityHex")]
    pub local_shutdown_script: Script,

    pub created_at: SystemTime,

    /// Channel features decided once at channel-open and never changed.
    #[serde(default)]
    pub channel_features: ChannelFeatures,
}

#[cfg(debug_assertions)]
impl ChannelImmutableData {
    /// Names of the fields that differ, to catch a late write to an immutable field.
    pub fn differing_fields(&self, other: &Self) -> Vec<&'static str> {
        use ckb_types::prelude::Entity;

        let mut names = Vec::new();
        macro_rules! changed {
            ($name:literal, $left:expr, $right:expr) => {
                if $left != $right {
                    names.push($name);
                }
            };
        }
        changed!("id", self.id, other.id);
        changed!("local_pubkey", self.local_pubkey, other.local_pubkey);
        changed!("remote_pubkey", self.remote_pubkey, other.remote_pubkey);
        changed!(
            "funding_tx",
            self.funding_tx.as_ref().map(|tx| tx.as_slice()),
            other.funding_tx.as_ref().map(|tx| tx.as_slice())
        );
        changed!(
            "funding_udt_type_script",
            self.funding_udt_type_script.as_ref().map(|s| s.as_slice()),
            other.funding_udt_type_script.as_ref().map(|s| s.as_slice())
        );
        changed!("is_acceptor", self.is_acceptor, other.is_acceptor);
        changed!("is_one_way", self.is_one_way, other.is_one_way);
        changed!(
            "local_reserved_ckb_amount",
            self.local_reserved_ckb_amount,
            other.local_reserved_ckb_amount
        );
        changed!(
            "remote_reserved_ckb_amount",
            self.remote_reserved_ckb_amount,
            other.remote_reserved_ckb_amount
        );
        changed!(
            "commitment_fee_rate",
            self.commitment_fee_rate,
            other.commitment_fee_rate
        );
        changed!(
            "commitment_delay_epoch",
            self.commitment_delay_epoch,
            other.commitment_delay_epoch
        );
        changed!(
            "funding_fee_rate",
            self.funding_fee_rate,
            other.funding_fee_rate
        );
        changed!("signer", self.signer, other.signer);
        changed!(
            "local_channel_public_keys",
            self.local_channel_public_keys,
            other.local_channel_public_keys
        );
        changed!(
            "remote_channel_public_keys",
            self.remote_channel_public_keys,
            other.remote_channel_public_keys
        );
        changed!(
            "local_constraints",
            self.local_constraints,
            other.local_constraints
        );
        changed!(
            "remote_constraints",
            self.remote_constraints,
            other.remote_constraints
        );
        changed!(
            "remote_shutdown_script",
            self.remote_shutdown_script.as_ref().map(|s| s.as_slice()),
            other.remote_shutdown_script.as_ref().map(|s| s.as_slice())
        );
        changed!(
            "local_shutdown_script",
            self.local_shutdown_script.as_slice(),
            other.local_shutdown_script.as_slice()
        );
        changed!("created_at", self.created_at, other.created_at);
        changed!(
            "channel_features",
            self.channel_features,
            other.channel_features
        );
        names
    }
}

/// Channel fields that any message may change; rewritten on every persist.
#[serde_as]
#[derive(Clone, Serialize, Deserialize)]
pub struct ChannelMutableData {
    pub state: ChannelState,
    /// The data below are only relevant if the channel is public.
    pub public_channel_info: Option<PublicChannelInfo>,

    pub remote_tlc_info: Option<ChannelTlcInfo>,

    pub funding_tx_confirmed_at: Option<(H256, u32, u64)>,

    /// Updated whenever we broadcast a channel update or change our TLC limits.
    pub local_tlc_info: ChannelTlcInfo,

    /// The amount of CKB/UDT that we own in the channel.
    /// This value will only change after we have resolved a tlc.
    pub to_local_amount: u128,
    /// The amount of CKB/UDT that the remote owns in the channel.
    /// This value will only change after we have resolved a tlc.
    pub to_remote_amount: u128,

    /// Commitment numbers that are used to derive keys.
    /// This value is guaranteed to be 0 when channel is just created.
    pub commitment_numbers: CommitmentNumbers,

    /// All the TLC related information.
    pub tlc_state: TlcState,

    /// The retryable tlc operations that are waiting to be processed.
    pub retryable_tlc_operations: VecDeque<RetryableTlcOperation>,
    pub waiting_forward_tlc_tasks: HashMap<TLCId, [u8; 32]>,

    /// All the commitment point that are sent from the counterparty.
    /// We need to save all these points to derive the keys for the commitment transactions.
    pub remote_commitment_points: Vec<(u64, Pubkey)>,

    /// The shutdown info for both local and remote, setup by the shutdown command or message.
    pub local_shutdown_info: Option<ShutdownInfo>,
    pub remote_shutdown_info: Option<ShutdownInfo>,

    /// Transaction hash of the shutdown transaction.
    /// The shutdown transaction can be COOPERATIVE or UNCOOPERATIVE.
    pub shutdown_transaction_hash: Option<H256>,

    /// A flag to indicate whether the channel is reestablishing,
    /// we won't process any messages until the channel is reestablished.
    pub reestablishing: bool,

    /// TLC updates awaiting the next local CommitmentSigned, in wire order.
    /// V2 publishes them only after the outgoing commitment is stored.
    #[serde(default)]
    pub pending_replay_updates: Vec<TlcReplayUpdate>,

    /// Tracks whether the last outbound sync message was RevokeAndAck.
    #[serde(default)]
    pub last_was_revoke: bool,

    /// Runtime connectivity state persisted for restart recovery.
    pub connectivity_state: ChannelConnectivityState,

    /// Persisted state for an in-progress external funding flow.
    #[serde(default)]
    pub external_funding: Option<ExternalFundingPersistState>,

    /// Durable external signing requests and public-only V2 nonce allocations.
    pub signing_context: crate::ChannelSigningContext,

    /// Independent owner signing sessions.
    pub session: ChannelSessionV2,
}

/// Iterator over payment hashes of the TLCs, V2 remove effects, and open-channel queued `AddTlc`
/// operations a channel still records.
fn pending_payment_hash_iter<'a>(
    state: &'a ChannelState,
    tlc_state: &'a TlcState,
    session: &'a ChannelSessionV2,
    retryable_tlc_operations: &'a std::collections::VecDeque<RetryableTlcOperation>,
) -> impl Iterator<Item = Hash256> + 'a {
    let queued = (!state.is_closed()).then_some(retryable_tlc_operations);
    tlc_state
        .all_tlcs()
        .chain(session.remove_effects.iter().map(|(tlc, _)| tlc))
        .map(|tlc| tlc.payment_hash)
        .chain(queued.into_iter().flatten().filter_map(|op| match op {
            RetryableTlcOperation::AddTlc(command) => Some(command.payment_hash),
            _ => None,
        }))
}

/// Payment hashes of the TLCs, V2 remove effects, and open-channel queued `AddTlc` operations
/// a channel still records.
fn pending_payment_hashes(
    state: &ChannelState,
    tlc_state: &TlcState,
    session: &ChannelSessionV2,
    retryable_tlc_operations: &std::collections::VecDeque<RetryableTlcOperation>,
) -> std::collections::BTreeSet<Hash256> {
    pending_payment_hash_iter(state, tlc_state, session, retryable_tlc_operations).collect()
}

/// Whether the channel records `payment_hash` in any TLC, V2 remove effect, or open-channel
/// queued `AddTlc` operation.
pub fn has_pending_payment_hash(
    state: &ChannelState,
    tlc_state: &TlcState,
    session: &ChannelSessionV2,
    retryable_tlc_operations: &std::collections::VecDeque<RetryableTlcOperation>,
    payment_hash: &Hash256,
) -> bool {
    pending_payment_hash_iter(state, tlc_state, session, retryable_tlc_operations)
        .any(|hash| hash == *payment_hash)
}

impl ChannelMutableData {
    /// Payment hashes of the TLCs, V2 remove effects, and open-channel queued `AddTlc` operations
    /// this channel still records.
    ///
    /// A preimage is kept while any channel lists its hash here.
    pub fn pending_payment_hashes(&self) -> std::collections::BTreeSet<Hash256> {
        pending_payment_hashes(
            &self.state,
            &self.tlc_state,
            &self.session,
            &self.retryable_tlc_operations,
        )
    }
}

impl ChannelActorData {
    /// Payment hashes of the TLCs, V2 remove effects, and open-channel queued `AddTlc` operations
    /// this channel still records.
    ///
    /// A preimage is kept while any channel lists its hash here.
    pub fn pending_payment_hashes(&self) -> std::collections::BTreeSet<Hash256> {
        pending_payment_hashes(
            &self.state,
            &self.tlc_state,
            &self.session,
            &self.retryable_tlc_operations,
        )
    }
}

impl ChannelActorData {
    /// Split the persisted view without cloning, for the two-record store layout.
    pub fn into_parts(self) -> (ChannelImmutableData, ChannelMutableData) {
        let Self {
            state,
            public_channel_info,
            local_tlc_info,
            remote_tlc_info,
            local_pubkey,
            remote_pubkey,
            id,
            funding_tx,
            funding_tx_confirmed_at,
            funding_udt_type_script,
            is_acceptor,
            is_one_way,
            to_local_amount,
            to_remote_amount,
            local_reserved_ckb_amount,
            remote_reserved_ckb_amount,
            commitment_fee_rate,
            commitment_delay_epoch,
            funding_fee_rate,
            signer,
            local_channel_public_keys,
            commitment_numbers,
            local_constraints,
            remote_constraints,
            tlc_state,
            retryable_tlc_operations,
            waiting_forward_tlc_tasks,
            remote_shutdown_script,
            local_shutdown_script,
            remote_commitment_points,
            remote_channel_public_keys,
            local_shutdown_info,
            remote_shutdown_info,
            shutdown_transaction_hash,
            reestablishing,
            created_at,
            pending_replay_updates,
            last_was_revoke,
            connectivity_state,
            external_funding,
            channel_features,
            signing_context,
            session,
        } = self;
        (
            ChannelImmutableData {
                id,
                local_pubkey,
                remote_pubkey,
                funding_tx,
                funding_udt_type_script,
                is_acceptor,
                is_one_way,
                local_reserved_ckb_amount,
                remote_reserved_ckb_amount,
                commitment_fee_rate,
                commitment_delay_epoch,
                funding_fee_rate,
                signer,
                local_channel_public_keys,
                remote_channel_public_keys,
                local_constraints,
                remote_constraints,
                local_shutdown_script,
                remote_shutdown_script,
                created_at,
                channel_features,
            },
            ChannelMutableData {
                state,
                public_channel_info,
                remote_tlc_info,
                funding_tx_confirmed_at,
                local_tlc_info,
                to_local_amount,
                to_remote_amount,
                commitment_numbers,
                tlc_state,
                retryable_tlc_operations,
                waiting_forward_tlc_tasks,
                remote_commitment_points,
                local_shutdown_info,
                remote_shutdown_info,
                shutdown_transaction_hash,
                reestablishing,
                pending_replay_updates,
                last_was_revoke,
                connectivity_state,
                external_funding,
                signing_context,
                session,
            },
        )
    }

    /// Merge the two stored records back into the single in-memory view.
    pub fn from_parts(immutable: ChannelImmutableData, mutable: ChannelMutableData) -> Self {
        let ChannelImmutableData {
            id,
            local_pubkey,
            remote_pubkey,
            funding_tx,
            funding_udt_type_script,
            is_acceptor,
            is_one_way,
            local_reserved_ckb_amount,
            remote_reserved_ckb_amount,
            commitment_fee_rate,
            commitment_delay_epoch,
            funding_fee_rate,
            signer,
            local_channel_public_keys,
            remote_channel_public_keys,
            local_constraints,
            remote_constraints,
            local_shutdown_script,
            remote_shutdown_script,
            created_at,
            channel_features,
        } = immutable;
        let ChannelMutableData {
            state,
            public_channel_info,
            remote_tlc_info,
            funding_tx_confirmed_at,
            local_tlc_info,
            to_local_amount,
            to_remote_amount,
            commitment_numbers,
            tlc_state,
            retryable_tlc_operations,
            waiting_forward_tlc_tasks,
            remote_commitment_points,
            local_shutdown_info,
            remote_shutdown_info,
            shutdown_transaction_hash,
            reestablishing,
            pending_replay_updates,
            last_was_revoke,
            connectivity_state,
            external_funding,
            signing_context,
            session,
        } = mutable;
        Self {
            state,
            public_channel_info,
            local_tlc_info,
            remote_tlc_info,
            local_pubkey,
            remote_pubkey,
            id,
            funding_tx,
            funding_tx_confirmed_at,
            funding_udt_type_script,
            is_acceptor,
            is_one_way,
            to_local_amount,
            to_remote_amount,
            local_reserved_ckb_amount,
            remote_reserved_ckb_amount,
            commitment_fee_rate,
            commitment_delay_epoch,
            funding_fee_rate,
            signer,
            local_channel_public_keys,
            commitment_numbers,
            local_constraints,
            remote_constraints,
            tlc_state,
            retryable_tlc_operations,
            waiting_forward_tlc_tasks,
            remote_shutdown_script,
            local_shutdown_script,
            remote_commitment_points,
            remote_channel_public_keys,
            local_shutdown_info,
            remote_shutdown_info,
            shutdown_transaction_hash,
            reestablishing,
            created_at,
            pending_replay_updates,
            last_was_revoke,
            connectivity_state,
            external_funding,
            channel_features,
            signing_context,
            session,
        }
    }
}

impl ChannelActorData {
    /// Latest commitment transaction, derived from the accepted incoming commitment
    /// (or a signed `pending_incoming` commitment awaiting external revocation approval).
    pub fn latest_commitment_transaction(&self) -> Option<Transaction> {
        self.session
            .pending_incoming
            .as_ref()
            .filter(|incoming| incoming.funding.signature.is_some())
            .or(self.session.incoming.as_ref())
            .map(|incoming| incoming.transaction.clone())
    }
}

impl From<PubNonce> for molecule_fiber::PubNonce {
    fn from(value: PubNonce) -> Self {
        molecule_fiber::PubNonce::from_slice(value.to_bytes().as_ref())
            .expect("valid pubnonce serialized to 66 bytes")
    }
}

impl TryFrom<molecule_fiber::PubNonce> for PubNonce {
    type Error = musig2::errors::DecodeError<PubNonce>;

    fn try_from(value: molecule_fiber::PubNonce) -> Result<Self, Self::Error> {
        PubNonce::from_bytes(value.as_slice())
    }
}

/// The fulfillment of a TLC removal.
#[derive(Debug, Copy, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct RemoveTlcFulfill {
    pub payment_preimage: Hash256,
}

/// The reason for removing a TLC.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum RemoveTlcReason {
    RemoveTlcFulfill(RemoveTlcFulfill),
    RemoveTlcFail(TlcErrPacket),
}

impl Debug for RemoveTlcReason {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            RemoveTlcReason::RemoveTlcFulfill(_fulfill) => {
                write!(f, "RemoveTlcFulfill")
            }
            RemoveTlcReason::RemoveTlcFail(_fail) => {
                write!(f, "RemoveTlcFail")
            }
        }
    }
}

impl RemoveTlcReason {
    /// Intermediate node backwards the error to the previous hop using the shared secret
    /// used in forwarding the onion packet.
    pub fn backward(self, shared_secret: &[u8; 32]) -> Result<Self, TlcErrPacketError> {
        match self {
            RemoveTlcReason::RemoveTlcFulfill(remove_tlc_fulfill) => {
                Ok(RemoveTlcReason::RemoveTlcFulfill(remove_tlc_fulfill))
            }
            RemoveTlcReason::RemoveTlcFail(remove_tlc_fail) => Ok(RemoveTlcReason::RemoveTlcFail(
                remove_tlc_fail.backward(shared_secret)?,
            )),
        }
    }
}

impl From<RemoveTlcReason> for molecule_fiber::RemoveTlcReasonUnion {
    fn from(remove_tlc_reason: RemoveTlcReason) -> Self {
        match remove_tlc_reason {
            RemoveTlcReason::RemoveTlcFulfill(remove_tlc_fulfill) => {
                molecule_fiber::RemoveTlcReasonUnion::RemoveTlcFulfill(remove_tlc_fulfill.into())
            }
            RemoveTlcReason::RemoveTlcFail(remove_tlc_fail) => {
                molecule_fiber::RemoveTlcReasonUnion::TlcErrPacket(remove_tlc_fail.into())
            }
        }
    }
}

impl From<RemoveTlcReason> for molecule_fiber::RemoveTlcReason {
    fn from(remove_tlc_reason: RemoveTlcReason) -> Self {
        molecule_fiber::RemoveTlcReason::new_builder()
            .set(remove_tlc_reason)
            .build()
    }
}

impl From<molecule_fiber::RemoveTlcReason> for RemoveTlcReason {
    fn from(remove_tlc_reason: molecule_fiber::RemoveTlcReason) -> Self {
        match remove_tlc_reason.to_enum() {
            molecule_fiber::RemoveTlcReasonUnion::RemoveTlcFulfill(remove_tlc_fulfill) => {
                RemoveTlcReason::RemoveTlcFulfill(remove_tlc_fulfill.into())
            }
            molecule_fiber::RemoveTlcReasonUnion::TlcErrPacket(remove_tlc_fail) => {
                RemoveTlcReason::RemoveTlcFail(remove_tlc_fail.into())
            }
        }
    }
}

impl From<RemoveTlcFulfill> for molecule_fiber::RemoveTlcFulfill {
    fn from(remove_tlc_fulfill: RemoveTlcFulfill) -> Self {
        molecule_fiber::RemoveTlcFulfill::new_builder()
            .payment_preimage(remove_tlc_fulfill.payment_preimage.into())
            .build()
    }
}

impl From<molecule_fiber::RemoveTlcFulfill> for RemoveTlcFulfill {
    fn from(remove_tlc_fulfill: molecule_fiber::RemoveTlcFulfill) -> Self {
        RemoveTlcFulfill {
            payment_preimage: remove_tlc_fulfill.payment_preimage().into(),
        }
    }
}

/// The channel update info with a single direction of channel.
///
/// This is a pure data struct used by both the internal graph representation
/// and the RPC JSON response types.
#[serde_as]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ChannelUpdateInfo {
    /// The timestamp is the time when the channel update was received by the node.
    #[serde_as(as = "crate::U64Hex")]
    pub timestamp: u64,
    /// Whether the channel can be currently used for payments (in this one direction).
    pub enabled: bool,
    /// The exact amount of balance that we can send to the other party via the channel.
    #[serde_as(as = "Option<crate::U128Hex>")]
    pub outbound_liquidity: Option<u128>,
    /// The difference in htlc expiry values that you must have when routing through this channel (in milliseconds).
    #[serde_as(as = "crate::U64Hex")]
    pub tlc_expiry_delta: u64,
    /// The minimum value, which must be relayed to the next hop via the channel
    #[serde_as(as = "crate::U128Hex")]
    pub tlc_minimum_value: u128,
    /// The forwarding fee rate for the channel.
    #[serde_as(as = "crate::U64Hex")]
    pub fee_rate: u64,
}

impl From<&ChannelTlcInfo> for ChannelUpdateInfo {
    fn from(info: &ChannelTlcInfo) -> Self {
        Self {
            timestamp: info.timestamp,
            enabled: info.enabled,
            outbound_liquidity: None,
            tlc_expiry_delta: info.tlc_expiry_delta,
            tlc_minimum_value: info.tlc_minimum_value,
            fee_rate: u64::try_from(info.tlc_fee_proportional_millionths).unwrap_or(u64::MAX),
        }
    }
}

impl From<ChannelTlcInfo> for ChannelUpdateInfo {
    fn from(info: ChannelTlcInfo) -> Self {
        Self::from(&info)
    }
}

impl From<crate::protocol::ChannelUpdate> for ChannelUpdateInfo {
    fn from(update: crate::protocol::ChannelUpdate) -> Self {
        Self::from(&update)
    }
}

impl From<&crate::protocol::ChannelUpdate> for ChannelUpdateInfo {
    fn from(update: &crate::protocol::ChannelUpdate) -> Self {
        Self {
            timestamp: update.timestamp,
            enabled: !update.is_disabled(),
            outbound_liquidity: None,
            tlc_expiry_delta: update.tlc_expiry_delta,
            tlc_minimum_value: update.tlc_minimum_value,
            fee_rate: u64::try_from(update.tlc_fee_proportional_millionths).unwrap_or(u64::MAX),
        }
    }
}

/// Shutdown TLC reconciliation scope, bound to a transaction and commitment direction.
/// For revoked remote commitments this is an empty scope, not a witness snapshot;
/// completion still requires confirmation that all commitment cells have been spent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShutdownSettlementRecord {
    pub shutdown_tx_hash: H256,
    pub for_remote: bool,
    pub commitment_number: u64,
    pub settlement_data: SettlementData,
}
