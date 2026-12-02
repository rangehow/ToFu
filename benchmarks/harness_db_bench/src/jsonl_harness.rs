//! Append-only JSONL file harness (Codex / Claude Code style) for head-to-head
//! comparison under matched `sync_data()` durability.
//!
//! ## Responsibility
//! Models real-world file-based agent session harnesses:
//! - One append-only `.jsonl` transcript file per branch (`<root>/<branch>.jsonl`)
//!   and optional memory file (`<root>/<branch>.mem.jsonl`), calling `File::sync_data()`
//!   on every committed frame.
//! - Branch forks copy the branch files (`fs::copy` + `sync_data` + `sync_directory`).
//! - Context load reads the entire `.jsonl` file, deserializes every JSON line, and
//!   verifies the BLAKE3 hash chain linearly from line 0.
//! - Diff and hybrid search perform full linear scans over JSONL records.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{compute_bench_merkle_step, cosine_similarity, BenchMemoryDoc};

const ZERO_HASH: [u8; 32] = [0u8; 32];

/// One persisted JSONL step line.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JsonlStepLine {
    pub ordinal: u64,
    pub step_id: String,
    pub role: String,
    pub content: String,
    pub content_hash: [u8; 32],
    pub chain_digest: [u8; 32],
}

/// One persisted JSONL memory document line.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JsonlMemoryLine {
    pub id: String,
    pub namespace: String,
    pub text: String,
    pub embedding: Vec<f32>,
}

/// Result of diffing two JSONL branch files.
#[derive(Clone, Debug, Default)]
pub struct JsonlBranchDiff {
    pub steps_added: usize,
    pub memories_added: usize,
    pub lines_scanned: u64,
}

/// Hybrid search hit from linear JSONL scan.
#[derive(Clone, Debug)]
pub struct JsonlHybridHit {
    pub doc_id: String,
    pub rrf_score: f64,
}

/// Directory-backed append-only JSONL harness.
pub struct JsonlHarness {
    pub root_dir: PathBuf,
}

impl JsonlHarness {
    /// Creates or opens a JSONL harness directory.
    pub fn open(root_dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(root_dir)?;
        Ok(Self {
            root_dir: root_dir.to_path_buf(),
        })
    }

    pub fn steps_path(&self, branch: &str) -> PathBuf {
        self.root_dir.join(format!("{branch}.steps.jsonl"))
    }

    pub fn memories_path(&self, branch: &str) -> PathBuf {
        self.root_dir.join(format!("{branch}.memories.jsonl"))
    }

    /// Appends a batch of steps to `<branch>.steps.jsonl` and calls `sync_data()`.
    pub fn append_steps_batch(
        &self,
        branch: &str,
        start_ordinal: u64,
        mut prev_ch: [u8; 32],
        mut prev_cd: [u8; 32],
        contents: &[(String, &str, String)],
    ) -> io::Result<([u8; 32], [u8; 32])> {
        let path = self.steps_path(branch);
        let existed = path.exists();
        let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
        let mut buf = Vec::with_capacity(contents.len() * 512);
        for (idx, (step_id, role, content)) in contents.iter().enumerate() {
            let ord = start_ordinal + (idx as u64);
            let (ch, cd) = compute_bench_merkle_step(&prev_ch, &prev_cd, step_id, ord, content);
            let rec = JsonlStepLine {
                ordinal: ord,
                step_id: step_id.clone(),
                role: (*role).to_string(),
                content: content.clone(),
                content_hash: ch,
                chain_digest: cd,
            };
            serde_json::to_writer(&mut buf, &rec)
                .map_err(|e| io::Error::other(format!("jsonl serialize error: {e}")))?;
            buf.push(b'\n');
            prev_ch = ch;
            prev_cd = cd;
        }
        file.write_all(&buf)?;
        file.sync_data()?;
        if !existed {
            sync_dir(&self.root_dir)?;
        }
        Ok((prev_ch, prev_cd))
    }

    /// Bulk-appends steps WITHOUT Merkle hashing (used ONLY in Benchmark 6 negative control).
    pub fn bulk_append_steps_unhashed(
        &self,
        branch: &str,
        start_ordinal: u64,
        contents: &[(String, &str, String)],
    ) -> io::Result<()> {
        let path = self.steps_path(branch);
        let existed = path.exists();
        let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
        let mut buf = Vec::with_capacity(contents.len() * 512);
        for (idx, (step_id, role, content)) in contents.iter().enumerate() {
            let ord = start_ordinal + (idx as u64);
            let rec = JsonlStepLine {
                ordinal: ord,
                step_id: step_id.clone(),
                role: (*role).to_string(),
                content: content.clone(),
                content_hash: ZERO_HASH,
                chain_digest: ZERO_HASH,
            };
            serde_json::to_writer(&mut buf, &rec)
                .map_err(|e| io::Error::other(format!("jsonl serialize error: {e}")))?;
            buf.push(b'\n');
        }
        file.write_all(&buf)?;
        file.sync_data()?;
        if !existed {
            sync_dir(&self.root_dir)?;
        }
        Ok(())
    }

    /// Reads the entire `<branch>.steps.jsonl` file and cryptographically verifies
    /// every line's BLAKE3 Merkle chain from genesis.
    pub fn read_and_verify_full_history(
        &self,
        branch: &str,
    ) -> io::Result<(Vec<JsonlStepLine>, [u8; 32], u64)> {
        let file = File::open(self.steps_path(branch))?;
        let reader = BufReader::with_capacity(128 * 1024, file);
        let mut out = Vec::new();
        let mut prev_ch = ZERO_HASH;
        let mut prev_cd = ZERO_HASH;
        for line_res in reader.lines() {
            let line = line_res?;
            if line.trim().is_empty() {
                continue;
            }
            let rec: JsonlStepLine = serde_json::from_str(&line)
                .map_err(|e| io::Error::other(format!("jsonl parse error: {e}")))?;
            let (exp_ch, exp_cd) = compute_bench_merkle_step(
                &prev_ch,
                &prev_cd,
                &rec.step_id,
                rec.ordinal,
                &rec.content,
            );
            assert_eq!(rec.content_hash, exp_ch, "JSONL content_hash mismatch");
            assert_eq!(rec.chain_digest, exp_cd, "JSONL chain_digest mismatch");
            prev_ch = exp_ch;
            prev_cd = exp_cd;
            out.push(rec);
        }
        let scanned = out.len() as u64;
        Ok((out, prev_cd, scanned))
    }

    /// Appends memory documents to `<branch>.memories.jsonl` with `sync_data()`.
    pub fn append_memories_batch(&self, branch: &str, docs: &[BenchMemoryDoc]) -> io::Result<()> {
        let path = self.memories_path(branch);
        let existed = path.exists();
        let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
        let mut buf = Vec::with_capacity(docs.len() * 1024);
        for doc in docs {
            let rec = JsonlMemoryLine {
                id: doc.id.clone(),
                namespace: doc.namespace.clone(),
                text: doc.text.clone(),
                embedding: doc.embedding.clone(),
            };
            serde_json::to_writer(&mut buf, &rec)
                .map_err(|e| io::Error::other(format!("jsonl mem serialize error: {e}")))?;
            buf.push(b'\n');
        }
        file.write_all(&buf)?;
        file.sync_data()?;
        if !existed {
            sync_dir(&self.root_dir)?;
        }
        Ok(())
    }

    /// Forks `from_branch` -> `new_branch` by copying its JSONL files + `sync_data()` + dir sync.
    pub fn fork_branch(&self, from_branch: &str, new_branch: &str) -> io::Result<()> {
        let src_steps = self.steps_path(from_branch);
        let dst_steps = self.steps_path(new_branch);
        if src_steps.exists() {
            fs::copy(&src_steps, &dst_steps)?;
            File::open(&dst_steps)?.sync_data()?;
        }
        let src_mems = self.memories_path(from_branch);
        let dst_mems = self.memories_path(new_branch);
        if src_mems.exists() {
            fs::copy(&src_mems, &dst_mems)?;
            File::open(&dst_mems)?.sync_data()?;
        }
        sync_dir(&self.root_dir)?;
        Ok(())
    }

    /// Linearly diffs two JSONL branches by parsing both step and memory files.
    pub fn diff_branches(&self, base_branch: &str, target_branch: &str) -> io::Result<JsonlBranchDiff> {
        let mut lines_scanned = 0u64;
        let mut base_ords: BTreeMap<u64, ()> = BTreeMap::new();
        if self.steps_path(base_branch).exists() {
            let reader = BufReader::new(File::open(self.steps_path(base_branch))?);
            for line in reader.lines() {
                let l = line?;
                if l.trim().is_empty() {
                    continue;
                }
                let rec: JsonlStepLine = serde_json::from_str(&l)
                    .map_err(|e| io::Error::other(format!("jsonl diff parse: {e}")))?;
                base_ords.insert(rec.ordinal, ());
                lines_scanned += 1;
            }
        }
        let mut steps_added = 0usize;
        if self.steps_path(target_branch).exists() {
            let reader = BufReader::new(File::open(self.steps_path(target_branch))?);
            for line in reader.lines() {
                let l = line?;
                if l.trim().is_empty() {
                    continue;
                }
                let rec: JsonlStepLine = serde_json::from_str(&l)
                    .map_err(|e| io::Error::other(format!("jsonl diff parse: {e}")))?;
                lines_scanned += 1;
                if !base_ords.contains_key(&rec.ordinal) {
                    steps_added += 1;
                }
            }
        }

        let mut base_mems: HashMap<String, ()> = HashMap::new();
        if self.memories_path(base_branch).exists() {
            let reader = BufReader::new(File::open(self.memories_path(base_branch))?);
            for line in reader.lines() {
                let l = line?;
                if l.trim().is_empty() {
                    continue;
                }
                let rec: JsonlMemoryLine = serde_json::from_str(&l)
                    .map_err(|e| io::Error::other(format!("jsonl mem parse: {e}")))?;
                base_mems.insert(rec.id, ());
                lines_scanned += 1;
            }
        }
        let mut memories_added = 0usize;
        if self.memories_path(target_branch).exists() {
            let reader = BufReader::new(File::open(self.memories_path(target_branch))?);
            for line in reader.lines() {
                let l = line?;
                if l.trim().is_empty() {
                    continue;
                }
                let rec: JsonlMemoryLine = serde_json::from_str(&l)
                    .map_err(|e| io::Error::other(format!("jsonl mem parse: {e}")))?;
                lines_scanned += 1;
                if !base_mems.contains_key(&rec.id) {
                    memories_added += 1;
                }
            }
        }

        Ok(JsonlBranchDiff {
            steps_added,
            memories_added,
            lines_scanned,
        })
    }

    /// Linearly scans `<branch>.memories.jsonl`, scoring term overlap + cosine similarity + RRF.
    pub fn search_hybrid_linear(
        &self,
        branch: &str,
        query_text: &str,
        query_embedding: &[f32],
        limit: usize,
    ) -> io::Result<Vec<JsonlHybridHit>> {
        let reader = BufReader::with_capacity(128 * 1024, File::open(self.memories_path(branch))?);
        let q_terms: Vec<String> = query_text
            .split_whitespace()
            .map(|t| t.to_lowercase())
            .filter(|t| !t.is_empty())
            .collect();

        // Last-write-wins map per doc_id (append-only JSONL semantics).
        let mut docs: HashMap<String, (f64, f32)> = HashMap::new();
        for line in reader.lines() {
            let l = line?;
            if l.trim().is_empty() {
                continue;
            }
            let rec: JsonlMemoryLine = serde_json::from_str(&l)
                .map_err(|e| io::Error::other(format!("jsonl search parse: {e}")))?;
            let lower = rec.text.to_lowercase();
            let lex_hits = q_terms
                .iter()
                .filter(|t| lower.contains(t.as_str()))
                .count() as f64;
            let vec_sim = cosine_similarity(query_embedding, &rec.embedding);
            docs.insert(rec.id, (lex_hits, vec_sim));
        }

        let mut lex_ranked: Vec<(String, f64)> = docs
            .iter()
            .filter(|(_, (lex, _))| *lex > 0.0)
            .map(|(id, (lex, _))| (id.clone(), *lex))
            .collect();
        lex_ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        let mut vec_ranked: Vec<(String, f32)> = docs
            .iter()
            .map(|(id, (_, sim))| (id.clone(), *sim))
            .collect();
        vec_ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        let cand = (limit * 4).max(64);
        let mut rrf: HashMap<String, f64> = HashMap::new();
        for (idx, (id, _)) in lex_ranked.into_iter().take(cand).enumerate() {
            *rrf.entry(id).or_default() += 1.0 / (60.0 + (idx + 1) as f64);
        }
        for (idx, (id, _)) in vec_ranked.into_iter().take(cand).enumerate() {
            *rrf.entry(id).or_default() += 1.0 / (60.0 + (idx + 1) as f64);
        }

        let mut hits: Vec<JsonlHybridHit> = rrf
            .into_iter()
            .map(|(doc_id, rrf_score)| JsonlHybridHit { doc_id, rrf_score })
            .collect();
        hits.sort_by(|a, b| {
            b.rrf_score
                .total_cmp(&a.rrf_score)
                .then_with(|| a.doc_id.cmp(&b.doc_id))
        });
        hits.truncate(limit);
        Ok(hits)
    }
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generate_hybrid_corpus;

    #[test]
    fn jsonl_append_verify_fork_and_search_work() {
        let dir = tempfile::tempdir().unwrap();
        let h = JsonlHarness::open(dir.path()).unwrap();
        let steps = vec![
            ("s0".into(), "user", "hi".into()),
            ("s1".into(), "assistant", "hello".into()),
        ];
        h.append_steps_batch("main", 0, ZERO_HASH, ZERO_HASH, &steps)
            .unwrap();
        let (rows, _, scanned) = h.read_and_verify_full_history("main").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(scanned, 2);

        let (docs, queries, _) = generate_hybrid_corpus(9, 16, 16, 4, 1);
        h.append_memories_batch("main", &docs).unwrap();
        h.fork_branch("main", "fork-1").unwrap();
        let hits = h
            .search_hybrid_linear("fork-1", &queries[0].text, &queries[0].embedding, 5)
            .unwrap();
        assert_eq!(hits.len(), 5);
    }
}
