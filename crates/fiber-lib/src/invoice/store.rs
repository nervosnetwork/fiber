use thiserror::Error;

use super::{CkbInvoiceStatus, InvoiceError};
use crate::invoice::CkbInvoice;
use fiber_types::{Hash256, Pubkey};

pub trait InvoiceStore {
    fn get_invoice(&self, id: &Hash256) -> Option<CkbInvoice>;
    /// Read at most `limit` invoices and their stored statuses in ascending
    /// payment hash order, excluding `after`. Does not apply time-based expiry.
    fn get_invoices_with_limit(
        &self,
        limit: usize,
        after: Option<Hash256>,
    ) -> Result<Vec<(CkbInvoice, CkbInvoiceStatus)>, InvoiceError>;
    fn insert_invoice(
        &self,
        invoice: CkbInvoice,
        preimage: Option<Hash256>,
    ) -> Result<(), InvoiceError>;
    fn update_invoice_status(
        &self,
        id: &Hash256,
        status: CkbInvoiceStatus,
    ) -> Result<(), InvoiceError>;
    fn get_invoice_status(&self, id: &Hash256) -> Option<CkbInvoiceStatus>;

    /// Whether the preimage was supplied when this invoice was created.
    fn has_invoice_preimage(&self, id: &Hash256) -> bool {
        let _ = id;
        false
    }

    /// Whether there is an active (open, unexpired, non-MPP) JIT invoice naming
    /// `lsp_pubkey` as its trampoline route hint for `udt_type_script` with amount at least
    /// `min_invoice_amount`. When `require_preimage` is `true`, hold invoices without a
    /// preimage supplied at creation time are excluded.
    fn has_active_jit_invoice(
        &self,
        _lsp_pubkey: &Pubkey,
        _udt_type_script: &Option<ckb_types::packed::Script>,
        _min_invoice_amount: u128,
        _require_preimage: bool,
    ) -> bool {
        false
    }
}

pub trait PreimageStore {
    /// Insert a preimage into the store, the payment hash should be a 32 bytes hash result of the preimage after `HashAlgorithm` is applied.
    fn insert_preimage(&self, payment_hash: Hash256, preimage: Hash256);

    /// Remove a preimage from the store.
    fn remove_preimage(&self, payment_hash: &Hash256);

    /// Get a preimage from the store.
    fn get_preimage(&self, payment_hash: &Hash256) -> Option<Hash256>;
}

#[derive(Error, Debug)]
pub enum SettleInvoiceError {
    #[error("Invoice not found")]
    InvoiceNotFound,
    #[error("Hash mismatch")]
    HashMismatch,
    #[error("Invoice is still open")]
    InvoiceStillOpen,
    #[error("Invoice is already cancelled")]
    InvoiceAlreadyCancelled,
    #[error("Invoice is already expired")]
    InvoiceAlreadyExpired,
    #[error("Invoice is already paid")]
    InvoiceAlreadyPaid,
    #[error("Internal error: {0}")]
    InternalError(String),
}

#[derive(Error, Debug, PartialEq, Eq)]
pub enum CancelInvoiceError {
    #[error("invoice not found")]
    InvoiceNotFound,
    #[error("invoice can not be canceled, current status: Cancelled")]
    InvoiceAlreadyCancelled,
    #[error("invoice can not be canceled, current status: Paid")]
    InvoiceAlreadyPaid,
    #[error("invoice can not be canceled because payment preimage already exists")]
    PaymentPreimageAlreadyExists,
    #[error("{0}")]
    InternalError(String),
}
