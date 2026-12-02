//! `AgentStorageBackend` implementation backed by `tofu-harness-db` (`Durability::Strict`).
//!
//! ## Responsibility
//! Maps the pluggable [`AgentStorageBackend`] trait directly onto `tofu-harness-db`'s
//! native primitives:
//! - O(1) COW writable branches (`fork_branch`)
//! - Atomic `ExecutionFrame` commits with BLAKE3 Merkle chains + idempotent receipts
//! - Cryptographically certified O(delta) context continuation (`read_context_since`)
//! - Branch-isolated transactional BM25 + HNSW + RRF hybrid memory (`search_memory`)
//! - Structural COW B+Tree diff with O(1) subtree skipping (`diff_branches`)
//! - Divergent 3-way semantic merge (`merge_branch`)
//!
//! ## Invariants
//! - Every API call forwards the explicit multi-tenant [`Scope`].
//! - Opened strictly with `Durability::Strict` (`fdatasync` per commit).

use std::path::{Path, PathBuf};

use serde_json::Value;
use tofu_engine::Durability;
use tofu_harness_db::{
    ConflictPolicy, CreateSessionRequest, ExecutionFrame, HarnessConfig, HarnessDb, HybridQuery,
    MemoryUpsert, Scope, StepInput, StepRole, StepStatus, TokenUsage, ToolCallRecord,
    ToolEffectRecord, ToolEffectState,
};

use crate::backend::{
    AgentBranchDiff, AgentCommitReceipt, AgentContextDelta, AgentCursor, AgentFrameInput,
    AgentMemoryHit, AgentMemoryQuery, AgentMergeOutcome, AgentStepRecord, AgentStepRole,
    AgentStepStatus, AgentStorageBackend, AgentToolEffectState,
};
use crate::{dir_size_bytes, EvalError, EvalResult};

/// Production `tofu-harness-db` backend implementing [`AgentStorageBackend`].
pub struct TofuHarnessBackend {
    root_dir: PathBuf,
    db: HarnessDb,
}

impl TofuHarnessBackend {
    /// Opens or creates a `tofu-harness-db` store at `root_dir` under `Durability::Strict`.
    pub fn open(root_dir: &Path) -> EvalResult<Self> {
        let db = HarnessDb::open(
            root_dir,
            HarnessConfig {
                durability: Durability::Strict,
                ..HarnessConfig::default()
            },
        )?;
        Ok(Self {
            root_dir: root_dir.to_path_buf(),
            db,
        })
    }

    /// Exposes the underlying [`HarnessDb`] handle for crash-recovery / offline verification.
    pub fn inner(&self) -> &HarnessDb {
        &self.db
    }
}

impl AgentStorageBackend for TofuHarnessBackend {
    fn backend_name(&self) -> &'static str {
        "tofu-harness-db"
    }

    fn disk_footprint_bytes(&self) -> u64 {
        dir_size_bytes(&self.root_dir)
    }

    fn create_session(&self, scope: &Scope, session_id: &str, title: &str) -> EvalResult<()> {
        let _ = self.db.create_session(
            scope,
            CreateSessionRequest {
                session_id: Some(session_id.to_string()),
                title: title.to_string(),
                ..CreateSessionRequest::default()
            },
        )?;
        Ok(())
    }

    fn fork_branch(
        &self,
        scope: &Scope,
        session_id: &str,
        from_branch: &str,
        new_branch: &str,
    ) -> EvalResult<()> {
        let _ = self
            .db
            .fork_branch(scope, session_id, from_branch, new_branch, Value::Null)?;
        Ok(())
    }

    fn commit_frame(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
        frame: AgentFrameInput,
    ) -> EvalResult<AgentCommitReceipt> {
        let steps: Vec<StepInput> = frame
            .steps
            .into_iter()
            .map(|s| StepInput {
                step_id: Some(s.step_id),
                parent_step_id: None,
                role: to_tofu_role(s.role),
                content: s.content,
                structured_payload: None,
                tool_calls: s
                    .tool_calls
                    .into_iter()
                    .map(|tc| ToolCallRecord::new(tc.call_id, tc.tool_name, tc.arguments))
                    .collect(),
                artifacts: Vec::new(),
                token_usage: TokenUsage {
                    input_tokens: s.token_usage.input_tokens,
                    output_tokens: s.token_usage.output_tokens,
                    cached_tokens: 0,
                    cost_micro_usd: s.token_usage.cost_micro_usd,
                },
                status: to_tofu_status(s.status),
                created_at_ms: None,
            })
            .collect();

        let tool_effects: Vec<ToolEffectRecord> = frame
            .tool_effects
            .into_iter()
            .map(|te| ToolEffectRecord {
                call_id: te.call_id,
                tool_name: te.tool_name,
                args_hash: te.args_hash,
                state: match te.state {
                    AgentToolEffectState::Intent => ToolEffectState::Intent,
                    AgentToolEffectState::Completed { output } => ToolEffectState::Completed {
                        output,
                        output_artifact_id: None,
                    },
                    AgentToolEffectState::Failed { error } => ToolEffectState::Failed { error },
                },
                idempotency_key: te.idempotency_key,
            })
            .collect();

        let memory_upserts: Vec<MemoryUpsert> = frame
            .memory_upserts
            .into_iter()
            .map(|m| MemoryUpsert {
                id: m.id,
                namespace: m.namespace,
                text: m.text,
                embedding: m.embedding,
                metadata: m.metadata,
                created_at_ms: Some(m.created_at_ms),
            })
            .collect();

        let receipt = self.db.commit_frame(
            scope,
            session_id,
            branch,
            ExecutionFrame {
                command_id: frame.command_id,
                steps,
                tool_effects,
                memory_upserts,
                kv_puts: frame.kv_puts,
                ..ExecutionFrame::default()
            },
        )?;

        Ok(AgentCommitReceipt {
            steps_appended: receipt.steps_appended,
            last_ordinal: receipt.last_ordinal,
            cursor: AgentCursor::Tofu(receipt.cursor),
        })
    }

    fn read_context_since(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
        cursor: Option<&AgentCursor>,
    ) -> EvalResult<AgentContextDelta> {
        let tofu_cursor = match cursor {
            None => None,
            Some(AgentCursor::Tofu(c)) => Some(c.clone()),
            Some(AgentCursor::Generic { .. }) => {
                return Err(EvalError::new(
                    "TofuHarnessBackend received non-Tofu cursor",
                ));
            }
        };

        let delta = self
            .db
            .read_context_since(scope, session_id, branch, tofu_cursor)?;

        let total_steps = delta.cursor.total_steps;
        let steps: Vec<AgentStepRecord> = delta
            .steps
            .into_iter()
            .map(|s| AgentStepRecord {
                step_id: s.step_id,
                ordinal: s.ordinal,
                role: from_tofu_role(s.role),
                content: s.content,
                status: from_tofu_status(s.status),
            })
            .collect();

        Ok(AgentContextDelta {
            steps,
            cursor: AgentCursor::Tofu(delta.cursor),
            full_rebuild: delta.full_rebuild,
            steps_scanned: delta.steps_scanned,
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
        let hq = match (&query.text, &query.embedding) {
            (Some(text), Some(emb)) => HybridQuery::hybrid(text.clone(), emb.clone(), query.top_k),
            (Some(text), None) => HybridQuery::text(text.clone(), query.top_k),
            (None, Some(emb)) => HybridQuery::vector(emb.clone(), query.top_k),
            (None, None) => return Ok(Vec::new()),
        };

        let hits = self.db.search_memory(scope, session_id, branch, &hq)?;
        Ok(hits
            .into_iter()
            .map(|h| AgentMemoryHit {
                doc_id: h.doc_id,
                score: h.score,
            })
            .collect())
    }

    fn get_kv(
        &self,
        scope: &Scope,
        session_id: &str,
        branch: &str,
        key: &str,
    ) -> EvalResult<Option<Value>> {
        Ok(self.db.get_kv(scope, session_id, branch, key)?)
    }

    fn diff_branches(
        &self,
        scope: &Scope,
        session_id: &str,
        base_branch: &str,
        target_branch: &str,
    ) -> EvalResult<AgentBranchDiff> {
        let rep = self
            .db
            .diff_branches(scope, session_id, base_branch, target_branch)?;
        let steps_diverged = rep.steps_added.len() + rep.steps_modified.len();
        let kv_changed = rep.kv_added.len() + rep.kv_modified.len();
        Ok(AgentBranchDiff {
            steps_diverged,
            memories_added: rep.memories_added.len(),
            kv_changed,
            pages_visited: rep.diff_stats.pages_visited,
            subtrees_skipped: rep.diff_stats.subtrees_skipped,
            records_scanned: rep.diff_stats.pages_visited,
        })
    }

    fn merge_branch(
        &self,
        scope: &Scope,
        session_id: &str,
        src_branch: &str,
        dst_branch: &str,
    ) -> EvalResult<AgentMergeOutcome> {
        let rep = self.db.merge_branch(
            scope,
            session_id,
            src_branch,
            dst_branch,
            ConflictPolicy::SourceWins,
        )?;
        Ok(AgentMergeOutcome {
            merged: rep.merged,
            steps_merged: rep.steps_merged,
            memories_merged: rep.memories_merged,
            kv_keys_merged: rep.kv_keys_merged,
        })
    }
}

fn to_tofu_role(r: AgentStepRole) -> StepRole {
    match r {
        AgentStepRole::System => StepRole::System,
        AgentStepRole::User => StepRole::User,
        AgentStepRole::Assistant => StepRole::Assistant,
        AgentStepRole::Tool => StepRole::Tool,
    }
}

fn from_tofu_role(r: StepRole) -> AgentStepRole {
    match r {
        StepRole::System => AgentStepRole::System,
        StepRole::User => AgentStepRole::User,
        StepRole::Assistant => AgentStepRole::Assistant,
        StepRole::Tool | StepRole::Checkpoint | StepRole::Compaction => AgentStepRole::Tool,
    }
}

fn to_tofu_status(s: AgentStepStatus) -> StepStatus {
    match s {
        AgentStepStatus::Running => StepStatus::Running,
        AgentStepStatus::Completed => StepStatus::Completed,
        AgentStepStatus::Failed => StepStatus::Failed,
    }
}

fn from_tofu_status(s: StepStatus) -> AgentStepStatus {
    match s {
        StepStatus::Running | StepStatus::Pending | StepStatus::Interrupted => {
            AgentStepStatus::Running
        }
        StepStatus::Completed => AgentStepStatus::Completed,
        StepStatus::Failed => AgentStepStatus::Failed,
    }
}
