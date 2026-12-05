//! Read-only admission and identity for an offline SQLite import snapshot.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::error::StorageError;
use crate::schema;
use crate::session::Session;

const LEGACY_INVENTORY: &str = include_str!("../../../contracts/generated_sqlite_import_plan_inventory_v1.json");
static IMPORT_CONTRACT: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../contracts/tofudb_ir_v1.json"))
        .expect("TofuDB offline migration contract")
});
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

fn generic_record_witness(db: &Connection, namespace: &str, key: &str) -> Result<Value, StorageError> {
    let migration = &IMPORT_CONTRACT["offlineMigration"];
    let operator = &migration["operatorSession"];
    let excluded = operator["excludedRecordNamespaces"].as_array().expect("record namespace list");
    let prefixes = operator["excludedRecordPrefixes"].as_array().expect("record prefix list");
    if namespace.is_empty()
        || namespace.chars().count() > 128
        || namespace == crate::ops::archives::CONTINUATION_RECORD_NAMESPACE
        || excluded.iter().any(|candidate| candidate.as_str() == Some(namespace))
        || prefixes.iter().any(|candidate| namespace.starts_with(candidate.as_str().expect("record prefix")))
    {
        return Err(StorageError::new(
            "database_invalid_payload",
            "record namespace requires its domain migration adapter",
        ));
    }
    let key_bound = IMPORT_CONTRACT["physicalBounds"]["maximumEntityKeyBytes"].as_u64().expect("entity key bound");
    if (2 + namespace.len() + key.len()) as u64 > key_bound {
        return Err(StorageError::new("database_invalid_payload", "record identity exceeds the migration key bound"));
    }
    let json_bound = migration["documentImport"]["maximumJSONBytes"].as_i64().expect("migration JSON bound");
    let Some((bytes, version, updated_at_ms)) = db
        .query_row(
            "SELECT CASE WHEN typeof(value_json) IN ('text', 'blob')
                          AND length(CAST(value_json AS BLOB)) <= ?3
                        THEN CAST(value_json AS BLOB) END,
                    version, updated_at_ms
               FROM storage_records WHERE namespace = ?1 AND record_key = ?2",
            params![namespace, key, json_bound],
            |row| Ok((row.get::<_, Option<Vec<u8>>>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)),
        )
        .optional()
        .map_err(sqlite)?
    else {
        return Err(StorageError::new("database_not_found", "migration source record was not found"));
    };
    let raw = bytes
        .as_deref()
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .ok_or_else(|| incompatible("SQLite migration record JSON has invalid storage, encoding or size"))?;
    if version <= 0 || updated_at_ms <= 0 || serde_json::from_str::<Value>(raw).is_err() {
        return Err(incompatible("SQLite migration record has invalid JSON or metadata"));
    }
    Ok(json!({
        "namespace": namespace,
        "key": key,
        "value_json": raw,
        "version": version,
        "updated_at_ms": updated_at_ms,
    }))
}

fn conversation_witness(db: &Connection, id: &str, owner_user_id: i64) -> Result<Value, StorageError> {
    if id.is_empty() || id.chars().count() > 256 || owner_user_id <= 0 {
        return Err(StorageError::new(
            "database_invalid_payload",
            "conversation witness requires a valid id and positive owner",
        ));
    }
    let row_bound =
        IMPORT_CONTRACT["offlineMigration"]["maximumSourceRowBytes"].as_i64().expect("migration source row bound");
    // The v29 source row accounting includes all four integer columns.
    let text_bound = row_bound - 4 * std::mem::size_of::<i64>() as i64;
    let selected = db
        .query_row(
            "SELECT id, user_id, CASE WHEN bounded THEN title END, created_at_ms, updated_at_ms,
                CASE WHEN bounded AND typeof(settings_json) IN ('text', 'blob')
                     THEN CAST(settings_json AS BLOB) END, rev
           FROM (
             SELECT id, user_id, title, created_at_ms, updated_at_ms, settings_json, rev,
                    length(CAST(id AS BLOB)) + length(CAST(title AS BLOB))
                      + length(CAST(settings_json AS BLOB)) <= ?3 AS bounded
               FROM storage_conversations WHERE id = ?1 AND user_id = ?2
           )",
            params![id, owner_user_id, text_bound],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, Option<Vec<u8>>>(5)?,
                    row.get::<_, i64>(6)?,
                ))
            },
        )
        .optional()
        .map_err(sqlite)?;
    let Some((id, user_id, title, created_at_ms, updated_at_ms, settings_bytes, rev)) = selected else {
        return Err(StorageError::new(
            "database_not_found",
            "migration source conversation was not found for that owner",
        ));
    };
    let (Some(title), Some(settings_bytes)) = (title, settings_bytes) else {
        return Err(incompatible("SQLite migration conversation settings storage or row size is invalid"));
    };
    let settings_json = String::from_utf8(settings_bytes)
        .map_err(|_| incompatible("SQLite migration conversation settings are not UTF-8"))?;
    Ok(json!({
        "id": id, "user_id": user_id, "title": title, "created_at_ms": created_at_ms,
        "updated_at_ms": updated_at_ms, "settings_json": settings_json, "rev": rev,
    }))
}

fn turn_witness(db: &Connection, id: &str, owner_user_id: i64) -> Result<Value, StorageError> {
    if id.is_empty() || id.chars().count() > 128 || owner_user_id <= 0 {
        return Err(StorageError::new(
            "database_invalid_payload",
            "turn witness requires a valid id and positive owner",
        ));
    }
    let row_bound = IMPORT_CONTRACT["offlineMigration"]["maximumSourceWideRowBytes"]
        .as_i64()
        .expect("migration wide source row bound");
    // The v29 row count charges eight bytes for integers and nulls.
    let variable_bound = row_bound - 6 * std::mem::size_of::<i64>() as i64;
    let selected = db
        .query_row(
            "SELECT turn_id, conversation_id, user_id, presentation_id, lane_id, parent_turn_id,
                ordinal, actor, kind, run_id, status, current_attempt_id,
                CAST(projection_json AS BLOB) AS projection_bytes, projection_revision,
                model_context_display_offset, CAST(settlement_json AS BLOB) AS settlement_bytes,
                created_at, updated_at
           FROM storage_conversation_turns
          WHERE turn_id = ?1 AND user_id = ?2
            AND typeof(projection_json) IN ('text', 'blob')
            AND typeof(settlement_json) IN ('text', 'blob')
            AND length(CAST(turn_id AS BLOB)) + length(CAST(conversation_id AS BLOB))
                + length(CAST(presentation_id AS BLOB)) + length(CAST(lane_id AS BLOB))
                + COALESCE(length(CAST(parent_turn_id AS BLOB)), 8)
                + length(CAST(actor AS BLOB)) + length(CAST(kind AS BLOB))
                + length(CAST(run_id AS BLOB)) + length(CAST(status AS BLOB))
                + COALESCE(length(CAST(current_attempt_id AS BLOB)), 8)
                + length(CAST(projection_json AS BLOB)) + length(CAST(settlement_json AS BLOB)) <= ?3",
            params![id, owner_user_id, variable_bound],
            |row| {
                Ok((
                    json!({
                        "turn_id": row.get::<_, String>("turn_id")?,
                        "conversation_id": row.get::<_, String>("conversation_id")?,
                        "user_id": row.get::<_, i64>("user_id")?,
                        "presentation_id": row.get::<_, String>("presentation_id")?,
                        "lane_id": row.get::<_, String>("lane_id")?,
                        "parent_turn_id": row.get::<_, Option<String>>("parent_turn_id")?,
                        "ordinal": row.get::<_, i64>("ordinal")?,
                        "actor": row.get::<_, String>("actor")?,
                        "kind": row.get::<_, String>("kind")?,
                        "run_id": row.get::<_, String>("run_id")?,
                        "status": row.get::<_, String>("status")?,
                        "current_attempt_id": row.get::<_, Option<String>>("current_attempt_id")?,
                        "projection_revision": row.get::<_, i64>("projection_revision")?,
                        "model_context_display_offset": row.get::<_, i64>("model_context_display_offset")?,
                        "created_at": row.get::<_, i64>("created_at")?,
                        "updated_at": row.get::<_, i64>("updated_at")?,
                    }),
                    row.get::<_, Vec<u8>>("projection_bytes")?,
                    row.get::<_, Vec<u8>>("settlement_bytes")?,
                ))
            },
        )
        .optional()
        .map_err(sqlite)?;
    let Some((mut document, projection, settlement)) = selected else {
        let owned = db
            .prepare("SELECT 1 FROM storage_conversation_turns WHERE turn_id = ?1 AND user_id = ?2")
            .map_err(sqlite)?
            .exists(params![id, owner_user_id])
            .map_err(sqlite)?;
        return Err(if owned {
            incompatible("SQLite migration turn JSON storage or row size is invalid")
        } else {
            StorageError::new("database_not_found", "migration source turn was not found for that owner")
        });
    };
    for (field, bytes) in [("projection_json", projection), ("settlement_json", settlement)] {
        document[field] = Value::String(
            String::from_utf8(bytes).map_err(|_| incompatible("SQLite migration turn JSON is not UTF-8"))?,
        );
    }
    Ok(document)
}

enum SourcePoint<'a> {
    Record { namespace: &'a str, key: &'a str },
    Conversation { id: &'a str, owner_user_id: i64 },
    Turn { id: &'a str, owner_user_id: i64 },
}

/// Read a closed, checkpointed SQLite copy and identify it for subsequent import work.
/// This gate checks physical shape and source-table coverage; namespace codecs,
/// target verification and migration activation require separate proofs.
pub fn preflight_import_source(path: &Path) -> Result<Value, StorageError> {
    preflight(path, None)
}

/// Read one generic replay document under the same lease and snapshot as its fingerprint.
pub fn preflight_import_record(path: &Path, namespace: &str, key: &str) -> Result<Value, StorageError> {
    preflight(path, Some(SourcePoint::Record { namespace, key }))
}

/// Read the seven v29 conversation header columns under the admitted source snapshot.
pub fn preflight_import_conversation(path: &Path, id: &str, owner_user_id: i64) -> Result<Value, StorageError> {
    preflight(path, Some(SourcePoint::Conversation { id, owner_user_id }))
}

/// Read one active Turn's stored v29 replay row under the admitted source snapshot.
pub fn preflight_import_turn(path: &Path, id: &str, owner_user_id: i64) -> Result<Value, StorageError> {
    preflight(path, Some(SourcePoint::Turn { id, owner_user_id }))
}

fn preflight(path: &Path, point: Option<SourcePoint<'_>>) -> Result<Value, StorageError> {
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
    let witness = match point {
        Some(SourcePoint::Record { namespace, key }) => Some(("record", generic_record_witness(&db, namespace, key)?)),
        Some(SourcePoint::Conversation { id, owner_user_id }) => {
            Some(("conversation", conversation_witness(&db, id, owner_user_id)?))
        }
        Some(SourcePoint::Turn { id, owner_user_id }) => Some(("turn", turn_witness(&db, id, owner_user_id)?)),
        None => None,
    };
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
    let mut result = json!({
        "ok": true,
        "scope": "sqlite-import-source-preflight",
        "authorityUuid": authority.to_string(),
        "schemaVersion": version,
        "sourceSha256": hex::encode(hash.finalize()),
        "sourceBytes": identity.size,
        "legacyPlanId": catalog["planId"],
        "legacyPlanSourceSchemaVersion": legacy_version,
        "tables": tables,
    });
    if let Some((field, witness)) = witness {
        result[field] = witness;
    }
    Ok(result)
}
