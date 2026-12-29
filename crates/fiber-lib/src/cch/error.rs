use crate::time::SystemTimeError;
use fiber_types::{CchOrderStatus, Currency, Hash256};
use jsonrpsee::types::{error::CALL_EXECUTION_FAILED_CODE, ErrorObjectOwned};
use thiserror::Error;

#[derive(Error, Debug, Eq, PartialEq)]
pub enum CchStoreError {
    #[error("Inserting duplicated key: {0}")]
    Duplicated(Hash256),

    #[error("Key not found: {0}")]
    NotFound(Hash256),
}

#[derive(Error, Debug)]
pub enum CchError {
    #[error("CCH startup recovery is still initializing")]
    StartupRecoveryInProgress,
    #[error("Configuration error: {0}")]
    ConfigError(String),
    #[error("Store error: {0}")]
    StoreError(#[from] CchStoreError),
    #[error("Outgoing invoice expiry time is too short")]
    OutgoingInvoiceExpiryTooShort,
    #[error("BTC invoice parse error: {0}")]
    BTCInvoiceParseError(lightning_invoice::ParseOrSemanticError),
    #[error(
        "BTC invoice creation timestamp {invoice_created_at} is newer than CCH order creation timestamp {order_created_at}"
    )]
    BTCInvoiceCreationTimeInFuture {
        invoice_created_at: u64,
        order_created_at: u64,
    },
    #[error("BTC invoice expired")]
    BTCInvoiceExpired,
    #[error("BTC invoice missing amount")]
    BTCInvoiceMissingAmount,
    #[error("BTC invoice final TLC expiry delta exceeds safe limit for cross-chain swap")]
    BTCInvoiceFinalTlcExpiryDeltaTooLarge,
    #[error("CKB invoice error: {0}")]
    CKBInvoiceError(#[from] crate::invoice::InvoiceError),
    #[error(
        "CKB invoice creation timestamp {invoice_created_at_ms} is newer than CCH order creation timestamp {order_created_at_ms}"
    )]
    CKBInvoiceCreationTimeInFuture {
        invoice_created_at_ms: u128,
        order_created_at_ms: u128,
    },
    #[error("CKB invoice expired")]
    CKBInvoiceExpired,
    #[error("CKB invoice missing amount")]
    CKBInvoiceMissingAmount,
    #[error("CKB invoice final TLC expiry delta exceeds safe limit for cross-chain swap")]
    CKBInvoiceFinalTlcExpiryDeltaTooLarge,
    #[error("CKB invoice hash algorithm is not SHA256, which is required for LND compatibility")]
    CKBInvoiceIncompatibleHashAlgorithm,
    #[error("BTC invoice network mismatch: expected {expected}, got {actual}")]
    BTCInvoiceNetworkMismatch { expected: String, actual: String },
    #[error("CKB invoice network mismatch: expected {expected}, got {actual}")]
    CKBInvoiceNetworkMismatch {
        expected: Currency,
        actual: Currency,
    },
    #[error("SendBTC order payment amount is too large")]
    SendBTCOrderAmountTooLarge,
    #[error("ReceiveBTC order payment amount is too large")]
    ReceiveBTCOrderAmountTooLarge,
    #[error("Wrapped BTC type script mismatch")]
    WrappedBTCTypescriptMismatch,
    #[error("Expect preimage in settled payment but missing")]
    SettledPaymentMissingPreimage,
    #[error("Preimage hash mismatch")]
    PreimageHashMismatch,
    #[error("Invalid transition from {0:?} to {1:?}")]
    InvalidTransition(CchOrderStatus, CchOrderStatus),
    #[error("System time error: {0}")]
    SystemTimeError(#[from] SystemTimeError),
    #[error("JSON serialization error: {0}")]
    JSONSerializationError(#[from] serde_json::Error),
    #[error("Hex decoding error from string: {0}")]
    HexDecodingError(String),
    #[error("Lnd channel error: {0}")]
    LndChannelError(#[from] lnd_grpc_tonic_client::channel::Error),
    #[error("Lnd RPC error: {0}")]
    LndRpcError(String),
    #[error("Conflicting receive_btc request for payment hash {0}")]
    ConflictingReceiveBTCRequest(Hash256),
    #[error("Conflicting send_btc request for payment hash {0}")]
    ConflictingSendBTCRequest(Hash256),
    #[error("receive_btc order creation for payment hash {0} is already being recovered")]
    ReceiveBTCOrderCreationInProgress(Hash256),
    #[error("Too many concurrent receive_btc order creations (maximum {0})")]
    ReceiveBTCOrderCreationCapacityExceeded(usize),
    #[error("send_btc order creation for payment hash {0} is already being recovered")]
    SendBTCOrderCreationInProgress(Hash256),
    #[error("receive_btc order creation for payment hash {0} has expired")]
    ReceiveBTCOrderCreationExpired(Hash256),
    #[error("send_btc order creation for payment hash {0} has expired")]
    SendBTCOrderCreationExpired(Hash256),
    #[error("LND invoice for payment hash {payment_hash} does not match the CCH order: {reason}")]
    LndInvoiceMismatch {
        payment_hash: Hash256,
        reason: String,
    },
    #[error("LND payment tracker error: {0}")]
    LndPaymentTrackerError(String),
    #[error("LND payment is already tracked: {0}")]
    LndPaymentAlreadyTracked(Hash256),
    #[error("LND payment tracker capacity exceeded (maximum {0})")]
    LndPaymentTrackerCapacityExceeded(usize),
    #[error("LND invoice {0} is already being tracked")]
    LndInvoiceAlreadyTracked(Hash256),
    #[error("LND invoice tracker capacity exceeded (maximum {0})")]
    LndInvoiceTrackerCapacityExceeded(usize),
    #[error("LND invoice tracker error: {0}")]
    LndInvoiceTrackerError(String),
    #[error("Fiber node error: {0}")]
    FiberNodeError(anyhow::Error),
    #[error("Fiber invoice already exists: {0}")]
    FiberInvoiceAlreadyExists(Hash256),
    #[error("Fiber invoice does not match send_btc creation intent: {0}")]
    FiberInvoiceMismatch(Hash256),
}

pub type CchResult<T> = std::result::Result<T, CchError>;

impl From<lightning_invoice::ParseOrSemanticError> for CchError {
    fn from(err: lightning_invoice::ParseOrSemanticError) -> Self {
        CchError::BTCInvoiceParseError(err)
    }
}

impl From<CchError> for ErrorObjectOwned {
    fn from(val: CchError) -> Self {
        // TODO: categorize error codes
        ErrorObjectOwned::owned(
            CALL_EXECUTION_FAILED_CODE,
            val.to_string(),
            Option::<()>::None,
        )
    }
}
