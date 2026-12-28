use std::path::Path;

use fiber_store::Store;
use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags};

use super::{file_identity, lock, vfs_for, DirtyOp, FileImage, SimulatedDisk, VFS_NAME};

fn open_wrapped(dir: &Path) -> Connection {
    assert!(vfs_for(dir).unwrap().is_some());
    Connection::open_with_flags_and_vfs(dir.join("data.sqlite"), OpenFlags::default(), VFS_NAME)
        .unwrap()
}

fn checkpoint(conn: &Connection, mode: &str) {
    let busy: i64 = conn
        .query_row(&format!("PRAGMA wal_checkpoint({mode})"), [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(busy, 0);
}

fn leave_untracked_wal(dir: &Path) {
    let conn = Connection::open(dir.join("data.sqlite")).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = FULL;
         CREATE TABLE entries (id INTEGER PRIMARY KEY);
         INSERT INTO entries VALUES (1);",
    )
    .unwrap();
    checkpoint(&conn, "TRUNCATE");
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .unwrap();
    conn.execute_batch("PRAGMA synchronous = OFF; INSERT INTO entries VALUES (2);")
        .unwrap();
    drop(conn);
    assert!(dir.join("data.sqlite-wal").metadata().unwrap().len() > 0);
}

fn entry_ids(conn: &Connection) -> Vec<i64> {
    conn.prepare("SELECT id FROM entries ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn checkpoint_after_database_replacement_restores_the_new_file_byte_for_byte() {
    let dir = tempfile::tempdir().unwrap();
    let backup = tempfile::tempdir().unwrap();
    let disk = SimulatedDisk::new(dir.path()).unwrap();
    let path = dir.path().join("data.sqlite");
    let conn = open_wrapped(dir.path());
    let schema = "CREATE TABLE updated (value TEXT); CREATE TABLE untouched (value TEXT);";
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL;")
        .unwrap();
    conn.execute_batch(schema).unwrap();
    conn.execute_batch("INSERT INTO updated VALUES ('old'); INSERT INTO untouched VALUES ('old');")
        .unwrap();
    checkpoint(&conn, "TRUNCATE");
    conn.execute_batch("UPDATE untouched SET value = 'old WAL';")
        .unwrap();
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .unwrap();
    drop(conn);
    let wal_path = dir.path().join("data.sqlite-wal");
    assert!(wal_path.metadata().unwrap().len() > 0);

    let conn = Connection::open(backup.path().join("data.sqlite")).unwrap();
    conn.execute_batch(schema).unwrap();
    conn.execute_batch("INSERT INTO updated VALUES ('new'); INSERT INTO untouched VALUES ('new');")
        .unwrap();
    drop(conn);
    Store::restore_db(backup.path(), dir.path()).unwrap();

    let conn = open_wrapped(dir.path());
    assert!(!lock(&disk.0.state).images.contains_key(&wal_path));
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = FULL;
         UPDATE updated SET value = 'new value';",
    )
    .unwrap();
    // FULL checkpoints the database while leaving the synced WAL length intact.
    checkpoint(&conn, "FULL");
    let checkpointed = std::fs::read(&path).unwrap();
    disk.begin_power_loss().unwrap();
    drop(conn);
    let (_, discarded) = disk.complete_power_loss().unwrap();
    assert_eq!(discarded, 0);
    assert_eq!(std::fs::read(&path).unwrap(), checkpointed);
    let conn = open_wrapped(dir.path());
    let untouched: String = conn
        .query_row("SELECT value FROM untouched", [], |row| row.get(0))
        .unwrap();
    assert_eq!(untouched, "new");
}

#[test]
fn checkpoint_after_default_vfs_update_preserves_both_tables() {
    let dir = tempfile::tempdir().unwrap();
    let disk = SimulatedDisk::new(dir.path()).unwrap();
    let path = dir.path().join("data.sqlite");
    let conn = open_wrapped(dir.path());
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = FULL;
         CREATE TABLE external_writer (value TEXT);
         CREATE TABLE wrapped_writer (value TEXT);
         INSERT INTO external_writer VALUES ('original external');
         INSERT INTO wrapped_writer VALUES ('original wrapped');",
    )
    .unwrap();
    checkpoint(&conn, "TRUNCATE");
    drop(conn);
    let original_identity = file_identity(&path.metadata().unwrap());

    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "PRAGMA synchronous = FULL;
         UPDATE external_writer SET value = 'default VFS update';",
    )
    .unwrap();
    checkpoint(&conn, "TRUNCATE");
    drop(conn);
    assert_eq!(file_identity(&path.metadata().unwrap()), original_identity);

    let conn = open_wrapped(dir.path());
    conn.execute_batch(
        "PRAGMA synchronous = FULL;
         UPDATE wrapped_writer SET value = 'wrapped VFS update';",
    )
    .unwrap();
    checkpoint(&conn, "FULL");
    let checkpointed = std::fs::read(&path).unwrap();
    disk.begin_power_loss().unwrap();
    drop(conn);
    let (_, discarded) = disk.complete_power_loss().unwrap();
    assert_eq!(discarded, 0);
    assert!(
        std::fs::read(&path).unwrap() == checkpointed,
        "the checkpointed database changed"
    );

    let conn = open_wrapped(dir.path());
    let values: (String, String) = conn
        .query_row(
            "SELECT external_writer.value, wrapped_writer.value FROM external_writer, wrapped_writer",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        values,
        ("default VFS update".into(), "wrapped VFS update".into())
    );
}

#[test]
fn opening_a_second_wrapped_handle_keeps_unsynced_main_writes_undurable() {
    let dir = tempfile::tempdir().unwrap();
    let disk = SimulatedDisk::new(dir.path()).unwrap();
    let writer = open_wrapped(dir.path());
    writer
        .execute_batch(
            "PRAGMA synchronous = FULL;
             CREATE TABLE entries (id INTEGER PRIMARY KEY);
             INSERT INTO entries VALUES (1);
             PRAGMA synchronous = OFF;
             UPDATE entries SET id = 2;",
        )
        .unwrap();
    let reader = open_wrapped(dir.path());
    assert_eq!(entry_ids(&reader), [2]);

    disk.begin_power_loss().unwrap();
    drop(reader);
    drop(writer);
    let (_, discarded) = disk.complete_power_loss().unwrap();
    assert!(discarded > 0);
    assert_eq!(entry_ids(&open_wrapped(dir.path())), [1]);
}

#[test]
fn opening_an_untracked_wal_does_not_make_its_rows_durable() {
    let dir = tempfile::tempdir().unwrap();
    leave_untracked_wal(dir.path());
    let disk = SimulatedDisk::new(dir.path()).unwrap();
    let conn = open_wrapped(dir.path());
    assert_eq!(entry_ids(&conn), [1, 2]);
    assert_eq!(disk.sync_count(), 0);

    disk.begin_power_loss().unwrap();
    drop(conn);
    let (wal_existed, discarded) = disk.complete_power_loss().unwrap();
    assert!(wal_existed && discarded > 0);
    assert_eq!(entry_ids(&open_wrapped(dir.path())), [1]);
}

#[test]
fn first_wal_sync_preserves_existing_frames_and_new_writes() {
    let dir = tempfile::tempdir().unwrap();
    leave_untracked_wal(dir.path());
    let disk = SimulatedDisk::new(dir.path()).unwrap();
    let conn = open_wrapped(dir.path());
    assert_eq!(entry_ids(&conn), [1, 2]);
    conn.execute_batch("PRAGMA synchronous = FULL; INSERT INTO entries VALUES (3);")
        .unwrap();
    assert!(disk.sync_count() > 0);

    disk.begin_power_loss().unwrap();
    drop(conn);
    let (_, discarded) = disk.complete_power_loss().unwrap();
    assert_eq!(discarded, 0);
    assert_eq!(entry_ids(&open_wrapped(dir.path())), [1, 2, 3]);
}

#[test]
fn wal_sync_preserves_a_default_vfs_append_on_the_same_inode() {
    let dir = tempfile::tempdir().unwrap();
    let disk = SimulatedDisk::new(dir.path()).unwrap();
    let writer = open_wrapped(dir.path());
    writer
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             CREATE TABLE entries (id INTEGER PRIMARY KEY);
             INSERT INTO entries VALUES (1), (2);",
        )
        .unwrap();
    writer
        .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .unwrap();
    drop(writer);

    let wal_path = dir.path().join("data.sqlite-wal");
    let original_wal = wal_path.metadata().unwrap();
    let external = Connection::open(dir.path().join("data.sqlite")).unwrap();
    external
        .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .unwrap();
    external
        .execute_batch("PRAGMA synchronous = FULL; INSERT INTO entries VALUES (3);")
        .unwrap();
    drop(external);
    let extended_wal = wal_path.metadata().unwrap();
    assert_eq!(file_identity(&extended_wal), file_identity(&original_wal));
    assert!(extended_wal.len() > original_wal.len());

    let writer = open_wrapped(dir.path());
    assert_eq!(entry_ids(&writer), [1, 2, 3]);
    writer
        .execute_batch("PRAGMA synchronous = FULL; INSERT INTO entries VALUES (4);")
        .unwrap();
    disk.begin_power_loss().unwrap();
    drop(writer);
    let (_, discarded) = disk.complete_power_loss().unwrap();
    assert_eq!(discarded, 0);
    assert_eq!(entry_ids(&open_wrapped(dir.path())), [1, 2, 3, 4]);
}

#[test]
fn closing_and_reopening_preserves_the_last_synced_main_image() {
    let dir = tempfile::tempdir().unwrap();
    let disk = SimulatedDisk::new(dir.path()).unwrap();
    let writer = open_wrapped(dir.path());
    writer
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             CREATE TABLE entries (id INTEGER PRIMARY KEY);
             INSERT INTO entries VALUES (1);",
        )
        .unwrap();
    checkpoint(&writer, "TRUNCATE");
    drop(writer);
    let path = dir.path().join("data.sqlite");
    let durable = std::fs::read(&path).unwrap();

    disk.reset_counters();
    let writer = open_wrapped(dir.path());
    writer
        .execute_batch("PRAGMA synchronous = OFF; UPDATE entries SET id = 2;")
        .unwrap();
    checkpoint(&writer, "TRUNCATE");
    drop(writer);
    assert!(std::fs::read(&path).unwrap() != durable);

    let reader = open_wrapped(dir.path());
    assert_eq!(entry_ids(&reader), [2]);
    assert_eq!(disk.sync_count(), 0);
    disk.begin_power_loss().unwrap();
    drop(reader);
    let (_, discarded) = disk.complete_power_loss().unwrap();
    assert!(discarded > 0);
    assert!(std::fs::read(&path).unwrap() == durable);
    assert_eq!(entry_ids(&open_wrapped(dir.path())), [1]);
}

#[test]
fn first_unsynced_checkpoint_rolls_back_to_the_external_vfs_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.sqlite");
    let external = Connection::open(&path).unwrap();
    external
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             CREATE TABLE entries (id INTEGER PRIMARY KEY);
             INSERT INTO entries VALUES (1);",
        )
        .unwrap();
    checkpoint(&external, "TRUNCATE");
    drop(external);
    let original = std::fs::read(&path).unwrap();

    let disk = SimulatedDisk::new(dir.path()).unwrap();
    let writer = open_wrapped(dir.path());
    writer
        .execute_batch("PRAGMA synchronous = OFF; UPDATE entries SET id = 2;")
        .unwrap();
    checkpoint(&writer, "TRUNCATE");
    assert_eq!(entry_ids(&writer), [2]);
    assert_eq!(disk.sync_count(), 0);

    disk.begin_power_loss().unwrap();
    drop(writer);
    let (_, discarded) = disk.complete_power_loss().unwrap();
    assert!(
        std::fs::read(&path).unwrap() == original,
        "the unsynced checkpoint changed the durable main database"
    );
    assert!(discarded > 0);
    assert_eq!(entry_ids(&open_wrapped(dir.path())), [1]);
}

#[test]
fn initial_open_preserves_the_baseline_before_an_unsynced_external_vfs_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.sqlite");
    let external = Connection::open(&path).unwrap();
    external
        .execute_batch(
            "PRAGMA journal_mode = DELETE;
             PRAGMA synchronous = FULL;
             CREATE TABLE entries (id INTEGER PRIMARY KEY);
             INSERT INTO entries VALUES (1);",
        )
        .unwrap();
    drop(external);
    let original = std::fs::read(&path).unwrap();

    let disk = SimulatedDisk::new(dir.path()).unwrap();
    let writer = open_wrapped(dir.path());
    let external = Connection::open(&path).unwrap();
    external
        .execute_batch("PRAGMA synchronous = OFF; INSERT INTO entries VALUES (2);")
        .unwrap();
    drop(external);
    writer
        .execute_batch("PRAGMA synchronous = OFF; INSERT INTO entries VALUES (3);")
        .unwrap();
    assert_eq!(entry_ids(&writer), [1, 2, 3]);
    assert_eq!(disk.sync_count(), 0);

    disk.begin_power_loss().unwrap();
    drop(writer);
    let (_, discarded) = disk.complete_power_loss().unwrap();
    let restored = std::fs::read(&path).unwrap();
    assert!(discarded > 0);
    assert_eq!(entry_ids(&open_wrapped(dir.path())), [1]);
    assert!(
        restored == original,
        "the original main database bytes changed"
    );
}

#[test]
fn wal_sync_preserves_an_external_vfs_append_between_wrapped_writes() {
    let dir = tempfile::tempdir().unwrap();
    let disk = SimulatedDisk::new(dir.path()).unwrap();
    let writer = open_wrapped(dir.path());
    writer
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             CREATE TABLE entries (id INTEGER PRIMARY KEY);
             INSERT INTO entries VALUES (1);",
        )
        .unwrap();
    disk.reset_counters();
    writer
        .execute_batch("PRAGMA synchronous = OFF; INSERT INTO entries VALUES (2);")
        .unwrap();
    let wal_path = dir.path().join("data.sqlite-wal");
    {
        let state = lock(&disk.0.state);
        let image = &state.images[&wal_path];
        assert!(image.can_track_incrementally() && !image.dirty.is_empty());
    }

    let before = wal_path.metadata().unwrap();
    let external = Connection::open(dir.path().join("data.sqlite")).unwrap();
    external
        .execute_batch("PRAGMA synchronous = FULL; INSERT INTO entries VALUES (3);")
        .unwrap();
    drop(external);
    let after = wal_path.metadata().unwrap();
    assert_eq!(file_identity(&before), file_identity(&after));
    assert!(after.len() > before.len());
    assert_eq!(disk.sync_count(), 0);

    writer
        .execute_batch("PRAGMA synchronous = FULL; INSERT INTO entries VALUES (4);")
        .unwrap();
    assert!(disk.sync_count() > 0);
    disk.begin_power_loss().unwrap();
    drop(writer);
    disk.complete_power_loss().unwrap();
    assert_eq!(entry_ids(&open_wrapped(dir.path())), [1, 2, 3, 4]);
}

#[cfg(target_os = "linux")]
#[test]
fn wrapped_open_preserves_a_live_readers_posix_lock() {
    const LOCK_PROBE_DB: &str = "FIBER_DST_VFS_LOCK_PROBE_DB";
    if let Some(path) = std::env::var_os(LOCK_PROBE_DB) {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
        conn.busy_timeout(std::time::Duration::ZERO).unwrap();
        let error = conn.execute_batch("BEGIN EXCLUSIVE").unwrap_err();
        assert_eq!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy)
        );
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let _disk = SimulatedDisk::new(dir.path()).unwrap();
    let path = dir.path().join("data.sqlite");
    let reader = Connection::open(&path).unwrap();
    reader
        .execute_batch(
            "PRAGMA journal_mode = DELETE;
             CREATE TABLE entries (id INTEGER PRIMARY KEY);
             INSERT INTO entries VALUES (1);
             BEGIN;",
        )
        .unwrap();
    assert_eq!(entry_ids(&reader), [1]);

    let _wrapped = open_wrapped(dir.path());
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "sqlite_vfs::image_tests::wrapped_open_preserves_a_live_readers_posix_lock",
        ])
        .env(LOCK_PROBE_DB, &path)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&result.stdout);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        result.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{stderr}"
    );
}

#[test]
fn sync_applies_ordered_truncates_overwrites_and_sparse_writes() {
    let mut image = FileImage {
        synced: Some(b"abcdef".to_vec()),
        ..FileImage::default()
    };
    image.write(4, b"XX");
    image.dirty.push(DirtyOp::Truncate(3));
    image.write(5, b"YZ");
    image.write(1, b"!");
    assert_eq!(image.synced.as_deref(), Some(b"abcdef".as_slice()));

    // The normal sync path only needs the queued operations.
    image
        .sync(|| panic!("incremental sync requested a snapshot"))
        .unwrap();
    assert_eq!(image.synced.as_deref(), Some(b"a!c\0\0YZ".as_slice()));

    image.write(5, b"discard");
    image.dirty.push(DirtyOp::Truncate(2));
    image.discard_dirty();
    image.write(6, b"?");
    image
        .sync(|| panic!("incremental sync requested a snapshot"))
        .unwrap();
    assert_eq!(image.synced.as_deref(), Some(b"a!c\0\0Y?".as_slice()));
}
