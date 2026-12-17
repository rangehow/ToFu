//! Ephemeral observations for one production tool port. Never authorizes,
//! substitutes, retries or suppresses a dispatch. No serialized state is trusted.
use super::super::tool_effect::EffectState;
use super::ptc_runtime::{
    PtcLocalResult, PTC_MAX_CHILD_CALLS, PTC_MAX_RESULT_BYTES, PTC_MAX_SOURCE_BYTES,
};
use super::{CancelToken, ProductionToolPort, ToolCall, ToolRun};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

type Key = [u8; 32];
const MISSING: &str = "retained_result_unavailable";
const NO_KEEP: &str = "program_value_unavailable";

// Existing task-turn retention accounting, docs/RESOURCE_CONTROL.md.
const BYTES_PER_SLOT: usize = 64 * 1024;
const ENTRY_OVERHEAD: usize = 1024;
const MIN_TEXT_BYTES: usize = 4096;

fn binding(name: &str, args: &Value) -> Key {
    let mut args = args.clone();
    args.sort_all_objects();
    Sha256::digest(json!([name, args]).to_string()).into()
}

struct Snapshot {
    reference: String,
    body: String,
    // Only the runtime can associate a program child with a retained result.
    // Batch call ids may be caller-supplied. They never participate in this join.
    program_child: Option<Key>,
}

impl Snapshot {
    fn new(body: String) -> Self {
        // Identity only. Lookup is always relative to the live port and scope.
        Self {
            reference: format!("input_{}", crate::round::random_hex(16)),
            body,
            program_child: None,
        }
    }

    fn descriptor(&self, original: Option<&Receipt>) -> Value {
        let mut meta =
            json!({"ref": self.reference, "bytes": self.body.len(), "sourceCoverage":"unknown"});
        if let Some(r) = original {
            meta["name"] = json!(r.name);
            meta["args"] = serde_json::from_str(&r.args).expect("owned JSON arguments");
        } else {
            meta["kind"] = json!("program_value");
        }
        meta
    }
}

pub(super) struct ChildObservation<'a> {
    pub call: &'a ToolCall,
    pub args: &'a Value,
    pub from_program: bool,
    pub generation: Option<u64>,
}

fn eligible(output: &str) -> bool {
    if output.len() > PTC_MAX_RESULT_BYTES {
        return false;
    }
    if output.trim_start().starts_with(['{', '[']) {
        let Ok(v) = serde_json::from_str::<Value>(output) else {
            return false;
        };
        return !["truncated", "partial", "isError", "is_error"]
            .iter()
            .any(|k| v[*k] == true)
            && ![
                "artifactRef",
                "artifact_ref",
                "childManifest",
                "child_manifest",
                "image_url",
                "media",
            ]
            .iter()
            .any(|k| v.get(*k).is_some())
            && v.get("content")
                .and_then(Value::as_array)
                .is_none_or(|parts| {
                    !parts.iter().any(|p| {
                        matches!(
                            p["type"].as_str(),
                            Some("audio" | "image" | "video" | "resource")
                        )
                    })
                });
    }
    output.len() >= MIN_TEXT_BYTES
}

struct Receipt {
    key: Key,
    name: String,
    args: String,
    state: &'static str,
    attempts: usize,
    successes: usize,
    consecutive_failures: usize,
}

struct Entry {
    receipt: Option<Receipt>,
    input: Option<Snapshot>,
}

impl Entry {
    fn charge(&self) -> usize {
        ENTRY_OVERHEAD
            + self
                .receipt
                .as_ref()
                .map_or(0, |r| r.args.len() + r.name.len())
            + self.input.as_ref().map_or(0, |i| i.body.len())
    }
    fn matches(&self, key: &Key) -> bool {
        self.receipt.as_ref().is_some_and(|r| &r.key == key)
    }
}

#[derive(Default)]
pub(super) struct Workflow {
    scope: Option<Key>,
    entries: VecDeque<Entry>,
    bytes: usize,
    plan: Vec<Key>,
    incomplete: bool,
}

impl Workflow {
    fn push(&mut self, entry: Entry, capacity: usize) -> bool {
        let budget = capacity.saturating_mul(BYTES_PER_SLOT);
        let charge = entry.charge();
        if capacity == 0 || charge > budget {
            return false;
        }
        while self.entries.len() >= capacity || self.bytes > budget - charge {
            let dropped = self.entries.pop_front().expect("entry fits in empty bank");
            self.bytes -= dropped.charge();
            self.incomplete |= dropped.receipt.is_some();
        }
        self.bytes += charge;
        self.entries.push_back(entry);
        true
    }

    fn latest(&self, name: &str) -> Option<&Receipt> {
        self.entries
            .iter()
            .rev()
            .filter_map(|e| e.receipt.as_ref())
            .find(|r| r.name == name)
    }

    fn take_receipt(&mut self, key: &Key) -> Option<Receipt> {
        let index = self.entries.iter().position(|entry| entry.matches(key))?;
        let previous = self.entries.remove(index)?;
        self.bytes -= previous.charge();
        previous.receipt
    }

    fn capture(&mut self, mut receipt: Receipt, input: Option<Snapshot>, capacity: usize) {
        if receipt.state == "failed" {
            receipt.consecutive_failures = 1 + self
                .latest(&receipt.name)
                .map_or(0, |r| r.consecutive_failures);
        }
        if let Some(old) = self.take_receipt(&receipt.key) {
            receipt.attempts += old.attempts;
            receipt.successes += old.successes;
            // An uncertain prior effect still requires verification after a retry.
            if old.state == "unknown" {
                receipt.state = "unknown";
            }
        }
        let mut next = Entry {
            receipt: Some(receipt),
            input,
        };
        if next.charge() > capacity.saturating_mul(BYTES_PER_SLOT) {
            next.input = None;
        }
        if !self.push(next, capacity) {
            self.incomplete = true;
        }
    }

    fn summary(&self, keys: &[Key], detailed: bool) -> Value {
        // Single-key status can stop at the first hit. Index a plan once,
        // keeping the plan itself as the authority for order and duplicates.
        let receipts = self
            .entries
            .iter()
            .filter_map(|entry| entry.receipt.as_ref());
        let by_key = match keys {
            [] | [_] => None,
            _ => Some(
                receipts
                    .clone()
                    .map(|r| (&r.key, r))
                    .collect::<HashMap<_, _>>(),
            ),
        };
        let mut confirmed = 0usize;
        let mut failed = 0usize;
        let mut unknown = 0usize;
        let mut missing = 0usize;
        let mut repeated = 0usize;
        let mut items = Vec::new();
        for (index, key) in keys.iter().enumerate() {
            let receipt = match &by_key {
                Some(map) => map.get(key).copied(),
                None => receipts.clone().find(|r| &r.key == key),
            };
            let (state, count) = match receipt.map(|r| r.state) {
                Some("confirmed") => ("confirmed", &mut confirmed),
                Some("failed") => ("failed", &mut failed),
                None if !self.incomplete => ("missing", &mut missing),
                _ => ("unknown", &mut unknown),
            };
            *count += 1;
            let attempts = receipt.map_or(0, |r| r.attempts);
            repeated += usize::from(attempts > 1);
            if detailed {
                items.push(json!({
                    "index": index, "state": state, "attempts": attempts,
                    "successes": receipt.map_or(0, |r| r.successes),
                }));
            }
        }
        let mut out = json!({
            "total": keys.len(), "confirmed": confirmed, "failed": failed,
            "unknown": unknown, "missing": missing, "repeated": repeated,
            "historyIncomplete": self.incomplete
        });
        if detailed {
            out["items"] = Value::Array(items);
        }
        out
    }

    fn operations(&self) -> Value {
        #[derive(Default)]
        struct Counts {
            latest: &'static str,
            attempts: usize,
            confirmed: usize,
            failed: usize,
            unknown: usize,
            snapshots: usize,
        }
        let mut by_name = BTreeMap::<&str, Counts>::new();
        // Replacements move to the back. Count distinct bindings and attempts
        // separately so a retry cannot inflate the number of completed actions.
        for entry in &self.entries {
            let Some(r) = &entry.receipt else { continue };
            let op = by_name.entry(&r.name).or_default();
            op.latest = r.state;
            op.attempts += r.attempts;
            op.snapshots += usize::from(entry.input.is_some());
            match r.state {
                "confirmed" => op.confirmed += 1,
                "failed" => op.failed += 1,
                _ => op.unknown += 1,
            }
        }
        let operations: Vec<_> = by_name
            .into_iter()
            .map(|(name, op)| {
                json!({
                    "name":name, "latest":op.latest, "attempts":op.attempts,
                    "confirmed":op.confirmed, "failed":op.failed, "unknown":op.unknown,
                    "snapshots":op.snapshots
                })
            })
            .collect();
        json!({"operations":operations, "historyIncomplete":self.incomplete})
    }

    fn inputs(&self, args: &[Value]) -> Result<Value, String> {
        let query = match args {
            [] => json!({}),
            [Value::Object(o)] => Value::Object(o.clone()),
            _ => return Err("tools.inputs expects a query object".into()),
        };
        let name = query
            .get("name")
            .map(|v| v.as_str().ok_or("invalid name"))
            .transpose()?;
        let number = |key: &str, default| {
            query.get(key).map_or(Ok(default), |v| {
                v.as_u64()
                    .and_then(|x| usize::try_from(x).ok())
                    .ok_or("invalid page")
            })
        };
        let offset = number("offset", 0)?;
        let limit = number("limit", PTC_MAX_CHILD_CALLS)?;
        if !(1..=PTC_MAX_CHILD_CALLS).contains(&limit) {
            return Err("invalid page limit".into());
        }
        let mut total = 0;
        let mut inputs = Vec::new();
        for e in self.entries.iter().rev() {
            let Some(i) = &e.input else { continue };
            if name.is_some() && e.receipt.as_ref().map(|r| r.name.as_str()) != name {
                continue;
            }
            if total >= offset && inputs.len() < limit {
                inputs.push(i.descriptor(e.receipt.as_ref()));
            }
            total += 1;
        }
        let next = offset.saturating_add(inputs.len());
        Ok(json!({"inputs":inputs,"total":total,"nextOffset":(next<total).then_some(next)}))
    }
}

impl ProductionToolPort {
    pub(super) fn workflow_generation(&self) -> Option<u64> {
        self.mcp_client
            .as_ref()
            .map(|m| m.catalog_generation(self.owner_user_id))
    }

    fn workflow_name(&self, name: &str) -> String {
        // The normal dispatch resolver can fetch a catalog on a cold port.
        // Historical queries must never launch an MCP host or perform I/O.
        if self.executable_catalog.is_empty() {
            name.trim().to_owned()
        } else {
            self.resolve_gateway_child_tool_name(name)
        }
    }

    fn workflow_scope(&self) -> Key {
        // No cloning the catalog schemas. Revoking any member also invalidates
        // derived values, whose full dependencies cannot be inferred from JS.
        let names: BTreeSet<_> = self
            .executable_catalog
            .iter()
            .filter_map(|spec| spec["function"]["name"].as_str())
            .collect();
        let disabled: BTreeSet<_> = self.disabled_tools.iter().collect();
        let revoked: BTreeSet<_> = self.plan_mode_soft_revoked.iter().collect();
        let generation = self.workflow_generation();
        let clients: BTreeSet<_> = self.client_tools.keys().collect();
        let schemas: BTreeSet<_> = self.tool_schemas.keys().collect();
        Sha256::digest(
            json!([
                self.owner_user_id,
                self.tenant_id,
                self.task_id,
                self.conversation_id,
                self.frame_id,
                self.workspace.as_os_str().as_encoded_bytes(),
                format!("{:?}", self.session_role),
                self.dag_read_only,
                disabled,
                revoked,
                self.disabled_rules,
                names,
                clients,
                schemas,
                generation
            ])
            .to_string(),
        )
        .into()
    }

    fn active_workflow(
        &self,
        cancel: &CancelToken,
    ) -> Result<std::sync::MutexGuard<'_, Workflow>, String> {
        let scope = self.workflow_scope();
        let mut bank = self.workflow.lock().unwrap_or_else(|p| p.into_inner());
        if !self.ptc_enabled || cancel.is_cancelled() || self.task_id.is_empty() {
            *bank = Workflow::default();
            return Err(MISSING.into());
        }
        if bank.scope != Some(scope) {
            *bank = Workflow {
                scope: Some(scope),
                ..Default::default()
            };
        }
        Ok(bank)
    }

    fn admitted_binding(&self, name: &str, args: &Value, cancel: &CancelToken) -> bool {
        if !args.is_object() || name.is_empty() {
            return false;
        }
        let member = if self.executable_catalog.is_empty() {
            super::surface::all_tool_specifications_ref().contains_key(name)
                || self.client_tools.contains_key(name)
                || self.tool_schemas.contains_key(name)
                || self.mcp_client.as_ref().is_some_and(|m| {
                    m.cached_live_openai_tool_defs(self.owner_user_id)
                        .unwrap_or_default()
                        .iter()
                        .any(|s| s["function"]["name"] == name)
                })
        } else {
            self.executable_catalog
                .iter()
                .any(|s| s["function"]["name"] == name)
        };
        member
            && self
                .check_tool_admission(
                    &ToolCall {
                        id: String::new(),
                        name: name.into(),
                        arguments: args.to_string(),
                    },
                    cancel,
                )
                .is_none()
    }

    pub(super) fn record_child(
        &self,
        observation: ChildObservation<'_>,
        run: &ToolRun,
        state: EffectState,
        cancel: &CancelToken,
    ) {
        let ChildObservation {
            call,
            args,
            from_program,
            generation,
        } = observation;
        let name = call.name.as_str();
        if !self.ptc_enabled || !self.admitted_binding(name, args, cancel) {
            return;
        }
        let key = binding(name, args);
        let args = &call.arguments;
        let (state, input) = match run {
            ToolRun::Finished {
                is_error: false,
                output,
            } => (
                "confirmed",
                (args.len() <= PTC_MAX_SOURCE_BYTES && eligible(output)).then(|| {
                    let mut input = Snapshot::new(output.clone());
                    if from_program {
                        input.program_child = Some(Sha256::digest(call.id.as_bytes()).into());
                    }
                    input
                }),
            ),
            _ if state == EffectState::Unknown => ("unknown", None),
            _ => ("failed", None),
        };
        let Ok(mut bank) = self.active_workflow(cancel) else {
            return;
        };
        // Never credit an in-flight call to a newly installed catalog.
        if generation != self.workflow_generation() {
            bank.incomplete = true;
            return;
        }
        let receipt = Receipt {
            key,
            name: name.into(),
            args: if input.is_some() {
                args.clone()
            } else {
                String::new()
            },
            state,
            attempts: 1,
            successes: usize::from(state == "confirmed"),
            consecutive_failures: 0,
        };
        bank.capture(
            receipt,
            input,
            super::working_fact_files::receipt_capacity(),
        );
    }

    fn expected_actions(&self, actions: &Value, cancel: &CancelToken) -> Result<Vec<Key>, String> {
        let calls = actions
            .as_array()
            .ok_or("expected an array of {name,arguments}")?;
        let mut keys = Vec::new();
        for c in calls {
            let name = self.workflow_name(c["name"].as_str().ok_or("missing tool name")?);
            let args = &c["arguments"];
            if !self.admitted_binding(&name, args, cancel) {
                return Err("expected an available tool and exact arguments".into());
            }
            let key = binding(&name, args);
            if !keys.contains(&key) {
                if keys.len() == PTC_MAX_CHILD_CALLS {
                    return Err("plan exceeds one tool batch".into());
                }
                keys.push(key);
            }
        }
        Ok(keys)
    }

    pub(super) fn query_workflow(
        &self,
        method: &str,
        args: &[Value],
        cancel: &CancelToken,
    ) -> Result<PtcLocalResult, String> {
        let mut bank = self.active_workflow(cancel)?;
        let value = match (method, args) {
            ("keep", [v]) => {
                let body = v.to_string();
                if body.len() > PTC_MAX_RESULT_BYTES {
                    return Err(NO_KEEP.into());
                }
                let input = Snapshot::new(body);
                let meta = input.descriptor(None);
                if !bank.push(
                    Entry {
                        receipt: None,
                        input: Some(input),
                    },
                    super::working_fact_files::receipt_capacity(),
                ) {
                    return Err(NO_KEEP.into());
                }
                meta
            }
            ("inputs", _) => bank.inputs(args)?,
            ("result", _) => {
                let entry = match args {
                    [Value::Object(o)] if o.len() == 1 => {
                        let target = o.get("ref").and_then(Value::as_str).ok_or(MISSING)?;
                        bank.entries
                            .iter()
                            .find(|e| e.input.as_ref().is_some_and(|i| i.reference == target))
                    }
                    [Value::String(n), a] if a.is_object() => {
                        let key = binding(&self.workflow_name(n), a);
                        bank.entries.iter().find(|e| e.matches(&key))
                    }
                    _ => None,
                }
                .ok_or(MISSING)?;
                let input = entry.input.as_ref().ok_or(MISSING)?;
                if let Some(r) = &entry.receipt {
                    if !self.admitted_binding(
                        &r.name,
                        &serde_json::from_str(&r.args).map_err(|_| MISSING)?,
                        cancel,
                    ) {
                        return Err(MISSING.into());
                    }
                    return Ok(PtcLocalResult::Original(input.body.clone()));
                }
                serde_json::from_str(&input.body).map_err(|_| MISSING)?
            }
            ("plan" | "reconcile", [actions]) => {
                let keys = self.expected_actions(actions, cancel)?;
                let summary = bank.summary(&keys, true);
                if method == "plan" {
                    bank.plan = keys;
                }
                summary
            }
            ("reconcile", []) => bank.summary(&bank.plan, true),
            ("status", []) => bank.operations(),
            ("status", [Value::String(n), a]) if a.is_object() => {
                let key = binding(&self.workflow_name(n), a);
                bank.summary(&[key], true)
            }
            ("status", [Value::String(n)]) => {
                let name = self.workflow_name(n);
                let last = bank.latest(&name);
                json!({"name":name,"latest":last.map_or("unknown",|r|r.state),"attempts":last.map_or(0,|r|r.attempts),"consecutiveFailures":last.map_or(0,|r|r.consecutive_failures)})
            }
            _ => return Err(format!("invalid tools.{method} arguments")),
        };
        Ok(PtcLocalResult::Json(value))
    }

    pub(super) fn add_workflow_progress(
        &self,
        payload: &mut Value,
        calls: &[Value],
        cancel: &CancelToken,
    ) {
        let Ok(bank) = self.active_workflow(cancel) else {
            return;
        };
        if !bank.plan.is_empty() {
            payload["workflow"] = bank.summary(&bank.plan, false);
        }
        if let Some(completed) = payload
            .get_mut("completedCalls")
            .and_then(Value::as_array_mut)
        {
            let handles: HashMap<_, _> = bank
                .entries
                .iter()
                .filter_map(|entry| {
                    let input = entry.input.as_ref()?;
                    Some((input.program_child?, &input.reference))
                })
                .collect();
            for item in completed {
                let Some(id) = item["call_id"].as_str() else {
                    continue;
                };
                let key: Key = Sha256::digest(id.as_bytes()).into();
                if let Some(handle) = handles.get(&key) {
                    item["ref"] = json!(handle);
                }
            }
        }
        let failed: BTreeSet<_> = calls
            .iter()
            .filter(|c| c["is_error"] == true)
            .filter_map(|c| c["name"].as_str())
            .collect();
        if !failed.is_empty() {
            payload["failedTools"] = json!(failed);
            if calls.len() > 1 && payload.get("results").is_none() {
                let positions: Vec<_> = calls
                    .iter()
                    .enumerate()
                    .filter_map(|(i, c)| (c["is_error"] == true).then_some(i))
                    .collect();
                payload["failedIndexes"] = json!(positions);
            }
            let repeated: serde_json::Map<String, Value> = failed
                .iter()
                .filter_map(|name| bank.latest(name))
                .filter(|r| r.consecutive_failures > 1)
                .map(|r| (r.name.clone(), json!(r.consecutive_failures)))
                .collect();
            if !repeated.is_empty() {
                payload["repeatedFailures"] = Value::Object(repeated);
            }
            payload["guidance"] = json!("Check tools.status() for observed operations or tools.status(name,args) for one action. Missing evidence is unknown. Verify effects before retrying.");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observed(name: &str, state: &'static str) -> Receipt {
        Receipt {
            key: binding(name, &json!({})),
            name: name.into(),
            args: "{}".into(),
            state,
            attempts: 1,
            successes: usize::from(state == "confirmed"),
            consecutive_failures: 0,
        }
    }

    #[test]
    fn partial_or_external_results_cannot_claim_to_be_complete_inputs() {
        for excluded in [
            r#"{"truncated":true}"#,
            r#"{"partial":true}"#,
            r#"{"artifactRef":"tool-result:any"}"#,
            r#"{"childManifest":[]}"#,
            r#"{"content":[{"type":"image","data":"body"}]}"#,
            r#"{"isError":true}"#,
            "short response",
            "{invalid",
        ] {
            assert!(!eligible(excluded), "{excluded}");
        }
        for eligible_data in [
            "[]",
            r#"{"items":[9007199254740993]}"#,
            &"x".repeat(MIN_TEXT_BYTES),
        ] {
            assert!(eligible(eligible_data));
        }
        assert!(!eligible(&"x".repeat(PTC_MAX_RESULT_BYTES + 1)));
    }

    #[test]
    fn retention_eviction_invalidates_receipts_and_oversized_keep_is_atomic() {
        let mut bank = Workflow::default();
        let capacity = 16;
        let first = observed("first", "confirmed");
        let key = first.key;
        bank.capture(first, Some(Snapshot::new("[]".into())), capacity);
        for _ in 0..12 {
            assert!(bank.push(
                Entry {
                    receipt: None,
                    input: Some(Snapshot::new("x".repeat(150_000)))
                },
                capacity
            ));
        }
        assert_eq!(bank.entries.len(), 6);
        assert_eq!(bank.bytes, 6 * (150_000 + ENTRY_OVERHEAD));
        assert_eq!(bank.summary(&[key], true)["unknown"], 1);
        let before = bank.inputs(&[]).unwrap();
        assert!(!bank.push(
            Entry {
                receipt: None,
                input: Some(Snapshot::new("x".repeat(PTC_MAX_RESULT_BYTES)))
            },
            capacity
        ));
        assert_eq!(bank.inputs(&[]).unwrap(), before);
        for _ in 0..capacity {
            bank.push(
                Entry {
                    receipt: None,
                    input: Some(Snapshot::new("0".into())),
                },
                capacity,
            );
        }
        assert_eq!(bank.entries.len(), capacity);
        assert_eq!(bank.bytes, capacity * (ENTRY_OVERHEAD + 1));
    }

    #[test]
    fn summary_counts_each_planned_occurrence_in_order() {
        let mut bank = Workflow::default();
        for (name, state) in [("a", "failed"), ("a", "confirmed"), ("b", "failed")] {
            bank.capture(observed(name, state), None, 4);
        }
        let keys = ["b", "a", "absent", "a"].map(|name| binding(name, &json!({})));
        let mut detail = bank.summary(&keys, true);
        let items = detail.as_object_mut().unwrap().remove("items").unwrap();
        assert_eq!(items[0]["state"], "failed");
        assert_eq!(items[2]["state"], "missing");
        assert_eq!(
            items[3],
            json!({"index":3,"state":"confirmed","attempts":2,"successes":1})
        );
        assert_eq!(detail, bank.summary(&keys, false));
        assert_eq!(
            detail,
            json!({"total":4,"confirmed":2,"failed":1,"unknown":0,
            "missing":1,"repeated":2,"historyIncomplete":false})
        );
    }

    #[test]
    fn summary_counts_distinct_bindings_and_keeps_unknown_states_unconfirmed() {
        let mut bank = Workflow::default();
        let mut keys = Vec::new();
        for (name, state) in [
            ("save", "confirmed"),
            ("send", "failed"),
            ("check", "unrecognized"),
        ] {
            let entry = observed(name, state);
            keys.push(entry.key);
            bank.capture(entry, None, 16);
        }
        bank.capture(observed("send", "failed"), None, 16);
        keys.push(binding("absent", &json!({})));
        let mut detailed = bank.summary(&keys, true);
        assert_eq!(detailed["items"][2]["state"], "unknown");
        assert_eq!(detailed["items"][1]["attempts"], 2);
        detailed.as_object_mut().unwrap().remove("items");
        assert_eq!(detailed, bank.summary(&keys, false));
        assert_eq!(
            detailed,
            json!({
                "total":4, "confirmed":1, "failed":1, "unknown":1, "missing":1,
                "repeated":1, "historyIncomplete":false
            })
        );
    }

    #[test]
    fn a_successful_retry_cannot_prove_the_first_write_was_lost() {
        let mut bank = Workflow::default();
        let first = observed("submit", "unknown");
        let key = first.key;
        bank.capture(first, None, 16);
        bank.capture(observed("submit", "confirmed"), None, 16);
        let status = bank.summary(&[key], true);
        assert_eq!(status["confirmed"], 0);
        assert_eq!(status["unknown"], 1);
        assert_eq!(status["repeated"], 1);
        assert_eq!(status["items"][0]["successes"], 1);
    }

    #[test]
    fn cancelled_scope_erases_snapshots_and_rejects_new_admission() {
        let dir = tempfile::tempdir().unwrap();
        let port = ProductionToolPort::new(dir.path().into(), 1, "owner", None, None);
        let cancel = CancelToken::new();
        let args = [json!({"test":true})];
        port.query_workflow("keep", &args, &cancel).unwrap();
        cancel.cancel("stopped");
        assert!(port.query_workflow("inputs", &[], &cancel).is_err());
        assert!(port.query_workflow("keep", &args, &cancel).is_err());
        assert!(port.workflow.lock().unwrap().entries.is_empty());
    }
}
