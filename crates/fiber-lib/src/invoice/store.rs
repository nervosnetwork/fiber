use thiserror::Error;

use super::{CkbInvoiceStatus, InvoiceError};
use crate::invoice::CkbInvoice;
use fiber_types::Hash256;

pub trait InvoiceStore {
    fn get_invoice(&self, id: &Hash256) -> Option<CkbInvoice>;
    /// Read at most `limit` raw entries from the creation-time index within
    /// `[created_at_start, created_at_end]`.
    ///
    /// Returns `(entries, last_scanned, exhausted)` where each entry is paired
    /// with its scanned index key `(created_at, payment_hash)`. Stale index keys
    /// whose timestamp no longer matches the primary invoice are skipped, while
    /// `last_scanned` records the last raw index key visited and `exhausted`
    /// indicates whether fewer than `limit` raw index keys remained.
    ///
    /// When `descending` is `true`, entries are ordered by `(created_at DESC, payment_hash DESC)`;
    /// otherwise by `(created_at ASC, payment_hash ASC)`.
    /// When `after` is provided, iteration starts strictly after `(created_at, payment_hash)`.
    /// Does not apply time-based expiry.
    #[allow(clippy::type_complexity)]
    fn get_invoices_by_created_at(
        &self,
        limit: usize,
        created_at_start: Option<u128>,
        created_at_end: Option<u128>,
        after: Option<(u128, Hash256)>,
        descending: bool,
    ) -> Result<
        (
            Vec<((u128, Hash256), CkbInvoice, CkbInvoiceStatus)>,
            Option<(u128, Hash256)>,
            bool,
        ),
        InvoiceError,
    >;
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
