//! Schema creation and forward migration replayed from
//! `contracts/sql_authority_schema_v1.json` (`schema::initialize_schema`).

use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

use crate::error::{internal, OpResult, StorageError};
use crate::params;
use crate::session::Session;

const SCHEMA_CONTRACT: &str = include_str!("../../../contracts/sql_authority_schema_v1.json");

pub const OBSOLETE_DEFERRED_INDEX_NAMES: &[&str] = &[
    "idx_storage_conversation_turns_order",
    "idx_storage_events_retention",
    "idx_storage_events_retention_v2",
    "idx_storage_knowledge_assets_document",
    "idx_storage_knowledge_chunks_document",
    "idx_tenant_users_email",
    "storage_events_task_idx",
];

pub struct SchemaContract {
    pub version: i64,
    pub tables: Vec<String>,
    pub migrations: Vec<(i64, Vec<String>)>,
    pub chunk_schema: Vec<String>,
    pub post_migration_indexes: Vec<String>,
    pub deferred_indexes: Vec<String>,
    pub retired_tables: Vec<String>,
    retired_table_probes: Vec<(String, Regex)>,
}

fn strings(value: &Value) -> Vec<String> {
    value.as_array().expect("contract list").iter().map(|item| item.as_str().expect("statement").to_owned()).collect()
}

pub fn contract() -> &'static SchemaContract {
    static CONTRACT: OnceLock<SchemaContract> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        let document: Value = serde_json::from_str(SCHEMA_CONTRACT).expect("schema contract is JSON");
        let mut migrations: Vec<(i64, Vec<String>)> = document["migrations"]
            .as_object()
            .expect("migrations")
            .iter()
            .map(|(version, statements)| (version.parse().expect("version"), strings(statements)))
            .collect();
        migrations.sort_by_key(|(version, _)| *version);
        let retired_tables = strings(&document["retiredTables"]);
        let retired_table_probes = retired_tables
            .iter()
            .filter_map(|retired| {
                Regex::new(&format!(r"(^|[^A-Za-z0-9_]){}([^A-Za-z0-9_]|$)", regex::escape(retired)))
                    .ok()
                    .map(|probe| (retired.clone(), probe))
            })
            .collect();
        SchemaContract {
            version: document["schemaVersion"].as_i64().expect("schemaVersion"),
            tables: strings(&document["tables"]),
            migrations,
            chunk_schema: strings(&document["chunkSchema"]),
            post_migration_indexes: strings(&document["postMigrationIndexes"]),
            deferred_indexes: strings(&document["deferredIndexes"]),
            retired_tables,
            retired_table_probes,
        }
    })
}

fn migration(version: i64) -> &'static [String] {
    contract().migrations.iter().find(|(v, _)| *v == version).map(|(_, s)| s.as_slice()).unwrap_or(&[])
}

/// `_sql_for_backend` for SQLite: the logical JSONDOC type is TEXT.
pub fn render_sqlite(sql: &str) -> String {
    static JSONDOC: OnceLock<Regex> = OnceLock::new();
    JSONDOC
        .get_or_init(|| Regex::new(r"\bJSONDOC\b").expect("static JSONDOC regex"))
        .replace_all(sql, "TEXT")
        .into_owned()
}

/// `_sql_for_backend` for PostgreSQL: JSONDOC -> JSONB, BLOB -> BYTEA, strip WITHOUT ROWID.
pub fn render_postgres(sql: &str) -> String {
    static JSONDOC: OnceLock<Regex> = OnceLock::new();
    static BLOB: OnceLock<Regex> = OnceLock::new();
    let step1 = BLOB.get_or_init(|| Regex::new(r"\bBLOB\b").expect("static BLOB regex")).replace_all(sql, "BYTEA");
    let step2 =
        JSONDOC.get_or_init(|| Regex::new(r"\bJSONDOC\b").expect("static JSONDOC regex")).replace_all(&step1, "JSONB");
    step2.replace(" WITHOUT ROWID", "")
}

pub fn render_for_backend(backend: &str, sql: &str) -> String {
    if backend == "postgres" {
        render_postgres(sql)
    } else {
        render_sqlite(sql)
    }
}

pub fn deferred_index_statements_postgres() -> Vec<String> {
    contract().deferred_indexes.iter().map(|sql| render_postgres(sql)).collect()
}

fn render_post_migration_index_postgres(sql: &str) -> String {
    if sql.contains("idx_swarm_sessions_run") {
        return "CREATE INDEX IF NOT EXISTS idx_swarm_sessions_run ON swarm_sessions USING hash(task_id)".to_owned();
    }
    if sql.contains("idx_swarm_mailbox_run") {
        return "CREATE INDEX IF NOT EXISTS idx_swarm_mailbox_run \
                ON storage_records USING hash(((value_json -> 'binding' ->> 'swarmRunId'))) \
                WHERE namespace = 'swarm.run_messages.v1'"
            .to_owned();
    }
    if sql.contains("idx_swarm_mailbox_disposed_key") {
        return "CREATE INDEX IF NOT EXISTS idx_swarm_mailbox_disposed_key \
                ON storage_records USING hash(((value_json -> 'binding' ->> 'swarmKey'))) \
                WHERE namespace = 'swarm.run_messages.v1' \
                AND ((value_json ->> 'runDisposition')) IS NOT NULL"
            .to_owned();
    }
    render_postgres(sql)
}

fn column_exists(session: &Session<'_>, table: &str, column: &str) -> OpResult<bool> {
    if session.backend == "postgres" {
        return Ok(session
            .fetch_one(
                "SELECT 1 AS present FROM information_schema.columns \
                 WHERE table_schema = current_schema() AND table_name = ? AND column_name = ?",
                &params![table, column],
            )?
            .is_some());
    }
    let rows = session.fetch_all(&format!("PRAGMA table_info(\"{table}\")"), &[])?;
    Ok(rows.iter().any(|row| row.text("name") == column))
}

fn table_exists(session: &Session<'_>, table: &str) -> OpResult<bool> {
    if session.backend == "postgres" {
        return Ok(session
            .fetch_one(
                "SELECT 1 AS present FROM information_schema.tables \
                 WHERE table_schema = current_schema() AND table_name = ?",
                &params![table],
            )?
            .is_some());
    }
    Ok(session
        .fetch_one("SELECT 1 AS present FROM sqlite_master WHERE type = 'table' AND name = ?", &params![table])?
        .is_some())
}

fn statement_already_applied(session: &Session<'_>, statement: &str) -> OpResult<bool> {
    for (retired, probe) in &contract().retired_table_probes {
        if probe.is_match(statement) && !table_exists(session, retired)? {
            return Ok(true);
        }
    }
    static ADD_COLUMN: OnceLock<Regex> = OnceLock::new();
    let pattern = ADD_COLUMN.get_or_init(|| {
        Regex::new(r"(?i)^\s*ALTER\s+TABLE\s+([A-Za-z_][A-Za-z0-9_]*)\s+ADD\s+COLUMN\s+([A-Za-z_][A-Za-z0-9_]*)\b")
            .expect("static ALTER TABLE ADD COLUMN regex")
    });
    match pattern.captures(statement) {
        None => Ok(false),
        Some(captures) => column_exists(session, &captures[1], &captures[2]),
    }
}

fn v32_table_statements(table: &str) -> Vec<&'static str> {
    let temp = format!("{table}_v32");
    migration(32)
        .iter()
        .map(String::as_str)
        .filter(|stmt| stmt.contains(&temp) || stmt.ends_with(&format!(" {table}")))
        .collect()
}

fn apply_v32_missing_user_id(session: &Session<'_>) -> OpResult<()> {
    for table in ["paper_reports", "paper_translations", "paper_podcasts", "paper_notes"] {
        if !column_exists(session, table, "user_id")? {
            for statement in v32_table_statements(table) {
                session.execute(&render_for_backend(session.backend, statement), &[])?;
            }
        }
    }
    Ok(())
}

/// `schema.initialize_schema` for SQLite and PostgreSQL backends.
pub fn initialize_schema(session: &Session<'_>) -> OpResult<()> {
    let schema = contract();
    for sql in &schema.tables {
        session.execute(&render_for_backend(session.backend, sql), &[])?;
    }
    let current =
        session.fetch_one("SELECT meta_value FROM storage_meta WHERE meta_key = ?", &params!["schema_version"])?;
    let current_version = match &current {
        Some(row) => match row.get("meta_value").as_int() {
            Some(version) => Some(version),
            None => return internal("invalid literal for int() with base 10"),
        },
        None => None,
    };
    if current_version.is_none_or(|version| version >= 32) {
        apply_v32_missing_user_id(session)?;
    }
    if current_version.is_none() {
        for statement in migration(64) {
            if !statement_already_applied(session, statement)? {
                session.execute(&render_for_backend(session.backend, statement), &[])?;
            }
        }
    }
    match current_version {
        None => {
            session.execute(
                "INSERT INTO storage_meta(meta_key, meta_value) VALUES (?, ?)",
                &params!["schema_version", schema.version.to_string()],
            )?;
        }
        Some(version) if version > schema.version => return internal("unsupported storage schema version"),
        Some(version) if version < schema.version => {
            for target in (version + 1)..=schema.version {
                if target == 32 {
                    apply_v32_missing_user_id(session)?;
                    continue;
                }
                for statement in migration(target) {
                    if statement_already_applied(session, statement)? {
                        continue;
                    }
                    session.execute(&render_for_backend(session.backend, statement), &[])?;
                }
            }
            session.execute(
                "UPDATE storage_meta SET meta_value = ? WHERE meta_key = ?",
                &params![schema.version.to_string(), "schema_version"],
            )?;
        }
        Some(_) => {}
    }
    for sql in &schema.chunk_schema {
        session.execute(&render_for_backend(session.backend, sql), &[])?;
    }
    for sql in &schema.post_migration_indexes {
        if session.backend == "postgres" {
            session.execute(&render_post_migration_index_postgres(sql), &[])?;
        } else {
            session.execute(sql, &[])?;
        }
    }
    if session.backend == "postgres" {
        session.execute(
            "CREATE INDEX IF NOT EXISTS idx_storage_records_key_c \
             ON storage_records(namespace, record_key COLLATE \"C\")",
            &[],
        )?;
        session.execute(
            "CREATE INDEX IF NOT EXISTS idx_project_dispatch_record_range \
             ON storage_records(namespace, record_key COLLATE \"C\") \
             WHERE namespace IN ('project.dispatch.documents.v2','project.dispatch.heads.v2')",
            &[],
        )?;
        session.execute(
            "CREATE INDEX IF NOT EXISTS idx_turn_ledger_record_range \
             ON storage_records(namespace, record_key COLLATE \"C\") \
             WHERE namespace LIKE 'turn.ledger.%'",
            &[],
        )?;
    }
    Ok(())
}

/// `schema.validate_schema_version`: verify schema version without executing DDL.
pub fn validate_schema_version(session: &Session<'_>) -> Result<i64, StorageError> {
    let required = contract().version;
    let current = session
        .fetch_one("SELECT meta_value FROM storage_meta WHERE meta_key = ?", &params!["schema_version"])
        .map_err(|_| {
            StorageError::new("database_integrity", "PostgreSQL storage schema is unavailable; run the migration job")
        })?;
    let Some(row) = current else {
        return Err(StorageError::new(
            "database_integrity",
            format!("PostgreSQL storage schema version None does not match required version {required}; run the migration job"),
        ));
    };
    let Some(version) = row.get("meta_value").as_int() else {
        return Err(StorageError::new(
            "database_integrity",
            "PostgreSQL storage schema version is invalid; run the migration job",
        ));
    };
    if version != required {
        return Err(StorageError::new(
            "database_integrity",
            format!("PostgreSQL storage schema version {version} does not match required version {required}; run the migration job"),
        ));
    }
    Ok(version)
}

/// Parse the index name from `CREATE [UNIQUE] INDEX [CONCURRENTLY] [IF NOT EXISTS] <name> ...`.
pub fn deferred_index_name(statement: &str) -> String {
    let mut tokens = statement.split_whitespace();
    let Some(first) = tokens.next() else { return String::new() };
    if !first.eq_ignore_ascii_case("CREATE") {
        return String::new();
    }
    let Some(mut next) = tokens.next() else { return String::new() };
    if next.eq_ignore_ascii_case("UNIQUE") {
        let Some(after_unique) = tokens.next() else { return String::new() };
        next = after_unique;
    }
    if !next.eq_ignore_ascii_case("INDEX") {
        return String::new();
    }
    let Some(mut candidate) = tokens.next() else { return String::new() };
    if candidate.eq_ignore_ascii_case("CONCURRENTLY") {
        let Some(after_conc) = tokens.next() else { return String::new() };
        candidate = after_conc;
    }
    if candidate.eq_ignore_ascii_case("IF") {
        let (Some(not_tok), Some(exists_tok), Some(name)) = (tokens.next(), tokens.next(), tokens.next()) else {
            return String::new();
        };
        if not_tok.eq_ignore_ascii_case("NOT") && exists_tok.eq_ignore_ascii_case("EXISTS") {
            return name.trim_matches('"').to_owned();
        }
        return String::new();
    }
    candidate.trim_matches('"').to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn initializes_current_schema_and_migrates_from_v70() {
        let connection = Connection::open_in_memory().unwrap();
        let session = Session::new(&connection, "test", None, true);
        initialize_schema(&session).unwrap();
        let version = session
            .fetch_one("SELECT meta_value FROM storage_meta WHERE meta_key = ?", &params!["schema_version"])
            .unwrap()
            .unwrap()
            .text("meta_value");
        let current_version = contract().version.to_string();
        assert_eq!(version, current_version);
        assert!(table_exists(&session, "swarm_run_lifecycle").unwrap());
        assert!(column_exists(&session, "orchestration_runs", "resident_role_cursor").unwrap());
        for index in [
            "idx_swarm_lifecycle_key",
            "idx_swarm_sessions_run",
            "idx_swarm_mailbox_run",
            "idx_swarm_mailbox_disposed_key",
        ] {
            assert!(session.index_exists(index).unwrap(), "missing {index}");
        }
        assert!(contract()
            .deferred_indexes
            .iter()
            .any(|s| deferred_index_name(s) == "idx_storage_command_receipts_v2_committed"));

        // Simulate v70 without the lifecycle tables, indexes, or resident role cursor.
        session.execute("DROP TABLE swarm_run_lifecycle", &[]).unwrap();
        session.execute("ALTER TABLE orchestration_runs DROP COLUMN resident_role_cursor", &[]).unwrap();
        for index in ["idx_swarm_sessions_run", "idx_swarm_mailbox_run", "idx_swarm_mailbox_disposed_key"] {
            session.execute(&format!("DROP INDEX {index}"), &[]).unwrap();
        }
        session
            .execute("UPDATE storage_meta SET meta_value = ? WHERE meta_key = ?", &params!["70", "schema_version"])
            .unwrap();
        initialize_schema(&session).unwrap();
        let upgraded = session
            .fetch_one("SELECT meta_value FROM storage_meta WHERE meta_key = ?", &params!["schema_version"])
            .unwrap()
            .unwrap()
            .text("meta_value");
        assert_eq!(upgraded, current_version);
        assert!(table_exists(&session, "swarm_run_lifecycle").unwrap());
        assert!(column_exists(&session, "orchestration_runs", "resident_role_cursor").unwrap());
        assert!(session.index_exists("idx_swarm_lifecycle_key").unwrap());
        assert!(session.index_exists("idx_swarm_mailbox_disposed_key").unwrap());
    }

    #[test]
    fn v32_migration_rebuilds_only_tables_missing_user_id() {
        let connection = Connection::open_in_memory().unwrap();
        let session = Session::new(&connection, "test", None, true);
        initialize_schema(&session).unwrap();

        // Simulate partial v32 state (schema_version already >= 32): `paper_reports`
        // already has `user_id = 42`, while `paper_notes` is still on pre-v32 schema
        // without `user_id`.
        session
            .execute(
                "INSERT INTO paper_reports \
                 (user_id, paper_hash, lang, report, model, meta, created_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
                &params![42i64, "hash-42", "en", "Keep Owner", "m", "{}", 1_000i64],
            )
            .unwrap();
        session.execute("DROP TABLE paper_notes", &[]).unwrap();
        session
            .execute(
                "CREATE TABLE paper_notes (\
                 id TEXT PRIMARY KEY, \
                 paper_hash TEXT NOT NULL DEFAULT '', \
                 lang TEXT NOT NULL DEFAULT '', \
                 anchor TEXT NOT NULL DEFAULT '{}', \
                 note TEXT NOT NULL DEFAULT '', \
                 created_at BIGINT NOT NULL, \
                 updated_at BIGINT NOT NULL\
                 )",
                &[],
            )
            .unwrap();
        session
            .execute(
                "INSERT INTO paper_notes (id, paper_hash, lang, anchor, note, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
                &params!["note-1", "paper-1", "en", "{}", "legacy note", 1_000i64, 2_000i64],
            )
            .unwrap();

        initialize_schema(&session).unwrap();

        assert!(column_exists(&session, "paper_notes", "user_id").unwrap());
        let preserved = session
            .fetch_one("SELECT user_id FROM paper_reports WHERE paper_hash = ?", &params!["hash-42"])
            .unwrap()
            .expect("paper_reports row must survive partial v32 migration");
        assert_eq!(
            preserved.int("user_id").unwrap(),
            42,
            "paper_reports already had user_id and must NOT be rebuilt back to user_id=1"
        );
        let migrated_note = session
            .fetch_one("SELECT user_id, note FROM paper_notes WHERE id = ?", &params!["note-1"])
            .unwrap()
            .expect("paper_notes row must be preserved during v32 rebuild");
        assert_eq!(migrated_note.int("user_id").unwrap(), 1);
        assert_eq!(migrated_note.text("note"), "legacy note");
    }

    #[test]
    fn deferred_index_name_parses_unique_concurrently_and_if_not_exists() {
        assert_eq!(deferred_index_name("CREATE INDEX idx_plain ON t(a)"), "idx_plain");
        assert_eq!(deferred_index_name("CREATE UNIQUE INDEX idx_uniq ON t(a)"), "idx_uniq");
        assert_eq!(deferred_index_name("CREATE INDEX IF NOT EXISTS idx_ifne ON t(a)"), "idx_ifne");
        assert_eq!(deferred_index_name("CREATE UNIQUE INDEX IF NOT EXISTS idx_u_ifne ON t(a)"), "idx_u_ifne");
        assert_eq!(
            deferred_index_name(r#"CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS "idx_quoted" ON t(a)"#),
            "idx_quoted"
        );
        assert_eq!(deferred_index_name("ALTER TABLE t ADD COLUMN x INT"), "");
    }
}
