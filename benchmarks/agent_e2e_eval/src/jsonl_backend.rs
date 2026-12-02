//! Append-only JSONL File Harness `AgentStorageBackend` (Codex / Claude Code style).
//!
//! ## Responsibility
//! Models real-world file-based agent session harnesses under matched `Strict` durability:
//! - Isolated per-(scope, session, branch) `.steps.jsonl`, `.memories.jsonl`, `.kv.jsonl`,
//!   and `.tools.jsonl` files, calling `File::sync_data()` on every committed frame.
//! - Branch forks perform file copies (`fs::copy` + `sync_data()` + `sync_dir()`).
//! - Context assembly reads the entire `.steps.jsonl` file, parses every JSON line,
//!   and verifies the BLAKE3 Merkle hash chain linearly from step 0.
//! - Hybrid memory recall performs full linear lexical + dense cosine scans + RRF.
//! - Diff and merge perform linear JSONL parses and append-only re-chaining with `sync_data()`.
//!
//! ## Invariants
//! - Explicit multi-tenant `(tenant_id, owner_id)` directory partitioning prevents
//!   cross-tenant collisions.
//! - Per-branch lock map serializes mutations on the same branch while allowing
//!   parallel workers on distinct branches to proceed concurrently.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tofu_harness_db::Scope;

use crate::backend::{
    AgentBranchDiff, AgentCommitReceipt, AgentContextDelta, AgentCursor, AgentFrameInput,
    AgentMemoryHit, AgentMemoryQuery, AgentMergeOutcome, AgentStepRecord, AgentStepRole,
    AgentStepStatus, AgentStorageBackend, AgentToolEffect,
};
use crate::{
    compute_eval_merkle_step, cosine_similarity, dir_size_bytes, EvalError, EvalResult,
};

const ZERO_HASH: [u8; 32] = [0u8; 32];
const RRF_K: f64 = 60.0;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct JsonlStepLine {
    ordinal: u64,
    step_id: String,
    role: AgentStepRole,
    content: String,
    status: AgentStepStatus,
    content_hash: [u8; 32],
    chain_digest: [u8; 32],
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct JsonlMemoryLine {
    id: String,
    namespace: String,
    text: String,
    embedding: Option<Vec<f32>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct JsonlKvLine {
    key: String,
    value: Value,
}

#[derive(Clone, Copy, Debug)]
struct BranchTipCache {
    last_ordinal: Option<u64>,
    last_content_hash: [u8; 32],
    last_chain_digest: [u8; 32],
}

impl Default for BranchTipCache {
    fn default() -> Self {
        Self {
            last_ordinal: None,
            last_content_hash: ZERO_HASH,
            last_chain_digest: ZERO_HASH,
        }
    }
}

/// Directory-backed append-only JSONL file harness implementing [`AgentStorageBackend`].
pub struct JsonlFileBackend {
    root_dir: PathBuf,
    branch_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    tips: Mutex<HashMap<String, BranchTipCache>>,
}

impl JsonlFileBackend {
    /// Opens or creates a JSONL file harness directory at `root_dir`.
    pub fn open(root_dir: &Path) -> EvalResult<Self> {
        fs::create_dir_all(root_dir)?;
        Ok(Self {
            root_dir: root_dir.to_path_buf(),
            branch_locks: Mutex::new(HashMap::new()),
            tips: Mutex::new(HashMap::new()),
        })
    }

    fn session_dir(&self, scope: &Scope, session_id: &str) -> PathBuf {
        let safe_scope = format!(
            "{}__{}",
            sanitize_path_part(&scope.tenant_id),
            sanitize_path_part(&scope.owner_id)
        );
        self.root_dir
            .join(safe_scope)
            .join(sanitize_path_part(session_id))
    }

    fn lock_key(scope: &Scope, session_id: &str, branch: &str) -> String {
        format!("{}:{}:{session_id}:{branch}", scope.tenant_id, scope.owner_id)
    }

    fn branch_lock(&self, scope: &Scope, session_id: &str, branch: &str) -> EvalResult<Arc<Mutex<()>>> {
        let key = Self::lock_key(scope, session_id, branch);
        let mut map = self
            .branch_locks
            .lock()
            .map_err(|_| EvalError::new("jsonl branch lock map poisoned"))?;
        Ok(Arc::clone(
            map.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))),
        ))
    }

    fn steps_path(&self, scope: &Scope, session_id: &str, branch: &str) -> PathBuf {
        self.session_dir(scope, session_id)
            .join(format!("{}.steps.jsonl", sanitize_path_part(branch)))
    }

    fn memories_path(&self, scope: &Scope, session_id: &str, branch: &str) -> PathBuf {
        self.session_dir(scope, session_id)
            .join(format!("{}.memories.jsonl", sanitize_path_part(branch)))
    }

    fn kv_path(&self, scope: &Scope, session_id: &str, branch: &str) -> PathBuf {
        self.session_dir(scope, session_id)
            .join(format!("{}.kv.jsonl", sanitize_path_part(branch)))
    }

    fn tools_path(&self, scope: &Scope, session_id: &str, branch: &str) -> PathBuf {
        self.session_dir(scope, session_id)
            .join(format!("{}.tools.jsonl", sanitize_path_part(branch)))
    }

    fn load_or_recover_tip(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
    ) -> EvalResult<BranchTipCache> {
        let key = Self::lock_key(scope, session_id, branch);
        if let Some(cached) = self
            .tips
            .lock()
            .map_err(|_| EvalError::new("jsonl tip cache poisoned"))?
            .get(&key)
            .copied()
        {
            return Ok(cached);
        }

        let path = self.steps_path(scope, session_id, branch);
        let mut tip = BranchTipCache::default();
        if path.exists() {
            let reader = BufReader::with_capacity(64 * 1024, File::open(&path)?);
            for line in reader.lines() {
                let l = line?;
                if l.trim().is_empty() {
                    continue;
                }
                if let Ok(rec) = serde_json::from_str::<JsonlStepLine>(&l) {
                    tip = BranchTipCache {
                        last_ordinal: Some(rec.ordinal),
                        last_content_hash: rec.content_hash,
                        last_chain_digest: rec.chain_digest,
                    };
                }
            }
        }
        self.tips
            .lock()
            .map_err(|_| EvalError::new("jsonl tip cache poisoned"))?
            .insert(key, tip);
        Ok(tip)
    }

    fn set_tip(&self, scope: &Scope, session_id: &str, branch: &str, tip: BranchTipCache) -> EvalResult<()> {
        let key = Self::lock_key(scope, session_id, branch);
        self.tips
            .lock()
            .map_err(|_| EvalError::new("jsonl tip cache poisoned"))?
            .insert(key, tip);
        Ok(())
    }
}

fn sanitize_path_part(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn sync_dir(dir: &Path) -> EvalResult<()> {
    let f = File::open(dir)?;
    let _ = f.sync_all();
    Ok(())
}

fn read_steps_file(path: &Path) -> EvalResult<Vec<JsonlStepLine>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let reader = BufReader::with_capacity(128 * 1024, File::open(path)?);
    let mut out = Vec::new();
    for line in reader.lines() {
        let l = line?;
        if l.trim().is_empty() {
            continue;
        }
        let rec: JsonlStepLine = serde_json::from_str(&l)?;
        out.push(rec);
    }
    Ok(out)
}

fn read_memories_file(path: &Path) -> EvalResult<Vec<JsonlMemoryLine>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let reader = BufReader::with_capacity(128 * 1024, File::open(path)?);
    let mut by_id: BTreeMap<String, JsonlMemoryLine> = BTreeMap::new();
    for line in reader.lines() {
        let l = line?;
        if l.trim().is_empty() {
            continue;
        }
        let rec: JsonlMemoryLine = serde_json::from_str(&l)?;
        by_id.insert(rec.id.clone(), rec);
    }
    Ok(by_id.into_values().collect())
}

fn read_kv_file(path: &Path) -> EvalResult<BTreeMap<String, Value>> {
    if !path.exists() {
        return Ok(BTreeMap::new());
    }
    let reader = BufReader::with_capacity(32 * 1024, File::open(path)?);
    let mut map = BTreeMap::new();
    for line in reader.lines() {
        let l = line?;
        if l.trim().is_empty() {
            continue;
        }
        let rec: JsonlKvLine = serde_json::from_str(&l)?;
        map.insert(rec.key, rec.value);
    }
    Ok(map)
}

fn tokenize_alnum_lower(text: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            cur.push(ch.to_ascii_lowercase());
        } else if !cur.is_empty() {
            terms.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        terms.push(cur);
    }
    terms
}

impl AgentStorageBackend for JsonlFileBackend {
    fn backend_name(&self) -> &'static str {
        "jsonl-file-harness"
    }

    fn disk_footprint_bytes(&self) -> u64 {
        dir_size_bytes(&self.root_dir)
    }

    fn create_session(&self, scope: &Scope, session_id: &str, _title: &str) -> EvalResult<()> {
        let dir = self.session_dir(scope, session_id);
        fs::create_dir_all(&dir)?;
        let main_steps = self.steps_path(scope, session_id, "main");
        if !main_steps.exists() {
            let f = File::create(&main_steps)?;
            f.sync_data()?;
            sync_dir(&dir)?;
            self.set_tip(scope, session_id, "main", BranchTipCache::default())?;
        }
        Ok(())
    }

    fn fork_branch(
        &self,
        scope: &Scope,
        session_id: &str,
        from_branch: &str,
        new_branch: &str,
    ) -> EvalResult<()> {
        let src_lock = self.branch_lock(scope, session_id, from_branch)?;
        let _g = src_lock
            .lock()
            .map_err(|_| EvalError::new("jsonl src branch lock poisoned"))?;
        let dir = self.session_dir(scope, session_id);
        fs::create_dir_all(&dir)?;

        for (src, dst) in [
            (
                self.steps_path(scope, session_id, from_branch),
                self.steps_path(scope, session_id, new_branch),
            ),
            (
                self.memories_path(scope, session_id, from_branch),
                self.memories_path(scope, session_id, new_branch),
            ),
            (
                self.kv_path(scope, session_id, from_branch),
                self.kv_path(scope, session_id, new_branch),
            ),
            (
                self.tools_path(scope, session_id, from_branch),
                self.tools_path(scope, session_id, new_branch),
            ),
        ] {
            if src.exists() {
                fs::copy(&src, &dst)?;
                File::open(&dst)?.sync_data()?;
            }
        }
        sync_dir(&dir)?;

        let tip = self.load_or_recover_tip(scope, session_id, from_branch)?;
        self.set_tip(scope, session_id, new_branch, tip)?;
        Ok(())
    }

    fn commit_frame(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
        frame: AgentFrameInput,
    ) -> EvalResult<AgentCommitReceipt> {
        let lock = self.branch_lock(scope, session_id, branch)?;
        let _g = lock
            .lock()
            .map_err(|_| EvalError::new("jsonl branch lock poisoned"))?;

        let dir = self.session_dir(scope, session_id);
        fs::create_dir_all(&dir)?;
        let mut tip = self.load_or_recover_tip(scope, session_id, branch)?;
        let mut dir_dirty = false;

        let steps_appended = frame.steps.len();
        if !frame.steps.is_empty() {
            let path = self.steps_path(scope, session_id, branch);
            if !path.exists() {
                dir_dirty = true;
            }
            let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
            let mut buf = Vec::with_capacity(frame.steps.len() * 512);
            for step in frame.steps {
                let ord = tip.last_ordinal.map_or(0, |o| o + 1);
                let (ch, cd) = compute_eval_merkle_step(
                    &tip.last_content_hash,
                    &tip.last_chain_digest,
                    &step.step_id,
                    ord,
                    step.role.as_str(),
                    &step.content,
                );
                let line = JsonlStepLine {
                    ordinal: ord,
                    step_id: step.step_id,
                    role: step.role,
                    content: step.content,
                    status: step.status,
                    content_hash: ch,
                    chain_digest: cd,
                };
                serde_json::to_writer(&mut buf, &line)?;
                buf.push(b'\n');
                tip = BranchTipCache {
                    last_ordinal: Some(ord),
                    last_content_hash: ch,
                    last_chain_digest: cd,
                };
            }
            file.write_all(&buf)?;
            file.sync_data()?;
        }

        if !frame.memory_upserts.is_empty() {
            let path = self.memories_path(scope, session_id, branch);
            if !path.exists() {
                dir_dirty = true;
            }
            let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
            let mut buf = Vec::with_capacity(frame.memory_upserts.len() * 1024);
            for mem in frame.memory_upserts {
                let line = JsonlMemoryLine {
                    id: mem.id,
                    namespace: mem.namespace,
                    text: mem.text,
                    embedding: mem.embedding,
                };
                serde_json::to_writer(&mut buf, &line)?;
                buf.push(b'\n');
            }
            file.write_all(&buf)?;
            file.sync_data()?;
        }

        if !frame.kv_puts.is_empty() {
            let path = self.kv_path(scope, session_id, branch);
            if !path.exists() {
                dir_dirty = true;
            }
            let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
            let mut buf = Vec::with_capacity(frame.kv_puts.len() * 128);
            for (k, v) in frame.kv_puts {
                let line = JsonlKvLine { key: k, value: v };
                serde_json::to_writer(&mut buf, &line)?;
                buf.push(b'\n');
            }
            file.write_all(&buf)?;
            file.sync_data()?;
        }

        if !frame.tool_effects.is_empty() {
            let path = self.tools_path(scope, session_id, branch);
            if !path.exists() {
                dir_dirty = true;
            }
            let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
            let mut buf = Vec::with_capacity(frame.tool_effects.len() * 256);
            for te in frame.tool_effects {
                serde_json::to_writer(&mut buf, &te)?;
                buf.push(b'\n');
            }
            file.write_all(&buf)?;
            file.sync_data()?;
        }

        if dir_dirty {
            sync_dir(&dir)?;
        }

        self.set_tip(scope, session_id, branch, tip)?;
        let total_steps = tip.last_ordinal.map_or(0, |o| o + 1);
        Ok(AgentCommitReceipt {
            steps_appended,
            last_ordinal: tip.last_ordinal,
            cursor: AgentCursor::Generic {
                branch: branch.to_string(),
                last_ordinal: tip.last_ordinal.unwrap_or(0),
                chain_digest: tip.last_chain_digest,
                total_steps,
            },
        })
    }

    fn read_context_since(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
        cursor: Option<&AgentCursor>,
    ) -> EvalResult<AgentContextDelta> {
        let all_lines = read_steps_file(&self.steps_path(scope, session_id, branch))?;
        let steps_scanned = all_lines.len() as u64;

        let mut prev_ch = ZERO_HASH;
        let mut prev_cd = ZERO_HASH;
        for rec in &all_lines {
            let (exp_ch, exp_cd) = compute_eval_merkle_step(
                &prev_ch,
                &prev_cd,
                &rec.step_id,
                rec.ordinal,
                rec.role.as_str(),
                &rec.content,
            );
            if rec.content_hash != exp_ch || rec.chain_digest != exp_cd {
                return Err(EvalError::new(format!(
                    "JSONL Merkle chain verification failed at ordinal {}",
                    rec.ordinal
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

        let delta_steps: Vec<AgentStepRecord> = all_lines
            .iter()
            .filter(|r| min_ordinal.is_none_or(|lo| r.ordinal > lo))
            .map(|r| AgentStepRecord {
                step_id: r.step_id.clone(),
                ordinal: r.ordinal,
                role: r.role,
                content: r.content.clone(),
                status: r.status,
            })
            .collect();

        let total_steps = all_lines.len() as u64;
        let last_ordinal = all_lines.last().map_or(0, |r| r.ordinal);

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
        let docs = read_memories_file(&self.memories_path(scope, session_id, branch))?;
        let mut rrf_scores: HashMap<String, f64> = HashMap::new();

        if let Some(ref q_text) = query.text {
            let q_terms = tokenize_alnum_lower(q_text);
            if !q_terms.is_empty() {
                let mut lex_scored: Vec<(String, f64)> = Vec::new();
                for doc in &docs {
                    let doc_terms: HashSet<String> =
                        tokenize_alnum_lower(&doc.text).into_iter().collect();
                    let matches = q_terms.iter().filter(|t| doc_terms.contains(*t)).count();
                    if matches > 0 {
                        let score = (matches as f64) / ((doc_terms.len() as f64).sqrt() + 1.0);
                        lex_scored.push((doc.id.clone(), score));
                    }
                }
                lex_scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                let take = (query.top_k * 6).max(32);
                for (idx, (doc_id, _)) in lex_scored.into_iter().take(take).enumerate() {
                    *rrf_scores.entry(doc_id).or_insert(0.0) += 1.0 / (RRF_K + (idx + 1) as f64);
                }
            }
        }

        if let Some(ref q_vec) = query.embedding {
            let mut vec_scored: Vec<(String, f32)> = Vec::new();
            for doc in &docs {
                if let Some(ref emb) = doc.embedding {
                    if emb.len() == q_vec.len() {
                        vec_scored.push((doc.id.clone(), cosine_similarity(q_vec, emb)));
                    }
                }
            }
            vec_scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let take = (query.top_k * 6).max(32);
            for (idx, (doc_id, _)) in vec_scored.into_iter().take(take).enumerate() {
                *rrf_scores.entry(doc_id).or_insert(0.0) += 1.0 / (RRF_K + (idx + 1) as f64);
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
        let kv = read_kv_file(&self.kv_path(scope, session_id, branch))?;
        Ok(kv.get(key).cloned())
    }

    fn diff_branches(
        &self,
        scope: &Scope,
        session_id: &str,
        base_branch: &str,
        target_branch: &str,
    ) -> EvalResult<AgentBranchDiff> {
        let base_steps = read_steps_file(&self.steps_path(scope, session_id, base_branch))?;
        let target_steps = read_steps_file(&self.steps_path(scope, session_id, target_branch))?;
        let base_step_ids: HashSet<&str> = base_steps.iter().map(|s| s.step_id.as_str()).collect();
        let steps_diverged = target_steps
            .iter()
            .filter(|s| !base_step_ids.contains(s.step_id.as_str()))
            .count();

        let base_mems = read_memories_file(&self.memories_path(scope, session_id, base_branch))?;
        let target_mems =
            read_memories_file(&self.memories_path(scope, session_id, target_branch))?;
        let base_mem_ids: HashSet<&str> = base_mems.iter().map(|m| m.id.as_str()).collect();
        let memories_added = target_mems
            .iter()
            .filter(|m| !base_mem_ids.contains(m.id.as_str()))
            .count();

        let base_kv = read_kv_file(&self.kv_path(scope, session_id, base_branch))?;
        let target_kv = read_kv_file(&self.kv_path(scope, session_id, target_branch))?;
        let kv_changed = target_kv
            .iter()
            .filter(|(k, v)| base_kv.get(*k) != Some(*v))
            .count();

        let records_scanned = (base_steps.len()
            + target_steps.len()
            + base_mems.len()
            + target_mems.len()
            + base_kv.len()
            + target_kv.len()) as u64;

        Ok(AgentBranchDiff {
            steps_diverged,
            memories_added,
            kv_changed,
            pages_visited: 0,
            subtrees_skipped: 0,
            records_scanned,
        })
    }

    fn merge_branch(
        &self,
        scope: &Scope,
        session_id: &str,
        src_branch: &str,
        dst_branch: &str,
    ) -> EvalResult<AgentMergeOutcome> {
        let dst_lock = self.branch_lock(scope, session_id, dst_branch)?;
        let _g = dst_lock
            .lock()
            .map_err(|_| EvalError::new("jsonl dst branch lock poisoned"))?;

        let dst_steps = read_steps_file(&self.steps_path(scope, session_id, dst_branch))?;
        let src_steps = read_steps_file(&self.steps_path(scope, session_id, src_branch))?;
        let dst_step_ids: HashSet<&str> = dst_steps.iter().map(|s| s.step_id.as_str()).collect();
        let mut tip = dst_steps
            .last()
            .map(|r| BranchTipCache {
                last_ordinal: Some(r.ordinal),
                last_content_hash: r.content_hash,
                last_chain_digest: r.chain_digest,
            })
            .unwrap_or_default();

        let mut steps_merged = 0usize;
        let new_steps: Vec<&JsonlStepLine> = src_steps
            .iter()
            .filter(|s| !dst_step_ids.contains(s.step_id.as_str()))
            .collect();
        if !new_steps.is_empty() {
            let path = self.steps_path(scope, session_id, dst_branch);
            let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
            let mut buf = Vec::with_capacity(new_steps.len() * 512);
            for s in new_steps {
                let ord = tip.last_ordinal.map_or(0, |o| o + 1);
                let (ch, cd) = compute_eval_merkle_step(
                    &tip.last_content_hash,
                    &tip.last_chain_digest,
                    &s.step_id,
                    ord,
                    s.role.as_str(),
                    &s.content,
                );
                let rec = JsonlStepLine {
                    ordinal: ord,
                    step_id: s.step_id.clone(),
                    role: s.role,
                    content: s.content.clone(),
                    status: s.status,
                    content_hash: ch,
                    chain_digest: cd,
                };
                serde_json::to_writer(&mut buf, &rec)?;
                buf.push(b'\n');
                tip = BranchTipCache {
                    last_ordinal: Some(ord),
                    last_content_hash: ch,
                    last_chain_digest: cd,
                };
                steps_merged += 1;
            }
            file.write_all(&buf)?;
            file.sync_data()?;
        }

        let dst_mems = read_memories_file(&self.memories_path(scope, session_id, dst_branch))?;
        let src_mems = read_memories_file(&self.memories_path(scope, session_id, src_branch))?;
        let dst_mem_ids: HashSet<&str> = dst_mems.iter().map(|m| m.id.as_str()).collect();
        let new_mems: Vec<&JsonlMemoryLine> = src_mems
            .iter()
            .filter(|m| !dst_mem_ids.contains(m.id.as_str()))
            .collect();
        let memories_merged = new_mems.len();
        if !new_mems.is_empty() {
            let path = self.memories_path(scope, session_id, dst_branch);
            let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
            let mut buf = Vec::with_capacity(new_mems.len() * 1024);
            for m in new_mems {
                serde_json::to_writer(&mut buf, m)?;
                buf.push(b'\n');
            }
            file.write_all(&buf)?;
            file.sync_data()?;
        }

        let dst_kv = read_kv_file(&self.kv_path(scope, session_id, dst_branch))?;
        let src_kv = read_kv_file(&self.kv_path(scope, session_id, src_branch))?;
        let new_kv: Vec<(&String, &Value)> = src_kv
            .iter()
            .filter(|(k, v)| dst_kv.get(*k) != Some(*v))
            .collect();
        let kv_keys_merged = new_kv.len();
        if !new_kv.is_empty() {
            let path = self.kv_path(scope, session_id, dst_branch);
            let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
            let mut buf = Vec::with_capacity(new_kv.len() * 128);
            for (k, v) in new_kv {
                serde_json::to_writer(
                    &mut buf,
                    &JsonlKvLine {
                        key: k.clone(),
                        value: v.clone(),
                    },
                )?;
                buf.push(b'\n');
            }
            file.write_all(&buf)?;
            file.sync_data()?;
        }

        // Propagate tool effects if present.
        let src_tools_path = self.tools_path(scope, session_id, src_branch);
        if src_tools_path.exists() {
            let reader = BufReader::new(File::open(&src_tools_path)?);
            let mut entries: Vec<AgentToolEffect> = Vec::new();
            for line in reader.lines() {
                let l = line?;
                if !l.trim().is_empty() {
                    if let Ok(te) = serde_json::from_str::<AgentToolEffect>(&l) {
                        entries.push(te);
                    }
                }
            }
            if !entries.is_empty() {
                let dst_tools_path = self.tools_path(scope, session_id, dst_branch);
                let mut file = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&dst_tools_path)?;
                let mut buf = Vec::with_capacity(entries.len() * 256);
                for te in entries {
                    serde_json::to_writer(&mut buf, &te)?;
                    buf.push(b'\n');
                }
                file.write_all(&buf)?;
                file.sync_data()?;
            }
        }

        self.set_tip(scope, session_id, dst_branch, tip)?;
        Ok(AgentMergeOutcome {
            merged: true,
            steps_merged,
            memories_merged,
            kv_keys_merged,
        })
    }
}
