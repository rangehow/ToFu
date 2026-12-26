//! Resident background compaction and storage-backed context ledger port.
//!
//! Single-authority re-export of [`tofu_core_rs::engine::ledger_runtime`] so
//! `execution_host` and `tofu-engine serve` share one implementation,
//! one process-wide compaction pool, and one executable test specification.

use std::sync::Arc;

use serde_json::{json, Map, Value};
use tofu_front_host::push::hub::PushHub;

pub use tofu_core_rs::engine::ledger_runtime::{
    ClientCompactionStorage, CompactionEventHook, CompactionEventObserver, CompactionStorage,
    CompactionSummarizer, CompactionUsageHook, CompactionUsageObserver, LedgerStorageConfig,
    NoModelSummarizer, ProviderCompactionSummarizer, ResidentCompactionWorker,
    ScopedCompactionHandle, StorageLedgerPort, COMPACTION_QUEUE_DEPTH, COMPACTION_WORKER_THREADS,
    SUMMARIZER_ATTEMPTS,
};

/// Contracted PushHub channel for manual and background compaction updates.
pub const COMPACTION_PUSH_CHANNEL: &str = "compaction";

/// Deliver a contracted `summary_start` frame on channel `"compaction"`.
pub fn deliver_summary_start(
    push: &PushHub,
    owner_user_id: u64,
    conversation_id: &str,
    archive_id: Option<Value>,
) -> usize {
    let conv = conversation_id.trim();
    if owner_user_id == 0 || conv.is_empty() {
        return 0;
    }
    push.deliver_lazy(
        COMPACTION_PUSH_CHANNEL,
        conv,
        &owner_user_id.to_string(),
        None,
        move || {
            let mut frame = Map::new();
            frame.insert("channel".to_owned(), json!(COMPACTION_PUSH_CHANNEL));
            frame.insert("task".to_owned(), json!(conv));
            frame.insert("type".to_owned(), json!("summary_start"));
            if let Some(archive_id) = archive_id {
                frame.insert("archiveId".to_owned(), archive_id);
            }
            Arc::from(Value::Object(frame).to_string())
        },
    )
}

/// Deliver a contracted `summary_delta` frame on channel `"compaction"`.
pub fn deliver_summary_delta(
    push: &PushHub,
    owner_user_id: u64,
    conversation_id: &str,
    archive_id: Option<Value>,
    text: &str,
) -> usize {
    let conv = conversation_id.trim();
    if owner_user_id == 0 || conv.is_empty() || text.is_empty() {
        return 0;
    }
    push.deliver_lazy(
        COMPACTION_PUSH_CHANNEL,
        conv,
        &owner_user_id.to_string(),
        None,
        move || {
            let mut frame = Map::new();
            frame.insert("channel".to_owned(), json!(COMPACTION_PUSH_CHANNEL));
            frame.insert("task".to_owned(), json!(conv));
            frame.insert("type".to_owned(), json!("summary_delta"));
            frame.insert("text".to_owned(), json!(text));
            if let Some(archive_id) = archive_id {
                frame.insert("archiveId".to_owned(), archive_id);
            }
            Arc::from(Value::Object(frame).to_string())
        },
    )
}

/// Deliver a contracted `summary_done` frame on channel `"compaction"`.
pub fn deliver_summary_done(
    push: &PushHub,
    owner_user_id: u64,
    conversation_id: &str,
    payload: &Value,
) -> usize {
    let conv = conversation_id.trim();
    if owner_user_id == 0 || conv.is_empty() {
        return 0;
    }
    push.deliver_lazy(
        COMPACTION_PUSH_CHANNEL,
        conv,
        &owner_user_id.to_string(),
        None,
        move || {
            let mut frame = Map::new();
            frame.insert("channel".to_owned(), json!(COMPACTION_PUSH_CHANNEL));
            frame.insert("task".to_owned(), json!(conv));
            frame.insert("type".to_owned(), json!("summary_done"));
            if let Some(archive_id) = payload.get("archiveId") {
                frame.insert("archiveId".to_owned(), archive_id.clone());
            }
            for key in ["tokensBefore", "tokensAfter", "msgsBefore", "msgsAfter"] {
                if let Some(val) = payload.get(key).and_then(Value::as_i64) {
                    frame.insert(key.to_owned(), json!(val));
                }
            }
            if let Some(kind) = payload.get("tokenCountKind").and_then(Value::as_str) {
                frame.insert("tokenCountKind".to_owned(), json!(kind));
            }
            if let Some(pct) = payload.get("reductionPct").and_then(Value::as_number) {
                frame.insert("reductionPct".to_owned(), Value::Number(pct.clone()));
            }
            if let Some(receipt) = payload.get("receipt").and_then(Value::as_object) {
                frame.insert("receipt".to_owned(), Value::Object(receipt.clone()));
            }
            Arc::from(Value::Object(frame).to_string())
        },
    )
}

/// Deliver a contracted `summary_failed` frame on channel `"compaction"`.
pub fn deliver_summary_failed(
    push: &PushHub,
    owner_user_id: u64,
    conversation_id: &str,
    archive_id: Option<Value>,
    reason: &str,
    receipt: Option<Map<String, Value>>,
) -> usize {
    let conv = conversation_id.trim();
    if owner_user_id == 0 || conv.is_empty() {
        return 0;
    }
    push.deliver_lazy(
        COMPACTION_PUSH_CHANNEL,
        conv,
        &owner_user_id.to_string(),
        None,
        move || {
            let mut frame = Map::new();
            frame.insert("channel".to_owned(), json!(COMPACTION_PUSH_CHANNEL));
            frame.insert("task".to_owned(), json!(conv));
            frame.insert("type".to_owned(), json!("summary_failed"));
            if let Some(archive_id) = archive_id {
                frame.insert("archiveId".to_owned(), archive_id);
            }
            if !reason.trim().is_empty() {
                frame.insert("reason".to_owned(), json!(reason.trim()));
            }
            if let Some(receipt) = receipt {
                frame.insert("receipt".to_owned(), Value::Object(receipt));
            }
            Arc::from(Value::Object(frame).to_string())
        },
    )
}

/// Build a [`CompactionEventHook`] for [`ResidentCompactionWorker`] that
/// forwards background ledger compaction lifecycle transitions to [`PushHub`]
/// as contracted `summary_start` / `summary_done` / `summary_failed` frames.
pub fn push_compaction_event_hook(push: Arc<PushHub>, owner_user_id: u64) -> CompactionEventHook {
    Arc::new(move |event_kind: &str, payload: Value| {
        let Some(conversation_id) = payload
            .get("conversationId")
            .or_else(|| payload.get("conversation_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            return;
        };
        let archive_id = payload
            .get("archiveId")
            .or_else(|| payload.get("episodeId"))
            .or_else(|| payload.get("eraId"))
            .cloned();
        match event_kind {
            "compaction" | "compaction_start" | "summary_start" => {
                deliver_summary_start(&push, owner_user_id, conversation_id, archive_id);
            }
            "compaction_done" | "summary_done" => {
                let mut done = Map::new();
                if let Some(archive_id) = archive_id {
                    done.insert("archiveId".to_owned(), archive_id);
                }
                if let Some(obj) = payload.as_object() {
                    if let Some(receipt) = obj.get("receipt").and_then(Value::as_object) {
                        done.insert("receipt".to_owned(), Value::Object(receipt.clone()));
                    } else {
                        let mut receipt = Map::new();
                        receipt.insert("trigger".to_owned(), json!("background_ledger"));
                        receipt.insert("status".to_owned(), json!("completed"));
                        if let Some(range) = obj.get("coveredSeqRange") {
                            receipt.insert("coveredSeqRange".to_owned(), range.clone());
                        }
                        if let Some(range) = obj.get("coveredEpisodeRange") {
                            receipt.insert("coveredEpisodeRange".to_owned(), range.clone());
                        }
                        done.insert("receipt".to_owned(), Value::Object(receipt));
                    }
                    for key in [
                        "tokensBefore",
                        "tokensAfter",
                        "tokenCountKind",
                        "msgsBefore",
                        "msgsAfter",
                        "reductionPct",
                    ] {
                        if let Some(val) = obj.get(key) {
                            done.insert(key.to_owned(), val.clone());
                        }
                    }
                }
                deliver_summary_done(&push, owner_user_id, conversation_id, &Value::Object(done));
            }
            "compaction_failed" | "summary_failed" => {
                let reason = payload
                    .get("reason")
                    .or_else(|| payload.get("error"))
                    .and_then(Value::as_str)
                    .unwrap_or("compaction_summary_failed");
                let receipt = payload
                    .get("receipt")
                    .and_then(Value::as_object)
                    .cloned()
                    .or_else(|| {
                        let mut r = Map::new();
                        r.insert("trigger".to_owned(), json!("background_ledger"));
                        r.insert("status".to_owned(), json!("failed"));
                        r.insert("reason".to_owned(), json!(reason));
                        Some(r)
                    });
                deliver_summary_failed(
                    &push,
                    owner_user_id,
                    conversation_id,
                    archive_id,
                    reason,
                    receipt,
                );
            }
            _ => {}
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Map, Value};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::Duration;
    use tofu_core_rs::engine::cancel::CancelToken;
    use tofu_core_rs::engine::ports::{
        CompactionWorkerPort, LedgerFrame, ProviderPort, ProviderRequest, StreamItem,
    };
    use tofu_core_rs::engine::types::ProviderOutcome;
    use tofu_storage_client::StorageError;

    struct FakeStorage {
        slice: Value,
        blocks: bool,
        entered: Mutex<bool>,
        entered_cv: Condvar,
        release: Mutex<bool>,
        release_cv: Condvar,
        stale_cas: bool,
        sealed: Mutex<Vec<Map<String, Value>>>,
        follow_up_episode: Mutex<Option<Value>>,
        follow_up_era: Mutex<Option<Value>>,
        era_sealed: Mutex<Vec<Map<String, Value>>>,
    }

    impl FakeStorage {
        fn new(slice: Value, blocks: bool, stale_cas: bool) -> Self {
            Self {
                slice,
                blocks,
                entered: Mutex::new(false),
                entered_cv: Condvar::new(),
                release: Mutex::new(false),
                release_cv: Condvar::new(),
                stale_cas,
                sealed: Mutex::new(Vec::new()),
                follow_up_episode: Mutex::new(None),
                follow_up_era: Mutex::new(None),
                era_sealed: Mutex::new(Vec::new()),
            }
        }

        fn with_follow_ups(self, episode: Option<Value>, era: Option<Value>) -> Self {
            *self.follow_up_episode.lock().unwrap() = episode;
            *self.follow_up_era.lock().unwrap() = era;
            self
        }

        fn wait_entered(&self) {
            let mut entered = self.entered.lock().unwrap();
            while !*entered {
                entered = self.entered_cv.wait(entered).unwrap();
            }
        }

        fn release(&self) {
            *self.release.lock().unwrap() = true;
            self.release_cv.notify_all();
        }

        fn sealed(&self) -> Vec<Map<String, Value>> {
            self.sealed.lock().unwrap().clone()
        }

        fn era_sealed(&self) -> Vec<Map<String, Value>> {
            self.era_sealed.lock().unwrap().clone()
        }
    }

    impl CompactionStorage for FakeStorage {
        fn load_slice(&self, payload: &Map<String, Value>) -> Result<Value, StorageError> {
            *self.entered.lock().unwrap() = true;
            self.entered_cv.notify_all();
            if self.blocks {
                let mut release = self.release.lock().unwrap();
                while !*release {
                    release = self.release_cv.wait(release).unwrap();
                }
            }
            if payload.get("kind").and_then(Value::as_str) == Some("era_episodes") {
                return Ok(json!({
                    "episodes": [{
                        "episode_id": 1,
                        "covered_seq_range": [1, 70],
                        "objective_narrative": "ep 1",
                        "pinned_decisions": [],
                        "touched_files_and_symbols": [],
                        "unresolved_threads": [],
                        "anchor_terms": []
                    }]
                }));
            }
            if payload.get("seq_start").and_then(Value::as_u64) == Some(71) {
                return Ok(json!({
                    "items": [{
                        "seq_no": 71,
                        "role_tag": "user",
                        "tool_name": null,
                        "is_error": false,
                        "l1_stub_text": "second slice",
                        "tool_calls_l1": []
                    }],
                    "actual_seq_end": 100,
                    "truncated": false
                }));
            }
            Ok(self.slice.clone())
        }

        fn seal_episode(
            &self,
            payload: &Map<String, Value>,
            _command_id: &str,
        ) -> Result<Value, StorageError> {
            self.sealed.lock().unwrap().push(payload.clone());
            if self.stale_cas {
                Err(StorageError::new("database_conflict", "StaleCasRejected"))
            } else {
                let next_ep = self.follow_up_episode.lock().unwrap().take();
                let next_era = self.follow_up_era.lock().unwrap().take();
                Ok(json!({
                    "episode_id": 1,
                    "sealed_seq": 70,
                    "soft_seal_ticket": next_ep,
                    "era_rollup_ticket": next_era,
                }))
            }
        }

        fn seal_era(
            &self,
            payload: &Map<String, Value>,
            _command_id: &str,
        ) -> Result<Value, StorageError> {
            self.era_sealed.lock().unwrap().push(payload.clone());
            if self.stale_cas {
                Err(StorageError::new("database_conflict", "StaleCasRejected"))
            } else {
                Ok(json!({"era_id": 1}))
            }
        }
    }

    fn frame() -> LedgerFrame {
        LedgerFrame {
            owner_user_id: 11,
            conversation_id: "conv".to_owned(),
            frame_id: 0,
        }
    }

    fn episode_ticket() -> Value {
        json!({
            "expected_prev_sealed_seq": 0,
            "seal_seq_range": [1, 100]
        })
    }

    fn episode_slice() -> Value {
        json!({
            "items": [{
                "seq_no": 1,
                "role_tag": "user",
                "tool_name": null,
                "is_error": false,
                "l1_stub_text": "hello",
                "tool_calls_l1": []
            }],
            "actual_seq_end": 70,
            "truncated": true
        })
    }

    #[test]
    fn a_truncated_slice_seals_its_complete_group_right_edge() {
        let storage = Arc::new(FakeStorage::new(episode_slice(), false, false));
        let worker = ResidentCompactionWorker::new(
            storage.clone(),
            Arc::new(NoModelSummarizer),
            None,
            LedgerStorageConfig::default(),
        );
        assert!(worker.enqueue_soft_episode(&frame(), &episode_ticket()));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while storage.sealed().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let sealed = storage.sealed();
        assert_eq!(sealed.len(), 1);
        assert_eq!(sealed[0]["covered_seq_range"], json!([1, 70]));
        assert_eq!(sealed[0]["fallback_deterministic"], json!(true));
        drop(worker);
    }

    #[test]
    fn one_inflight_job_per_frame_suppresses_a_second_ticket() {
        let storage = Arc::new(FakeStorage::new(episode_slice(), true, false));
        let worker = ResidentCompactionWorker::new(
            storage.clone(),
            Arc::new(NoModelSummarizer),
            None,
            LedgerStorageConfig::default(),
        );
        assert!(worker.enqueue_soft_episode(&frame(), &episode_ticket()));
        storage.wait_entered();
        assert!(
            !worker.enqueue_soft_episode(&frame(), &episode_ticket()),
            "the same frame's episode job is already in flight"
        );
        storage.release();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while storage.sealed().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(storage.sealed().len(), 1);
        drop(worker);
    }

    struct JsonProvider {
        reply: String,
        calls: Arc<AtomicUsize>,
    }

    impl ProviderPort for JsonProvider {
        fn stream(
            &self,
            _request: &ProviderRequest,
            on_item: &mut dyn FnMut(StreamItem),
            _cancel: &CancelToken,
        ) -> ProviderOutcome {
            self.calls.fetch_add(1, Ordering::SeqCst);
            on_item(StreamItem::Text(self.reply.clone()));
            ProviderOutcome::Completed {
                text: self.reply.clone(),
                tool_calls: Vec::new(),
                finish_reason: "stop".to_owned(),
                usage: json!({"prompt_tokens": 42, "completion_tokens": 18}),
                reasoning_blocks: Vec::new(),
            }
        }
    }

    fn provider_worker(
        reply: &str,
    ) -> (
        Arc<FakeStorage>,
        Arc<JsonProvider>,
        ResidentCompactionWorker,
    ) {
        let storage = Arc::new(FakeStorage::new(episode_slice(), false, false));
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(JsonProvider {
            reply: reply.to_owned(),
            calls: Arc::clone(&calls),
        });
        let worker = ResidentCompactionWorker::new(
            storage.clone(),
            Arc::new(ProviderCompactionSummarizer::new(
                provider.clone(),
                "summary-model",
            )),
            None,
            LedgerStorageConfig::default(),
        );
        (storage, provider, worker)
    }

    #[test]
    fn a_provider_summary_is_validated_and_sealed_without_fallback() {
        let reply = r#"{"schema_version":"tofu.episode-seal/v1","covered_seq_start":1,"covered_seq_end":70,"objective_narrative":"model summary","pinned_decisions":[],"rejected_alternatives":[],"touched_files_and_symbols":[],"unresolved_threads":[],"anchor_terms":[]}"#;
        let (storage, provider, worker) = provider_worker(reply);
        assert!(worker.enqueue_soft_episode(&frame(), &episode_ticket()));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while storage.sealed().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let sealed = storage.sealed();
        assert_eq!(sealed.len(), 1);
        assert_eq!(
            sealed[0]["episode_payload"]["objective_narrative"],
            "model summary"
        );
        assert!(
            sealed[0].get("fallback_deterministic").is_none(),
            "a validated provider summary must not be replaced by the fallback"
        );
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
        drop(worker);
    }

    #[test]
    fn invalid_model_output_retries_twice_then_seals_deterministically() {
        let (storage, provider, worker) = provider_worker("not a seal object");
        assert!(worker.enqueue_soft_episode(&frame(), &episode_ticket()));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while storage.sealed().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let sealed = storage.sealed();
        assert_eq!(sealed.len(), 1);
        assert_eq!(sealed[0]["fallback_deterministic"], json!(true));
        assert_eq!(
            provider.calls.load(Ordering::SeqCst),
            SUMMARIZER_ATTEMPTS,
            "the worker must make exactly the bounded summary attempts before fallback"
        );
        drop(worker);
    }

    #[test]
    fn a_stale_cas_result_is_dropped_without_a_background_error() {
        let storage = Arc::new(FakeStorage::new(episode_slice(), false, true));
        let worker = ResidentCompactionWorker::new(
            storage.clone(),
            Arc::new(NoModelSummarizer),
            None,
            LedgerStorageConfig::default(),
        );
        assert!(worker.enqueue_soft_episode(&frame(), &episode_ticket()));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while storage.sealed().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(storage.sealed().len(), 1);
        assert_eq!(worker.last_error(), None);
        drop(worker);
    }

    #[test]
    fn shared_pool_chains_followup_tickets_and_survives_handle_drop() {
        let storage = Arc::new(
            FakeStorage::new(episode_slice(), false, false).with_follow_ups(
                Some(json!({
                    "expected_prev_sealed_seq": 70,
                    "seal_seq_range": [71, 100]
                })),
                Some(json!({
                    "expected_prev_era_covered_ep": 0,
                    "episode_range": [1, 16]
                })),
            ),
        );
        let pool = ResidentCompactionWorker::new_shared(storage.clone());
        let handle = pool.scoped_handle(
            Arc::new(NoModelSummarizer),
            None,
            LedgerStorageConfig::default(),
        );
        assert!(handle.enqueue_soft_episode(&frame(), &episode_ticket()));
        // Dropping the per-task handle must not block or cancel in-flight work.
        drop(handle);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while (storage.sealed().len() < 2 || storage.era_sealed().is_empty())
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            storage.sealed().len(),
            2,
            "follow-up soft_seal_ticket must be chained automatically"
        );
        assert_eq!(
            storage.era_sealed().len(),
            1,
            "follow-up era_rollup_ticket must be chained automatically"
        );
    }

    #[test]
    fn provider_summarizer_meters_usage_and_config_selects_presets() {
        let metered = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let metered_clone = Arc::clone(&metered);
        let provider = Arc::new(JsonProvider {
            reply: r#"{"schema_version":"tofu.episode-seal/v1","covered_seq_start":1,"covered_seq_end":70,"objective_narrative":"ok","pinned_decisions":[],"rejected_alternatives":[],"touched_files_and_symbols":[],"unresolved_threads":[],"anchor_terms":[]}"#.to_owned(),
            calls: Arc::new(AtomicUsize::new(0)),
        });
        let summarizer = ProviderCompactionSummarizer::new(provider, "cheap-model")
            .with_usage_hook(Arc::new(move |model, usage| {
                metered_clone
                    .lock()
                    .unwrap()
                    .push((model.to_owned(), usage.clone()));
            }));
        assert!(summarizer.summarize_episode("slice", (1, 70)).is_some());
        let observed = metered.lock().unwrap();
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0].0, "cheap-model");
        assert_eq!(observed[0].1["prompt_tokens"], 42);

        let chat =
            LedgerStorageConfig::select(Some(200_000), 4096, 8000, None, None, 0, false, false);
        assert_eq!(chat.policy, "ordinary_chat");
        assert!(chat.b_hist_tokens < 200_000 - 12_000);
        let coding =
            LedgerStorageConfig::select(Some(200_000), 4096, 8000, None, None, 0, false, true);
        assert_eq!(coding.policy, "coding_react");
        let coord = LedgerStorageConfig::select(
            Some(200_000),
            4096,
            8000,
            None,
            Some("project_coordinator_l1"),
            0,
            false,
            true,
        );
        assert_eq!(coord.policy, "autopilot_workflow");
        let subframe =
            LedgerStorageConfig::select(Some(200_000), 4096, 8000, None, None, 3, false, true);
        assert_eq!(subframe.policy, "subagent_swarm");
    }

    #[test]
    fn push_compaction_event_hook_delivers_contracted_frames_with_owner_isolation() {
        use tofu_contracts::generated_events_v1::ContractedPushFrame;
        use tofu_front_host::push::client::{Outgoing, PushClient};

        let hub = Arc::new(PushHub::new());
        let owner11 = Arc::new(PushClient::new("11".into(), "c-11".into(), 64));
        let owner99 = Arc::new(PushClient::new("99".into(), "c-99".into(), 64));
        let sid11 = hub
            .register(Arc::clone(&owner11), hub.generation())
            .unwrap();
        let sid99 = hub
            .register(Arc::clone(&owner99), hub.generation())
            .unwrap();
        hub.subscribe(sid11, COMPACTION_PUSH_CHANNEL, "*");
        hub.subscribe(sid99, COMPACTION_PUSH_CHANNEL, "*");

        let storage = Arc::new(FakeStorage::new(episode_slice(), false, false));
        let hook = push_compaction_event_hook(Arc::clone(&hub), 11);
        let worker = ResidentCompactionWorker::new(
            storage.clone(),
            Arc::new(NoModelSummarizer),
            Some(Arc::clone(&hook)),
            LedgerStorageConfig::default(),
        );
        assert!(worker.enqueue_soft_episode(&frame(), &episode_ticket()));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while storage.sealed().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(worker);

        // Also test summary_failed emission through the same hook.
        hook(
            "compaction_failed",
            json!({
                "conversationId": "conv",
                "archiveId": "ep-fail",
                "reason": "compaction_summary_failed"
            }),
        );

        assert!(
            owner99.try_next().is_none(),
            "foreign owner must receive zero compaction push frames"
        );
        let mut parsed = Vec::new();
        while let Some(Outgoing::Text(text)) = owner11.try_next() {
            let value: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(value["channel"], COMPACTION_PUSH_CHANNEL);
            assert_eq!(value["task"], "conv");
            parsed.push(
                serde_json::from_value::<ContractedPushFrame>(value.clone())
                    .unwrap_or_else(|e| panic!("invalid ContractedPushFrame {value}: {e}")),
            );
        }
        assert!(
            parsed
                .iter()
                .any(|f| matches!(f, ContractedPushFrame::SummaryStart(_))),
            "missing summary_start: {parsed:?}"
        );
        assert!(
            parsed
                .iter()
                .any(|f| matches!(f, ContractedPushFrame::SummaryDone(_))),
            "missing summary_done: {parsed:?}"
        );
        assert!(
            parsed.iter().any(|f| matches!(
                f,
                ContractedPushFrame::SummaryFailed(fail)
                    if fail.reason.as_deref() == Some("compaction_summary_failed")
            )),
            "missing summary_failed: {parsed:?}"
        );
    }
}
