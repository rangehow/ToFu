//! Selected-authority Research workspace and immutable observation history reads.

use super::{NativeRoutes, RouteStorageError};
use serde_json::{json, Map, Value};
use tofu_research::json_util::{canonical_digest, is_hex64};
use tofu_research::research::{
    program::{
        empty_history, readiness, validate_observation_page, validate_receipt_index_root,
        validate_receipt_page, validate_receipt_progress,
    },
    records_action::{direction_read_candidates, empty_workspace, normalize_workspace},
    science_reduction::bound_receipt_evidence,
};

const OBSERVATIONS: &str = "research.observations.v1";

pub(crate) enum Error {
    BadCursor,
    InvalidWorkspace,
    Storage(RouteStorageError),
}

pub(super) async fn snapshot(
    routes: &NativeRoutes,
    owner: i64,
    direction: &str,
    lang: &str,
    cursor: Option<u64>,
) -> Result<Value, Error> {
    let lang = if lang == "zh" { "zh" } else { "en" };
    let selected = load_workspace(routes, owner, direction, lang).await?;
    let prefix = format!("{owner}:{}:{lang}", selected.paper_hash);
    project(routes, &prefix, selected.workspace, cursor).await
}

pub(crate) struct StoredWorkspace {
    pub(crate) paper_hash: String,
    pub(crate) workspace: Value,
    pub(crate) exact_source_records: bool,
}

pub(crate) async fn query_workspace(
    routes: &NativeRoutes,
    owner: i64,
    paper_hash: &str,
    lang: &str,
) -> Result<Value, RouteStorageError> {
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert(
        "paper_hash".to_owned(),
        Value::String(paper_hash.to_owned()),
    );
    payload.insert("lang".to_owned(), Value::String(lang.to_owned()));
    routes.query("research.workspace.get", payload).await
}

pub(crate) async fn load_workspace(
    routes: &NativeRoutes,
    owner: i64,
    direction: &str,
    lang: &str,
) -> Result<StoredWorkspace, Error> {
    let candidates = direction_read_candidates(direction);
    let primary_hash = candidates.first().ok_or(Error::InvalidWorkspace)?.0.clone();
    for (paper_hash, candidate) in candidates {
        let row = query_workspace(routes, owner, &paper_hash, lang)
            .await
            .map_err(Error::Storage)?;
        if row.is_null() {
            continue;
        }
        let revision = row["revision"]
            .as_i64()
            .filter(|value| *value > 0)
            .ok_or(Error::InvalidWorkspace)?;
        let raw = row
            .get("workspace")
            .filter(|value| value.is_object())
            .ok_or(Error::InvalidWorkspace)?;
        let workspace = normalize_workspace(&candidate, lang, raw, revision)
            .map_err(|_| Error::InvalidWorkspace)?;
        // Read projections can normalize older source paths. A writer must
        // verify that normalization preserved the complete stored source tree.
        let exact_source_records = match &raw["source_files"] {
            Value::Null => workspace["source_files"]
                .as_array()
                .is_some_and(Vec::is_empty),
            Value::Array(original) => {
                workspace["source_files"]
                    .as_array()
                    .is_some_and(|normalized| {
                        original.len() == normalized.len()
                            && original.iter().zip(normalized).all(|(before, after)| {
                                ["path", "content"]
                                    .into_iter()
                                    .all(|field| before[field] == after[field])
                            })
                    })
            }
            _ => false,
        };
        return Ok(StoredWorkspace {
            paper_hash,
            workspace,
            exact_source_records,
        });
    }
    Ok(StoredWorkspace {
        paper_hash: primary_hash,
        workspace: empty_workspace(direction, lang),
        exact_source_records: true,
    })
}

async fn project(
    routes: &NativeRoutes,
    prefix: &str,
    workspace: Value,
    cursor: Option<u64>,
) -> Result<Value, Error> {
    for run in workspace["runs"]
        .as_array()
        .ok_or(Error::InvalidWorkspace)?
    {
        // Preserve the original storage-read integrity gate for receipt evidence.
        if run
            .get("receipt_evidence")
            .is_some_and(|value| !value.is_null())
            && bound_receipt_evidence(run, None).is_none()
        {
            return Err(Error::InvalidWorkspace);
        }
        verify_run_receipts(routes, prefix, run).await?;
    }
    let history = match workspace.get("history") {
        Some(value) => value.clone(),
        None => empty_history(&workspace).map_err(|_| Error::InvalidWorkspace)?,
    };
    let page = history_page(routes, prefix, &history, cursor).await?;
    let ready = readiness(&workspace).map_err(|_| Error::InvalidWorkspace)?;
    let mut response = json!({"workspace":workspace,"readiness":ready});
    if let Some(mut page) = page {
        page["revision"] = response["workspace"]["revision"].clone();
        response["history_page"] = page;
    }
    Ok(response)
}

async fn verify_run_receipts(
    routes: &NativeRoutes,
    prefix: &str,
    run: &Value,
) -> Result<(), Error> {
    let reference = &run["receipt_history"];
    let head = reference["head"].as_str().filter(|head| !head.is_empty());
    let progress = run["receipt_progress"].as_str();
    if head.is_none() && progress.is_none() {
        return Ok(());
    }
    let run_id = run["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or(Error::InvalidWorkspace)?;
    let hypothesis = receipt_digest(&run["hypothesis_digest"]).ok_or(Error::InvalidWorkspace)?;
    let protocol = receipt_digest(&run["protocol_digest"]).ok_or(Error::InvalidWorkspace)?;
    let scope = canonical_digest(&json!({
        "run_id":run_id,"hypothesis_digest":hypothesis,"protocol_digest":protocol,
    }));
    let scoped = format!("{prefix}:{scope}");
    if let Some(pointer) = progress {
        let checkpoint =
            scoped_page(routes, "research.receipt_progress.v1", &scoped, pointer).await?;
        let (sources, jobs) = validate_receipt_progress(&checkpoint, pointer, reference)
            .map_err(|_| Error::InvalidWorkspace)?;
        for (namespace, root) in [
            ("research.pending_source_nodes.v1", sources),
            ("research.pending_job_nodes.v1", jobs),
        ] {
            if !root.is_empty() {
                let row = scoped_page(routes, namespace, &scoped, root).await?;
                validate_receipt_index_root(&row, root).map_err(|_| Error::InvalidWorkspace)?;
            }
        }
    }
    if let Some(head) = head {
        let page = scoped_page(routes, "research.receipt_pages.v1", &scoped, head).await?;
        validate_receipt_page(&page, reference).map_err(|_| Error::InvalidWorkspace)?;
    }
    Ok(())
}

async fn scoped_page(
    routes: &NativeRoutes,
    namespace: &str,
    prefix: &str,
    hash: &str,
) -> Result<Value, Error> {
    let mut payload = Map::new();
    payload.insert("namespace".to_owned(), Value::String(namespace.to_owned()));
    payload.insert("key".to_owned(), Value::String(format!("{prefix}:{hash}")));
    routes
        .query("record.get", payload)
        .await
        .map_err(Error::Storage)
}

fn receipt_digest(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| is_hex64(value))
}

async fn history_page(
    routes: &NativeRoutes,
    prefix: &str,
    history: &Value,
    cursor: Option<u64>,
) -> Result<Option<Value>, Error> {
    let head = history["head"].as_str().ok_or(Error::InvalidWorkspace)?;
    let total = history["count"].as_u64().ok_or(Error::InvalidWorkspace)?;
    let target = cursor.filter(|value| *value != 0).unwrap_or(total);
    if target > total {
        return Err(Error::BadCursor);
    }
    if head.is_empty() {
        return Ok(
            cursor.map(|_| json!({"head":"","page":"","total":0,"runs":[],"next_cursor":null}))
        );
    }
    let mut hash = head.to_owned();
    let mut count = total;
    loop {
        let row = scoped_page(routes, OBSERVATIONS, prefix, &hash).await?;
        let page =
            validate_observation_page(&row, &hash, count).map_err(|_| Error::InvalidWorkspace)?;
        // Even a workspace-only read verifies the head before exposing readiness.
        if cursor.is_none() {
            return Ok(None);
        }
        let previous_count = page["previous_count"]
            .as_u64()
            .ok_or(Error::InvalidWorkspace)?;
        if count == target {
            return Ok(Some(json!({
                "head":head,"page":hash,"total":total,"runs":page["runs"],
                "next_cursor": (previous_count > 0).then_some(previous_count),
            })));
        }
        if previous_count < target {
            return Err(Error::BadCursor);
        }
        hash = page["previous"]
            .as_str()
            .ok_or(Error::InvalidWorkspace)?
            .to_owned();
        count = previous_count;
    }
}
