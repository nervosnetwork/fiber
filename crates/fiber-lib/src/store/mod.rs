pub mod actor;
mod channel_state;
pub mod namespace;
pub mod restore;
#[cfg(any(test, feature = "sample"))]
pub mod sample;
pub mod store_impl;
pub mod store_trait;

pub use namespace::NodeNamespace;
pub use store_impl::Store;
pub use store_impl::{check_validate, open_store, open_store_with_migration};
pub use store_trait::FiberStore;

// Re-export migration types for callers of open_store_with_migration
pub use fiber_store::migration::{MigrationPlan, MigrationProgress};
pub use fiber_store::migrations::V1ChannelArchiveSummary;

#[cfg(test)]
mod tests;

/// Archive selected V1 channels before opening the store with the V2-only migration.
///
/// This opens the raw store, so it can archive a channel that the migration
/// preflight would otherwise reject. It does not close the funding transaction or
/// recover funds. The store must still be at the pre-migration database version.
pub fn archive_v1_channels(
    store_path: &std::path::Path,
    channel_ids: &[fiber_types::Hash256],
    apply: bool,
) -> Result<Vec<V1ChannelArchiveSummary>, String> {
    let store = open_existing_archive_store(store_path)?;
    fiber_store::migrations::archive_v1_channels(&store, channel_ids, apply)
}

/// Archive operator-selected V1 channels or delete their orphan local watchtower records.
/// A preview inspects orphan funding and settlement evidence; apply skips that inspection.
pub fn drop_v1_channels(
    store_path: &std::path::Path,
    channel_ids: &[fiber_types::Hash256],
    apply: bool,
) -> Result<Vec<V1ChannelArchiveSummary>, String> {
    let store = open_existing_archive_store(store_path)?;
    fiber_store::migrations::drop_v1_channels(&store, channel_ids, apply)
}

/// The file whose presence shows that `store_path` holds a store: `data.sqlite` for SQLite, and
/// `CURRENT` for RocksDB.
#[cfg(not(target_arch = "wasm32"))]
fn store_marker(store_path: &std::path::Path) -> std::path::PathBuf {
    #[cfg(feature = "sqlite")]
    let marker = "data.sqlite";
    #[cfg(not(feature = "sqlite"))]
    let marker = "CURRENT";
    store_path.join(marker)
}

fn open_existing_archive_store(store_path: &std::path::Path) -> Result<fiber_store::Store, String> {
    #[cfg(not(target_arch = "wasm32"))]
    let marker = store_marker(store_path);
    #[cfg(not(target_arch = "wasm32"))]
    if !marker.is_file() {
        return Err(format!(
            "{} is not an existing Fiber store (missing {}); refusing to create or modify it",
            store_path.display(),
            marker.file_name().unwrap_or_default().to_string_lossy()
        ));
    }
    fiber_store::Store::open_db(store_path).map_err(|error| error.to_string())
}
