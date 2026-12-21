//! Advance the store version for the appended TLC slot-limit error code.
//!
//! Existing `PaymentSession` enum variants retain their bincode indices, so
//! their bytes need no conversion. A new version prevents an older binary from
//! opening a database that may contain the new variant.

use crate::migration::{Migration, MigrationStore};

const MIGRATION_DB_VERSION: &str = "20261221000001";

#[derive(Default)]
pub struct MigrationObj;

impl MigrationObj {
    pub fn new() -> Self {
        Self
    }
}

impl Migration for MigrationObj {
    fn version(&self) -> &str {
        MIGRATION_DB_VERSION
    }

    fn migrate(&self, _store: &dyn MigrationStore) -> Result<(), String> {
        Ok(())
    }
}
