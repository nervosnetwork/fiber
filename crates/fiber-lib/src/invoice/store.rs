use thiserror::Error;

use super::{CkbInvoiceStatus, InvoiceError};
use crate::invoice::CkbInvoice;
use fiber_types::Hash256;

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

    /// Atomically transition a `Received` invoice without a preimage to `Expired`.
    ///
    /// Returns `Ok(true)` if the invoice was in `Received` status (with no preimage) and was
    /// transitioned to `Expired`, or `Ok(false)` if it was already in another status or had a
    /// preimage.
    fn expire_received_invoice_if_unsettled(&self, id: &Hash256) -> Result<bool, InvoiceError> {
        if self.get_invoice_status(id) != Some(CkbInvoiceStatus::Received) {
            return Ok(false);
        }
        self.update_invoice_status(id, CkbInvoiceStatus::Expired)?;
        Ok(true)
    }

    /// Return payment hashes of all invoices currently in `Received` status.
    fn list_received_invoice_hashes(&self) -> Vec<Hash256> {
        Vec::new()
    }

    /// Atomically cancel an invoice if it is neither `Paid`, already `Cancelled`, nor `Received`
    /// with a persisted preimage.
    fn cancel_invoice_if_cancellable(&self, id: &Hash256) -> Result<(), CancelInvoiceStoreError> {
        let Some(status) = self.get_invoice_status(id) else {
            return Err(CancelInvoiceStoreError::InvoiceNotFound);
        };
        match status {
            CkbInvoiceStatus::Paid => Err(CancelInvoiceStoreError::InvoiceAlreadyPaid),
            CkbInvoiceStatus::Cancelled => Err(CancelInvoiceStoreError::InvoiceAlreadyCancelled),
            _ => self
                .update_invoice_status(id, CkbInvoiceStatus::Cancelled)
                .map_err(|err| CancelInvoiceStoreError::InternalError(err.to_string())),
        }
    }
}

/// Errors returned by [`InvoiceStore::cancel_invoice_if_cancellable`].
#[derive(Debug, Error)]
pub enum CancelInvoiceStoreError {
    /// No invoice exists for the requested payment hash.
    #[error("invoice not found")]
    InvoiceNotFound,
    /// The invoice has already reached `Paid` status and can no longer be cancelled.
    #[error("invoice is already paid")]
    InvoiceAlreadyPaid,
    /// The invoice is already in `Cancelled` status.
    #[error("invoice is already cancelled")]
    InvoiceAlreadyCancelled,
    /// A payment preimage has already been persisted for this `Received` invoice
    /// (for example after `settle_invoice` or preimage creation), so cancelling
    /// would race with or contradict settlement and is rejected.
    #[error("invoice can not be canceled because payment preimage already exists")]
    PaymentPreimageAlreadyExists,
    /// An underlying storage error prevented reading or updating the invoice.
    #[error("internal error: {0}")]
    InternalError(String),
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
