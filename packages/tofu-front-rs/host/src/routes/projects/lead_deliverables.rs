//! Read-time lead deliverables from the owning conversation, artifact and project records.

use super::{
    load_committed_history_entries, normalize_project_path, report_links_prefix, ProjectRouteError,
};
use crate::routes::{NativeRoutes, RouteStorageError};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::OnceLock;
use tofu_channels_router::router::relay_forwarding::notice_references;
use tofu_contracts::coordinator_report;
use tofu_turn_lifecycle::deliverables;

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

#[derive(Default)]
struct TurnFacts {
    items: Vec<Value>,
    seen: HashSet<String>,
    receipts: Map<String, Value>,
    references: Vec<Value>,
    turn_of_artifact: Map<String, Value>,
}

impl TurnFacts {
    fn record(&mut self, turn: Value, project: &str) {
        let spec = contract();
        if !deliverables::report_kind(&turn, &spec.report_kinds).is_empty() {
            if let Some(id) = turn["turnId"].as_str() {
                self.seen.insert(id.to_owned());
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
            return;
        }
        let projection = &turn["projection"];
        for (id, receipt) in deliverables::report_receipts(projection) {
            self.receipts.entry(id).or_insert(receipt);
        }
        let mut artifact_ids = Vec::new();
        let mut texts = Vec::new();
        deliverables::scan_turn_projection(projection, &mut artifact_ids, &mut texts);
        for id in artifact_ids {
            self.turn_of_artifact.insert(
                id,
                json!({"turnId": turn["turnId"], "ordinal": turn["ordinal"]}),
            );
        }
        self.references
            .extend(texts.iter().flat_map(|text| notice_references(text)));
    }
}

async fn turn_facts(
    routes: &NativeRoutes,
    owner: i64,
    conversation: &str,
    project: &str,
) -> Result<TurnFacts, ProjectRouteError> {
    const OPERATION: &str = "turn.sync.page";
    let mut sequence = 0;
    let mut limit = contract().page_size;
    let mut before = None;
    let mut facts = TurnFacts::default();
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
            facts = TurnFacts::default();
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
            facts.record(turn, project);
        }
        if !has_more {
            return Ok(facts);
        }
    }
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
    for reference in references {
        let Some(id) = reference["turnId"]
            .as_str()
            .filter(|id| !seen.contains(*id))
        else {
            continue;
        };
        let Some(source) = reference["coordinatorId"].as_str() else {
            continue;
        };
        let payload = Map::from_iter([
            ("conversation_id".into(), json!(source)),
            ("user_id".into(), json!(owner)),
            ("turn_id".into(), json!(id)),
        ]);
        let turn = match routes.query("turn.get", payload).await {
            Ok(turn) => turn,
            Err(error) if inaccessible(&error) => continue,
            Err(error) => return Err(error.into()),
        };
        let kind = deliverables::report_kind(&turn, &spec.report_kinds);
        if kind.is_empty()
            || reference["kind"].as_str() != Some(kind.as_str())
            || turn["turnId"].as_str() != Some(id)
            || turn["conversationId"].as_str() != Some(source)
        {
            continue;
        }
        seen.insert(id.to_owned());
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
