//! Read-time lead deliverables from the owning conversation, artifact and project records.

use super::{
    load_committed_history_entries, normalize_project_path, report_links_prefix, ProjectRouteError,
};
use crate::routes::{sorted_json_sha256_hex, NativeRoutes, RouteStorageError};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::sync::OnceLock;
use tofu_channels_router::router::relay_forwarding::notice_references;
use tofu_contracts::coordinator_report;
use tofu_turn_lifecycle::deliverables;

const TURN_FACTS_CACHE_NAMESPACE: &str = "lead_deliverables_turn_facts_v1";
const TURN_FACTS_CACHE_VERSION: u32 = 1;
/// Matches `tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES` and SQL authority's
/// 200-char receipt `command_id` limit (stricter than storage.v2's 256-byte wire limit).
const MAX_RECEIPT_COMMAND_ID_BYTES: usize = 200;

struct Contract {
    page_size: usize,
    title_max: usize,
    summary_max: usize,
    report_kinds: Vec<String>,
}

fn contract() -> &'static Contract {
    static CONTRACT: OnceLock<Contract> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        let schema: Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../contracts/project_coordination_v1.schema.json"
        )))
        .expect("valid project coordination schema");
        let definitions = &schema["$defs"];
        let item = &definitions["deliverableItem"]["properties"];
        let size = |value: &Value| value.as_u64().expect("deliverables contract bound") as usize;
        Contract {
            page_size: size(&definitions["deliverablePage"]["properties"]["items"]["maxItems"]),
            title_max: size(&item["title"]["maxLength"]),
            summary_max: size(&item["summary"]["maxLength"]),
            report_kinds: item["reportKind"]["enum"]
                .as_array()
                .expect("contract report kinds")
                .iter()
                .map(|kind| kind.as_str().expect("report kind string").to_owned())
                .collect(),
        }
    })
}

fn invalid_result(operation: &str, message: &str) -> RouteStorageError {
    RouteStorageError::new(
        "database_protocol_error",
        message,
        false,
        None,
        Some(operation.to_owned()),
    )
}

fn inaccessible(error: &RouteStorageError) -> bool {
    matches!(
        error.code.as_str(),
        "database_forbidden" | "database_not_found"
    )
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct TurnFacts {
    items: Vec<Value>,
    seen: BTreeSet<String>,
    receipts: Map<String, Value>,
    references: Vec<Value>,
    turn_of_artifact: Map<String, Value>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedTurnFacts {
    version: u32,
    owner: i64,
    conversation_id: String,
    project_path: String,
    watermark_ordinal: i64,
    watermark_turn_id: String,
    facts: TurnFacts,
}

fn cache_key(owner: i64, conversation: &str) -> String {
    format!("{owner}:{conversation}")
}

fn is_settled_turn(turn: &Value) -> bool {
    match turn.get("status").and_then(Value::as_str) {
        Some(
            "completed" | "failed" | "interrupted" | "aborted" | "cancelled" | "truncated"
            | "stopped" | "error",
        ) => true,
        Some(_) => false,
        None => turn.get("settlement").is_some_and(Value::is_object),
    }
}

impl TurnFacts {
    /// Fold one turn in **ascending ordinal order**:
    /// - Newer report receipts supersede older ones (`insert`).
    /// - Artifact provenance keeps the earliest producing turn (`or_insert`).
    /// - Report turn IDs are deduplicated via `seen`.
    fn record_ascending(&mut self, turn: Value, project: &str) {
        let spec = contract();
        if !deliverables::report_kind(&turn, &spec.report_kinds).is_empty() {
            if let Some(id) = turn["turnId"].as_str() {
                if self.seen.insert(id.to_owned()) {
                    self.items.push(deliverables::report_item(
                        &turn,
                        project,
                        &[],
                        &[],
                        &spec.report_kinds,
                        spec.title_max,
                        spec.summary_max,
                    ));
                }
            }
            return;
        }
        let projection = &turn["projection"];
        for (id, receipt) in deliverables::report_receipts(projection) {
            self.receipts.insert(id, receipt);
        }
        let mut artifact_ids = Vec::new();
        let mut texts = Vec::new();
        deliverables::scan_turn_projection(projection, &mut artifact_ids, &mut texts);
        for id in artifact_ids {
            self.turn_of_artifact
                .entry(id)
                .or_insert_with(|| json!({"turnId": turn["turnId"], "ordinal": turn["ordinal"]}));
        }
        self.references
            .extend(texts.iter().flat_map(|text| notice_references(text)));
    }
}

async fn load_cached_turn_facts(
    routes: &NativeRoutes,
    owner: i64,
    conversation: &str,
    project: &str,
) -> (Option<CachedTurnFacts>, u64) {
    let payload = Map::from_iter([
        ("namespace".into(), json!(TURN_FACTS_CACHE_NAMESPACE)),
        ("key".into(), json!(cache_key(owner, conversation))),
        ("user_id".into(), json!(owner)),
    ]);
    let Ok(Value::Object(row)) = routes.query("record.get", payload).await else {
        return (None, 0);
    };
    let version = row.get("version").and_then(Value::as_u64).unwrap_or(0);
    let Some(value) = row.get("value") else {
        return (None, version);
    };
    let Ok(cached) = serde_json::from_value::<CachedTurnFacts>(value.clone()) else {
        return (None, version);
    };
    if cached.version != TURN_FACTS_CACHE_VERSION
        || cached.owner != owner
        || cached.conversation_id != conversation
        || cached.project_path != project
        || cached.watermark_turn_id.is_empty()
    {
        return (None, version);
    }
    (Some(cached), version)
}

fn turn_facts_put_command_id(
    owner: i64,
    conversation_id: &str,
    watermark_ordinal: i64,
    watermark_turn_id: &str,
    expected_version: u64,
    payload: Map<String, Value>,
) -> (Map<String, Value>, String) {
    let mut envelope = Map::with_capacity(3);
    envelope.insert(
        "operation".to_owned(),
        Value::String("record.put".to_owned()),
    );
    envelope.insert("owner_user_id".to_owned(), Value::from(owner));
    envelope.insert("payload".to_owned(), Value::Object(payload));
    let envelope = Value::Object(envelope);
    let digest = sorted_json_sha256_hex(&envelope);
    let mut payload_out = Map::new();
    if let Value::Object(mut map) = envelope {
        if let Some(Value::Object(inner)) = map.remove("payload") {
            payload_out = inner;
        }
    }
    let candidate = format!(
        "lead-deliverables-facts:{owner}:{conversation_id}:{watermark_ordinal}:{watermark_turn_id}:{expected_version}:{}",
        &digest[..16],
    );
    let cmd_id =
        if candidate.len() <= MAX_RECEIPT_COMMAND_ID_BYTES && !candidate.as_bytes().contains(&0) {
            candidate
        } else {
            format!("lead-deliverables-facts:{owner}:{digest}")
        };
    (payload_out, cmd_id)
}

async fn store_cached_turn_facts(
    routes: &NativeRoutes,
    owner: i64,
    cached: &CachedTurnFacts,
    expected_version: u64,
) {
    let Ok(value) = serde_json::to_value(cached) else {
        return;
    };
    let payload = Map::from_iter([
        ("namespace".into(), json!(TURN_FACTS_CACHE_NAMESPACE)),
        (
            "key".into(),
            json!(cache_key(owner, &cached.conversation_id)),
        ),
        ("user_id".into(), json!(owner)),
        ("value".into(), value),
        ("expected_version".into(), json!(expected_version)),
    ]);
    let (payload, cmd_id) = turn_facts_put_command_id(
        owner,
        &cached.conversation_id,
        cached.watermark_ordinal,
        &cached.watermark_turn_id,
        expected_version,
        payload,
    );
    // Best-effort materialized cache write: CAS races or read-only/mock stores
    // never fail the read path.
    let _ = routes.command("record.put", payload, Some(cmd_id)).await;
}

async fn turn_facts(
    routes: &NativeRoutes,
    owner: i64,
    conversation: &str,
    project: &str,
) -> Result<TurnFacts, ProjectRouteError> {
    const OPERATION: &str = "turn.sync.page";
    let (cached, cached_version) =
        load_cached_turn_facts(routes, owner, conversation, project).await;
    let mut sequence = 0;
    let mut limit = contract().page_size;
    let mut before = None;
    let mut delta_turns: Vec<Value> = Vec::new();
    let mut active_cache = cached.as_ref();
    let mut matched_watermark = false;
    let mut restarts = 0;
    loop {
        let mut payload = Map::from_iter([
            ("conversation_id".into(), json!(conversation)),
            ("user_id".into(), json!(owner)),
            ("lane_id".into(), json!("main")),
            ("sync_sequence".into(), json!(sequence)),
            ("limit".into(), json!(limit)),
        ]);
        if let Some(ordinal) = before {
            payload.insert("before_ordinal".into(), json!(ordinal));
        }
        let mut page = match routes.query(OPERATION, payload).await {
            Ok(value) if value.is_null() => return Err(ProjectRouteError::Forbidden),
            Ok(value) => value,
            Err(error) if inaccessible(&error) => return Err(ProjectRouteError::Forbidden),
            Err(error) if error.is_resource_bound_refusal() && limit > 1 => {
                limit /= 2;
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        let observed = page["syncSequence"]
            .as_i64()
            .ok_or_else(|| invalid_result(OPERATION, "Missing deliverables Turn page sequence"))?;
        if page["stale"] == true {
            if observed <= sequence {
                return Err(
                    invalid_result(OPERATION, "Invalid deliverables Turn page sequence").into(),
                );
            }
            restarts += 1;
            if restarts >= crate::routes::conversations::STREAMING_HEAD_READ_ATTEMPTS {
                return Err(RouteStorageError::new(
                    "database_conflict",
                    "Conversation changed while reading deliverables",
                    true,
                    None,
                    Some(OPERATION.to_owned()),
                )
                .into());
            }
            sequence = observed;
            before = None;
            delta_turns.clear();
            active_cache = cached.as_ref();
            matched_watermark = false;
            continue;
        }
        sequence = observed;
        let Value::Array(rows) = page["turns"].take() else {
            return Err(invalid_result(OPERATION, "Missing deliverables Turn page rows").into());
        };
        let has_more = page["hasMore"].as_bool().ok_or_else(|| {
            invalid_result(OPERATION, "Missing deliverables Turn page continuation")
        })?;
        if has_more {
            before = Some(
                page["nextBeforeOrdinal"]
                    .as_i64()
                    .filter(|next| !rows.is_empty() && before.is_none_or(|cursor| *next < cursor))
                    .ok_or_else(|| {
                        invalid_result(OPERATION, "Deliverables Turn page did not advance")
                    })?,
            );
        }
        for turn in rows.into_iter().rev() {
            if let Some(cache) = active_cache {
                let ord = turn.get("ordinal").and_then(Value::as_i64);
                match ord {
                    Some(ord) if ord > cache.watermark_ordinal => {
                        delta_turns.push(turn);
                    }
                    Some(ord) if ord == cache.watermark_ordinal => {
                        if turn.get("turnId").and_then(Value::as_str)
                            == Some(cache.watermark_turn_id.as_str())
                        {
                            matched_watermark = true;
                            break;
                        }
                        // Exact invalidation: ordinal was replaced/rewound.
                        active_cache = None;
                        delta_turns.push(turn);
                    }
                    _ => {
                        // Skipped past watermark without seeing its turnId; rebuild cleanly.
                        active_cache = None;
                        delta_turns.push(turn);
                    }
                }
            } else {
                delta_turns.push(turn);
            }
        }
        if matched_watermark || !has_more {
            break;
        }
    }

    delta_turns.sort_by_key(|turn| turn.get("ordinal").and_then(Value::as_i64).unwrap_or(0));
    let (mut facts, mut wm_ordinal, mut wm_turn_id) = match (matched_watermark, cached) {
        (true, Some(cache)) => (
            cache.facts,
            Some(cache.watermark_ordinal),
            cache.watermark_turn_id,
        ),
        _ => (TurnFacts::default(), None, String::new()),
    };
    let mut contiguous_settled = true;
    let mut watermark_changed = !matched_watermark && cached_version > 0;
    let mut unsettled_tail = Vec::new();
    for turn in delta_turns {
        let ord = turn.get("ordinal").and_then(Value::as_i64);
        let tid = turn
            .get("turnId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        if contiguous_settled && is_settled_turn(&turn) {
            if let (Some(ord), Some(tid)) = (ord, tid) {
                facts.record_ascending(turn, project);
                wm_ordinal = Some(ord);
                wm_turn_id = tid;
                watermark_changed = true;
                continue;
            }
        }
        contiguous_settled = false;
        unsettled_tail.push(turn);
    }

    if watermark_changed {
        if let Some(watermark_ordinal) = wm_ordinal {
            if !wm_turn_id.is_empty() {
                let updated = CachedTurnFacts {
                    version: TURN_FACTS_CACHE_VERSION,
                    owner,
                    conversation_id: conversation.to_owned(),
                    project_path: project.to_owned(),
                    watermark_ordinal,
                    watermark_turn_id: wm_turn_id,
                    facts: facts.clone(),
                };
                store_cached_turn_facts(routes, owner, &updated, cached_version).await;
            }
        }
    }

    for turn in unsettled_tail {
        facts.record_ascending(turn, project);
    }
    Ok(facts)
}

async fn report_links(
    routes: &NativeRoutes,
    owner: i64,
    project: &str,
    conversation: &str,
) -> Result<Map<String, Value>, RouteStorageError> {
    const OPERATION: &str = "record.list";
    const PAGE_SIZE: usize = 1000; // Existing record.list page bound.
    let prefix = report_links_prefix(owner, project, conversation);
    let mut links = Map::new();
    let mut after = String::new();
    loop {
        let mut request = Map::from_iter([
            (
                "namespace".into(),
                json!(coordinator_report::link_namespace()),
            ),
            ("prefix".into(), json!(prefix)),
            ("user_id".into(), json!(owner)),
            ("limit".into(), json!(PAGE_SIZE)),
        ]);
        if !after.is_empty() {
            request.insert("after_key".into(), json!(after));
        }
        let Value::Array(rows) = routes.query(OPERATION, request).await? else {
            return Err(invalid_result(
                OPERATION,
                "Invalid Coordinator report link page",
            ));
        };
        let mut page = Vec::with_capacity(rows.len());
        for mut row in rows {
            let key = row["key"]
                .as_str()
                .filter(|key| key.starts_with(&prefix) && *key > after.as_str())
                .ok_or_else(|| invalid_result(OPERATION, "Invalid Coordinator report link key"))?
                .to_owned();
            after.clone_from(&key);
            let value = &mut row["value"];
            if value["owner"].as_i64() != Some(owner)
                || value["coordinatorId"].as_str() != Some(conversation)
                || value["projectPath"].as_str() != Some(project)
                || !value["task"].is_object()
            {
                return Err(invalid_result(
                    OPERATION,
                    "Invalid Coordinator report link scope",
                ));
            }
            let turn = value["reportTurnId"]
                .as_str()
                .filter(|turn| !turn.is_empty())
                .ok_or_else(|| invalid_result(OPERATION, "Invalid Coordinator report link Turn"))?
                .to_owned();
            page.push((
                value["linkedAt"].as_i64().unwrap_or(0),
                key,
                turn,
                value["task"].take(),
            ));
        }
        let has_more = page.len() == PAGE_SIZE;
        page.sort_unstable_by(|left, right| (&left.0, &left.1).cmp(&(&right.0, &right.1)));
        for (_, _, turn, task) in page {
            links
                .entry(turn)
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .expect("report link task list")
                .push(task);
        }
        if !has_more {
            return Ok(links);
        }
    }
}

pub(super) async fn read(
    routes: &NativeRoutes,
    owner: i64,
    conversation: &str,
    project: &str,
    task: Option<&str>,
    after: Option<(i64, String)>,
) -> Result<Value, ProjectRouteError> {
    let spec = contract();
    let TurnFacts {
        mut items,
        mut seen,
        receipts,
        references,
        turn_of_artifact,
    } = turn_facts(routes, owner, conversation, project).await?;
    let mut pending_refs = Vec::new();
    let mut payloads = Vec::new();
    for reference in references {
        let Some(id) = reference["turnId"]
            .as_str()
            .filter(|id| !seen.contains(*id))
            .map(str::to_owned)
        else {
            continue;
        };
        let Some(source) = reference["coordinatorId"].as_str().map(str::to_owned) else {
            continue;
        };
        payloads.push(Map::from_iter([
            ("conversation_id".into(), json!(source)),
            ("user_id".into(), json!(owner)),
            ("turn_id".into(), json!(id)),
        ]));
        pending_refs.push((reference, id, source));
    }
    let turn_results = match payloads.len() {
        0 => Vec::new(),
        1 => vec![routes.query("turn.get", payloads.remove(0)).await],
        _ => routes.query_many_results("turn.get", payloads).await,
    };
    for ((reference, id, source), turn_result) in pending_refs.into_iter().zip(turn_results) {
        if seen.contains(id.as_str()) {
            continue;
        }
        let turn = match turn_result {
            Ok(turn) => turn,
            Err(error) if inaccessible(&error) => continue,
            Err(error) => return Err(error.into()),
        };
        let kind = deliverables::report_kind(&turn, &spec.report_kinds);
        if kind.is_empty()
            || reference["kind"].as_str() != Some(kind.as_str())
            || turn["turnId"].as_str() != Some(id.as_str())
            || turn["conversationId"].as_str() != Some(source.as_str())
        {
            continue;
        }
        seen.insert(id);
        items.push(deliverables::report_item(
            &turn,
            reference["projectPath"].as_str().unwrap_or_default(),
            reference["files"].as_array().map_or(&[], Vec::as_slice),
            reference["tasks"].as_array().map_or(&[], Vec::as_slice),
            &spec.report_kinds,
            spec.title_max,
            spec.summary_max,
        ));
    }

    let (board, links) = if project.is_empty() {
        (Vec::new(), Map::new())
    } else {
        let project = normalize_project_path(project);
        let entries = load_committed_history_entries(routes, owner, &project, Some(conversation))
            .await?
            .map_or_else(Vec::new, |(_, _, entries)| entries);
        (
            entries,
            report_links(routes, owner, &project, conversation).await?,
        )
    };
    let payload = Map::from_iter([
        ("conv_id".into(), json!(conversation)),
        ("user_id".into(), json!(owner)),
        ("include_deleted".into(), json!(false)),
    ]);
    let mut stored = routes.query("artifact.list", payload).await?;
    if stored.is_object() {
        stored = stored["artifacts"].take();
    }
    let Value::Array(artifacts) = stored else {
        return Err(invalid_result("artifact.list", "Invalid deliverables artifact list").into());
    };
    let items = deliverables::finalize_deliverables_projection(
        conversation,
        project,
        items,
        &receipts,
        &links,
        &board,
        &artifacts,
        &turn_of_artifact,
        spec.title_max,
        spec.summary_max,
    );
    Ok(deliverables::paginate_deliverables(
        conversation,
        project,
        items,
        &board,
        task,
        after,
        spec.page_size,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::ApiStoragePort;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    struct MockDeliverablesStore {
        turns: Mutex<Vec<Value>>,
        records: Mutex<HashMap<(String, String), (Value, u64)>>,
        page_queries: Mutex<usize>,
        page_size: usize,
    }

    impl MockDeliverablesStore {
        fn new(turns: Vec<Value>, page_size: usize) -> Self {
            Self {
                turns: Mutex::new(turns),
                records: Mutex::new(HashMap::new()),
                page_queries: Mutex::new(0),
                page_size,
            }
        }
    }

    impl ApiStoragePort for MockDeliverablesStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "record.get" => {
                    let ns = payload["namespace"].as_str().unwrap_or_default().to_owned();
                    let key = payload["key"].as_str().unwrap_or_default().to_owned();
                    let guard = self.records.lock().unwrap();
                    match guard.get(&(ns, key)) {
                        Some((val, ver)) => Ok(json!({"value": val, "version": ver})),
                        None => Ok(Value::Null),
                    }
                }
                "turn.sync.page" => {
                    *self.page_queries.lock().unwrap() += 1;
                    let before = payload.get("before_ordinal").and_then(Value::as_i64);
                    let turns = self.turns.lock().unwrap();
                    let eligible: Vec<Value> = turns
                        .iter()
                        .filter(|t| before.is_none_or(|b| t["ordinal"].as_i64().unwrap_or(0) < b))
                        .cloned()
                        .collect();
                    let start = eligible.len().saturating_sub(self.page_size);
                    let slice = eligible[start..].to_vec();
                    let has_more = start > 0;
                    let next_before = slice.first().and_then(|t| t["ordinal"].as_i64());
                    Ok(json!({
                        "syncSequence": 10,
                        "stale": false,
                        "turns": slice,
                        "hasMore": has_more,
                        "nextBeforeOrdinal": next_before,
                    }))
                }
                other => Err(RouteStorageError::new(
                    "unsupported",
                    format!("unexpected query {other}"),
                    false,
                    None,
                    None,
                )),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "record.put" => {
                    let ns = payload["namespace"].as_str().unwrap_or_default().to_owned();
                    let key = payload["key"].as_str().unwrap_or_default().to_owned();
                    let val = payload["value"].clone();
                    let mut guard = self.records.lock().unwrap();
                    let next_ver = guard
                        .get(&(ns.clone(), key.clone()))
                        .map_or(1, |(_, v)| v + 1);
                    guard.insert((ns, key), (val, next_ver));
                    Ok(json!({"version": next_ver}))
                }
                other => Err(RouteStorageError::new(
                    "unsupported",
                    format!("unexpected command {other}"),
                    false,
                    None,
                    None,
                )),
            }
        }
    }

    fn report_turn(ordinal: i64, turn_id: &str, status: &str, title: &str) -> Value {
        json!({
            "turnId": turn_id,
            "conversationId": "coord-1",
            "ordinal": ordinal,
            "actor": "assistant",
            "kind": "coordinator_report.progress",
            "status": status,
            "createdAt": 1_700_000_000_000i64 + ordinal * 1000,
            "projection": {
                "content": title,
            }
        })
    }

    #[tokio::test]
    async fn incremental_watermark_avoids_full_rescan_and_invalidates_on_rewind() {
        let store = Arc::new(MockDeliverablesStore::new(
            vec![
                report_turn(1, "t1", "completed", "Report 1"),
                report_turn(2, "t2", "completed", "Report 2"),
                report_turn(3, "t3", "completed", "Report 3"),
                report_turn(4, "t4", "streaming", "Streaming 4"),
            ],
            2,
        ));
        let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>);

        // 1. Cold read: traverses both pages, caches watermark at Turn 3 (skipping streaming Turn 4).
        let f1 = turn_facts(&routes, 1, "coord-1", "/repo")
            .await
            .ok()
            .expect("cold turn_facts");
        assert_eq!(f1.items.len(), 4);
        assert_eq!(*store.page_queries.lock().unwrap(), 2);
        {
            let recs = store.records.lock().unwrap();
            let (cached, _) = recs
                .get(&(
                    TURN_FACTS_CACHE_NAMESPACE.to_owned(),
                    "1:coord-1".to_owned(),
                ))
                .expect("watermark cache persisted");
            assert_eq!(cached["watermarkOrdinal"], 3);
            assert_eq!(cached["watermarkTurnId"], "t3");
        }

        // 2. Warm read while Turn 4 is still streaming: reads ONLY 1 page and stops at Turn 3!
        *store.page_queries.lock().unwrap() = 0;
        let f2 = turn_facts(&routes, 1, "coord-1", "/repo")
            .await
            .ok()
            .expect("warm turn_facts");
        assert_eq!(f2.items.len(), 4);
        assert_eq!(
            *store.page_queries.lock().unwrap(),
            1,
            "warm read must stop at watermark on page 1"
        );

        // 3. Turn 4 settles: next read advances watermark to Turn 4 in 1 page!
        store.turns.lock().unwrap()[3] = report_turn(4, "t4", "completed", "Report 4");
        *store.page_queries.lock().unwrap() = 0;
        let f3 = turn_facts(&routes, 1, "coord-1", "/repo")
            .await
            .ok()
            .expect("settled turn_facts");
        assert_eq!(f3.items.len(), 4);
        assert_eq!(*store.page_queries.lock().unwrap(), 1);
        {
            let recs = store.records.lock().unwrap();
            let (cached, _) = recs
                .get(&(
                    TURN_FACTS_CACHE_NAMESPACE.to_owned(),
                    "1:coord-1".to_owned(),
                ))
                .unwrap();
            assert_eq!(cached["watermarkOrdinal"], 4);
            assert_eq!(cached["watermarkTurnId"], "t4");
        }

        // 4. Rewind/replace Turn 4 with a different turnId: watermark invalidates and rebuilds cleanly!
        store.turns.lock().unwrap()[3] = report_turn(4, "t4-rewound", "completed", "Rewound 4");
        *store.page_queries.lock().unwrap() = 0;
        let f4 = turn_facts(&routes, 1, "coord-1", "/repo")
            .await
            .ok()
            .expect("rewound turn_facts");
        assert_eq!(f4.items.len(), 4);
        assert!(f4.seen.contains("t4-rewound"));
        assert!(!f4.seen.contains("t4"));
        assert_eq!(
            *store.page_queries.lock().unwrap(),
            2,
            "mismatched watermark must rebuild across all pages"
        );
    }

    struct CapturePutStore {
        command_ids: Mutex<Vec<Option<String>>>,
    }

    impl ApiStoragePort for CapturePutStore {
        fn query(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            self.command_ids
                .lock()
                .unwrap()
                .push(command_id.map(str::to_owned));
            Ok(json!({"version": 1}))
        }
    }

    fn is_lower_hex_of_len(s: &str, len: usize) -> bool {
        s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    #[tokio::test]
    async fn turn_facts_put_command_id_is_content_addressed_and_bounded() {
        let mut p1 = Map::new();
        p1.insert("namespace".into(), json!(TURN_FACTS_CACHE_NAMESPACE));
        p1.insert("key".into(), json!("7:conv-1"));
        p1.insert("user_id".into(), json!(7));
        p1.insert("value".into(), json!({"a": 1, "b": {"y": 2, "x": 3}}));
        p1.insert("expected_version".into(), json!(2));

        let mut p2 = Map::new();
        p2.insert("expected_version".into(), json!(2));
        p2.insert("value".into(), json!({"b": {"x": 3, "y": 2}, "a": 1}));
        p2.insert("user_id".into(), json!(7));
        p2.insert("key".into(), json!("7:conv-1"));
        p2.insert("namespace".into(), json!(TURN_FACTS_CACHE_NAMESPACE));

        let (ret1, id1) = turn_facts_put_command_id(7, "conv-1", 4, "t4", 2, p1.clone());
        let (_, id2) = turn_facts_put_command_id(7, "conv-1", 4, "t4", 2, p2);
        assert_eq!(ret1, p1);
        assert_eq!(id1, id2, "key insertion order must not change cmd_id");
        let suffix = id1
            .strip_prefix("lead-deliverables-facts:7:conv-1:4:t4:2:")
            .expect("short cmd_id preserves prefix and appends digest");
        assert!(is_lower_hex_of_len(suffix, 16));

        for (label, mutate) in [
            (
                "value",
                Box::new(|m: &mut Map<String, Value>| {
                    m.insert("value".into(), json!({"a": 2, "b": {"y": 2, "x": 3}}));
                }) as Box<dyn Fn(&mut Map<String, Value>)>,
            ),
            (
                "namespace",
                Box::new(|m: &mut Map<String, Value>| {
                    m.insert("namespace".into(), json!("other.ns"));
                }),
            ),
            (
                "key",
                Box::new(|m: &mut Map<String, Value>| {
                    m.insert("key".into(), json!("7:conv-2"));
                }),
            ),
            (
                "expected_version",
                Box::new(|m: &mut Map<String, Value>| {
                    m.insert("expected_version".into(), json!(3));
                }),
            ),
            (
                "user_id",
                Box::new(|m: &mut Map<String, Value>| {
                    m.insert("user_id".into(), json!(8));
                }),
            ),
            (
                "tenant_id",
                Box::new(|m: &mut Map<String, Value>| {
                    m.insert("tenant_id".into(), json!(9));
                }),
            ),
        ] {
            let mut changed = p1.clone();
            mutate(&mut changed);
            let (_, id_changed) = turn_facts_put_command_id(7, "conv-1", 4, "t4", 2, changed);
            assert_ne!(
                id1, id_changed,
                "differing {label} must yield distinct cmd_id"
            );
        }

        let (_, id_other_owner) = turn_facts_put_command_id(8, "conv-1", 4, "t4", 2, p1.clone());
        assert_ne!(
            id1, id_other_owner,
            "differing owner must yield distinct cmd_id"
        );

        let long_conv = "c".repeat(260);
        let long_turn = "中".repeat(100);
        let (_, long_id1) = turn_facts_put_command_id(7, &long_conv, 4, &long_turn, 2, p1.clone());
        let (_, long_id2) = turn_facts_put_command_id(7, &long_conv, 4, &long_turn, 2, p1.clone());
        let mut p_diff = p1.clone();
        p_diff.insert("value".into(), json!({"a": 99}));
        let (_, long_id_diff) = turn_facts_put_command_id(7, &long_conv, 4, &long_turn, 2, p_diff);
        assert_eq!(long_id1, long_id2);
        assert_ne!(long_id1, long_id_diff);
        assert!(long_id1.len() <= 200);
        assert!(long_id1.chars().count() <= 200);
        assert!(!long_id1.as_bytes().contains(&0));

        let (_, nul_id) = turn_facts_put_command_id(7, "conv\0bad", 4, "t4", 2, p1);
        assert!(nul_id.len() <= 200);
        assert!(!nul_id.as_bytes().contains(&0));

        let capture = Arc::new(CapturePutStore {
            command_ids: Mutex::new(Vec::new()),
        });
        let routes = NativeRoutes::with_store(Arc::clone(&capture) as Arc<dyn ApiStoragePort>);
        let mut facts_a = TurnFacts::default();
        facts_a.seen.insert("t1".into());
        facts_a.seen.insert("t2".into());
        facts_a.items.push(json!({"id": "t1", "title": "alpha"}));
        let mut facts_a_same = TurnFacts::default();
        facts_a_same.seen.insert("t2".into());
        facts_a_same.seen.insert("t1".into());
        facts_a_same
            .items
            .push(json!({"title": "alpha", "id": "t1"}));
        let mut facts_b = facts_a.clone();
        facts_b.items.push(json!({"id": "t2", "title": "beta"}));

        let mk = |facts| CachedTurnFacts {
            version: TURN_FACTS_CACHE_VERSION,
            owner: 7,
            conversation_id: "conv-1".into(),
            project_path: "/repo".into(),
            watermark_ordinal: 2,
            watermark_turn_id: "t2".into(),
            facts,
        };
        store_cached_turn_facts(&routes, 7, &mk(facts_a), 0).await;
        store_cached_turn_facts(&routes, 7, &mk(facts_a_same), 0).await;
        store_cached_turn_facts(&routes, 7, &mk(facts_b), 0).await;
        let ids = capture.command_ids.lock().unwrap();
        assert_eq!(ids.len(), 3);
        assert_eq!(ids[0], ids[1], "identical retry must reuse cmd_id");
        assert_ne!(
            ids[0], ids[2],
            "updated facts at same watermark/version must use distinct cmd_id"
        );
    }
}
