//! Atomic owner draft edits and manuscript source scaffolding.

use super::NativeRoutes;
use crate::routes::{
    random_hex,
    research::workspace_read::{load_workspace, query_workspace},
    RouteStorageError,
};
use serde_json::{json, Map, Value};
use std::time::{SystemTime, UNIX_EPOCH};
use tofu_research::research::{
    discovery_lit::scaffold_source_files,
    program::{empty_history, readiness},
    records_action::{empty_workspace, normalize_workspace, validate_workspace_save_runs},
};

const PROTECTED_FIELDS: &[&str] = &[
    "selected_idea_id",
    "selected_idea_source_task_id",
    "capability_bindings",
    "runs",
    "claims",
    "history",
    "source_files",
    "figures",
    "tables",
    "compilation",
    "publication",
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SaveKind {
    Draft,
    ManuscriptScaffold,
}

pub(super) enum Error {
    BadDraft(String),
    Stale,
    ProtectedWorkspace,
    Integrity,
    Storage(RouteStorageError),
}

pub(super) async fn save(
    routes: &NativeRoutes,
    owner: i64,
    direction: &str,
    lang: &str,
    expected_revision: i64,
    submitted: &Map<String, Value>,
    kind: SaveKind,
) -> Result<Value, Error> {
    let next_revision = expected_revision
        .checked_add(1)
        .ok_or_else(|| Error::BadDraft("Expected revision is out of range".into()))?;
    let lang = if lang == "zh" { "zh" } else { "en" };
    let stored = load_workspace(routes, owner, direction, lang)
        .await
        .map_err(|error| match error {
            crate::routes::research::workspace_read::Error::Storage(error) => Error::Storage(error),
            _ => Error::Integrity,
        })?;
    let prior = stored.workspace;
    if prior["revision"].as_i64() != Some(expected_revision) {
        return Err(Error::Stale);
    }

    // Preparation of source artifacts and a changed observation basis belongs
    // to the Research workflow that owns those durable references.
    let empty = empty_workspace(direction, lang);
    if !stored.exact_source_records {
        return Err(Error::ProtectedWorkspace);
    }
    if [
        "runs",
        "selected_idea_id",
        "selected_idea_source_task_id",
        "capability_bindings",
        "claims",
        "figures",
        "tables",
        "compilation",
        "publication",
    ]
    .into_iter()
    .any(|field| prior[field] != empty[field])
        || (kind == SaveKind::Draft && prior["source_files"] != empty["source_files"])
        || prior["history"]["count"]
            .as_u64()
            .is_some_and(|count| count > 0)
        || prior["history"]["source_index"]["count"]
            .as_u64()
            .is_some_and(|count| count > 0)
    {
        return Err(Error::ProtectedWorkspace);
    }
    for field in PROTECTED_FIELDS {
        if submitted
            .get(*field)
            .is_some_and(|value| value != &prior[*field])
        {
            return Err(Error::BadDraft(format!(
                "Research workspace field {field} is protected"
            )));
        }
    }

    // Existing values supply omitted fields for editor saves, and only the
    // owner-editable draft projection becomes part of the new CAS candidate.
    let mut draft = prior.as_object().cloned().ok_or(Error::Integrity)?;
    for field in ["stage", "hypothesis", "protocol", "manuscript"] {
        if let Some(value) = submitted.get(field) {
            draft.insert(field.into(), value.clone());
        }
    }
    validate_workspace_save_runs(&draft["runs"], &prior["runs"], None, None, false)
        .map_err(|error| Error::BadDraft(error.to_string()))?;
    let mut raw = Value::Object(draft);
    let updated_at: i64 = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::Integrity)?
        .as_secs()
        .try_into()
        .map_err(|_| Error::Integrity)?;
    if kind == SaveKind::ManuscriptScaffold {
        let sources = scaffold_source_files(&raw, updated_at)
            .map_err(|error| Error::BadDraft(error.to_string()))?;
        let existing = prior["source_files"].as_array().ok_or(Error::Integrity)?;
        if !sources.starts_with(existing) {
            return Err(Error::Integrity);
        }
        tofu_paper::tex_diagnostics::validate_source_records(&sources, "main.tex")
            .map_err(|error| Error::BadDraft(error.to_string()))?;
        raw["source_files"] = Value::Array(sources);
        raw["stage"] = json!("writing");
    }
    raw["history"] = empty_history(&raw).map_err(|error| Error::BadDraft(error.to_string()))?;
    let mut next = normalize_workspace(
        prior["direction"].as_str().ok_or(Error::Integrity)?,
        lang,
        &raw,
        next_revision,
    )
    .map_err(|error| Error::BadDraft(error.to_string()))?;
    next["updated_at"] = json!(updated_at);
    let ready = readiness(&next).map_err(|_| Error::Integrity)?;
    let hash = stored.paper_hash;
    let request = json!({
        "user_id":owner,"paper_hash":hash,"lang":lang,"expected_revision":expected_revision,
        "workspace":next,"updated_at":updated_at,
    });
    let nonce = random_hex(16).map_err(|_| Error::Integrity)?;
    let receipt = format!("research.workspace.draft:{hash}:{expected_revision}:{nonce}");
    let committed =
        |row: &Value| row["revision"].as_i64() == Some(next_revision) && row["workspace"] == next;
    match routes
        .command(
            "research.workspace.put",
            request.as_object().unwrap().clone(),
            Some(receipt),
        )
        .await
    {
        Ok(row) if committed(&row) => {}
        Ok(_) => {
            let row = query_workspace(routes, owner, &hash, lang)
                .await
                .map_err(Error::Storage)?;
            if !committed(&row) {
                return Err(Error::Integrity);
            }
        }
        Err(error) if error.code == "database_conflict" => return Err(Error::Stale),
        Err(error) if error.retryable => {
            let row = query_workspace(routes, owner, &hash, lang).await;
            if !row.is_ok_and(|row| committed(&row)) {
                return Err(Error::Storage(error));
            }
        }
        Err(error) => return Err(Error::Storage(error)),
    }
    Ok(json!({"workspace":next,"readiness":ready}))
}
