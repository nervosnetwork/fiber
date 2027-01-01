use std::collections::HashSet;
use std::sync::Arc;

use super::network::{SendOnionPacketCommand, SendPaymentResponse, ASSUME_NETWORK_MYSELF_ALIVE};
use super::types::{validate_payment_custom_records_size, BroadcastMessageWithTimestamp};
use crate::fiber::channel::{ChannelActorStateStore, ProcessingChannelError};
use crate::fiber::config::{
    DEFAULT_FINAL_TLC_EXPIRY_DELTA, MAX_PAYMENT_TLC_EXPIRY_LIMIT, MIN_TLC_EXPIRY_DELTA,
    PAYMENT_MAX_PARTS_LIMIT,
};
use crate::fiber::fee::{calculate_fee_with_base, calculate_tlc_forward_fee};
use crate::fiber::gossip::GossipMessageStore;
use crate::fiber::graph::{
    GraphChannelStat, NetworkGraph, NetworkGraphStateStore, PathFindError, SendPaymentState,
};
use crate::fiber::history::InternalResult;
use crate::fiber::network::{
    NetworkActorStateStore, OnChainTlcRemoveCompletion, DEFAULT_PAYMENT_TRY_LIMIT,
};
use crate::fiber::{
    FiberActorCommand, FiberActorEvent, FiberActorMessage, FiberActorRef, KeyPair,
    PublicNetworkCommand, ASSUME_NETWORK_ACTOR_ALIVE,
};
use crate::fiber_types::PaymentSessionKey;
use crate::invoice::{CkbInvoice, Currency, InvoiceError, InvoiceStore, PreimageStore};
use crate::Error;
use crate::{debug_event, now_timestamp_as_millis_u64};
use ckb_hash::blake2b_256;
use ckb_types::packed::{OutPoint, Script};
pub use fiber_types::PaymentSession;
pub use fiber_types::SendPaymentData;
use fiber_types::{
    Attempt, AttemptStatus, BasicMppPaymentData, EntityHex, Hash256, HashAlgorithm, HopHint,
    PaymentCustomRecords, PaymentHopData, PaymentStatus, PeeledPaymentOnionPacket, PrevTlcInfo,
    Privkey, Pubkey, RemoveTlcReason, RouterHop, TlcErr, TlcErrData, TlcErrPacket, TlcErrorCode,
    TrampolineContext, DEFAULT_MAX_PARTS, DEFAULT_PAYMENT_MPP_ATTEMPT_TRY_LIMIT,
    USER_CUSTOM_RECORDS_MAX_INDEX,
};
use ractor::{concurrency::Duration, ActorRef, RpcReplyPort};
use ractor::{Actor, ActorProcessingErr};
use rand::Rng;
use secp256k1::Secp256k1;
use serde::{Deserialize, Serialize};
use serde_with::serde_as;
use strum::AsRefStr;
use tokio::sync::RwLock;
use tracing::{debug, error, instrument, warn};

// Maximum number of trampoline nodes encoded in the inner trampoline onion.
// This is a safety guard against excessive route construction work.
const MAX_TRAMPOLINE_HOPS_LIMIT: u16 = 5;
const DEFAULT_MAX_FEE_RATE: u64 = 5;
pub(crate) const MAX_FEE_RATE_DENOMINATOR: u128 = 1000;
const MPP_INSUFFICIENT_ROUTES: &str = "Failed to build enough routes for MPP payment";

fn split_trampoline_hop_hints(hints: Vec<HopHint>) -> (Vec<Pubkey>, Vec<HopHint>) {
    let mut trampoline = Vec::new();
    let mut routes = Vec::new();
    for hint in hints {
        // Zero outpoint: trampoline to this pubkey. The channel does not exist yet.
        if hint.channel_outpoint == OutPoint::default() {
            trampoline.push(hint.pubkey);
        } else {
            routes.push(hint);
        }
    }
    (trampoline, routes)
}

/// Fee cap for one payment.
///
/// A non-zero JIT open fee requires an explicit `max_fee_amount` or `max_fee_rate`,
/// and that ceiling has to cover the open fee.
fn payment_max_fee(
    amount: u128,
    open_fee: u128,
    requested_max_fee: Option<u128>,
    max_fee_rate: Option<u64>,
) -> Result<u128, String> {
    let rate = max_fee_rate.unwrap_or(DEFAULT_MAX_FEE_RATE) as u128;
    if open_fee == 0 {
        let rate_cap = calculate_fee_with_base(amount, rate, MAX_FEE_RATE_DENOMINATOR)?;
        return Ok(match requested_max_fee {
            Some(requested) => requested.min(rate_cap),
            None => rate_cap,
        });
    }

    if requested_max_fee.is_none() && max_fee_rate.is_none() {
        return Err(
            "invoice JIT open fee requires max_fee_amount or max_fee_rate; set one to pay it"
                .to_string(),
        );
    }

    if let Some(requested) = requested_max_fee {
        if requested < open_fee {
            return Err(format!(
                "max_fee_amount is below the invoice JIT open fee: {requested} < {open_fee}"
            ));
        }
    }

    if let Some(explicit_rate) = max_fee_rate {
        let rate_cap =
            calculate_fee_with_base(amount, explicit_rate as u128, MAX_FEE_RATE_DENOMINATOR)?;
        if rate_cap < open_fee {
            return Err(format!(
                "max fee rate does not cover the invoice JIT open fee: {rate_cap} < {open_fee}"
            ));
        }
        return Ok(match requested_max_fee {
            Some(requested) => requested.min(rate_cap),
            None => rate_cap,
        });
    }

    let routed_amount = amount.checked_add(open_fee).ok_or_else(|| {
        format!("amount + JIT open fee overflow: amount = {amount}, open_fee = {open_fee}")
    })?;
    let routing_allowance = calculate_fee_with_base(routed_amount, rate, MAX_FEE_RATE_DENOMINATOR)?;
    let total = routing_allowance.checked_add(open_fee).ok_or_else(|| {
        format!(
            "routing allowance + JIT open fee overflow: routing = {routing_allowance}, open_fee = {open_fee}"
        )
    })?;
    Ok(match requested_max_fee {
        Some(requested) => requested.min(total),
        None => total,
    })
}

fn check_trampoline_outgoing_tlc_expiry(
    session: &mut PaymentSession,
    hops: &[PaymentHopData],
) -> Result<(), Error> {
    let Some(max_expiry) = session
        .request
        .trampoline_context
        .as_ref()
        .and_then(|context| context.max_outgoing_tlc_expiry)
    else {
        return Ok(());
    };

    let Some(first_hop) = hops.first() else {
        session.last_error_code = Some(TlcErrorCode::IncorrectTlcExpiry);
        return Err(Error::SendPaymentError(
            "Trampoline forwarding requires at least one outgoing hop".to_string(),
        ));
    };

    if first_hop.expiry > max_expiry {
        session.last_error_code = Some(TlcErrorCode::IncorrectTlcExpiry);
        error!(
            "trampoline outgoing tlc expiry {} exceeds upstream budget {}",
            first_hop.expiry, max_expiry
        );
        return Err(Error::SendPaymentError(
            "Trampoline outgoing TLC expiry exceeds upstream expiry budget".to_string(),
        ));
    }

    Ok(())
}

#[derive(Clone, Debug, Default)]
pub struct SendPaymentDataBuilder {
    target_pubkey: Option<Pubkey>,
    amount: Option<u128>,
    payment_hash: Option<Hash256>,
    invoice: Option<String>,
    final_tlc_expiry_delta: u64,
    tlc_expiry_limit: u64,
    timeout: Option<u64>,
    max_fee_amount: Option<u128>,
    max_parts: Option<u64>,
    keysend: bool,
    udt_type_script: Option<Script>,
    preimage: Option<Hash256>,
    custom_records: Option<PaymentCustomRecords>,
    allow_self_payment: bool,
    hop_hints: Vec<HopHint>,
    router: Vec<RouterHop>,
    allow_mpp: bool,
    dry_run: bool,
    trampoline_hops: Option<Vec<Pubkey>>,
    trampoline_context: Option<TrampolineContext>,
}

impl SendPaymentDataBuilder {
    pub fn new(target_pubkey: Pubkey, amount: u128, payment_hash: Hash256) -> Self {
        Self {
            target_pubkey: Some(target_pubkey),
            amount: Some(amount),
            payment_hash: Some(payment_hash),
            // Match the defaults used by SendPaymentData::new.
            final_tlc_expiry_delta: DEFAULT_FINAL_TLC_EXPIRY_DELTA,
            tlc_expiry_limit: MAX_PAYMENT_TLC_EXPIRY_LIMIT,
            ..Default::default()
        }
    }

    pub fn target_pubkey(mut self, target_pubkey: Pubkey) -> Self {
        self.target_pubkey = Some(target_pubkey);
        self
    }

    pub fn amount(mut self, amount: u128) -> Self {
        self.amount = Some(amount);
        self
    }

    pub fn payment_hash(mut self, payment_hash: Hash256) -> Self {
        self.payment_hash = Some(payment_hash);
        self
    }

    pub fn invoice(mut self, invoice: Option<String>) -> Self {
        self.invoice = invoice;
        self
    }

    pub fn final_tlc_expiry_delta(mut self, final_tlc_expiry_delta: u64) -> Self {
        self.final_tlc_expiry_delta = final_tlc_expiry_delta;
        self
    }

    pub fn tlc_expiry_limit(mut self, tlc_expiry_limit: u64) -> Self {
        self.tlc_expiry_limit = tlc_expiry_limit;
        self
    }

    pub fn timeout(mut self, timeout: Option<u64>) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn max_fee_amount(mut self, max_fee_amount: Option<u128>) -> Self {
        self.max_fee_amount = max_fee_amount;
        self
    }

    pub fn max_parts(mut self, max_parts: Option<u64>) -> Self {
        self.max_parts = max_parts;
        self
    }

    pub fn keysend(mut self, keysend: bool) -> Self {
        self.keysend = keysend;
        self
    }

    pub fn udt_type_script(mut self, udt_type_script: Option<Script>) -> Self {
        self.udt_type_script = udt_type_script;
        self
    }

    pub fn preimage(mut self, preimage: Option<Hash256>) -> Self {
        self.preimage = preimage;
        self
    }

    pub fn custom_records(mut self, custom_records: Option<PaymentCustomRecords>) -> Self {
        self.custom_records = custom_records;
        self
    }

    pub fn allow_self_payment(mut self, allow_self_payment: bool) -> Self {
        self.allow_self_payment = allow_self_payment;
        self
    }

    pub fn hop_hints(mut self, hop_hints: Vec<HopHint>) -> Self {
        self.hop_hints = hop_hints;
        self
    }

    pub fn router(mut self, router: Vec<RouterHop>) -> Self {
        self.router = router;
        self
    }

    pub fn allow_mpp(mut self, allow_mpp: bool) -> Self {
        self.allow_mpp = allow_mpp;
        self
    }

    pub fn dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    pub fn trampoline_hops(mut self, trampoline_hops: Option<Vec<Pubkey>>) -> Self {
        self.trampoline_hops = trampoline_hops;
        self
    }

    pub fn trampoline_context(mut self, trampoline_context: Option<TrampolineContext>) -> Self {
        self.trampoline_context = trampoline_context;
        self
    }

    fn validate(&self, target_pubkey: Pubkey, amount: u128) -> Result<(), String> {
        if amount == 0 {
            return Err("amount must be greater than 0".to_string());
        }

        if amount
            .checked_add(self.max_fee_amount.expect("must got max_fee_amount"))
            .is_none()
        {
            return Err(format!(
                "amount + max_fee_amount overflow: amount = {}, max_fee_amount = {:?}",
                amount, self.max_fee_amount
            ));
        }

        if !(MIN_TLC_EXPIRY_DELTA..=MAX_PAYMENT_TLC_EXPIRY_LIMIT)
            .contains(&self.final_tlc_expiry_delta)
        {
            return Err(format!(
                "invalid final_tlc_expiry_delta, expect between {} and {}",
                MIN_TLC_EXPIRY_DELTA, MAX_PAYMENT_TLC_EXPIRY_LIMIT
            ));
        }

        if self.tlc_expiry_limit < self.final_tlc_expiry_delta
            || self.tlc_expiry_limit < MIN_TLC_EXPIRY_DELTA
        {
            return Err(format!(
                "tlc_expiry_limit is too small, final_tlc_expiry_delta: {}, tlc_expiry_limit: {}",
                self.final_tlc_expiry_delta, self.tlc_expiry_limit
            ));
        }
        if self.tlc_expiry_limit > MAX_PAYMENT_TLC_EXPIRY_LIMIT {
            return Err(format!(
                "tlc_expiry_limit is too large, expect it to less than {}",
                MAX_PAYMENT_TLC_EXPIRY_LIMIT
            ));
        }

        if let Some(hops) = self.trampoline_hops.as_ref() {
            if hops.is_empty() {
                return Err("trampoline_hops must be non-empty when provided".to_string());
            }
            if hops.len() > MAX_TRAMPOLINE_HOPS_LIMIT as usize {
                return Err(format!(
                    "too many trampoline_hops, at most {}",
                    MAX_TRAMPOLINE_HOPS_LIMIT
                ));
            }
            if self.allow_mpp && self.max_parts.unwrap_or(DEFAULT_MAX_PARTS) > 1 && hops.len() > 1 {
                return Err(
                    "trampoline_hops must contain only one hop when MPP is enabled".to_string(),
                );
            }
            if hops.contains(&target_pubkey) {
                return Err("trampoline_hops must not contain target_pubkey".to_string());
            }
            if self.max_fee_amount.is_none() {
                return Err(
                    "max_fee_amount must be set when trampoline_hops is provided".to_string(),
                );
            }
            if hops.iter().collect::<HashSet<_>>().len() != hops.len() {
                return Err("trampoline_hops must not contain duplicates".to_string());
            }
            if self.allow_self_payment {
                return Err(
                    "allow_self_payment cannot be enabled with trampoline routing".to_string(),
                );
            }
        }

        if self.udt_type_script.is_none() && amount >= u64::MAX as u128 {
            return Err(format!(
                "The payment amount ({}) should be less than {}",
                amount,
                u64::MAX
            ));
        }

        if let Some(custom_records) = &self.custom_records {
            validate_payment_custom_records_size(custom_records)?;
        }

        if let Some(max_parts) = self.max_parts {
            if max_parts == 0 || max_parts > PAYMENT_MAX_PARTS_LIMIT {
                return Err(format!(
                    "invalid max_parts, value should be in range [1, {}]",
                    PAYMENT_MAX_PARTS_LIMIT
                ));
            }
            if self.allow_mpp && max_parts <= 1 {
                return Err(format!(
                    "invalid max_parts, value should be in range [1, {}]",
                    PAYMENT_MAX_PARTS_LIMIT
                ));
            }
            if !self.allow_mpp && max_parts > 1 && self.trampoline_context.is_none() {
                return Err("payment invoice is not allow MPP".to_string());
            }
        }

        if self.keysend {
            if self.invoice.is_some() {
                return Err("keysend payment should not have invoice".to_string());
            }
            if self.preimage.is_none() {
                return Err("keysend payment should have preimage".to_string());
            }
        }

        Ok(())
    }

    pub fn build(self) -> Result<SendPaymentData, String> {
        let target_pubkey = self
            .target_pubkey
            .ok_or_else(|| "target_pubkey is missing".to_string())?;
        let amount = self.amount.ok_or_else(|| "amount is missing".to_string())?;
        let payment_hash = self
            .payment_hash
            .ok_or_else(|| "payment_hash is missing".to_string())?;

        self.validate(target_pubkey, amount)?;

        Ok(SendPaymentData {
            target_pubkey,
            amount,
            payment_hash,
            invoice: self.invoice,
            final_tlc_expiry_delta: self.final_tlc_expiry_delta,
            tlc_expiry_limit: self.tlc_expiry_limit,
            timeout: self.timeout,
            max_fee_amount: self.max_fee_amount,
            max_parts: self.max_parts,
            keysend: self.keysend,
            udt_type_script: self.udt_type_script,
            preimage: self.preimage,
            custom_records: self.custom_records,
            allow_self_payment: self.allow_self_payment,
            hop_hints: self.hop_hints,
            router: self.router,
            allow_mpp: self.allow_mpp,
            dry_run: self.dry_run,
            trampoline_hops: self.trampoline_hops,
            trampoline_context: self.trampoline_context,
            upstream_tlc_key: None,
        })
    }
}

pub trait SendPaymentDataExt {
    /// Validates a payment command against the payer node's configured currency.
    fn new(command: SendPaymentCommand, currency: Currency) -> Result<SendPaymentData, String>;
    fn trampoline_hops(&self) -> Option<&[Pubkey]>;
    fn payment_invoice(&self) -> Option<CkbInvoice>;
    fn hash_algorithm(&self) -> HashAlgorithm;
}

impl SendPaymentCommand {
    fn build_data_impl(
        command: SendPaymentCommand,
        currency: Currency,
        source: Option<Pubkey>,
        hosted_lsp: Option<Pubkey>,
        explicit_router: bool,
    ) -> Result<SendPaymentData, String> {
        // `from_str` requires the invoice to carry a valid signature, so parsing
        // here also guarantees the invoice is signed.
        let invoice = command
            .invoice
            .as_ref()
            .map(|invoice| invoice.parse::<CkbInvoice>())
            .transpose()
            .map_err(|err| match err {
                InvoiceError::MissingSignature => "invoice is not signed".to_string(),
                _ => "invoice is invalid".to_string(),
            })?;

        if let Some(invoice) = invoice.as_ref() {
            if invoice.currency != currency {
                return Err(format!(
                    "invoice currency {} does not match node currency {}",
                    invoice.currency, currency
                ));
            }
            if invoice.is_expired() {
                return Err("invoice is expired".to_string());
            }
        }

        fn validate_field<T: PartialEq + Clone>(
            field: Option<T>,
            invoice_field: Option<T>,
            field_name: &str,
        ) -> Result<T, String> {
            match (field, invoice_field) {
                (Some(f), Some(i)) => {
                    if f != i {
                        return Err(format!("{} does not match the invoice", field_name));
                    }
                    Ok(f)
                }
                (Some(f), None) => Ok(f),
                (None, Some(i)) => Ok(i),
                (None, None) => Err(format!("{} is missing", field_name)),
            }
        }

        let target = validate_field(
            command.target_pubkey,
            invoice
                .as_ref()
                .and_then(|i| i.payee_pub_key().cloned().map(Pubkey::from)),
            "target_pubkey",
        )?;

        let amount = validate_field(
            command.amount,
            invoice.as_ref().and_then(|i| i.amount()),
            "amount",
        )?;

        // Resolve the asset before quoting a JIT open fee. The open fee is a CKB
        // amount, in shannons. A UDT invoice quotes 0, so the fee is not added
        // to the token amount. A non-zero fee on a UDT payment is rejected.
        let udt_type_script = match validate_field(
            command.udt_type_script.clone(),
            invoice.as_ref().and_then(|i| i.udt_type_script().cloned()),
            "udt_type_script",
        ) {
            Ok(script) => Some(script),
            Err(e) if e == "udt_type_script is missing" => None,
            Err(e) => return Err(e),
        };
        let open_fee = invoice
            .as_ref()
            .and_then(|inv| inv.jit_open_fee())
            .unwrap_or(0);
        if udt_type_script.is_some() && open_fee != 0 {
            return Err("JIT open fee is only valid for CKB payments".to_string());
        }
        let (command_trampoline, hop_hints) = match command.hop_hints {
            Some(hints) => split_trampoline_hop_hints(hints),
            None => (Vec::new(), Vec::new()),
        };
        if invoice
            .as_ref()
            .is_some_and(|inv| !inv.allow_trampoline_routing())
            && (!hop_hints.is_empty() || !command_trampoline.is_empty())
        {
            return Err("invoice does not support hop hints".to_string());
        }

        // Skip JIT open fee cap enforcement when paying via an explicit router
        // or when the hinted provider itself is the payment source (no trampoline).
        let skip_open_fee_cap = explicit_router
            || (command.trampoline_hops.is_none()
                && command_trampoline.is_empty()
                && source.is_some()
                && invoice
                    .as_ref()
                    .and_then(|inv| inv.trampoline_route_hint().copied().map(Pubkey::from))
                    == source);
        let max_fee_amount = Some(payment_max_fee(
            amount,
            if skip_open_fee_cap { 0 } else { open_fee },
            command.max_fee_amount,
            command.max_fee_rate,
        )?);

        // check htlc expiry delta and limit are both valid if it is set
        let final_tlc_expiry_delta = match invoice.as_ref() {
            Some(invoice) => match invoice.final_tlc_minimum_expiry_delta().copied() {
                Some(delta) => delta,
                None => {
                    let minimum_delta = invoice.final_tlc_minimum_expiry_delta_or_default();
                    match command.final_tlc_expiry_delta {
                        Some(delta) if delta < minimum_delta => {
                            return Err(format!(
                                "final_tlc_expiry_delta is below the invoice minimum: {} < {}",
                                delta, minimum_delta
                            ));
                        }
                        Some(delta) => delta,
                        None => minimum_delta,
                    }
                }
            },
            None => command
                .final_tlc_expiry_delta
                .unwrap_or(DEFAULT_FINAL_TLC_EXPIRY_DELTA),
        };

        let tlc_expiry_limit = command
            .tlc_expiry_limit
            .unwrap_or(MAX_PAYMENT_TLC_EXPIRY_LIMIT);

        let keysend = command.keysend.unwrap_or(false);
        let (payment_hash, preimage) = if !keysend {
            (
                validate_field(
                    command.payment_hash,
                    invoice.as_ref().map(|i| *i.payment_hash()),
                    "payment_hash",
                )?,
                None,
            )
        } else {
            if invoice.is_some() {
                return Err("keysend payment should not have invoice".to_string());
            }
            if command.payment_hash.is_some() {
                return Err("keysend payment should not have payment_hash".to_string());
            }
            // generate a random preimage for keysend payment
            let mut rng = rand::rng();
            let mut result = [0u8; 32];
            rng.fill(&mut result[..]);
            let preimage: Hash256 = result.into();
            // use the default payment hash algorithm here for keysend payment
            let payment_hash: Hash256 = blake2b_256(preimage).into();
            (payment_hash, Some(preimage))
        };

        let allow_mpp = invoice.as_ref().is_some_and(|inv| inv.allow_mpp());
        let payment_secret = invoice
            .as_ref()
            .and_then(|inv| inv.payment_secret().cloned());
        if allow_mpp && payment_secret.is_none() {
            return Err("payment secret is required for multi-path payment".to_string());
        }

        if let Some(custom_records) = &command.custom_records {
            if custom_records
                .data
                .keys()
                .any(|k| *k > USER_CUSTOM_RECORDS_MAX_INDEX)
            {
                return Err(format!(
                    "custom_records key should in range 0 ~ {:?}",
                    USER_CUSTOM_RECORDS_MAX_INDEX
                ));
            }
        }

        let mut custom_records = command.custom_records;
        // bolt04 write payment data record to custom records if payment secret is set
        if let Some(payment_secret) = payment_secret {
            let records = custom_records.get_or_insert_with(PaymentCustomRecords::default);
            BasicMppPaymentData::new(payment_secret, amount).write(records);
        }

        // Explicit hops win. A zero-outpoint hop hint is the next source.
        // Otherwise the invoice trampoline hint is used: a hosted payer inserts
        // its own LSP in front of a foreign hint, and the hinted LSP itself
        // does not trampoline back to itself. A UDT invoice keeps that hint
        // only when it does not quote a CKB open fee.
        // Explicit router payments bypass trampoline routing entirely.
        let trampoline_hops = if explicit_router {
            None
        } else if let Some(hops) = command.trampoline_hops {
            Some(hops)
        } else if !command_trampoline.is_empty() {
            Some(command_trampoline)
        } else {
            invoice.as_ref().and_then(|inv| {
                if udt_type_script.is_some() && inv.jit_open_fee().is_some_and(|fee| fee != 0) {
                    return None;
                }
                let hinted_lsp = Pubkey::from(inv.trampoline_route_hint().copied()?);
                if source == Some(hinted_lsp) {
                    None
                } else if let Some(local_lsp) = hosted_lsp {
                    if local_lsp == hinted_lsp {
                        Some(vec![local_lsp])
                    } else {
                        Some(vec![local_lsp, hinted_lsp])
                    }
                } else {
                    Some(vec![hinted_lsp])
                }
            })
        };
        if !explicit_router
            && invoice
                .as_ref()
                .is_some_and(|invoice| invoice.jit_open_fee().is_some())
        {
            let Some(provider) = invoice
                .as_ref()
                .and_then(|invoice| invoice.trampoline_route_hint().copied().map(Pubkey::from))
            else {
                return Err("JIT open fee requires the invoice trampoline route hint".to_string());
            };
            let pays_provider = (source == Some(provider) && trampoline_hops.is_none())
                || trampoline_hops
                    .as_ref()
                    .and_then(|hops| hops.last())
                    .is_some_and(|hop| *hop == provider);
            if !pays_provider {
                return Err(
                    "JIT open fee must be paid to the invoice trampoline route hint".to_string(),
                );
            }
        }

        SendPaymentDataBuilder::new(target, amount, payment_hash)
            .invoice(command.invoice)
            .final_tlc_expiry_delta(final_tlc_expiry_delta)
            .tlc_expiry_limit(tlc_expiry_limit)
            .timeout(command.timeout)
            .max_fee_amount(max_fee_amount)
            .max_parts(command.max_parts)
            .keysend(keysend)
            .udt_type_script(udt_type_script)
            .preimage(preimage)
            .custom_records(custom_records)
            .allow_self_payment(command.allow_self_payment)
            .hop_hints(hop_hints)
            .allow_mpp(allow_mpp)
            .dry_run(command.dry_run)
            .trampoline_hops(trampoline_hops)
            .build()
    }
}

impl SendPaymentDataExt for SendPaymentData {
    fn new(command: SendPaymentCommand, currency: Currency) -> Result<SendPaymentData, String> {
        SendPaymentCommand::build_data_impl(command, currency, None, None, false)
    }

    fn trampoline_hops(&self) -> Option<&[Pubkey]> {
        self.trampoline_hops.as_deref()
    }

    fn payment_invoice(&self) -> Option<CkbInvoice> {
        self.invoice
            .as_ref()
            .and_then(|x| x.parse::<CkbInvoice>().ok())
    }

    fn hash_algorithm(&self) -> HashAlgorithm {
        let invoice = self.payment_invoice();
        invoice
            .as_ref()
            .and_then(|x| x.hash_algorithm().copied())
            .unwrap_or_else(|| {
                self.trampoline_context
                    .as_ref()
                    .map(|c| c.hash_algorithm)
                    .unwrap_or_default()
            })
    }
}

pub trait PaymentSessionExt {
    fn new_session(
        store: &impl NetworkGraphStateStore,
        request: SendPaymentData,
        try_limit: u32,
    ) -> PaymentSession;
    fn init_attempts(self, store: &impl NetworkGraphStateStore) -> PaymentSession;
    fn flush_attempts(&mut self, store: &impl NetworkGraphStateStore);
    /// Whether issued TLCs or channel-owned work still need an outcome.
    /// Unissued attempts cannot prolong a final payment.
    fn has_pending_payment_work(&self, store: &impl ChannelActorStateStore) -> bool;
    /// Issued TLCs, queued Adds and current completion receipts still owned by a channel.
    fn has_outstanding_channel_work(&self, store: &impl ChannelActorStateStore) -> bool;
    /// Result exposed to RPC and CCH. A local give-up cannot refund unresolved TLCs.
    fn effective_status(&self, store: &impl ChannelActorStateStore) -> PaymentStatus;
}

/// Durable channel ownership, excluding a payer admission still only in a mailbox.
pub(crate) fn attempt_has_channel_work(
    attempt: &Attempt,
    store: &impl ChannelActorStateStore,
) -> bool {
    attempt
        .first_hop_channel_outpoint()
        .and_then(|outpoint| store.get_channel_state_by_outpoint(outpoint))
        .is_some_and(|channel| {
            channel.owns_payment_attempt(attempt) || {
                let session = &channel.session;
                session.remove_effects.iter().any(|(tlc, execution)| {
                    tlc.session_key() == attempt.session_key()
                        && tlc.attempt_id == Some(attempt.id)
                        && (attempt.status == AttemptStatus::Created
                            || execution.is_none_or(|number| {
                                number == attempt.tried_times
                                    || (attempt.is_retrying()
                                        && number.saturating_add(1) == attempt.tried_times)
                            })
                            || (attempt.preimage.is_none()
                                && matches!(
                                    tlc.removed_reason,
                                    Some(RemoveTlcReason::RemoveTlcFulfill(_))
                                )))
                })
            }
        })
}

/// Whether a non-final MPP session can still accept a replacement shard during recovery.
pub(crate) fn can_recover_failed_mpp_session(session: &PaymentSession) -> bool {
    session.allow_mpp()
        && !session.is_payment_with_router()
        && !session.status.is_final()
        && session.allow_more_attempts()
}

/// A failed MPP part may be replaced after restart only when no channel can
/// still settle it. The other active parts already reserve their amounts.
pub(crate) fn can_recover_failed_mpp_part(
    session: &PaymentSession,
    store: &impl ChannelActorStateStore,
) -> bool {
    if !can_recover_failed_mpp_session(session) {
        return false;
    }
    let mut failed = session
        .attempts()
        .filter(|attempt| attempt.is_failed())
        .peekable();
    failed.peek().is_some() && failed.all(|attempt| !attempt_has_channel_work(attempt, store))
}

impl PaymentSessionExt for PaymentSession {
    fn has_pending_payment_work(&self, store: &impl ChannelActorStateStore) -> bool {
        self.has_outstanding_channel_work(store)
            || (!self.status.is_final()
                && self.attempts().any(|attempt| !attempt.status.is_final()))
    }

    fn effective_status(&self, store: &impl ChannelActorStateStore) -> PaymentStatus {
        let status = self.calc_payment_status();
        if status == PaymentStatus::Failed && self.has_outstanding_channel_work(store) {
            PaymentStatus::Inflight
        } else {
            status
        }
    }

    fn has_outstanding_channel_work(&self, store: &impl ChannelActorStateStore) -> bool {
        self.attempts()
            .any(|attempt| attempt.is_inflight() || attempt_has_channel_work(attempt, store))
    }

    fn new_session(
        store: &impl NetworkGraphStateStore,
        request: SendPaymentData,
        try_limit: u32,
    ) -> PaymentSession {
        let now = now_timestamp_as_millis_u64();
        PaymentSession {
            request,
            last_error: None,
            last_error_code: None,
            try_limit,
            status: PaymentStatus::Created,
            created_at: now,
            last_updated_at: now,
            cached_attempts: vec![],
        }
        .init_attempts(store)
    }

    fn init_attempts(mut self, store: &impl NetworkGraphStateStore) -> PaymentSession {
        self.flush_attempts(store);
        self
    }

    fn flush_attempts(&mut self, store: &impl NetworkGraphStateStore) {
        self.cached_attempts = store.get_attempts(self.session_key());
        self.status = self.calc_payment_status();
        if self.status == PaymentStatus::Success {
            self.last_error = None;
            self.last_error_code = None;
        }
    }
}

impl SendPaymentResponse {
    pub(crate) fn from_session(
        session: PaymentSession,
        store: &impl ChannelActorStateStore,
    ) -> Self {
        let status = session.effective_status(store);
        Self::from_session_with_status(session, status)
    }

    /// Build a response using a status already resolved by the list query.
    pub(crate) fn from_session_with_status(session: PaymentSession, status: PaymentStatus) -> Self {
        let fee = session.fee_paid();
        let payment_preimage = session.payment_preimage();
        let mut all_attempts = session
            .attempts()
            .map(|a| {
                (
                    a.id,
                    a.status,
                    a.last_error.clone(),
                    a.tried_times,
                    a.route.receiver_amount(),
                )
            })
            .collect::<Vec<_>>();
        all_attempts.sort_by_key(|a| a.0);

        #[cfg(any(debug_assertions, test, feature = "bench"))]
        let attempts = session
            .attempts()
            .filter(|a| !a.is_failed())
            .collect::<Vec<_>>();

        Self {
            payment_hash: session.request.payment_hash,
            payment_preimage,
            status,
            failed_error: session.last_error.clone(),
            #[cfg(not(target_arch = "wasm32"))]
            failed_error_code: session.last_error_code,
            created_at: session.created_at,
            last_updated_at: session.last_updated_at,
            custom_records: session.request.custom_records.clone(),
            fee,
            #[cfg(any(debug_assertions, test, feature = "bench"))]
            routers: attempts.iter().map(|a| a.route.clone()).collect::<Vec<_>>(),
        }
    }
}

#[serde_as]
#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct SendPaymentCommand {
    // the identifier of the payment target
    pub target_pubkey: Option<Pubkey>,
    // the amount of the payment
    pub amount: Option<u128>,
    // The hash to use within the payment's HTLC
    pub payment_hash: Option<Hash256>,
    // the encoded invoice to send to the recipient
    pub invoice: Option<String>,
    // the TLC expiry delta that should be used to set the timelock for the final hop
    pub final_tlc_expiry_delta: Option<u64>,
    // the TLC expiry for whole payment, in milliseconds
    pub tlc_expiry_limit: Option<u64>,
    // the payment timeout in seconds, if the payment is not completed within this time, it will be cancelled
    pub timeout: Option<u64>,
    // the maximum fee amounts in shannons that the sender is willing to pay, default is 0.5% * amount.
    pub max_fee_amount: Option<u128>,
    // the maximum fee rate per thousand (‰), default is 5 (0.5%).
    pub max_fee_rate: Option<u64>,
    // max parts for the payment, only used for multi-part payments
    pub max_parts: Option<u64>,
    // keysend payment, default is false
    pub keysend: Option<bool>,
    // udt type script
    #[serde_as(as = "Option<EntityHex>")]
    pub udt_type_script: Option<Script>,
    // allow self payment, default is false
    pub allow_self_payment: bool,
    // custom records
    pub custom_records: Option<PaymentCustomRecords>,
    // the hop hint which may help the find path algorithm to find the path
    pub hop_hints: Option<Vec<HopHint>>,
    // dry_run only used for checking, default is false
    pub dry_run: bool,
    /// Optional explicit trampoline hops.
    ///
    /// When set to a non-empty list `[t1, t2, ...]`, routing will only find a path from the
    /// payer to `t1`, and the inner trampoline onion will encode `t1 -> t2 -> ... -> final`.
    pub trampoline_hops: Option<Vec<Pubkey>>,
}

impl SendPaymentCommand {
    /// Builds payment data after validating it against the payer node's currency.
    pub fn build_send_payment_data(self, currency: Currency) -> Result<SendPaymentData, Error> {
        SendPaymentData::new(self, currency).map_err(|e| {
            error!("Failed to validate payment request: {:?}", e);
            Error::InvalidParameter(format!("Failed to validate payment request: {:?}", e))
        })
    }

    /// Build and validate a payment using the payer's actual first-hop context.
    pub(crate) fn build_send_payment_data_for_payer(
        self,
        currency: Currency,
        source: Pubkey,
        hosted_lsp: Option<Pubkey>,
    ) -> Result<SendPaymentData, Error> {
        Self::build_data_impl(self, currency, Some(source), hosted_lsp, false).map_err(|e| {
            error!("Failed to validate payment request: {:?}", e);
            Error::InvalidParameter(format!("Failed to validate payment request: {:?}", e))
        })
    }
}

#[serde_as]
#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct SendPaymentWithRouterCommand {
    /// the hash to use within the payment's HTLC
    pub payment_hash: Option<Hash256>,

    /// The router to use for the payment
    pub router: Vec<RouterHop>,

    /// the encoded invoice to send to the recipient
    pub invoice: Option<String>,

    /// Some custom records for the payment which contains a map of u32 to Vec<u8>
    /// The key is the record type, and the value is the serialized data
    /// For example:
    /// ```json
    /// "custom_records": {
    ///    "0x1": "0x01020304",
    ///    "0x2": "0x05060708",
    ///    "0x3": "0x090a0b0c",
    ///    "0x4": "0x0d0e0f10010d090a0b0c"
    ///  }
    /// ```
    pub custom_records: Option<PaymentCustomRecords>,

    /// keysend payment
    pub keysend: Option<bool>,

    /// udt type script for the payment
    #[serde_as(as = "Option<EntityHex>")]
    pub udt_type_script: Option<Script>,

    /// dry_run for payment, used for check whether we can build valid router and the fee for this payment,
    /// it's useful for the sender to double check the payment before sending it to the network,
    /// default is false
    pub dry_run: bool,
}

impl SendPaymentWithRouterCommand {
    /// Builds explicit-route payment data using the payer node's currency.
    pub fn build_send_payment_data(
        self,
        source: Pubkey,
        currency: Currency,
    ) -> Result<SendPaymentData, Error> {
        // Only proceed if we have at least one hop requirement
        let Some(last_edge) = self.router.last() else {
            return Err(Error::InvalidParameter(
                "No hop requirements provided".to_string(),
            ));
        };

        let target = last_edge.target;
        let amount = last_edge.amount_received;

        // Create payment command with defaults from the last hop.
        // Explicit router payments bypass trampoline hops, so skip JIT open fee enforcement.
        let payment_command = SendPaymentCommand {
            target_pubkey: Some(target),
            payment_hash: self.payment_hash,
            invoice: self.invoice,
            allow_self_payment: target == source,
            dry_run: self.dry_run,
            amount: Some(amount),
            keysend: self.keysend,
            udt_type_script: self.udt_type_script.clone(),
            custom_records: self.custom_records,
            ..Default::default()
        };

        let mut payment_data = SendPaymentCommand::build_data_impl(
            payment_command,
            currency,
            Some(source),
            None,
            true,
        )
        .map_err(|e| {
            error!("Failed to validate payment request: {:?}", e);
            Error::InvalidParameter(format!("Failed to validate payment request: {:?}", e))
        })?;

        // An explicit router takes precedence over an invoice route hint.
        payment_data.trampoline_hops = None;
        payment_data.router = self.router.clone();
        Ok(payment_data)
    }
}

/// The interval at which to check payment status for timeout detection
const PAYMENT_STATUS_CHECK_INTERVAL: Duration = Duration::from_secs(60);

/// Source identity and attempt binding for acknowledging a persisted TLC removal.
#[derive(Clone, Debug)]
pub struct PaymentTlcRemoveContext {
    pub channel_id: Hash256,
    pub tlc_id: fiber_types::TLCId,
    pub channel_outpoint: OutPoint,
    pub tried_times: u32,
}

/// Result of initializing a payment and beginning its first send attempt.
pub type PaymentStartResult = Result<SendPaymentResponse, PaymentStartError>;

/// Startup failure with the upstream TLCs rejected before creating this session.
#[derive(Debug)]
pub struct PaymentStartError {
    /// Error returned to the caller.
    pub message: String,
    /// Unowned upstream TLCs and their rejection codes, captured at validation time.
    pub rejected_tlcs: Vec<(PrevTlcInfo, TlcErrorCode)>,
}

impl From<Error> for PaymentStartError {
    fn from(error: Error) -> Self {
        Self {
            message: error.to_string(),
            rejected_tlcs: Vec::new(),
        }
    }
}

impl PaymentStartError {
    fn rejected(
        request: &SendPaymentData,
        existing: Option<&PaymentSession>,
        error_code: TlcErrorCode,
        error: Error,
    ) -> Self {
        let owned = existing
            .and_then(|session| session.request.trampoline_context.as_ref())
            .map(|context| context.previous_tlcs.as_slice())
            .unwrap_or_default();
        let rejected_tlcs = request
            .trampoline_context
            .as_ref()
            .into_iter()
            .flat_map(|context| &context.previous_tlcs)
            .filter(|previous| {
                !owned.iter().any(|tlc| {
                    tlc.prev_channel_id == previous.prev_channel_id
                        && tlc.prev_tlc_id == previous.prev_tlc_id
                })
            })
            .map(|previous| (*previous, error_code))
            .collect();
        Self {
            message: error.to_string(),
            rejected_tlcs,
        }
    }
}

#[derive(Debug, AsRefStr)]
pub enum PaymentActorMessage {
    /// Observe a channel outcome and keep existing payment work available.
    TlcUpdated,
    // SendPayment
    SendPayment(SendPaymentData, RpcReplyPort<PaymentStartResult>),
    RetrySendPayment(Option<u64>),
    /// Backoff timer scheduled internally by `register_payment_retry`.
    ScheduledRetry {
        attempt_id: Option<u64>,
        is_resplit: bool,
    },
    /// Retry a persisted failed MPP part when a route returns after restart,
    /// deferring transient route-unavailable errors instead of failing the session.
    RecoverFailedMpp(Option<u64>),
    /// Resume startup work unless this actor already scheduled or handled this attempt.
    ResumeAfterClosedChannel(u64),
    /// Acknowledge a closed source only after its queued Add's outcome is persisted.
    CompleteClosedLocalAdd {
        channel_id: Hash256,
        channel_outpoint: OutPoint,
        command: Box<fiber_types::AddTlcCommand>,
        reply: RpcReplyPort<Result<(), String>>,
    },
    OnAddTlcResultEvent {
        attempt_id: Option<u64>,
        add_tlc_result: Result<(Hash256, u64), (ProcessingChannelError, TlcErr)>,
    },
    OnRemoveTlcEvent {
        attempt_id: Option<u64>,
        reason: RemoveTlcReason,
        /// Locally detected failure; None uses the peer's onion error packet.
        local_error: Option<TlcErr>,
        /// Request an asynchronous receipt after persisting the payment outcome.
        completion: Option<PaymentTlcRemoveContext>,
    },
    /// Reconcile a first-hop attempt from a channel-scoped on-chain fulfill proof.
    ReconcileOnChainFulfill {
        attempt_id: u64,
        payment_preimage: Hash256,
        reply: RpcReplyPort<Result<(), String>>,
    },
    /// Periodic check to detect stuck payments and log status
    CheckPaymentStatus,
    #[cfg(test)]
    TestPanic,
}

pub struct PaymentActorState {
    session_key: PaymentSessionKey,
    init_command: Option<PaymentActorMessage>,
    last_error_packet: Option<TlcErrPacket>,

    // the number of pending retrying send payments, we track it for
    // set retry delay dynamically, pending too many payments may have a negative impact
    // on the node performance, which in worst case may lead node not response revoke_and_ack
    // in expected time, and then the peer will disconnect us.
    retry_send_payment_count: usize,
    // Deduplicate only replayed on-chain removal notifications in this actor lifetime.
    // A fresh actor must be able to recover a persisted retry whose timer was lost.
    processed_onchain_removals: HashSet<(Hash256, fiber_types::TLCId)>,
    // A fresh actor must re-arm a persisted retry, but duplicate receipts must not add timers.
    processed_closed_adds: HashSet<(Hash256, u64)>,
    // Startup must not race an outbox callback's already-scheduled retry.
    attempts_with_retry_work: HashSet<u64>,
    // Network admission only queues AddTlc in the channel mailbox. Until its
    // result arrives, the channel's persisted state may not own the attempt yet.
    // On restart those mailboxes disappear and durable channel ownership wins.
    pending_add_results: HashSet<u64>,
    // Scope slot exhaustion to this payment, including any replacement MPP parts.
    full_tlc_channels: HashSet<(Pubkey, OutPoint)>,
    // Avoid stopping the actor on periodic checks while an MPP resplit retry
    // timer is already armed.
    pending_resplit_retries: usize,
    // Set after the liquidity node rejects a route that omitted the invoice open fee.
    charge_jit_open_fee: bool,
    // Set after the liquidity node rejects a zero-open-fee route with FeeInsufficient
    // (e.g. forwarding over an existing channel with a non-zero routing fee rate).
    probe_jit_routing_fee: bool,
    // Set when that bounded probe is still short of the channel fee. The next
    // route gives the liquidity node the rest of the payer's fee cap.
    probe_jit_routing_fee_at_cap: bool,
}

/// In-memory payer JIT fee-probing flags preserved across idle `PaymentActor` stops.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JitFeeProbeState {
    pub charge_jit_open_fee: bool,
    pub probe_jit_routing_fee: bool,
    pub probe_jit_routing_fee_at_cap: bool,
}

impl JitFeeProbeState {
    pub fn any(self) -> bool {
        self.charge_jit_open_fee || self.probe_jit_routing_fee || self.probe_jit_routing_fee_at_cap
    }
}

impl PaymentActorState {
    pub fn new(args: PaymentActorArguments) -> Self {
        let PaymentActorArguments {
            session_key,
            init_command,
        } = args;
        Self {
            session_key,
            init_command: Some(init_command),
            last_error_packet: None,
            retry_send_payment_count: 0,
            processed_onchain_removals: HashSet::new(),
            processed_closed_adds: HashSet::new(),
            attempts_with_retry_work: HashSet::new(),
            pending_add_results: HashSet::new(),
            full_tlc_channels: HashSet::new(),
            pending_resplit_retries: 0,
            charge_jit_open_fee: false,
            probe_jit_routing_fee: false,
            probe_jit_routing_fee_at_cap: false,
        }
    }

    pub fn jit_fee_probe_state(&self) -> JitFeeProbeState {
        JitFeeProbeState {
            charge_jit_open_fee: self.charge_jit_open_fee,
            probe_jit_routing_fee: self.probe_jit_routing_fee,
            probe_jit_routing_fee_at_cap: self.probe_jit_routing_fee_at_cap,
        }
    }

    pub fn apply_jit_fee_probe_state(&mut self, probe: JitFeeProbeState) {
        self.charge_jit_open_fee = probe.charge_jit_open_fee;
        self.probe_jit_routing_fee = probe.probe_jit_routing_fee;
        self.probe_jit_routing_fee_at_cap = probe.probe_jit_routing_fee_at_cap;
    }
}

fn invoice_jit_open_fee(session: &PaymentSession) -> u128 {
    session
        .request
        .payment_invoice()
        .and_then(|invoice| invoice.jit_open_fee())
        .unwrap_or(0)
}

fn charge_jit_open_fee_on_route(session: &PaymentSession, state: &PaymentActorState) -> bool {
    session.is_dry_run() || state.charge_jit_open_fee || invoice_jit_open_fee(session) == 0
}

fn probe_jit_routing_fee_on_route(session: &PaymentSession, state: &PaymentActorState) -> bool {
    !session.is_dry_run() && state.probe_jit_routing_fee
}

fn probe_jit_routing_fee_at_cap_on_route(
    session: &PaymentSession,
    state: &PaymentActorState,
) -> bool {
    !session.is_dry_run() && state.probe_jit_routing_fee_at_cap
}

fn jit_provider_fee_refusal(
    session: &PaymentSession,
    error: &TlcErr,
    route_index: Option<usize>,
    nodes: &[fiber_types::SessionRouteNode],
) -> bool {
    if error.error_code != TlcErrorCode::FeeInsufficient {
        return false;
    }
    let Some(idx) = route_index else {
        return false;
    };
    if idx + 1 != nodes.len() {
        return false;
    }
    let Some(auth_node) = nodes.get(idx).map(|node| node.pubkey) else {
        return false;
    };
    let Some(provider) = session
        .request
        .payment_invoice()
        .and_then(|invoice| invoice.trampoline_route_hint().copied().map(Pubkey::from))
    else {
        return false;
    };
    match &error.extra_data {
        Some(TlcErrData::TrampolineFailed { node_id, .. }) => session
            .request
            .trampoline_hops
            .as_ref()
            .is_some_and(|hops| {
                hops.last() == Some(&provider)
                    && hops.contains(&auth_node)
                    && (*node_id == provider || *node_id == auth_node)
            }),
        Some(TlcErrData::NodeFailed { node_id }) => *node_id == provider && auth_node == provider,
        _ => false,
    }
}

pub struct PaymentActorArguments {
    pub session_key: PaymentSessionKey,
    pub init_command: PaymentActorMessage,
}

pub struct PaymentActor<S> {
    // An event emitter to notify outside observers.
    store: S,
    network_graph: Arc<RwLock<NetworkGraph<S>>>,
    network: FiberActorRef,
    initial_jit_fee_probe_state: JitFeeProbeState,
}

#[async_trait::async_trait]
impl<S> Actor for PaymentActor<S>
where
    S: NetworkActorStateStore
        + ChannelActorStateStore
        + NetworkGraphStateStore
        + GossipMessageStore
        + PreimageStore
        + InvoiceStore
        + Clone
        + Send
        + Sync
        + 'static,
{
    type Msg = PaymentActorMessage;
    type State = PaymentActorState;
    type Arguments = PaymentActorArguments;

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        args: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        let mut state = PaymentActorState::new(args);
        state.apply_jit_fee_probe_state(self.initial_jit_fee_probe_state);
        Ok(state)
    }

    async fn post_start(
        &self,
        myself: ActorRef<Self::Msg>,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        // Set up periodic status check for timeout detection
        myself.send_interval(PAYMENT_STATUS_CHECK_INTERVAL, || {
            PaymentActorMessage::CheckPaymentStatus
        });

        // Recover fulfillment proof before an old failure or retry is consumed.
        self.observe_tlc_preimages(state.session_key);
        let init_msg = state
            .init_command
            .take()
            .ok_or_else(|| Error::InternalError(anyhow::anyhow!("No init command provided")))?;
        myself.send_message(init_msg).map_err(Into::into)
    }

    async fn post_stop(
        &self,
        myself: ActorRef<Self::Msg>,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        debug!("Payment actor is stopped {:?}", myself.get_name());
        self.network
            .send_message(FiberActorMessage::Event(
                FiberActorEvent::PaymentActorStopped(
                    state.session_key,
                    myself.get_id(),
                    state.last_error_packet.clone(),
                    state.jit_fee_probe_state(),
                ),
            ))
            .map_err(Into::into)
    }

    async fn handle(
        &self,
        myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        #[cfg(feature = "metrics")]
        let start = crate::now_timestamp_as_millis_u64();
        #[cfg(feature = "metrics")]
        let name = format!("fiber.payment_actor.{}", message.as_ref());

        if let Err(err) = self.handle_command(myself, state, message).await {
            error!("Failed to handle payment actor command: {}", err);
        }

        #[cfg(feature = "metrics")]
        {
            let end = crate::now_timestamp_as_millis_u64();
            let elapsed = end - start;
            metrics::histogram!(name).record(elapsed as u32);
        }

        Ok(())
    }
}

impl<S> PaymentActor<S>
where
    S: NetworkActorStateStore
        + ChannelActorStateStore
        + NetworkGraphStateStore
        + GossipMessageStore
        + PreimageStore
        + InvoiceStore
        + Clone
        + Send
        + Sync
        + 'static,
{
    pub fn new(
        store: S,
        network_graph: Arc<RwLock<NetworkGraph<S>>>,
        network: FiberActorRef,
    ) -> Self {
        Self::new_with_jit_fee_probe_state(store, network_graph, network, Default::default())
    }

    pub fn new_with_jit_fee_probe_state(
        store: S,
        network_graph: Arc<RwLock<NetworkGraph<S>>>,
        network: FiberActorRef,
        initial_jit_fee_probe_state: JitFeeProbeState,
    ) -> Self {
        Self {
            store: store.clone(),
            network_graph,
            network,
            initial_jit_fee_probe_state,
        }
    }

    // We normally don't need to manually call this to update graph from store data,
    // because network actor will automatically update the graph when it receives
    // updates. But in some standalone tests, we may need to manually update the graph.
    async fn update_graph(&self) {
        let mut graph = self.network_graph.write().await;
        graph.load_from_store();
    }

    /// Spawn a blocking task to build route
    /// NOTE: build route is a CPU intensive task
    #[cfg(not(target_arch = "wasm32"))]
    async fn build_route_with_jit_meta(
        &self,
        amount: u128,
        amount_low_bound: Option<u128>,
        max_fee_amount: Option<u128>,
        request: SendPaymentState,
    ) -> Result<(Vec<PaymentHopData>, bool), PathFindError> {
        let network_graph = self.network_graph.clone();
        tokio::task::spawn_blocking(move || {
            let graph = network_graph.blocking_read();
            graph.build_route_with_jit_meta(amount, amount_low_bound, max_fee_amount, &request)
        })
        .await
        .map_err(|err| PathFindError::Other(format!("blocking task failed: {}", err)))?
    }

    /// NOTE: `spawn_blocking` is not supported on wasm, so this original implementation of `build_route` will be used on wasm
    #[cfg(target_arch = "wasm32")]
    async fn build_route_with_jit_meta(
        &self,
        amount: u128,
        amount_low_bound: Option<u128>,
        max_fee_amount: Option<u128>,
        request: SendPaymentState,
    ) -> Result<(Vec<PaymentHopData>, bool), PathFindError> {
        let network_graph = self.network_graph.clone();
        let graph = network_graph.read().await;
        graph.build_route_with_jit_meta(amount, amount_low_bound, max_fee_amount, &request)
    }

    #[instrument(
        skip(self, myself, state, command),
        fields(payment_hash = ?state.session_key.payment_hash, upstream_tlc_key = ?state.session_key.upstream_tlc_key)
    )]
    pub async fn handle_command(
        &self,
        myself: ActorRef<PaymentActorMessage>,
        state: &mut PaymentActorState,
        command: PaymentActorMessage,
    ) -> crate::Result<()> {
        let completion_actor = myself.clone();
        let previous_result = self
            .store
            .get_payment_session(state.session_key)
            .map(|session| session.effective_status(&self.store));
        self.observe_tlc_preimages(state.session_key);
        self.advance_payment_result(state);
        match command {
            PaymentActorMessage::TlcUpdated => {
                self.check_payment_final(myself, state);
                return Ok(());
            }
            PaymentActorMessage::SendPayment(payment_request, reply) => {
                let dry_run = payment_request.dry_run;
                match self
                    .on_send_payment(myself.clone(), state, payment_request)
                    .await
                {
                    Ok(payment) => {
                        let _ = reply.send(Ok(payment));
                        if dry_run {
                            // A dry run stores no payment session, so nothing is left to wait for.
                            myself.stop(Some("Dry run payment complete".to_string()));
                            return Ok(());
                        }
                    }
                    Err(e) => {
                        error!("Failed to send payment: {}", e.message);
                        let _ = reply.send(Err(e));

                        // An admission error can occur after another MPP shard was issued.
                        // Keep that work alive until its result is known.
                        self.advance_payment_result(state);
                        if self.store.get_payment_session(state.session_key).is_none() {
                            myself.stop(Some("Failed to send payment".to_string()));
                        }
                    }
                }
            }
            PaymentActorMessage::ResumeAfterClosedChannel(attempt_id) => {
                if state.attempts_with_retry_work.insert(attempt_id) {
                    let _ = self
                        .resume_payment_session(myself.clone(), state, Some(attempt_id), false)
                        .await;
                }
            }
            PaymentActorMessage::RetrySendPayment(attempt_id) => {
                let _ = self
                    .resume_payment_session(myself.clone(), state, attempt_id, false)
                    .await;
            }
            PaymentActorMessage::ScheduledRetry {
                attempt_id,
                is_resplit,
            } => {
                if is_resplit {
                    state.pending_resplit_retries = state.pending_resplit_retries.saturating_sub(1);
                }
                let _ = self
                    .resume_payment_session(myself.clone(), state, attempt_id, false)
                    .await;
            }
            PaymentActorMessage::RecoverFailedMpp(attempt_id) => {
                if attempt_id.is_some()
                    || self
                        .store
                        .get_payment_session(state.session_key)
                        .is_some_and(|session| can_recover_failed_mpp_part(&session, &self.store))
                {
                    let _ = self
                        .resume_payment_session(myself.clone(), state, attempt_id, true)
                        .await;
                }
            }
            PaymentActorMessage::CompleteClosedLocalAdd {
                channel_id,
                channel_outpoint,
                command,
                reply,
            } => {
                let result = self
                    .complete_closed_local_add(
                        myself.clone(),
                        state,
                        channel_id,
                        channel_outpoint,
                        &command,
                    )
                    .await;
                if result.is_ok() {
                    if let Some(id) = command.attempt_id {
                        state.pending_add_results.remove(&id);
                    }
                }
                let _ = reply.send(result);
            }
            PaymentActorMessage::OnAddTlcResultEvent {
                attempt_id,
                add_tlc_result,
            } => {
                self.handle_add_tlc_result_event(myself.clone(), state, attempt_id, add_tlc_result)
                    .await;
            }
            PaymentActorMessage::OnRemoveTlcEvent {
                attempt_id,
                reason,
                local_error,
                completion,
            } => {
                let was_success = self.store.get_persisted_payment_status(state.session_key)
                    == Some(PaymentStatus::Success);
                let result = self
                    .handle_remove_tlc_event(
                        state,
                        attempt_id,
                        reason.clone(),
                        local_error.as_ref(),
                        completion.as_ref(),
                    )
                    .await;
                match result {
                    Ok(retry) => {
                        if let Some(completion) = completion {
                            self.network
                                .send_message(FiberActorMessage::new_command(
                                    FiberActorCommand::OnChainTlcRemoveCompleted {
                                        downstream_channel_id: completion.channel_id,
                                        downstream_tlc_id: completion.tlc_id,
                                        completion: OnChainTlcRemoveCompletion::Payer,
                                        payment_hash: state.session_key.payment_hash,
                                        reason,
                                    },
                                ))
                                .expect(ASSUME_NETWORK_ACTOR_ALIVE);
                        }
                        if retry {
                            // Queue the channel acknowledgement before scheduling another try.
                            self.register_payment_retry(myself.clone(), state, attempt_id);
                        }
                    }
                    Err(err) => warn!("Failed to process TLC removal: {}", err),
                }
                if !was_success
                    && self.store.get_persisted_payment_status(state.session_key)
                        == Some(PaymentStatus::Success)
                {
                    self.network
                        .send_message(FiberActorMessage::new_event(
                            FiberActorEvent::PaymentSucceeded(state.session_key),
                        ))
                        .expect(ASSUME_NETWORK_ACTOR_ALIVE);
                }
            }
            PaymentActorMessage::ReconcileOnChainFulfill {
                attempt_id,
                payment_preimage,
                reply,
            } => {
                let result = self
                    .handle_reconcile_onchain_fulfill(state, attempt_id, payment_preimage)
                    .await
                    .map_err(|err| err.to_string());
                let _ = reply.send(result);
            }
            PaymentActorMessage::CheckPaymentStatus => {
                self.handle_check_payment_status(myself, state);
            }
            #[cfg(test)]
            PaymentActorMessage::TestPanic => panic!("test payment actor failure"),
        };
        self.observe_tlc_preimages(state.session_key);
        self.advance_payment_result(state);
        if previous_result == Some(PaymentStatus::Inflight) {
            if let Some(session) = self.store.get_payment_session(state.session_key) {
                if session.effective_status(&self.store) == PaymentStatus::Failed {
                    self.store.publish_payment_result(state.session_key);
                }
            }
        }
        self.check_payment_final(completion_actor, state);
        Ok(())
    }

    /// Handle periodic status check to detect stuck payments
    fn handle_check_payment_status(
        &self,
        myself: ActorRef<PaymentActorMessage>,
        state: &mut PaymentActorState,
    ) {
        self.check_payment_final(myself.clone(), state);
        let session_key = state.session_key;
        if let Some(session) = self.store.get_payment_session(session_key) {
            if session.effective_status(&self.store).is_final() {
                return;
            } else {
                // Payment is still not final, log the current status for debugging
                let active_attempts = session.active_attempts().len();
                let inflight_attempts = session.attempts().filter(|a| a.is_inflight()).count();
                let failed_attempts = session.attempts().filter(|a| a.is_failed()).count();
                let total_attempts = session.attempts_count();

                warn!(
                    "Payment {:?} is still not final after periodic check, maybe the channel is down. \
                    Status: {:?}, Active attempts: {}, Inflight: {}, Failed: {}, Total: {}, \
                    Retry count: {}, Last error: {:?}",
                    session_key,
                    session.status,
                    active_attempts,
                    inflight_attempts,
                    failed_attempts,
                    total_attempts,
                    state.retry_send_payment_count,
                    session.last_error
                );

                // Durable admissions still await AddTlcResult or closed-Add completion,
                // or an MPP resplit retry timer is already armed.
                if !state.pending_add_results.is_empty() || state.pending_resplit_retries > 0 {
                    return;
                }
                // The tlc may stuck due to the channel is down
                // we stop the actor, the actor will be resumed once tlc is processed
                myself.stop(Some(
                    "Payment is still not final, the tlc may stuck due to the channel is down"
                        .to_string(),
                ));
            }
        } else {
            error!(
                "Payment session not found during periodic check: {:?}",
                session_key
            );
            myself.stop(Some("Payment session not found".to_string()));
        }
    }

    /// Learn early fulfillment without completing the attempt's TLC lifecycle.
    fn observe_tlc_preimages(&self, session_key: PaymentSessionKey) {
        let payment_hash = session_key.payment_hash;
        let Some(mut session) = self.store.get_payment_session(session_key) else {
            return;
        };
        let was_success =
            self.store.get_persisted_payment_status(session_key) == Some(PaymentStatus::Success);
        let had_preimage = session.payment_preimage().is_some();
        if was_success && had_preimage {
            return;
        }
        let unobserved_attempts: Vec<_> = session
            .attempts()
            .filter(|attempt| !had_preimage && attempt.preimage.is_none())
            .cloned()
            .collect();
        for mut attempt in unobserved_attempts {
            let Some(outpoint) = attempt.first_hop_channel_outpoint() else {
                continue;
            };
            let Some(channel) = self.store.get_channel_state_by_outpoint(outpoint) else {
                continue;
            };
            let preimage = channel
                .tlc_state
                .offered_tlcs
                .tlcs
                .iter()
                .chain(channel.session.remove_effects.iter().map(|(tlc, _)| tlc))
                .find_map(|tlc| {
                    if tlc.session_key() != session_key
                        || tlc.attempt_id != Some(attempt.id)
                        || tlc.forwarding_tlc.is_some()
                    {
                        return None;
                    }
                    match &tlc.removed_reason {
                        Some(RemoveTlcReason::RemoveTlcFulfill(fulfill)) => {
                            Some(fulfill.payment_preimage)
                        }
                        _ => None,
                    }
                });
            if let Some(preimage) = preimage {
                if Hash256::from(session.request.hash_algorithm().hash(preimage)) == payment_hash {
                    attempt.preimage = Some(preimage);
                    self.store.insert_attempt(attempt.clone());
                    session.update_with_attempt(attempt);
                    break;
                }
            }
        }
        let learned_preimage = !had_preimage && session.payment_preimage().is_some();
        if session.status != PaymentStatus::Success || (was_success && !learned_preimage) {
            return;
        }
        session.set_success_status();
        self.store.insert_payment_session(session);
        self.network
            .send_message(FiberActorMessage::new_event(
                FiberActorEvent::PaymentSucceeded(session_key),
            ))
            .expect(ASSUME_NETWORK_ACTOR_ALIVE);
    }

    /// Persist a give-up decision without changing its meaning for retry admission.
    /// Effective public failure is derived separately from outstanding channel work.
    fn advance_payment_result(&self, state: &PaymentActorState) {
        let hash = state.session_key;
        let Some(mut session) = self.store.get_payment_session(hash) else {
            return;
        };
        if session.status == PaymentStatus::Success {
            return;
        }
        let persisted = self.store.get_persisted_payment_status(hash);
        if session.can_retry()
            && session.attempts_count() > 0
            && session.remain_amount() > 0
            && session.retry_times() >= session.try_limit
        {
            session.set_failed_status("Can not send payment with limited attempts");
        }
        if persisted != Some(session.status) && !session.is_dry_run() {
            self.store.insert_payment_session(session);
        }
    }

    fn check_payment_final(
        &self,
        myself: ActorRef<PaymentActorMessage>,
        state: &PaymentActorState,
    ) {
        let Some(session) = self.store.get_payment_session(state.session_key) else {
            error!("Can't find payment session");
            myself.stop(Some("Can't find payment session".to_string()));
            return;
        };
        if session.status.is_final()
            && state.pending_add_results.is_empty()
            && !session.has_pending_payment_work(&self.store)
        {
            self.store.clear_attempts_channel_index(state.session_key);
            myself.stop(Some(format!(
                "Payment complete with status {:?}",
                session.status
            )));
        }
    }

    async fn update_graph_with_tlc_fail(&self, network: &FiberActorRef, tlc_error_detail: &TlcErr) {
        let error_code = tlc_error_detail.error_code();
        // https://github.com/lightning/bolts/blob/master/04-onion-routing.md#rationale-6
        // we now still update the graph, maybe we need to remove it later?
        if error_code.is_update() {
            if let Some(TlcErrData::ChannelFailed {
                channel_update: Some(channel_update),
                ..
            }) = &tlc_error_detail.extra_data
            {
                network
                    .send_public_command(PublicNetworkCommand::BroadcastMessages(vec![
                        BroadcastMessageWithTimestamp::ChannelUpdate(channel_update.clone()),
                    ]))
                    .expect(ASSUME_NETWORK_MYSELF_ALIVE);
            }
        }
        match tlc_error_detail.error_code() {
            TlcErrorCode::PermanentChannelFailure
            | TlcErrorCode::ChannelDisabled
            | TlcErrorCode::UnknownNextPeer => {
                let channel_outpoint = tlc_error_detail
                    .error_channel_outpoint()
                    .expect("expect channel outpoint");
                let mut graph = self.network_graph.write().await;
                debug!("debug mark channel failed: {:?}", channel_outpoint);
                graph.mark_channel_failed(&channel_outpoint);
            }
            TlcErrorCode::PermanentNodeFailure => {
                let node_id = tlc_error_detail.error_node_id().expect("expect node id");
                let mut graph = self.network_graph.write().await;
                graph.mark_node_failed(node_id);
            }
            _ => {}
        }
    }

    async fn routing_stats(
        &self,
        state: &PaymentActorState,
        session: &PaymentSession,
    ) -> (Pubkey, GraphChannelStat) {
        let (source, mut stats) = {
            let graph = self.network_graph.read().await;
            let mut stats = GraphChannelStat::new(Some(graph.channel_stats()));
            stats.full_tlc_channels.clone_from(&state.full_tlc_channels);
            // A sibling's Add may still be queued. The shared graph starts tracking
            // it only after the Add succeeds, so reserve it locally until then.
            for part in session
                .attempts()
                .filter(|a| state.pending_add_results.contains(&a.id))
            {
                graph.reserve_attempt(&mut stats, part);
            }
            (graph.get_source_pubkey(), stats)
        };
        self.exclude_reserved_jit_channels(&mut stats, session.session_key());
        (source, stats)
    }

    async fn can_retry_full_channel(
        &self,
        state: &mut PaymentActorState,
        session: &PaymentSession,
        attempt: &Attempt,
        error: &TlcErr,
        hop: Option<usize>,
    ) -> bool {
        if error.error_code != TlcErrorCode::TlcNumberExceedLimit
            || session.is_payment_with_router()
            || !session.can_retry()
            || session.retry_times() >= session.try_limit
        {
            return false;
        }
        // Only exclude the reporting hop's own outgoing edge, not an arbitrary
        // channel named in an error packet or a hidden trampoline route.
        let Some([node, _]) = hop.and_then(|i| attempt.route.nodes.windows(2).nth(i)) else {
            return false;
        };
        if error.error_node_id() != Some(node.pubkey)
            || error.error_channel_outpoint().as_ref() != Some(&node.channel_outpoint)
        {
            return false;
        }
        state
            .full_tlc_channels
            .insert((node.pubkey, node.channel_outpoint.clone()));
        // Probe all shards waiting for a route together so they can't count the
        // same spare capacity twice. A reissued Add stays Retrying until its reply.
        let mut remaining = session.clone();
        remaining.cached_attempts.retain(|part| {
            part.id != attempt.id
                && (!part.is_retrying()
                    || state.pending_add_results.contains(&part.id)
                    || self.channel_owns_attempt(part))
        });
        let charge_open_fee = charge_jit_open_fee_on_route(&remaining, state);
        let probe_routing_fee = probe_jit_routing_fee_on_route(&remaining, state);
        let probe_routing_fee_at_cap = probe_jit_routing_fee_at_cap_on_route(&remaining, state);
        self.build_payment_routes_with_jit_meta(
            &mut remaining,
            state,
            charge_open_fee,
            probe_routing_fee,
            probe_routing_fee_at_cap,
        )
        .await
        .is_ok()
    }

    async fn resend_payment_attempt(
        &self,
        myself: ActorRef<PaymentActorMessage>,
        state: &mut PaymentActorState,
        session: &mut PaymentSession,
        attempt: &mut Attempt,
    ) -> Result<(), Error> {
        assert!(attempt.is_retrying());

        if attempt.last_error.as_ref().is_some_and(|e| !e.is_empty()) {
            let amount = session.retry_amount(attempt).ok_or_else(|| {
                Error::SendPaymentError(
                    "Retry payment amount overflows remaining amount".to_string(),
                )
            })?;
            // A trampoline retry keeps the original fee budget that pays the open fee.
            // Other retries use the fee still available to this attempt.
            let max_fee = if session.request.use_trampoline_routing() {
                session.request.max_fee_amount
            } else {
                session.retry_fee_amount(attempt)
            };
            let (source, channel_stats) = self.routing_stats(state, session).await;
            let mut payment_state =
                SendPaymentState::with_channel_stats(session.request.clone(), channel_stats);
            payment_state.charge_jit_open_fee = charge_jit_open_fee_on_route(session, state);
            payment_state.probe_jit_routing_fee = probe_jit_routing_fee_on_route(session, state);
            payment_state.probe_jit_routing_fee_at_cap =
                probe_jit_routing_fee_at_cap_on_route(session, state);
            let (mut hops, used_jit_fee_cap) = match self
                .build_route_with_jit_meta(amount, None, max_fee, payment_state)
                .await
            {
                Ok(res) => res,
                Err(e) => {
                    if matches!(
                        e,
                        PathFindError::NoPathFound | PathFindError::InsufficientBalance(_)
                    ) && session.request.trampoline_context.is_some()
                        && session.request.upstream_tlc_key.is_none()
                        && !session.allow_mpp()
                        && session.max_parts() <= 1
                        && !session.is_dry_run()
                    {
                        return Err(Error::NeedJitChannel);
                    }
                    return Err(Error::BuildPaymentRouteError(e));
                }
            };
            if used_jit_fee_cap {
                state.probe_jit_routing_fee = true;
                state.probe_jit_routing_fee_at_cap = true;
            }

            if let Some(trampoline) = &session.request.trampoline_context {
                if let Some(last_hop) = hops.last_mut() {
                    last_hop.set_trampoline_onion(trampoline.remaining_trampoline_onion.clone());
                }
                let mut retry_max_fee = max_fee;
                self.apply_trampoline_forwarding_fee(session, source, &hops, &mut retry_max_fee)
                    .await?;
                let route_fee = hops
                    .first()
                    .map(|hop| hop.amount.saturating_sub(amount))
                    .unwrap_or(0);
                if retry_max_fee.is_some_and(|rem| route_fee > rem) {
                    session.last_error_code = Some(TlcErrorCode::FeeInsufficient);
                    return Err(Error::SendPaymentError(
                        TlcErrorCode::FeeInsufficient.as_ref().to_string(),
                    ));
                }
            }

            check_trampoline_outgoing_tlc_expiry(session, &hops)?;
            attempt.update_route(hops);
        }

        self.send_attempt(myself, state, session, attempt).await?;
        Ok(())
    }

    fn exclude_reserved_jit_channels(
        &self,
        channel_stats: &mut GraphChannelStat,
        session_key: PaymentSessionKey,
    ) {
        let Some(saved) = self.store.get_jit_tracking() else {
            return;
        };
        for reservation in saved.reserved {
            if session_key.upstream_tlc_key.is_none()
                && reservation.payment_hash == session_key.payment_hash
            {
                continue;
            }
            let Some(outpoint) = self
                .store
                .get_channel_actor_state(&reservation.channel_id)
                .and_then(|channel| channel.get_funding_transaction_outpoint())
            else {
                continue;
            };
            channel_stats.block_channel(outpoint);
        }
    }

    #[cfg(test)]
    async fn build_payment_routes(
        &self,
        session: &mut PaymentSession,
        state: &PaymentActorState,
        charge_jit_open_fee: bool,
        probe_jit_routing_fee: bool,
        probe_jit_routing_fee_at_cap: bool,
    ) -> Result<Vec<Attempt>, Error> {
        self.build_payment_routes_with_jit_meta(
            session,
            state,
            charge_jit_open_fee,
            probe_jit_routing_fee,
            probe_jit_routing_fee_at_cap,
        )
        .await
        .map(|(attempts, _)| attempts)
    }

    async fn build_payment_routes_with_jit_meta(
        &self,
        session: &mut PaymentSession,
        state: &PaymentActorState,
        charge_jit_open_fee: bool,
        probe_jit_routing_fee: bool,
        probe_jit_routing_fee_at_cap: bool,
    ) -> Result<(Vec<Attempt>, bool), Error> {
        let mut any_used_jit_fee_cap = false;
        let (source, mut channel_stats) = self.routing_stats(state, session).await;
        let active_parts = session.attempts().filter(|a| a.is_active()).count();
        let is_self_pay = source == session.request.target_pubkey;
        let mut remain_amount = session.remain_amount();
        let mut max_fee = session.remain_fee_amount();
        let mut result = vec![];

        if remain_amount == 0 {
            let error = format!("Send amount {} is not expected to be 0", remain_amount);
            return Err(Error::SendPaymentError(error));
        }

        let amount_low_bound = Some(1);
        // Derive the next id from the highest retained id: a retried session can
        // keep settled attempts, so ids may not be contiguous and `attempts_count`
        // could collide with an existing settled attempt.
        let mut attempt_id = session
            .attempts()
            .map(|attempt| attempt.id)
            .max()
            .unwrap_or(0);
        let mut target_amount = remain_amount;
        let mut single_path_max = None;
        let mut iteration = 0_u64;

        if session.max_parts() > 1 && !is_self_pay {
            let path_max = {
                let graph = self.network_graph.read().await;
                let mut payment_state = SendPaymentState::with_channel_stats(
                    session.request.clone(),
                    channel_stats.clone(),
                );
                payment_state.charge_jit_open_fee = charge_jit_open_fee;
                payment_state.probe_jit_routing_fee = probe_jit_routing_fee;
                payment_state.probe_jit_routing_fee_at_cap = probe_jit_routing_fee_at_cap;
                graph.find_path_max_capacity(&payment_state)?
            };
            if path_max
                .checked_mul(session.max_parts() as u128)
                .ok_or_else(|| {
                    Error::SendPaymentError("MPP path capacity calculation overflows".to_string())
                })?
                < remain_amount
            {
                let error = MPP_INSUFFICIENT_ROUTES.to_string();
                return Err(Error::SendPaymentError(error));
            }
            single_path_max = Some(path_max);
        }

        let max_new_parts = session
            .max_parts()
            .checked_sub(active_parts)
            .ok_or_else(|| {
                Error::SendPaymentError("active payment parts exceed max_parts".to_string())
            })?;
        while (result.len() < max_new_parts) && remain_amount > 0 {
            iteration = iteration.checked_add(1).ok_or_else(|| {
                Error::SendPaymentError("route build iteration overflows".to_string())
            })?;

            debug!(
                "build route iteration {}, target_amount: {} amount_low_bound: {:?} remain_amount: {}, max_parts: {}, max_fee: {:?}",
                iteration,
                target_amount,
                amount_low_bound,
                remain_amount,
                session.max_parts(),
                max_fee,
            );
            let mut payment_state = SendPaymentState::with_channel_stats(
                session.request.clone(),
                channel_stats.clone(),
            );
            payment_state.charge_jit_open_fee = charge_jit_open_fee;
            payment_state.probe_jit_routing_fee = probe_jit_routing_fee;
            payment_state.probe_jit_routing_fee_at_cap = probe_jit_routing_fee_at_cap;
            let build_route_result = self
                .build_route_with_jit_meta(target_amount, amount_low_bound, max_fee, payment_state)
                .await;

            match build_route_result {
                Err(e) => {
                    error!("build_payment_routes failed to build route: {}", e);
                    // No channel exists yet, so a fundable JIT payment looks like
                    // insufficient balance until the open. The network actor opens
                    // only when the receiver is registered for this asset. Hosted
                    // buffered trampoline deliveries carry `upstream_tlc_key` and
                    // must return the route error directly instead of triggering
                    // JIT channel opening.
                    if matches!(
                        e,
                        PathFindError::NoPathFound | PathFindError::InsufficientBalance(_)
                    ) && session.request.trampoline_context.is_some()
                        && session.request.upstream_tlc_key.is_none()
                        && !session.allow_mpp()
                        && session.max_parts() <= 1
                        && !session.is_dry_run()
                    {
                        return Err(Error::NeedJitChannel);
                    }
                    return Err(Error::BuildPaymentRouteError(e));
                }
                Ok((mut hops, used_jit_fee_cap)) => {
                    any_used_jit_fee_cap |= used_jit_fee_cap;
                    assert_ne!(hops[0].funding_tx_hash, Hash256::default());

                    // Embed trampoline onion in the last hop if available
                    // This is needed both for actual payments and dry_run to get correct fee calculations
                    if let Some(trampoline) = &session.request.trampoline_context {
                        if let Some(last_hop) = hops.last_mut() {
                            last_hop.set_trampoline_onion(
                                trampoline.remaining_trampoline_onion.clone(),
                            );
                        }
                        self.apply_trampoline_forwarding_fee(session, source, &hops, &mut max_fee)
                            .await?;
                    }

                    check_trampoline_outgoing_tlc_expiry(session, &hops)?;

                    let new_attempt_id = if session.is_dry_run() {
                        0
                    } else {
                        attempt_id = attempt_id.checked_add(1).ok_or_else(|| {
                            Error::SendPaymentError("attempt id overflows".to_string())
                        })?;
                        attempt_id
                    };

                    let attempt = session.new_attempt(
                        new_attempt_id,
                        source,
                        session.request.target_pubkey,
                        hops,
                    );

                    let session_route = &attempt.route;
                    self.network_graph
                        .read()
                        .await
                        .reserve_attempt(&mut channel_stats, &attempt);
                    let current_amount = session_route.receiver_amount();
                    if session.request.use_trampoline_routing() {
                        remain_amount =
                            remain_amount.checked_sub(target_amount).ok_or_else(|| {
                                Error::SendPaymentError(
                                    "Trampoline route amount exceeds remaining amount".to_string(),
                                )
                            })?;
                    } else {
                        remain_amount =
                            remain_amount.checked_sub(current_amount).ok_or_else(|| {
                                Error::SendPaymentError(
                                    "Route amount exceeds remaining amount".to_string(),
                                )
                            })?;
                    }
                    target_amount = if let Some(single) = single_path_max {
                        single.min(remain_amount)
                    } else {
                        remain_amount
                    };
                    if let Some(fee) = max_fee {
                        max_fee = Some(fee.checked_sub(session_route.fee()).ok_or_else(|| {
                            Error::SendPaymentError(
                                "max_fee_amount is too low for selected route".to_string(),
                            )
                        })?);
                    }
                    result.push(attempt);
                    let remaining_slots = session
                        .max_parts()
                        .checked_sub(result.len())
                        .ok_or_else(|| {
                            Error::SendPaymentError(
                                "built payment parts exceed max_parts".to_string(),
                            )
                        })?;
                    let max_remaining_amount = current_amount
                        .checked_mul(remaining_slots as u128)
                        .ok_or_else(|| {
                            Error::SendPaymentError(
                                "MPP remaining amount calculation overflows".to_string(),
                            )
                        })?;
                    if remain_amount > 0 && remain_amount > max_remaining_amount {
                        break;
                    }
                }
            };
        }

        if remain_amount > 0 {
            let error = MPP_INSUFFICIENT_ROUTES.to_string();
            return Err(Error::SendPaymentError(error));
        }

        Ok((result, any_used_jit_fee_cap))
    }

    async fn apply_trampoline_forwarding_fee(
        &self,
        session: &mut PaymentSession,
        source: Pubkey,
        hops: &[PaymentHopData],
        max_fee: &mut Option<u128>,
    ) -> Result<(), Error> {
        if session.request.trampoline_context.is_none() {
            return Ok(());
        }

        let first_hop = hops.first().ok_or_else(|| {
            Error::SendPaymentError("Trampoline forwarding requires at least one hop".to_string())
        })?;
        let channel_outpoint = OutPoint::new(first_hop.funding_tx_hash.into(), 0);
        let fee_rate = {
            let graph = self.network_graph.read().await;
            let (Some(_info), Some(update)) =
                graph.get_outbound_channel_info_and_update(&channel_outpoint, source)
            else {
                return Err(Error::SendPaymentError(
                    "get outbound info failed".to_string(),
                ));
            };
            update.fee_rate
        };

        let local_fee =
            calculate_tlc_forward_fee(first_hop.amount, fee_rate as u128).map_err(|err| {
                Error::SendPaymentError(format!(
                    "Trampoline forwarding fee calculation failed: {:?}",
                    err
                ))
            })?;

        let cur_max_fee = max_fee.ok_or_else(|| {
            Error::SendPaymentError("Trampoline forwarding requires max_fee_amount".to_string())
        })?;
        if cur_max_fee < local_fee {
            session.last_error_code = Some(TlcErrorCode::FeeInsufficient);
            error!(
                "not enough fee budget for trampoline forwarding: budget {}, required {}",
                cur_max_fee, local_fee
            );
            return Err(Error::SendPaymentError(
                TlcErrorCode::FeeInsufficient.as_ref().to_string(),
            ));
        }
        *max_fee = Some(cur_max_fee.checked_sub(local_fee).ok_or_else(|| {
            Error::SendPaymentError("Trampoline forwarding fee insufficient".to_string())
        })?);
        Ok(())
    }

    async fn send_payment_onion_packet(
        &self,
        session: &mut PaymentSession,
        attempt: &mut Attempt,
    ) -> Result<(), Error> {
        check_trampoline_outgoing_tlc_expiry(session, &attempt.route_hops)?;

        assert_ne!(attempt.route_hops[0].funding_tx_hash, Hash256::default());

        let peeled_onion_packet = match PeeledPaymentOnionPacket::create_with_session_key_fn(
            || Privkey::from_slice(KeyPair::generate_random_key().as_ref()),
            attempt.route_hops.clone(),
            Some(attempt.hash.as_ref().to_vec()),
            &Secp256k1::signing_only(),
        ) {
            Ok((packet, session_key)) => {
                attempt.session_key.copy_from_slice(session_key.as_ref());
                packet
            }
            Err(e) => {
                let err = format!(
                    "Failed to create onion packet: {:?}, error: {:?}",
                    attempt.hash, e
                );
                self.set_attempt_fail_with_error(session, attempt, None, &err, false);
                return Err(Error::FirstHopError(err, false));
            }
        };

        if !session.is_dry_run() {
            self.store.insert_attempt(attempt.clone());
        }

        // A timeout cannot cancel a channel Add already queued for admission.
        match ractor::call!(self.network, |tx| {
            FiberActorMessage::new_command(FiberActorCommand::SendPaymentOnionPacket(
                SendOnionPacketCommand {
                    peeled_onion_packet,
                    previous_tlc: None,
                    upstream_tlc_key: attempt.upstream_tlc_key,
                    payment_hash: attempt.payment_hash,
                    attempt_id: Some(attempt.id),
                },
                tx,
            ))
        })
        .map_err(|err| Error::PaymentAdmissionInterrupted(err.to_string()))?
        {
            Err(error_detail) => {
                self.update_graph_with_tlc_fail(&self.network, &error_detail)
                    .await;
                let need_to_retry = self.network_graph.write().await.record_attempt_fail(
                    attempt,
                    error_detail.clone(),
                    true,
                );
                let err = format!(
                    "Failed to send onion packet with error {}",
                    error_detail.error_code_as_str()
                );
                self.set_attempt_fail_with_error(
                    session,
                    attempt,
                    Some(error_detail.error_code),
                    &err,
                    need_to_retry,
                );
                return Err(Error::FirstHopError(err, need_to_retry));
            }
            Ok(_) => {
                return Ok(());
            }
        }
    }

    fn set_payment_fail_with_error(
        &self,
        session: &mut PaymentSession,
        error: &str,
        error_code: Option<TlcErrorCode>,
    ) {
        if session.status == PaymentStatus::Success {
            return;
        }
        // Failed is the existing durable give-up decision. Public observers
        // receive effective_status(), which stays Inflight until issued work ends.
        session.set_failed_status(error);
        if error_code.is_some() {
            session.last_error_code = error_code;
        }
        if !session.is_dry_run() {
            self.store.insert_payment_session(session.clone());
        }
    }

    /// Route errors are classified only when the session actually gives up.
    /// Replace any code from an earlier attempt, so a stale temporary failure
    /// cannot make an invalid route look retryable to a hosted LSP delivery.
    fn update_route_failure_code(
        session: &mut PaymentSession,
        error: &Error,
    ) -> Option<TlcErrorCode> {
        let path_error = match error {
            Error::BuildPaymentRouteError(error) | Error::NetworkGraphError(error) => error,
            _ => return None,
        };
        let code = (session.request.trampoline_context.is_some()
            && matches!(path_error, PathFindError::NoPathFound))
        .then_some(TlcErrorCode::TemporaryNodeFailure);
        session.last_error_code = code;
        code
    }

    fn remain_amount_after_attempt_failure(
        session: &PaymentSession,
        failed_attempt_id: u64,
    ) -> u128 {
        let active_amount = session
            .active_attempts()
            .into_iter()
            .filter(|a| a.id != failed_attempt_id)
            .map(|a| a.route.receiver_amount())
            .sum::<u128>();
        session.request.amount.saturating_sub(active_amount)
    }

    fn can_resplit_mpp_after_failure(
        session: &PaymentSession,
        failed_attempt_id: u64,
        need_to_retry: bool,
    ) -> bool {
        session.allow_mpp()
            && need_to_retry
            && !session.status.is_final()
            && Self::remain_amount_after_attempt_failure(session, failed_attempt_id) > 0
            && session.retry_times() < session.try_limit
    }

    fn is_terminal_attempt_failure(
        session: &PaymentSession,
        attempt: &Attempt,
        need_to_retry: bool,
    ) -> bool {
        if session.status.is_final() {
            return false;
        }
        if !need_to_retry {
            return true;
        }
        if !attempt.is_failed() {
            return false;
        }
        if !session.allow_mpp() {
            return true;
        }
        Self::remain_amount_after_attempt_failure(session, attempt.id) > 0
            && session.retry_times() >= session.try_limit
    }

    fn decode_remove_tlc_fail(
        &self,
        attempt: &Attempt,
        reason: &TlcErrPacket,
        local_error: Option<&TlcErr>,
        emit_debug_event: bool,
    ) -> (TlcErr, Option<usize>) {
        if let Some(local_error) = local_error {
            (local_error.clone(), None)
        } else {
            match reason.decode(&attempt.session_key, attempt.hops_public_keys()) {
                Some(decoded)
                    if decoded.hop_index.saturating_add(1) < attempt.route.nodes.len() =>
                {
                    (decoded.error, Some(decoded.hop_index + 1))
                }
                _ => {
                    if emit_debug_event {
                        debug_event!(self.network, "InvalidOnionError");
                    }
                    (TlcErr::new(TlcErrorCode::InvalidOnionError), None)
                }
            }
        }
    }

    fn is_remove_tlc_fail_retryable(
        session: &PaymentSession,
        attempt: &Attempt,
        tlc_error: TlcErr,
        route_index: Option<usize>,
    ) -> bool {
        if session.is_payment_with_router() {
            return false;
        }
        let is_trampoline = session.request.use_trampoline_routing()
            || session.request.trampoline_context.is_some();
        let mut internal_result = InternalResult::default();
        if let Some(route_index) = route_index {
            internal_result.record_payment_fail_at_hop_with_trampoline(
                &attempt.route.nodes,
                route_index,
                tlc_error,
                is_trampoline,
            )
        } else {
            internal_result.record_payment_fail(&attempt.route.nodes, tlc_error)
        }
    }

    fn set_attempt_fail_with_error(
        &self,
        session: &mut PaymentSession,
        attempt: &mut Attempt,
        error_code: Option<TlcErrorCode>,
        error: &str,
        retryable: bool,
    ) {
        let should_retry = retryable && session.can_retry();
        attempt.set_failed_status(error, should_retry);
        // Only an MPP session with remaining `session.try_limit` budget can spawn/re-split new
        // attempts after a single attempt exhausts `attempt.try_limit` on a retryable failure.
        // Keep this condition strictly symmetric with `handle_add_tlc_result_event` and
        // `handle_remove_tlc_event` so non-MPP, non-retryable, or exhausted sessions always
        // persist `Failed` with `last_error` / `last_error_code` before updating the attempt.
        // `effective_status()` still reports `Inflight` while sibling channel work is live, and
        // `calc_payment_status()` still resolves to `Success` if a sibling fulfills.
        let terminal_session = Self::is_terminal_attempt_failure(session, attempt, retryable);
        // Persist the terminal session decision before updating the attempt so a crash between
        // writes cannot restore a terminal failure as `Created` with 0 active attempts.
        if terminal_session {
            self.set_payment_fail_with_error(session, error, error_code);
        }
        if !session.is_dry_run() {
            self.store.insert_attempt(attempt.clone());
        }
    }

    fn channel_owns_attempt(&self, attempt: &Attempt) -> bool {
        let Some(channel_outpoint) = attempt.first_hop_channel_outpoint() else {
            return false;
        };
        self.store
            .get_channel_state_by_outpoint(channel_outpoint)
            .is_some_and(|channel_state| {
                let owns_update = if attempt.is_retrying()
                    && matches!(channel_state.state, fiber_types::ChannelState::Closed(_))
                {
                    channel_state.tlc_state.all_tlcs().any(|tlc| {
                        !tlc.applied_flags
                            .contains(fiber_types::AppliedFlags::REMOVE)
                            && tlc.session_key() == attempt.session_key()
                            && tlc.attempt_id == Some(attempt.id)
                    })
                } else {
                    channel_state.owns_payment_attempt(attempt)
                };
                owns_update
                    || channel_state
                        .session
                        .remove_effects
                        .iter()
                        .any(|(tlc, execution)| {
                            tlc.session_key() == attempt.session_key()
                                && tlc.attempt_id == Some(attempt.id)
                                && (attempt.status == AttemptStatus::Created
                                    || execution.is_none_or(|number| number == attempt.tried_times))
                        })
            })
    }

    async fn send_attempt(
        &self,
        myself: ActorRef<PaymentActorMessage>,
        state: &mut PaymentActorState,
        session: &mut PaymentSession,
        attempt: &mut Attempt,
    ) -> Result<(), Error> {
        if let Err(err) = self.send_payment_onion_packet(session, attempt).await {
            if matches!(err, Error::PaymentAdmissionInterrupted(_)) {
                // Losing a reply does not prove that the channel rejected the Add.
                // Preserve the attempt for channel/restart recovery, without resending.
                myself.stop(Some(err.to_string()));
                return Err(err);
            }
            let need_retry = matches!(err, Error::FirstHopError(_, true));
            if need_retry {
                debug!("Retrying payment attempt due to first hop error: {:?}", err);
                self.register_payment_retry(myself, state, Some(attempt.id));
                return Ok(());
            } else {
                self.set_attempt_fail_with_error(session, attempt, None, &err.to_string(), false);
                return Err(err);
            }
        }
        state.pending_add_results.insert(attempt.id);
        Ok(())
    }

    /// Resume the payment session
    async fn resume_payment_session(
        &self,
        myself: ActorRef<PaymentActorMessage>,
        state: &mut PaymentActorState,
        attempt_id: Option<u64>,
        defer_unavailable_route: bool,
    ) -> Result<(), Error> {
        let session_key = state.session_key;

        self.update_graph().await;
        let Some(mut session) = self.store.get_payment_session(session_key) else {
            return Err(Error::InvalidParameter(session_key.to_string()));
        };

        if !session.can_retry() {
            return Ok(());
        }

        if self
            .retry_payment_attempt(myself.clone(), state, &mut session, attempt_id)
            .await?
        {
            return Ok(());
        }

        if !self.payment_need_more_retry(&mut session)? {
            return Ok(());
        }

        // here we begin to create attempts and routes for the payment session,
        // it depends on the path finding algorithm to create how many of attempts,
        // if a payment can not be met in the network graph, an build path error will be returned
        // and no attempts be stored in the payment session and db.
        let charge_open_fee = charge_jit_open_fee_on_route(&session, state);
        let probe_routing_fee = probe_jit_routing_fee_on_route(&session, state);
        let probe_routing_fee_at_cap = probe_jit_routing_fee_at_cap_on_route(&session, state);
        let (mut attempts, used_jit_fee_cap) = match self
            .build_payment_routes_with_jit_meta(
                &mut session,
                state,
                charge_open_fee,
                probe_routing_fee,
                probe_routing_fee_at_cap,
            )
            .await
        {
            Ok(res) => res,
            Err(Error::NeedJitChannel) => {
                self.network
                    .send_message(FiberActorMessage::new_command(
                        FiberActorCommand::MaybeOpenJitChannel(
                            session.payment_hash(),
                            session.request.target_pubkey,
                        ),
                    ))
                    .expect(ASSUME_NETWORK_ACTOR_ALIVE);
                return Ok(());
            }
            Err(error) => {
                let unavailable_route = defer_unavailable_route
                    && match &error {
                        Error::BuildPaymentRouteError(path) | Error::NetworkGraphError(path) => {
                            matches!(
                                path,
                                PathFindError::NoPathFound
                                    | PathFindError::UnknownNode(_)
                                    | PathFindError::InsufficientBalance(_)
                                    | PathFindError::TlcMinValue(_)
                            )
                        }
                        Error::SendPaymentError(message) => message == MPP_INSUFFICIENT_ROUTES,
                        _ => false,
                    };
                if unavailable_route {
                    // A different channel may become usable later. Do not turn the
                    // persisted retry budget into a terminal failure on an unrelated Up.
                    debug!("Deferring MPP recovery until a route is available: {error}");
                    return Ok(());
                }
                let code = Self::update_route_failure_code(&mut session, &error);
                self.set_payment_fail_with_error(&mut session, &error.to_string(), code);
                return Err(error);
            }
        };
        if used_jit_fee_cap {
            state.probe_jit_routing_fee = true;
            state.probe_jit_routing_fee_at_cap = true;
        }

        for attempt in attempts.iter_mut() {
            // A dispatch error can end this loop. Later planned shards must not
            // count as active work when deciding how to handle that error.
            session.append_attempt(attempt.clone());
            self.send_attempt(myself.clone(), state, &mut session, attempt)
                .await?;
        }

        if let Ok(true) = self.payment_need_more_retry(&mut session) {
            self.register_payment_retry(myself, state, None);
        }

        Ok(())
    }

    async fn retry_payment_attempt(
        &self,
        myself: ActorRef<PaymentActorMessage>,
        state: &mut PaymentActorState,
        session: &mut PaymentSession,
        attempt_id: Option<u64>,
    ) -> Result<bool, Error> {
        if !session.can_retry() {
            return Ok(false);
        }
        let Some(attempt_id) = attempt_id else {
            let orphan_created: Vec<u64> = session
                .attempts()
                .filter(|attempt| attempt.status == AttemptStatus::Created)
                .map(|attempt| attempt.id)
                .collect();
            for attempt_id in orphan_created {
                if state.pending_add_results.contains(&attempt_id) {
                    continue;
                }
                let Some(mut attempt) = self.store.get_attempt(session.session_key(), attempt_id)
                else {
                    continue;
                };
                if attempt.status != AttemptStatus::Created || self.channel_owns_attempt(&attempt) {
                    continue;
                }
                state.attempts_with_retry_work.insert(attempt_id);
                self.send_attempt(myself.clone(), state, session, &mut attempt)
                    .await?;
            }
            return Ok(false);
        };
        if state.pending_add_results.contains(&attempt_id) {
            return Ok(false);
        }
        state.attempts_with_retry_work.insert(attempt_id);

        match self.store.get_attempt(session.session_key(), attempt_id) {
            Some(mut attempt) if attempt.is_retrying() => {
                if self.channel_owns_attempt(&attempt) {
                    return Ok(false);
                }
                match self
                    .resend_payment_attempt(myself, state, session, &mut attempt)
                    .await
                {
                    // An interrupted admission still owns its dispatch budget. Do not
                    // fail this attempt or allocate replacement MPP parts for it.
                    Err(err @ Error::PaymentAdmissionInterrupted(_)) => return Err(err),
                    Err(Error::NeedJitChannel) => {
                        attempt.set_failed_status("Need JIT channel", false);
                        self.store.insert_attempt(attempt);
                        self.network
                            .send_message(FiberActorMessage::new_command(
                                FiberActorCommand::MaybeOpenJitChannel(
                                    session.payment_hash(),
                                    session.request.target_pubkey,
                                ),
                            ))
                            .expect(ASSUME_NETWORK_ACTOR_ALIVE);
                        return Ok(true);
                    }
                    Err(err) if session.allow_mpp() => {
                        // usually `resend_payment_route` will only try build a route with same amount,
                        // because most of the time, resend payment caused by the first hop
                        // error with WaitingTlcAck, if resend failed we should try more attempts in MPP,
                        // so we may create more attempts with different split amounts
                        attempt.set_failed_status(&err.to_string(), false);
                        self.store.insert_attempt(attempt);
                    }
                    Err(err) => {
                        let code = Self::update_route_failure_code(session, &err);
                        self.set_attempt_fail_with_error(
                            session,
                            &mut attempt,
                            code,
                            &err.to_string(),
                            false,
                        );
                        return Err(err);
                    }
                    _ => {}
                }
            }
            Some(mut attempt) if attempt.status == AttemptStatus::Created => {
                if self.channel_owns_attempt(&attempt) {
                    debug!(
                        payment_hash = ?session.payment_hash(),
                        attempt_id = attempt.id,
                        "Skipping channel-owned Created payment attempt"
                    );
                } else {
                    warn!(
                        payment_hash = ?session.payment_hash(),
                        attempt_id = attempt.id,
                        "Retrying orphan Created payment attempt"
                    );
                    self.send_attempt(myself, state, session, &mut attempt)
                        .await?;
                }
            }
            Some(_) => {
                // no retry for non-retryable attempts
            }
            None => {
                return Err(Error::InvalidParameter(format!(
                    "Attempt with id {:?} not found for payment hash: {:?}",
                    attempt_id,
                    session.payment_hash()
                )));
            }
        }

        Ok(false)
    }

    fn get_payment_session_with_attempt(
        &self,
        session_key: PaymentSessionKey,
        attempt_id: Option<u64>,
    ) -> (Option<PaymentSession>, Option<Attempt>) {
        let payment_session = self.store.get_payment_session(session_key);
        let attempt =
            attempt_id.and_then(|attempt_id| self.store.get_attempt(session_key, attempt_id));

        (payment_session, attempt)
    }

    async fn complete_closed_local_add(
        &self,
        myself: ActorRef<PaymentActorMessage>,
        state: &mut PaymentActorState,
        channel_id: Hash256,
        channel_outpoint: OutPoint,
        command: &fiber_types::AddTlcCommand,
    ) -> Result<(), String> {
        let attempt_id = command.attempt_id.ok_or("Closed Add has no attempt ID")?;
        if command.session_key() != state.session_key {
            return Err("Closed Add payment identity mismatch".to_owned());
        }
        let (Some(session), Some(attempt)) =
            self.get_payment_session_with_attempt(state.session_key, Some(attempt_id))
        else {
            return Err("Closed Add payment or attempt not found".to_owned());
        };
        if !attempt.first_hop_channel_outpoint_eq(&channel_outpoint) {
            return Ok(());
        }
        if matches!(
            attempt.status,
            AttemptStatus::Created
                | AttemptStatus::Retrying
                | AttemptStatus::Inflight
                | AttemptStatus::Failed
        ) {
            let packet = command
                .onion_packet
                .clone()
                .ok_or("Closed Add has no execution packet")?
                .into_sphinx_onion_packet()
                .map_err(|e| e.to_string())?;
            let key = secp256k1::SecretKey::from_byte_array(&attempt.session_key)
                .map_err(|e| e.to_string())?;
            // A retry gets a new onion key, so an old queued command cannot fail the new execution.
            if packet.public_key != key.public_key(&Secp256k1::signing_only()) {
                return Ok(());
            }
            if state.processed_closed_adds.insert((channel_id, attempt_id)) {
                let local_node = self.network_graph.read().await.get_source_pubkey();
                let failure = TlcErr::new_channel_fail(
                    TlcErrorCode::PermanentChannelFailure,
                    local_node,
                    channel_outpoint,
                    None,
                );
                if matches!(
                    attempt.status,
                    AttemptStatus::Created | AttemptStatus::Inflight
                ) || session.status == PaymentStatus::Success
                {
                    self.handle_add_tlc_result_event(
                        myself,
                        state,
                        Some(attempt_id),
                        Err((
                            ProcessingChannelError::InvalidState(
                                "Channel closed before AddTlc execution".to_owned(),
                            ),
                            failure,
                        )),
                    )
                    .await;
                } else if attempt.is_retrying() && session.can_retry() {
                    // Retrying is already a durable failed outcome; re-arm it without counting failure twice.
                    self.update_graph_with_tlc_fail(&self.network, &failure)
                        .await;
                    self.register_payment_retry(myself, state, Some(attempt_id));
                } else if attempt.is_failed() && can_recover_failed_mpp_session(&session) {
                    // Failed MPP shard is already durable; mark the closed channel failed on the
                    // fresh graph. Once the closed channel persists the drained operation and emits
                    // `PaymentTlcUpdated`, `FiberActor` registers and triggers deferred MPP recovery.
                    self.update_graph_with_tlc_fail(&self.network, &failure)
                        .await;
                }
            }
        }
        let session = self
            .store
            .get_payment_session(state.session_key)
            .ok_or("Closed Add payment disappeared")?;
        let current = self
            .store
            .get_attempt(state.session_key, attempt_id)
            .ok_or("Closed Add attempt disappeared")?;
        if matches!(
            current.status,
            AttemptStatus::Created | AttemptStatus::Inflight
        ) {
            return Err("Closed Add outcome is not persisted".to_owned());
        }
        if !session.is_dry_run() {
            self.store.insert_payment_session(session.clone());
            if session.status.is_final() {
                self.store.clear_attempts_channel_index(state.session_key);
            }
        }
        Ok(())
    }

    async fn handle_add_tlc_result_event(
        &self,
        myself: ActorRef<PaymentActorMessage>,
        state: &mut PaymentActorState,
        attempt_id: Option<u64>,
        add_tlc_result: Result<(Hash256, u64), (ProcessingChannelError, TlcErr)>,
    ) {
        if !matches!(
            add_tlc_result,
            Err((ProcessingChannelError::WaitingTlcAck, _))
        ) {
            if let Some(id) = attempt_id {
                state.pending_add_results.remove(&id);
            }
        }
        let session_key = state.session_key;
        let (Some(mut session), Some(mut attempt)) =
            self.get_payment_session_with_attempt(session_key, attempt_id)
        else {
            warn!(
                "Payment session not found: {:?} attempt_id: {:?}",
                session_key, attempt_id
            );
            return;
        };

        if attempt.status.is_final() {
            return;
        }
        match add_tlc_result {
            Ok(_) => {
                attempt.set_inflight_status();
                self.network_graph
                    .write()
                    .await
                    .track_attempt_router(&attempt);
                self.store.insert_attempt(attempt);
            }
            Err((ProcessingChannelError::WaitingTlcAck, _)) => {
                // do nothing
            }
            Err((error, tlc_err)) => {
                self.update_graph_with_tlc_fail(&self.network, &tlc_err)
                    .await;
                let need_to_retry = self.network_graph.write().await.record_attempt_fail(
                    &attempt,
                    tlc_err.clone(),
                    true,
                );
                let need_to_retry = need_to_retry
                    || self
                        .can_retry_full_channel(state, &session, &attempt, &tlc_err, Some(0))
                        .await;
                self.set_attempt_fail_with_error(
                    &mut session,
                    &mut attempt,
                    Some(tlc_err.error_code),
                    &error.to_string(),
                    need_to_retry,
                );

                if attempt.is_retrying() {
                    self.register_payment_retry(myself.clone(), state, Some(attempt.id));
                } else if Self::can_resplit_mpp_after_failure(&session, attempt.id, need_to_retry) {
                    self.register_payment_retry(myself.clone(), state, None);
                }
            }
        }
    }

    pub(super) async fn handle_remove_tlc_event(
        &self,
        state: &mut PaymentActorState,
        attempt_id: Option<u64>,
        reason: RemoveTlcReason,
        local_error: Option<&TlcErr>,
        completion: Option<&PaymentTlcRemoveContext>,
    ) -> Result<bool, String> {
        let session_key = state.session_key;
        let (Some(mut session), Some(mut attempt)) =
            self.get_payment_session_with_attempt(session_key, attempt_id)
        else {
            error!(
                "Payment session or attempt not found for payment hash: {:?}, attempt id: {:?}",
                session_key, attempt_id
            );
            return Err("Payment session or attempt missing for TLC removal".to_string());
        };

        let mut already_processed = false;
        if let Some(completion) = completion {
            if !attempt.first_hop_channel_outpoint_eq(&completion.channel_outpoint) {
                return Ok(false);
            }
            if attempt.is_success() {
                // The attempt and aggregate session are separate writes. Recovery
                // can repeat delivery after the attempt write but before the session
                // write; repair the aggregate before acknowledging the source outbox.
                session.update_with_attempt(attempt);
                if !session.is_dry_run() {
                    self.store.insert_payment_session(session.clone());
                    if session.status.is_final() {
                        self.store.clear_attempts_channel_index(session_key);
                    }
                }
                return Ok(false);
            }
            let same_execution = attempt.tried_times == completion.tried_times;
            let just_retried = attempt.is_retrying()
                && attempt.tried_times == completion.tried_times.saturating_add(1);
            if !same_execution && !just_retried {
                return Ok(false);
            }
            // Duplicates must not increment retry counts, release route usage twice, or
            // fail the next execution of this attempt after its route has been rebuilt.
            if attempt.is_failed() || attempt.is_retrying() {
                already_processed = true;
            }
        }

        if let RemoveTlcReason::RemoveTlcFulfill(fulfill) = &reason {
            if Hash256::from(
                session
                    .request
                    .hash_algorithm()
                    .hash(fulfill.payment_preimage),
            ) != session_key.payment_hash
            {
                return Err("Invalid payment fulfillment preimage".to_owned());
            }
            already_processed = attempt.is_success();
        }
        let mut failed_error_code = local_error.map(|error| error.error_code);
        let mut terminal_fail = false;
        let mut retry = if already_processed {
            if attempt.is_retrying() {
                true
            } else if attempt.is_failed() {
                match &reason {
                    RemoveTlcReason::RemoveTlcFail(err_packet) => {
                        let (tlc_error, route_index) =
                            self.decode_remove_tlc_fail(&attempt, err_packet, local_error, false);
                        failed_error_code = Some(tlc_error.error_code);
                        let need_to_retry = self
                            .can_retry_full_channel(
                                state,
                                &session,
                                &attempt,
                                &tlc_error,
                                route_index,
                            )
                            .await
                            || Self::is_remove_tlc_fail_retryable(
                                &session,
                                &attempt,
                                tlc_error,
                                route_index,
                            );
                        terminal_fail =
                            Self::is_terminal_attempt_failure(&session, &attempt, need_to_retry);
                        Self::can_resplit_mpp_after_failure(&session, attempt.id, need_to_retry)
                    }
                    RemoveTlcReason::RemoveTlcFulfill(_) => false,
                }
            } else {
                false
            }
        } else {
            false
        };
        if !already_processed {
            match reason {
                RemoveTlcReason::RemoveTlcFulfill(fulfill) => {
                    self.network_graph
                        .write()
                        .await
                        .record_attempt_success(&attempt);
                    attempt.set_success_status();
                    attempt.preimage = Some(fulfill.payment_preimage);
                    self.store.insert_attempt(attempt.clone());

                    session.update_with_attempt(attempt);
                    if !session.is_dry_run() {
                        self.store.insert_payment_session(session.clone());
                        // Clean up channel index to prevent retries on channel ready
                        if session.status.is_final() {
                            self.store
                                .clear_attempts_channel_index(session.session_key());
                        }
                    }
                }
                RemoveTlcReason::RemoveTlcFail(reason) => {
                    let (tlc_error, route_index) =
                        self.decode_remove_tlc_fail(&attempt, &reason, local_error, true);
                    failed_error_code = Some(tlc_error.error_code);
                    let provider_fee_refusal = jit_provider_fee_refusal(
                        &session,
                        &tlc_error,
                        route_index,
                        &attempt.route.nodes,
                    );
                    let open_fee = invoice_jit_open_fee(&session);
                    let has_explicit_jit_quote = session
                        .request
                        .payment_invoice()
                        .is_some_and(|inv| inv.jit_open_fee().is_some());
                    let has_jit_quote = if has_explicit_jit_quote {
                        true
                    } else if let Some(provider) = session
                        .request
                        .payment_invoice()
                        .and_then(|inv| inv.trampoline_route_hint().copied().map(Pubkey::from))
                    {
                        session
                            .request
                            .trampoline_hops
                            .as_ref()
                            .and_then(|h| h.last())
                            == Some(&provider)
                            && self
                                .network_graph
                                .read()
                                .await
                                .get_node(&provider)
                                .is_some_and(|node| node.features.supports_jit_channel())
                    } else {
                        false
                    };
                    let attach_open_fee =
                        provider_fee_refusal && open_fee > 0 && !state.charge_jit_open_fee;
                    let attach_routing_fee =
                        provider_fee_refusal && has_jit_quote && !state.probe_jit_routing_fee;
                    // The bounded probe was still short. One more try spends the fee cap.
                    let raise_routing_fee_to_cap = provider_fee_refusal
                        && has_jit_quote
                        && state.probe_jit_routing_fee
                        && !state.probe_jit_routing_fee_at_cap;
                    let need_to_retry = if attach_open_fee
                        || attach_routing_fee
                        || raise_routing_fee_to_cap
                    {
                        // Skip record_attempt_fail so this node is not blacklisted.
                        let max_fee = session.request.max_fee_amount.unwrap_or(0);
                        let no_bounded_probe = {
                            let generous =
                                crate::fiber::graph::jit_probe_hop_fee(session.request.amount).ok();
                            let minimal = crate::fiber::fee::calculate_tlc_forward_fee(
                                session.request.amount,
                                crate::fiber::channel::DEFAULT_FEE_RATE as u128,
                            )
                            .ok()
                            .map(|f| f.max(1));
                            let generous_ok =
                                generous.is_some_and(|f| f > open_fee && f <= max_fee);
                            let minimal_ok = minimal.is_some_and(|f| f > open_fee && f <= max_fee);
                            !generous_ok && !minimal_ok
                        };
                        if attach_open_fee {
                            state.charge_jit_open_fee = true;
                            if crate::fiber::graph::jit_probe_hop_fee(session.request.amount)
                                .is_ok_and(|probe| probe >= open_fee)
                            {
                                state.probe_jit_routing_fee = true;
                                if no_bounded_probe {
                                    state.probe_jit_routing_fee_at_cap = true;
                                }
                            }
                        } else if attach_routing_fee {
                            state.probe_jit_routing_fee = true;
                            if no_bounded_probe
                                || (open_fee > 0
                                    && crate::fiber::graph::jit_probe_hop_fee(
                                        session.request.amount,
                                    )
                                    .is_ok_and(|probe| probe <= open_fee))
                            {
                                state.probe_jit_routing_fee_at_cap = true;
                            }
                        } else {
                            state.probe_jit_routing_fee_at_cap = true;
                        }
                        self.network_graph
                            .write()
                            .await
                            .untrack_attempt_router(&attempt);
                        true
                    } else if let Some(route_index) = route_index {
                        self.network_graph.write().await.record_attempt_fail_at_hop(
                            &attempt,
                            tlc_error.clone(),
                            route_index,
                        )
                    } else {
                        self.network_graph.write().await.record_attempt_fail(
                            &attempt,
                            tlc_error.clone(),
                            false,
                        )
                    };
                    let need_to_retry = need_to_retry
                        || self
                            .can_retry_full_channel(
                                state,
                                &session,
                                &attempt,
                                &tlc_error,
                                route_index,
                            )
                            .await;
                    debug!(
                        "payment_hash: {:?} set attempt failed with: {:?} need_to_retry: {:?}",
                        session_key,
                        tlc_error.error_code.as_ref(),
                        need_to_retry
                    );
                    state.last_error_packet = Some(reason.clone());

                    self.set_attempt_fail_with_error(
                        &mut session,
                        &mut attempt,
                        Some(tlc_error.error_code),
                        &tlc_error.to_string(),
                        need_to_retry,
                    );

                    // Terminal session persistence is already handled inside
                    // `set_attempt_fail_with_error` via `is_terminal_attempt_failure`, so
                    // `terminal_fail` stays false on the `!already_processed` path.
                    retry = attempt.is_retrying()
                        || Self::can_resplit_mpp_after_failure(&session, attempt.id, need_to_retry);
                }
            }
        }

        #[cfg(debug_assertions)]
        {
            if let Some(payment_session) = self.store.get_payment_session(session_key) {
                debug_event!(
                    self.network,
                    format!(
                        "after on_remove_tlc_event session_status: {:?}",
                        payment_session.effective_status(&self.store)
                    )
                );
            }
        }
        if let Some(completion) = completion {
            // Persist stop intent before acknowledging a replayed terminal failure.
            // Reuse the existing session API without applying another attempt failure.
            if terminal_fail {
                if let Some(attempt) =
                    attempt_id.and_then(|id| self.store.get_attempt(session_key, id))
                {
                    if attempt.is_failed() && !session.status.is_final() {
                        self.set_payment_fail_with_error(
                            &mut session,
                            attempt.last_error.as_deref().unwrap_or_default(),
                            failed_error_code,
                        );
                    }
                }
            }
            // Record only after persistence; duplicates still receive the completion receipt.
            retry &= state
                .processed_onchain_removals
                .insert((completion.channel_id, completion.tlc_id));
        }
        Ok(retry && session.can_retry())
    }

    /// Apply an on-chain-confirmed fulfill to one exact payment attempt.
    ///
    /// This is intentionally keyed by both the payment hash owned by this actor and the local
    /// attempt id persisted on the first-hop TLC. Replaying the same proof is a no-op once both the
    /// attempt and aggregate payment session have converged.
    async fn handle_reconcile_onchain_fulfill(
        &self,
        state: &PaymentActorState,
        attempt_id: u64,
        payment_preimage: Hash256,
    ) -> Result<(), Error> {
        let session_key = state.session_key;
        let persisted_session_status = self.store.get_persisted_payment_status(session_key);
        let (Some(mut session), Some(mut attempt)) =
            self.get_payment_session_with_attempt(session_key, Some(attempt_id))
        else {
            return Err(Error::InvalidParameter(format!(
                "Payment session or attempt not found for on-chain fulfill: session_key={session_key:?}, attempt_id={attempt_id}"
            )));
        };

        if let Some(existing_preimage) = attempt.preimage {
            if existing_preimage != payment_preimage {
                return Err(Error::InvalidParameter(format!(
                    "On-chain fulfill preimage conflicts with attempt: session_key={session_key:?}, attempt_id={attempt_id}"
                )));
            }
        }

        if Hash256::from(session.request.hash_algorithm().hash(payment_preimage))
            != session_key.payment_hash
        {
            return Err(Error::InvalidParameter(
                "Invalid on-chain payment preimage".to_owned(),
            ));
        }
        let attempt_changed = !attempt.is_success() || attempt.preimage.is_none();
        if attempt_changed {
            self.network_graph
                .write()
                .await
                .record_attempt_success(&attempt);
            attempt.set_success_status();
            attempt.preimage = Some(payment_preimage);
            self.store.insert_attempt(attempt.clone());
        }

        let previous_session_status = session.status;
        session.update_with_attempt(attempt);

        session.set_success_status();

        let session_record_changed = persisted_session_status != Some(session.status);
        if !session.is_dry_run()
            && (attempt_changed
                || session.status != previous_session_status
                || session_record_changed)
        {
            self.store.insert_payment_session(session.clone());
            if session.status.is_final() {
                self.store
                    .clear_attempts_channel_index(session.session_key());
            }
        }

        Ok(())
    }

    fn payment_need_more_retry(&self, session: &mut PaymentSession) -> Result<bool, Error> {
        session.flush_attempts(&self.store);
        if !session.can_retry() {
            return Ok(false);
        }
        if session.remain_amount() > 0 && session.retry_times() >= session.try_limit {
            let err = "Can not send payment with limited attempts";
            self.set_payment_fail_with_error(session, err, None);
            return Err(Error::SendPaymentError(err.to_string()));
        }
        // No available part slot or no unallocated amount is only a wait.
        Ok(session.allow_more_attempts())
    }

    fn register_payment_retry(
        &self,
        myself: ActorRef<PaymentActorMessage>,
        state: &mut PaymentActorState,
        attempt_id: Option<u64>,
    ) {
        // This is a performance tuning result, the basic idea is when there are more pending
        // retrying payment in ractor framework, we will increase the delay time to avoid
        // flooding the network actor with too many retrying payments.
        let Some(next_retry_count) = state.retry_send_payment_count.checked_add(1) else {
            error!("retry_send_payment_count overflow");
            return;
        };
        state.retry_send_payment_count = next_retry_count;
        let Ok(retry_count) = u64::try_from(state.retry_send_payment_count) else {
            error!("retry_send_payment_count does not fit into u64");
            return;
        };
        let Some(delay) = retry_count.checked_mul(20_u64) else {
            error!("retry payment delay overflow");
            return;
        };
        if let Some(id) = attempt_id {
            state.attempts_with_retry_work.insert(id);
        }
        let is_resplit = attempt_id.is_none()
            || attempt_id
                .and_then(|id| self.store.get_attempt(state.session_key, id))
                .is_some_and(|attempt| attempt.is_failed());
        if is_resplit {
            state.pending_resplit_retries = state.pending_resplit_retries.saturating_add(1);
        }
        myself.send_after(Duration::from_millis(delay), move || {
            PaymentActorMessage::ScheduledRetry {
                attempt_id,
                is_resplit,
            }
        });
    }

    async fn on_send_payment(
        &self,
        myself: ActorRef<PaymentActorMessage>,
        state: &mut PaymentActorState,
        payment_data: SendPaymentData,
    ) -> PaymentStartResult {
        #[cfg(all(feature = "metrics", not(target_arch = "wasm32")))]
        let payment_hash = payment_data.payment_hash;
        #[cfg(all(feature = "metrics", not(target_arch = "wasm32")))]
        let start_time = std::time::Instant::now();
        let res = self
            .send_payment_with_payment_data(myself, state, payment_data)
            .await;

        #[cfg(all(feature = "metrics", not(target_arch = "wasm32")))]
        {
            if let Some(count) = self
                .network_graph
                .read()
                .await
                .payment_find_path_stats
                .lock()
                .get(&payment_hash)
            {
                metrics::gauge!(crate::metrics::SEND_PAYMENT_FIND_PATH_COUNT).set(*count as u32);
            }
            let duration = start_time.elapsed().as_millis();
            metrics::histogram!("fiber.send_payment_cost_time").record(duration as u32);
        }
        res
    }

    async fn send_payment_with_payment_data(
        &self,
        myself: ActorRef<PaymentActorMessage>,
        state: &mut PaymentActorState,
        payment_data: SendPaymentData,
    ) -> PaymentStartResult {
        // initialize the payment session in db and begin the payment process lifecycle
        if let Some(payment_session) = self.store.get_payment_session(payment_data.session_key()) {
            // we only allow retrying payment session with status failed
            if payment_session.status != PaymentStatus::Failed {
                let error_code = if payment_session.status == PaymentStatus::Success {
                    TlcErrorCode::IncorrectOrUnknownPaymentDetails
                } else {
                    TlcErrorCode::TemporaryNodeFailure
                };
                return Err(PaymentStartError::rejected(
                    &payment_data,
                    Some(&payment_session),
                    error_code,
                    Error::InvalidParameter(format!(
                        "Payment session already exists: {} with payment session status: {:?}",
                        payment_data.payment_hash, payment_session.status
                    )),
                ));
            } else {
                // even if the payment session is failed, we still need to check whether
                // some attempts are still flight state, this means some middle hops
                // haven't send back the result of the onion packet, so we can not retry the payment session
                // otherwise, we are sure it's safe to cleanup all the previous attempts
                if payment_session.has_outstanding_channel_work(&self.store) {
                    return Err(PaymentStartError::rejected(
                        &payment_data,
                        Some(&payment_session),
                        TlcErrorCode::TemporaryNodeFailure,
                        Error::InvalidParameter(format!(
                            "Payment session {} has outstanding channel work, can not retry",
                            payment_data.payment_hash
                        )),
                    ));
                }
                if !payment_data.dry_run {
                    // Preserve delivered shards so a retry cannot overpay.
                    self.store
                        .delete_unsettled_attempts(payment_data.session_key());
                }
            }
        }

        // for dry run, we only build the route and return the hops info,
        // will not store the payment session and send the onion packet
        if payment_data.dry_run {
            let mut payment_session = PaymentSession::new_session(&self.store, payment_data, 0);
            let charge_open_fee = charge_jit_open_fee_on_route(&payment_session, state);
            let probe_routing_fee = probe_jit_routing_fee_on_route(&payment_session, state);
            let probe_routing_fee_at_cap =
                probe_jit_routing_fee_at_cap_on_route(&payment_session, state);
            let (routes, _used_jit_fee_cap) = self
                .build_payment_routes_with_jit_meta(
                    &mut payment_session,
                    state,
                    charge_open_fee,
                    probe_routing_fee,
                    probe_routing_fee_at_cap,
                )
                .await?;
            for attempt in routes {
                payment_session.append_attempt(attempt);
            }
            return Ok(SendPaymentResponse::from_session(
                payment_session,
                &self.store,
            ));
        }

        let try_limit = if payment_data.allow_mpp() {
            (payment_data.max_parts() as u32)
                .checked_mul(DEFAULT_PAYMENT_MPP_ATTEMPT_TRY_LIMIT)
                .ok_or_else(|| {
                    PaymentStartError::rejected(
                        &payment_data,
                        None,
                        TlcErrorCode::TemporaryNodeFailure,
                        Error::InvalidParameter("MPP payment try limit overflows".to_string()),
                    )
                })?
        } else {
            DEFAULT_PAYMENT_TRY_LIMIT
        };
        let mut payment_session = PaymentSession::new_session(&self.store, payment_data, try_limit);
        // Unsettled attempts are removed above; any attempt that survives is a
        // settled MPP part that the rebuilt session must keep accounting for.
        assert!(payment_session
            .attempts()
            .all(|attempt| attempt.is_success()));
        self.store.insert_payment_session(payment_session.clone());

        let dispatch = self
            .resume_payment_session(myself, state, None, false)
            .await;
        self.advance_payment_result(state);
        payment_session.flush_attempts(&self.store);
        if let Err(error) = dispatch {
            // A lost admission reply leaves a recoverable attempt. Returning an RPC
            // failure here would invite a new keysend while this payment can still send.
            if !matches!(error, Error::PaymentAdmissionInterrupted(_))
                && payment_session.status != PaymentStatus::Success
                && state.pending_add_results.is_empty()
                && !payment_session.has_outstanding_channel_work(&self.store)
            {
                return Err(error.into());
            }
        }
        let giving_up = self.store.get_persisted_payment_status(state.session_key)
            == Some(PaymentStatus::Failed);
        let mut response = SendPaymentResponse::from_session(payment_session, &self.store);
        if response.status == PaymentStatus::Inflight && !giving_up {
            // Preserve send_payment's admission response. AddTlcResult has not
            // been processed by this actor yet; subsequent queries report Inflight.
            response.status = PaymentStatus::Created;
        }
        Ok(response)
    }
}

#[cfg(test)]
#[path = "tests/payment_route_errors.rs"]
mod route_error_tests;

#[cfg(test)]
mod tests;
