//! Strong, production-tuned SQLite 3.x benchmark harness (WAL + `synchronous=FULL`
//! + 64 MiB cache + prepared statements + FTS5 + raw `f32` BLOB cosine scan).
//!
//! ## Responsibility
//! Provides a fair, non-strawman relational baseline matching `tofu-harness-db`'s
//! `Durability::Strict` (`fdatasync`) and 64 MiB cache budget across all 6 benchmarks:
//! - [`SqliteSharedStore`]: single-database relational DAG/branch schema with
//!   `branches(parent_branch, fork_ordinal)` shared-parent branching, indexed steps,
//!   KV, FTS5 BM25 + raw `f32` BLOB vector cosine scan + RRF fusion.
//! - [`SqliteCopyForkStore`]: isolated database-per-branch copy-on-fork strategy
//!   (clean WAL checkpoint -> file copy -> `sync_data()` + `sync_directory()`).
//!
//! ## Invariants
//! - Every connection enables `PRAGMA journal_mode = WAL`, `PRAGMA synchronous = FULL`,
//!   `PRAGMA cache_size = -65536` (64 MiB), `PRAGMA temp_store = MEMORY`, and
//!   `PRAGMA busy_timeout = 30000`.
//! - All hot queries use cached prepared statements (`Connection::prepare_cached`).

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use rusqlite::{params, Connection, ErrorCode, OpenFlags};

use crate::{
    compute_bench_merkle_step, cosine_similarity_with_norms, decode_f32_le_into, encode_f32_le,
    BenchMemoryDoc,
};

const ZERO_HASH: [u8; 32] = [0u8; 32];

/// Opens a tuned SQLite connection matching `tofu-harness-db`'s durability & cache tier.
pub fn open_tuned_sqlite(path: &Path) -> rusqlite::Result<Connection> {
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

/// Initializes the indexed DAG/branch + KV + FTS5 + BLOB vector schema.
pub fn init_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS branches (
            session_id    TEXT NOT NULL,
            branch        TEXT NOT NULL,
            parent_branch TEXT,
            fork_ordinal  INTEGER NOT NULL DEFAULT -1,
            generation    INTEGER NOT NULL DEFAULT 1,
            PRIMARY KEY (session_id, branch)
        );
        CREATE TABLE IF NOT EXISTS steps (
            session_id    TEXT NOT NULL,
            branch        TEXT NOT NULL,
            ordinal       INTEGER NOT NULL,
            step_id       TEXT NOT NULL,
            role          TEXT NOT NULL,
            content       TEXT NOT NULL,
            content_hash  BLOB NOT NULL,
            chain_digest  BLOB NOT NULL,
            PRIMARY KEY (session_id, branch, ordinal)
        );
        CREATE INDEX IF NOT EXISTS idx_steps_step_id
            ON steps (session_id, branch, step_id);
        CREATE TABLE IF NOT EXISTS kv (
            session_id    TEXT NOT NULL,
            branch        TEXT NOT NULL,
            k             TEXT NOT NULL,
            v             TEXT NOT NULL,
            PRIMARY KEY (session_id, branch, k)
        );
        CREATE TABLE IF NOT EXISTS memories (
            id            INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id    TEXT NOT NULL,
            branch        TEXT NOT NULL,
            doc_id        TEXT NOT NULL,
            namespace     TEXT NOT NULL,
            text          TEXT NOT NULL,
            embedding     BLOB NOT NULL,
            norm          REAL NOT NULL,
            metadata      TEXT NOT NULL,
            UNIQUE (session_id, branch, doc_id)
        );
        CREATE INDEX IF NOT EXISTS idx_memories_branch
            ON memories (session_id, branch);
        CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(
            doc_id UNINDEXED,
            session_id UNINDEXED,
            branch UNINDEXED,
            text,
            tokenize = 'unicode61'
        );",
    )?;
    Ok(())
}

/// Step row decoded from SQLite.
#[derive(Clone, Debug)]
pub struct SqliteStepRow {
    pub ordinal: u64,
    pub step_id: String,
    pub content: String,
    pub content_hash: [u8; 32],
    pub chain_digest: [u8; 32],
}

/// Hybrid search hit from SQLite FTS5 + BLOB cosine scan + RRF fusion.
#[derive(Clone, Debug)]
pub struct SqliteHybridHit {
    pub doc_id: String,
    pub rrf_score: f64,
    pub vector_score: Option<f32>,
}

/// Structural diff summary computed on SQLite.
#[derive(Clone, Debug, Default)]
pub struct SqliteBranchDiff {
    pub steps_added: usize,
    pub memories_added: usize,
    pub rows_scanned: u64,
}

/// Single-DB relational store supporting shared-parent branching, Merkle verification,
/// FTS5 + BLOB vector hybrid search, KV, and concurrent multi-connection WAL writes.
pub struct SqliteSharedStore {
    pub path: PathBuf,
    pub conn: Connection,
}

impl SqliteSharedStore {
    /// Opens or creates a tuned SQLite database at `path` and ensures schema exists.
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let conn = open_tuned_sqlite(path)?;
        init_schema(&conn)?;
        Ok(Self {
            path: path.to_path_buf(),
            conn,
        })
    }

    /// Creates a branch header row (for `main` or O(1) shared-parent fork).
    pub fn create_branch(
        &mut self,
        session_id: &str,
        branch: &str,
        parent_branch: Option<&str>,
        fork_ordinal: i64,
    ) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO branches (session_id, branch, parent_branch, fork_ordinal, generation)
                 VALUES (?1, ?2, ?3, ?4, 1)",
            )?;
            stmt.execute(params![session_id, branch, parent_branch, fork_ordinal])?;
        }
        tx.commit()
    }

    /// Appends a batch of steps in ONE `WAL` + `synchronous=FULL` transaction.
    /// Returns the new `(last_content_hash, last_chain_digest)`.
    pub fn append_steps_batch(
        &mut self,
        session_id: &str,
        branch: &str,
        start_ordinal: u64,
        mut prev_content_hash: [u8; 32],
        mut prev_chain_digest: [u8; 32],
        contents: &[(String, &str, String)],
    ) -> rusqlite::Result<([u8; 32], [u8; 32])> {
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO steps (session_id, branch, ordinal, step_id, role, content, content_hash, chain_digest)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            for (idx, (step_id, role, content)) in contents.iter().enumerate() {
                let ord = start_ordinal + (idx as u64);
                let (ch, cd) = compute_bench_merkle_step(
                    &prev_content_hash,
                    &prev_chain_digest,
                    step_id,
                    ord,
                    content,
                );
                stmt.execute(params![
                    session_id,
                    branch,
                    ord as i64,
                    step_id,
                    role,
                    content,
                    ch.as_slice(),
                    cd.as_slice(),
                ])?;
                prev_content_hash = ch;
                prev_chain_digest = cd;
            }
            let mut upd = tx.prepare_cached(
                "UPDATE branches SET generation = generation + 1 WHERE session_id = ?1 AND branch = ?2",
            )?;
            upd.execute(params![session_id, branch])?;
        }
        tx.commit()?;
        Ok((prev_content_hash, prev_chain_digest))
    }

    /// Bulk-loads steps WITHOUT Merkle hashing (used ONLY in Benchmark 6 negative control
    /// to show bare SQLite's raw unhashed INSERT speed!).
    pub fn bulk_insert_steps_unhashed(
        &mut self,
        session_id: &str,
        branch: &str,
        start_ordinal: u64,
        contents: &[(String, &str, String)],
    ) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO steps (session_id, branch, ordinal, step_id, role, content, content_hash, chain_digest)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            for (idx, (step_id, role, content)) in contents.iter().enumerate() {
                let ord = start_ordinal + (idx as u64);
                stmt.execute(params![
                    session_id,
                    branch,
                    ord as i64,
                    step_id,
                    role,
                    content,
                    ZERO_HASH.as_slice(),
                    ZERO_HASH.as_slice(),
                ])?;
            }
        }
        tx.commit()
    }

    /// Reads full history on `branch` in ordinal order and cryptographically verifies
    /// the entire BLAKE3 Merkle chain (matched cryptographic strength to `read_context_since`).
    pub fn read_and_verify_full_history(
        &self,
        session_id: &str,
        branch: &str,
    ) -> rusqlite::Result<(Vec<SqliteStepRow>, [u8; 32], u64)> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT ordinal, step_id, content, content_hash, chain_digest
             FROM steps
             WHERE session_id = ?1 AND branch = ?2
             ORDER BY ordinal ASC",
        )?;
        let rows = stmt.query_map(params![session_id, branch], |row| {
            let ord: i64 = row.get(0)?;
            let step_id: String = row.get(1)?;
            let content: String = row.get(2)?;
            let ch_blob: Vec<u8> = row.get(3)?;
            let cd_blob: Vec<u8> = row.get(4)?;
            let mut content_hash = [0u8; 32];
            let mut chain_digest = [0u8; 32];
            if ch_blob.len() == 32 {
                content_hash.copy_from_slice(&ch_blob);
            }
            if cd_blob.len() == 32 {
                chain_digest.copy_from_slice(&cd_blob);
            }
            Ok(SqliteStepRow {
                ordinal: ord as u64,
                step_id,
                content,
                content_hash,
                chain_digest,
            })
        })?;

        let mut out = Vec::new();
        let mut prev_ch = ZERO_HASH;
        let mut prev_cd = ZERO_HASH;
        for row_res in rows {
            let step = row_res?;
            let (exp_ch, exp_cd) = compute_bench_merkle_step(
                &prev_ch,
                &prev_cd,
                &step.step_id,
                step.ordinal,
                &step.content,
            );
            assert_eq!(step.content_hash, exp_ch, "SQLite step content_hash mismatch");
            assert_eq!(step.chain_digest, exp_cd, "SQLite step chain_digest mismatch");
            prev_ch = exp_ch;
            prev_cd = exp_cd;
            out.push(step);
        }
        let scanned = out.len() as u64;
        Ok((out, prev_cd, scanned))
    }

    /// Upserts a batch of hybrid memory documents (relational row + BLOB embedding + FTS5)
    /// in ONE ACID transaction.
    pub fn upsert_memories_batch(
        &mut self,
        session_id: &str,
        branch: &str,
        docs: &[BenchMemoryDoc],
    ) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut ins_mem = tx.prepare_cached(
                "INSERT OR REPLACE INTO memories
                    (session_id, branch, doc_id, namespace, text, embedding, norm, metadata)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            let mut del_fts = tx.prepare_cached(
                "DELETE FROM memories_fts WHERE session_id = ?1 AND branch = ?2 AND doc_id = ?3",
            )?;
            let mut ins_fts = tx.prepare_cached(
                "INSERT INTO memories_fts (doc_id, session_id, branch, text)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;

            for doc in docs {
                let norm = doc.embedding.iter().map(|x| x * x).sum::<f32>().sqrt();
                let blob = encode_f32_le(&doc.embedding);
                let meta_str = doc.metadata.to_string();
                ins_mem.execute(params![
                    session_id,
                    branch,
                    &doc.id,
                    &doc.namespace,
                    &doc.text,
                    blob.as_slice(),
                    f64::from(norm),
                    meta_str,
                ])?;
                del_fts.execute(params![session_id, branch, &doc.id])?;
                ins_fts.execute(params![&doc.id, session_id, branch, &doc.text])?;
            }
        }
        tx.commit()
    }

    /// Appends branch-local steps + memories atomically in ONE transaction.
    pub fn commit_branch_delta(
        &mut self,
        session_id: &str,
        branch: &str,
        start_ordinal: u64,
        steps: &[(String, &str, String)],
        docs: &[BenchMemoryDoc],
    ) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut ins_step = tx.prepare_cached(
                "INSERT INTO steps (session_id, branch, ordinal, step_id, role, content, content_hash, chain_digest)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            let mut prev_ch = ZERO_HASH;
            let mut prev_cd = ZERO_HASH;
            for (idx, (step_id, role, content)) in steps.iter().enumerate() {
                let ord = start_ordinal + (idx as u64);
                let (ch, cd) = compute_bench_merkle_step(&prev_ch, &prev_cd, step_id, ord, content);
                ins_step.execute(params![
                    session_id,
                    branch,
                    ord as i64,
                    step_id,
                    role,
                    content,
                    ch.as_slice(),
                    cd.as_slice(),
                ])?;
                prev_ch = ch;
                prev_cd = cd;
            }

            let mut ins_mem = tx.prepare_cached(
                "INSERT OR REPLACE INTO memories
                    (session_id, branch, doc_id, namespace, text, embedding, norm, metadata)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            let mut ins_fts = tx.prepare_cached(
                "INSERT INTO memories_fts (doc_id, session_id, branch, text)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            for doc in docs {
                let norm = doc.embedding.iter().map(|x| x * x).sum::<f32>().sqrt();
                let blob = encode_f32_le(&doc.embedding);
                ins_mem.execute(params![
                    session_id,
                    branch,
                    &doc.id,
                    &doc.namespace,
                    &doc.text,
                    blob.as_slice(),
                    f64::from(norm),
                    doc.metadata.to_string(),
                ])?;
                ins_fts.execute(params![&doc.id, session_id, branch, &doc.text])?;
            }

            let mut upd = tx.prepare_cached(
                "UPDATE branches SET generation = generation + 1 WHERE session_id = ?1 AND branch = ?2",
            )?;
            upd.execute(params![session_id, branch])?;
        }
        tx.commit()
    }

    /// Full-branch relational diff comparing effective state of `base_branch` vs `target_branch`
    /// in the shared-parent schema (materializes both branch views and diffs keys).
    pub fn diff_branches_full(
        &self,
        session_id: &str,
        base_branch: &str,
        target_branch: &str,
    ) -> rusqlite::Result<SqliteBranchDiff> {
        let mut base_steps: BTreeMap<i64, String> = BTreeMap::new();
        let mut rows_scanned = 0u64;
        {
            let mut stmt = self.conn.prepare_cached(
                "SELECT ordinal, content FROM steps WHERE session_id = ?1 AND branch = ?2",
            )?;
            let iter = stmt.query_map(params![session_id, base_branch], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?;
            for item in iter {
                let (ord, content) = item?;
                base_steps.insert(ord, content);
                rows_scanned += 1;
            }
        }

        // Resolve target branch effective steps (inherited parent prefix up to fork_ordinal + branch delta).
        let (parent_opt, fork_ord): (Option<String>, i64) = self.conn.query_row(
            "SELECT parent_branch, fork_ordinal FROM branches WHERE session_id = ?1 AND branch = ?2",
            params![session_id, target_branch],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;

        let mut target_steps: BTreeMap<i64, String> = BTreeMap::new();
        if let Some(parent) = parent_opt {
            let mut stmt = self.conn.prepare_cached(
                "SELECT ordinal, content FROM steps
                 WHERE session_id = ?1 AND branch = ?2 AND ordinal <= ?3",
            )?;
            let iter = stmt.query_map(params![session_id, parent, fork_ord], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?;
            for item in iter {
                let (ord, content) = item?;
                target_steps.insert(ord, content);
                rows_scanned += 1;
            }
        }
        {
            let mut stmt = self.conn.prepare_cached(
                "SELECT ordinal, content FROM steps WHERE session_id = ?1 AND branch = ?2",
            )?;
            let iter = stmt.query_map(params![session_id, target_branch], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?;
            for item in iter {
                let (ord, content) = item?;
                target_steps.insert(ord, content);
                rows_scanned += 1;
            }
        }

        let steps_added = target_steps
            .keys()
            .filter(|ord| !base_steps.contains_key(ord))
            .count();

        let mut base_mems: HashMap<String, String> = HashMap::new();
        {
            let mut stmt = self.conn.prepare_cached(
                "SELECT doc_id, text FROM memories WHERE session_id = ?1 AND branch = ?2",
            )?;
            let iter = stmt.query_map(params![session_id, base_branch], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            for item in iter {
                let (id, txt) = item?;
                base_mems.insert(id, txt);
                rows_scanned += 1;
            }
        }
        let mut memories_added = 0usize;
        {
            let mut stmt = self.conn.prepare_cached(
                "SELECT doc_id, text FROM memories WHERE session_id = ?1 AND branch = ?2",
            )?;
            let iter = stmt.query_map(params![session_id, target_branch], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            for item in iter {
                let (id, _txt) = item?;
                rows_scanned += 1;
                if !base_mems.contains_key(&id) {
                    memories_added += 1;
                }
            }
        }

        Ok(SqliteBranchDiff {
            steps_added,
            memories_added,
            rows_scanned,
        })
    }

    /// Performs a transactional 3-way merge of `src_branch` delta steps + memories into `dst_branch`.
    pub fn merge_branch_3way(
        &mut self,
        session_id: &str,
        src_branch: &str,
        dst_branch: &str,
    ) -> rusqlite::Result<(usize, usize)> {
        let tx = self.conn.transaction()?;
        let next_ord: i64 = tx.query_row(
            "SELECT COALESCE(MAX(ordinal) + 1, 0) FROM steps WHERE session_id = ?1 AND branch = ?2",
            params![session_id, dst_branch],
            |r| r.get(0),
        )?;

        let src_steps: Vec<(String, String, String)> = {
            let mut stmt = tx.prepare_cached(
                "SELECT step_id, role, content FROM steps
                 WHERE session_id = ?1 AND branch = ?2
                 ORDER BY ordinal ASC",
            )?;
            let iter = stmt.query_map(params![session_id, src_branch], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
            iter.collect::<rusqlite::Result<Vec<_>>>()?
        };

        let src_mems: Vec<(String, String, String, Vec<u8>, f64, String)> = {
            let mut stmt = tx.prepare_cached(
                "SELECT doc_id, namespace, text, embedding, norm, metadata
                 FROM memories WHERE session_id = ?1 AND branch = ?2",
            )?;
            let iter = stmt.query_map(params![session_id, src_branch], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })?;
            iter.collect::<rusqlite::Result<Vec<_>>>()?
        };

        let steps_merged = src_steps.len();
        let mems_merged = src_mems.len();
        {
            let mut ins_step = tx.prepare_cached(
                "INSERT INTO steps (session_id, branch, ordinal, step_id, role, content, content_hash, chain_digest)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            let mut prev_ch = ZERO_HASH;
            let mut prev_cd = ZERO_HASH;
            for (idx, (sid, role, content)) in src_steps.into_iter().enumerate() {
                let ord = (next_ord as u64) + (idx as u64);
                let (ch, cd) = compute_bench_merkle_step(&prev_ch, &prev_cd, &sid, ord, &content);
                ins_step.execute(params![
                    session_id,
                    dst_branch,
                    ord as i64,
                    sid,
                    role,
                    content,
                    ch.as_slice(),
                    cd.as_slice(),
                ])?;
                prev_ch = ch;
                prev_cd = cd;
            }

            let mut ins_mem = tx.prepare_cached(
                "INSERT OR REPLACE INTO memories
                    (session_id, branch, doc_id, namespace, text, embedding, norm, metadata)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            let mut del_fts = tx.prepare_cached(
                "DELETE FROM memories_fts WHERE session_id = ?1 AND branch = ?2 AND doc_id = ?3",
            )?;
            let mut ins_fts = tx.prepare_cached(
                "INSERT INTO memories_fts (doc_id, session_id, branch, text)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            for (doc_id, ns, text, emb, norm, meta) in src_mems {
                ins_mem.execute(params![
                    session_id,
                    dst_branch,
                    &doc_id,
                    &ns,
                    &text,
                    emb.as_slice(),
                    norm,
                    &meta,
                ])?;
                del_fts.execute(params![session_id, dst_branch, &doc_id])?;
                ins_fts.execute(params![&doc_id, session_id, dst_branch, &text])?;
            }
        }
        tx.commit()?;
        Ok((steps_merged, mems_merged))
    }

    /// Executes Hybrid Search (FTS5 BM25 + raw `f32` BLOB cosine scan + RRF k=60)
    /// over `branch` (plus optional inherited `parent_branch` for shared-parent mode).
    pub fn search_hybrid(
        &self,
        session_id: &str,
        branch: &str,
        parent_branch: Option<&str>,
        query_text: &str,
        query_embedding: &[f32],
        limit: usize,
    ) -> rusqlite::Result<Vec<SqliteHybridHit>> {
        let candidate_limit = (limit * 4).max(64);
        let fts_query = sanitize_fts5_query(query_text);
        let mut rrf_scores: HashMap<String, (f64, Option<f32>)> = HashMap::new();

        // 1. FTS5 BM25 lexical leg.
        if !fts_query.is_empty() {
            let mut bm25_docs: Vec<String> = Vec::with_capacity(candidate_limit);
            if let Some(parent) = parent_branch {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT doc_id FROM memories_fts
                     WHERE session_id = ?1 AND (branch = ?2 OR branch = ?3) AND memories_fts MATCH ?4
                     ORDER BY bm25(memories_fts) ASC
                     LIMIT ?5",
                )?;
                let iter = stmt.query_map(
                    params![session_id, branch, parent, &fts_query, candidate_limit as i64],
                    |r| r.get::<_, String>(0),
                )?;
                for d in iter {
                    bm25_docs.push(d?);
                }
            } else {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT doc_id FROM memories_fts
                     WHERE session_id = ?1 AND branch = ?2 AND memories_fts MATCH ?3
                     ORDER BY bm25(memories_fts) ASC
                     LIMIT ?4",
                )?;
                let iter = stmt.query_map(
                    params![session_id, branch, &fts_query, candidate_limit as i64],
                    |r| r.get::<_, String>(0),
                )?;
                for d in iter {
                    bm25_docs.push(d?);
                }
            }

            let mut seen_rank = 0usize;
            for doc_id in bm25_docs {
                if rrf_scores.contains_key(&doc_id) {
                    continue;
                }
                seen_rank += 1;
                rrf_scores.insert(doc_id, (1.0 / (60.0 + seen_rank as f64), None));
            }
        }

        // 2. Exact BLOB cosine scan leg (with branch-local override over parent!).
        let q_norm = query_embedding.iter().map(|x| x * x).sum::<f32>().sqrt();
        let mut vec_buf = Vec::with_capacity(query_embedding.len());
        let mut seen_local: HashMap<String, f32> = HashMap::new();

        {
            let mut stmt = self.conn.prepare_cached(
                "SELECT doc_id, embedding, norm FROM memories
                 WHERE session_id = ?1 AND branch = ?2",
            )?;
            let mut rows = stmt.query(params![session_id, branch])?;
            while let Some(row) = rows.next()? {
                let doc_id: String = row.get(0)?;
                let blob: &[u8] = row.get_ref(1)?.as_blob()?;
                let norm = row.get::<_, f64>(2)? as f32;
                decode_f32_le_into(blob, &mut vec_buf);
                let sim = cosine_similarity_with_norms(query_embedding, q_norm, &vec_buf, norm);
                seen_local.insert(doc_id, sim);
            }
        }
        if let Some(parent) = parent_branch {
            let mut stmt = self.conn.prepare_cached(
                "SELECT doc_id, embedding, norm FROM memories
                 WHERE session_id = ?1 AND branch = ?2",
            )?;
            let mut rows = stmt.query(params![session_id, parent])?;
            while let Some(row) = rows.next()? {
                let doc_id: String = row.get(0)?;
                if seen_local.contains_key(&doc_id) {
                    continue;
                }
                let blob: &[u8] = row.get_ref(1)?.as_blob()?;
                let norm = row.get::<_, f64>(2)? as f32;
                decode_f32_le_into(blob, &mut vec_buf);
                let sim = cosine_similarity_with_norms(query_embedding, q_norm, &vec_buf, norm);
                seen_local.insert(doc_id, sim);
            }
        }

        let mut vec_ranked: Vec<(String, f32)> = seen_local.into_iter().collect();
        vec_ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        vec_ranked.truncate(candidate_limit);

        for (idx, (doc_id, sim)) in vec_ranked.into_iter().enumerate() {
            let rank = idx + 1;
            let contrib = 1.0 / (60.0 + rank as f64);
            rrf_scores
                .entry(doc_id)
                .and_modify(|(s, v)| {
                    *s += contrib;
                    *v = Some(sim);
                })
                .or_insert((contrib, Some(sim)));
        }

        let mut hits: Vec<SqliteHybridHit> = rrf_scores
            .into_iter()
            .map(|(doc_id, (rrf_score, vector_score))| SqliteHybridHit {
                doc_id,
                rrf_score,
                vector_score,
            })
            .collect();
        hits.sort_by(|a, b| {
            b.rrf_score
                .total_cmp(&a.rrf_score)
                .then_with(|| a.doc_id.cmp(&b.doc_id))
        });
        hits.truncate(limit);
        Ok(hits)
    }

    /// Inserts or replaces a batch of KV pairs in ONE `WAL` + `synchronous=FULL` transaction.
    pub fn put_kv_batch(
        &mut self,
        session_id: &str,
        branch: &str,
        entries: &[(String, String)],
    ) -> rusqlite::Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR REPLACE INTO kv (session_id, branch, k, v) VALUES (?1, ?2, ?3, ?4)",
            )?;
            for (key, val) in entries {
                stmt.execute(params![session_id, branch, key, val])?;
            }
        }
        tx.commit()
    }

    /// Inserts or replaces a single KV pair under `WAL` + `synchronous=FULL`.
    pub fn put_kv(
        &mut self,
        session_id: &str,
        branch: &str,
        key: &str,
        val: &str,
    ) -> rusqlite::Result<()> {
        self.put_kv_batch(session_id, branch, &[(key.to_string(), val.to_string())])
    }

    /// Reads a single KV row using a cached prepared statement.
    pub fn get_kv(
        &self,
        session_id: &str,
        branch: &str,
        key: &str,
    ) -> rusqlite::Result<Option<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT v FROM kv WHERE session_id = ?1 AND branch = ?2 AND k = ?3",
        )?;
        match stmt.query_row(params![session_id, branch, key], |r| r.get::<_, String>(0)) {
            Ok(v) => Ok(Some(v)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Runs `PRAGMA wal_checkpoint(TRUNCATE)` so the main `.db` file is self-contained.
    pub fn checkpoint_truncate(&self) -> rusqlite::Result<()> {
        self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
    }
}

/// Isolated database-per-branch SQLite copy-on-fork store (used in Benchmark 2 & 3).
pub struct SqliteCopyForkStore {
    pub root_dir: PathBuf,
    pub main_path: PathBuf,
}

impl SqliteCopyForkStore {
    /// Creates the directory and initializes `main.db`.
    pub fn create(root_dir: &Path) -> rusqlite::Result<(Self, SqliteSharedStore)> {
        let _ = fs::create_dir_all(root_dir);
        let main_path = root_dir.join("main.db");
        let main_store = SqliteSharedStore::open(&main_path)?;
        Ok((
            Self {
                root_dir: root_dir.to_path_buf(),
                main_path,
            },
            main_store,
        ))
    }

    /// Forks a brand-new isolated SQLite file by copying `src_path` -> `<branch>.db`
    /// and calling `sync_data()` + `sync_directory()` for matched `Strict` durability!
    pub fn fork_db_file(&self, src_path: &Path, new_branch: &str) -> std::io::Result<PathBuf> {
        let dst_path = self.root_dir.join(format!("{new_branch}.db"));
        fs::copy(src_path, &dst_path)?;
        let f = File::open(&dst_path)?;
        f.sync_data()?;
        let dir = File::open(&self.root_dir)?;
        dir.sync_all()?;
        Ok(dst_path)
    }

    /// Diffs two completely isolated SQLite branch database files.
    pub fn diff_db_files(
        &self,
        session_id: &str,
        base_db: &Path,
        target_db: &Path,
    ) -> rusqlite::Result<SqliteBranchDiff> {
        let base = open_tuned_sqlite(base_db)?;
        let target = open_tuned_sqlite(target_db)?;
        let mut rows_scanned = 0u64;

        let mut base_steps: BTreeMap<i64, String> = BTreeMap::new();
        {
            let mut stmt = base.prepare_cached(
                "SELECT ordinal, content FROM steps WHERE session_id = ?1 AND branch = 'main'",
            )?;
            let iter = stmt.query_map(params![session_id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?;
            for item in iter {
                let (ord, c) = item?;
                base_steps.insert(ord, c);
                rows_scanned += 1;
            }
        }
        let mut steps_added = 0usize;
        {
            let mut stmt = target.prepare_cached(
                "SELECT ordinal, content FROM steps WHERE session_id = ?1 AND branch = 'main'",
            )?;
            let iter = stmt.query_map(params![session_id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?;
            for item in iter {
                let (ord, _c) = item?;
                rows_scanned += 1;
                if !base_steps.contains_key(&ord) {
                    steps_added += 1;
                }
            }
        }

        let mut base_mems: HashMap<String, ()> = HashMap::new();
        {
            let mut stmt = base.prepare_cached(
                "SELECT doc_id FROM memories WHERE session_id = ?1 AND branch = 'main'",
            )?;
            let iter = stmt.query_map(params![session_id], |r| r.get::<_, String>(0))?;
            for item in iter {
                base_mems.insert(item?, ());
                rows_scanned += 1;
            }
        }
        let mut memories_added = 0usize;
        {
            let mut stmt = target.prepare_cached(
                "SELECT doc_id FROM memories WHERE session_id = ?1 AND branch = 'main'",
            )?;
            let iter = stmt.query_map(params![session_id], |r| r.get::<_, String>(0))?;
            for item in iter {
                let id = item?;
                rows_scanned += 1;
                if !base_mems.contains_key(&id) {
                    memories_added += 1;
                }
            }
        }

        Ok(SqliteBranchDiff {
            steps_added,
            memories_added,
            rows_scanned,
        })
    }
}

/// Executes ONE durable `BEGIN IMMEDIATE` write commit on `conn`, retrying cleanly on
/// `SQLITE_BUSY` / `SQLITE_LOCKED` and returning the number of retries incurred.
#[allow(clippy::too_many_arguments)]
pub fn sqlite_commit_step_with_retry(
    conn: &Connection,
    session_id: &str,
    branch: &str,
    ordinal: u64,
    step_id: &str,
    content: &str,
    prev_ch: [u8; 32],
    prev_cd: [u8; 32],
) -> rusqlite::Result<([u8; 32], [u8; 32], u64)> {
    let (ch, cd) = compute_bench_merkle_step(&prev_ch, &prev_cd, step_id, ordinal, content);
    let mut retries = 0u64;
    loop {
        match conn.execute_batch("BEGIN IMMEDIATE") {
            Ok(()) => {
                let exec_res = (|| -> rusqlite::Result<()> {
                    {
                        let mut stmt = conn.prepare_cached(
                            "INSERT INTO steps (session_id, branch, ordinal, step_id, role, content, content_hash, chain_digest)
                             VALUES (?1, ?2, ?3, ?4, 'assistant', ?5, ?6, ?7)",
                        )?;
                        stmt.execute(params![
                            session_id,
                            branch,
                            ordinal as i64,
                            step_id,
                            content,
                            ch.as_slice(),
                            cd.as_slice(),
                        ])?;
                    }
                    conn.execute_batch("COMMIT")
                })();
                match exec_res {
                    Ok(()) => return Ok((ch, cd, retries)),
                    Err(e) if is_sqlite_busy(&e) => {
                        let _ = conn.execute_batch("ROLLBACK");
                        retries += 1;
                        thread::sleep(Duration::from_micros(200 * retries.min(25)));
                    }
                    Err(e) => {
                        let _ = conn.execute_batch("ROLLBACK");
                        return Err(e);
                    }
                }
            }
            Err(e) if is_sqlite_busy(&e) => {
                retries += 1;
                thread::sleep(Duration::from_micros(200 * retries.min(25)));
            }
            Err(e) => return Err(e),
        }
    }
}

fn is_sqlite_busy(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

/// Converts arbitrary bilingual English/CJK query text into a safe FTS5 `OR` query string.
fn sanitize_fts5_query(raw: &str) -> String {
    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    for ch in raw.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            cur.push(ch);
        } else if !cur.is_empty() {
            tokens.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens.sort();
    tokens.dedup();
    tokens
        .into_iter()
        .map(|t| format!("\"{}\"", t.replace('"', "")))
        .collect::<Vec<_>>()
        .join(" OR ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generate_hybrid_corpus;

    #[test]
    fn sqlite_tuned_harness_fts5_hybrid_and_merkle_work() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let mut store = SqliteSharedStore::open(&db_path).unwrap();
        store.create_branch("s1", "main", None, -1).unwrap();

        let steps = vec![
            ("st-0".into(), "user", "hello agent".into()),
            ("st-1".into(), "assistant", "running analysis".into()),
        ];
        store
            .append_steps_batch("s1", "main", 0, ZERO_HASH, ZERO_HASH, &steps)
            .unwrap();
        let (rows, _, scanned) = store.read_and_verify_full_history("s1", "main").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(scanned, 2);

        let (docs, queries, _) = generate_hybrid_corpus(7, 32, 16, 4, 2);
        store.upsert_memories_batch("s1", "main", &docs).unwrap();
        let hits = store
            .search_hybrid("s1", "main", None, &queries[0].text, &queries[0].embedding, 5)
            .unwrap();
        assert_eq!(hits.len(), 5);
    }
}
