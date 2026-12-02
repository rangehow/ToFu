//! Strong, production-tuned SQLite 3.46 `AgentStorageBackend` (LangGraph `SqliteSaver`-style).
//!
//! ## Responsibility
//! Implements the exact same [`AgentStorageBackend`] trait over bundled SQLite 3.46
//! tuned to match `tofu-harness-db`'s `Durability::Strict` durability and 64 MiB cache budget:
//! - `PRAGMA journal_mode = WAL`
//! - `PRAGMA synchronous = FULL`
//! - `PRAGMA cache_size = -65536` (64 MiB page cache)
//! - `PRAGMA temp_store = MEMORY`
//! - `PRAGMA busy_timeout = 30000`
//! - Pooled connections keeping `Connection::prepare_cached` warm while allowing
//!   lock-free concurrent WAL readers and `BEGIN IMMEDIATE` + retry writers.
//! - Shared-parent relational branching (`branches` table with `parent_branch`,
//!   `fork_ordinal`, `fork_mem_seq`) + FTS5 (`unicode61`) + raw `f32` BLOB cosine scan + RRF.
//!
//! ## Invariants
//! - Every table enforces explicit multi-tenant `(tenant_id, owner_id)` scoping.
//! - Every step is chained with BLAKE3 (`compute_eval_merkle_step`) and verified
//!   end-to-end on context assembly.
//! - Branch-isolated memory queries strictly filter parent visibility by `id <= fork_mem_seq`
//!   so sibling branches never contaminate each other (`0.0%` leakage).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use rusqlite::{params, Connection, ErrorCode, OpenFlags};
use serde_json::Value;
use tofu_harness_db::Scope;

use crate::backend::{
    AgentBranchDiff, AgentCommitReceipt, AgentContextDelta, AgentCursor, AgentFrameInput,
    AgentMemoryHit, AgentMemoryQuery, AgentMergeOutcome, AgentStepRecord, AgentStepRole,
    AgentStepStatus, AgentStorageBackend,
};
use crate::{
    compute_eval_merkle_step, cosine_similarity_with_norms, decode_f32_le_into, dir_size_bytes,
    encode_f32_le, l2_norm, EvalError, EvalResult,
};

const ZERO_HASH: [u8; 32] = [0u8; 32];
const RRF_K: f64 = 60.0;

/// Opens a single tuned SQLite WAL/FULL connection with 64 MiB page cache.
pub fn open_tuned_sqlite_conn(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = FULL;
         PRAGMA cache_size = -65536;
         PRAGMA temp_store = MEMORY;
         PRAGMA busy_timeout = 30000;",
    )?;
    Ok(conn)
}

fn init_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS sessions (
            tenant_id   TEXT NOT NULL,
            owner_id    TEXT NOT NULL,
            session_id  TEXT NOT NULL,
            title       TEXT NOT NULL,
            PRIMARY KEY (tenant_id, owner_id, session_id)
        );
        CREATE TABLE IF NOT EXISTS branches (
            tenant_id     TEXT NOT NULL,
            owner_id      TEXT NOT NULL,
            session_id    TEXT NOT NULL,
            branch        TEXT NOT NULL,
            parent_branch TEXT,
            fork_ordinal  INTEGER NOT NULL DEFAULT -1,
            fork_mem_seq  INTEGER NOT NULL DEFAULT 0,
            generation    INTEGER NOT NULL DEFAULT 1,
            PRIMARY KEY (tenant_id, owner_id, session_id, branch)
        );
        CREATE TABLE IF NOT EXISTS steps (
            tenant_id     TEXT NOT NULL,
            owner_id      TEXT NOT NULL,
            session_id    TEXT NOT NULL,
            branch        TEXT NOT NULL,
            ordinal       INTEGER NOT NULL,
            step_id       TEXT NOT NULL,
            role          TEXT NOT NULL,
            content       TEXT NOT NULL,
            token_input   INTEGER NOT NULL DEFAULT 0,
            token_output  INTEGER NOT NULL DEFAULT 0,
            status        TEXT NOT NULL,
            content_hash  BLOB NOT NULL,
            chain_digest  BLOB NOT NULL,
            PRIMARY KEY (tenant_id, owner_id, session_id, branch, ordinal)
        );
        CREATE INDEX IF NOT EXISTS idx_steps_branch_ord
            ON steps (tenant_id, owner_id, session_id, branch, ordinal);
        CREATE TABLE IF NOT EXISTS tool_effects (
            tenant_id       TEXT NOT NULL,
            owner_id        TEXT NOT NULL,
            session_id      TEXT NOT NULL,
            branch          TEXT NOT NULL,
            call_id         TEXT NOT NULL,
            tool_name       TEXT NOT NULL,
            args_hash       BLOB NOT NULL,
            state_json      TEXT NOT NULL,
            idempotency_key TEXT,
            PRIMARY KEY (tenant_id, owner_id, session_id, branch, call_id)
        );
        CREATE TABLE IF NOT EXISTS kv (
            tenant_id   TEXT NOT NULL,
            owner_id    TEXT NOT NULL,
            session_id  TEXT NOT NULL,
            branch      TEXT NOT NULL,
            k           TEXT NOT NULL,
            v_json      TEXT NOT NULL,
            PRIMARY KEY (tenant_id, owner_id, session_id, branch, k)
        );
        CREATE TABLE IF NOT EXISTS memories (
            id            INTEGER PRIMARY KEY AUTOINCREMENT,
            tenant_id     TEXT NOT NULL,
            owner_id      TEXT NOT NULL,
            session_id    TEXT NOT NULL,
            branch        TEXT NOT NULL,
            doc_id        TEXT NOT NULL,
            namespace     TEXT NOT NULL,
            text          TEXT NOT NULL,
            embedding     BLOB,
            norm          REAL NOT NULL DEFAULT 0.0,
            metadata_json TEXT NOT NULL,
            created_at_ms INTEGER NOT NULL DEFAULT 0,
            UNIQUE (tenant_id, owner_id, session_id, branch, doc_id)
        );
        CREATE INDEX IF NOT EXISTS idx_memories_branch
            ON memories (tenant_id, owner_id, session_id, branch, id);
        CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(
            text,
            tokenize = 'unicode61'
        );",
    )
}

#[derive(Clone, Debug)]
struct BranchMeta {
    parent_branch: Option<String>,
    fork_ordinal: i64,
    fork_mem_seq: i64,
}

#[derive(Clone, Debug)]
struct RawStepRow {
    ordinal: u64,
    step_id: String,
    role: String,
    content: String,
    status: String,
    content_hash: [u8; 32],
    chain_digest: [u8; 32],
}

/// Pooled SQLite connection guard returning the warm connection on drop.
struct PooledConn<'a> {
    pool: &'a Mutex<Vec<Connection>>,
    conn: Option<Connection>,
}

impl<'a> Deref for PooledConn<'a> {
    type Target = Connection;
    fn deref(&self) -> &Self::Target {
        self.conn.as_ref().expect("pooled conn always present")
    }
}

impl<'a> DerefMut for PooledConn<'a> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.conn.as_mut().expect("pooled conn always present")
    }
}

impl Drop for PooledConn<'_> {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            if let Ok(mut guard) = self.pool.lock() {
                guard.push(conn);
            }
        }
    }
}

/// Strong SQLite 3.46 WAL/FULL + FTS5 + BLOB cosine backend implementing [`AgentStorageBackend`].
pub struct SqliteWalBackend {
    root_dir: PathBuf,
    db_path: PathBuf,
    pool: Mutex<Vec<Connection>>,
}

impl SqliteWalBackend {
    /// Opens or creates a tuned SQLite store inside `root_dir`.
    pub fn open(root_dir: &Path) -> EvalResult<Self> {
        fs::create_dir_all(root_dir)?;
        let db_path = root_dir.join("agent_eval.db");
        let conn = open_tuned_sqlite_conn(&db_path)?;
        init_schema(&conn)?;
        Ok(Self {
            root_dir: root_dir.to_path_buf(),
            db_path,
            pool: Mutex::new(vec![conn]),
        })
    }

    fn acquire(&self) -> EvalResult<PooledConn<'_>> {
        let existing = self
            .pool
            .lock()
            .map_err(|_| EvalError::new("sqlite connection pool poisoned"))?
            .pop();
        let conn = match existing {
            Some(c) => c,
            None => open_tuned_sqlite_conn(&self.db_path)?,
        };
        Ok(PooledConn {
            pool: &self.pool,
            conn: Some(conn),
        })
    }

    /// Executes a `BEGIN IMMEDIATE` write closure with bounded retry on `SQLITE_BUSY`.
    fn with_write_tx<T, F>(&self, mut f: F) -> EvalResult<T>
    where
        F: FnMut(&Connection) -> EvalResult<T>,
    {
        let conn = self.acquire()?;
        let mut backoff_us = 200u64;
        for attempt in 0..200u32 {
            match conn.execute_batch("BEGIN IMMEDIATE") {
                Ok(()) => match f(&conn) {
                    Ok(val) => {
                        conn.execute_batch("COMMIT")?;
                        return Ok(val);
                    }
                    Err(err) => {
                        let _ = conn.execute_batch("ROLLBACK");
                        if err.0.contains("database is locked")
                            || err.0.contains("database table is locked")
                        {
                            thread::sleep(Duration::from_micros(backoff_us));
                            backoff_us = (backoff_us * 2).min(15_000);
                            continue;
                        }
                        return Err(err);
                    }
                },
                Err(rusqlite::Error::SqliteFailure(err, _))
                    if matches!(err.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
                        && attempt < 199 =>
                {
                    thread::sleep(Duration::from_micros(backoff_us));
                    backoff_us = (backoff_us * 2).min(15_000);
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err(EvalError::new("sqlite write transaction exhausted busy retries"))
    }

    /// Returns the total number of persisted completed steps on `branch` (helper for Scenario B).
    pub fn count_branch_steps(&self, scope: &Scope, session_id: &str, branch: &str) -> EvalResult<u64> {
        let conn = self.acquire()?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM steps
             WHERE tenant_id = ?1 AND owner_id = ?2 AND session_id = ?3 AND branch = ?4",
            params![scope.tenant_id, scope.owner_id, session_id, branch],
            |row| row.get(0),
        )?;
        Ok(count as u64)
    }
}

fn load_branch_meta(
    conn: &Connection,
    scope: &Scope,
    session_id: &str,
    branch: &str,
) -> EvalResult<BranchMeta> {
    let mut stmt = conn.prepare_cached(
        "SELECT parent_branch, fork_ordinal, fork_mem_seq
         FROM branches
         WHERE tenant_id = ?1 AND owner_id = ?2 AND session_id = ?3 AND branch = ?4",
    )?;
    let meta = stmt.query_row(
        params![scope.tenant_id, scope.owner_id, session_id, branch],
        |row| {
            Ok(BranchMeta {
                parent_branch: row.get(0)?,
                fork_ordinal: row.get(1)?,
                fork_mem_seq: row.get(2)?,
            })
        },
    )?;
    Ok(meta)
}

/// Returns `(last_ordinal, last_content_hash, last_chain_digest)` for `branch`,
/// falling back to `parent_branch` up to `fork_ordinal` when `branch` has no local steps yet.
fn load_branch_tip(
    conn: &Connection,
    scope: &Scope,
    session_id: &str,
    branch: &str,
    meta: &BranchMeta,
) -> EvalResult<(Option<u64>, [u8; 32], [u8; 32])> {
    let mut stmt = conn.prepare_cached(
        "SELECT ordinal, content_hash, chain_digest
         FROM steps
         WHERE tenant_id = ?1 AND owner_id = ?2 AND session_id = ?3 AND branch = ?4
         ORDER BY ordinal DESC
         LIMIT 1",
    )?;
    let local: Option<(i64, Vec<u8>, Vec<u8>)> = stmt
        .query_row(
            params![scope.tenant_id, scope.owner_id, session_id, branch],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .ok();
    if let Some((ord, ch, cd)) = local {
        return Ok((Some(ord as u64), blob_to_hash32(&ch)?, blob_to_hash32(&cd)?));
    }
    if let Some(ref parent) = meta.parent_branch {
        if meta.fork_ordinal >= 0 {
            let mut pstmt = conn.prepare_cached(
                "SELECT ordinal, content_hash, chain_digest
                 FROM steps
                 WHERE tenant_id = ?1 AND owner_id = ?2 AND session_id = ?3
                   AND branch = ?4 AND ordinal <= ?5
                 ORDER BY ordinal DESC
                 LIMIT 1",
            )?;
            let parent_tip: Option<(i64, Vec<u8>, Vec<u8>)> = pstmt
                .query_row(
                    params![
                        scope.tenant_id,
                        scope.owner_id,
                        session_id,
                        parent,
                        meta.fork_ordinal
                    ],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .ok();
            if let Some((ord, ch, cd)) = parent_tip {
                return Ok((Some(ord as u64), blob_to_hash32(&ch)?, blob_to_hash32(&cd)?));
            }
        }
    }
    Ok((None, ZERO_HASH, ZERO_HASH))
}

fn load_effective_steps(
    conn: &Connection,
    scope: &Scope,
    session_id: &str,
    branch: &str,
    meta: &BranchMeta,
) -> EvalResult<Vec<RawStepRow>> {
    let mut out = Vec::new();
    if let Some(ref parent) = meta.parent_branch {
        if meta.fork_ordinal >= 0 {
            let mut pstmt = conn.prepare_cached(
                "SELECT ordinal, step_id, role, content, status, content_hash, chain_digest
                 FROM steps
                 WHERE tenant_id = ?1 AND owner_id = ?2 AND session_id = ?3
                   AND branch = ?4 AND ordinal <= ?5
                 ORDER BY ordinal ASC",
            )?;
            let rows = pstmt.query_map(
                params![
                    scope.tenant_id,
                    scope.owner_id,
                    session_id,
                    parent,
                    meta.fork_ordinal
                ],
                decode_raw_step_row,
            )?;
            for r in rows {
                out.push(r?);
            }
        }
    }
    let mut stmt = conn.prepare_cached(
        "SELECT ordinal, step_id, role, content, status, content_hash, chain_digest
         FROM steps
         WHERE tenant_id = ?1 AND owner_id = ?2 AND session_id = ?3 AND branch = ?4
         ORDER BY ordinal ASC",
    )?;
    let rows = stmt.query_map(
        params![scope.tenant_id, scope.owner_id, session_id, branch],
        decode_raw_step_row,
    )?;
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

fn decode_raw_step_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawStepRow> {
    let ord: i64 = row.get(0)?;
    let step_id: String = row.get(1)?;
    let role: String = row.get(2)?;
    let content: String = row.get(3)?;
    let status: String = row.get(4)?;
    let ch_blob: Vec<u8> = row.get(5)?;
    let cd_blob: Vec<u8> = row.get(6)?;
    let mut content_hash = [0u8; 32];
    let mut chain_digest = [0u8; 32];
    if ch_blob.len() == 32 {
        content_hash.copy_from_slice(&ch_blob);
    }
    if cd_blob.len() == 32 {
        chain_digest.copy_from_slice(&cd_blob);
    }
    Ok(RawStepRow {
        ordinal: ord as u64,
        step_id,
        role,
        content,
        status,
        content_hash,
        chain_digest,
    })
}

fn blob_to_hash32(blob: &[u8]) -> EvalResult<[u8; 32]> {
    if blob.len() != 32 {
        return Err(EvalError::new(format!(
            "corrupt hash blob length {}, expected 32",
            blob.len()
        )));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(blob);
    Ok(out)
}

fn parse_role(s: &str) -> AgentStepRole {
    match s {
        "system" => AgentStepRole::System,
        "user" => AgentStepRole::User,
        "assistant" => AgentStepRole::Assistant,
        _ => AgentStepRole::Tool,
    }
}

fn parse_status(s: &str) -> AgentStepStatus {
    match s {
        "running" => AgentStepStatus::Running,
        "failed" => AgentStepStatus::Failed,
        _ => AgentStepStatus::Completed,
    }
}

/// Builds a safe FTS5 MATCH expression quoting each alphanumeric term joined by OR.
fn build_fts5_match_query(raw: &str) -> Option<String> {
    let mut terms: Vec<String> = Vec::new();
    let mut cur = String::new();
    for ch in raw.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            cur.push(ch.to_ascii_lowercase());
        } else if !cur.is_empty() {
            terms.push(format!("\"{}\"", std::mem::take(&mut cur)));
        }
    }
    if !cur.is_empty() {
        terms.push(format!("\"{cur}\""));
    }
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" OR "))
    }
}

impl AgentStorageBackend for SqliteWalBackend {
    fn backend_name(&self) -> &'static str {
        "sqlite-wal-full"
    }

    fn disk_footprint_bytes(&self) -> u64 {
        dir_size_bytes(&self.root_dir)
    }

    fn create_session(&self, scope: &Scope, session_id: &str, title: &str) -> EvalResult<()> {
        self.with_write_tx(|conn| {
            let mut s1 = conn.prepare_cached(
                "INSERT INTO sessions (tenant_id, owner_id, session_id, title)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            s1.execute(params![scope.tenant_id, scope.owner_id, session_id, title])?;
            let mut s2 = conn.prepare_cached(
                "INSERT INTO branches (tenant_id, owner_id, session_id, branch, parent_branch, fork_ordinal, fork_mem_seq, generation)
                 VALUES (?1, ?2, ?3, 'main', NULL, -1, 0, 1)",
            )?;
            s2.execute(params![scope.tenant_id, scope.owner_id, session_id])?;
            Ok(())
        })
    }

    fn fork_branch(
        &self,
        scope: &Scope,
        session_id: &str,
        from_branch: &str,
        new_branch: &str,
    ) -> EvalResult<()> {
        self.with_write_tx(|conn| {
            let max_ord: Option<i64> = conn.query_row(
                "SELECT MAX(ordinal) FROM steps
                 WHERE tenant_id = ?1 AND owner_id = ?2 AND session_id = ?3 AND branch = ?4",
                params![scope.tenant_id, scope.owner_id, session_id, from_branch],
                |row| row.get(0),
            )?;
            let max_mem_id: Option<i64> = conn.query_row(
                "SELECT MAX(id) FROM memories
                 WHERE tenant_id = ?1 AND owner_id = ?2 AND session_id = ?3 AND branch = ?4",
                params![scope.tenant_id, scope.owner_id, session_id, from_branch],
                |row| row.get(0),
            )?;
            let mut ins = conn.prepare_cached(
                "INSERT INTO branches (tenant_id, owner_id, session_id, branch, parent_branch, fork_ordinal, fork_mem_seq, generation)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1)",
            )?;
            ins.execute(params![
                scope.tenant_id,
                scope.owner_id,
                session_id,
                new_branch,
                from_branch,
                max_ord.unwrap_or(-1),
                max_mem_id.unwrap_or(0),
            ])?;
            Ok(())
        })
    }

    fn commit_frame(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
        frame: AgentFrameInput,
    ) -> EvalResult<AgentCommitReceipt> {
        self.with_write_tx(|conn| {
            let meta = load_branch_meta(conn, scope, session_id, branch)?;
            let (mut last_ord, mut prev_ch, mut prev_cd) =
                load_branch_tip(conn, scope, session_id, branch, &meta)?;

            let steps_appended = frame.steps.len();
            if !frame.steps.is_empty() {
                let mut stmt = conn.prepare_cached(
                    "INSERT INTO steps (
                        tenant_id, owner_id, session_id, branch, ordinal, step_id,
                        role, content, token_input, token_output, status, content_hash, chain_digest
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                )?;
                for step in &frame.steps {
                    let ord = last_ord.map_or(0, |o| o + 1);
                    let (ch, cd) = compute_eval_merkle_step(
                        &prev_ch,
                        &prev_cd,
                        &step.step_id,
                        ord,
                        step.role.as_str(),
                        &step.content,
                    );
                    stmt.execute(params![
                        scope.tenant_id,
                        scope.owner_id,
                        session_id,
                        branch,
                        ord as i64,
                        step.step_id,
                        step.role.as_str(),
                        step.content,
                        step.token_usage.input_tokens as i64,
                        step.token_usage.output_tokens as i64,
                        step.status.as_str(),
                        ch.as_slice(),
                        cd.as_slice(),
                    ])?;
                    last_ord = Some(ord);
                    prev_ch = ch;
                    prev_cd = cd;
                }
            }

            if !frame.tool_effects.is_empty() {
                let mut tstmt = conn.prepare_cached(
                    "INSERT OR REPLACE INTO tool_effects (
                        tenant_id, owner_id, session_id, branch, call_id,
                        tool_name, args_hash, state_json, idempotency_key
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                )?;
                for te in &frame.tool_effects {
                    let state_json = serde_json::to_string(&te.state)?;
                    tstmt.execute(params![
                        scope.tenant_id,
                        scope.owner_id,
                        session_id,
                        branch,
                        te.call_id,
                        te.tool_name,
                        te.args_hash.as_slice(),
                        state_json,
                        te.idempotency_key,
                    ])?;
                }
            }

            if !frame.memory_upserts.is_empty() {
                let mut find_old = conn.prepare_cached(
                    "SELECT id FROM memories
                     WHERE tenant_id = ?1 AND owner_id = ?2 AND session_id = ?3
                       AND branch = ?4 AND doc_id = ?5",
                )?;
                let mut del_fts =
                    conn.prepare_cached("DELETE FROM memories_fts WHERE rowid = ?1")?;
                let mut del_mem = conn.prepare_cached("DELETE FROM memories WHERE id = ?1")?;
                let mut ins_mem = conn.prepare_cached(
                    "INSERT INTO memories (
                        tenant_id, owner_id, session_id, branch, doc_id,
                        namespace, text, embedding, norm, metadata_json, created_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                )?;
                let mut ins_fts = conn.prepare_cached(
                    "INSERT INTO memories_fts (rowid, text) VALUES (?1, ?2)",
                )?;

                for mem in &frame.memory_upserts {
                    if let Ok(old_id) = find_old.query_row(
                        params![
                            scope.tenant_id,
                            scope.owner_id,
                            session_id,
                            branch,
                            mem.id
                        ],
                        |r| r.get::<_, i64>(0),
                    ) {
                        del_fts.execute(params![old_id])?;
                        del_mem.execute(params![old_id])?;
                    }
                    let (emb_blob, norm) = match &mem.embedding {
                        Some(v) => (Some(encode_f32_le(v)), l2_norm(v) as f64),
                        None => (None, 0.0),
                    };
                    let meta_json = serde_json::to_string(&mem.metadata)?;
                    ins_mem.execute(params![
                        scope.tenant_id,
                        scope.owner_id,
                        session_id,
                        branch,
                        mem.id,
                        mem.namespace,
                        mem.text,
                        emb_blob,
                        norm,
                        meta_json,
                        mem.created_at_ms as i64,
                    ])?;
                    let row_id = conn.last_insert_rowid();
                    ins_fts.execute(params![row_id, mem.text])?;
                }
            }

            if !frame.kv_puts.is_empty() {
                let mut kvstmt = conn.prepare_cached(
                    "INSERT OR REPLACE INTO kv (tenant_id, owner_id, session_id, branch, k, v_json)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )?;
                for (k, v) in &frame.kv_puts {
                    let v_json = serde_json::to_string(v)?;
                    kvstmt.execute(params![
                        scope.tenant_id,
                        scope.owner_id,
                        session_id,
                        branch,
                        k,
                        v_json
                    ])?;
                }
            }

            let mut bump = conn.prepare_cached(
                "UPDATE branches SET generation = generation + 1
                 WHERE tenant_id = ?1 AND owner_id = ?2 AND session_id = ?3 AND branch = ?4",
            )?;
            bump.execute(params![scope.tenant_id, scope.owner_id, session_id, branch])?;

            let total_steps = last_ord.map_or(0, |o| o + 1);
            Ok(AgentCommitReceipt {
                steps_appended,
                last_ordinal: last_ord,
                cursor: AgentCursor::Generic {
                    branch: branch.to_string(),
                    last_ordinal: last_ord.unwrap_or(0),
                    chain_digest: prev_cd,
                    total_steps,
                },
            })
        })
    }

    fn read_context_since(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
        cursor: Option<&AgentCursor>,
    ) -> EvalResult<AgentContextDelta> {
        let conn = self.acquire()?;
        let meta = load_branch_meta(&conn, scope, session_id, branch)?;
        let all_rows = load_effective_steps(&conn, scope, session_id, branch, &meta)?;
        let steps_scanned = all_rows.len() as u64;

        // Full cryptographic BLAKE3 Merkle verification from ordinal 0 (matched security strength
        // against `tofu-harness-db`'s certified O(delta) Merkle continuation).
        let mut prev_ch = ZERO_HASH;
        let mut prev_cd = ZERO_HASH;
        for row in &all_rows {
            let (exp_ch, exp_cd) = compute_eval_merkle_step(
                &prev_ch,
                &prev_cd,
                &row.step_id,
                row.ordinal,
                &row.role,
                &row.content,
            );
            if row.content_hash != exp_ch || row.chain_digest != exp_cd {
                return Err(EvalError::new(format!(
                    "SQLite Merkle chain verification failed at ordinal {}",
                    row.ordinal
                )));
            }
            prev_ch = exp_ch;
            prev_cd = exp_cd;
        }

        let min_ordinal = match cursor {
            Some(AgentCursor::Generic {
                branch: cur_b,
                last_ordinal,
                total_steps,
                ..
            }) if cur_b == branch && *total_steps > 0 => Some(*last_ordinal),
            _ => None,
        };

        let delta_steps: Vec<AgentStepRecord> = all_rows
            .iter()
            .filter(|r| min_ordinal.is_none_or(|lo| r.ordinal > lo))
            .map(|r| AgentStepRecord {
                step_id: r.step_id.clone(),
                ordinal: r.ordinal,
                role: parse_role(&r.role),
                content: r.content.clone(),
                status: parse_status(&r.status),
            })
            .collect();

        let total_steps = all_rows.len() as u64;
        let last_ordinal = all_rows.last().map_or(0, |r| r.ordinal);

        Ok(AgentContextDelta {
            steps: delta_steps,
            cursor: AgentCursor::Generic {
                branch: branch.to_string(),
                last_ordinal,
                chain_digest: prev_cd,
                total_steps,
            },
            full_rebuild: true,
            steps_scanned,
            total_steps,
        })
    }

    fn search_memory(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
        query: &AgentMemoryQuery,
    ) -> EvalResult<Vec<AgentMemoryHit>> {
        if query.top_k == 0 {
            return Ok(Vec::new());
        }
        let conn = self.acquire()?;
        let meta = load_branch_meta(&conn, scope, session_id, branch)?;
        let mut rrf_scores: HashMap<String, f64> = HashMap::new();

        // Collect local doc_ids so branch-local updates shadow parent doc_ids cleanly.
        let mut local_ids: HashSet<String> = HashSet::new();
        if meta.parent_branch.is_some() {
            let mut lstmt = conn.prepare_cached(
                "SELECT doc_id FROM memories
                 WHERE tenant_id = ?1 AND owner_id = ?2 AND session_id = ?3 AND branch = ?4",
            )?;
            let rows = lstmt.query_map(
                params![scope.tenant_id, scope.owner_id, session_id, branch],
                |r| r.get::<_, String>(0),
            )?;
            for r in rows {
                local_ids.insert(r?);
            }
        }

        // 1. FTS5 BM25 lexical search strictly scoped to visible branch + parent prefix.
        if let Some(ref raw_text) = query.text {
            if let Some(match_expr) = build_fts5_match_query(raw_text) {
                let fts_limit = (query.top_k * 6).max(32) as i64;
                let mut rank = 0usize;
                if let Some(ref parent) = meta.parent_branch {
                    let mut stmt = conn.prepare_cached(
                        "SELECT m.doc_id, m.branch
                         FROM memories_fts f
                         JOIN memories m ON m.id = f.rowid
                         WHERE memories_fts MATCH ?1
                           AND m.tenant_id = ?2 AND m.owner_id = ?3 AND m.session_id = ?4
                           AND (m.branch = ?5 OR (m.branch = ?6 AND m.id <= ?7))
                         ORDER BY bm25(memories_fts) ASC
                         LIMIT ?8",
                    )?;
                    let rows = stmt.query_map(
                        params![
                            match_expr,
                            scope.tenant_id,
                            scope.owner_id,
                            session_id,
                            branch,
                            parent,
                            meta.fork_mem_seq,
                            fts_limit
                        ],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                    )?;
                    let mut seen_lex: HashSet<String> = HashSet::new();
                    for row in rows {
                        let (doc_id, row_branch) = row?;
                        if row_branch != branch && local_ids.contains(&doc_id) {
                            continue;
                        }
                        if seen_lex.insert(doc_id.clone()) {
                            rank += 1;
                            *rrf_scores.entry(doc_id).or_insert(0.0) += 1.0 / (RRF_K + rank as f64);
                        }
                    }
                } else {
                    let mut stmt = conn.prepare_cached(
                        "SELECT m.doc_id
                         FROM memories_fts f
                         JOIN memories m ON m.id = f.rowid
                         WHERE memories_fts MATCH ?1
                           AND m.tenant_id = ?2 AND m.owner_id = ?3
                           AND m.session_id = ?4 AND m.branch = ?5
                         ORDER BY bm25(memories_fts) ASC
                         LIMIT ?6",
                    )?;
                    let rows = stmt.query_map(
                        params![
                            match_expr,
                            scope.tenant_id,
                            scope.owner_id,
                            session_id,
                            branch,
                            fts_limit
                        ],
                        |r| r.get::<_, String>(0),
                    )?;
                    for row in rows {
                        let doc_id = row?;
                        rank += 1;
                        *rrf_scores.entry(doc_id).or_insert(0.0) += 1.0 / (RRF_K + rank as f64);
                    }
                }
            }
        }

        // 2. Exact BLOB f32 cosine similarity scan strictly scoped to visible branch + parent prefix.
        if let Some(ref q_vec) = query.embedding {
            let q_norm = l2_norm(q_vec);
            let mut vec_scored: Vec<(String, f32)> = Vec::new();
            let mut scratch = Vec::with_capacity(q_vec.len());

            if let Some(ref parent) = meta.parent_branch {
                let mut stmt = conn.prepare_cached(
                    "SELECT doc_id, branch, embedding, norm
                     FROM memories
                     WHERE tenant_id = ?1 AND owner_id = ?2 AND session_id = ?3
                       AND (branch = ?4 OR (branch = ?5 AND id <= ?6))
                       AND embedding IS NOT NULL",
                )?;
                let rows = stmt.query_map(
                    params![
                        scope.tenant_id,
                        scope.owner_id,
                        session_id,
                        branch,
                        parent,
                        meta.fork_mem_seq
                    ],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, Vec<u8>>(2)?,
                            r.get::<_, f64>(3)? as f32,
                        ))
                    },
                )?;
                for row in rows {
                    let (doc_id, row_branch, blob, norm) = row?;
                    if row_branch != branch && local_ids.contains(&doc_id) {
                        continue;
                    }
                    decode_f32_le_into(&blob, &mut scratch);
                    if scratch.len() == q_vec.len() {
                        let sim = cosine_similarity_with_norms(q_vec, q_norm, &scratch, norm);
                        vec_scored.push((doc_id, sim));
                    }
                }
            } else {
                let mut stmt = conn.prepare_cached(
                    "SELECT doc_id, embedding, norm
                     FROM memories
                     WHERE tenant_id = ?1 AND owner_id = ?2 AND session_id = ?3
                       AND branch = ?4 AND embedding IS NOT NULL",
                )?;
                let rows = stmt.query_map(
                    params![scope.tenant_id, scope.owner_id, session_id, branch],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, Vec<u8>>(1)?,
                            r.get::<_, f64>(2)? as f32,
                        ))
                    },
                )?;
                for row in rows {
                    let (doc_id, blob, norm) = row?;
                    decode_f32_le_into(&blob, &mut scratch);
                    if scratch.len() == q_vec.len() {
                        let sim = cosine_similarity_with_norms(q_vec, q_norm, &scratch, norm);
                        vec_scored.push((doc_id, sim));
                    }
                }
            }

            vec_scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let take_vec = (query.top_k * 6).max(32);
            for (idx, (doc_id, _)) in vec_scored.into_iter().take(take_vec).enumerate() {
                let rank = idx + 1;
                *rrf_scores.entry(doc_id).or_insert(0.0) += 1.0 / (RRF_K + rank as f64);
            }
        }

        let mut hits: Vec<AgentMemoryHit> = rrf_scores
            .into_iter()
            .map(|(doc_id, score)| AgentMemoryHit { doc_id, score })
            .collect();
        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.doc_id.cmp(&b.doc_id))
        });
        hits.truncate(query.top_k);
        Ok(hits)
    }

    fn get_kv(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
        key: &str,
    ) -> EvalResult<Option<Value>> {
        let conn = self.acquire()?;
        let mut stmt = conn.prepare_cached(
            "SELECT v_json FROM kv
             WHERE tenant_id = ?1 AND owner_id = ?2 AND session_id = ?3
               AND branch = ?4 AND k = ?5",
        )?;
        if let Ok(raw) = stmt.query_row(
            params![scope.tenant_id, scope.owner_id, session_id, branch, key],
            |r| r.get::<_, String>(0),
        ) {
            return Ok(Some(serde_json::from_str(&raw)?));
        }
        let meta = load_branch_meta(&conn, scope, session_id, branch)?;
        if let Some(parent) = meta.parent_branch {
            if let Ok(raw) = stmt.query_row(
                params![scope.tenant_id, scope.owner_id, session_id, parent, key],
                |r| r.get::<_, String>(0),
            ) {
                return Ok(Some(serde_json::from_str(&raw)?));
            }
        }
        Ok(None)
    }

    fn diff_branches(
        &self,
        scope: &Scope,
        session_id: &str,
        base_branch: &str,
        target_branch: &str,
    ) -> EvalResult<AgentBranchDiff> {
        let conn = self.acquire()?;
        let base_meta = load_branch_meta(&conn, scope, session_id, base_branch)?;
        let target_meta = load_branch_meta(&conn, scope, session_id, target_branch)?;

        let base_steps = load_effective_steps(&conn, scope, session_id, base_branch, &base_meta)?;
        let target_steps =
            load_effective_steps(&conn, scope, session_id, target_branch, &target_meta)?;
        let base_step_ids: HashSet<&str> = base_steps.iter().map(|s| s.step_id.as_str()).collect();
        let steps_diverged = target_steps
            .iter()
            .filter(|s| !base_step_ids.contains(s.step_id.as_str()))
            .count();

        let mut rows_scanned = (base_steps.len() + target_steps.len()) as u64;

        // Scan base & target memory doc_ids to compute added memories.
        let mut mstmt = conn.prepare_cached(
            "SELECT doc_id FROM memories
             WHERE tenant_id = ?1 AND owner_id = ?2 AND session_id = ?3 AND branch = ?4",
        )?;
        let base_mems: HashSet<String> = mstmt
            .query_map(
                params![scope.tenant_id, scope.owner_id, session_id, base_branch],
                |r| r.get::<_, String>(0),
            )?
            .collect::<rusqlite::Result<_>>()?;
        let target_mems: Vec<String> = mstmt
            .query_map(
                params![scope.tenant_id, scope.owner_id, session_id, target_branch],
                |r| r.get::<_, String>(0),
            )?
            .collect::<rusqlite::Result<_>>()?;
        rows_scanned += (base_mems.len() + target_mems.len()) as u64;
        let memories_added = target_mems
            .iter()
            .filter(|id| !base_mems.contains(id.as_str()))
            .count();

        // Scan KV entries on both branches.
        let mut kvstmt = conn.prepare_cached(
            "SELECT k, v_json FROM kv
             WHERE tenant_id = ?1 AND owner_id = ?2 AND session_id = ?3 AND branch = ?4",
        )?;
        let base_kv: HashMap<String, String> = kvstmt
            .query_map(
                params![scope.tenant_id, scope.owner_id, session_id, base_branch],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )?
            .collect::<rusqlite::Result<_>>()?;
        let target_kv: Vec<(String, String)> = kvstmt
            .query_map(
                params![scope.tenant_id, scope.owner_id, session_id, target_branch],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )?
            .collect::<rusqlite::Result<_>>()?;
        rows_scanned += (base_kv.len() + target_kv.len()) as u64;
        let kv_changed = target_kv
            .iter()
            .filter(|(k, v)| base_kv.get(k) != Some(v))
            .count();

        Ok(AgentBranchDiff {
            steps_diverged,
            memories_added,
            kv_changed,
            pages_visited: 0,
            subtrees_skipped: 0,
            records_scanned: rows_scanned,
        })
    }

    fn merge_branch(
        &self,
        scope: &Scope,
        session_id: &str,
        src_branch: &str,
        dst_branch: &str,
    ) -> EvalResult<AgentMergeOutcome> {
        self.with_write_tx(|conn| {
            let dst_meta = load_branch_meta(conn, scope, session_id, dst_branch)?;
            let (mut dst_last_ord, mut prev_ch, mut prev_cd) =
                load_branch_tip(conn, scope, session_id, dst_branch, &dst_meta)?;

            // Collect existing step_ids on dst so only novel src steps are re-chained & appended.
            let mut dst_ids_stmt = conn.prepare_cached(
                "SELECT step_id FROM steps
                 WHERE tenant_id = ?1 AND owner_id = ?2 AND session_id = ?3 AND branch = ?4",
            )?;
            let dst_step_ids: HashSet<String> = dst_ids_stmt
                .query_map(
                    params![scope.tenant_id, scope.owner_id, session_id, dst_branch],
                    |r| r.get::<_, String>(0),
                )?
                .collect::<rusqlite::Result<_>>()?;

            let mut src_steps_stmt = conn.prepare_cached(
                "SELECT step_id, role, content, token_input, token_output, status
                 FROM steps
                 WHERE tenant_id = ?1 AND owner_id = ?2 AND session_id = ?3 AND branch = ?4
                 ORDER BY ordinal ASC",
            )?;
            let src_steps: Vec<(String, String, String, i64, i64, String)> = src_steps_stmt
                .query_map(
                    params![scope.tenant_id, scope.owner_id, session_id, src_branch],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                        ))
                    },
                )?
                .collect::<rusqlite::Result<_>>()?;

            let mut ins_step = conn.prepare_cached(
                "INSERT INTO steps (
                    tenant_id, owner_id, session_id, branch, ordinal, step_id,
                    role, content, token_input, token_output, status, content_hash, chain_digest
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            )?;

            let mut steps_merged = 0usize;
            for (step_id, role, content, tin, tout, status) in src_steps {
                if dst_step_ids.contains(&step_id) {
                    continue;
                }
                let ord = dst_last_ord.map_or(0, |o| o + 1);
                let (ch, cd) =
                    compute_eval_merkle_step(&prev_ch, &prev_cd, &step_id, ord, &role, &content);
                ins_step.execute(params![
                    scope.tenant_id,
                    scope.owner_id,
                    session_id,
                    dst_branch,
                    ord as i64,
                    step_id,
                    role,
                    content,
                    tin,
                    tout,
                    status,
                    ch.as_slice(),
                    cd.as_slice(),
                ])?;
                dst_last_ord = Some(ord);
                prev_ch = ch;
                prev_cd = cd;
                steps_merged += 1;
            }

            // Copy src-local memories into dst + FTS5 index atomically.
            let mut src_mem_stmt = conn.prepare_cached(
                "SELECT doc_id, namespace, text, embedding, norm, metadata_json, created_at_ms
                 FROM memories
                 WHERE tenant_id = ?1 AND owner_id = ?2 AND session_id = ?3 AND branch = ?4",
            )?;
            #[allow(clippy::type_complexity)]
            let src_mems: Vec<(String, String, String, Option<Vec<u8>>, f64, String, i64)> =
                src_mem_stmt
                    .query_map(
                        params![scope.tenant_id, scope.owner_id, session_id, src_branch],
                        |r| {
                            Ok((
                                r.get(0)?,
                                r.get(1)?,
                                r.get(2)?,
                                r.get(3)?,
                                r.get(4)?,
                                r.get(5)?,
                                r.get(6)?,
                            ))
                        },
                    )?
                    .collect::<rusqlite::Result<_>>()?;

            let mut find_old = conn.prepare_cached(
                "SELECT id FROM memories
                 WHERE tenant_id = ?1 AND owner_id = ?2 AND session_id = ?3
                   AND branch = ?4 AND doc_id = ?5",
            )?;
            let mut del_fts = conn.prepare_cached("DELETE FROM memories_fts WHERE rowid = ?1")?;
            let mut del_mem = conn.prepare_cached("DELETE FROM memories WHERE id = ?1")?;
            let mut ins_mem = conn.prepare_cached(
                "INSERT INTO memories (
                    tenant_id, owner_id, session_id, branch, doc_id,
                    namespace, text, embedding, norm, metadata_json, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            )?;
            let mut ins_fts =
                conn.prepare_cached("INSERT INTO memories_fts (rowid, text) VALUES (?1, ?2)")?;

            let memories_merged = src_mems.len();
            for (doc_id, ns, text, emb, norm, meta_json, created_ms) in src_mems {
                if let Ok(old_id) = find_old.query_row(
                    params![scope.tenant_id, scope.owner_id, session_id, dst_branch, doc_id],
                    |r| r.get::<_, i64>(0),
                ) {
                    del_fts.execute(params![old_id])?;
                    del_mem.execute(params![old_id])?;
                }
                ins_mem.execute(params![
                    scope.tenant_id,
                    scope.owner_id,
                    session_id,
                    dst_branch,
                    doc_id,
                    ns,
                    text,
                    emb,
                    norm,
                    meta_json,
                    created_ms,
                ])?;
                let row_id = conn.last_insert_rowid();
                ins_fts.execute(params![row_id, text])?;
            }

            // Copy src-local KV keys into dst.
            let mut src_kv_stmt = conn.prepare_cached(
                "SELECT k, v_json FROM kv
                 WHERE tenant_id = ?1 AND owner_id = ?2 AND session_id = ?3 AND branch = ?4",
            )?;
            let src_kvs: Vec<(String, String)> = src_kv_stmt
                .query_map(
                    params![scope.tenant_id, scope.owner_id, session_id, src_branch],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?
                .collect::<rusqlite::Result<_>>()?;
            let mut ins_kv = conn.prepare_cached(
                "INSERT OR REPLACE INTO kv (tenant_id, owner_id, session_id, branch, k, v_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            let kv_keys_merged = src_kvs.len();
            for (k, v_json) in src_kvs {
                ins_kv.execute(params![
                    scope.tenant_id,
                    scope.owner_id,
                    session_id,
                    dst_branch,
                    k,
                    v_json
                ])?;
            }

            // Copy src-local tool effects into dst.
            let mut src_te_stmt = conn.prepare_cached(
                "SELECT call_id, tool_name, args_hash, state_json, idempotency_key
                 FROM tool_effects
                 WHERE tenant_id = ?1 AND owner_id = ?2 AND session_id = ?3 AND branch = ?4",
            )?;
            #[allow(clippy::type_complexity)]
            let src_tes: Vec<(String, String, Vec<u8>, String, Option<String>)> = src_te_stmt
                .query_map(
                    params![scope.tenant_id, scope.owner_id, session_id, src_branch],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )?
                .collect::<rusqlite::Result<_>>()?;
            let mut ins_te = conn.prepare_cached(
                "INSERT OR REPLACE INTO tool_effects (
                    tenant_id, owner_id, session_id, branch, call_id,
                    tool_name, args_hash, state_json, idempotency_key
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?;
            for (cid, tname, ahash, sjson, ikey) in src_tes {
                ins_te.execute(params![
                    scope.tenant_id,
                    scope.owner_id,
                    session_id,
                    dst_branch,
                    cid,
                    tname,
                    ahash,
                    sjson,
                    ikey
                ])?;
            }

            Ok(AgentMergeOutcome {
                merged: true,
                steps_merged,
                memories_merged,
                kv_keys_merged,
            })
        })
    }
}
