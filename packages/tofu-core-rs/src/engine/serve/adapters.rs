//! Live Turn projection, artifact offloader, approval gate, durable store, and heartbeat guard.

use super::*;

/// Canonical tool-round presentation fields preserved across the live
/// projection lifecycle (`docs/RUST_REWRITE_EVIDENCE.md`).
pub(super) const TOOL_PRESENTATION_FIELDS: &[&str] = &[
    "roundNum",
    "llmRound",
    "toolCallId",
    "toolName",
    "query",
    "toolArgs",
    "tStart",
    "attentionKind",
    "source",
    "parentToolCallId",
    "programCallId",
    "_programCallId",
    "_toolRoot",
    "_hiddenToolAdapter",
    "_repaired",
    "_batchQueries",
    "_batchUrls",
    "_mcpLinks",
    "_serverDownload",
    "_swarm",
    "assistantContent",
    "thinking",
    "rejection",
    "_rejected",
];

/// Maximum number of individual segment operations emitted before collapsing
/// to a single `set ["segments"]` replacement (well below
/// `MAX_TURN_PROJECTION_PATCH_OPERATIONS`).
const MAX_INCREMENTAL_SEGMENT_OPS: usize = 32;

/// Contract ceiling from `contracts/conversation_sync_v3.yaml`
/// (`TurnActivityTimeline.entries.maxItems`).
const MAX_TURN_ACTIVITY_ENTRIES: usize = 128;

fn truncate_chars(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

fn clean_fallback_activity_detail<'a>(reason: &'a str, kind: Option<&str>) -> &'a str {
    let trimmed = reason.trim();
    if let Some(k) = kind.map(str::trim).filter(|k| !k.is_empty()) {
        if let Some(rest) = trimmed.strip_prefix(k) {
            if let Some(after_colon) = rest.strip_prefix(':') {
                let cleaned = after_colon.trim();
                if !cleaned.is_empty() {
                    return cleaned;
                }
            }
        }
    }
    trimmed
}

/// The live Turn projection owner used by the resident engine. Exposed so a
/// composed host can bind the same projection to `StorageV2DurableStore`
/// instead of growing a second projection implementation.
pub struct LiveProjection {
    pub(super) planner: bool,
    pub(super) bounded_execution: bool,
    next_sequence: AtomicU64,
    next_revision: AtomicU64,
    checkpoint_committed: AtomicBool,
    pub(super) state: Mutex<ProjectionAccumulator>,
}

/// Copy-on-write shared JSON value used inside [`ProjectionAccumulator`] so
/// [`LiveProjection::prepare_staged`] clones only `Arc` pointers across all
/// untouched tool rounds and projection segments instead of deep-cloning the
/// entire multi-MB turn state on every structural event (O(R^2) -> O(1)).
#[derive(Clone, Debug, PartialEq)]
pub(super) struct SharedValue(Arc<Value>);

impl SharedValue {
    fn new(value: Value) -> Self {
        Self(Arc::new(value))
    }

    fn make_mut(&mut self) -> &mut Value {
        Arc::make_mut(&mut self.0)
    }

    fn as_object_mut(&mut self) -> Option<&mut Map<String, Value>> {
        self.make_mut().as_object_mut()
    }

    fn to_value(&self) -> Value {
        (*self.0).clone()
    }
}

impl std::ops::Deref for SharedValue {
    type Target = Value;

    fn deref(&self) -> &Value {
        &self.0
    }
}

impl serde::Serialize for SharedValue {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl PartialEq<Value> for SharedValue {
    fn eq(&self, other: &Value) -> bool {
        *self.0 == *other
    }
}

#[derive(Clone)]
pub(super) struct ProjectionAccumulator {
    content: String,
    thinking: String,
    tool_rounds: Vec<SharedValue>,
    by_call_id: Arc<HashMap<String, Vec<usize>>>,
    by_operation_id: Arc<HashMap<String, usize>>,
    by_program_call_id: Arc<HashMap<String, Vec<usize>>>,
    tool_segments: Vec<SharedValue>,
    seen_block_ids: Arc<HashSet<String>>,
    round_seg_spans: Arc<Vec<(usize, usize)>>,
    committed_segments: Vec<SharedValue>,
    delta_touched_text: bool,
    file_changes: Arc<BTreeMap<String, SharedValue>>,
    file_task: Option<String>,
    file_undo_operation: Option<String>,
    file_undo_exclusive: bool,
    rolled_back: Arc<Vec<SharedValue>>,
    /// Committed `_bgCommandInjects` evidence blocks for this Turn (preserved
    /// across checkpoint resumes and appended dynamically as each verified
    /// `background_command_inject` event commits).
    bg_command_injects: Arc<Vec<SharedValue>>,
    evidence_ledger: Option<Arc<Value>>,
    usage: TurnUsageTotals,
    prior_round_offset: u32,
    model: Option<String>,
    provider_id: Option<String>,
    thinking_depth: Option<String>,
    fallback_from: Option<String>,
    fallback_model: Option<String>,
    fallback_kind: Option<String>,
    fallback_reason: Option<String>,
    activity_entries: Arc<Vec<SharedValue>>,
    activity_seq: u64,
    activity_dropped: u64,
    started_at_ms: u64,
    started_instant: std::time::Instant,
    admission_wait_ms: u64,
    recovered_timing: RecoveredTimingHistory,
    timing: TurnTimingRecorder,
    projection_initialized: bool,
}

#[derive(Debug, Clone)]
struct RecordedRoundTiming {
    round_num: u32,
    start_offset_ms: u64,
    first_token_offset_ms: Option<u64>,
    llm_end_offset_ms: Option<u64>,
    end_offset_ms: Option<u64>,
    model: Option<String>,
    provider_elapsed_ms: Option<u64>,
    provider_ttft_ms: Option<u64>,
}

#[derive(Debug, Clone)]
struct RecordedStatusSpan {
    id: String,
    phase: String,
    attention: &'static str,
    start_offset_ms: u64,
    end_offset_ms: Option<u64>,
    last_offset_ms: u64,
    count: u64,
    model: Option<String>,
    round_num: Option<u32>,
}

#[derive(Debug, Clone, Default)]
struct TurnTimingRecorder {
    round_offset: u32,
    first_round_start_offset_ms: Option<u64>,
    first_activity_offset_ms: Option<u64>,
    first_delta_offset_ms: Option<u64>,
    rounds: Vec<RecordedRoundTiming>,
    retry_wait_started_ms: Option<u64>,
    retry_wait_ms: u64,
    compaction_started_ms: Option<u64>,
    compaction_ms: u64,
    approval_wait_started_ms: Option<u64>,
    approval_wait_ms: u64,
    status_history: Vec<RecordedStatusSpan>,
    status_seq: u64,
    startup_phase_attrs: Option<Map<String, Value>>,
}

impl TurnTimingRecorder {
    fn new() -> Self {
        let mut rec = Self::default();
        rec.push_status("starting", "progress", 0, None, None);
        rec
    }

    fn close_open_wait(&mut self, offset_ms: u64) {
        if let Some(start) = self.retry_wait_started_ms.take() {
            self.retry_wait_ms = self
                .retry_wait_ms
                .saturating_add(offset_ms.saturating_sub(start));
        }
        if let Some(start) = self.compaction_started_ms.take() {
            self.compaction_ms = self
                .compaction_ms
                .saturating_add(offset_ms.saturating_sub(start));
        }
        if let Some(start) = self.approval_wait_started_ms.take() {
            self.approval_wait_ms = self
                .approval_wait_ms
                .saturating_add(offset_ms.saturating_sub(start));
        }
    }

    fn push_status(
        &mut self,
        phase: &str,
        attention: &'static str,
        offset_ms: u64,
        model: Option<&str>,
        round_num: Option<u32>,
    ) {
        if let Some(last) = self.status_history.last_mut() {
            if last.phase == phase && last.round_num == round_num {
                last.count = last.count.saturating_add(1);
                last.last_offset_ms = offset_ms;
                return;
            }
            last.end_offset_ms = Some(offset_ms);
            last.last_offset_ms = offset_ms;
        }
        self.status_seq = self.status_seq.saturating_add(1);
        self.status_history.push(RecordedStatusSpan {
            id: format!("st-{}", self.status_seq),
            phase: phase.to_owned(),
            attention,
            start_offset_ms: offset_ms,
            end_offset_ms: None,
            last_offset_ms: offset_ms,
            count: 1,
            model: model.filter(|s| !s.is_empty()).map(str::to_owned),
            round_num,
        });
    }

    fn observe(
        &mut self,
        offset_ms: u64,
        event_type: Option<&str>,
        event: &Value,
        default_model: Option<&str>,
    ) {
        let round_num = event
            .get("roundNum")
            .and_then(Value::as_u64)
            .map(|n| n as u32);
        let event_model = event
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(default_model);

        match event_type {
            Some("round_start") => {
                self.close_open_wait(offset_ms);
                if let Some(prev) = self.rounds.last_mut() {
                    if prev.end_offset_ms.is_none() {
                        prev.end_offset_ms = Some(offset_ms);
                    }
                    if prev.llm_end_offset_ms.is_none() {
                        prev.llm_end_offset_ms = Some(offset_ms);
                    }
                }
                if self.first_round_start_offset_ms.is_none() {
                    self.first_round_start_offset_ms = Some(offset_ms);
                }
                if self.first_activity_offset_ms.is_none() {
                    self.first_activity_offset_ms = Some(offset_ms);
                }
                let local_rn =
                    round_num.unwrap_or_else(|| (self.rounds.len() as u32).saturating_add(1));
                let rn = local_rn.saturating_add(self.round_offset);
                self.rounds.push(RecordedRoundTiming {
                    round_num: rn,
                    start_offset_ms: offset_ms,
                    first_token_offset_ms: None,
                    llm_end_offset_ms: None,
                    end_offset_ms: None,
                    model: event_model.map(str::to_owned),
                    provider_elapsed_ms: None,
                    provider_ttft_ms: None,
                });
                self.push_status(
                    "waiting_model",
                    "progress",
                    offset_ms,
                    event_model,
                    Some(rn),
                );
            }
            Some("delta") => {
                self.close_open_wait(offset_ms);
                if self.first_activity_offset_ms.is_none() {
                    self.first_activity_offset_ms = Some(offset_ms);
                }
                if self.first_delta_offset_ms.is_none() {
                    self.first_delta_offset_ms = Some(offset_ms);
                }
                let active_rn = if let Some(cur) = self.rounds.last_mut() {
                    if cur.first_token_offset_ms.is_none() {
                        cur.first_token_offset_ms = Some(offset_ms);
                    }
                    Some(cur.round_num)
                } else {
                    None
                };
                self.push_status("streaming", "progress", offset_ms, event_model, active_rn);
            }
            Some("tool_start") => {
                self.close_open_wait(offset_ms);
                if self.first_activity_offset_ms.is_none() {
                    self.first_activity_offset_ms = Some(offset_ms);
                }
                let active_rn = if let Some(cur) = self.rounds.last_mut() {
                    if cur.first_token_offset_ms.is_none() {
                        cur.first_token_offset_ms = Some(offset_ms);
                    }
                    if cur.llm_end_offset_ms.is_none() {
                        cur.llm_end_offset_ms = Some(offset_ms);
                    }
                    Some(cur.round_num)
                } else {
                    None
                };
                self.push_status("tool_exec", "progress", offset_ms, event_model, active_rn);
            }
            Some("round_usage") => {
                let raw_usage = event.get("usage");
                let elapsed = raw_usage
                    .and_then(|u| u.get("stream_elapsed_ms"))
                    .and_then(Value::as_u64);
                let ttft = raw_usage
                    .and_then(|u| u.get("ttft_ms").or_else(|| u.get("ttftMs")))
                    .and_then(Value::as_u64);
                if let Some(cur) = self.rounds.last_mut() {
                    if cur.llm_end_offset_ms.is_none() {
                        cur.llm_end_offset_ms = Some(offset_ms);
                    }
                    if cur.model.is_none() {
                        cur.model = event_model.map(str::to_owned);
                    }
                    if elapsed.is_some() {
                        cur.provider_elapsed_ms = elapsed;
                    }
                    if ttft.is_some() {
                        cur.provider_ttft_ms = ttft;
                    }
                }
            }
            Some("round_end") => {
                if let Some(cur) = self.rounds.last_mut() {
                    if cur.llm_end_offset_ms.is_none() {
                        cur.llm_end_offset_ms = Some(offset_ms);
                    }
                    cur.end_offset_ms = Some(offset_ms);
                }
            }
            Some("retry_reset" | "supply_wait") => {
                if self.retry_wait_started_ms.is_none() {
                    self.retry_wait_started_ms = Some(offset_ms);
                }
                let active_rn = self.rounds.last().map(|r| r.round_num);
                self.push_status("retrying", "wait", offset_ms, event_model, active_rn);
            }
            Some("compaction" | "compaction_start") => {
                if self.compaction_started_ms.is_none() {
                    self.compaction_started_ms = Some(offset_ms);
                }
                let active_rn = self.rounds.last().map(|r| r.round_num);
                self.push_status("compaction", "wait", offset_ms, event_model, active_rn);
            }
            Some("compaction_done") => {
                if let Some(start) = self.compaction_started_ms.take() {
                    self.compaction_ms = self
                        .compaction_ms
                        .saturating_add(offset_ms.saturating_sub(start));
                }
            }
            Some("approval_required" | "human_guidance_request" | "stdin_request") => {
                if self.approval_wait_started_ms.is_none() {
                    self.approval_wait_started_ms = Some(offset_ms);
                }
                let active_rn = self.rounds.last().map(|r| r.round_num);
                self.push_status("approval_wait", "wait", offset_ms, event_model, active_rn);
            }
            Some("stdin_resolved" | "tool_result" | "tool_complete") => {
                if let Some(start) = self.approval_wait_started_ms.take() {
                    self.approval_wait_ms = self
                        .approval_wait_ms
                        .saturating_add(offset_ms.saturating_sub(start));
                }
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_trace(
        &mut self,
        task_id: &str,
        trace_status: &str,
        attempt_started_at_ms: u64,
        attempt_elapsed_ms: u64,
        admission_wait_ms: u64,
        usage: &TurnUsageTotals,
        tool_rounds: &[SharedValue],
        effective_model: Option<&str>,
        recovered: &RecoveredTimingHistory,
    ) -> Value {
        self.close_open_wait(attempt_elapsed_ms);
        let t_end = attempt_started_at_ms.saturating_add(attempt_elapsed_ms);
        let turn_started_at_ms = recovered
            .turn_started_at_ms
            .filter(|&ms| ms > 0)
            .map(|ms| ms.min(attempt_started_at_ms))
            .unwrap_or(attempt_started_at_ms);
        let crossed_attempt_boundary = recovered
            .turn_started_at_ms
            .is_some_and(|ms| ms > 0 && ms < attempt_started_at_ms);
        let total_ms = t_end.saturating_sub(turn_started_at_ms);
        if let Some(last_status) = self.status_history.last_mut() {
            if last_status.end_offset_ms.is_none() {
                last_status.end_offset_ms = Some(attempt_elapsed_ms);
                last_status.last_offset_ms = attempt_elapsed_ms;
            }
        }

        let attempt_startup_ms = self
            .first_round_start_offset_ms
            .or(self.first_activity_offset_ms)
            .unwrap_or(0)
            .min(attempt_elapsed_ms);

        let monotonic_llm_ms: u64 = self
            .rounds
            .iter()
            .map(|r| {
                let end = r
                    .llm_end_offset_ms
                    .or(r.end_offset_ms)
                    .unwrap_or(attempt_elapsed_ms);
                end.saturating_sub(r.start_offset_ms)
            })
            .sum();
        let llm_ms = if usage.llm_elapsed_ms > 0 {
            usage.llm_elapsed_ms.min(total_ms)
        } else {
            monotonic_llm_ms.min(total_ms)
        };

        let ttft_ms = recovered
            .prior_ttft_ms
            .or(usage.first_ttft_ms)
            .or_else(|| {
                self.rounds.first().and_then(|r| {
                    r.provider_ttft_ms.or_else(|| {
                        r.first_token_offset_ms
                            .map(|ft| ft.saturating_sub(r.start_offset_ms))
                    })
                })
            })
            .or_else(|| {
                self.first_delta_offset_ms
                    .map(|ft| ft.saturating_sub(attempt_startup_ms))
            })
            .unwrap_or(0)
            .min(total_ms);

        let tool_ms: u64 = tool_rounds
            .iter()
            .filter_map(|row| {
                let s = row.get("tStart").and_then(Value::as_f64)?;
                let e = row.get("tEnd").and_then(Value::as_f64)?;
                (e >= s).then_some((e - s).round() as u64)
            })
            .sum::<u64>()
            .min(total_ms.saturating_sub(llm_ms));

        let last_round_end = self
            .rounds
            .last()
            .and_then(|r| r.end_offset_ms.or(r.llm_end_offset_ms));
        let attempt_finalize_ms = last_round_end
            .map(|end| attempt_elapsed_ms.saturating_sub(end))
            .unwrap_or(0)
            .min(attempt_elapsed_ms.saturating_sub(attempt_startup_ms));

        let rem_after_llm_tool = total_ms.saturating_sub(llm_ms.saturating_add(tool_ms));
        let wait_ms = recovered
            .prior_retry_wait_ms
            .saturating_add(self.retry_wait_ms)
            .min(rem_after_llm_tool);
        let rem_after_wait = rem_after_llm_tool.saturating_sub(wait_ms);
        let compaction_ms = recovered
            .prior_compaction_ms
            .saturating_add(self.compaction_ms)
            .min(rem_after_wait);
        let rem_after_compaction = rem_after_wait.saturating_sub(compaction_ms);
        let approval_wait_ms = recovered
            .prior_approval_wait_ms
            .saturating_add(self.approval_wait_ms)
            .min(rem_after_compaction);
        let rem_after_approval = rem_after_compaction.saturating_sub(approval_wait_ms);
        let startup_ms = recovered
            .prior_startup_ms
            .saturating_add(attempt_startup_ms)
            .min(total_ms);
        let finalize_ms = attempt_finalize_ms.min(total_ms.saturating_sub(startup_ms));
        let orchestration_ms = recovered
            .prior_orchestration_ms
            .saturating_add(attempt_startup_ms)
            .saturating_add(attempt_finalize_ms)
            .min(rem_after_approval);
        let effective_admission_wait_ms = if recovered.prior_admission_wait_ms > 0 {
            recovered.prior_admission_wait_ms
        } else {
            admission_wait_ms
        };
        let accounted = llm_ms
            .saturating_add(tool_ms)
            .saturating_add(wait_ms)
            .saturating_add(compaction_ms)
            .saturating_add(approval_wait_ms)
            .saturating_add(orchestration_ms);
        let unattributed_ms = total_ms.saturating_sub(accounted);

        let mut spans: Vec<Value> = Vec::new();
        spans.push(json!({
            "spanId": "turn",
            "parent": Value::Null,
            "depth": 0,
            "kind": "turn",
            "name": "turn",
            "tStart": turn_started_at_ms,
            "tEnd": t_end,
            "status": trace_status,
            "attrs": effective_model
                .map(|m| json!({"model": m}))
                .unwrap_or_else(|| json!({})),
        }));
        for prior_span in &recovered.prior_spans {
            spans.push(prior_span.clone());
        }
        if self.first_round_start_offset_ms.is_some() || attempt_startup_ms > 0 {
            let mut startup_attrs = self.startup_phase_attrs.clone().unwrap_or_default();
            if let Some(pre_session) = startup_attrs.get("preSessionMs").and_then(Value::as_u64) {
                startup_attrs.insert(
                    "ledgerMs".into(),
                    json!(attempt_startup_ms.saturating_sub(pre_session)),
                );
            }
            spans.push(json!({
                "spanId": "startup",
                "parent": "turn",
                "depth": 1,
                "kind": "startup",
                "name": "startup",
                "tStart": attempt_started_at_ms,
                "tEnd": attempt_started_at_ms.saturating_add(attempt_startup_ms),
                "status": "done",
                "attrs": Value::Object(startup_attrs),
            }));
        }
        for (idx, round) in self.rounds.iter().enumerate() {
            let round_span_id = format!("round-{}", round.round_num);
            let r_start =
                attempt_started_at_ms.saturating_add(round.start_offset_ms.min(attempt_elapsed_ms));
            let r_end_off = round
                .end_offset_ms
                .or_else(|| self.rounds.get(idx + 1).map(|next| next.start_offset_ms))
                .unwrap_or(attempt_elapsed_ms)
                .min(attempt_elapsed_ms);
            let r_end = attempt_started_at_ms.saturating_add(r_end_off).max(r_start);
            let r_model = round.model.as_deref().or(effective_model);
            let attrs = r_model
                .map(|m| json!({"model": m}))
                .unwrap_or_else(|| json!({}));
            spans.push(json!({
                "spanId": round_span_id,
                "parent": "turn",
                "depth": 1,
                "kind": "round",
                "name": format!("R{}", round.round_num),
                "tStart": r_start,
                "tEnd": r_end,
                "status": if idx + 1 == self.rounds.len() { trace_status } else { "done" },
                "attrs": attrs,
            }));
            if let Some(ft_off) = round.first_token_offset_ms {
                let ft_t = attempt_started_at_ms
                    .saturating_add(ft_off.min(attempt_elapsed_ms))
                    .clamp(r_start, r_end);
                spans.push(json!({
                    "spanId": format!("round-{}-ttft", round.round_num),
                    "parent": round_span_id,
                    "depth": 2,
                    "kind": "llm_ttft",
                    "name": format!("TTFT R{}", round.round_num),
                    "tStart": r_start,
                    "tEnd": ft_t,
                    "status": "done",
                    "attrs": attrs,
                }));
            }
            let llm_end_off = round
                .llm_end_offset_ms
                .or(round.end_offset_ms)
                .unwrap_or(r_end_off)
                .min(attempt_elapsed_ms);
            let llm_end = attempt_started_at_ms
                .saturating_add(llm_end_off)
                .clamp(r_start, r_end);
            spans.push(json!({
                "spanId": format!("round-{}-llm", round.round_num),
                "parent": round_span_id,
                "depth": 2,
                "kind": "llm",
                "name": format!("LLM R{}", round.round_num),
                "tStart": r_start,
                "tEnd": llm_end,
                "status": if idx + 1 == self.rounds.len() { trace_status } else { "done" },
                "attrs": attrs,
            }));
        }
        for (idx, row) in tool_rounds.iter().enumerate() {
            let (Some(raw_s), Some(raw_e)) = (
                row.get("tStart").and_then(Value::as_f64),
                row.get("tEnd").and_then(Value::as_f64),
            ) else {
                continue;
            };
            if !raw_s.is_finite() || !raw_e.is_finite() || raw_e < raw_s {
                continue;
            }
            let raw_s_u64 = raw_s.round() as u64;
            let s = raw_s_u64.clamp(turn_started_at_ms, t_end);
            let e = (raw_e.round() as u64).clamp(s, t_end);
            let name = row
                .get("toolName")
                .and_then(Value::as_str)
                .filter(|n| !n.is_empty())
                .unwrap_or("tool");
            // Only tool rounds executed during the current Attempt belong to
            // this Attempt's `self.rounds` spans; inherited rounds from earlier
            // Attempts stay directly under `turn` instead of colliding with
            // this Attempt's round indices.
            let is_current_attempt_tool =
                !crossed_attempt_boundary || raw_s_u64 >= attempt_started_at_ms;
            let round_off = u64::from(self.round_offset);
            let parent = if is_current_attempt_tool {
                row.get("llmRound")
                    .and_then(Value::as_u64)
                    .and_then(|lr| {
                        let one_based =
                            format!("round-{}", lr.saturating_add(1).saturating_add(round_off));
                        if self
                            .rounds
                            .iter()
                            .any(|r| format!("round-{}", r.round_num) == one_based)
                        {
                            return Some(one_based);
                        }
                        let zero_based = format!("round-{}", lr.saturating_add(round_off));
                        self.rounds
                            .iter()
                            .any(|r| format!("round-{}", r.round_num) == zero_based)
                            .then_some(zero_based)
                    })
                    .or_else(|| {
                        row.get("roundNum")
                            .and_then(Value::as_u64)
                            .map(|rn| format!("round-{}", rn.saturating_add(round_off)))
                            .filter(|pid| {
                                self.rounds
                                    .iter()
                                    .any(|r| format!("round-{}", r.round_num) == *pid)
                            })
                    })
                    .unwrap_or_else(|| "turn".to_owned())
            } else {
                "turn".to_owned()
            };
            let tool_status = match row.get("status").and_then(Value::as_str) {
                Some("error" | "failed" | "rejected") => "error",
                Some("aborted" | "cancelled") => "aborted",
                _ => "done",
            };
            let mut attrs = Map::new();
            if let Some(q) = row
                .get("query")
                .and_then(Value::as_str)
                .filter(|q| !q.is_empty())
            {
                attrs.insert("query".into(), json!(q));
            }
            spans.push(json!({
                "spanId": format!("tool-{idx}"),
                "parent": parent,
                "depth": if parent == "turn" { 1 } else { 2 },
                "kind": "tool",
                "name": name,
                "tStart": s,
                "tEnd": e,
                "status": tool_status,
                "attrs": Value::Object(attrs),
            }));
        }
        if last_round_end.is_some() || attempt_finalize_ms > 0 {
            let fin_start = t_end.saturating_sub(attempt_finalize_ms);
            spans.push(json!({
                "spanId": "finalize",
                "parent": "turn",
                "depth": 1,
                "kind": "finalize",
                "name": "finalize",
                "tStart": fin_start,
                "tEnd": t_end,
                "status": trace_status,
                "attrs": {},
            }));
        }

        let status_history: Vec<Value> = self
            .status_history
            .iter()
            .map(|entry| {
                let s = attempt_started_at_ms
                    .saturating_add(entry.start_offset_ms.min(attempt_elapsed_ms));
                let last_obs = attempt_started_at_ms
                    .saturating_add(entry.last_offset_ms.min(attempt_elapsed_ms))
                    .max(s);
                let mut obj = Map::new();
                obj.insert("id".into(), json!(entry.id));
                obj.insert("phase".into(), json!(entry.phase));
                obj.insert("attention".into(), json!(entry.attention));
                obj.insert("tStart".into(), json!(s));
                if let Some(end_off) = entry.end_offset_ms {
                    obj.insert(
                        "tEnd".into(),
                        json!(attempt_started_at_ms
                            .saturating_add(end_off.min(attempt_elapsed_ms))
                            .max(s)),
                    );
                }
                obj.insert("lastObservedAt".into(), json!(last_obs));
                obj.insert("count".into(), json!(entry.count));
                if let Some(ref m) = entry.model {
                    obj.insert("model".into(), json!(m));
                }
                if let Some(rn) = entry.round_num {
                    obj.insert("roundNum".into(), json!(rn));
                }
                Value::Object(obj)
            })
            .collect();

        let mut gaps = recovered.prior_gaps.clone();
        if let Some(prior_end) = recovered.prior_t_end_ms {
            if prior_end > 0 && attempt_started_at_ms > prior_end {
                gaps.push(json!({
                    "tStart": prior_end,
                    "tEnd": attempt_started_at_ms,
                }));
            }
        }

        let mut summary = json!({
            "totalMs": total_ms,
            "llmMs": llm_ms,
            "toolMs": tool_ms,
            "waitMs": wait_ms,
            "retryWaitMs": wait_ms,
            "compactionMs": compaction_ms,
            "approvalWaitMs": approval_wait_ms,
            "orchestrationMs": orchestration_ms,
            "startupMs": startup_ms,
            "roundPrepMs": 0,
            "roundSettleMs": 0,
            "finalizeMs": finalize_ms,
            "unattributedMs": unattributed_ms,
            "ttftMs": ttft_ms,
            "overBudget": [],
        });
        if effective_admission_wait_ms > 0 {
            summary["admissionWaitMs"] = json!(effective_admission_wait_ms);
        }

        let (clock_source, coverage) = if crossed_attempt_boundary {
            ("mixed", "partial")
        } else {
            ("server-monotonic", "full")
        };
        let mut trace = json!({
            "version": 1,
            "taskId": task_id,
            "source": "live-projection",
            "clockSource": clock_source,
            "status": trace_status,
            "running": false,
            "coverage": coverage,
            "tStart": turn_started_at_ms,
            "tEnd": t_end,
            "totalMs": total_ms,
            "summary": summary,
            "spans": spans,
            "statusHistory": status_history,
        });
        if crossed_attempt_boundary {
            trace["coverageReason"] = json!("clock-domain-change");
        }
        if !gaps.is_empty() {
            trace["gaps"] = Value::Array(gaps);
        }
        trace
    }
}

impl ProjectionAccumulator {
    fn rebuild_indices(&mut self) {
        let mut by_call_id = HashMap::new();
        let mut by_operation_id = HashMap::new();
        let mut by_program_call_id = HashMap::new();
        for (idx, row) in self.tool_rounds.iter().enumerate() {
            Self::index_row_into(
                idx,
                row,
                &mut by_call_id,
                &mut by_operation_id,
                &mut by_program_call_id,
            );
        }
        self.by_call_id = Arc::new(by_call_id);
        self.by_operation_id = Arc::new(by_operation_id);
        self.by_program_call_id = Arc::new(by_program_call_id);
    }

    fn rebuild_seen_block_ids(&mut self) {
        let mut seen = HashSet::with_capacity(self.tool_segments.len());
        for seg in &self.tool_segments {
            if let Some(id) = seg.get("blockId").and_then(Value::as_str) {
                seen.insert(id.to_owned());
            }
        }
        self.seen_block_ids = Arc::new(seen);
    }

    fn index_row_at(&mut self, idx: usize) {
        let Some(row) = self.tool_rounds.get(idx) else {
            return;
        };
        if row.get("_programSynthetic") == Some(&Value::Bool(true)) {
            if let Some(pid) = row
                .get("_programCallId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let already = self
                    .by_program_call_id
                    .get(pid)
                    .is_some_and(|slots| slots.contains(&idx));
                if !already {
                    Arc::make_mut(&mut self.by_program_call_id)
                        .entry(pid.to_owned())
                        .or_default()
                        .push(idx);
                }
            }
            return;
        }
        if let Some(cid) = row
            .get("toolCallId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let already = self
                .by_call_id
                .get(cid)
                .is_some_and(|slots| slots.contains(&idx));
            if !already {
                Arc::make_mut(&mut self.by_call_id)
                    .entry(cid.to_owned())
                    .or_default()
                    .push(idx);
            }
        }
        if let Some(op) = row
            .get("executionEffect")
            .and_then(|e| e.get("operationId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if self.by_operation_id.get(op) != Some(&idx) {
                Arc::make_mut(&mut self.by_operation_id).insert(op.to_owned(), idx);
            }
        }
    }

    fn index_row_into(
        idx: usize,
        row: &Value,
        by_call_id: &mut HashMap<String, Vec<usize>>,
        by_operation_id: &mut HashMap<String, usize>,
        by_program_call_id: &mut HashMap<String, Vec<usize>>,
    ) {
        if row.get("_programSynthetic") == Some(&Value::Bool(true)) {
            if let Some(pid) = row
                .get("_programCallId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let slots = by_program_call_id.entry(pid.to_owned()).or_default();
                if !slots.contains(&idx) {
                    slots.push(idx);
                }
            }
            return;
        }
        if let Some(cid) = row
            .get("toolCallId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let slots = by_call_id.entry(cid.to_owned()).or_default();
            if !slots.contains(&idx) {
                slots.push(idx);
            }
        }
        if let Some(op) = row
            .get("executionEffect")
            .and_then(|e| e.get("operationId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            by_operation_id.insert(op.to_owned(), idx);
        }
    }

    fn find_tool_round_idx(
        &self,
        tool_call_id: Option<&str>,
        round_num: Option<i64>,
        operation_id: Option<&str>,
    ) -> Option<usize> {
        if let Some(op) = operation_id.filter(|s| !s.is_empty()) {
            if let Some(&idx) = self.by_operation_id.get(op) {
                if let Some(row) = self.tool_rounds.get(idx) {
                    if row.get("_programSynthetic") != Some(&Value::Bool(true))
                        && row
                            .get("executionEffect")
                            .and_then(|e| e.get("operationId"))
                            .and_then(Value::as_str)
                            == Some(op)
                    {
                        return Some(idx);
                    }
                }
            }
        }
        if let Some(cid) = tool_call_id.filter(|s| !s.is_empty()) {
            if let Some(indices) = self.by_call_id.get(cid) {
                if let Some(&idx) = indices.iter().rev().find(|&&idx| {
                    self.tool_rounds.get(idx).is_some_and(|row| {
                        row.get("_programSynthetic") != Some(&Value::Bool(true))
                            && (round_num.is_none()
                                || row.get("roundNum").and_then(Value::as_i64).is_none()
                                || row.get("roundNum").and_then(Value::as_i64) == round_num)
                    })
                }) {
                    return Some(idx);
                }
                if let Some(&idx) = indices.iter().rev().find(|&&idx| {
                    self.tool_rounds
                        .get(idx)
                        .is_some_and(|row| row.get("_programSynthetic") != Some(&Value::Bool(true)))
                }) {
                    return Some(idx);
                }
            }
        } else if let Some(rn) = round_num {
            if let Some((idx, _)) = self.tool_rounds.iter().enumerate().rev().find(|(_, row)| {
                row.get("_programSynthetic") != Some(&Value::Bool(true))
                    && row.get("roundNum").and_then(Value::as_i64) == Some(rn)
                    && non_empty_str(row, "toolCallId").is_none()
            }) {
                return Some(idx);
            }
        }
        None
    }

    fn find_or_insert_tool_round_idx(
        &mut self,
        tool_call_id: Option<&str>,
        round_num: Option<i64>,
        operation_id: Option<&str>,
    ) -> (usize, bool) {
        if let Some(existing) = self.find_tool_round_idx(tool_call_id, round_num, operation_id) {
            (existing, false)
        } else {
            self.tool_rounds
                .push(SharedValue::new(Value::Object(Map::new())));
            (self.tool_rounds.len() - 1, true)
        }
    }

    fn find_or_insert_program_round_idx(
        &mut self,
        program_call_id: &str,
        round_num: Option<i64>,
    ) -> (usize, bool) {
        let existing = self
            .by_program_call_id
            .get(program_call_id)
            .and_then(|indices| {
                indices
                    .iter()
                    .rev()
                    .copied()
                    .find(|&idx| {
                        self.tool_rounds.get(idx).is_some_and(|row| {
                            row.get("_programSynthetic") == Some(&Value::Bool(true))
                                && (round_num.is_none()
                                    || row.get("roundNum").and_then(Value::as_i64).is_none()
                                    || row.get("roundNum").and_then(Value::as_i64) == round_num)
                        })
                    })
                    .or_else(|| {
                        indices.iter().rev().copied().find(|&idx| {
                            self.tool_rounds.get(idx).is_some_and(|row| {
                                row.get("_programSynthetic") == Some(&Value::Bool(true))
                            })
                        })
                    })
            });
        if let Some(idx) = existing {
            (idx, false)
        } else {
            let mut obj = Map::new();
            obj.insert("_programSynthetic".into(), Value::Bool(true));
            obj.insert("_programCallId".into(), json!(program_call_id));
            self.tool_rounds.push(SharedValue::new(Value::Object(obj)));
            let idx = self.tool_rounds.len() - 1;
            self.index_row_at(idx);
            (idx, true)
        }
    }

    fn file_changes_json(&self) -> Option<Value> {
        let task = self.file_task.as_ref()?;
        // The Conversation Sync contract bounds projected file rows to 512.
        const MAX_PROJECTED_FILE_CHANGES: usize = 512;
        let count = self.file_changes.len();
        Some(json!({
            "blockId": "file-changes",
            "taskId": task,
            "count": count,
            "state": "applied",
            "undoAvailable": false,
            "truncated": count > MAX_PROJECTED_FILE_CHANGES,
            "files": self.file_changes.values().take(MAX_PROJECTED_FILE_CHANGES).collect::<Vec<_>>(),
        }))
    }

    fn active_display_model(&self) -> Option<&str> {
        self.fallback_model
            .as_deref()
            .or(self.usage.last_model.as_deref())
            .or(self.model.as_deref())
    }

    fn activity_timeline_json(&self) -> Option<Value> {
        if self.activity_entries.is_empty() && self.activity_dropped == 0 {
            return None;
        }
        let mut obj = Map::new();
        obj.insert("blockId".into(), json!("activity-timeline"));
        obj.insert("version".into(), json!(1));
        obj.insert("entries".into(), json!(*self.activity_entries));
        if self.activity_dropped > 0 {
            obj.insert("droppedCount".into(), json!(self.activity_dropped));
        }
        Some(Value::Object(obj))
    }
}

/// Typed failure for a persisted projection document whose entry shape is not
/// the contract object (never panic on corrupt stored rows).
fn persisted_projection_shape_error(label: &str, detail: &str) -> StoreError {
    StoreError {
        code: "invalid_projection_shape".to_owned(),
        message: format!("persisted projection {label}: {detail}"),
        transient: false,
        not_dispatched: false,
    }
}

/// Borrow a tool-round row as a JSON object or return a typed error when the
/// persisted document carries a malformed (non-object) entry.
fn round_row_mut<'a>(
    rounds: &'a mut [SharedValue],
    idx: usize,
    label: &str,
) -> Result<&'a mut Map<String, Value>, StoreError> {
    rounds
        .get_mut(idx)
        .and_then(SharedValue::as_object_mut)
        .ok_or_else(|| {
            persisted_projection_shape_error(label, &format!("entry {idx} is not a JSON object"))
        })
}

impl LiveProjection {
    pub fn new(
        base_revision: u64,
        next_sequence: u64,
        initial_content: String,
        initial_thinking: String,
        initial_tool_rounds: Vec<Value>,
    ) -> Self {
        let file_undo_exclusive = initial_tool_rounds.is_empty();
        let mut acc = ProjectionAccumulator {
            content: initial_content,
            thinking: initial_thinking,
            tool_rounds: initial_tool_rounds
                .into_iter()
                .map(SharedValue::new)
                .collect(),
            by_call_id: Arc::new(HashMap::new()),
            by_operation_id: Arc::new(HashMap::new()),
            by_program_call_id: Arc::new(HashMap::new()),
            tool_segments: Vec::new(),
            seen_block_ids: Arc::new(HashSet::new()),
            round_seg_spans: Arc::new(Vec::new()),
            committed_segments: Vec::new(),
            delta_touched_text: false,
            file_changes: Arc::new(BTreeMap::new()),
            file_task: None,
            file_undo_operation: None,
            file_undo_exclusive,
            rolled_back: Arc::new(Vec::new()),
            bg_command_injects: Arc::new(Vec::new()),
            evidence_ledger: None,
            usage: TurnUsageTotals::default(),
            prior_round_offset: 0,
            model: None,
            provider_id: None,
            thinking_depth: None,
            fallback_from: None,
            fallback_model: None,
            fallback_kind: None,
            fallback_reason: None,
            activity_entries: Arc::new(Vec::new()),
            activity_seq: 0,
            activity_dropped: 0,
            started_at_ms: now_unix_ms(),
            started_instant: std::time::Instant::now(),
            admission_wait_ms: 0,
            recovered_timing: RecoveredTimingHistory::default(),
            timing: TurnTimingRecorder::new(),
            projection_initialized: false,
        };
        acc.rebuild_indices();
        Self {
            planner: false,
            bounded_execution: false,
            next_sequence: AtomicU64::new(next_sequence.max(1)),
            next_revision: AtomicU64::new(base_revision),
            checkpoint_committed: AtomicBool::new(false),
            state: Mutex::new(acc),
        }
    }
}

impl LiveProjection {
    #[cfg(test)]
    pub(super) fn mark_checkpoint_committed(&self) {
        self.checkpoint_committed.store(true, Ordering::Release);
    }

    pub fn current_content(&self) -> String {
        self.state
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .content
            .clone()
    }

    pub(super) fn with_planner(mut self, planner: bool) -> Self {
        self.planner = planner;
        self
    }

    pub(super) fn with_bounded_execution(mut self, bounded: bool) -> Self {
        self.bounded_execution = bounded;
        self
    }

    pub fn with_recovery_history(self, usage: TurnUsageTotals, rolled_back: Vec<Value>) -> Self {
        {
            let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
            let prior_round_offset = usage.max_recorded_round();
            state.usage = usage;
            state.prior_round_offset = prior_round_offset;
            state.timing.round_offset = prior_round_offset;
            state.rolled_back = Arc::new(rolled_back.into_iter().map(SharedValue::new).collect());
        }
        self
    }

    /// Preserve Turn-level timing origin, prior compaction spans, summary
    /// buckets, and inter-attempt gaps across checkpoint resumes so a successor
    /// Attempt never collapses a multi-attempt Turn's elapsed duration down to
    /// only its final Attempt.
    pub fn with_recovered_timing_history(self, recovered_timing: RecoveredTimingHistory) -> Self {
        {
            let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
            state.recovered_timing = recovered_timing;
        }
        self
    }

    /// Restore persisted model-fallback attribution and `activityTimeline`
    /// entries from an adopted source Turn projection so restart/checkpoint
    /// resumes keep the original switch explanation intact.
    pub(super) fn with_recovered_fallback_and_activity(
        self,
        fallback_from: Option<String>,
        fallback_model: Option<String>,
        fallback_kind: Option<String>,
        fallback_reason: Option<String>,
        activity_timeline: Option<Value>,
    ) -> Self {
        {
            let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
            state.fallback_from = fallback_from.and_then(|s| {
                let t = s.trim();
                (!t.is_empty()).then(|| t.to_owned())
            });
            state.fallback_model = fallback_model.and_then(|s| {
                let t = s.trim();
                (!t.is_empty()).then(|| t.to_owned())
            });
            state.fallback_kind = fallback_kind.and_then(|s| {
                let t = s.trim();
                (!t.is_empty()).then(|| t.to_owned())
            });
            state.fallback_reason = fallback_reason.and_then(|s| {
                let t = s.trim();
                (!t.is_empty()).then(|| t.to_owned())
            });
            if let Some(timeline) = activity_timeline.as_ref().and_then(Value::as_object) {
                let mut entries: Vec<SharedValue> = timeline
                    .get("entries")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter(|v| v.is_object())
                            .cloned()
                            .map(SharedValue::new)
                            .collect()
                    })
                    .unwrap_or_default();
                let mut dropped = timeline
                    .get("droppedCount")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if entries.len() > MAX_TURN_ACTIVITY_ENTRIES {
                    let excess = entries.len() - MAX_TURN_ACTIVITY_ENTRIES;
                    entries.drain(0..excess);
                    dropped = dropped.saturating_add(excess as u64);
                }
                let max_seq = entries
                    .iter()
                    .filter_map(|e| e.get("seq").and_then(Value::as_u64))
                    .max()
                    .unwrap_or(entries.len() as u64);
                state.activity_entries = Arc::new(entries);
                state.activity_seq = max_seq;
                state.activity_dropped = dropped;
            }
        }
        self
    }

    /// Preserve already-committed `_bgCommandInjects` evidence blocks from
    /// earlier attempts of the same Turn when resuming from a checkpoint.
    pub(super) fn with_initial_background_command_injects(self, injects: Vec<Value>) -> Self {
        if !injects.is_empty() {
            let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
            state.bg_command_injects =
                Arc::new(injects.into_iter().map(SharedValue::new).collect());
        }
        self
    }

    pub(super) fn with_initial_evidence_ledger(self, ledger: Option<Value>) -> Self {
        if let Some(value) = ledger.filter(Value::is_object) {
            let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
            state.evidence_ledger = Some(Arc::new(value));
        }
        self
    }

    pub fn with_timing_origin(
        self,
        attempt_created_at_ms: u64,
        attempt_started_at_ms: u64,
        attempt_started_instant: std::time::Instant,
    ) -> Self {
        {
            let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
            if attempt_started_at_ms > 0 {
                state.started_at_ms = attempt_started_at_ms;
                state.admission_wait_ms = if attempt_created_at_ms > 0 {
                    attempt_started_at_ms.saturating_sub(attempt_created_at_ms)
                } else {
                    0
                };
            }
            state.started_instant = attempt_started_instant;
        }
        self
    }

    /// Attach fine-grained startup phase timing attributes (in ms) onto the
    /// `startup` span of `timingTrace` so startup regressions stay observable.
    pub fn with_startup_phase_attrs(self, attrs: Map<String, Value>) -> Self {
        {
            let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
            state.timing.startup_phase_attrs = Some(attrs);
        }
        self
    }

    pub fn with_turn_metadata(
        self,
        model: Option<String>,
        provider_id: Option<String>,
        thinking_depth: Option<String>,
    ) -> Self {
        {
            let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
            state.model = model.and_then(|s| {
                let t = s.trim();
                (!t.is_empty()).then(|| t.to_owned())
            });
            state.provider_id = provider_id.and_then(|s| {
                let t = s.trim();
                (!t.is_empty()).then(|| t.to_owned())
            });
            state.thinking_depth = thinking_depth.and_then(|s| {
                let t = s.trim();
                (!t.is_empty()).then(|| t.to_owned())
            });
        }
        self
    }

    pub(super) fn current_next_sequence(&self) -> u64 {
        self.next_sequence.load(Ordering::SeqCst)
    }

    /// Rebind turn metadata when an in-flight external-runtime phase hands off
    /// the SAME attempt to the native Rust Turn loop, preserving the already
    /// committed `next_sequence`, `next_revision`, segments, tool rounds, and
    /// timing trace so storage commits remain strictly contiguous.
    pub(super) fn reconfigure_for_native_failover(
        &self,
        model: Option<String>,
        provider_id: Option<String>,
        thinking_depth: Option<String>,
        evidence_ledger: Option<Value>,
    ) {
        let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        state.model = model.and_then(|s| {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_owned())
        });
        state.provider_id = provider_id.and_then(|s| {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_owned())
        });
        state.thinking_depth = thinking_depth.and_then(|s| {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_owned())
        });
        if state.evidence_ledger.is_none() {
            if let Some(value) = evidence_ledger.filter(Value::is_object) {
                state.evidence_ledger = Some(Arc::new(value));
            }
        }
    }
}

enum PendingProjectionDelta {
    /// Zero-clone candidate state for small `delta` appends and projection-no-op
    /// lifecycle events applied over an already-initialized projection.
    TextAndCounters {
        appended_content: String,
        appended_thinking: String,
        next_sequence: u64,
        next_revision: u64,
        timing: Box<TurnTimingRecorder>,
    },
    /// Full candidate accumulator snapshot for structural mutations, resets,
    /// `round_usage`, initial projection construction, or terminal settlement.
    Full {
        accumulator: Box<ProjectionAccumulator>,
        next_sequence: u64,
        next_revision: u64,
    },
}

fn is_projection_noop_event(event_type_str: Option<&str>) -> bool {
    !matches!(
        event_type_str,
        Some(
            "delta"
                | "delta_reset"
                | "retry_reset"
                | "model_fallback"
                | "tool_start"
                | "tool_progress"
                | "tool_result"
                | "tool_complete"
                | "tool_compacted"
                | "stdin_request"
                | "stdin_resolved"
                | "human_guidance_request"
                | "tool_effect"
                | "program_start"
                | "program_progress"
                | "program_output"
                | "round_usage"
                | "background_command_inject"
        )
    )
}

fn is_fast_text_or_noop_event(event: &Value) -> bool {
    let event_type_str = event.get("type").and_then(Value::as_str);
    if event_type_str == Some("delta") {
        let content_chunk = event.get("content").and_then(Value::as_str).unwrap_or("");
        let thinking_chunk = event.get("thinking").and_then(Value::as_str).unwrap_or("");
        content_chunk.len().saturating_add(thinking_chunk.len())
            <= tofu_contracts::storage_protocol::MAX_TURN_PROJECTION_TEXT_APPEND_BYTES
    } else {
        is_projection_noop_event(event_type_str)
    }
}

fn effective_turn_round_and_tag(
    round_num: u32,
    tag: &str,
    prior_round_offset: u32,
) -> (u32, String) {
    if prior_round_offset == 0 {
        return (round_num, tag.to_owned());
    }
    let effective = round_num.saturating_add(prior_round_offset);
    let local_label = format!("R{round_num}");
    let effective_tag = if tag == local_label {
        format!("R{effective}")
    } else if let Some(suffix) = tag.strip_prefix(&format!("{local_label}-")) {
        format!("R{effective}-{suffix}")
    } else {
        tag.to_owned()
    };
    (effective, effective_tag)
}

fn take_seq_rev(next_sequence: &mut u64, next_revision: &mut u64) -> (u64, u64) {
    let seq = *next_sequence;
    *next_sequence = seq.wrapping_add(1);
    let base_revision = *next_revision;
    *next_revision = base_revision.wrapping_add(1);
    (seq, base_revision)
}

impl LiveProjection {
    #[allow(clippy::too_many_arguments)]
    fn apply_event(
        planner: bool,
        bounded_execution: bool,
        checkpoint_committed: bool,
        guard: &mut ProjectionAccumulator,
        next_sequence: &mut u64,
        next_revision: &mut u64,
        identity: &StorageIdentity,
        event: &Value,
        terminal: Option<&Value>,
    ) -> Result<PreparedTurnEvent, StoreError> {
        let event_type_str = event.get("type").and_then(Value::as_str);
        let event_offset_ms = guard.started_instant.elapsed().as_millis() as u64;
        let timing_model = guard
            .usage
            .last_model
            .clone()
            .or_else(|| guard.model.clone());
        guard.timing.observe(
            event_offset_ms,
            event_type_str,
            event,
            timing_model.as_deref(),
        );
        if terminal.is_none() && guard.projection_initialized {
            // Fast path 1: streaming text/thinking `delta` appends via `text_tail`.
            if event_type_str == Some("delta") {
                let content_chunk = event.get("content").and_then(Value::as_str).unwrap_or("");
                let thinking_chunk = event.get("thinking").and_then(Value::as_str).unwrap_or("");
                let delta_bytes = content_chunk.len().saturating_add(thinking_chunk.len());
                if delta_bytes
                    <= tofu_contracts::storage_protocol::MAX_TURN_PROJECTION_TEXT_APPEND_BYTES
                {
                    if !content_chunk.is_empty() {
                        guard.content.push_str(content_chunk);
                        guard.delta_touched_text = true;
                    }
                    if !thinking_chunk.is_empty() {
                        guard.thinking.push_str(thinking_chunk);
                        guard.delta_touched_text = true;
                    }
                    let mut ops = Vec::with_capacity(2);
                    if !content_chunk.is_empty() {
                        ops.push(json!({
                            "op": "append_text",
                            "path": ["content"],
                            "value": content_chunk,
                        }));
                    }
                    if !thinking_chunk.is_empty() {
                        ops.push(json!({
                            "op": "append_text",
                            "path": ["thinking"],
                            "value": thinking_chunk,
                        }));
                    }
                    let (seq, base_revision) = take_seq_rev(next_sequence, next_revision);
                    return Ok(PreparedTurnEvent {
                        projection: Map::new(),
                        patch_operations: Some(ops),
                        segments_stable: false,
                        base_revision,
                        status: "running".to_owned(),
                        settlement: Map::new(),
                        error: Value::Null,
                        event_type: "projection_updated".to_owned(),
                        event_payload: Map::from_iter([
                            ("updateKind".to_owned(), event["type"].clone()),
                            ("phase".to_owned(), Value::Null),
                        ]),
                        sequence: seq,
                        now_ms: now_unix_ms(),
                    });
                }
            }
            // Fast path 2: projection-no-op lifecycle events (`round_start`,
            // `round_end`, `approval_required`, `compaction`, `compaction_done`,
            // etc.) emit an empty patch so TofuDB hits its witness / text_tail
            // fast path without decoding the checkpoint.
            if is_projection_noop_event(event_type_str) {
                let (seq, base_revision) = take_seq_rev(next_sequence, next_revision);
                let mut event_payload = Map::new();
                event_payload.insert("updateKind".into(), event["type"].clone());
                if let Some(phase_value) = derive_live_phase_for_event(
                    event_type_str,
                    Some(event),
                    false,
                    &guard.tool_rounds,
                    guard.active_display_model(),
                ) {
                    event_payload.insert("phase".into(), phase_value);
                }
                return Ok(PreparedTurnEvent {
                    projection: Map::new(),
                    patch_operations: Some(Vec::new()),
                    segments_stable: false,
                    base_revision,
                    status: "running".to_owned(),
                    settlement: Map::new(),
                    error: Value::Null,
                    event_type: "projection_updated".to_owned(),
                    event_payload,
                    sequence: seq,
                    now_ms: now_unix_ms(),
                });
            }
            // Fast path 3: `round_usage` updates top-level accounting fields
            // (`usage`, `lastRoundUsage`, `cost`, `apiRounds`, `model`,
            // `providerId`) via top-level `set` ops, keeping TofuDB's
            // zero-decode witness fast path active while driving live context
            // meter & serving-route updates between tool rounds.
            if event_type_str == Some("round_usage") {
                let round_num = event.get("roundNum").and_then(Value::as_u64).unwrap_or(1) as u32;
                let model = event
                    .get("model")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .or(guard.model.as_deref())
                    .unwrap_or("");
                let tag = event.get("tag").and_then(Value::as_str).unwrap_or("R1");
                if let Some(raw_usage) = event.get("usage") {
                    let (eff_round, eff_tag) =
                        effective_turn_round_and_tag(round_num, tag, guard.prior_round_offset);
                    let _ = guard
                        .usage
                        .record_round(eff_round, model, &eff_tag, raw_usage);
                }
                if guard.delta_touched_text {
                    sync_committed_terminal_segments(
                        &mut guard.committed_segments,
                        &guard.content,
                        &guard.thinking,
                    );
                    guard.delta_touched_text = false;
                }
                let (seq, base_revision) = take_seq_rev(next_sequence, next_revision);
                let event_payload =
                    Map::from_iter([("updateKind".to_owned(), event["type"].clone())]);
                let mut patch_ops = vec![json!({
                    "op": "set",
                    "path": ["usage"],
                    "value": guard.usage.to_projection_json(),
                })];
                if let Some(ref lru) = guard.usage.last_round_usage {
                    patch_ops.push(json!({
                        "op": "set",
                        "path": ["lastRoundUsage"],
                        "value": lru,
                    }));
                }
                if !guard.usage.api_rounds.is_empty() {
                    patch_ops.push(json!({
                        "op": "set",
                        "path": ["apiRounds"],
                        "value": guard.usage.api_rounds,
                    }));
                }
                let effective_model = guard
                    .usage
                    .last_model
                    .as_deref()
                    .or(guard.model.as_deref())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let effective_provider = guard
                    .usage
                    .last_provider_id
                    .as_deref()
                    .or(guard.provider_id.as_deref())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if let Some(cost_val) = guard
                    .usage
                    .settled_cost(effective_model.as_deref(), effective_provider.as_deref())
                {
                    patch_ops.push(json!({
                        "op": "set",
                        "path": ["cost"],
                        "value": cost_val,
                    }));
                }
                if let Some(ref m) = effective_model {
                    patch_ops.push(json!({
                        "op": "set",
                        "path": ["model"],
                        "value": m,
                    }));
                }
                if let Some(ref pid) = effective_provider {
                    patch_ops.push(json!({
                        "op": "set",
                        "path": ["providerId"],
                        "value": pid,
                    }));
                }
                return Ok(PreparedTurnEvent {
                    projection: Map::new(),
                    patch_operations: Some(patch_ops),
                    segments_stable: true,
                    base_revision,
                    status: "running".to_owned(),
                    settlement: Map::new(),
                    error: Value::Null,
                    event_type: "projection_updated".to_owned(),
                    event_payload,
                    sequence: seq,
                    now_ms: now_unix_ms(),
                });
            }
        }

        // Track exact incremental mutation when emitting a non-terminal patch
        // over an already-initialized projection.
        let incremental = terminal.is_none() && guard.projection_initialized;
        if incremental && guard.delta_touched_text {
            sync_committed_terminal_segments(
                &mut guard.committed_segments,
                &guard.content,
                &guard.thinking,
            );
            guard.delta_touched_text = false;
        }
        let mut ops: Vec<Value> = Vec::new();
        let mut touched_round: Option<RoundTouch> = None;
        let mut text_reset = false;
        let mut evidence_changed = false;
        let mut file_changes_changed = false;
        let mut fallback_changed = false;
        let mut activity_changed = false;

        match event_type_str {
            Some("delta") => {
                if let Some(chunk) = event.get("content").and_then(Value::as_str) {
                    guard.content.push_str(chunk);
                }
                if let Some(chunk) = event.get("thinking").and_then(Value::as_str) {
                    guard.thinking.push_str(chunk);
                }
                // Oversized delta (> MAX_TURN_PROJECTION_TEXT_APPEND_BYTES) falls
                // through to the full-projection path cleanly below.
            }
            Some("delta_reset") => {
                let discard = event
                    .get("discard")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if !discard
                    && (!guard.content.trim().is_empty() || !guard.thinking.trim().is_empty())
                {
                    let target_llm_round = event
                        .get("roundNum")
                        .and_then(Value::as_i64)
                        .map(|r| r.saturating_sub(1));
                    let target_round_num = event.get("roundNum").and_then(Value::as_i64);
                    let target_idx = guard
                        .tool_rounds
                        .iter()
                        .position(|row| {
                            row.get("_programSynthetic") != Some(&Value::Bool(true))
                                && target_llm_round.is_some()
                                && row.get("llmRound").and_then(Value::as_i64) == target_llm_round
                        })
                        .or_else(|| {
                            guard.tool_rounds.iter().position(|row| {
                                row.get("_programSynthetic") != Some(&Value::Bool(true))
                                    && target_round_num.is_some()
                                    && row.get("roundNum").and_then(Value::as_i64)
                                        == target_round_num
                            })
                        });
                    if let Some(idx) = target_idx {
                        let content_snapshot = guard.content.clone();
                        let thinking_snapshot = guard.thinking.clone();
                        let mut changed_keys = Vec::new();
                        if let Some(obj) = guard.tool_rounds[idx].as_object_mut() {
                            if !content_snapshot.trim().is_empty()
                                && obj
                                    .get("assistantContent")
                                    .and_then(Value::as_str)
                                    .is_none_or(|s| s.trim().is_empty())
                            {
                                obj.insert("assistantContent".into(), json!(content_snapshot));
                                changed_keys.push("assistantContent");
                            }
                            if !thinking_snapshot.trim().is_empty()
                                && obj
                                    .get("thinking")
                                    .and_then(Value::as_str)
                                    .is_none_or(|s| s.trim().is_empty())
                            {
                                obj.insert("thinking".into(), json!(thinking_snapshot));
                                changed_keys.push("thinking");
                            }
                        }
                        if !changed_keys.is_empty() {
                            if incremental {
                                push_round_field_ops(
                                    &mut ops,
                                    idx,
                                    &guard.tool_rounds[idx],
                                    &changed_keys,
                                );
                            }
                            touched_round = Some(RoundTouch::Updated(idx));
                        }
                    }
                }
                if incremental {
                    if !guard.content.is_empty() {
                        ops.push(json!({"op": "set", "path": ["content"], "value": ""}));
                    }
                    if !guard.thinking.is_empty() {
                        ops.push(json!({"op": "set", "path": ["thinking"], "value": ""}));
                    }
                }
                guard.content.clear();
                guard.thinking.clear();
                text_reset = true;
            }
            Some("retry_reset") => {
                if incremental {
                    if !guard.content.is_empty() {
                        ops.push(json!({"op": "set", "path": ["content"], "value": ""}));
                    }
                    if !guard.thinking.is_empty() {
                        ops.push(json!({"op": "set", "path": ["thinking"], "value": ""}));
                    }
                }
                guard.content.clear();
                guard.thinking.clear();
                text_reset = true;
            }
            Some("tool_start") => {
                let cid = non_empty_str(event, "toolCallId");
                let rn = event.get("roundNum").and_then(Value::as_i64);
                let (idx, inserted) = guard.find_or_insert_tool_round_idx(cid, rn, None);
                let mut changed = Vec::new();
                let mut cleared: Vec<&'static str> = Vec::new();
                {
                    let row = round_row_mut(&mut guard.tool_rounds, idx, "toolRounds")?;
                    let restarted = !inserted
                        && (row
                            .get("roundNum")
                            .and_then(Value::as_i64)
                            .zip(rn)
                            .is_some_and(|(previous, next)| previous != next)
                            || row
                                .get("status")
                                .and_then(Value::as_str)
                                .is_some_and(|status| {
                                    matches!(
                                        status,
                                        "done"
                                            | "error"
                                            | "failed"
                                            | "aborted"
                                            | "cancelled"
                                            | "rejected"
                                            | "interrupted"
                                    )
                                }));
                    if restarted {
                        for key in [
                            "toolContent",
                            "results",
                            "tEnd",
                            "isError",
                            "toolTokens",
                            "rawToolTokens",
                            "compactionLayer",
                            "compactedFromChars",
                            "compactedToChars",
                            "toolSearchTotal",
                            "toolSearchFailOpen",
                            "toolSearchNextCursor",
                            "rejection",
                            "_rejected",
                            "evidenceLedger",
                        ] {
                            if row.remove(key).is_some() {
                                cleared.push(key);
                            }
                        }
                    }
                    copy_non_null_fields_tracked(
                        row,
                        event,
                        TOOL_PRESENTATION_FIELDS,
                        &mut changed,
                    );
                    if let Some(pid) = non_empty_str(event, "programCallId") {
                        if !row.contains_key("_programCallId") {
                            row.insert("_programCallId".to_owned(), json!(pid));
                            changed.push("_programCallId");
                        }
                    }
                    if !identity.task_id.is_empty() && !row.contains_key("taskId") {
                        row.insert("taskId".to_owned(), json!(identity.task_id));
                        changed.push("taskId");
                    }
                    if !identity.attempt_id.is_empty() && !row.contains_key("attemptId") {
                        row.insert("attemptId".to_owned(), json!(identity.attempt_id));
                        changed.push("attemptId");
                    }
                    let status = non_empty_str(event, "status").unwrap_or("searching");
                    set_field_tracked(row, "status", json!(status), &mut changed);
                }
                guard.index_row_at(idx);
                if incremental {
                    if inserted {
                        ops.push(json!({"op": "append", "path": ["toolRounds"], "value": [&guard.tool_rounds[idx]]}));
                    } else {
                        for key in cleared {
                            if !guard.tool_rounds[idx]
                                .as_object()
                                .is_some_and(|row| row.contains_key(key))
                            {
                                ops.push(json!({
                                    "op": "remove",
                                    "path": ["toolRounds", idx, key],
                                }));
                            }
                        }
                        push_round_field_ops(&mut ops, idx, &guard.tool_rounds[idx], &changed);
                    }
                }
                touched_round = Some(if inserted {
                    RoundTouch::Appended(idx)
                } else {
                    RoundTouch::Updated(idx)
                });
            }
            Some("tool_progress") => {
                let cid = non_empty_str(event, "toolCallId");
                let rn = event.get("roundNum").and_then(Value::as_i64);
                let existing_idx = guard.find_tool_round_idx(cid, rn, None);
                if let Some(idx) = existing_idx {
                    let mut changed = Vec::new();
                    if let Some(row) = guard.tool_rounds[idx].as_object_mut() {
                        copy_non_null_fields_tracked(
                            row,
                            event,
                            &[
                                "status",
                                "query",
                                "toolArgs",
                                "toolName",
                                "_repaired",
                                "tStart",
                                "tEnd",
                                "execStartTs",
                                "deadlineTs",
                            ],
                            &mut changed,
                        );
                        if !event.get("query").is_some_and(|v| !v.is_null()) {
                            if let Some(title) = non_empty_str(event, "title") {
                                set_field_tracked(row, "query", json!(title), &mut changed);
                            }
                        }
                    }
                    if !changed.is_empty() {
                        if incremental {
                            push_round_field_ops(&mut ops, idx, &guard.tool_rounds[idx], &changed);
                        }
                        touched_round = Some(RoundTouch::Updated(idx));
                    }
                } else if cid.is_some() {
                    let (idx, inserted) = guard.find_or_insert_tool_round_idx(cid, rn, None);
                    let mut changed = Vec::new();
                    {
                        let row = round_row_mut(&mut guard.tool_rounds, idx, "toolRounds")?;
                        copy_non_null_fields_tracked(
                            row,
                            event,
                            TOOL_PRESENTATION_FIELDS,
                            &mut changed,
                        );
                        if !row.contains_key("query") {
                            if let Some(title) = non_empty_str(event, "title") {
                                set_field_tracked(row, "query", json!(title), &mut changed);
                            }
                        }
                        if !row.contains_key("toolName") {
                            let fallback_name = non_empty_str(event, "toolName")
                                .or_else(|| non_empty_str(event, "name"))
                                .unwrap_or("external_tool");
                            set_field_tracked(row, "toolName", json!(fallback_name), &mut changed);
                        }
                        if !identity.task_id.is_empty() && !row.contains_key("taskId") {
                            row.insert("taskId".to_owned(), json!(identity.task_id));
                            changed.push("taskId");
                        }
                        if !identity.attempt_id.is_empty() && !row.contains_key("attemptId") {
                            row.insert("attemptId".to_owned(), json!(identity.attempt_id));
                            changed.push("attemptId");
                        }
                        let status = non_empty_str(event, "status").unwrap_or("searching");
                        set_field_tracked(row, "status", json!(status), &mut changed);
                    }
                    guard.index_row_at(idx);
                    if incremental {
                        if inserted {
                            ops.push(json!({"op": "append", "path": ["toolRounds"], "value": [&guard.tool_rounds[idx]]}));
                        } else {
                            push_round_field_ops(&mut ops, idx, &guard.tool_rounds[idx], &changed);
                        }
                    }
                    touched_round = Some(if inserted {
                        RoundTouch::Appended(idx)
                    } else {
                        RoundTouch::Updated(idx)
                    });
                }
            }
            Some("tool_result") => {
                let cid = non_empty_str(event, "toolCallId");
                let rn = event.get("roundNum").and_then(Value::as_i64);
                if event.get("_providerAttemptDiscarded") == Some(&Value::Bool(true)) {
                    if let Some(idx) = guard.find_tool_round_idx(cid, rn, None) {
                        let is_unexecuted = matches!(
                            guard.tool_rounds[idx].get("status").and_then(Value::as_str),
                            None | Some("searching" | "queued")
                        );
                        if is_unexecuted {
                            guard.tool_rounds.remove(idx);
                            guard.rebuild_indices();
                            if incremental {
                                ops.push(json!({"op": "remove", "path": ["toolRounds", idx]}));
                            }
                            touched_round = Some(RoundTouch::Removed(idx));
                        }
                    }
                } else {
                    let (idx, inserted) = guard.find_or_insert_tool_round_idx(cid, rn, None);
                    let mut changed = Vec::new();
                    {
                        let row = round_row_mut(&mut guard.tool_rounds, idx, "toolRounds")?;
                        copy_non_null_fields_tracked(
                            row,
                            event,
                            &[
                                "roundNum",
                                "llmRound",
                                "toolCallId",
                                "toolName",
                                "toolArgs",
                                "results",
                                "query",
                                "status",
                                "tStart",
                                "tEnd",
                                "toolSearchTotal",
                                "toolSearchFailOpen",
                                "engineBreakdown",
                                "vertical",
                                "verticals",
                                "searchDiag",
                                "searchDiags",
                                "rejection",
                                "_rejected",
                                "_repaired",
                                "_batchQueries",
                                "_swarm",
                                "_swarmRunId",
                                "_swarmAgents",
                            ],
                            &mut changed,
                        );
                        if let Some(cursor) = event.get("toolSearchNextCursor") {
                            set_field_tracked(
                                row,
                                "toolSearchNextCursor",
                                cursor.clone(),
                                &mut changed,
                            );
                        }
                    }
                    guard.index_row_at(idx);
                    if incremental {
                        if inserted {
                            ops.push(json!({"op": "append", "path": ["toolRounds"], "value": [&guard.tool_rounds[idx]]}));
                        } else {
                            push_round_field_ops(&mut ops, idx, &guard.tool_rounds[idx], &changed);
                        }
                    }
                    touched_round = Some(if inserted {
                        RoundTouch::Appended(idx)
                    } else {
                        RoundTouch::Updated(idx)
                    });
                    if let Some(ledger) = event.get("evidenceLedger").filter(|v| v.is_object()) {
                        guard.evidence_ledger = Some(Arc::new(ledger.clone()));
                        evidence_changed = true;
                    }
                }
            }
            Some("tool_complete") => {
                let cid = non_empty_str(event, "toolCallId");
                let rn = event.get("roundNum").and_then(Value::as_i64);
                let (idx, inserted) = guard.find_or_insert_tool_round_idx(cid, rn, None);
                let mut changed = Vec::new();
                {
                    let row = round_row_mut(&mut guard.tool_rounds, idx, "toolRounds")?;
                    copy_non_null_fields_tracked(
                        row,
                        event,
                        &[
                            "roundNum",
                            "llmRound",
                            "toolCallId",
                            "toolName",
                            "toolArgs",
                            "query",
                            "toolContent",
                            "results",
                            "tStart",
                            "tEnd",
                            "toolTokens",
                            "rawToolTokens",
                            "compactionLayer",
                            "compactedFromChars",
                            "compactedToChars",
                            "toolSearchTotal",
                            "toolSearchFailOpen",
                            "rejection",
                            "_rejected",
                            "isError",
                        ],
                        &mut changed,
                    );
                    if let Some(cursor) = event.get("toolSearchNextCursor") {
                        set_field_tracked(
                            row,
                            "toolSearchNextCursor",
                            cursor.clone(),
                            &mut changed,
                        );
                    }
                    if !identity.task_id.is_empty() && !row.contains_key("taskId") {
                        row.insert("taskId".to_owned(), json!(identity.task_id));
                        changed.push("taskId");
                    }
                    if !identity.attempt_id.is_empty() && !row.contains_key("attemptId") {
                        row.insert("attemptId".to_owned(), json!(identity.attempt_id));
                        changed.push("attemptId");
                    }
                    let explicit_status = non_empty_str(event, "status");
                    let existing_status = row.get("status").and_then(Value::as_str).unwrap_or("");
                    let final_status = if let Some(st) = explicit_status {
                        st.to_owned()
                    } else if event.get("isError") == Some(&Value::Bool(true)) {
                        "error".to_owned()
                    } else if matches!(existing_status, "rejected" | "aborted" | "error") {
                        existing_status.to_owned()
                    } else {
                        "done".to_owned()
                    };
                    set_field_tracked(row, "status", json!(final_status), &mut changed);
                }
                guard.index_row_at(idx);
                if incremental {
                    if inserted {
                        ops.push(json!({"op": "append", "path": ["toolRounds"], "value": [&guard.tool_rounds[idx]]}));
                    } else {
                        push_round_field_ops(&mut ops, idx, &guard.tool_rounds[idx], &changed);
                    }
                }
                touched_round = Some(if inserted {
                    RoundTouch::Appended(idx)
                } else {
                    RoundTouch::Updated(idx)
                });
                if let Some(ledger) = event.get("evidenceLedger").filter(|v| v.is_object()) {
                    guard.evidence_ledger = Some(Arc::new(ledger.clone()));
                    evidence_changed = true;
                }
            }
            Some("tool_compacted") => {
                let cid = non_empty_str(event, "toolCallId");
                let rn = event.get("roundNum").and_then(Value::as_i64);
                if let Some(idx) = guard.find_tool_round_idx(cid, rn, None) {
                    let mut changed = Vec::new();
                    if let Some(row) = guard.tool_rounds[idx].as_object_mut() {
                        copy_non_null_fields_tracked(
                            row,
                            event,
                            &[
                                "compactionLayer",
                                "compactedFromChars",
                                "compactedToChars",
                                "toolTokens",
                            ],
                            &mut changed,
                        );
                        if let Some(compacted) =
                            event.get("compactedContent").filter(|v| !v.is_null())
                        {
                            set_field_tracked(row, "toolContent", compacted.clone(), &mut changed);
                        }
                    }
                    if !changed.is_empty() {
                        if incremental {
                            push_round_field_ops(&mut ops, idx, &guard.tool_rounds[idx], &changed);
                        }
                        touched_round = Some(RoundTouch::Updated(idx));
                    }
                }
            }
            Some("stdin_request") => {
                let cid = non_empty_str(event, "toolCallId");
                let rn = event.get("roundNum").and_then(Value::as_i64);
                let (idx, inserted) = guard.find_or_insert_tool_round_idx(cid, rn, None);
                let mut changed = Vec::new();
                {
                    let row = round_row_mut(&mut guard.tool_rounds, idx, "toolRounds")?;
                    copy_non_null_fields_tracked(
                        row,
                        event,
                        &["roundNum", "toolCallId"],
                        &mut changed,
                    );
                    if !row.contains_key("toolName") {
                        row.insert("toolName".to_owned(), json!("run_command"));
                        changed.push("toolName");
                    }
                    set_field_tracked(row, "status", json!("awaiting_stdin"), &mut changed);
                    set_field_tracked(row, "stdinId", event["stdinId"].clone(), &mut changed);
                    set_field_tracked(row, "stdinPrompt", event["prompt"].clone(), &mut changed);
                }
                guard.index_row_at(idx);
                if incremental {
                    if inserted {
                        ops.push(json!({"op": "append", "path": ["toolRounds"], "value": [&guard.tool_rounds[idx]]}));
                    } else {
                        push_round_field_ops(&mut ops, idx, &guard.tool_rounds[idx], &changed);
                    }
                }
                touched_round = Some(if inserted {
                    RoundTouch::Appended(idx)
                } else {
                    RoundTouch::Updated(idx)
                });
            }
            Some("stdin_resolved") => {
                if let Some((idx, waiting)) =
                    guard.tool_rounds.iter_mut().enumerate().find(|(_, round)| {
                        round["stdinId"] == event["stdinId"] && round["status"] == "awaiting_stdin"
                    })
                {
                    waiting.make_mut()["status"] = json!("running");
                    if incremental {
                        ops.push(json!({"op": "set", "path": ["toolRounds", idx, "status"], "value": "running"}));
                    }
                    touched_round = Some(RoundTouch::Updated(idx));
                }
            }
            Some("human_guidance_request") => {
                let gid = non_empty_str(event, "guidanceId").unwrap_or("");
                let cid = non_empty_str(event, "toolCallId");
                let rn = event.get("roundNum").and_then(Value::as_i64);
                if gid.starts_with("hg_") || gid.starts_with("approve:") {
                    let is_hg = gid.starts_with("hg_");
                    let (idx, inserted) = guard.find_or_insert_tool_round_idx(cid, rn, None);
                    let mut changed = Vec::new();
                    {
                        let row = round_row_mut(&mut guard.tool_rounds, idx, "toolRounds")?;
                        copy_non_null_fields_tracked(
                            row,
                            event,
                            &["roundNum", "toolCallId"],
                            &mut changed,
                        );
                        if is_hg {
                            if !row.contains_key("toolName") {
                                row.insert("toolName".to_owned(), json!("ask_human"));
                                changed.push("toolName");
                            }
                            set_field_tracked(row, "status", json!("awaiting_human"), &mut changed);
                        } else {
                            set_field_tracked(
                                row,
                                "status",
                                json!("pending_approval"),
                                &mut changed,
                            );
                            set_field_tracked(row, "approvalId", json!(gid), &mut changed);
                        }
                        set_field_tracked(row, "guidanceId", json!(gid), &mut changed);
                        set_field_tracked(
                            row,
                            "guidanceType",
                            event["responseType"].clone(),
                            &mut changed,
                        );
                        set_field_tracked(
                            row,
                            "guidanceQuestion",
                            event["question"].clone(),
                            &mut changed,
                        );
                        set_field_tracked(
                            row,
                            "guidanceOptions",
                            event["options"].clone(),
                            &mut changed,
                        );
                    }
                    guard.index_row_at(idx);
                    if incremental {
                        if inserted {
                            ops.push(json!({"op": "append", "path": ["toolRounds"], "value": [&guard.tool_rounds[idx]]}));
                        } else {
                            push_round_field_ops(&mut ops, idx, &guard.tool_rounds[idx], &changed);
                        }
                    }
                    touched_round = Some(if inserted {
                        RoundTouch::Appended(idx)
                    } else {
                        RoundTouch::Updated(idx)
                    });
                }
            }
            Some("tool_effect") => {
                let effect = &event["executionEffect"];
                let state = effect["state"].as_str().unwrap_or("");
                let reference = &effect["reconciliation"];
                let cid = non_empty_str(event, "toolCallId");
                let rn = event.get("roundNum").and_then(Value::as_i64);
                let op_id = effect
                    .get("operationId")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty());
                let file_tool = event["toolName"]
                    .as_str()
                    .is_some_and(tofu_contracts::project_file_write::supports_managed_replacement);
                let journaled = file_tool && reference["kind"] == "project_file_write";
                if effect["recovery"] != "read_only" {
                    if !file_tool
                        || op_id.is_none()
                        || guard
                            .file_undo_operation
                            .as_deref()
                            .is_some_and(|known| Some(known) != op_id)
                    {
                        guard.file_undo_exclusive = false;
                    } else if let Some(operation) = op_id {
                        guard
                            .file_undo_operation
                            .get_or_insert_with(|| operation.to_owned());
                    }
                }
                if journaled && state == "entered" {
                    let (idx, inserted) = guard.find_or_insert_tool_round_idx(cid, rn, op_id);
                    let mut changed = Vec::new();
                    {
                        let row = round_row_mut(&mut guard.tool_rounds, idx, "toolRounds")?;
                        copy_non_null_fields_tracked(
                            row,
                            event,
                            &[
                                "roundNum",
                                "llmRound",
                                "toolCallId",
                                "toolName",
                                "toolArgs",
                                "query",
                            ],
                            &mut changed,
                        );
                        set_field_tracked(row, "taskId", reference["taskId"].clone(), &mut changed);
                        set_field_tracked(
                            row,
                            "attemptId",
                            json!(identity.attempt_id),
                            &mut changed,
                        );
                        set_field_tracked(row, "executionEffect", effect.clone(), &mut changed);
                        set_field_tracked(row, "status", json!("running"), &mut changed);
                    }
                    guard.index_row_at(idx);
                    if incremental {
                        if inserted {
                            ops.push(json!({"op": "append", "path": ["toolRounds"], "value": [&guard.tool_rounds[idx]]}));
                        } else {
                            push_round_field_ops(&mut ops, idx, &guard.tool_rounds[idx], &changed);
                        }
                    }
                    touched_round = Some(if inserted {
                        RoundTouch::Appended(idx)
                    } else {
                        RoundTouch::Updated(idx)
                    });
                } else if state == "entered" {
                    if let Some(idx) = guard.find_tool_round_idx(cid, rn, op_id) {
                        let mut changed = Vec::new();
                        if let Some(row) = guard.tool_rounds[idx].as_object_mut() {
                            set_field_tracked(row, "executionEffect", effect.clone(), &mut changed);
                            copy_missing_non_null_fields_tracked(
                                row,
                                event,
                                &["roundNum", "llmRound", "toolArgs", "query"],
                                &mut changed,
                            );
                        }
                        guard.index_row_at(idx);
                        if !changed.is_empty() {
                            if incremental {
                                push_round_field_ops(
                                    &mut ops,
                                    idx,
                                    &guard.tool_rounds[idx],
                                    &changed,
                                );
                            }
                            touched_round = Some(RoundTouch::Updated(idx));
                        }
                    }
                }
                if journaled && state == "returned" && event["isError"] == false {
                    if let (Some(path), Some(task)) =
                        (reference["path"].as_str(), reference["taskId"].as_str())
                    {
                        if guard
                            .file_task
                            .as_deref()
                            .is_none_or(|current| current == task)
                        {
                            guard.file_task.get_or_insert_with(|| task.to_owned());
                            let creation = event
                                .get("creationReceipt")
                                .or_else(|| event.get("toolContent"))
                                .and_then(Value::as_str)
                                .and_then(|result| {
                                    tofu_project::modifications_cmd_core::settled_creation_status(
                                        reference, result,
                                    )
                                });
                            if creation == Some(false) {
                                guard.file_undo_exclusive = false;
                            }
                            if creation != Some(false) {
                                Arc::make_mut(&mut guard.file_changes).insert(
                                    path.to_owned(),
                                    SharedValue::new(json!({
                                        "changeId": reference["changeId"],
                                        "path": path,
                                        "rootPath": reference["basePath"],
                                        "action": if creation == Some(true) { "created" } else { "written" },
                                    })),
                                );
                            }
                            file_changes_changed = true;
                        }
                    }
                }
                if matches!(state, "returned" | "not_started" | "unknown") {
                    let (idx, inserted) = guard.find_or_insert_tool_round_idx(cid, rn, op_id);
                    let mut changed = Vec::new();
                    {
                        let row = round_row_mut(&mut guard.tool_rounds, idx, "toolRounds")?;
                        copy_non_null_fields_tracked(
                            row,
                            event,
                            &[
                                "roundNum",
                                "llmRound",
                                "toolCallId",
                                "toolName",
                                "toolArgs",
                                "query",
                                "executionEffect",
                                "toolContent",
                            ],
                            &mut changed,
                        );
                        set_field_tracked(
                            row,
                            "status",
                            json!(if event["isError"] == true {
                                "error"
                            } else {
                                "done"
                            }),
                            &mut changed,
                        );
                    }
                    guard.index_row_at(idx);
                    if incremental {
                        if inserted {
                            ops.push(json!({"op": "append", "path": ["toolRounds"], "value": [&guard.tool_rounds[idx]]}));
                        } else {
                            push_round_field_ops(&mut ops, idx, &guard.tool_rounds[idx], &changed);
                        }
                    }
                    touched_round = Some(if inserted {
                        RoundTouch::Appended(idx)
                    } else {
                        RoundTouch::Updated(idx)
                    });
                }
            }
            Some("program_start") => {
                let pid = non_empty_str(event, "programCallId").unwrap_or("");
                let rn = event.get("roundNum").and_then(Value::as_i64);
                let (idx, inserted) = guard.find_or_insert_program_round_idx(pid, rn);
                let mut changed = Vec::new();
                {
                    let row = round_row_mut(&mut guard.tool_rounds, idx, "programRounds")?;
                    copy_non_null_fields_tracked(
                        row,
                        event,
                        &["roundNum", "llmRound", "tStart"],
                        &mut changed,
                    );
                    if !identity.task_id.is_empty() && !row.contains_key("taskId") {
                        row.insert("taskId".to_owned(), json!(identity.task_id));
                        changed.push("taskId");
                    }
                    if !identity.attempt_id.is_empty() && !row.contains_key("attemptId") {
                        row.insert("attemptId".to_owned(), json!(identity.attempt_id));
                        changed.push("attemptId");
                    }
                    set_field_tracked(row, "status", json!("searching"), &mut changed);
                    set_field_tracked(row, "attentionKind", json!("important"), &mut changed);
                    set_field_tracked(row, "_programSynthetic", Value::Bool(true), &mut changed);
                    set_field_tracked(row, "_programCallId", json!(pid), &mut changed);
                    if let Some(code) = event.get("code").filter(|v| !v.is_null()) {
                        set_field_tracked(row, "programCode", code.clone(), &mut changed);
                    }
                    let pstatus = non_empty_str(event, "status").unwrap_or("running");
                    set_field_tracked(row, "programStatus", json!(pstatus), &mut changed);
                    if let Some(src) = event.get("source").filter(|v| !v.is_null()) {
                        set_field_tracked(row, "programSource", src.clone(), &mut changed);
                    }
                    if let Some(backend) = event.get("backend").filter(|v| !v.is_null()) {
                        set_field_tracked(row, "programBackend", backend.clone(), &mut changed);
                    }
                    if let Some(limits) = event.get("limits").filter(|v| !v.is_null()) {
                        set_field_tracked(row, "programLimits", limits.clone(), &mut changed);
                    }
                    if !row.contains_key("childCallIds") {
                        row.insert("childCallIds".to_owned(), Value::Array(Vec::new()));
                        changed.push("childCallIds");
                    }
                    if !row.contains_key("childToolNames") {
                        row.insert("childToolNames".to_owned(), Value::Array(Vec::new()));
                        changed.push("childToolNames");
                    }
                    if merge_dedup_string_list(row, "childCallIds", event.get("childCallIds")) {
                        changed.push("childCallIds");
                    }
                    if merge_dedup_string_list(row, "childToolNames", event.get("childToolNames")) {
                        changed.push("childToolNames");
                    }
                }
                if incremental {
                    if inserted {
                        ops.push(json!({"op": "append", "path": ["toolRounds"], "value": [guard.tool_rounds[idx]]}));
                        Arc::make_mut(&mut guard.round_seg_spans)
                            .push((guard.tool_segments.len(), 0));
                    } else {
                        push_round_field_ops(&mut ops, idx, &guard.tool_rounds[idx], &changed);
                    }
                }
            }
            Some("program_progress") => {
                let pid = non_empty_str(event, "programCallId").unwrap_or("");
                let rn = event.get("roundNum").and_then(Value::as_i64);
                let (idx, inserted) = guard.find_or_insert_program_round_idx(pid, rn);
                let mut changed = Vec::new();
                {
                    let row = round_row_mut(&mut guard.tool_rounds, idx, "programRounds")?;
                    copy_missing_non_null_fields_tracked(
                        row,
                        event,
                        &["roundNum", "llmRound"],
                        &mut changed,
                    );
                    if let Some(src) = event.get("source").filter(|v| !v.is_null()) {
                        if !row.contains_key("programSource") {
                            row.insert("programSource".to_owned(), src.clone());
                            changed.push("programSource");
                        }
                    }
                    if let Some(backend) = event.get("backend").filter(|v| !v.is_null()) {
                        if !row.contains_key("programBackend") {
                            row.insert("programBackend".to_owned(), backend.clone());
                            changed.push("programBackend");
                        }
                    }
                    if merge_dedup_string_list(row, "childCallIds", event.get("childCallIds")) {
                        changed.push("childCallIds");
                    }
                    if merge_dedup_string_list(row, "childToolNames", event.get("childToolNames")) {
                        changed.push("childToolNames");
                    }
                }
                if incremental {
                    if inserted {
                        ops.push(json!({"op": "append", "path": ["toolRounds"], "value": [guard.tool_rounds[idx]]}));
                        Arc::make_mut(&mut guard.round_seg_spans)
                            .push((guard.tool_segments.len(), 0));
                    } else {
                        push_round_field_ops(&mut ops, idx, &guard.tool_rounds[idx], &changed);
                    }
                }
            }
            Some("program_output") => {
                let pid = non_empty_str(event, "programCallId").unwrap_or("");
                let rn = event.get("roundNum").and_then(Value::as_i64);
                let (idx, inserted) = guard.find_or_insert_program_round_idx(pid, rn);
                let mut changed = Vec::new();
                {
                    let row = round_row_mut(&mut guard.tool_rounds, idx, "programRounds")?;
                    copy_missing_non_null_fields_tracked(
                        row,
                        event,
                        &["roundNum", "llmRound", "tStart"],
                        &mut changed,
                    );
                    if let Some(t_end) = event.get("tEnd").filter(|v| !v.is_null()) {
                        set_field_tracked(row, "tEnd", t_end.clone(), &mut changed);
                    }
                    let pstatus = non_empty_str(event, "status").unwrap_or("completed");
                    set_field_tracked(row, "programStatus", json!(pstatus), &mut changed);
                    if let Some(res) = event.get("result") {
                        set_field_tracked(row, "programResult", res.clone(), &mut changed);
                    }
                    if let Some(stats) = event.get("stats").filter(|v| !v.is_null()) {
                        set_field_tracked(row, "programStats", stats.clone(), &mut changed);
                    }
                    if let Some(src) = event.get("source").filter(|v| !v.is_null()) {
                        if !row.contains_key("programSource") {
                            row.insert("programSource".to_owned(), src.clone());
                            changed.push("programSource");
                        }
                    }
                    if let Some(backend) = event.get("backend").filter(|v| !v.is_null()) {
                        if !row.contains_key("programBackend") {
                            row.insert("programBackend".to_owned(), backend.clone());
                            changed.push("programBackend");
                        }
                    }
                    if merge_dedup_string_list(row, "childCallIds", event.get("childCallIds")) {
                        changed.push("childCallIds");
                    }
                    if merge_dedup_string_list(row, "childToolNames", event.get("childToolNames")) {
                        changed.push("childToolNames");
                    }
                    set_field_tracked(
                        row,
                        "status",
                        json!(if pstatus == "completed" {
                            "done"
                        } else {
                            "error"
                        }),
                        &mut changed,
                    );
                }
                if incremental {
                    if inserted {
                        ops.push(json!({"op": "append", "path": ["toolRounds"], "value": [guard.tool_rounds[idx]]}));
                        Arc::make_mut(&mut guard.round_seg_spans)
                            .push((guard.tool_segments.len(), 0));
                    } else {
                        push_round_field_ops(&mut ops, idx, &guard.tool_rounds[idx], &changed);
                    }
                }
            }
            Some("model_fallback") => {
                let from_model = non_empty_str(event, "fallbackFrom")
                    .or(guard.fallback_model.as_deref())
                    .or(guard.model.as_deref())
                    .map(str::to_owned);
                let to_model = non_empty_str(event, "fallbackModel").map(str::to_owned);
                let kind = non_empty_str(event, "fallbackKind").map(str::to_owned);
                let reason = non_empty_str(event, "fallbackReason").map(str::to_owned);
                let from_provider = non_empty_str(event, "fromProvider").map(str::to_owned);
                let to_provider = non_empty_str(event, "toProvider").map(str::to_owned);
                let occurred_at = event
                    .get("emittedAt")
                    .and_then(Value::as_u64)
                    .or_else(|| event.get("executionAtMs").and_then(Value::as_u64))
                    .unwrap_or_else(now_unix_ms);

                // Preserve the original requested primary across chained hops
                // (A → B → C records fallbackFrom = A, fallbackModel = C).
                if guard.fallback_from.is_none() {
                    if let Some(ref f) = from_model {
                        guard.fallback_from = Some(f.clone());
                        fallback_changed = true;
                    }
                }
                if let Some(ref t) = to_model {
                    if guard.fallback_model.as_deref() != Some(t.as_str()) {
                        guard.fallback_model = Some(t.clone());
                        fallback_changed = true;
                    }
                }
                if let Some(ref k) = kind {
                    if guard.fallback_kind.as_deref() != Some(k.as_str()) {
                        guard.fallback_kind = Some(k.clone());
                        fallback_changed = true;
                    }
                }
                if let Some(ref r) = reason {
                    if guard.fallback_reason.as_deref() != Some(r.as_str()) {
                        guard.fallback_reason = Some(r.clone());
                        fallback_changed = true;
                    }
                }

                if to_model.is_some() || from_model.is_some() {
                    let from_clean = from_model.as_deref().unwrap_or("");
                    let to_clean = to_model.as_deref().unwrap_or("");
                    let bounded_from =
                        (!from_clean.is_empty()).then(|| truncate_chars(from_clean, 160));
                    let bounded_to = (!to_clean.is_empty()).then(|| truncate_chars(to_clean, 160));
                    let reason_code = kind.as_deref().map(|k| truncate_chars(k, 160));
                    let detail = reason
                        .as_deref()
                        .map(|r| clean_fallback_activity_detail(r, kind.as_deref()))
                        .filter(|d| !d.is_empty())
                        .map(|d| truncate_chars(d, 400));
                    let provider_id = to_provider
                        .as_deref()
                        .or(from_provider.as_deref())
                        .map(|p| truncate_chars(p, 160));
                    let action = if kind.as_deref() == Some("primary_retry") {
                        "primary_retry"
                    } else {
                        "fallback"
                    };

                    let entries = Arc::make_mut(&mut guard.activity_entries);
                    let coalesced = if let Some(last) = entries.last_mut() {
                        let same_switch = last.get("kind").and_then(Value::as_str) == Some("model")
                            && last.get("status").and_then(Value::as_str) == Some("switched")
                            && last.get("fromModel").and_then(Value::as_str)
                                == bounded_from.as_deref()
                            && last.get("toModel").and_then(Value::as_str) == bounded_to.as_deref()
                            && last.get("reasonCode").and_then(Value::as_str)
                                == reason_code.as_deref()
                            && last.get("detail").and_then(Value::as_str) == detail.as_deref();
                        if same_switch {
                            if let Some(obj) = last.as_object_mut() {
                                let next_count = obj
                                    .get("count")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(1)
                                    .saturating_add(1)
                                    .min(i32::MAX as u64);
                                obj.insert("count".into(), json!(next_count));
                                obj.insert("occurredAt".into(), json!(occurred_at));
                            }
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    };

                    if !coalesced {
                        guard.activity_seq = guard.activity_seq.saturating_add(1);
                        let seq_num = guard.activity_seq;
                        let attempt_key = if identity.attempt_id.trim().is_empty() {
                            "turn"
                        } else {
                            identity.attempt_id.trim()
                        };
                        let entry_id =
                            truncate_chars(&format!("model-fallback:{attempt_key}:{seq_num}"), 160);
                        let summary_text = match (bounded_from.as_deref(), bounded_to.as_deref()) {
                            (Some(f), Some(t)) => {
                                truncate_chars(&format!("Model switched: {f} → {t}"), 180)
                            }
                            (None, Some(t)) => {
                                truncate_chars(&format!("Model switched to {t}"), 180)
                            }
                            (Some(f), None) => {
                                truncate_chars(&format!("Model switched from {f}"), 180)
                            }
                            (None, None) => "Model switched".to_owned(),
                        };

                        let mut entry = Map::new();
                        entry.insert("id".into(), json!(entry_id));
                        entry.insert("spanId".into(), json!(entry_id));
                        entry.insert("seq".into(), json!(seq_num));
                        entry.insert("occurredAt".into(), json!(occurred_at));
                        entry.insert("kind".into(), json!("model"));
                        entry.insert("status".into(), json!("switched"));
                        entry.insert("severity".into(), json!("warning"));
                        entry.insert("count".into(), json!(1));
                        entry.insert("summary".into(), json!(summary_text));
                        if let (Some(ref f), Some(ref t)) = (&bounded_from, &bounded_to) {
                            entry.insert("summaryKey".into(), json!("activity.model.switched"));
                            entry.insert("summaryArgs".into(), json!({ "from": f, "to": t }));
                        }
                        if let Some(ref d) = detail {
                            entry.insert("detail".into(), json!(d));
                        }
                        if let Some(ref rc) = reason_code {
                            entry.insert("reasonCode".into(), json!(rc));
                        }
                        entry.insert("action".into(), json!(action));
                        if let Some(ref f) = bounded_from {
                            entry.insert("fromModel".into(), json!(f));
                        }
                        if let Some(ref t) = bounded_to {
                            entry.insert("toModel".into(), json!(t));
                            entry.insert("model".into(), json!(t));
                        }
                        if let Some(ref pid) = provider_id {
                            entry.insert("providerId".into(), json!(pid));
                        }
                        entry.insert("llmRound".into(), json!(u64::from(guard.usage.rounds)));
                        if !identity.task_id.trim().is_empty() {
                            entry.insert(
                                "taskId".into(),
                                json!(truncate_chars(identity.task_id.trim(), 256)),
                            );
                        }
                        if !identity.attempt_id.trim().is_empty() {
                            entry.insert(
                                "attemptId".into(),
                                json!(truncate_chars(identity.attempt_id.trim(), 256)),
                            );
                        }
                        if entries.len() >= MAX_TURN_ACTIVITY_ENTRIES {
                            entries.remove(0);
                            guard.activity_dropped = guard.activity_dropped.saturating_add(1);
                        }
                        entries.push(SharedValue::new(Value::Object(entry)));
                    }
                    activity_changed = true;
                }
            }
            Some("round_usage") => {
                let round_num = event.get("roundNum").and_then(Value::as_u64).unwrap_or(1) as u32;
                let model = event
                    .get("model")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .or(guard.model.as_deref())
                    .unwrap_or("");
                let tag = event.get("tag").and_then(Value::as_str).unwrap_or("R1");
                if let Some(raw_usage) = event.get("usage") {
                    let (eff_round, eff_tag) =
                        effective_turn_round_and_tag(round_num, tag, guard.prior_round_offset);
                    let _ = guard
                        .usage
                        .record_round(eff_round, model, &eff_tag, raw_usage);
                }
            }
            Some("done") => {
                // External runtimes (e.g. ACP / Claude Code / Codex) may report
                // turn usage on the terminal `done` event without an earlier
                // `round_usage` frame. Fold it so usage, cost, and serving model
                // are never dropped to zero.
                if let Some(done_model) = event
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if guard.model.is_none() {
                        guard.model = Some(done_model.to_owned());
                    }
                }
                if guard.usage.rounds == 0 {
                    if let Some(raw_usage) = event
                        .get("usage")
                        .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()))
                    {
                        let model = event
                            .get("model")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .or(guard.model.as_deref())
                            .unwrap_or("");
                        let _ = guard.usage.record_round(1, model, "R1", raw_usage);
                    }
                }
            }
            _ => {}
        }

        let mut bg_command_block_id: Option<String> = None;
        if event_type_str == Some("background_command_inject") {
            if let Some(event_obj) = event.as_object() {
                if let Ok(record) =
                    tofu_core_utils::turn_contracts::background_command_injection_record(
                        event_obj,
                        &identity.attempt_id,
                    )
                {
                    if let Some(block_id) = record
                        .get("blockId")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        let block_id_owned = block_id.to_owned();
                        let injects = Arc::make_mut(&mut guard.bg_command_injects);
                        if let Some(existing) = injects.iter_mut().find(|item| {
                            item.get("blockId").and_then(Value::as_str)
                                == Some(block_id_owned.as_str())
                        }) {
                            *existing = SharedValue::new(record);
                        } else {
                            injects.push(SharedValue::new(record));
                        }
                        bg_command_block_id = Some(block_id_owned);
                    }
                }
            }
        }

        // Incremental structural patch emission for initialized non-terminal events
        // (excluding oversized `delta` fallback which replaces the document).
        if incremental && event_type_str != Some("delta") {
            if evidence_changed {
                if let Some(ref ledger) = guard.evidence_ledger {
                    ops.push(json!({
                        "op": "set",
                        "path": ["evidenceLedger"],
                        "value": **ledger,
                    }));
                }
            }
            if file_changes_changed {
                if let Some(fc) = guard.file_changes_json() {
                    ops.push(json!({
                        "op": "set",
                        "path": ["fileChanges"],
                        "value": fc,
                    }));
                }
            }
            if fallback_changed {
                if let Some(ref from) = guard.fallback_from {
                    ops.push(json!({
                        "op": "set",
                        "path": ["fallbackFrom"],
                        "value": from,
                    }));
                }
                if let Some(ref model) = guard.fallback_model {
                    ops.push(json!({
                        "op": "set",
                        "path": ["fallbackModel"],
                        "value": model,
                    }));
                }
                if let Some(ref kind) = guard.fallback_kind {
                    ops.push(json!({
                        "op": "set",
                        "path": ["fallbackKind"],
                        "value": kind,
                    }));
                }
                if let Some(ref reason) = guard.fallback_reason {
                    ops.push(json!({
                        "op": "set",
                        "path": ["fallbackReason"],
                        "value": reason,
                    }));
                }
            }
            if activity_changed {
                if let Some(timeline) = guard.activity_timeline_json() {
                    ops.push(json!({
                        "op": "set",
                        "path": ["activityTimeline"],
                        "value": timeline,
                    }));
                }
            }
            if touched_round.is_some() || text_reset {
                apply_incremental_segment_ops(guard, touched_round, text_reset, &mut ops);
            }
            if bg_command_block_id.is_some() && !guard.bg_command_injects.is_empty() {
                ops.push(json!({
                    "op": "set",
                    "path": ["_bgCommandInjects"],
                    "value": *guard.bg_command_injects,
                }));
            }
            let (seq, base_revision) = take_seq_rev(next_sequence, next_revision);
            let mut event_payload = Map::new();
            event_payload.insert("updateKind".into(), event["type"].clone());
            if let Some(ref block_id) = bg_command_block_id {
                event_payload.insert(
                    "backgroundCommandBlockId".to_owned(),
                    Value::String(block_id.clone()),
                );
            }
            if let Some(phase_value) = derive_live_phase_for_event(
                event_type_str,
                Some(event),
                false,
                &guard.tool_rounds,
                guard.active_display_model(),
            ) {
                event_payload.insert("phase".into(), phase_value);
            }
            return Ok(PreparedTurnEvent {
                projection: Map::new(),
                patch_operations: Some(ops),
                segments_stable: true,
                base_revision,
                status: "running".to_owned(),
                settlement: Map::new(),
                error: Value::Null,
                event_type: "projection_updated".to_owned(),
                event_payload,
                sequence: seq,
                now_ms: now_unix_ms(),
            });
        }

        let (seq, base_revision) = take_seq_rev(next_sequence, next_revision);
        let terminal_status =
            terminal.map(
                |summary| match summary.get("status").and_then(Value::as_str) {
                    Some("aborted" | "interrupted") => "interrupted",
                    Some("error") => "failed",
                    _ => "completed",
                },
            );
        let effective_status = terminal_status.unwrap_or("running");
        let mut parsed_end_turn_reason: Option<String> = None;
        let mut settled_silent = false;
        if let Some(summary) = terminal {
            if effective_status == "completed" {
                let raw_text = guard.content.clone();
                parsed_end_turn_reason = summary
                    .get("endTurnReason")
                    .and_then(Value::as_str)
                    .filter(|s| matches!(*s, "awaiting_human" | "done" | "blocked"))
                    .map(str::to_owned)
                    .or_else(|| {
                        super::super::intent_stall::parse_end_turn_reason(&raw_text)
                            .map(str::to_owned)
                    });
                settled_silent = summary
                    .get("silent")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    || super::super::intent_stall::is_silent_turn(&raw_text);
                // Strip machine turn-control tokens (`[END_TURN: ...]` and bare
                // `[SILENT]`) from the persisted visible projection and terminal
                // text segment; structured semantics live on `settlement`.
                let cleaned = super::super::intent_stall::delivered_answer(&raw_text);
                if cleaned.as_ref() != raw_text.as_str() {
                    guard.content = cleaned.into_owned();
                }
            }
        }
        let effective_model = guard
            .usage
            .last_model
            .as_deref()
            .or(guard.model.as_deref())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let effective_provider = guard
            .usage
            .last_provider_id
            .as_deref()
            .or(guard.provider_id.as_deref())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let usage_json = guard.usage.to_projection_json();
        let settled_cost = guard
            .usage
            .settled_cost(effective_model.as_deref(), effective_provider.as_deref());
        let (tool_segs, round_spans, segments) = build_projection_segments_with_spans(
            &guard.tool_rounds,
            &guard.content,
            &guard.thinking,
            effective_status,
        );
        guard.tool_segments = tool_segs;
        guard.rebuild_seen_block_ids();
        guard.round_seg_spans = Arc::new(round_spans);
        guard.committed_segments = segments.clone();
        guard.delta_touched_text = false;
        let mut projection = Map::new();
        projection.insert("content".into(), json!(guard.content));
        projection.insert("thinking".into(), json!(guard.thinking));
        projection.insert("toolRounds".into(), json!(guard.tool_rounds));
        projection.insert("segments".into(), json!(segments));
        projection.insert("usage".into(), usage_json);
        if let Some(ref model_id) = effective_model {
            projection.insert("model".into(), json!(model_id));
        }
        if let Some(ref pid) = effective_provider {
            projection.insert("providerId".into(), json!(pid));
        }
        if let Some(ref depth) = guard.thinking_depth {
            projection.insert("thinkingDepth".into(), json!(depth));
        }
        if let Some(ref cost_val) = settled_cost {
            projection.insert("cost".into(), cost_val.clone());
        }
        if !guard.usage.api_rounds.is_empty() {
            projection.insert(
                "apiRounds".into(),
                Value::Array(guard.usage.api_rounds.clone()),
            );
        }
        if let Some(ref lru) = guard.usage.last_round_usage {
            projection.insert("lastRoundUsage".into(), lru.clone());
        }
        if let Some(fc) = guard.file_changes_json() {
            projection.insert("fileChanges".into(), fc);
        }
        if !guard.rolled_back.is_empty() {
            projection.insert("rolledBack".into(), json!(*guard.rolled_back));
        }
        if !guard.bg_command_injects.is_empty() {
            projection.insert("_bgCommandInjects".into(), json!(*guard.bg_command_injects));
        }
        if let Some(ref ledger) = guard.evidence_ledger {
            projection.insert("evidenceLedger".into(), (**ledger).clone());
        }
        if let Some(ref from) = guard.fallback_from {
            projection.insert("fallbackFrom".into(), json!(from));
        }
        if let Some(ref fb_model) = guard.fallback_model {
            projection.insert("fallbackModel".into(), json!(fb_model));
        }
        if let Some(ref fb_kind) = guard.fallback_kind {
            projection.insert("fallbackKind".into(), json!(fb_kind));
        }
        if let Some(ref fb_reason) = guard.fallback_reason {
            projection.insert("fallbackReason".into(), json!(fb_reason));
        }
        if let Some(timeline) = guard.activity_timeline_json() {
            projection.insert("activityTimeline".into(), timeline);
        }
        if terminal.is_some() && !identity.task_id.is_empty() {
            let attempt_elapsed_ms = guard.started_instant.elapsed().as_millis() as u64;
            let trace_status = match effective_status {
                "completed" => "done",
                "interrupted" => "aborted",
                "failed" => "error",
                _ => "running",
            };
            let started_at_ms = guard.started_at_ms;
            let admission_wait_ms = guard.admission_wait_ms;
            let trace = guard.timing.build_trace(
                &identity.task_id,
                trace_status,
                started_at_ms,
                attempt_elapsed_ms,
                admission_wait_ms,
                &guard.usage,
                &guard.tool_rounds,
                effective_model.as_deref(),
                &guard.recovered_timing,
            );
            projection.insert("timingTrace".into(), trace);
        }
        let mut attempt_error = Value::Null;
        let (status, event_type, settlement) = if let Some(summary) = terminal {
            let status = match summary.get("status").and_then(Value::as_str) {
                Some("aborted" | "interrupted") => "interrupted",
                Some("error") => "failed",
                _ => "completed",
            };
            if status == "completed"
                && guard.file_undo_exclusive
                && guard.file_changes.len() == 1
                && guard
                    .file_changes
                    .values()
                    .next()
                    .and_then(|file| file["changeId"].as_str())
                    == guard.file_undo_operation.as_deref()
            {
                if let Some(file_changes) = projection.get_mut("fileChanges") {
                    file_changes["undoAvailable"] = json!(true);
                }
            }
            let finish_reason = event
                .get("finishReason")
                .or_else(|| summary.get("finishReason"))
                .cloned()
                .unwrap_or(Value::Null);
            let mut settlement_map = Map::new();
            settlement_map.insert("outcome".into(), Value::from(status));
            let user_stopped = summary["status"] == "aborted" && finish_reason == "aborted";
            if planner && status == "completed" && finish_reason == "stop" {
                if let Some(plan) = tofu_core_utils::turn_contracts::proposed_plan_document(
                    None,
                    true,
                    projection.get("content"),
                ) {
                    projection.insert("proposedPlan".into(), plan);
                }
            }
            settlement_map.insert("finishReason".into(), finish_reason);
            if let Some(ref reason) = parsed_end_turn_reason {
                settlement_map.insert("endTurnReason".into(), json!(reason));
            }
            if settled_silent {
                settlement_map.insert("silent".into(), json!(true));
            }
            if parsed_end_turn_reason.is_some() || settled_silent {
                let mut ctrl = Map::new();
                ctrl.insert("silent".into(), Value::Bool(settled_silent));
                if let Some(ref reason) = parsed_end_turn_reason {
                    ctrl.insert("endTurnReason".into(), json!(reason));
                }
                projection.insert("controlOutcome".into(), Value::Object(ctrl));
            }
            if summary["usageComplete"] == false {
                projection.insert("usageComplete".into(), Value::Bool(false));
                if guard.usage.rounds == 0 {
                    projection.remove("usage");
                } else {
                    settlement_map.insert("usage".into(), guard.usage.to_projection_json());
                }
            } else {
                settlement_map.insert("usage".into(), guard.usage.to_projection_json());
            }
            let error = &event["error"];
            if error["kind"] == "budget_exceeded" {
                if let Some(
                    detail @ (attended_deadline::EXCEEDED
                    | super::super::session::attended_tool_budget::EXHAUSTED
                    | super::super::session::attended_tool_budget::UNAVAILABLE),
                ) = error["detail"].as_str()
                {
                    settlement_map.insert("cause".into(), json!(detail));
                    attempt_error = json!({
                        "code": "budget_exceeded",
                        "kind": "budget_exceeded",
                        "message": detail,
                        "detail": detail,
                    });
                    settlement_map.insert("error".into(), attempt_error.clone());
                }
            }
            if attempt_error.is_null() && error.is_object() {
                if let Some(kind) = error
                    .get("kind")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let raw_detail = error
                        .get("detail")
                        .or_else(|| error.get("message"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    let bounded_detail: String = raw_detail.chars().take(1200).collect();
                    let message = if bounded_detail.is_empty() {
                        kind.to_owned()
                    } else {
                        bounded_detail.clone()
                    };
                    let retryable =
                        error
                            .get("retryable")
                            .and_then(Value::as_bool)
                            .unwrap_or(matches!(
                                kind,
                                "network" | "ratelimit" | "timeout" | "upstream_error"
                            ));
                    let mut error_obj = Map::new();
                    error_obj.insert("kind".into(), json!(kind));
                    error_obj.insert("code".into(), json!(kind));
                    error_obj.insert("message".into(), json!(message));
                    error_obj.insert("detail".into(), json!(bounded_detail));
                    if let Some(hint) = error
                        .get("hint")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        let bounded_hint: String = hint.chars().take(1200).collect();
                        error_obj.insert("hint".into(), json!(bounded_hint));
                    }
                    if let Some(secs) = error.get("retryAfterSeconds").and_then(Value::as_u64) {
                        error_obj.insert("retryAfterSeconds".into(), json!(secs));
                    }
                    if let Some(resets_at) = error.get("resetsAt").and_then(Value::as_u64) {
                        error_obj.insert("resetsAt".into(), json!(resets_at));
                    }
                    error_obj.insert("retryable".into(), json!(retryable));
                    error_obj.insert("source".into(), json!("tofu-engine"));
                    attempt_error = Value::Object(error_obj);
                    settlement_map.insert("error".into(), attempt_error.clone());
                }
            }
            if status == "interrupted" {
                let (cause, evidence) = if user_stopped {
                    ("user_abort", "user_abort")
                } else {
                    ("server_restart", "system_recovery")
                };
                settlement_map.insert("cause".into(), json!(cause));
                settlement_map.insert("evidence".into(), json!(evidence));
                // On an uncapped interrupted Turn, `usageComplete: false` only
                // records honest mid-stream estimated partial telemetry (e.g. a
                // planned restart or Stop interrupting an in-flight reasoning
                // stream before provider usage arrived); it is NOT a billing
                // refusal. Only finite-limit (`executionLimits`) runs or
                // explicit non-budget `execution_token_usage_unknown` errors
                // stand down to `regenerate` alone.
                let usage_unconfirmed = (bounded_execution && summary["usageComplete"] == false)
                    || tofu_contracts::turn_settlement_resume::is_usage_unconfirmed_error(
                        &attempt_error,
                    );
                let checkpoint_available = summary
                    .get("checkpointCommitted")
                    .and_then(Value::as_bool)
                    .unwrap_or(checkpoint_committed);
                let plain_rounds: Vec<Value> = guard
                    .tool_rounds
                    .iter()
                    .map(SharedValue::to_value)
                    .collect();
                let options =
                    tofu_contracts::turn_settlement_resume::build_terminal_resume_options_from_rounds(
                        "interrupted",
                        !guard.content.is_empty(),
                        !guard.thinking.is_empty(),
                        &plain_rounds,
                        !user_stopped,
                        usage_unconfirmed,
                        checkpoint_available,
                        false,
                    );
                settlement_map.insert("resumeOptions".into(), Value::Array(options));
            } else if status == "failed" {
                // Delegate to the single canonical resume-options authority:
                // when `settle_failed` (or an earlier completed tool round)
                // committed a durable checkpoint and the Turn produced
                // replayable progress with confirmed usage, offer in-place
                // `continue` / `checkpoint_resume` ahead of `regenerate`.
                // Unproduced or non-checkpointed failures fall cleanly to
                // `regenerate` alone without fabricating a checkpoint.
                let usage_unconfirmed = summary["usageComplete"] == false
                    || tofu_contracts::turn_settlement_resume::is_usage_unconfirmed_error(
                        &attempt_error,
                    );
                let non_resumable_budget =
                    attempt_error.get("kind").and_then(Value::as_str) == Some("budget_exceeded");
                let checkpoint_available = !non_resumable_budget
                    && summary
                        .get("checkpointCommitted")
                        .and_then(Value::as_bool)
                        .unwrap_or(checkpoint_committed);
                let has_resumable_thinking = !guard.thinking.is_empty() && guard.usage.rounds > 0;
                let plain_rounds: Vec<Value> = guard
                    .tool_rounds
                    .iter()
                    .map(SharedValue::to_value)
                    .collect();
                let options =
                    tofu_contracts::turn_settlement_resume::build_terminal_resume_options_from_rounds(
                        "failed",
                        !guard.content.is_empty(),
                        has_resumable_thinking,
                        &plain_rounds,
                        false,
                        usage_unconfirmed,
                        checkpoint_available,
                        false,
                    );
                settlement_map.insert("resumeOptions".into(), Value::Array(options));
            }
            (
                status.to_owned(),
                "terminal_settlement".to_owned(),
                settlement_map,
            )
        } else {
            (
                "running".to_owned(),
                "projection_updated".to_owned(),
                Map::new(),
            )
        };
        let mut event_payload = Map::new();
        event_payload.insert("updateKind".into(), event["type"].clone());
        if let Some(ref block_id) = bg_command_block_id {
            event_payload.insert(
                "backgroundCommandBlockId".to_owned(),
                Value::String(block_id.clone()),
            );
        }
        if let Some(phase_value) = derive_live_phase_for_event(
            event_type_str,
            Some(event),
            terminal.is_some(),
            &guard.tool_rounds,
            effective_model.as_deref(),
        ) {
            event_payload.insert("phase".into(), phase_value);
        }
        guard.projection_initialized = true;
        Ok(PreparedTurnEvent {
            projection,
            patch_operations: None,
            segments_stable: false,
            base_revision,
            status,
            settlement,
            error: attempt_error,
            event_type,
            event_payload,
            sequence: seq,
            now_ms: now_unix_ms(),
        })
    }

    pub fn current_sequence_and_revision(&self) -> (u64, u64) {
        let _guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (
            self.next_sequence.load(Ordering::SeqCst),
            self.next_revision.load(Ordering::SeqCst),
        )
    }
}

impl StorageProjection for LiveProjection {
    fn sync_revision(&self, revision: u64) {
        let mut guard_lock = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.next_revision.store(revision, Ordering::SeqCst);
        let guard = &mut *guard_lock;
        guard.projection_initialized = false;
        guard.delta_touched_text = false;
    }

    fn committed_presentation(&self) -> Option<(String, String)> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Some((guard.content.clone(), guard.thinking.clone()))
    }

    fn record_checkpoint_committed(&self) {
        self.checkpoint_committed.store(true, Ordering::Release);
    }

    fn prepare(
        &self,
        identity: &StorageIdentity,
        event: &Value,
        terminal: Option<&Value>,
    ) -> Result<PreparedTurnEvent, StoreError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut seq = self.next_sequence.load(Ordering::SeqCst);
        let mut rev = self.next_revision.load(Ordering::SeqCst);
        let prepared = Self::apply_event(
            self.planner,
            self.bounded_execution,
            self.checkpoint_committed.load(Ordering::Acquire),
            &mut guard,
            &mut seq,
            &mut rev,
            identity,
            event,
            terminal,
        )?;
        self.next_sequence.store(seq, Ordering::SeqCst);
        self.next_revision.store(rev, Ordering::SeqCst);
        Ok(prepared)
    }

    fn prepare_staged(
        &self,
        identity: &StorageIdentity,
        events: &[&Value],
        terminal: Option<&Value>,
    ) -> Result<
        (
            Vec<PreparedTurnEvent>,
            Option<Box<dyn std::any::Any + Send>>,
        ),
        StoreError,
    > {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut seq = self.next_sequence.load(Ordering::SeqCst);
        let mut rev = self.next_revision.load(Ordering::SeqCst);
        if terminal.is_none()
            && guard.projection_initialized
            && events.iter().all(|event| is_fast_text_or_noop_event(event))
        {
            let mut appended_content = String::new();
            let mut appended_thinking = String::new();
            let mut timing = guard.timing.clone();
            let timing_model = guard
                .usage
                .last_model
                .clone()
                .or_else(|| guard.model.clone());
            let mut prepared = Vec::with_capacity(events.len());
            for event in events {
                let event_type_str = event.get("type").and_then(Value::as_str);
                let event_offset_ms = guard.started_instant.elapsed().as_millis() as u64;
                timing.observe(
                    event_offset_ms,
                    event_type_str,
                    event,
                    timing_model.as_deref(),
                );
                let (event_seq, base_revision) = take_seq_rev(&mut seq, &mut rev);
                if event_type_str == Some("delta") {
                    let content_chunk = event.get("content").and_then(Value::as_str).unwrap_or("");
                    let thinking_chunk =
                        event.get("thinking").and_then(Value::as_str).unwrap_or("");
                    let mut ops = Vec::with_capacity(2);
                    if !content_chunk.is_empty() {
                        appended_content.push_str(content_chunk);
                        ops.push(json!({
                            "op": "append_text",
                            "path": ["content"],
                            "value": content_chunk,
                        }));
                    }
                    if !thinking_chunk.is_empty() {
                        appended_thinking.push_str(thinking_chunk);
                        ops.push(json!({
                            "op": "append_text",
                            "path": ["thinking"],
                            "value": thinking_chunk,
                        }));
                    }
                    prepared.push(PreparedTurnEvent {
                        projection: Map::new(),
                        patch_operations: Some(ops),
                        segments_stable: false,
                        base_revision,
                        status: "running".to_owned(),
                        settlement: Map::new(),
                        error: Value::Null,
                        event_type: "projection_updated".to_owned(),
                        event_payload: Map::from_iter([
                            ("updateKind".to_owned(), event["type"].clone()),
                            ("phase".to_owned(), Value::Null),
                        ]),
                        sequence: event_seq,
                        now_ms: now_unix_ms(),
                    });
                } else {
                    let mut event_payload = Map::new();
                    event_payload.insert("updateKind".into(), event["type"].clone());
                    if let Some(phase_value) = derive_live_phase_for_event(
                        event_type_str,
                        Some(event),
                        false,
                        &guard.tool_rounds,
                        guard.active_display_model(),
                    ) {
                        event_payload.insert("phase".into(), phase_value);
                    }
                    prepared.push(PreparedTurnEvent {
                        projection: Map::new(),
                        patch_operations: Some(Vec::new()),
                        segments_stable: false,
                        base_revision,
                        status: "running".to_owned(),
                        settlement: Map::new(),
                        error: Value::Null,
                        event_type: "projection_updated".to_owned(),
                        event_payload,
                        sequence: event_seq,
                        now_ms: now_unix_ms(),
                    });
                }
            }
            let staged: Box<dyn std::any::Any + Send> =
                Box::new(PendingProjectionDelta::TextAndCounters {
                    appended_content,
                    appended_thinking,
                    next_sequence: seq,
                    next_revision: rev,
                    timing: Box::new(timing),
                });
            return Ok((prepared, Some(staged)));
        }
        let mut candidate = guard.clone();
        drop(guard);
        let checkpoint_committed = self.checkpoint_committed.load(Ordering::Acquire);
        let mut prepared = Vec::with_capacity(events.len());
        for event in events {
            prepared.push(Self::apply_event(
                self.planner,
                self.bounded_execution,
                checkpoint_committed,
                &mut candidate,
                &mut seq,
                &mut rev,
                identity,
                event,
                terminal,
            )?);
        }
        let staged: Box<dyn std::any::Any + Send> = Box::new(PendingProjectionDelta::Full {
            accumulator: Box::new(candidate),
            next_sequence: seq,
            next_revision: rev,
        });
        Ok((prepared, Some(staged)))
    }

    fn commit_staged(&self, staged: Box<dyn std::any::Any + Send>, revision_override: Option<u64>) {
        let Ok(delta) = staged.downcast::<PendingProjectionDelta>() else {
            return;
        };
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match *delta {
            PendingProjectionDelta::TextAndCounters {
                appended_content,
                appended_thinking,
                next_sequence,
                next_revision,
                timing,
            } => {
                if !appended_content.is_empty() {
                    guard.content.push_str(&appended_content);
                    guard.delta_touched_text = true;
                }
                if !appended_thinking.is_empty() {
                    guard.thinking.push_str(&appended_thinking);
                    guard.delta_touched_text = true;
                }
                guard.timing = *timing;
                self.next_sequence.store(next_sequence, Ordering::SeqCst);
                if let Some(rev) = revision_override {
                    self.next_revision.store(rev, Ordering::SeqCst);
                    guard.projection_initialized = false;
                    guard.delta_touched_text = false;
                } else {
                    self.next_revision.store(next_revision, Ordering::SeqCst);
                }
            }
            PendingProjectionDelta::Full {
                mut accumulator,
                next_sequence,
                next_revision,
            } => {
                self.next_sequence.store(next_sequence, Ordering::SeqCst);
                if let Some(rev) = revision_override {
                    self.next_revision.store(rev, Ordering::SeqCst);
                    accumulator.projection_initialized = false;
                    accumulator.delta_touched_text = false;
                } else {
                    self.next_revision.store(next_revision, Ordering::SeqCst);
                }
                *guard = *accumulator;
            }
        }
    }
}

fn active_tool_names_for_phase(tool_rounds: &[SharedValue]) -> Vec<String> {
    let mut names = Vec::new();
    for round in tool_rounds {
        let status = round
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if matches!(
            status,
            "done" | "error" | "failed" | "aborted" | "rejected" | "cancelled"
        ) {
            continue;
        }
        if let Some(name) = round
            .get("toolName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            if !names.iter().any(|existing: &String| existing == name) {
                names.push(name.to_owned());
            }
        }
    }
    names
}

fn derive_live_phase_for_event(
    event_type: Option<&str>,
    event: Option<&Value>,
    is_terminal: bool,
    tool_rounds: &[SharedValue],
    model: Option<&str>,
) -> Option<Value> {
    if is_terminal {
        return Some(Value::Null);
    }
    match event_type {
        Some("delta") => Some(Value::Null),
        Some("round_start") => {
            if let Some(m) = model.map(str::trim).filter(|m| !m.is_empty()) {
                Some(json!({"phase": "waiting_model", "model": m}))
            } else {
                Some(json!({"phase": "waiting_model"}))
            }
        }
        Some("retry_reset") => Some(json!({"phase": "retrying"})),
        Some("model_fallback") => {
            let from = event.and_then(|e| non_empty_str(e, "fallbackFrom"));
            let to = event
                .and_then(|e| non_empty_str(e, "fallbackModel"))
                .or_else(|| model.map(str::trim).filter(|m| !m.is_empty()));
            let mut obj = Map::new();
            obj.insert("phase".into(), json!("retrying"));
            if let Some(m) = to {
                obj.insert("model".into(), json!(m));
            }
            if let Some(p) = event.and_then(|e| non_empty_str(e, "toProvider")) {
                obj.insert("providerId".into(), json!(p));
            }
            if let (Some(f), Some(t)) = (from, to) {
                obj.insert("detailKey".into(), json!("activity.model.switched"));
                obj.insert("detailArgs".into(), json!({"from": f, "to": t}));
                obj.insert(
                    "detail".into(),
                    json!(truncate_chars(&format!("Model switched: {f} → {t}"), 180)),
                );
            } else if let Some(reason) = event.and_then(|e| non_empty_str(e, "fallbackReason")) {
                obj.insert("detail".into(), json!(truncate_chars(reason, 400)));
            }
            Some(Value::Object(obj))
        }
        Some("supply_wait") => {
            let mut obj = Map::new();
            obj.insert("phase".into(), json!("retrying"));
            obj.insert("statusCode".into(), json!(429));
            let resuming_model = event
                .and_then(|e| non_empty_str(e, "resumingModel"))
                .or_else(|| model.map(str::trim).filter(|m| !m.is_empty()));
            if let Some(m) = resuming_model {
                obj.insert("model".into(), json!(m));
            }
            if let Some(p) = event.and_then(|e| non_empty_str(e, "resumingProvider")) {
                obj.insert("providerId".into(), json!(p));
            }
            if let Some(detail) = event.and_then(|e| non_empty_str(e, "reason")) {
                obj.insert("detail".into(), json!(detail));
            }
            if let Some(wake_at) = event
                .and_then(|e| e.get("wakeAtMs"))
                .and_then(Value::as_u64)
            {
                obj.insert("wakeAtMs".into(), json!(wake_at));
            }
            if let Some(wait_ms) = event.and_then(|e| e.get("waitMs")).and_then(Value::as_u64) {
                obj.insert("waitMs".into(), json!(wait_ms));
            }
            if let Some(tried) = event
                .and_then(|e| e.get("triedRoutes"))
                .and_then(Value::as_array)
                .map(Vec::len)
            {
                obj.insert("triedCount".into(), json!(tried));
            }
            let mut detail_args = Map::new();
            detail_args.insert("reasonKey".into(), json!("stream.retryReason.rateLimited"));
            if let Some(m) = resuming_model {
                detail_args.insert("model".into(), json!(m));
            }
            obj.insert("detailArgs".into(), Value::Object(detail_args));
            Some(Value::Object(obj))
        }
        Some("tool_start" | "tool_progress" | "tool_result" | "tool_complete") => {
            let tools = active_tool_names_for_phase(tool_rounds);
            if tools.is_empty() {
                Some(Value::Null)
            } else {
                Some(json!({"phase": "tool_exec", "tools": tools}))
            }
        }
        _ => None,
    }
}

fn non_empty_str<'a>(event: &'a Value, key: &str) -> Option<&'a str> {
    event
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

#[derive(Clone, Copy)]
enum RoundTouch {
    Appended(usize),
    Updated(usize),
    Removed(usize),
}

fn set_field_tracked(
    dst: &mut Map<String, Value>,
    key: &'static str,
    val: Value,
    changed: &mut Vec<&'static str>,
) {
    if dst.get(key) != Some(&val) {
        dst.insert(key.to_owned(), val);
        changed.push(key);
    }
}

fn copy_non_null_fields_tracked(
    dst: &mut Map<String, Value>,
    src: &Value,
    keys: &[&'static str],
    changed: &mut Vec<&'static str>,
) {
    for &key in keys {
        if let Some(val) = src.get(key).filter(|v| !v.is_null()) {
            if dst.get(key) != Some(val) {
                dst.insert(key.to_owned(), val.clone());
                changed.push(key);
            }
        }
    }
}

fn copy_missing_non_null_fields_tracked(
    dst: &mut Map<String, Value>,
    src: &Value,
    keys: &[&'static str],
    changed: &mut Vec<&'static str>,
) {
    for &key in keys {
        if !dst.contains_key(key) {
            if let Some(val) = src.get(key).filter(|v| !v.is_null()) {
                dst.insert(key.to_owned(), val.clone());
                changed.push(key);
            }
        }
    }
}

fn push_round_field_ops(ops: &mut Vec<Value>, idx: usize, row: &Value, changed: &[&'static str]) {
    let mut emitted = Vec::<&'static str>::new();
    for &key in changed {
        if emitted.contains(&key) {
            continue;
        }
        emitted.push(key);
        if let Some(val) = row.get(key) {
            ops.push(json!({
                "op": "set",
                "path": ["toolRounds", idx, key],
                "value": val,
            }));
        }
    }
}

fn merge_dedup_string_list(
    dst: &mut Map<String, Value>,
    key: &str,
    incoming: Option<&Value>,
) -> bool {
    let Some(incoming_arr) = incoming.and_then(Value::as_array) else {
        return false;
    };
    let mut merged: Vec<Value> = dst
        .get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut changed = false;
    for item in incoming_arr {
        if !merged.contains(item) {
            merged.push(item.clone());
            changed = true;
        }
    }
    if changed {
        dst.insert(key.to_owned(), Value::Array(merged));
    }
    changed
}

fn json_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn projection_round_is_synthetic(round: &Map<String, Value>) -> bool {
    [
        "_inboxInject",
        "_peerInject",
        "_userSteerInject",
        "_stallNudge",
        "_programSynthetic",
    ]
    .iter()
    .any(|marker| json_truthy(round.get(*marker)))
}

fn projection_round_llm_round(round: &Map<String, Value>) -> Option<Value> {
    let val = round.get("llmRound")?;
    if let Some(n) = val.as_u64() {
        return Some(json!(n));
    }
    if let Some(n) = val.as_i64().filter(|&n| n >= 0) {
        return Some(json!(n));
    }
    None
}

fn projection_round_identity(round: &Map<String, Value>) -> (String, String) {
    let attempt_id = round
        .get("attemptId")
        .or_else(|| round.get("_attemptId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let task_id = round
        .get("taskId")
        .or_else(|| round.get("_taskId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    (attempt_id, task_id)
}

fn round_batch_key(round: &Map<String, Value>, position: usize) -> (String, String) {
    let (attempt_id, task_id) = projection_round_identity(round);
    let scope = if attempt_id.is_empty() {
        task_id
    } else {
        attempt_id
    };
    let llm_round = projection_round_llm_round(round);
    (
        scope,
        llm_round
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("position-{position}")),
    )
}

fn build_segments_for_single_round(
    round: &Map<String, Value>,
    position: usize,
    is_new_batch: bool,
) -> Vec<Value> {
    const MAX_PUBLIC_ROUND_NUMBER: u64 = 9_007_199_254_740_991;
    let mut out = Vec::with_capacity(3);
    let (attempt_id, task_id) = projection_round_identity(round);
    let scope = if attempt_id.is_empty() {
        task_id.clone()
    } else {
        attempt_id.clone()
    };
    let llm_round = projection_round_llm_round(round);
    let suffix = if let Some(lr) = &llm_round {
        if scope.is_empty() {
            format!("llm-{lr}")
        } else {
            format!("attempt-{scope}:llm-{lr}")
        }
    } else if let Some(rn) = round.get("roundNum") {
        if scope.is_empty() {
            format!("round-{rn}")
        } else {
            format!("attempt-{scope}:round-{rn}")
        }
    } else {
        format!("legacy-{position}")
    };

    if is_new_batch {
        for (field, seg_type) in [("thinking", "thinking"), ("assistantContent", "text")] {
            if let Some(text) = round
                .get(field)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let mut seg = json!({
                    "type": seg_type,
                    "text": text,
                    "blockId": format!("{seg_type}:{suffix}"),
                    "deliverable": false,
                    "llmRound": llm_round.clone().unwrap_or(Value::Null),
                });
                if !attempt_id.is_empty() {
                    seg["attemptId"] = json!(attempt_id);
                }
                if !task_id.is_empty() {
                    seg["taskId"] = json!(task_id);
                }
                out.push(seg);
            }
        }
    }

    let mut result = Map::from_iter([(
        "content".to_owned(),
        round.get("toolContent").cloned().unwrap_or(Value::Null),
    )]);
    if let Some(Value::String(st)) = round.get("status") {
        if !st.is_empty() {
            result.insert("status".to_owned(), json!(st));
        }
    }
    if let Some(model_content) = round.get("toolModelContent").filter(|v| !v.is_null()) {
        result.insert("modelContent".to_owned(), model_content.clone());
    }
    let call_id = round
        .get("toolCallId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let mut tool_seg = Map::from_iter([
        ("type".to_owned(), json!("tool_use")),
        (
            "blockId".to_owned(),
            json!(if call_id.is_empty() {
                format!("tool:{suffix}")
            } else {
                format!("tool:{call_id}")
            }),
        ),
        ("id".to_owned(), json!(call_id)),
        (
            "name".to_owned(),
            round.get("toolName").cloned().unwrap_or_else(|| json!("")),
        ),
        (
            "input".to_owned(),
            round.get("toolArgs").cloned().unwrap_or_else(|| json!("")),
        ),
        ("llmRound".to_owned(), llm_round.unwrap_or(Value::Null)),
        ("result".to_owned(), Value::Object(result)),
    ]);
    if let Some(round_number) = round
        .get("roundNum")
        .and_then(Value::as_u64)
        .filter(|number| *number <= MAX_PUBLIC_ROUND_NUMBER)
    {
        tool_seg.insert("roundNum".to_owned(), json!(round_number));
    }
    if !attempt_id.is_empty() {
        tool_seg.insert("attemptId".to_owned(), json!(attempt_id));
    }
    if !task_id.is_empty() {
        tool_seg.insert("taskId".to_owned(), json!(task_id));
    }
    out.push(Value::Object(tool_seg));
    out
}

fn live_content_already_narrated(segments: &[SharedValue], content: &str, status: &str) -> bool {
    if status != "running" || content.trim().is_empty() {
        return false;
    }
    for segment in segments.iter().rev() {
        if segment.get("type").and_then(Value::as_str) == Some("text")
            && !json_truthy(segment.get("terminal"))
            && !json_truthy(segment.get("deliverable"))
        {
            return segment.get("text").and_then(Value::as_str).map(str::trim)
                == Some(content.trim());
        }
    }
    false
}

fn build_terminal_segments(
    tool_segments: &[SharedValue],
    content: &str,
    thinking: &str,
    status: &str,
) -> Vec<SharedValue> {
    let mut out = Vec::with_capacity(2);
    if !thinking.is_empty() {
        out.push(SharedValue::new(json!({
            "type": "thinking",
            "blockId": "thinking:terminal",
            "text": thinking,
            "deliverable": false,
            "terminal": true,
        })));
    }
    if !live_content_already_narrated(tool_segments, content, status) {
        let mut terminal_text = json!({
            "type": "text",
            "blockId": "text:terminal",
            "text": content,
            "deliverable": true,
            "terminal": true,
        });
        if status == "interrupted" {
            terminal_text["resumable"] = Value::Bool(true);
        }
        out.push(SharedValue::new(terminal_text));
    }
    out
}

fn disambiguate_block_ids(segments: &mut [SharedValue]) {
    let mut claimed: HashMap<String, usize> = HashMap::with_capacity(segments.len());
    for seg in segments.iter_mut() {
        let Some(preferred) = seg
            .get("blockId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            continue;
        };
        let occurrence = claimed.entry(preferred.clone()).or_default();
        *occurrence += 1;
        if *occurrence > 1 {
            if let Some(obj) = seg.as_object_mut() {
                obj.insert("blockId".into(), json!(format!("{preferred}~{occurrence}")));
            }
        }
    }
}

/// Mirror `tofu-db`'s `synchronize_terminal_blocks` + `drop_narrated_live_terminal_mirror`
/// on `committed_segments` after a `delta` burst so our pre-patch baseline matches
/// what both `tofu-db` and `tofu-sql-authority` materialize before applying a
/// `projection_segments_stable: true` patch.
fn sync_committed_terminal_segments(
    committed: &mut Vec<SharedValue>,
    content: &str,
    thinking: &str,
) {
    let mut terminal_text_index = (0..committed.len()).rev().find(|&index| {
        committed[index].get("type").and_then(Value::as_str) == Some("text")
            && (json_truthy(committed[index].get("terminal"))
                || json_truthy(committed[index].get("deliverable")))
    });
    if terminal_text_index.is_none()
        && !live_content_already_narrated(committed, content, "running")
    {
        committed.push(SharedValue::new(json!({
            "type": "text",
            "blockId": "text:terminal",
            "text": content,
            "deliverable": true,
            "terminal": true,
        })));
        terminal_text_index = Some(committed.len() - 1);
    }
    if let Some(index) = terminal_text_index {
        if let Some(obj) = committed[index].as_object_mut() {
            obj.insert("text".into(), json!(content));
            obj.insert("deliverable".into(), Value::Bool(true));
            obj.insert("terminal".into(), Value::Bool(true));
            obj.remove("resumable");
        }
    }
    let terminal_thinking_index = (0..committed.len()).rev().find(|&index| {
        committed[index].get("type").and_then(Value::as_str) == Some("thinking")
            && json_truthy(committed[index].get("terminal"))
    });
    if let Some(index) = terminal_thinking_index {
        if let Some(obj) = committed[index].as_object_mut() {
            obj.insert("text".into(), json!(thinking));
        }
    } else if !thinking.is_empty() {
        let thinking_seg = SharedValue::new(json!({
            "type": "thinking",
            "blockId": "thinking:terminal",
            "text": thinking,
            "deliverable": false,
            "terminal": true,
        }));
        match terminal_text_index {
            None => committed.push(thinking_seg),
            Some(index) => committed.insert(index, thinking_seg),
        }
    }
    if live_content_already_narrated(committed, content, "running") {
        committed.retain(|seg| {
            !(seg.get("type").and_then(Value::as_str) == Some("text")
                && (json_truthy(seg.get("terminal")) || json_truthy(seg.get("deliverable"))))
        });
    }
}

/// Diff `before_tail` (`committed_segments[base..]`) against `after_tail`
/// (the replacement slice starting at `base`) without allocating or cloning the
/// unchanged prefix `[..base]`. Returns `false` if the diff exceeded
/// `MAX_INCREMENTAL_SEGMENT_OPS` and the caller must emit a full `segments` set.
fn emit_segments_tail_diff(
    ops: &mut Vec<Value>,
    before_tail: &[SharedValue],
    after_tail: &[SharedValue],
    base: usize,
) -> bool {
    let shared = before_tail.len().min(after_tail.len());
    let mut rel = 0usize;
    while rel < shared && before_tail[rel] == after_tail[rel] {
        rel += 1;
    }
    let mut changed_rel = Vec::new();
    for idx in rel..shared {
        if before_tail[idx] != after_tail[idx] {
            changed_rel.push(idx);
        }
    }
    let tail_op = usize::from(after_tail.len() != before_tail.len());
    if changed_rel.len() + tail_op > MAX_INCREMENTAL_SEGMENT_OPS {
        return false;
    }
    for idx in changed_rel {
        ops.push(json!({
            "op": "set",
            "path": ["segments", base + idx],
            "value": after_tail[idx],
        }));
    }
    if after_tail.len() > before_tail.len() {
        ops.push(json!({
            "op": "append",
            "path": ["segments"],
            "value": &after_tail[before_tail.len()..],
        }));
    } else if after_tail.len() < before_tail.len() {
        ops.push(json!({
            "op": "truncate",
            "path": ["segments"],
            "length": base + after_tail.len(),
        }));
    }
    true
}

fn prev_non_synthetic_batch(rounds: &[SharedValue], before_idx: usize) -> Option<(String, String)> {
    for pos in (0..before_idx).rev() {
        let Some(round) = rounds[pos].as_object() else {
            continue;
        };
        if projection_round_is_synthetic(round) {
            continue;
        }
        return Some(round_batch_key(round, pos));
    }
    None
}

fn apply_incremental_segment_ops(
    guard: &mut ProjectionAccumulator,
    touched: Option<RoundTouch>,
    text_reset: bool,
    ops: &mut Vec<Value>,
) {
    // Fast path A: pure text/thinking reset (`retry_reset` or discard `delta_reset`)
    // with no round mutation — only the trailing terminal segments change in O(1).
    if touched.is_none() && text_reset {
        let k = guard
            .tool_segments
            .len()
            .min(guard.committed_segments.len());
        let terminal_after = build_terminal_segments(
            &guard.tool_segments,
            &guard.content,
            &guard.thinking,
            "running",
        );
        let before_tail = &guard.committed_segments[k..];
        if before_tail != terminal_after.as_slice() {
            let incremental_ok = emit_segments_tail_diff(ops, before_tail, &terminal_after, k);
            guard.committed_segments.truncate(k);
            guard.committed_segments.extend(terminal_after);
            if !incremental_ok {
                ops.push(json!({
                    "op": "set",
                    "path": ["segments"],
                    "value": guard.committed_segments,
                }));
            }
        }
        return;
    }

    // Fast path B: in-place update of an existing round whose segment count and
    // blockIds did not change (covers `tool_progress`, `tool_result`,
    // `tool_complete`, `tool_compacted`, `tool_effect`, `stdin_*`,
    // `human_guidance_request`) — O(1) with zero cloning of other rounds.
    if let Some(RoundTouch::Updated(idx)) = touched {
        if !text_reset && idx < guard.round_seg_spans.len() {
            if let Some(round) = guard.tool_rounds[idx].as_object() {
                if !projection_round_is_synthetic(round) {
                    let prev_batch = prev_non_synthetic_batch(&guard.tool_rounds, idx);
                    let cur_batch = round_batch_key(round, idx);
                    let is_new_batch = prev_batch.as_ref() != Some(&cur_batch);
                    let new_segs = build_segments_for_single_round(round, idx, is_new_batch);
                    let (start, old_len) = guard.round_seg_spans[idx];
                    if new_segs.len() == old_len
                        && start + old_len <= guard.tool_segments.len()
                        && start + old_len <= guard.committed_segments.len()
                    {
                        let same_block_ids = (0..old_len).all(|k| {
                            let existing_id = guard.tool_segments[start + k]
                                .get("blockId")
                                .and_then(Value::as_str);
                            let fresh_id = new_segs[k].get("blockId").and_then(Value::as_str);
                            existing_id == fresh_id
                                || existing_id.zip(fresh_id).is_some_and(|(e, f)| {
                                    e.starts_with(f) && e[f.len()..].starts_with('~')
                                })
                        });
                        if same_block_ids {
                            let mut any_text_narration_changed = false;
                            for (k, mut replacement) in new_segs.into_iter().enumerate() {
                                if let Some(existing_id) =
                                    guard.tool_segments[start + k].get("blockId").cloned()
                                {
                                    if let Some(obj) = replacement.as_object_mut() {
                                        obj.insert("blockId".into(), existing_id);
                                    }
                                }
                                if guard.tool_segments[start + k] != replacement {
                                    if replacement.get("type").and_then(Value::as_str)
                                        == Some("text")
                                    {
                                        any_text_narration_changed = true;
                                    }
                                    ops.push(json!({
                                        "op": "set",
                                        "path": ["segments", start + k],
                                        "value": &replacement,
                                    }));
                                    let shared = SharedValue::new(replacement);
                                    guard.tool_segments[start + k] = shared.clone();
                                    guard.committed_segments[start + k] = shared;
                                }
                            }
                            if any_text_narration_changed {
                                let k = guard
                                    .tool_segments
                                    .len()
                                    .min(guard.committed_segments.len());
                                let terminal_after = build_terminal_segments(
                                    &guard.tool_segments,
                                    &guard.content,
                                    &guard.thinking,
                                    "running",
                                );
                                let before_tail = &guard.committed_segments[k..];
                                if before_tail != terminal_after.as_slice() {
                                    let incremental_ok = emit_segments_tail_diff(
                                        ops,
                                        before_tail,
                                        &terminal_after,
                                        k,
                                    );
                                    guard.committed_segments.truncate(k);
                                    guard.committed_segments.extend(terminal_after);
                                    if !incremental_ok {
                                        ops.push(json!({
                                            "op": "set",
                                            "path": ["segments"],
                                            "value": guard.committed_segments,
                                        }));
                                    }
                                }
                            }
                            return;
                        }
                    }
                }
            }
        }
    }

    // Fast path C: appending a brand-new non-synthetic round at the end
    // (`tool_start`, first `tool_effect`, `stdin_request`, `human_guidance_request`) —
    // O(1) patch touching ONLY the last 1..5 segment slots with zero prefix cloning!
    if let Some(RoundTouch::Appended(idx)) = touched {
        if !text_reset
            && idx == guard.tool_rounds.len().saturating_sub(1)
            && idx == guard.round_seg_spans.len()
            && guard.tool_segments.len() <= guard.committed_segments.len()
        {
            if let Some(round) = guard.tool_rounds[idx].as_object() {
                if !projection_round_is_synthetic(round) {
                    let prev_batch = prev_non_synthetic_batch(&guard.tool_rounds, idx);
                    let cur_batch = round_batch_key(round, idx);
                    let is_new_batch = prev_batch.as_ref() != Some(&cur_batch);
                    let new_segs = build_segments_for_single_round(round, idx, is_new_batch);
                    let has_duplicate_id = new_segs.iter().enumerate().any(|(pos, seg)| {
                        let Some(id) = seg.get("blockId").and_then(Value::as_str) else {
                            return false;
                        };
                        guard.seen_block_ids.contains(id)
                            || new_segs[..pos]
                                .iter()
                                .any(|prev| prev.get("blockId").and_then(Value::as_str) == Some(id))
                    });
                    if !has_duplicate_id {
                        let start = guard.tool_segments.len();
                        let count = new_segs.len();
                        let seen = Arc::make_mut(&mut guard.seen_block_ids);
                        for seg in &new_segs {
                            if let Some(id) = seg.get("blockId").and_then(Value::as_str) {
                                seen.insert(id.to_owned());
                            }
                        }
                        let shared_segs: Vec<SharedValue> =
                            new_segs.into_iter().map(SharedValue::new).collect();
                        guard.tool_segments.extend(shared_segs.iter().cloned());
                        Arc::make_mut(&mut guard.round_seg_spans).push((start, count));
                        let terminal_after = build_terminal_segments(
                            &guard.tool_segments,
                            &guard.content,
                            &guard.thinking,
                            "running",
                        );
                        let mut after_tail = Vec::with_capacity(count + terminal_after.len());
                        after_tail.extend(shared_segs);
                        after_tail.extend(terminal_after);
                        let before_tail = &guard.committed_segments[start..];
                        let incremental_ok =
                            emit_segments_tail_diff(ops, before_tail, &after_tail, start);
                        guard.committed_segments.truncate(start);
                        guard.committed_segments.extend(after_tail);
                        if !incremental_ok {
                            ops.push(json!({
                                "op": "set",
                                "path": ["segments"],
                                "value": guard.committed_segments,
                            }));
                        }
                        return;
                    }
                }
            }
        }
    }

    // General path (rare: non-discard `delta_reset` inserting narration on an
    // earlier batch, discarded `tool_result` removal, or duplicate blockId):
    // rebuild `tool_segments` cleanly and emit a minimal suffix diff.
    let start_hint = match touched {
        Some(RoundTouch::Updated(i) | RoundTouch::Removed(i)) => {
            guard.round_seg_spans.get(i).map_or(0, |&(s, _)| s)
        }
        Some(RoundTouch::Appended(_)) => guard.tool_segments.len(),
        None => guard.tool_segments.len(),
    };
    let (tool_segs, spans, next_committed) = build_projection_segments_with_spans(
        &guard.tool_rounds,
        &guard.content,
        &guard.thinking,
        "running",
    );
    let base = start_hint
        .min(guard.committed_segments.len())
        .min(next_committed.len());
    if !emit_segments_tail_diff(
        ops,
        &guard.committed_segments[base..],
        &next_committed[base..],
        base,
    ) {
        ops.push(json!({
            "op": "set",
            "path": ["segments"],
            "value": next_committed,
        }));
    }
    guard.tool_segments = tool_segs;
    guard.rebuild_seen_block_ids();
    guard.round_seg_spans = Arc::new(spans);
    guard.committed_segments = next_committed;
}

/// Build the canonical ordered `segments` array matching `tofu-db`'s
/// `turn_projection_segments` & `visible_stable_segments` contract so live
/// and terminal full-document projection updates always carry complete,
/// valid `tool_use`, pre-tool narration, and terminal `thinking`/`text` blocks.
fn build_projection_segments_with_spans(
    tool_rounds: &[SharedValue],
    content: &str,
    thinking: &str,
    status: &str,
) -> (Vec<SharedValue>, Vec<(usize, usize)>, Vec<SharedValue>) {
    let mut tool_segments = Vec::new();
    let mut spans = Vec::with_capacity(tool_rounds.len());
    let mut previous_batch: Option<(String, String)> = None;

    for (position, value) in tool_rounds.iter().enumerate() {
        let Some(round) = value.as_object() else {
            spans.push((tool_segments.len(), 0));
            continue;
        };
        if projection_round_is_synthetic(round) {
            spans.push((tool_segments.len(), 0));
            continue;
        }
        let batch = round_batch_key(round, position);
        let is_new_batch = previous_batch.as_ref() != Some(&batch);
        if is_new_batch {
            previous_batch = Some(batch);
        }
        let start = tool_segments.len();
        let segs = build_segments_for_single_round(round, position, is_new_batch);
        let count = segs.len();
        tool_segments.extend(segs.into_iter().map(SharedValue::new));
        spans.push((start, count));
    }

    disambiguate_block_ids(&mut tool_segments);
    let terminal_segments = build_terminal_segments(&tool_segments, content, thinking, status);
    let mut all = Vec::with_capacity(tool_segments.len() + terminal_segments.len());
    all.extend(tool_segments.iter().cloned());
    all.extend(terminal_segments);
    (tool_segments, spans, all)
}

#[cfg(test)]
fn build_projection_segments(
    tool_rounds: &[Value],
    content: &str,
    thinking: &str,
    status: &str,
) -> Vec<Value> {
    let shared: Vec<SharedValue> = tool_rounds.iter().cloned().map(SharedValue::new).collect();
    build_projection_segments_with_spans(&shared, content, thinking, status)
        .2
        .into_iter()
        .map(|v| v.to_value())
        .collect()
}

/// Requeues undelivered committed steers into the durable conversation queue
/// (`queue.enqueue`) so steers pending at abort/error are never silently lost.
pub struct StorageQueueSteerRequeue {
    client: Arc<StorageV2Client>,
    config: Value,
}

impl StorageQueueSteerRequeue {
    pub fn new(client: Arc<StorageV2Client>, config: Value) -> Self {
        Self { client, config }
    }
}

impl SteerRequeue for StorageQueueSteerRequeue {
    fn confirm(&self, _: &StorageIdentity, _: &[Value]) -> Result<(), StoreError> {
        Ok(())
    }

    fn requeue(
        &self,
        identity: &StorageIdentity,
        committed_record: &Value,
        command_id: &str,
    ) -> Result<(), StoreError> {
        let text = committed_record
            .pointer("/author/text")
            .or_else(|| committed_record.get("text"))
            .or_else(|| committed_record.pointer("/previews/0/text"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if text.is_empty() || identity.conversation_id.is_empty() {
            return Ok(());
        }
        let author = committed_record.get("author").and_then(Value::as_object);
        let is_human = author.is_some_and(|a| {
            a.get("actor")
                .or_else(|| a.get("kind"))
                .and_then(Value::as_str)
                .is_none_or(|actor| actor == "human")
        });
        let kind = if is_human { "real" } else { "peer_msg" };
        let digest = {
            let mut hasher = Sha256::new();
            hasher.update(identity.conversation_id.as_bytes());
            hasher.update(b"\n");
            hasher.update(identity.attempt_id.as_bytes());
            hasher.update(b"\n");
            hasher.update(command_id.as_bytes());
            format!("{:x}", hasher.finalize())
        };
        let queue_id = format!("steer-rq-{}", &digest[..32]);
        let now_ms = now_unix_ms();
        let mut message = Map::new();
        message.insert("role".into(), json!("user"));
        message.insert("content".into(), json!(text));
        message.insert("text".into(), json!(text));
        message.insert("timestamp".into(), json!(now_ms));
        message.insert("_msgId".into(), json!(command_id));
        if is_human {
            message.insert("_steerFallback".into(), json!(true));
        } else {
            message.insert("_isVirtualUser".into(), json!(true));
        }
        if let Some(block_id) = committed_record.get("blockId").and_then(Value::as_str) {
            message.insert("_requeuedFromSteer".into(), json!(block_id));
        }
        if let Some(author) = author {
            message.insert("author".into(), Value::Object(author.clone()));
            if let Some(origin) = author.get("origin") {
                message.insert("origin".into(), origin.clone());
            }
        }
        if let Some(images) = committed_record
            .get("images")
            .and_then(Value::as_array)
            .filter(|images| !images.is_empty())
        {
            message.insert("images".into(), Value::Array(images.clone()));
        }
        let mut config_obj = self.config.as_object().cloned().unwrap_or_default();
        super::execute_job::sanitize_queued_turn_config(&mut config_obj, is_human);
        let payload = json!({
            "user_id": identity.owner_user_id,
            "conv_id": identity.conversation_id,
            "queue_id": queue_id,
            "kind": kind,
            "priority": if is_human {
                tofu_contracts::turn_steer::QUEUE_PRIORITY_HUMAN_STEER_FALLBACK
            } else {
                tofu_contracts::turn_steer::QUEUE_PRIORITY_PEER_OR_WAKE
            },
            "message": Value::Object(message),
            "config": Value::Object(config_obj),
            "created_at_ms": now_ms,
        });
        let enqueue_cmd = format!("steer-requeue-enqueue:{}", &digest[..32]);
        self.client
            .command(
                "queue.enqueue",
                payload.as_object(),
                Some(&enqueue_cmd),
                None,
            )
            .map(|_| ())
            .map_err(|err| StoreError {
                code: err.code,
                message: err.message,
                transient: err.retryable,
                not_dispatched: err.request_not_dispatched,
            })
    }
}

/// Offloads oversized tool outputs directly to owner-scoped `subagent_artifact_v1`
/// records readable via `read_artifact`.
pub struct StorageArtifactOffloader {
    pub(super) client: Arc<StorageV2Client>,
    pub(super) owner_user_id: u64,
    pub(super) conversation_id: String,
    pub(super) task_id: String,
    pub(super) attempt_id: String,
    pub(super) seq: AtomicU64,
    pub(super) scratch_dir: Option<PathBuf>,
    pub(super) scratch_dir_resolver: Option<Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>>,
}

impl StorageArtifactOffloader {
    pub fn new(
        client: Arc<StorageV2Client>,
        owner_user_id: u64,
        conversation_id: impl Into<String>,
        task_id: impl Into<String>,
        attempt_id: impl Into<String>,
    ) -> Self {
        Self {
            client,
            owner_user_id,
            conversation_id: conversation_id.into(),
            task_id: task_id.into(),
            attempt_id: attempt_id.into(),
            seq: AtomicU64::new(1),
            scratch_dir: None,
            scratch_dir_resolver: None,
        }
    }

    pub fn with_scratch_dir(mut self, scratch_dir: PathBuf) -> Self {
        self.scratch_dir = Some(scratch_dir);
        self
    }

    pub fn with_lazy_scratch_dir(
        mut self,
        resolver: Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>,
    ) -> Self {
        self.scratch_dir_resolver = Some(resolver);
        self
    }
}

fn artifact_offload_command_id(
    owner_user_id: u64,
    attempt_id: &str,
    artifact_key: &str,
    payload: Map<String, Value>,
) -> (Map<String, Value>, String) {
    let candidate_prefix = format!("artifact-offload:{attempt_id}:{artifact_key}");
    let (payload_out, cmd_id) = super::execute_job::record_put_command_id(
        owner_user_id,
        &candidate_prefix,
        || {
            format!(
                "artifact-offload:{owner_user_id}:{}",
                tofu_bytes_util::sha256_hex(attempt_id.as_bytes())
            )
        },
        Value::Object(payload),
    );
    let payload_map = match payload_out {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    (payload_map, cmd_id)
}

impl ArtifactOffloadPort for StorageArtifactOffloader {
    fn offload_tool_result(
        &self,
        tool_call_id: &str,
        tool_name: &str,
        content: &str,
    ) -> Result<String, String> {
        let idx = self.seq.fetch_add(1, Ordering::Relaxed);
        let content_digest = format!("{:x}", Sha256::digest(content.as_bytes()));
        let identity = json!([self.task_id, tool_name, tool_call_id, idx, content_digest]);
        let artifact_key = format!(
            "tool-{:x}",
            Sha256::digest(serde_json::to_vec(&identity).expect("native tool archive identity"))
        );
        let scoped = !self.conversation_id.is_empty();
        let mut payload = if scoped {
            let mut payload = tofu_contracts::tool_archive_records::request(
                self.owner_user_id,
                &self.conversation_id,
                &artifact_key,
            );
            payload.insert("expected_version".into(), 0.into());
            payload
        } else {
            Map::from_iter([
                ("namespace".into(), ARTIFACT_NAMESPACE.into()),
                ("key".into(), format!("global:{artifact_key}").into()),
            ])
        };
        payload.insert(
            "value".into(),
            json!({
                "key": artifact_key,
                "owner_user_id": self.owner_user_id,
                "conversation_id": self.conversation_id,
                "tool_name": tool_name,
                "tool_call_id": tool_call_id,
                "task_id": self.task_id,
                "content_sha256": content_digest,
                "content": content,
                "tags": ["tool_offload", tool_name],
                "updated_at_ms": now_unix_ms(),
            }),
        );
        let (payload, cmd_id) = artifact_offload_command_id(
            self.owner_user_id,
            &self.attempt_id,
            &artifact_key,
            payload,
        );
        let receipt = self
            .client
            .command("record.put", Some(&payload), Some(&cmd_id), None)
            .map_err(|err| err.message)?;
        if scoped && receipt["version"] != 1 {
            return Err("The tool archive write was not acknowledged".into());
        }
        Ok(artifact_key)
    }

    fn offload_to_scratch_file(
        &self,
        tool_call_id: &str,
        tool_name: &str,
        content: &str,
    ) -> Option<PathBuf> {
        let resolved;
        let dir = if let Some(d) = self.scratch_dir.as_deref() {
            d
        } else {
            resolved = self.scratch_dir_resolver.as_ref().and_then(|f| f())?;
            resolved.as_path()
        };
        super::super::context::ScratchArtifactOffloader::write_scratch_file(
            dir,
            tool_call_id,
            tool_name,
            content,
        )
        .ok()
    }
}

/// Interactive human-approval gate backed by `PendingHumanGateRegistry` and
/// `ActiveTurnRegistry` (`command_control_v1` `guidance_answer`).
pub(super) struct ResidentApprovalGate {
    pub(super) require_tools: HashSet<String>,
    pub(super) owner_user_id: u64,
    pub(super) task_id: String,
    pub(super) registry: Arc<ActiveTurnRegistry>,
    pub(super) human_gates: Arc<PendingHumanGateRegistry>,
}

impl ApprovalGatePort for ResidentApprovalGate {
    fn requires_approval(&self, call: &ToolCall) -> bool {
        self.require_tools.contains("*") || self.require_tools.contains(&call.name)
    }

    fn await_approval(
        &self,
        guidance_id: &str,
        call: &ToolCall,
        cancel: &CancelToken,
    ) -> ApprovalDecision {
        let Some(waiter) = self
            .human_gates
            .open_gate(self.owner_user_id, guidance_id, cancel)
        else {
            return ApprovalDecision::Denied("human guidance ID is already pending".into());
        };
        self.registry.set_status(&self.task_id, "waiting_human");
        let answer = loop {
            if cancel.is_cancelled() {
                break None;
            }
            if let Some(direct) = self
                .registry
                .drain_guidance_answers(&self.task_id)
                .into_iter()
                .next()
            {
                break Some(direct);
            }
            if let Some(ans) = waiter.wait_timeout(Duration::from_millis(50)) {
                break Some(ans);
            }
        };
        self.registry.set_status(&self.task_id, "running");
        match answer {
            None => ApprovalDecision::Cancelled,
            Some(resp) => {
                let norm = resp.trim().to_ascii_lowercase();
                if matches!(
                    norm.as_str(),
                    "approve" | "approved" | "yes" | "y" | "allow" | "ok" | "true"
                ) {
                    ApprovalDecision::Approved
                } else {
                    ApprovalDecision::Denied(format!(
                        "human denied approval for tool {:?}: {}",
                        call.name,
                        resp.trim()
                    ))
                }
            }
        }
    }
}

/// Bridges `StorageV2DurableStore` with live steers enqueued over
/// `command_control_v1` in [`ActiveTurnRegistry`].
pub(super) struct ResidentDurableStore {
    pub(super) inner: StorageV2DurableStore,
    pub(super) registry: Arc<ActiveTurnRegistry>,
    pub(super) task_id: String,
    live_steers: Mutex<Vec<Value>>,
    pub(super) working_view: Option<working_view::WorkingView>,
}

impl ResidentDurableStore {
    pub(super) fn new(
        inner: StorageV2DurableStore,
        registry: Arc<ActiveTurnRegistry>,
        task_id: String,
    ) -> Self {
        Self {
            inner,
            registry,
            task_id,
            live_steers: Mutex::new(Vec::new()),
            working_view: None,
        }
    }
}

impl DurableStore for ResidentDurableStore {
    fn commit_tool_intent(&self, intent: &Value) -> Result<(), StoreError> {
        self.inner.commit_tool_intent(intent)
    }

    fn commit_tool_settlement(&self, settlement: &Value) -> Result<(), StoreError> {
        self.inner.commit_tool_settlement(settlement)
    }

    fn committed_presentation(&self) -> Option<(String, String)> {
        self.inner.committed_presentation()
    }

    fn save_checkpoint(&self, checkpoint: &Value) -> Result<(), StoreError> {
        self.inner.save_checkpoint(checkpoint)
    }

    fn save_compaction_archive(&self, archive: &Value) -> Result<(), StoreError> {
        self.inner.save_compaction_archive(archive)
    }

    fn record_events(&self, events: &[Value]) -> Result<(), StoreError> {
        self.inner.record_events(events)
    }

    fn record_event_sequences(&self, events: &[Value]) -> Result<Option<Vec<u64>>, StoreError> {
        self.inner.record_event_sequences(events)
    }

    fn stage_completed_model_view(
        &self,
        turn_id: &str,
        model: &str,
        content: &str,
        messages: &[std::sync::Arc<Message>],
        compacted: bool,
        applied_scheduled_request: Option<&str>,
    ) {
        if let Some(candidate) = self.working_view.as_ref().and_then(|view| {
            view.candidate(
                messages,
                model,
                compacted,
                applied_scheduled_request,
                turn_id,
                content,
            )
        }) {
            self.inner.stage_model_continuation(candidate);
        }
    }

    fn settle_terminal(&self, terminal: &Value, projection: &Value) -> Result<(), StoreError> {
        self.inner.settle_terminal(terminal, projection)
    }

    fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
        let mut combined = self.inner.take_steers()?;
        let freshly_drained = self.registry.drain_steers(&self.task_id);
        let mut live = self.live_steers.lock().unwrap_or_else(|e| e.into_inner());
        live.extend(freshly_drained);
        let mut seen: HashSet<String> = combined
            .iter()
            .filter_map(|v| v.get("blockId").and_then(Value::as_str).map(str::to_owned))
            .collect();
        for record in live.iter() {
            if let Some(block_id) = record.get("blockId").and_then(Value::as_str) {
                if seen.insert(block_id.to_owned()) {
                    combined.push(record.clone());
                }
            }
        }
        Ok(combined)
    }

    fn read_router_report_steer(
        &self,
        witness: &tofu_contracts::router_report_notice::SteerWitness,
        command: &str,
        preview: &str,
    ) -> Result<Option<String>, StoreError> {
        self.inner
            .read_router_report_steer(witness, command, preview)
    }

    fn confirm_steers(&self, steers: &[Value]) -> Result<(), StoreError> {
        let delivered_ids: HashSet<&str> = steers
            .iter()
            .filter_map(|s| s.get("blockId").and_then(Value::as_str))
            .collect();
        {
            let mut live = self.live_steers.lock().unwrap_or_else(|e| e.into_inner());
            for record in live.iter_mut() {
                if record
                    .get("blockId")
                    .and_then(Value::as_str)
                    .is_some_and(|id| delivered_ids.contains(id))
                {
                    record["deliveryState"] = json!("delivered");
                }
            }
        }
        self.inner.confirm_steers(steers)
    }

    #[allow(private_interfaces)]
    fn take_background_receipts(
        &self,
    ) -> Result<Vec<super::super::tools::command_background_wake::BackgroundReceipt>, StoreError>
    {
        self.inner.take_background_receipts()
    }

    fn confirm_background_receipts(
        &self,
        round: u32,
        deliveries: &[(String, String)],
    ) -> Result<(), StoreError> {
        self.inner.confirm_background_receipts(round, deliveries)
    }

    fn requeue_steers(&self, steers: &[Value]) -> Result<(), StoreError> {
        // Requeue EVERY unconsumed steer that has a committed storage record,
        // even when it was also mirrored into `live_steers` via `notify_steer`
        // (dropping `live_ids` here would silently lose live-notified user steers
        // whenever a turn finishes or aborts before consuming them).
        let committed_ids: HashSet<String> = self
            .inner
            .take_steers()?
            .into_iter()
            .filter_map(|r| r.get("blockId").and_then(Value::as_str).map(str::to_owned))
            .collect();
        let committed_to_requeue: Vec<Value> = steers
            .iter()
            .filter(|s| {
                s.get("blockId")
                    .and_then(Value::as_str)
                    .is_some_and(|id| committed_ids.contains(id))
            })
            .cloned()
            .collect();
        if !committed_to_requeue.is_empty() {
            self.inner.requeue_steers(&committed_to_requeue)?;
        }
        Ok(())
    }
}

pub(super) type ResidentStreamingProvider = ResilientStreamingProvider<Arc<HttpStreamingTransport>>;

pub(super) struct HeartbeatGuard {
    pub(super) done: Arc<(Mutex<bool>, Condvar)>,
    pub(super) _cancel_wake: super::super::cancel::CancelGuard,
    pub(super) thread: Option<JoinHandle<()>>,
}

impl HeartbeatGuard {
    pub(super) fn start(
        client: Arc<StorageV2Client>,
        task_id: String,
        claim: WorkerClaim,
        cancel: CancelToken,
    ) -> Self {
        Self::start_with_shutdown(client, task_id, claim, cancel, None)
    }

    pub(super) fn start_with_shutdown(
        client: Arc<StorageV2Client>,
        task_id: String,
        claim: WorkerClaim,
        cancel: CancelToken,
        shutdown: Option<Arc<AtomicBool>>,
    ) -> Self {
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let wake_done = Arc::clone(&done);
        let cancel_wake = cancel.on_cancel(move || {
            let (lock, cv) = &*wake_done;
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            cv.notify_all();
        });
        let done_clone = Arc::clone(&done);
        let thread = thread::spawn(move || {
            let mut seq: u64 = 1;
            let interval = Duration::from_millis(HEARTBEAT_INTERVAL_MS);
            let (lock, cv) = &*done_clone;
            loop {
                let is_shutdown = || {
                    shutdown
                        .as_ref()
                        .is_some_and(|flag| flag.load(Ordering::SeqCst))
                };
                let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                if *guard || cancel.is_cancelled() {
                    break;
                }
                if is_shutdown() {
                    drop(guard);
                    cancel.cancel("server_shutdown");
                    break;
                }
                let (guard, _) = cv
                    .wait_timeout(guard, interval)
                    .unwrap_or_else(|e| e.into_inner());
                if *guard || cancel.is_cancelled() {
                    break;
                }
                drop(guard);
                if is_shutdown() {
                    cancel.cancel("server_shutdown");
                    break;
                }
                let cmd_id = format!("hb:{}:{}:{seq}", task_id, claim.fencing_token);
                seq += 1;
                match heartbeat_worker_job(
                    &client,
                    &task_id,
                    &claim,
                    now_unix_ms(),
                    WORKER_LEASE_MS,
                    0,
                    &cmd_id,
                ) {
                    Ok(reply) => {
                        if reply.get("ok") == Some(&Value::Bool(false)) {
                            cancel.cancel("worker_lease_lost");
                            break;
                        }
                        if worker_cancellation_requested(&reply["job"]) {
                            cancel.cancel(&attempt_abort_reason(&reply["job"]));
                        }
                    }
                    Err(err) if !err.transient => {
                        cancel.cancel("worker_lease_lost");
                        break;
                    }
                    Err(_) => {}
                }
            }
        });
        Self {
            done,
            _cancel_wake: cancel_wake,
            thread: Some(thread),
        }
    }
}

/// The abort reason of a cancellation a heartbeat reports (`cancelReason`).
///
/// A structured record (`engine::cancel_cause`) renders its machine-readable
/// cause plus the actor that cancelled, e.g.
/// `cancelled (coordinator_cancel) by conversation=conv-a turn=turn-1 tool=cancel_project_work`,
/// so the Coordinator settlement never repeats an opaque sentence. A record
/// written before that contract keeps its prose, and a job that stamped no
/// reason at all still reads as `attempt_stopped_by_user` (a person's Stop).
pub(super) fn attempt_abort_reason(job: &Value) -> String {
    job.get("cancelReason")
        .and_then(Value::as_str)
        .and_then(crate::engine::cancel_cause::abort_reason)
        .unwrap_or_else(|| "attempt_stopped_by_user".to_owned())
}

impl Drop for HeartbeatGuard {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.done;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            *guard = true;
            cv.notify_all();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod attempt_abort_reason_tests {
    use super::*;

    fn structured(cause: &str, note: &str) -> String {
        crate::engine::cancel_cause::CancelRecord::new(
            cause,
            crate::engine::cancel_cause::CancelActor::new(
                "conv-a",
                "turn-1",
                crate::engine::cancel_cause::CANCEL_TOOL,
            ),
            note,
        )
        .encode()
    }

    /// The heartbeat read-back prefers the structured cause and actor, and the
    /// reason it stamps is a registered person-owned stop rather than an
    /// opaque sentence or an unregistered reason.
    #[test]
    fn a_structured_cancel_reason_renders_the_cause_and_actor() {
        let reason = structured(crate::engine::cancel_cause::COORDINATOR_CANCEL, "stop it");
        let job = json!({"status": "running", "cancelReason": reason, "cancelSequence": 2});
        let abort_reason = attempt_abort_reason(&job);
        assert_eq!(abort_reason, reason);
        assert!(
            abort_reason.starts_with(
                "cancelled (coordinator_cancel) by conversation=conv-a turn=turn-1 tool=cancel_project_work"
            ),
            "got {abort_reason}"
        );
        let lookup = crate::engine::abort::abort_cause(&abort_reason);
        assert_eq!(
            lookup.cause.initiator,
            crate::engine::abort::AbortInitiator::Person
        );
        assert!(!lookup.unregistered, "got {abort_reason}");
    }

    /// A legacy row keeps its prose, and an unstamped cancellation keeps the
    /// pre-existing `attempt_stopped_by_user` fallback.
    #[test]
    fn a_legacy_prose_reason_is_passed_through_and_an_unstamped_one_falls_back() {
        let legacy = "cancelled — the stop that is in effect";
        assert_eq!(
            attempt_abort_reason(&json!({"cancelReason": legacy})),
            legacy
        );
        for job in [
            json!({}),
            json!({"cancelReason": ""}),
            json!({"cancelReason": null}),
        ] {
            assert_eq!(attempt_abort_reason(&job), "attempt_stopped_by_user");
        }
    }
}

#[cfg(test)]
mod checkpoint_projection_tests {
    use super::*;

    #[test]
    fn rewound_projection_keeps_the_draft_out_of_the_live_reply() {
        let source = json!([{"attemptId":"source","content":"Abandoned draft"}]);
        let projection = LiveProjection::new(5, 1, String::new(), String::new(), Vec::new())
            .with_recovery_history(
                TurnUsageTotals {
                    input_tokens: 90,
                    ..Default::default()
                },
                source.as_array().unwrap().clone(),
            );
        let identity = StorageIdentity {
            owner_user_id: 1,
            conversation_id: "conv".into(),
            task_id: "task".into(),
            turn_id: "turn".into(),
            attempt_id: "successor".into(),
        };
        let delta = projection
            .prepare(
                &identity,
                &json!({"type":"delta","content":"New answer"}),
                None,
            )
            .unwrap();
        assert_eq!(delta.projection["content"], "New answer");
        assert_eq!(delta.projection["usage"]["inputTokens"], 90);
        assert_eq!(delta.projection["rolledBack"], source);
        let completed = projection
            .prepare(
                &identity,
                &json!({"type":"done","finishReason":"stop"}),
                Some(&json!({"status":"completed"})),
            )
            .unwrap();
        assert_eq!(completed.projection["content"], "New answer");
        assert_eq!(completed.projection["rolledBack"], source);
    }

    #[test]
    fn resumed_projection_accumulates_prior_usage_api_rounds_cost_and_turn_timing_across_attempts()
    {
        // Simulate Attempts 1..4 having completed 2 rounds totaling 150k input / 3k output
        // starting 1 hour before Attempt 5.
        let mut prior_usage = TurnUsageTotals::default();
        prior_usage.record_round(
            1,
            "deepseek-v4.1-flash-1214",
            "R1",
            &json!({
                "prompt_tokens": 70_000,
                "completion_tokens": 1_500,
                "prompt_tokens_details": {"cached_tokens": 60_000},
                "reasoning_tokens": 500,
                "stream_elapsed_ms": 9_000,
                "ttft_ms": 2_100,
                "_dispatch": {
                    "model": "deepseek-v4.1-flash",
                    "provider_id": "opencode_go",
                    "key_tail": "5dok"
                }
            }),
        );
        prior_usage.record_round(
            2,
            "deepseek-v4.1-flash-1214",
            "R2",
            &json!({
                "prompt_tokens": 80_000,
                "completion_tokens": 1_500,
                "prompt_tokens_details": {"cached_tokens": 75_000},
                "reasoning_tokens": 600,
                "stream_elapsed_ms": 11_000,
                "ttft_ms": 1_900,
                "_dispatch": {
                    "model": "deepseek-v4.1-flash",
                    "provider_id": "opencode_go",
                    "key_tail": "5dok"
                }
            }),
        );

        let turn_start_ms: u64 = 1_798_080_143_518; // 10:42:23 AM
        let prior_end_ms: u64 = 1_798_083_980_000;
        let attempt_start_ms: u64 = 1_798_084_102_697; // 11:48:22 AM (~1h06m later)
        let prior_tool_start: u64 = 1_798_080_200_000;
        let prior_tool_end: u64 = 1_798_080_215_000;
        let prior_tool_rounds = vec![json!({
            "toolCallId": "call-prior-1",
            "toolName": "run_command",
            "llmRound": 0,
            "tStart": prior_tool_start,
            "tEnd": prior_tool_end,
            "status": "done",
        })];
        let recovered_timing = RecoveredTimingHistory {
            turn_started_at_ms: Some(turn_start_ms),
            prior_t_end_ms: Some(prior_end_ms),
            prior_admission_wait_ms: 95,
            prior_compaction_ms: 1_200,
            prior_ttft_ms: Some(2_100),
            prior_spans: vec![json!({
                "spanId": "compact-prior",
                "parent": "turn",
                "depth": 1,
                "kind": "compaction",
                "name": "compaction",
                "tStart": 1_798_081_400_000_u64,
                "tEnd": 1_798_081_401_200_u64,
                "status": "done",
                "attrs": {},
            })],
            ..Default::default()
        };
        let attempt_instant = std::time::Instant::now() - std::time::Duration::from_millis(45);
        let projection =
            LiveProjection::new(42, 1, String::new(), String::new(), prior_tool_rounds)
                .with_timing_origin(attempt_start_ms - 50, attempt_start_ms, attempt_instant)
                .with_recovered_timing_history(recovered_timing)
                .with_turn_metadata(
                    Some("deepseek-v4.1-flash-1214".into()),
                    Some("opencode_go".into()),
                    Some("max".into()),
                )
                .with_recovery_history(prior_usage, Vec::new());

        let identity = StorageIdentity {
            owner_user_id: 1,
            conversation_id: "conv-resumed".into(),
            task_id: "conversation-attempt:att-5".into(),
            turn_id: "turn-resumed".into(),
            attempt_id: "att-5".into(),
        };

        // First event of Attempt 5 initializes the projection WITHOUT wiping prior accounting.
        let r_start = projection
            .prepare(
                &identity,
                &json!({"type": "round_start", "roundNum": 1}),
                None,
            )
            .unwrap();
        assert_eq!(r_start.projection["usage"]["rounds"], 2);
        assert_eq!(r_start.projection["usage"]["inputTokens"], 150_000);
        assert_eq!(r_start.projection["apiRounds"].as_array().unwrap().len(), 2);

        // Attempt 5's round 1 becomes Turn round 3 ("R3") and accumulates on top of R1..R2.
        let r_usage = projection
            .prepare(
                &identity,
                &json!({
                    "type": "round_usage",
                    "roundNum": 1,
                    "model": "deepseek-v4.1-flash-1214",
                    "tag": "R1",
                    "usage": {
                        "prompt_tokens": 50_000,
                        "completion_tokens": 1_000,
                        "prompt_tokens_details": {"cached_tokens": 45_000},
                        "reasoning_tokens": 400,
                        "stream_elapsed_ms": 7_000,
                        "ttft_ms": 1_400,
                        "_dispatch": {
                            "model": "deepseek-v4.1-flash",
                            "provider_id": "opencode_go",
                            "key_tail": "5dok"
                        }
                    }
                }),
                None,
            )
            .unwrap();
        assert!(r_usage.patch_operations.is_some());
        let _ = projection
            .prepare(
                &identity,
                &json!({"type": "delta", "content": "Done after restarts."}),
                None,
            )
            .unwrap();
        let _ = projection
            .prepare(
                &identity,
                &json!({"type": "round_end", "roundNum": 1, "reason": "stop"}),
                None,
            )
            .unwrap();
        let completed = projection
            .prepare(
                &identity,
                &json!({"type": "done", "finishReason": "stop"}),
                Some(&json!({"status": "completed"})),
            )
            .unwrap();

        let proj = &completed.projection;
        assert_eq!(proj["usage"]["rounds"], 3);
        assert_eq!(proj["usage"]["inputTokens"], 200_000);
        assert_eq!(proj["usage"]["cacheReadTokens"], 180_000);
        assert_eq!(proj["usage"]["outputTokens"], 4_000);
        assert_eq!(proj["usage"]["thinkingTokens"], 1_500);
        assert_eq!(proj["usage"]["stream_elapsed_ms"], 27_000);
        let api_rounds = proj["apiRounds"].as_array().expect("apiRounds array");
        assert_eq!(api_rounds.len(), 3);
        assert_eq!(api_rounds[0]["round"], 1);
        assert_eq!(api_rounds[1]["round"], 2);
        assert_eq!(api_rounds[2]["round"], 3);
        assert_eq!(api_rounds[2]["tag"], "R3");
        assert_eq!(proj["lastRoundUsage"]["round"], 3);
        assert_eq!(proj["lastRoundUsage"]["tag"], "R3");
        assert_eq!(proj["cost"]["pricingSnapshot"]["rounds"], 3);
        assert_eq!(proj["cost"]["totalInputTokens"], 200_000);
        assert_eq!(proj["cost"]["cacheReadTokens"], 180_000);
        assert_eq!(proj["cost"]["outputTokens"], 4_000);

        // timingTrace reflects full Turn span (10:42 -> 11:48+) and honestly marks cross-domain clock.
        let trace = &proj["timingTrace"];
        assert_eq!(trace["taskId"], "conversation-attempt:att-5");
        assert_eq!(trace["clockSource"], "mixed");
        assert_eq!(trace["coverage"], "partial");
        assert_eq!(trace["coverageReason"], "clock-domain-change");
        assert_eq!(trace["tStart"], turn_start_ms);
        let t_end = trace["tEnd"].as_u64().unwrap();
        let total_ms = trace["totalMs"].as_u64().unwrap();
        assert_eq!(t_end - turn_start_ms, total_ms);
        assert!(
            total_ms >= attempt_start_ms - turn_start_ms,
            "totalMs must include prior attempts' elapsed time: {total_ms}"
        );
        assert_eq!(trace["summary"]["llmMs"], 27_000);
        assert_eq!(trace["summary"]["toolMs"], 15_000);
        assert_eq!(trace["summary"]["compactionMs"], 1_200);
        assert_eq!(trace["summary"]["ttftMs"], 2_100);
        assert_eq!(trace["summary"]["admissionWaitMs"], 95);
        let s = &trace["summary"];
        let bucket_sum = s["llmMs"].as_u64().unwrap()
            + s["toolMs"].as_u64().unwrap()
            + s["waitMs"].as_u64().unwrap()
            + s["compactionMs"].as_u64().unwrap()
            + s["approvalWaitMs"].as_u64().unwrap()
            + s["orchestrationMs"].as_u64().unwrap()
            + s["unattributedMs"].as_u64().unwrap();
        assert_eq!(
            bucket_sum, total_ms,
            "summary buckets must conserve totalMs"
        );

        let spans = trace["spans"].as_array().unwrap();
        assert!(spans.iter().any(|sp| sp["spanId"] == "compact-prior"));
        assert!(spans.iter().any(|sp| sp["spanId"] == "round-3"));
        let prior_tool_span = spans
            .iter()
            .find(|sp| sp["spanId"] == "tool-0")
            .expect("prior tool span preserved");
        assert_eq!(prior_tool_span["tStart"], prior_tool_start);
        assert_eq!(prior_tool_span["tEnd"], prior_tool_end);
        assert_eq!(prior_tool_span["parent"], "turn");
        let gaps = trace["gaps"]
            .as_array()
            .expect("inter-attempt gap recorded");
        assert_eq!(gaps[0]["tStart"], prior_end_ms);
        assert_eq!(gaps[0]["tEnd"], attempt_start_ms);
    }

    #[test]
    fn live_projection_emits_append_text_patches_after_initialization() {
        let projection = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new());
        let identity = StorageIdentity {
            owner_user_id: 1,
            conversation_id: "conv".into(),
            task_id: "task".into(),
            turn_id: "turn".into(),
            attempt_id: "att".into(),
        };
        let first = projection
            .prepare(
                &identity,
                &json!({"type": "delta", "content": "Hello"}),
                None,
            )
            .unwrap();
        assert!(first.patch_operations.is_none());
        assert_eq!(first.projection["content"], "Hello");

        let second = projection
            .prepare(
                &identity,
                &json!({"type": "delta", "content": " world", "thinking": "step1"}),
                None,
            )
            .unwrap();
        let ops = second
            .patch_operations
            .expect("second delta should use incremental append_text");
        assert!(second.projection.is_empty());
        assert_eq!(second.event_payload.get("phase"), Some(&Value::Null));
        assert_eq!(
            ops,
            vec![
                json!({"op": "append_text", "path": ["content"], "value": " world"}),
                json!({"op": "append_text", "path": ["thinking"], "value": "step1"}),
            ]
        );

        let waiting = projection
            .prepare(
                &identity,
                &json!({"type": "round_start", "roundNum": 1}),
                None,
            )
            .unwrap();
        assert_eq!(
            waiting.event_payload.get("phase"),
            Some(&json!({"phase": "waiting_model"}))
        );

        let completed = projection
            .prepare(
                &identity,
                &json!({"type": "done", "finishReason": "stop"}),
                Some(&json!({"status": "completed"})),
            )
            .unwrap();
        assert!(completed.patch_operations.is_none());
        assert_eq!(completed.event_payload.get("phase"), Some(&Value::Null));
        assert_eq!(completed.projection["content"], "Hello world");
        assert_eq!(completed.projection["thinking"], "step1");
    }

    #[test]
    fn live_projection_builds_multi_round_background_command_injects_and_preserves_resumed() {
        let prior_block = json!({
            "blockId": "injection:background-command:prior",
            "round": 1,
            "count": 1,
            "previews": [{
                "queueId": "background:bg_0",
                "commandId": "bg_0",
                "text": "prior",
                "backgroundCommand": {"commandId": "bg_0", "status": "completed"}
            }]
        });
        let projection = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new())
            .with_initial_background_command_injects(vec![prior_block.clone()]);
        let identity = StorageIdentity {
            owner_user_id: 1,
            conversation_id: "conv".into(),
            task_id: "task".into(),
            turn_id: "turn".into(),
            attempt_id: "att".into(),
        };
        let first = projection
            .prepare(
                &identity,
                &json!({"type": "delta", "content": "Hello"}),
                None,
            )
            .unwrap();
        assert_eq!(
            first.projection["_bgCommandInjects"],
            json!([prior_block.clone()])
        );

        let ev_r2 = json!({
            "type": "background_command_inject",
            "roundNum": 2,
            "count": 1,
            "previews": [{
                "queueId": "background:bg_x",
                "commandId": "bg_x",
                "text": "exit_code=0\nok",
                "backgroundCommand": {"commandId": "bg_x", "status": "completed"}
            }]
        });
        let expected_r2 = tofu_core_utils::turn_contracts::background_command_injection_record(
            ev_r2.as_object().unwrap(),
            &identity.attempt_id,
        )
        .unwrap();
        let inject_r2 = projection.prepare(&identity, &ev_r2, None).unwrap();
        let ops_r2 = inject_r2
            .patch_operations
            .expect("inject should use an incremental patch");
        assert!(
            ops_r2.contains(&json!({
                "op": "set",
                "path": ["_bgCommandInjects"],
                "value": [prior_block.clone(), expected_r2.clone()]
            })),
            "round-2 inject patch must preserve prior and append canonical block: {ops_r2:?}"
        );
        assert_eq!(
            inject_r2.event_payload.get("backgroundCommandBlockId"),
            Some(&expected_r2["blockId"]),
            "inject event must carry its own canonical blockId for atomic ACK"
        );

        let ev_r5 = json!({
            "type": "background_command_inject",
            "roundNum": 5,
            "count": 1,
            "previews": [{
                "queueId": "background:bg_y",
                "commandId": "bg_y",
                "text": "exit_code=0\ny",
                "backgroundCommand": {"commandId": "bg_y", "status": "completed"}
            }]
        });
        let expected_r5 = tofu_core_utils::turn_contracts::background_command_injection_record(
            ev_r5.as_object().unwrap(),
            &identity.attempt_id,
        )
        .unwrap();
        assert_ne!(expected_r2["blockId"], expected_r5["blockId"]);
        let inject_r5 = projection.prepare(&identity, &ev_r5, None).unwrap();
        assert_eq!(
            inject_r5.event_payload.get("backgroundCommandBlockId"),
            Some(&expected_r5["blockId"]),
            "each inject round must carry its own distinct blockId"
        );

        // Uninitialized full-projection path (first event is `background_command_inject`)
        // must also build `_bgCommandInjects` and carry its `backgroundCommandBlockId`.
        let cold = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new());
        let cold_inject = cold.prepare(&identity, &ev_r2, None).unwrap();
        assert!(cold_inject.patch_operations.is_none());
        assert_eq!(
            cold_inject.projection["_bgCommandInjects"],
            json!([expected_r2.clone()])
        );
        assert_eq!(
            cold_inject.event_payload.get("backgroundCommandBlockId"),
            Some(&expected_r2["blockId"])
        );

        // Terminal full projection retains all committed blocks in order.
        let completed = projection
            .prepare(
                &identity,
                &json!({"type": "done", "finishReason": "stop"}),
                Some(&json!({"status": "completed"})),
            )
            .unwrap();
        assert_eq!(
            completed.projection["_bgCommandInjects"],
            json!([prior_block, expected_r2, expected_r5])
        );
    }

    #[test]
    fn live_projection_persists_non_budget_terminal_error_details() {
        let projection = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new());
        let identity = StorageIdentity {
            owner_user_id: 1,
            conversation_id: "conv".into(),
            task_id: "task".into(),
            turn_id: "turn".into(),
            attempt_id: "att".into(),
        };
        let failed = projection
            .prepare(
                &identity,
                &json!({
                    "type": "done",
                    "finishReason": "error",
                    "error": {
                        "kind": "internal",
                        "detail": "ReasoningContractError: unsupported_reasoning"
                    }
                }),
                Some(&json!({"status": "error", "finishReason": "error"})),
            )
            .unwrap();
        assert_eq!(failed.status, "failed");
        assert_eq!(failed.error["kind"], "internal");
        assert_eq!(failed.error["code"], "internal");
        assert_eq!(
            failed.error["message"],
            "ReasoningContractError: unsupported_reasoning"
        );
        assert_eq!(
            failed.error["detail"],
            "ReasoningContractError: unsupported_reasoning"
        );
        assert_eq!(failed.error["retryable"], false);
        assert_eq!(failed.settlement.get("error"), Some(&failed.error));

        let budget_proj = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new());
        let budget_failed = budget_proj
            .prepare(
                &identity,
                &json!({
                    "type": "done",
                    "finishReason": "error",
                    "error": {
                        "kind": "budget_exceeded",
                        "detail": attended_deadline::EXCEEDED
                    }
                }),
                Some(&json!({"status": "error", "finishReason": "error"})),
            )
            .unwrap();
        assert_eq!(
            budget_failed.settlement.get("cause"),
            Some(&json!(attended_deadline::EXCEEDED))
        );
        assert_eq!(budget_failed.error["code"], "budget_exceeded");
        assert_eq!(budget_failed.error["kind"], "budget_exceeded");
        assert_eq!(budget_failed.error["detail"], attended_deadline::EXCEEDED);
    }

    fn apply_patch_op(doc: &mut Value, op: &Value) {
        let kind = op["op"].as_str().expect("patch op");
        let path = op["path"].as_array().expect("patch path");
        if kind == "set" && path.is_empty() {
            *doc = op["value"].clone();
            return;
        }
        let mut cursor = doc;
        for part in &path[..path.len().saturating_sub(1)] {
            if let Some(key) = part.as_str() {
                cursor = cursor
                    .as_object_mut()
                    .expect("object along path")
                    .get_mut(key)
                    .expect("object key along path");
            } else if let Some(idx) = part.as_u64() {
                cursor = cursor
                    .as_array_mut()
                    .expect("array along path")
                    .get_mut(idx as usize)
                    .expect("array index along path");
            } else {
                panic!("unexpected path segment: {part}");
            }
        }
        let last = path.last().expect("non-empty path");
        match kind {
            "set" => {
                let val = op["value"].clone();
                if let Some(key) = last.as_str() {
                    cursor
                        .as_object_mut()
                        .expect("target object")
                        .insert(key.to_owned(), val);
                } else if let Some(idx) = last.as_u64() {
                    cursor.as_array_mut().expect("target array")[idx as usize] = val;
                }
            }
            "remove" => {
                if let Some(key) = last.as_str() {
                    cursor.as_object_mut().expect("target object").remove(key);
                } else if let Some(idx) = last.as_u64() {
                    cursor
                        .as_array_mut()
                        .expect("target array")
                        .remove(idx as usize);
                }
            }
            "append_text" => {
                let suffix = op["value"].as_str().expect("string suffix");
                let target = if let Some(key) = last.as_str() {
                    cursor
                        .as_object_mut()
                        .expect("target object")
                        .get_mut(key)
                        .expect("existing string key")
                } else {
                    let idx = last.as_u64().expect("array idx") as usize;
                    &mut cursor.as_array_mut().expect("target array")[idx]
                };
                target.as_str().expect("string target");
                if let Value::String(s) = target {
                    s.push_str(suffix);
                }
            }
            "append" => {
                let extra = op["value"].as_array().expect("append array");
                let target = if let Some(key) = last.as_str() {
                    cursor
                        .as_object_mut()
                        .expect("target object")
                        .get_mut(key)
                        .expect("existing array key")
                } else {
                    let idx = last.as_u64().expect("array idx") as usize;
                    &mut cursor.as_array_mut().expect("target array")[idx]
                };
                target
                    .as_array_mut()
                    .expect("target array")
                    .extend(extra.iter().cloned());
            }
            "truncate" => {
                let length = op["length"].as_u64().expect("truncate length") as usize;
                let target = if let Some(key) = last.as_str() {
                    cursor
                        .as_object_mut()
                        .expect("target object")
                        .get_mut(key)
                        .expect("existing array key")
                } else {
                    let idx = last.as_u64().expect("array idx") as usize;
                    &mut cursor.as_array_mut().expect("target array")[idx]
                };
                let arr = target.as_array_mut().expect("target array");
                assert!(length <= arr.len(), "truncate length exceeds array len");
                arr.truncate(length);
            }
            other => panic!("unsupported patch op: {other}"),
        }
    }

    fn apply_prepared_to_doc(doc: &mut Value, prepared: &PreparedTurnEvent) {
        if let Some(ops) = &prepared.patch_operations {
            if prepared.segments_stable {
                // Mirror authority pre-patch normalization (`normalization_for_patch`
                // / `projection_with_stable_segments`) after a text delta burst.
                let content = doc["content"].as_str().unwrap_or("").to_owned();
                let thinking = doc["thinking"].as_str().unwrap_or("").to_owned();
                if let Some(segs) = doc.get_mut("segments").and_then(Value::as_array_mut) {
                    let mut shared: Vec<SharedValue> = std::mem::take(segs)
                        .into_iter()
                        .map(SharedValue::new)
                        .collect();
                    sync_committed_terminal_segments(&mut shared, &content, &thinking);
                    *segs = shared.into_iter().map(|v| v.to_value()).collect();
                }
            }
            for op in ops {
                apply_patch_op(doc, op);
            }
        } else {
            *doc = Value::Object(prepared.projection.clone());
        }
    }

    #[test]
    fn live_projection_folds_readonly_tool_lifecycle_into_one_rich_row() {
        let projection = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new());
        let identity = StorageIdentity {
            owner_user_id: 1,
            conversation_id: "conv".into(),
            task_id: "task-ro".into(),
            turn_id: "turn".into(),
            attempt_id: "att-ro".into(),
        };
        let mut doc = json!({});

        let started = projection
            .prepare(
                &identity,
                &json!({
                    "type": "tool_start",
                    "roundNum": 1,
                    "llmRound": 0,
                    "toolCallId": "call-search-1",
                    "toolName": "search_tools",
                    "query": "Search tools: \"git\"",
                    "toolArgs": "{\"query\":\"git\"}",
                    "status": "searching",
                    "attentionKind": "routine",
                    "source": "native_direct",
                    "tStart": 1000.0
                }),
                None,
            )
            .unwrap();
        apply_prepared_to_doc(&mut doc, &started);
        let rounds = doc["toolRounds"].as_array().unwrap();
        assert_eq!(rounds.len(), 1);
        assert_eq!(rounds[0]["status"], "searching");
        assert_eq!(rounds[0]["query"], "Search tools: \"git\"");
        assert_eq!(rounds[0]["toolArgs"], "{\"query\":\"git\"}");
        assert_eq!(rounds[0]["llmRound"], 0);
        assert_eq!(rounds[0]["taskId"], "task-ro");
        assert_eq!(rounds[0]["attemptId"], "att-ro");

        let patched = projection
            .prepare(
                &identity,
                &json!({
                    "type": "tool_progress",
                    "roundNum": 1,
                    "toolCallId": "call-search-1",
                    "query": "Search tools: \"git status\"",
                    "_repaired": {"label": "Auto-repaired arguments", "detail": "alias:q->query", "patterns": ["alias:q->query"]}
                }),
                None,
            )
            .unwrap();
        assert!(patched.patch_operations.is_some());
        assert!(patched.segments_stable);
        apply_prepared_to_doc(&mut doc, &patched);
        assert_eq!(doc["toolRounds"].as_array().unwrap().len(), 1);
        assert_eq!(
            doc["toolRounds"][0]["query"],
            "Search tools: \"git status\""
        );
        assert_eq!(
            doc["toolRounds"][0]["_repaired"]["label"],
            "Auto-repaired arguments"
        );

        let result_ev = projection
            .prepare(
                &identity,
                &json!({
                    "type": "tool_result",
                    "roundNum": 1,
                    "llmRound": 0,
                    "toolCallId": "call-search-1",
                    "toolName": "search_tools",
                    "query": "Search tools: \"git status\"",
                    "results": [{"type": "tool_catalog_match", "toolName": "git_status"}],
                    "status": "done",
                    "toolSearchTotal": 3,
                    "toolSearchNextCursor": null,
                    "toolSearchFailOpen": false,
                    "tStart": 1000.0,
                    "tEnd": 1050.0
                }),
                None,
            )
            .unwrap();
        assert!(result_ev.patch_operations.is_some());
        assert!(result_ev.segments_stable);
        apply_prepared_to_doc(&mut doc, &result_ev);
        assert_eq!(doc["toolRounds"].as_array().unwrap().len(), 1);
        assert_eq!(doc["toolRounds"][0]["toolSearchTotal"], 3);
        assert_eq!(doc["toolRounds"][0]["toolSearchNextCursor"], Value::Null);

        let completed = projection
            .prepare(
                &identity,
                &json!({
                    "type": "tool_complete",
                    "roundNum": 1,
                    "llmRound": 0,
                    "toolCallId": "call-search-1",
                    "toolName": "search_tools",
                    "toolContent": "{\"items\":[]}",
                    "isError": false,
                    "status": "done",
                    "tStart": 1000.0,
                    "tEnd": 1055.0
                }),
                None,
            )
            .unwrap();
        assert!(completed.patch_operations.is_some());
        assert!(completed.segments_stable);
        apply_prepared_to_doc(&mut doc, &completed);
        let final_rounds = doc["toolRounds"].as_array().unwrap();
        assert_eq!(final_rounds.len(), 1, "must never create duplicate rows");
        assert_eq!(final_rounds[0]["status"], "done");
        assert_eq!(final_rounds[0]["toolArgs"], "{\"query\":\"git\"}");
        assert_eq!(final_rounds[0]["toolSearchTotal"], 3);
        assert_eq!(final_rounds[0]["results"][0]["toolName"], "git_status");
        let segs = doc["segments"].as_array().unwrap();
        assert!(segs
            .iter()
            .any(|s| s["type"] == "tool_use" && s["id"] == "call-search-1"));
        assert_eq!(
            segs,
            &build_projection_segments(final_rounds, "", "", "running")
        );
    }

    #[test]
    fn live_projection_folds_mutating_effect_and_guidance_gates_without_duplication() {
        let projection = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new());
        let identity = StorageIdentity {
            owner_user_id: 1,
            conversation_id: "conv".into(),
            task_id: "task-mut".into(),
            turn_id: "turn".into(),
            attempt_id: "att-mut".into(),
        };
        let mut doc = json!({});

        let started = projection
            .prepare(
                &identity,
                &json!({
                    "type": "tool_start",
                    "roundNum": 1,
                    "llmRound": 0,
                    "toolCallId": "call-cmd-1",
                    "toolName": "run_command",
                    "query": "$ echo hi",
                    "toolArgs": "{\"command\":\"echo hi\"}",
                    "status": "searching"
                }),
                None,
            )
            .unwrap();
        apply_prepared_to_doc(&mut doc, &started);

        let pending = projection
            .prepare(
                &identity,
                &json!({
                    "type": "human_guidance_request",
                    "roundNum": 1,
                    "toolCallId": "call-cmd-1",
                    "guidanceId": "approve:att-mut:1:0",
                    "question": "Approve run_command",
                    "responseType": "choice",
                    "options": [{"id": "approve", "label": "Approve"}]
                }),
                None,
            )
            .unwrap();
        assert!(pending.patch_operations.is_some());
        apply_prepared_to_doc(&mut doc, &pending);
        assert_eq!(doc["toolRounds"].as_array().unwrap().len(), 1);
        assert_eq!(doc["toolRounds"][0]["status"], "pending_approval");
        assert_eq!(doc["toolRounds"][0]["approvalId"], "approve:att-mut:1:0");

        let settled = projection
            .prepare(
                &identity,
                &json!({
                    "type": "tool_effect",
                    "roundNum": 1,
                    "toolCallId": "call-cmd-1",
                    "toolName": "run_command",
                    "executionEffect": {"operationId": "op-1", "state": "returned", "recovery": "reconcile", "scope": "attempt"},
                    "toolContent": "hi\n",
                    "isError": false
                }),
                None,
            )
            .unwrap();
        assert!(settled.patch_operations.is_some());
        apply_prepared_to_doc(&mut doc, &settled);
        assert_eq!(doc["toolRounds"].as_array().unwrap().len(), 1);
        assert_eq!(doc["toolRounds"][0]["query"], "$ echo hi");
        assert_eq!(
            doc["toolRounds"][0]["toolArgs"],
            "{\"command\":\"echo hi\"}"
        );
        assert_eq!(doc["toolRounds"][0]["status"], "done");
        assert_eq!(doc["toolRounds"][0]["toolContent"], "hi\n");

        let ask = projection
            .prepare(
                &identity,
                &json!({
                    "type": "human_guidance_request",
                    "roundNum": 2,
                    "toolCallId": "call-ask-1",
                    "guidanceId": "hg_op2",
                    "question": "Which option?",
                    "responseType": "free_text",
                    "options": []
                }),
                None,
            )
            .unwrap();
        assert!(ask.patch_operations.is_some());
        apply_prepared_to_doc(&mut doc, &ask);
        assert_eq!(doc["toolRounds"].as_array().unwrap().len(), 2);
        assert_eq!(doc["toolRounds"][1]["status"], "awaiting_human");
        assert_eq!(doc["toolRounds"][1]["toolName"], "ask_human");
        assert_eq!(
            doc["segments"].as_array().unwrap(),
            &build_projection_segments(doc["toolRounds"].as_array().unwrap(), "", "", "running")
        );
    }

    #[test]
    fn live_projection_preserves_narration_on_non_discard_reset_and_folds_programs() {
        let projection = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new());
        let identity = StorageIdentity {
            owner_user_id: 1,
            conversation_id: "conv".into(),
            task_id: "task-prog".into(),
            turn_id: "turn".into(),
            attempt_id: "att-prog".into(),
        };
        let mut doc = json!({});

        let d1 = projection
            .prepare(
                &identity,
                &json!({"type": "delta", "content": "Let me inspect the files.", "thinking": "Checking README first."}),
                None,
            )
            .unwrap();
        apply_prepared_to_doc(&mut doc, &d1);
        assert_eq!(projection.current_content(), "Let me inspect the files.");

        let t1 = projection
            .prepare(
                &identity,
                &json!({
                    "type": "tool_start",
                    "roundNum": 1,
                    "llmRound": 0,
                    "toolCallId": "call-exec-1",
                    "toolName": "execute",
                    "query": "Run JavaScript program",
                    "toolArgs": "{\"input\":\"return 1;\"}",
                    "_hiddenToolAdapter": true
                }),
                None,
            )
            .unwrap();
        assert!(t1.patch_operations.is_some());
        apply_prepared_to_doc(&mut doc, &t1);

        let after_reset = projection
            .prepare(
                &identity,
                &json!({"type": "delta_reset", "roundNum": 1, "discard": false, "contentEpoch": 1}),
                None,
            )
            .unwrap();
        assert!(after_reset.patch_operations.is_some());
        apply_prepared_to_doc(&mut doc, &after_reset);
        assert_eq!(projection.current_content(), "");
        assert_eq!(doc["content"], "");
        assert_eq!(doc["thinking"], "");
        assert_eq!(
            doc["toolRounds"][0]["assistantContent"],
            "Let me inspect the files."
        );
        assert_eq!(doc["toolRounds"][0]["thinking"], "Checking README first.");

        let p1 = projection
            .prepare(
                &identity,
                &json!({
                    "type": "program_start",
                    "roundNum": 8_800_000,
                    "llmRound": 0,
                    "programCallId": "call-exec-1",
                    "code": "const x = await tools.invoke('read_file', {path:'a.txt'}); return x;",
                    "childCallIds": [],
                    "childToolNames": [],
                    "limits": {"maxChildCalls": 16},
                    "source": "execute_program",
                    "backend": "local_javascript",
                    "status": "running",
                    "tStart": 2000.0
                }),
                None,
            )
            .unwrap();
        assert!(p1.patch_operations.is_some());
        apply_prepared_to_doc(&mut doc, &p1);
        let p2 = projection
            .prepare(
                &identity,
                &json!({
                    "type": "program_progress",
                    "roundNum": 8_800_000,
                    "llmRound": 0,
                    "programCallId": "call-exec-1",
                    "childCallIds": ["child-1", "child-1", "child-2"],
                    "childToolNames": ["read_file", "read_file"],
                    "source": "execute_program",
                    "backend": "local_javascript",
                    "status": "running"
                }),
                None,
            )
            .unwrap();
        assert!(p2.patch_operations.is_some());
        apply_prepared_to_doc(&mut doc, &p2);
        let finished_prog = projection
            .prepare(
                &identity,
                &json!({
                    "type": "program_output",
                    "roundNum": 8_800_000,
                    "llmRound": 0,
                    "programCallId": "call-exec-1",
                    "result": {"kind": "observation", "reason": "need_review", "data": {"n": 2}},
                    "stats": {"engine": "tofu_ptc_rust", "outcome": "needs_model", "tool_calls": 2},
                    "status": "completed",
                    "childCallIds": ["child-1", "child-2"],
                    "childToolNames": ["read_file"],
                    "source": "execute_program",
                    "backend": "local_javascript",
                    "tStart": 2000.0,
                    "tEnd": 2040.0
                }),
                None,
            )
            .unwrap();
        assert!(finished_prog.patch_operations.is_some());
        apply_prepared_to_doc(&mut doc, &finished_prog);
        let rounds = doc["toolRounds"].as_array().unwrap();
        assert_eq!(
            rounds.len(),
            2,
            "outer execute row + one synthetic program row"
        );
        assert_eq!(rounds[0]["toolCallId"], "call-exec-1");
        assert_eq!(rounds[0]["_hiddenToolAdapter"], true);
        assert_eq!(rounds[1]["_programSynthetic"], true);
        assert_eq!(rounds[1]["_programCallId"], "call-exec-1");
        assert_eq!(rounds[1]["programStatus"], "completed");
        assert_eq!(rounds[1]["status"], "done");
        assert_eq!(rounds[1]["childCallIds"], json!(["child-1", "child-2"]));
        assert_eq!(rounds[1]["childToolNames"], json!(["read_file"]));
        assert_eq!(rounds[1]["programStats"]["outcome"], "needs_model");
        assert_eq!(rounds[1]["programResult"]["kind"], "observation");

        // Orphaned early-announced row is removed cleanly when marked discarded.
        let orphan = projection
            .prepare(
                &identity,
                &json!({
                    "type": "tool_start",
                    "roundNum": 2,
                    "llmRound": 1,
                    "toolCallId": "call-orphan",
                    "toolName": "read_file",
                    "query": "Read orphan.txt",
                    "status": "searching"
                }),
                None,
            )
            .unwrap();
        apply_prepared_to_doc(&mut doc, &orphan);
        let cleaned = projection
            .prepare(
                &identity,
                &json!({
                    "type": "tool_result",
                    "roundNum": 2,
                    "llmRound": 1,
                    "toolCallId": "call-orphan",
                    "toolName": "read_file",
                    "query": "Read orphan.txt",
                    "results": [],
                    "status": "aborted",
                    "_providerAttemptDiscarded": true
                }),
                None,
            )
            .unwrap();
        assert!(cleaned.patch_operations.is_some());
        apply_prepared_to_doc(&mut doc, &cleaned);
        assert_eq!(
            doc["toolRounds"].as_array().unwrap().len(),
            2,
            "discarded early-announced tool_start must be dropped"
        );
        assert_eq!(
            doc["segments"].as_array().unwrap(),
            &build_projection_segments(doc["toolRounds"].as_array().unwrap(), "", "", "running")
        );
    }

    #[test]
    fn live_projection_incremental_patches_stay_o1_and_match_full_assembly() {
        let projection = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new());
        let identity = StorageIdentity {
            owner_user_id: 1,
            conversation_id: "conv-inc".into(),
            task_id: "task-inc".into(),
            turn_id: "turn-inc".into(),
            attempt_id: "att-inc".into(),
        };
        let mut doc = json!({});
        let mut content = String::new();
        let mut thinking = String::new();

        // Event 0 initializes the full projection.
        let init = projection
            .prepare(
                &identity,
                &json!({"type": "round_start", "roundNum": 1}),
                None,
            )
            .unwrap();
        assert!(init.patch_operations.is_none());
        apply_prepared_to_doc(&mut doc, &init);

        // No-op lifecycle events emit empty patch_operations (O(1) witness fast path).
        for ev in [
            json!({"type": "round_end", "roundNum": 1}),
            json!({"type": "round_start", "roundNum": 2}),
            json!({"type": "compaction", "roundNum": 2}),
            json!({"type": "compaction_done", "roundNum": 2}),
        ] {
            let prep = projection.prepare(&identity, &ev, None).unwrap();
            assert_eq!(prep.patch_operations, Some(Vec::new()));
            assert!(!prep.segments_stable);
            apply_prepared_to_doc(&mut doc, &prep);
        }

        // Streaming delta -> narrated tool_start -> delta_reset -> 20 tool rounds.
        let d = projection
            .prepare(
                &identity,
                &json!({"type": "delta", "content": "Inspecting workspace.", "thinking": "Plan."}),
                None,
            )
            .unwrap();
        assert!(d.patch_operations.is_some());
        assert!(!d.segments_stable);
        content.push_str("Inspecting workspace.");
        thinking.push_str("Plan.");
        apply_prepared_to_doc(&mut doc, &d);

        for i in 0..20usize {
            let cid = format!("call-{i}");
            let mut start_ev = json!({
                "type": "tool_start",
                "roundNum": (i + 1) as i64,
                "llmRound": (i / 2) as i64,
                "toolCallId": cid,
                "toolName": "read_file",
                "query": format!("Read file {i}"),
                "toolArgs": format!("{{\"path\":\"f{i}.rs\"}}"),
                "status": "searching"
            });
            if i == 0 {
                start_ev["assistantContent"] = json!("Inspecting workspace.");
                start_ev["thinking"] = json!("Plan.");
            }
            let p_start = projection.prepare(&identity, &start_ev, None).unwrap();
            let ops = p_start
                .patch_operations
                .as_ref()
                .expect("incremental patch");
            assert!(p_start.segments_stable);
            assert!(
                ops.len() <= 5,
                "tool_start patch must stay O(1) at round {i}, got {} ops: {ops:?}",
                ops.len()
            );
            apply_prepared_to_doc(&mut doc, &p_start);
            assert_eq!(
                doc["segments"].as_array().unwrap(),
                &build_projection_segments(
                    doc["toolRounds"].as_array().unwrap(),
                    &content,
                    &thinking,
                    "running"
                ),
                "segments mismatch after tool_start {i}"
            );

            if i == 0 {
                let p_reset = projection
                    .prepare(
                        &identity,
                        &json!({"type": "delta_reset", "roundNum": 1, "discard": false}),
                        None,
                    )
                    .unwrap();
                assert!(p_reset.patch_operations.is_some());
                assert!(p_reset.segments_stable);
                content.clear();
                thinking.clear();
                apply_prepared_to_doc(&mut doc, &p_reset);
                assert_eq!(
                    doc["segments"].as_array().unwrap(),
                    &build_projection_segments(
                        doc["toolRounds"].as_array().unwrap(),
                        &content,
                        &thinking,
                        "running"
                    ),
                    "segments mismatch after delta_reset"
                );
            }

            let p_done = projection
                .prepare(
                    &identity,
                    &json!({
                        "type": "tool_complete",
                        "roundNum": (i + 1) as i64,
                        "llmRound": (i / 2) as i64,
                        "toolCallId": format!("call-{i}"),
                        "toolName": "read_file",
                        "toolContent": format!("body-{i}"),
                        "isError": false,
                        "status": "done"
                    }),
                    None,
                )
                .unwrap();
            let done_ops = p_done.patch_operations.as_ref().expect("incremental patch");
            assert!(p_done.segments_stable);
            assert!(
                done_ops.len() <= 6,
                "tool_complete patch must stay O(1) at round {i}, got {} ops: {done_ops:?}",
                done_ops.len()
            );
            apply_prepared_to_doc(&mut doc, &p_done);
            assert_eq!(
                doc["segments"].as_array().unwrap(),
                &build_projection_segments(
                    doc["toolRounds"].as_array().unwrap(),
                    &content,
                    &thinking,
                    "running"
                ),
                "segments mismatch after tool_complete {i}"
            );
        }

        // `round_usage` updates top-level accounting fields (`usage`,
        // `lastRoundUsage`, `apiRounds`, `cost`, `model`) via `set` ops.
        let p_usage = projection
            .prepare(
                &identity,
                &json!({
                    "type": "round_usage",
                    "roundNum": 1,
                    "model": "gpt-4.1",
                    "tag": "R1",
                    "usage": {"prompt_tokens": 100, "completion_tokens": 25}
                }),
                None,
            )
            .unwrap();
        assert!(p_usage
            .patch_operations
            .as_ref()
            .is_some_and(|ops| !ops.is_empty()));
        assert!(p_usage.segments_stable);
        apply_prepared_to_doc(&mut doc, &p_usage);
        assert_eq!(doc["usage"]["inputTokens"], 100);
        assert_eq!(doc["usage"]["outputTokens"], 25);
        assert_eq!(doc["usage"]["prompt_tokens"], 100);
        assert_eq!(doc["usage"]["completion_tokens"], 25);
        assert_eq!(doc["lastRoundUsage"]["tokensIn"], 100);
        assert_eq!(doc["lastRoundUsage"]["model"], "gpt-4.1");
        assert_eq!(doc["model"], "gpt-4.1");
        assert!(doc["cost"]["costCny"].as_f64().unwrap_or(0.0) > 0.0);
        assert_eq!(doc["apiRounds"].as_array().map(Vec::len), Some(1));

        // `retry_reset` after a delta clears content/thinking & updates terminal segments in O(1).
        let d2 = projection
            .prepare(
                &identity,
                &json!({"type": "delta", "content": "partial", "thinking": "scratch"}),
                None,
            )
            .unwrap();
        apply_prepared_to_doc(&mut doc, &d2);
        let rr = projection
            .prepare(&identity, &json!({"type": "retry_reset"}), None)
            .unwrap();
        assert!(rr.patch_operations.is_some());
        assert!(rr.segments_stable);
        apply_prepared_to_doc(&mut doc, &rr);
        assert_eq!(doc["content"], "");
        assert_eq!(doc["thinking"], "");
        assert_eq!(
            doc["segments"].as_array().unwrap(),
            &build_projection_segments(doc["toolRounds"].as_array().unwrap(), "", "", "running")
        );
    }

    #[test]
    fn live_projection_projects_supply_wait_without_clearing_streamed_text() {
        let projection = LiveProjection::new(1, 1, String::new(), String::new(), Vec::new());
        let identity = StorageIdentity {
            owner_user_id: 1,
            conversation_id: "conv-sw".into(),
            task_id: "task-sw".into(),
            turn_id: "turn-sw".into(),
            attempt_id: "att-sw".into(),
        };
        let mut doc = json!({});

        let init = projection
            .prepare(
                &identity,
                &json!({"type": "round_start", "roundNum": 1}),
                None,
            )
            .unwrap();
        apply_prepared_to_doc(&mut doc, &init);

        let d1 = projection
            .prepare(
                &identity,
                &json!({"type": "delta", "content": "Partial reply preserved."}),
                None,
            )
            .unwrap();
        apply_prepared_to_doc(&mut doc, &d1);

        let sw = projection
            .prepare(
                &identity,
                &json!({
                    "type": "supply_wait",
                    "reason": "Waiting 15s for gpt-5.4 rate limit recovery",
                    "waitMs": 15_000,
                    "wakeAtMs": 1_900_000_015_000_u64,
                    "resumingModel": "gpt-5.4",
                    "resumingProvider": "openai",
                    "triedRoutes": ["openai:gpt-5.4", "openrouter:gpt-5.4"]
                }),
                None,
            )
            .unwrap();
        apply_prepared_to_doc(&mut doc, &sw);
        // Must preserve streamed content and emit rich livePhase metadata.
        assert_eq!(doc["content"], "Partial reply preserved.");
        assert_eq!(sw.event_payload["updateKind"], "supply_wait");
        let phase = &sw.event_payload["phase"];
        assert_eq!(phase["phase"], "retrying");
        assert_eq!(phase["statusCode"], 429);
        assert_eq!(phase["model"], "gpt-5.4");
        assert_eq!(phase["providerId"], "openai");
        assert_eq!(phase["waitMs"], 15_000);
        assert_eq!(phase["wakeAtMs"], 1_900_000_015_000_u64);
        assert_eq!(phase["triedCount"], 2);
        assert_eq!(
            phase["detailArgs"]["reasonKey"],
            "stream.retryReason.rateLimited"
        );

        // Next delta clears the retrying livePhase.
        let d2 = projection
            .prepare(
                &identity,
                &json!({"type": "delta", "content": " Continued cleanly."}),
                None,
            )
            .unwrap();
        apply_prepared_to_doc(&mut doc, &d2);
        assert_eq!(
            doc["content"],
            "Partial reply preserved. Continued cleanly."
        );
        assert_eq!(d2.event_payload["phase"], Value::Null);
    }

    #[test]
    fn build_projection_segments_stamps_task_id_and_attempt_id_on_round_prose() {
        let rounds = vec![json!({
            "roundNum": 1,
            "llmRound": 0,
            "toolCallId": "call-1",
            "toolName": "read_file",
            "toolArgs": "{\"path\":\"a.txt\"}",
            "attemptId": "att-42",
            "taskId": "task-42",
            "thinking": "Inspect a.txt first.",
            "assistantContent": "Reading a.txt now.",
            "status": "done",
            "toolContent": "hello",
        })];
        let segments =
            build_projection_segments(&rounds, "Final answer.", "Final thought.", "completed");
        assert_eq!(segments.len(), 5);
        for seg in &segments[..3] {
            assert_eq!(
                seg["attemptId"], "att-42",
                "segment missing attemptId: {seg}"
            );
            assert_eq!(seg["taskId"], "task-42", "segment missing taskId: {seg}");
            assert_eq!(seg["llmRound"], 0);
        }
    }

    #[test]
    fn live_projection_persists_evidence_ledger_from_tool_events_before_prose() {
        let proj = LiveProjection::new(1, 1, String::new(), String::new(), Vec::new());
        let id = StorageIdentity {
            owner_user_id: 1,
            conversation_id: "conv-ev".into(),
            turn_id: "turn-ev".into(),
            attempt_id: "att-ev".into(),
            task_id: "task-ev".into(),
        };
        let ledger = json!({
            "version": 1,
            "sources": [{
                "id": "S1",
                "url": "https://blog.rust-lang.org/2025/02/20/Rust-1.85.0/",
                "domain": "blog.rust-lang.org",
                "title": "Announcing Rust 1.85.0",
                "fetched": true
            }],
            "media": []
        });
        let after_tool = proj
            .prepare(
                &id,
                &json!({
                    "type": "tool_result",
                    "roundNum": 1,
                    "llmRound": 0,
                    "toolCallId": "call-web-1",
                    "toolName": "web_search",
                    "query": "rust 1.85",
                    "results": [{"sourceId": "S1", "title": "Announcing Rust 1.85.0", "url": "https://blog.rust-lang.org/2025/02/20/Rust-1.85.0/"}],
                    "evidenceLedger": ledger,
                    "status": "done"
                }),
                None,
            )
            .unwrap();
        assert_eq!(after_tool.projection["evidenceLedger"], ledger);

        let completed = proj
            .prepare(
                &id,
                &json!({"type": "delta", "content": "Rust 1.85 stabilized async closures [S1]."}),
                Some(&json!({"status": "completed"})),
            )
            .unwrap();
        assert_eq!(completed.projection["evidenceLedger"], ledger);
    }

    #[test]
    fn live_projection_records_full_server_monotonic_timing_trace_with_ttft_spans_and_status_history(
    ) {
        let origin_instant = std::time::Instant::now() - std::time::Duration::from_millis(25);
        let proj = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new())
            .with_timing_origin(1_700_000_000_000, 1_700_000_000_120, origin_instant)
            .with_turn_metadata(Some("gemini-3.8-flash".into()), Some("google".into()), None);
        let id = StorageIdentity {
            owner_user_id: 1,
            conversation_id: "conv-trace".into(),
            task_id: "conversation-attempt:att-trace".into(),
            turn_id: "turn-trace".into(),
            attempt_id: "att-trace".into(),
        };

        let round_start = proj
            .prepare(&id, &json!({"type": "round_start", "roundNum": 1}), None)
            .unwrap();
        assert_eq!(
            round_start.event_payload.get("phase"),
            Some(&json!({"phase": "waiting_model", "model": "gemini-3.8-flash"}))
        );

        let _ = proj
            .prepare(&id, &json!({"type": "delta", "content": "你好"}), None)
            .unwrap();
        let _ = proj
            .prepare(
                &id,
                &json!({
                    "type": "round_usage",
                    "roundNum": 1,
                    "model": "gemini-3.8-flash",
                    "tag": "R1",
                    "usage": {
                        "prompt_tokens": 120,
                        "completion_tokens": 12,
                        "stream_elapsed_ms": 15,
                        "ttft_ms": 9
                    }
                }),
                None,
            )
            .unwrap();
        let _ = proj
            .prepare(&id, &json!({"type": "round_end", "roundNum": 1}), None)
            .unwrap();
        let completed = proj
            .prepare(
                &id,
                &json!({"type": "done", "finishReason": "stop"}),
                Some(&json!({"status": "completed"})),
            )
            .unwrap();

        let trace = &completed.projection["timingTrace"];
        assert_eq!(trace["version"], 1);
        assert_eq!(trace["taskId"], "conversation-attempt:att-trace");
        assert_eq!(trace["clockSource"], "server-monotonic");
        assert_eq!(trace["coverage"], "full");
        assert_eq!(trace["status"], "done");
        assert_eq!(trace["running"], false);
        let t_start = trace["tStart"].as_u64().unwrap();
        let t_end = trace["tEnd"].as_u64().unwrap();
        let total_ms = trace["totalMs"].as_u64().unwrap();
        assert_eq!(t_start, 1_700_000_000_120);
        assert_eq!(t_end - t_start, total_ms);
        assert!(
            total_ms >= 20,
            "must include pre-projection startup elapsed time"
        );

        let summary = &trace["summary"];
        assert_eq!(summary["totalMs"], total_ms);
        assert_eq!(summary["ttftMs"], 9);
        assert_eq!(summary["admissionWaitMs"], 120);
        assert!(summary["startupMs"].as_u64().unwrap() >= 20);
        assert!(summary["llmMs"].as_u64().unwrap() >= 1);

        let spans = trace["spans"].as_array().expect("spans array");
        let kinds: Vec<&str> = spans.iter().filter_map(|s| s["kind"].as_str()).collect();
        assert!(kinds.contains(&"turn"), "{spans:?}");
        assert!(kinds.contains(&"startup"), "{spans:?}");
        assert!(kinds.contains(&"round"), "{spans:?}");
        assert!(kinds.contains(&"llm_ttft"), "{spans:?}");
        assert!(kinds.contains(&"llm"), "{spans:?}");
        for span in spans {
            assert!(span["spanId"].is_string());
            assert!(span["attrs"].is_object());
        }

        let history = trace["statusHistory"]
            .as_array()
            .expect("statusHistory array");
        let phases: Vec<&str> = history.iter().filter_map(|h| h["phase"].as_str()).collect();
        assert_eq!(phases, vec!["starting", "waiting_model", "streaming"]);
        for entry in history {
            assert!(entry["id"].is_string());
            assert!(entry["attention"].is_string());
            assert!(entry["tStart"].is_u64());
            assert!(entry["lastObservedAt"].is_u64());
        }
    }

    #[test]
    fn live_projection_strips_end_turn_and_silent_tokens_into_settlement() {
        let id = StorageIdentity {
            owner_user_id: 1,
            conversation_id: "coordinator-test".into(),
            turn_id: "turn-ctrl-1".into(),
            attempt_id: "att-ctrl-1".into(),
            task_id: "conversation-attempt:att-ctrl-1".into(),
        };
        // 1. `[END_TURN: awaiting_human]` is stripped from projection + segments and recorded in settlement.
        let proj = LiveProjection::new(0, 0, String::new(), String::new(), Vec::new());
        let _ = proj
            .prepare(
                &id,
                &json!({"type": "delta", "content": "Waiting on your choice.\n\n[END_TURN: awaiting_human]"}),
                None,
            )
            .unwrap();
        let completed = proj
            .prepare(
                &id,
                &json!({"type": "done", "finishReason": "stop"}),
                Some(&json!({"status": "completed"})),
            )
            .unwrap();
        assert_eq!(completed.projection["content"], "Waiting on your choice.");
        assert_eq!(completed.settlement["endTurnReason"], "awaiting_human");
        assert!(completed.settlement.get("silent").is_none());
        let seg_texts: Vec<&str> = completed.projection["segments"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["text"].as_str())
            .collect();
        assert_eq!(seg_texts, vec!["Waiting on your choice."]);

        // A terminal provider failure with zero prior progress still owes the
        // owner a way back in: `regenerate` alone (no fabricated `continue`).
        let failed_proj = LiveProjection::new(0, 0, String::new(), String::new(), Vec::new());
        let failed = failed_proj
            .prepare(
                &id,
                &json!({"type": "done", "finishReason": "error", "error": {"kind": "ratelimit", "detail": "rate limit"}}),
                Some(&json!({"status": "error", "checkpointCommitted": true})),
            )
            .unwrap();
        assert_eq!(failed.settlement["outcome"], "failed");
        assert_eq!(
            failed.settlement["resumeOptions"],
            json!([{"operation": "regenerate", "anchor": {"type": "turn_start"}}])
        );

        // A terminal provider failure AFTER settled tool rounds AND a committed
        // checkpoint MUST advertise `continue` and `checkpoint_resume` ahead of
        // `regenerate` so intermediate tool calls are preserved on Continue.
        let completed_tool = json!({
            "toolCallId": "call-1",
            "toolName": "read_file",
            "toolArgs": "{\"path\":\"AGENTS.md\"}",
            "toolContent": "content",
            "status": "done",
        });
        let failed_with_tools = LiveProjection::new(
            0,
            0,
            String::new(),
            String::new(),
            vec![completed_tool.clone()],
        );
        failed_with_tools.mark_checkpoint_committed();
        let failed_resumable = failed_with_tools
            .prepare(
                &id,
                &json!({"type": "done", "finishReason": "error", "error": {"kind": "ratelimit", "detail": "429"}}),
                Some(&json!({"status": "error", "checkpointCommitted": true})),
            )
            .unwrap();
        let ops: Vec<&str> = failed_resumable.settlement["resumeOptions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["operation"].as_str().unwrap())
            .collect();
        assert_eq!(ops, vec!["continue", "checkpoint_resume", "regenerate"]);
        assert_eq!(
            failed_resumable.settlement["resumeOptions"][0]["anchor"],
            json!({"type": "replay_only", "contentChars": 0})
        );
        assert_eq!(
            failed_resumable.settlement["resumeOptions"][1]["anchor"]["keptToolRounds"],
            1
        );

        // With a partial prose tail after settled tools, `checkpoint_resume`
        // leads so the unfinished prose is rewound while keeping tools.
        let failed_with_prose = LiveProjection::new(
            0,
            0,
            "partial prose".into(),
            String::new(),
            vec![completed_tool.clone()],
        );
        let failed_prose = failed_with_prose
            .prepare(
                &id,
                &json!({"type": "done", "finishReason": "error", "error": {"kind": "ratelimit", "detail": "429"}}),
                Some(&json!({"status": "error", "checkpointCommitted": true})),
            )
            .unwrap();
        let prose_ops: Vec<&str> = failed_prose.settlement["resumeOptions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["operation"].as_str().unwrap())
            .collect();
        assert_eq!(prose_ops, vec!["checkpoint_resume", "regenerate"]);

        // When checkpoint save was skipped/failed (`checkpointCommitted: false`),
        // usage is unconfirmed (`usageComplete: false`), or a non-resumable
        // attended budget error occurred, stand down to `regenerate` alone.
        for (error, summary) in [
            (
                json!({"kind": "ratelimit", "detail": "429"}),
                json!({"status": "error", "checkpointCommitted": false}),
            ),
            (
                json!({"kind": "ratelimit", "detail": "429"}),
                json!({"status": "error", "checkpointCommitted": true, "usageComplete": false}),
            ),
            (
                json!({"kind": "budget_exceeded", "detail": "attended_deadline_exceeded"}),
                json!({"status": "error", "checkpointCommitted": true}),
            ),
        ] {
            let proj = LiveProjection::new(
                0,
                0,
                String::new(),
                String::new(),
                vec![completed_tool.clone()],
            );
            proj.mark_checkpoint_committed();
            let settled = proj
                .prepare(
                    &id,
                    &json!({"type": "done", "finishReason": "error", "error": error}),
                    Some(&summary),
                )
                .unwrap();
            assert_eq!(
                settled.settlement["resumeOptions"],
                json!([{"operation": "regenerate", "anchor": {"type": "turn_start"}}])
            );
        }

        // An interrupted settlement omitting `checkpointCommitted` must fall back
        // to the projection's real `checkpoint_committed` state instead of
        // fabricating `continue` / `checkpoint_resume` without a checkpoint.
        let interrupted_no_ckpt = LiveProjection::new(
            0,
            0,
            String::new(),
            String::new(),
            vec![completed_tool.clone()],
        );
        let settled_interrupted = interrupted_no_ckpt
            .prepare(
                &id,
                &json!({"type": "done", "finishReason": "aborted"}),
                Some(&json!({"status": "aborted"})),
            )
            .unwrap();
        assert_eq!(
            settled_interrupted.settlement["resumeOptions"],
            json!([{"operation": "regenerate", "anchor": {"type": "turn_start"}}])
        );

        // Uncapped interrupted Turn with mid-stream estimated partial telemetry
        // (`usageComplete: false`) MUST keep honest `projection.usageComplete = false`
        // AND still advertise `continue` / `checkpoint_resume` ahead of `regenerate`
        // (regression for my15b5tpvbhmpj where planned-restart escalation mid-thinking
        // stripped `continue` and prevented auto-resume).
        for (status_label, expected_cause) in
            [("interrupted", "server_restart"), ("aborted", "user_abort")]
        {
            let uncapped_thinking = LiveProjection::new(
                0,
                0,
                String::new(),
                "18 tokens of partial thinking".into(),
                vec![completed_tool.clone()],
            );
            uncapped_thinking.mark_checkpoint_committed();
            let settled = uncapped_thinking
                .prepare(
                    &id,
                    &json!({"type": "done", "finishReason": "aborted"}),
                    Some(&json!({
                        "status": status_label,
                        "checkpointCommitted": true,
                        "usageComplete": false,
                    })),
                )
                .unwrap();
            assert_eq!(settled.settlement["cause"], json!(expected_cause));
            assert_eq!(settled.projection["usageComplete"], Value::Bool(false));
            let ops: Vec<&str> = settled.settlement["resumeOptions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|o| o["operation"].as_str().unwrap())
                .collect();
            assert_eq!(ops, vec!["continue", "checkpoint_resume", "regenerate"]);

            // With a partial prose tail, `checkpoint_resume` leads so the prose
            // is rewound cleanly while preserving completed tool rounds.
            let uncapped_prose = LiveProjection::new(
                0,
                0,
                "partial summary prose".into(),
                String::new(),
                vec![completed_tool.clone()],
            );
            uncapped_prose.mark_checkpoint_committed();
            let settled_prose = uncapped_prose
                .prepare(
                    &id,
                    &json!({"type": "done", "finishReason": "aborted"}),
                    Some(&json!({
                        "status": status_label,
                        "checkpointCommitted": true,
                        "usageComplete": false,
                    })),
                )
                .unwrap();
            assert_eq!(
                settled_prose.projection["usageComplete"],
                Value::Bool(false)
            );
            let prose_ops: Vec<&str> = settled_prose.settlement["resumeOptions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|o| o["operation"].as_str().unwrap())
                .collect();
            assert_eq!(prose_ops, vec!["checkpoint_resume", "regenerate"]);
        }

        // Bounded (`executionLimits`) interrupted Turn with `usageComplete: false`
        // MUST still stand down to `regenerate` alone.
        let bounded_interrupted = LiveProjection::new(
            0,
            0,
            String::new(),
            "partial thinking".into(),
            vec![completed_tool.clone()],
        )
        .with_bounded_execution(true);
        bounded_interrupted.mark_checkpoint_committed();
        let settled_bounded = bounded_interrupted
            .prepare(
                &id,
                &json!({"type": "done", "finishReason": "aborted"}),
                Some(&json!({
                    "status": "interrupted",
                    "checkpointCommitted": true,
                    "usageComplete": false,
                })),
            )
            .unwrap();
        assert_eq!(
            settled_bounded.projection["usageComplete"],
            Value::Bool(false)
        );
        assert_eq!(
            settled_bounded.settlement["resumeOptions"],
            json!([{"operation": "regenerate", "anchor": {"type": "turn_start"}}])
        );

        // 2. Bare `[SILENT]` is stripped completely and recorded as `settlement.silent = true`.
        let silent_proj = LiveProjection::new(0, 0, String::new(), String::new(), Vec::new());
        let _ = silent_proj
            .prepare(&id, &json!({"type": "delta", "content": "[SILENT]"}), None)
            .unwrap();
        let silent_done = silent_proj
            .prepare(
                &id,
                &json!({"type": "done", "finishReason": "stop"}),
                Some(&json!({"status": "completed"})),
            )
            .unwrap();
        assert_eq!(silent_done.projection["content"], "");
        assert_eq!(silent_done.settlement["silent"], json!(true));
        let silent_texts: Vec<&str> = silent_done.projection["segments"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["text"].as_str())
            .filter(|s| !s.trim().is_empty())
            .collect();
        assert!(
            silent_texts.is_empty(),
            "bare [SILENT] must not emit visible text: {silent_texts:?}"
        );
    }

    #[test]
    fn live_projection_staged_commit_is_transactional_and_rolls_back_on_drop() {
        let projection = LiveProjection::new(5, 1, String::new(), String::new(), Vec::new());
        let identity = StorageIdentity {
            owner_user_id: 1,
            conversation_id: "conv".into(),
            task_id: "task".into(),
            turn_id: "turn".into(),
            attempt_id: "att".into(),
        };

        // 1. Initial full-projection event: uncommitted stage leaves state untouched.
        let ev1 = json!({"type": "delta", "content": "Hello", "thinking": "t1"});
        let (_, staged1) = projection.prepare_staged(&identity, &[&ev1], None).unwrap();
        assert_eq!(
            projection.committed_presentation(),
            Some((String::new(), String::new()))
        );
        assert_eq!(projection.current_sequence_and_revision(), (1, 5));
        drop(staged1);
        assert_eq!(
            projection.committed_presentation(),
            Some((String::new(), String::new()))
        );
        assert_eq!(projection.current_sequence_and_revision(), (1, 5));

        // 2. Re-stage and commit -> state advances.
        let (prep1, staged1) = projection.prepare_staged(&identity, &[&ev1], None).unwrap();
        assert_eq!(prep1[0].sequence, 1);
        assert_eq!(prep1[0].base_revision, 5);
        projection.commit_staged(staged1.unwrap(), None);
        assert_eq!(
            projection.committed_presentation(),
            Some(("Hello".to_owned(), "t1".to_owned()))
        );
        assert_eq!(projection.current_sequence_and_revision(), (2, 6));

        // 3. Fast-path `TextAndCounters` delta: dropped on failed command leaves committed lanes intact.
        let ev2 = json!({"type": "delta", "content": " uncommitted", "thinking": "t2"});
        let (prep2, staged2) = projection.prepare_staged(&identity, &[&ev2], None).unwrap();
        assert!(prep2[0].patch_operations.is_some());
        assert_eq!(prep2[0].sequence, 2);
        assert_eq!(prep2[0].base_revision, 6);
        assert_eq!(
            projection.committed_presentation(),
            Some(("Hello".to_owned(), "t1".to_owned()))
        );
        assert_eq!(projection.current_sequence_and_revision(), (2, 6));
        drop(staged2);

        // 4. Subsequent stage with `revision_override` (e.g. after stale rebase / ExactMatch)
        //    reuses sequence 2 and commits cleanly with overridden revision.
        let ev3 = json!({"type": "delta", "content": " world"});
        let (prep3, staged3) = projection.prepare_staged(&identity, &[&ev3], None).unwrap();
        assert_eq!(prep3[0].sequence, 2);
        assert_eq!(prep3[0].base_revision, 6);
        projection.commit_staged(staged3.unwrap(), Some(42));
        assert_eq!(
            projection.committed_presentation(),
            Some(("Hello world".to_owned(), "t1".to_owned()))
        );
        assert_eq!(projection.current_sequence_and_revision(), (3, 42));

        // 5. Structural `delta_reset` dropped before commit must not wipe committed lanes.
        let reset = json!({"type": "delta_reset", "roundNum": 1, "discard": true});
        let (_, staged_reset) = projection
            .prepare_staged(&identity, &[&reset], None)
            .unwrap();
        drop(staged_reset);
        assert_eq!(
            projection.committed_presentation(),
            Some(("Hello world".to_owned(), "t1".to_owned()))
        );
        assert_eq!(projection.current_sequence_and_revision(), (3, 42));
    }

    #[test]
    fn live_projection_reads_write_file_creation_receipt_without_polluting_tool_content() {
        let projection = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new());
        let identity = StorageIdentity {
            owner_user_id: 1,
            conversation_id: "conv".into(),
            task_id: "task-w".into(),
            turn_id: "turn-w".into(),
            attempt_id: "att-w".into(),
        };
        let reference = json!({
            "kind": "project_file_write",
            "taskId": "task-w",
            "changeId": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "path": "notes/new.txt",
            "basePath": "/ws",
        });
        let receipt = tofu_project::modifications_cmd_core::created_file_receipt(
            &reference,
            "Wrote notes/new.txt",
        )
        .to_string();
        let ev = json!({
            "type": "tool_effect",
            "roundNum": 1,
            "toolCallId": "c1",
            "toolName": "write_file",
            "executionEffect": {
                "state": "returned",
                "scope": "attempt",
                "recovery": "reconcile",
                "operationId": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "reconciliation": reference,
            },
            "toolContent": "Wrote notes/new.txt",
            "creationReceipt": receipt,
            "isError": false,
        });
        let prep = projection.prepare(&identity, &ev, None).unwrap();
        assert_eq!(
            prep.projection["fileChanges"]["files"][0]["path"],
            json!("notes/new.txt")
        );
        assert_eq!(
            prep.projection["fileChanges"]["files"][0]["action"],
            json!("created")
        );
        assert_eq!(
            prep.projection["toolRounds"][0]["toolContent"],
            json!("Wrote notes/new.txt")
        );
        assert_eq!(prep.projection["fileChanges"]["undoAvailable"], false);

        let finish = |projection: &LiveProjection| {
            projection
                .prepare(
                    &identity,
                    &json!({"type": "done", "finishReason": "stop"}),
                    Some(&json!({"status": "completed"})),
                )
                .unwrap()
                .projection
        };
        assert_eq!(finish(&projection)["fileChanges"]["undoAvailable"], true);

        let mixed = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new());
        mixed.prepare(&identity, &ev, None).unwrap();
        let mutating_effect = json!({
            "type": "tool_effect",
            "roundNum": 1,
            "toolCallId": "c2",
            "toolName": "run_command",
            "executionEffect": {
                "state": "entered",
                "scope": "attempt",
                "recovery": "reconcile",
                "operationId": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            },
        });
        mixed.prepare(&identity, &mutating_effect, None).unwrap();
        assert_eq!(finish(&mixed)["fileChanges"]["undoAvailable"], false);

        let unpublished = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new());
        let mut unpublished_effect = ev;
        unpublished_effect["creationReceipt"] = json!(r#"{"file_receipts_version":1}"#);
        unpublished
            .prepare(&identity, &unpublished_effect, None)
            .unwrap();
        let unpublished_view = finish(&unpublished);
        assert_eq!(unpublished_view["fileChanges"]["files"], json!([]));
        assert_eq!(unpublished_view["fileChanges"]["undoAvailable"], false);
    }

    #[test]
    fn heartbeat_guard_exits_immediately_when_cancel_fires() {
        const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
        let client = Arc::new(
            tofu_storage_client::StorageV2Client::new(tofu_storage_client::ClientConfig::new(
                "127.0.0.1",
                1,
                SECRET,
                1,
                Some(1),
            ))
            .unwrap(),
        );
        let cancel = CancelToken::new();
        let guard = HeartbeatGuard::start(
            client,
            "task-hb".into(),
            WorkerClaim {
                worker_id: "w1".into(),
                fencing_token: 1,
            },
            cancel.clone(),
        );
        let started = std::time::Instant::now();
        cancel.cancel("server_shutdown");
        drop(guard);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "HeartbeatGuard must wake immediately on cancel instead of waiting HEARTBEAT_INTERVAL_MS: {:?}",
            started.elapsed()
        );
    }
}

#[cfg(test)]
mod artifact_offload_command_id_tests {
    use super::artifact_offload_command_id;
    use crate::engine::serve::execute_job::MAX_RECEIPT_COMMAND_ID_BYTES;
    use serde_json::{json, Map};

    fn is_lower_hex_of_len(s: &str, len: usize) -> bool {
        s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    #[test]
    fn artifact_offload_record_put_command_id_is_content_addressed_and_bounded() {
        assert_eq!(
            MAX_RECEIPT_COMMAND_ID_BYTES,
            tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES
        );
        let artifact_key = "tool-k";
        let p1 = Map::from_iter([
            ("namespace".into(), json!("subagent_artifact_v1")),
            ("key".into(), json!(format!("u7:conv-1:{artifact_key}"))),
            ("expected_version".into(), json!(0)),
            (
                "value".into(),
                json!({
                    "key": artifact_key,
                    "content": "hello",
                    "updated_at_ms": 1_700_000_000_000u64,
                }),
            ),
        ]);
        let p2 = Map::from_iter([
            (
                "value".into(),
                json!({
                    "updated_at_ms": 1_700_000_000_000u64,
                    "content": "hello",
                    "key": artifact_key,
                }),
            ),
            ("expected_version".into(), json!(0)),
            ("key".into(), json!(format!("u7:conv-1:{artifact_key}"))),
            ("namespace".into(), json!("subagent_artifact_v1")),
        ]);
        let mut p_diff = p1.clone();
        p_diff["value"]["updated_at_ms"] = json!(1_700_000_000_001u64);

        let (ret, id1) = artifact_offload_command_id(7, "att-1", artifact_key, p1.clone());
        let (_, id2) = artifact_offload_command_id(7, "att-1", artifact_key, p2);
        let (_, id_diff) = artifact_offload_command_id(7, "att-1", artifact_key, p_diff.clone());
        let (_, id_owner) = artifact_offload_command_id(8, "att-1", artifact_key, p1.clone());
        assert_eq!(ret, p1);
        assert_eq!(id1, id2);
        let suffix = id1.strip_prefix("artifact-offload:att-1:tool-k:").unwrap();
        assert!(is_lower_hex_of_len(suffix, 16));
        assert_ne!(id1, id_diff);
        assert_ne!(id1, id_owner);

        // Exact 200 vs 201 byte boundary.
        let exact_att = "a".repeat(159);
        let (_, at_200) = artifact_offload_command_id(7, &exact_att, artifact_key, p1.clone());
        assert_eq!(at_200.len(), MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(at_200.starts_with(&format!("artifact-offload:{exact_att}:{artifact_key}:")));
        let over_att = "a".repeat(160);
        let (_, at_201) = artifact_offload_command_id(7, &over_att, artifact_key, p1.clone());
        assert!(at_201.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        let rest_201 = at_201.strip_prefix("artifact-offload:7:").unwrap();
        let (att_hex_201, body_hex_201) = rest_201.split_once(':').unwrap();
        assert_eq!(
            att_hex_201,
            tofu_bytes_util::sha256_hex(over_att.as_bytes())
        );
        assert!(is_lower_hex_of_len(body_hex_201, 64));

        for (bad_att, bad_key) in [
            ("a".repeat(250), artifact_key.to_owned()),
            ("请".repeat(100), artifact_key.to_owned()),
            ("att\0nul".to_owned(), artifact_key.to_owned()),
            ("att\ncrlf".to_owned(), artifact_key.to_owned()),
            ("att\x7fdel".to_owned(), artifact_key.to_owned()),
            ("att-1".to_owned(), "k".repeat(250)),
            ("att-1".to_owned(), "key\0bad".to_owned()),
        ] {
            let (_, fb1) = artifact_offload_command_id(7, &bad_att, &bad_key, p1.clone());
            let (_, fb_other_att) =
                artifact_offload_command_id(7, &format!("{bad_att}x"), &bad_key, p1.clone());
            let (_, fb_diff) = artifact_offload_command_id(7, &bad_att, &bad_key, p_diff.clone());
            assert!(fb1.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
            assert!(fb1.chars().count() <= MAX_RECEIPT_COMMAND_ID_BYTES);
            assert!(!fb1.bytes().any(|b| b.is_ascii_control()));
            let rest = fb1.strip_prefix("artifact-offload:7:").unwrap();
            let (att_hex, body_hex) = rest.split_once(':').unwrap();
            assert_eq!(att_hex, tofu_bytes_util::sha256_hex(bad_att.as_bytes()));
            assert!(is_lower_hex_of_len(body_hex, 64));
            assert_ne!(fb1, fb_other_att);
            assert_ne!(fb1, fb_diff);
        }

        let (_, fb_extreme) =
            artifact_offload_command_id(u64::MAX, &"a".repeat(250), &"k".repeat(250), p1);
        assert!(fb_extreme.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(!fb_extreme.bytes().any(|b| b.is_ascii_control()));
    }
}

#[cfg(test)]
mod projection_shape_guard_tests {
    use super::*;

    #[test]
    fn malformed_tool_round_entry_returns_typed_error_instead_of_panicking() {
        let mut rounds = vec![SharedValue::new(json!("not-an-object"))];
        let error = round_row_mut(&mut rounds, 0, "toolRounds")
            .expect_err("non-object persisted entry must be a typed error");
        assert_eq!(error.code, "invalid_projection_shape");
        assert!(!error.transient);
        assert!(error.message.contains("toolRounds"));
        assert!(error.message.contains("entry 0"));
    }

    #[test]
    fn malformed_program_round_entry_and_missing_index_are_typed_errors() {
        let mut rounds = vec![SharedValue::new(json!(7))];
        let error = round_row_mut(&mut rounds, 0, "programRounds")
            .expect_err("non-object program entry must be a typed error");
        assert_eq!(error.code, "invalid_projection_shape");
        let missing = round_row_mut(&mut rounds, 4, "toolRounds")
            .expect_err("missing index must be a typed error");
        assert_eq!(missing.code, "invalid_projection_shape");
    }

    #[test]
    fn valid_round_entry_is_borrowed_unchanged() {
        let mut rounds = vec![SharedValue::new(json!({"toolCallId": "c1"}))];
        let row = round_row_mut(&mut rounds, 0, "toolRounds").unwrap();
        assert_eq!(row.get("toolCallId"), Some(&json!("c1")));
    }

    #[test]
    fn startup_phase_attrs_are_emitted_with_derived_ledger_ms() {
        let mut rec = TurnTimingRecorder::new();
        rec.startup_phase_attrs = Some(Map::from_iter([
            ("preGroupAMs".into(), json!(1)),
            ("groupAMs".into(), json!(8)),
            ("providerMs".into(), json!(6)),
            ("groupBMs".into(), json!(12)),
            ("layer1L4Ms".into(), json!(3)),
            ("preSessionMs".into(), json!(30)),
            ("layer1SnapshotHit".into(), json!(true)),
        ]));
        rec.observe(
            42,
            Some("round_start"),
            &json!({"type": "round_start", "roundNum": 1, "model": "test-model"}),
            Some("test-model"),
        );
        let trace = rec.build_trace(
            "task-test",
            "completed",
            1_700_000_000_000,
            100,
            0,
            &TurnUsageTotals::default(),
            &[],
            Some("test-model"),
            &RecoveredTimingHistory::default(),
        );
        let spans = trace["spans"].as_array().expect("spans array");
        let startup = spans
            .iter()
            .find(|s| s["spanId"] == "startup")
            .expect("startup span present");
        assert_eq!(startup["attrs"]["groupAMs"], json!(8));
        assert_eq!(startup["attrs"]["providerMs"], json!(6));
        assert_eq!(startup["attrs"]["groupBMs"], json!(12));
        assert_eq!(startup["attrs"]["preSessionMs"], json!(30));
        assert_eq!(startup["attrs"]["ledgerMs"], json!(12));
        assert_eq!(startup["attrs"]["layer1SnapshotHit"], json!(true));
    }
}

#[cfg(test)]
mod external_failover_handoff_tests {
    use super::*;
    use crate::engine::cancel::CancelToken;
    use crate::engine::events::Emitter;
    use crate::engine::ports::{
        DurableStore, NullEventSink, ProviderPort, ProviderRequest, StoreError, StreamItem,
        ToolPort,
    };
    use crate::engine::redaction::ExactValueRedactor;
    use crate::engine::session::{run_with_runtime, Ports, RuntimeOptions, SessionConfig};
    use crate::engine::storage_v2::StorageProjection;
    use crate::engine::types::{EffectClass, Message, ProviderOutcome, Role, ToolCall, ToolRun};
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::sync::Mutex;

    struct StrictSequenceStore {
        identity: StorageIdentity,
        projection: Arc<LiveProjection>,
        state: Mutex<StrictStorageState>,
    }

    struct StrictStorageState {
        live_revision: u64,
        seen_sequences: BTreeSet<u64>,
        recorded_events: Vec<(u64, u64, Value)>,
        final_projection: Option<Value>,
    }

    impl StrictSequenceStore {
        fn new(
            identity: StorageIdentity,
            projection: Arc<LiveProjection>,
            initial_rev: u64,
        ) -> Self {
            Self {
                identity,
                projection,
                state: Mutex::new(StrictStorageState {
                    live_revision: initial_rev,
                    seen_sequences: BTreeSet::new(),
                    recorded_events: Vec::new(),
                    final_projection: None,
                }),
            }
        }

        fn apply_prepared(
            &self,
            events: &[Value],
            terminal: Option<&Value>,
        ) -> Result<(), StoreError> {
            let refs: Vec<&Value> = events.iter().collect();
            let (prepared_list, staged) =
                self.projection
                    .prepare_staged(&self.identity, &refs, terminal)?;
            let mut guard = self.state.lock().unwrap();
            let mut next_rev = guard.live_revision;
            for (prepared, event) in prepared_list.iter().zip(events.iter()) {
                if prepared.base_revision != next_rev {
                    return Err(StoreError {
                        code: "turn_projection_stale".into(),
                        message: format!(
                            "stale base_revision {} != live {}",
                            prepared.base_revision, next_rev
                        ),
                        transient: false,
                        not_dispatched: false,
                    });
                }
                if !guard.seen_sequences.insert(prepared.sequence) {
                    return Err(StoreError {
                        code: "database_conflict".into(),
                        message: format!("duplicate task_event sequence {}", prepared.sequence),
                        transient: false,
                        not_dispatched: false,
                    });
                }
                if terminal.is_none() || event.get("seq").is_some() {
                    assert_eq!(
                        event.get("seq").and_then(Value::as_u64),
                        Some(prepared.sequence),
                        "event seq must match task_event sequence: {event}"
                    );
                }
                next_rev += 1;
                guard.recorded_events.push((
                    prepared.sequence,
                    prepared.base_revision,
                    event.clone(),
                ));
                if terminal.is_some() {
                    guard.final_projection = Some(Value::Object(prepared.projection.clone()));
                }
            }
            guard.live_revision = next_rev;
            drop(guard);
            if let Some(staged) = staged {
                self.projection.commit_staged(staged, Some(next_rev));
            }
            Ok(())
        }
    }

    impl DurableStore for StrictSequenceStore {
        fn commit_tool_intent(&self, intent: &Value) -> Result<(), StoreError> {
            self.apply_prepared(std::slice::from_ref(intent), None)
        }

        fn commit_tool_settlement(&self, settlement: &Value) -> Result<(), StoreError> {
            self.apply_prepared(std::slice::from_ref(settlement), None)
        }

        fn save_checkpoint(&self, _checkpoint: &Value) -> Result<(), StoreError> {
            Ok(())
        }

        fn record_events(&self, events: &[Value]) -> Result<(), StoreError> {
            self.apply_prepared(events, None)
        }

        fn settle_terminal(&self, terminal: &Value, projection: &Value) -> Result<(), StoreError> {
            self.apply_prepared(std::slice::from_ref(terminal), Some(projection))
        }

        fn take_steers(&self) -> Result<Vec<Value>, StoreError> {
            Ok(Vec::new())
        }

        fn confirm_steers(&self, _steers: &[Value]) -> Result<(), StoreError> {
            Ok(())
        }

        fn requeue_steers(&self, _steers: &[Value]) -> Result<(), StoreError> {
            Ok(())
        }
    }

    struct TwoRoundNativeProvider {
        calls: AtomicUsize,
    }

    impl ProviderPort for TwoRoundNativeProvider {
        fn stream(
            &self,
            request: &ProviderRequest,
            on_item: &mut dyn FnMut(StreamItem),
            _cancel: &CancelToken,
        ) -> ProviderOutcome {
            let idx = self.calls.fetch_add(1, AtomicOrdering::SeqCst);
            if idx == 0 {
                assert_eq!(request.model, "gemini-3.5-flash-lite");
                assert_eq!(request.round, 2, "native failover must continue at round 2");
                let call = ToolCall {
                    id: "native-call-1".into(),
                    name: "echo_tool".into(),
                    arguments: r#"{"q":"hello"}"#.into(),
                };
                on_item(StreamItem::ToolCall(call.clone()));
                ProviderOutcome::Completed {
                    text: String::new(),
                    tool_calls: vec![call],
                    finish_reason: "tool_calls".into(),
                    usage: json!({}),
                    reasoning_blocks: Vec::new(),
                }
            } else {
                assert_eq!(request.round, 3);
                let text = "Native answer after failover.".to_owned();
                on_item(StreamItem::Text(text.clone()));
                ProviderOutcome::Completed {
                    text,
                    tool_calls: Vec::new(),
                    finish_reason: "stop".into(),
                    usage: json!({}),
                    reasoning_blocks: Vec::new(),
                }
            }
        }
    }

    struct EchoToolPort;

    impl ToolPort for EchoToolPort {
        fn effect_class(&self, _name: &str) -> EffectClass {
            EffectClass::ReadOnly
        }

        fn run(&self, _call: &ToolCall, _cancel: &CancelToken) -> ToolRun {
            ToolRun::Finished {
                output: "tool-ok".into(),
                is_error: false,
            }
        }
    }

    #[test]
    fn external_to_native_failover_handoff_preserves_revision_sequence_and_round_numbering() {
        let identity = StorageIdentity {
            owner_user_id: 1,
            conversation_id: "mxwwc241cp0hk4".into(),
            task_id: "conversation-attempt:att-failover".into(),
            turn_id: "turn-failover".into(),
            attempt_id: "att-failover".into(),
        };
        // Simulate external phase (`antigravity::run`): starts at revision 1,
        // sequence 1, emits round_start + partial delta + delta_reset +
        // model_fallback + round_end, then hands off `LiveProjection` + cursor.
        let projection = Arc::new(
            LiveProjection::new(1, 1, String::new(), String::new(), Vec::new()).with_turn_metadata(
                Some("opencode-go/muse-ember-1.1".into()),
                Some("opencode_acp".into()),
                Some("max".into()),
            ),
        );
        let shared_store = StrictSequenceStore::new(identity.clone(), Arc::clone(&projection), 1);
        let mut ext_emitter = Emitter::new(&identity.task_id, &identity.attempt_id);
        for (kind, fields) in [
            ("round_start", json!({"roundNum": 1})),
            ("delta", json!({"content": "partial external draft"})),
            (
                "delta_reset",
                json!({"roundNum": 1, "discard": true, "contentEpoch": 1}),
            ),
            (
                "model_fallback",
                json!({
                    "fallbackFrom": "opencode-go/muse-ember-1.1",
                    "fallbackModel": "gemini-3.5-flash-lite",
                    "fallbackKind": "rate_limit",
                    "fallbackReason": "free_supply_failover:rate_limit",
                }),
            ),
            ("round_end", json!({"roundNum": 1, "reason": "fallback"})),
        ] {
            let ev = ext_emitter.emit(kind, fields).unwrap();
            shared_store
                .record_events(std::slice::from_ref(&ev))
                .expect("external phase event must commit cleanly");
        }
        assert_eq!(projection.current_next_sequence(), 6);

        // Hand off the SAME `LiveProjection` into the native Rust Turn loop.
        projection.reconfigure_for_native_failover(
            Some("gemini-3.5-flash-lite".into()),
            None,
            Some("max".into()),
            None,
        );
        let runtime = RuntimeOptions {
            initial_event_seq: projection.current_next_sequence() as i64,
            initial_round_offset: 1,
            initial_tool_round_num: 1,
            ..Default::default()
        };
        let cfg = SessionConfig {
            task_id: identity.task_id.clone(),
            attempt_id: identity.attempt_id.clone(),
            turn_id: identity.turn_id.clone(),
            owner_user_id: identity.owner_user_id,
            primary_model: "gemini-3.5-flash-lite".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        let provider = TwoRoundNativeProvider {
            calls: AtomicUsize::new(0),
        };
        let cancel = CancelToken::new();
        let pause = |_: f64| {};
        let redactor = ExactValueRedactor::default();
        let outcome = run_with_runtime(
            &cfg,
            vec![Message::text(Role::User, "给个根源修复吧")],
            String::new(),
            &Ports {
                provider: &provider,
                tools: &EchoToolPort,
                store: &shared_store,
                sink: &NullEventSink,
                redactor: &redactor,
                pause: &pause,
            },
            &runtime,
            &cancel,
        );

        assert!(
            outcome.terminal_committed,
            "native failover must commit terminal settlement without database_conflict: {:?}",
            outcome.settlement_error
        );
        assert_eq!(outcome.content, "Native answer after failover.");

        let guard = shared_store.state.lock().unwrap();
        let seqs: Vec<u64> = guard.recorded_events.iter().map(|(s, _, _)| *s).collect();
        let expected_seqs: Vec<u64> = (1..=(seqs.len() as u64)).collect();
        assert_eq!(
            seqs, expected_seqs,
            "sequences must be strictly contiguous 1..=N"
        );
        let revs: Vec<u64> = guard.recorded_events.iter().map(|(_, r, _)| *r).collect();
        let expected_revs: Vec<u64> = (1..=(revs.len() as u64)).collect();
        assert_eq!(
            revs, expected_revs,
            "projection base revisions must stay strictly contiguous"
        );

        let final_proj = guard
            .final_projection
            .as_ref()
            .expect("terminal projection must be recorded");
        assert_eq!(final_proj["model"], "gemini-3.5-flash-lite");
        assert!(
            final_proj.get("providerId").is_none(),
            "stale external providerId must be cleared on native failover: {final_proj}"
        );
        assert_eq!(final_proj["fallbackFrom"], "opencode-go/muse-ember-1.1");
        assert_eq!(final_proj["fallbackModel"], "gemini-3.5-flash-lite");
        assert_eq!(final_proj["fallbackKind"], "rate_limit");
        assert_eq!(
            final_proj["activityTimeline"]["blockId"],
            "activity-timeline"
        );
        assert_eq!(
            final_proj["activityTimeline"]["entries"][0]["status"],
            "switched"
        );
        assert_eq!(final_proj["content"], "Native answer after failover.");
    }

    #[test]
    fn model_fallback_persists_incremental_patch_terminal_projection_and_recovery() {
        let id = StorageIdentity {
            owner_user_id: 1,
            conversation_id: "conv-fb-persist".into(),
            task_id: "conversation-attempt:att-fb-1".into(),
            turn_id: "turn-fb-1".into(),
            attempt_id: "att-fb-1".into(),
        };
        let proj = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new())
            .with_turn_metadata(Some("gpt-6.3-astra".into()), None, None);

        // 1. Round 1 starts and initializes projection.
        let r1 = proj
            .prepare(&id, &json!({"type": "round_start", "roundNum": 1}), None)
            .unwrap();
        assert_eq!(r1.projection["model"], "gpt-6.3-astra");

        // 2. Primary fails quota and falls back to deepseek-v4.1-flash-1214.
        let fb = proj
            .prepare(
                &id,
                &json!({
                    "type": "model_fallback",
                    "fallbackFrom": "gpt-6.3-astra",
                    "fallbackModel": "deepseek-v4.1-flash-1214",
                    "fallbackKind": "quota",
                    "fallbackReason": "quota: You have no credits remaining.",
                    "fromProvider": "sub_credit_codex",
                    "toProvider": "opencode_go",
                    "emittedAt": 1_798_000_000_000_u64,
                }),
                None,
            )
            .unwrap();
        let ops = fb
            .patch_operations
            .as_ref()
            .expect("model_fallback must emit incremental patch ops");
        assert!(
            ops.iter()
                .any(|op| op["path"] == json!(["fallbackFrom"]) && op["value"] == "gpt-6.3-astra"),
            "missing fallbackFrom op: {ops:?}"
        );
        assert!(
            ops.iter().any(|op| op["path"] == json!(["fallbackModel"])
                && op["value"] == "deepseek-v4.1-flash-1214"),
            "missing fallbackModel op: {ops:?}"
        );
        assert!(
            ops.iter().any(|op| op["path"] == json!(["fallbackReason"])
                && op["value"] == "quota: You have no credits remaining."),
            "missing fallbackReason op: {ops:?}"
        );
        let timeline_op = ops
            .iter()
            .find(|op| op["path"] == json!(["activityTimeline"]))
            .expect("missing activityTimeline op");
        let entry = &timeline_op["value"]["entries"][0];
        assert_eq!(entry["kind"], "model");
        assert_eq!(entry["status"], "switched");
        assert_eq!(entry["severity"], "warning");
        assert_eq!(entry["summaryKey"], "activity.model.switched");
        assert_eq!(entry["summaryArgs"]["from"], "gpt-6.3-astra");
        assert_eq!(entry["summaryArgs"]["to"], "deepseek-v4.1-flash-1214");
        assert_eq!(entry["detail"], "You have no credits remaining.");
        assert_eq!(entry["reasonCode"], "quota");
        assert_eq!(entry["providerId"], "opencode_go");
        assert_eq!(entry["llmRound"], 0);
        assert_eq!(
            fb.event_payload["phase"]["detailKey"],
            "activity.model.switched"
        );
        assert_eq!(
            fb.event_payload["phase"]["model"],
            "deepseek-v4.1-flash-1214"
        );

        // 3. Subsequent streaming delta, round_usage, and terminal done preserve fallback + timeline.
        let _ = proj
            .prepare(
                &id,
                &json!({"type": "delta", "content": "Fallback reply"}),
                None,
            )
            .unwrap();
        let _ = proj
            .prepare(
                &id,
                &json!({
                    "type": "round_usage",
                    "roundNum": 1,
                    "model": "deepseek-v4.1-flash-1214",
                    "tag": "FALLBACK",
                    "usage": {
                        "prompt_tokens": 100,
                        "completion_tokens": 20,
                        "_dispatch": {
                            "model": "deepseek-v4.1-flash-1214",
                            "provider_id": "opencode_go"
                        }
                    }
                }),
                None,
            )
            .unwrap();
        let done = proj
            .prepare(
                &id,
                &json!({"type": "done", "finishReason": "stop"}),
                Some(&json!({"status": "completed"})),
            )
            .unwrap();
        assert_eq!(done.projection["fallbackFrom"], "gpt-6.3-astra");
        assert_eq!(done.projection["fallbackModel"], "deepseek-v4.1-flash-1214");
        assert_eq!(done.projection["fallbackKind"], "quota");
        assert_eq!(
            done.projection["fallbackReason"],
            "quota: You have no credits remaining."
        );
        assert_eq!(
            done.projection["activityTimeline"]["entries"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        // 4. Checkpoint recovery restores prior fallback & timeline and coalesces identical re-entry.
        let resumed = LiveProjection::new(5, 1, String::new(), String::new(), Vec::new())
            .with_turn_metadata(Some("gpt-6.3-astra".into()), None, None)
            .with_recovered_fallback_and_activity(
                Some("gpt-6.3-astra".into()),
                Some("deepseek-v4.1-flash-1214".into()),
                Some("quota".into()),
                Some("quota: You have no credits remaining.".into()),
                done.projection.get("activityTimeline").cloned(),
            );
        let id2 = StorageIdentity {
            attempt_id: "att-fb-2".into(),
            task_id: "conversation-attempt:att-fb-2".into(),
            ..id
        };
        let re_fb = resumed
            .prepare(
                &id2,
                &json!({
                    "type": "model_fallback",
                    "fallbackFrom": "gpt-6.3-astra",
                    "fallbackModel": "deepseek-v4.1-flash-1214",
                    "fallbackKind": "quota",
                    "fallbackReason": "quota: You have no credits remaining.",
                    "toProvider": "opencode_go",
                }),
                None,
            )
            .unwrap();
        let entries = re_fb.projection["activityTimeline"]["entries"]
            .as_array()
            .unwrap();
        assert_eq!(
            entries.len(),
            1,
            "identical consecutive switch must coalesce"
        );
        assert_eq!(entries[0]["count"], 2);
    }

    #[test]
    fn terminal_done_error_preserves_hint_explicit_retryable_and_reset_metadata() {
        let proj = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new());
        let id = StorageIdentity {
            owner_user_id: 1,
            conversation_id: "conv-ext-err".into(),
            task_id: "conversation-attempt:att-ext-err".into(),
            turn_id: "turn-ext-err".into(),
            attempt_id: "att-ext-err".into(),
        };
        let done = proj
            .prepare(
                &id,
                &json!({
                    "type": "done",
                    "finishReason": "error",
                    "model": "opencode-go/muse-ember-1.1",
                    "error": {
                        "kind": "go_limit_exceeded",
                        "detail": "OpenCode Go 用量已达上限（预计 4 天 16 小时后重置）。",
                        "hint": "请等待对应窗口重置、切换到其他模型，或在 OpenCode Console 开启 Extra Usage。",
                        "retryable": false,
                        "retryAfterSeconds": 404229,
                        "resetsAt": 1798273855
                    }
                }),
                Some(&json!({"status": "error"})),
            )
            .unwrap();
        assert_eq!(done.error["kind"], "go_limit_exceeded");
        assert_eq!(done.error["retryable"], false);
        assert_eq!(done.error["retryAfterSeconds"], 404229);
        assert_eq!(done.error["resetsAt"], 1798273855);
        assert!(done.error["hint"].as_str().unwrap().contains("Extra Usage"));
        assert_eq!(done.settlement["error"], done.error);
    }

    #[test]
    fn prepare_staged_shares_untouched_rounds_and_segments_by_arc_and_rolls_back_on_drop() {
        let proj = LiveProjection::new(0, 1, String::new(), String::new(), Vec::new());
        let id = StorageIdentity {
            owner_user_id: 1,
            conversation_id: "conv-cow".into(),
            task_id: "task-cow".into(),
            turn_id: "turn-cow".into(),
            attempt_id: "att-cow".into(),
        };
        let big_payload = "x".repeat(16 * 1024);
        // Seed 64 heavy tool rounds via staged prepare + commit.
        for round in 1..=64_i64 {
            let cid = format!("call-{round}");
            let start_ev = json!({
                "type": "tool_start",
                "roundNum": round,
                "llmRound": round - 1,
                "toolCallId": cid,
                "toolName": "read_file",
                "toolArgs": {"path": format!("file_{round}.rs")},
            });
            let (_, staged) = proj.prepare_staged(&id, &[&start_ev], None).unwrap();
            proj.commit_staged(staged.unwrap(), None);
            let done_ev = json!({
                "type": "tool_complete",
                "roundNum": round,
                "llmRound": round - 1,
                "toolCallId": cid,
                "toolName": "read_file",
                "toolContent": big_payload,
                "status": "done",
            });
            let (_, staged) = proj.prepare_staged(&id, &[&done_ev], None).unwrap();
            proj.commit_staged(staged.unwrap(), None);
        }

        // Capture exact Arc pointer identity for untouched round 0 & segment 0.
        let (round0_before, seg0_before, len_before) = {
            let guard = proj.state.lock().unwrap();
            (
                Arc::as_ptr(&guard.tool_rounds[0].0),
                Arc::as_ptr(&guard.tool_segments[0].0),
                guard.tool_rounds.len(),
            )
        };
        assert_eq!(len_before, 64);

        // Stage a new structural event (round 65) and DROP without committing:
        // state must stay rolled back and untouched round/segment pointers stay identical.
        let aborted_ev = json!({
            "type": "tool_start",
            "roundNum": 65,
            "llmRound": 64,
            "toolCallId": "call-aborted",
            "toolName": "edit_file",
        });
        let (_, aborted_staged) = proj.prepare_staged(&id, &[&aborted_ev], None).unwrap();
        drop(aborted_staged);
        {
            let guard = proj.state.lock().unwrap();
            assert_eq!(guard.tool_rounds.len(), 64);
            assert_eq!(Arc::as_ptr(&guard.tool_rounds[0].0), round0_before);
            assert_eq!(Arc::as_ptr(&guard.tool_segments[0].0), seg0_before);
        }

        // Stage and COMMIT round 65: untouched round 0 & segment 0 MUST STILL keep
        // the exact same Arc allocation (0 deep clones of prior rounds/segments!).
        let live_ev = json!({
            "type": "tool_start",
            "roundNum": 65,
            "llmRound": 64,
            "toolCallId": "call-65",
            "toolName": "edit_file",
        });
        let (_, staged65) = proj.prepare_staged(&id, &[&live_ev], None).unwrap();
        proj.commit_staged(staged65.unwrap(), None);
        {
            let guard = proj.state.lock().unwrap();
            assert_eq!(guard.tool_rounds.len(), 65);
            assert_eq!(Arc::as_ptr(&guard.tool_rounds[0].0), round0_before);
            assert_eq!(Arc::as_ptr(&guard.tool_segments[0].0), seg0_before);
        }
    }
}
