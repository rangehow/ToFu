//! Read-only admission and identity for an offline SQLite import snapshot.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::error::StorageError;
use crate::schema;
use crate::session::Session;

const LEGACY_INVENTORY: &str = include_str!("../../../contracts/generated_sqlite_import_plan_inventory_v1.json");
// Bounds of the former pinned SQLite migration source reader.
const MAX_SOURCE_TABLES: usize = 512;
const MAX_SOURCE_COLUMNS: usize = 256;

fn incompatible(message: impl Into<String>) -> StorageError {
    StorageError::new("database_integrity", message)
}

fn source_unavailable(error: io::Error) -> StorageError {
    let code = if error.kind() == io::ErrorKind::NotFound { "database_not_found" } else { "database_unavailable" };
    StorageError::new(code, format!("Cannot read SQLite source snapshot: {error}"))
}

fn sqlite(error: rusqlite::Error) -> StorageError {
    incompatible(format!("Cannot read SQLite source structure: {error}"))
}

#[derive(Debug, PartialEq, Eq)]
struct FileIdentity {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl FileIdentity {
    fn from_metadata(metadata: Metadata) -> Result<Self, StorageError> {
        if !metadata.is_file() {
            return Err(incompatible("SQLite source and companions must be regular files"));
        }
        Ok(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

fn observe_file(path: &Path) -> Result<Option<FileIdentity>, StorageError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => FileIdentity::from_metadata(metadata).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(source_unavailable(error)),
    }
}

fn open_snapshot_file(path: &Path) -> Result<File, StorageError> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(source_unavailable)
}

fn companion(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(suffix);
    PathBuf::from(name)
}

fn observe_companions(path: &Path) -> Result<[Option<FileIdentity>; 4], StorageError> {
    if observe_file(&path.with_file_name(".server.lock"))?.is_some() {
        return Err(StorageError::new(
            "database_forbidden",
            "SQLite source has a server lock; preflight requires a stopped disposable snapshot",
        ));
    }
    let wal = observe_file(&companion(path, "-wal"))?;
    if wal.as_ref().is_some_and(|file| file.size > 0) {
        return Err(incompatible(
            "SQLite source retains a nonempty WAL; committed frames may be absent from the main file. Settle and checkpoint a disposable copy before preflight",
        ));
    }
    let shm = observe_file(&companion(path, "-shm"))?;
    let journal_path = companion(path, "-journal");
    let journal = observe_file(&journal_path)?;
    if journal.as_ref().is_some_and(|file| file.size > 0) {
        // PERSIST mode clears the header of a finished rollback journal.
        let mut magic = [0; 8];
        if open_snapshot_file(&journal_path)?.read_exact(&mut magic).is_err() || magic != [0; 8] {
            return Err(incompatible("SQLite source may require rollback journal recovery"));
        }
    }
    let lease = observe_file(&path.with_file_name(crate::lease::PROJECT_LOCK_FILE))?;
    Ok([wal, shm, journal, lease])
}

fn immutable_connection(path: &Path) -> Result<Connection, StorageError> {
    // An immutable open cannot create or write WAL/SHM. Only use it after
    // checking the offline snapshot's companions.
    let mut uri = String::from("file:");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            write!(uri, "%{byte:02X}").expect("writing to a String cannot fail");
        }
    }
    uri.push_str("?immutable=1");
    Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(sqlite)
}

type Columns = BTreeMap<String, (String, i64, i64)>;
type TableShapes = BTreeMap<String, (String, i64, i64, Columns)>;

fn table_shapes(db: &Connection) -> Result<TableShapes, StorageError> {
    let mut list = db
        .prepare(
            "SELECT name, type, wr, strict FROM pragma_table_list
         WHERE schema='main' AND name NOT GLOB 'sqlite_*' AND type!='view' ORDER BY name LIMIT ?1",
        )
        .map_err(sqlite)?;
    let mut rows = list.query([MAX_SOURCE_TABLES + 1]).map_err(sqlite)?;
    let mut result = BTreeMap::new();
    let mut columns =
        db.prepare("SELECT name, type, pk, hidden FROM pragma_table_xinfo(?1, 'main') LIMIT ?2").map_err(sqlite)?;
    while let Some(row) = rows.next().map_err(sqlite)? {
        if result.len() == MAX_SOURCE_TABLES {
            return Err(incompatible("SQLite source exceeds the migration table bound"));
        }
        let name: String = row.get(0).map_err(sqlite)?;
        let table_type = row.get(1).map_err(sqlite)?;
        let without_rowid = row.get(2).map_err(sqlite)?;
        let strict = row.get(3).map_err(sqlite)?;
        let fields: Columns = columns
            .query_map(rusqlite::params![name, MAX_SOURCE_COLUMNS + 1], |column| {
                Ok((column.get(0)?, (column.get::<_, String>(1)?.to_ascii_uppercase(), column.get(2)?, column.get(3)?)))
            })
            .map_err(sqlite)?
            .collect::<rusqlite::Result<_>>()
            .map_err(sqlite)?;
        if fields.len() > MAX_SOURCE_COLUMNS {
            return Err(incompatible(format!("SQLite source table {name} exceeds the migration column bound")));
        }
        result.insert(name, (table_type, without_rowid, strict, fields));
    }
    Ok(result)
}

fn validate_table_shapes(actual: &TableShapes) -> Result<(), StorageError> {
    // Derive the active schema using the same initialization as a real
    // authority, on a separate in-memory database.
    let reference = Connection::open_in_memory().map_err(sqlite)?;
    let session = Session::new(&reference, "", None, false);
    schema::initialize_schema(&session).map_err(|_| incompatible("Cannot construct canonical SQLite source schema"))?;
    let expected = table_shapes(&reference)?;
    for table in actual.keys() {
        if !expected.contains_key(table) {
            return Err(incompatible(format!("SQLite source contains unknown table {table}")));
        }
    }
    for (table, shape) in &expected {
        let current =
            actual.get(table).ok_or_else(|| incompatible(format!("SQLite source is missing table {table}")))?;
        if current != shape {
            return Err(incompatible(format!(
                "SQLite source table {table} has incompatible columns, primary key or table kind"
            )));
        }
    }
    Ok(())
}

fn source_metadata(db: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    db.query_row("SELECT meta_value FROM storage_meta WHERE meta_key=?1", [key], |row| row.get(0)).optional()
}

/// Read a closed, checkpointed SQLite copy and identify it for subsequent import work.
/// This gate checks physical shape and source-table coverage; namespace codecs,
/// target verification and migration activation require separate proofs.
pub fn preflight_import_source(path: &Path) -> Result<Value, StorageError> {
    if !path.is_absolute() {
        return Err(StorageError::new("database_invalid_payload", "--db requires an absolute path"));
    }
    let data_dir = path.parent().ok_or_else(|| incompatible("SQLite source path requires a file name"))?;
    let _lease = crate::lease::lock_existing_for_readonly(data_dir)?;
    let companions = observe_companions(path)?;
    let mut file = open_snapshot_file(path)?;
    let identity = FileIdentity::from_metadata(file.metadata().map_err(source_unavailable)?)?;
    let db = immutable_connection(path)?;
    if observe_file(path)?.as_ref() != Some(&identity) {
        return Err(incompatible("SQLite source changed while opening preflight"));
    }
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; BEGIN;").map_err(sqlite)?;

    let catalog: Value = serde_json::from_str(LEGACY_INVENTORY).expect("generated migration plan inventory");
    let legacy_version = catalog["legacySourceSchemaVersion"].as_i64().expect("legacy schema version");
    let expected_version = schema::contract().version;
    let version = source_metadata(&db, "schema_version")
        .map_err(|_| incompatible("SQLite source schema version metadata is unavailable"))?
        .ok_or_else(|| incompatible("SQLite source schema version is missing"))?
        .parse::<i64>()
        .ok()
        .filter(|version| *version > 0)
        .ok_or_else(|| incompatible("SQLite source has an invalid source schema version"))?;
    let authority = source_metadata(&db, "authority_uuid")
        .map_err(|_| incompatible("SQLite source authority identity is unavailable"))?
        .and_then(|raw| uuid::Uuid::parse_str(&raw).ok())
        .filter(|value| !value.is_nil())
        .ok_or_else(|| incompatible("SQLite source authority UUID is missing or invalid"))?;
    if version != expected_version {
        let known = (legacy_version..expected_version).contains(&version)
            || schema::contract().migrations.iter().any(|(known, _)| *known == version && version < expected_version);
        return Err(incompatible(if known {
            format!("SQLite source schema version {version} requires {expected_version}; upgrade a disposable copy through the SQLite authority and run preflight again")
        } else {
            format!("SQLite source has unsupported source schema version {version}; expected {expected_version}")
        }));
    }
    let actual = table_shapes(&db)?;
    validate_table_shapes(&actual)?;
    let unsettled = crate::maintenance::settlement_counts(&db)?;
    if unsettled.as_object().expect("settlement counts").values().any(|count| count.as_i64() != Some(0)) {
        return Err(incompatible(format!("SQLite import source has unsettled work: {unsettled}")));
    }
    let patch_head: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM storage_conversation_turns
          WHERE projection_materialized_revision IS NOT NULL
             OR projection_checkpoint_revision IS NOT NULL
             OR projection_patch_count IS NOT 0 OR projection_patch_bytes IS NOT 0)",
            [],
            |row| row.get(0),
        )
        .map_err(sqlite)?;
    if patch_head {
        return Err(incompatible("SQLite import source retains a nonmaterialized Turn projection"));
    }

    let domains = catalog["domains"].as_array().expect("migration plan domains");
    let mut tables = Vec::with_capacity(actual.len());
    for table in actual.keys() {
        let legacy_domains: Vec<&str> = domains
            .iter()
            .filter(|domain| {
                domain["tables"]
                    .as_array()
                    .expect("migration domain tables")
                    .iter()
                    .any(|name| name.as_str() == Some(table.as_str()))
            })
            .map(|domain| domain["name"].as_str().expect("migration domain name"))
            .collect();
        let quoted = table.replace('"', "\"\"");
        let populated: bool = db
            .query_row(&format!(r#"SELECT EXISTS(SELECT 1 FROM main."{quoted}")"#), [], |row| row.get(0))
            .map_err(sqlite)?;
        if populated && legacy_domains.is_empty() {
            return Err(incompatible(format!(
                "SQLite source has a populated table {table} without a verified import disposition"
            )));
        }
        tables.push(json!({"table":table, "populated":populated, "legacyDomains":legacy_domains}));
    }

    let integrity: String = db.query_row("PRAGMA integrity_check(1)", [], |row| row.get(0)).map_err(sqlite)?;
    if integrity != "ok" || db.prepare("PRAGMA foreign_key_check").map_err(sqlite)?.exists([]).map_err(sqlite)? {
        return Err(incompatible("SQLite import source failed integrity or foreign key verification"));
    }
    drop(db);

    let mut hash = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    let mut bytes = (&mut file).take(identity.size);
    loop {
        let read = bytes.read(&mut buffer).map_err(source_unavailable)?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    if bytes.limit() != 0
        || FileIdentity::from_metadata(file.metadata().map_err(source_unavailable)?)? != identity
        || observe_file(path)?.as_ref() != Some(&identity)
        || observe_companions(path)? != companions
    {
        return Err(incompatible("SQLite source changed during preflight"));
    }
    Ok(json!({
        "ok": true,
        "scope": "sqlite-import-source-preflight",
        "authorityUuid": authority.to_string(),
        "schemaVersion": version,
        "sourceSha256": hex::encode(hash.finalize()),
        "sourceBytes": identity.size,
        "legacyPlanId": catalog["planId"],
        "legacyPlanSourceSchemaVersion": legacy_version,
        "tables": tables,
    }))
}
