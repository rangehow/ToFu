//! Atomic owner draft edits and manuscript source scaffolding.

use super::NativeRoutes;
use crate::routes::{
    random_hex,
    research::workspace_read::{load_workspace, query_workspace},
    RouteStorageError,
};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};
use tofu_research::research::{
    discovery_lit::scaffold_source_files,
    program::{empty_history, normalize_source_path, readiness},
    records_action::{empty_workspace, normalize_workspace, validate_workspace_save_runs},
};

const PROTECTED_FIELDS: &[&str] = &[
    "selected_idea_id",
    "selected_idea_source_task_id",
    "capability_bindings",
    "runs",
    "claims",
    "history",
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

    // Existing evidence, selection and published artifacts require the
    // Research workflow that owns their durable references.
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
    let existing_sources = prior["source_files"].as_array().ok_or(Error::Integrity)?;
    if kind == SaveKind::ManuscriptScaffold {
        if submitted
            .get("source_files")
            .is_some_and(|value| value != &prior["source_files"])
        {
            return Err(Error::BadDraft(
                "Research workspace field source_files is protected".into(),
            ));
        }
        let sources = scaffold_source_files(&raw, updated_at)
            .map_err(|error| Error::BadDraft(error.to_string()))?;
        if !sources.starts_with(existing_sources) {
            return Err(Error::Integrity);
        }
        tofu_paper::tex_diagnostics::validate_source_records(&sources, "main.tex")
            .map_err(|error| Error::BadDraft(error.to_string()))?;
        raw["source_files"] = Value::Array(sources);
        raw["stage"] = json!("writing");
    } else if let Some(sources) = submitted.get("source_files") {
        raw["source_files"] =
            Value::Array(prepare_source_edits(sources, existing_sources, updated_at)?);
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
    let mut request = Map::new();
    request.insert("user_id".to_owned(), Value::from(owner));
    request.insert("paper_hash".to_owned(), Value::String(hash.clone()));
    request.insert("lang".to_owned(), Value::String(lang.to_owned()));
    request.insert(
        "expected_revision".to_owned(),
        Value::from(expected_revision),
    );
    request.insert("workspace".to_owned(), next.clone());
    request.insert("updated_at".to_owned(), Value::from(updated_at));
    let nonce = random_hex(16).map_err(|_| Error::Integrity)?;
    let receipt = format!("research.workspace.draft:{hash}:{expected_revision}:{nonce}");
    let committed =
        |row: &Value| row["revision"].as_i64() == Some(next_revision) && row["workspace"] == next;
    match routes
        .command("research.workspace.put", request, Some(receipt))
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

fn prepare_source_edits(
    submitted: &Value,
    existing: &[Value],
    updated_at: i64,
) -> Result<Vec<Value>, Error> {
    let invalid = || {
        Error::BadDraft(
            "Research source files require exact text and portable relative paths".into(),
        )
    };
    let submitted = submitted.as_array().ok_or_else(invalid)?;
    let existing_by_path: HashMap<_, _> = existing
        .iter()
        .filter_map(|record| Some((record["path"].as_str()?, record)))
        .collect();
    let sources = submitted
        .iter()
        .map(|record| {
            let path = record["path"].as_str().ok_or_else(invalid)?;
            let content = record["content"].as_str().ok_or_else(invalid)?;
            if path.is_empty() || normalize_source_path(&record["path"]) != path {
                return Err(invalid());
            }
            if let Some(prior) = existing_by_path
                .get(path)
                .filter(|prior| prior["content"].as_str() == Some(content))
            {
                return Ok((*prior).clone());
            }
            Ok(json!({"path":path,"content":content,"updated_at":updated_at}))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if let Some(first) = sources.first() {
        let main_file = first["path"].as_str().ok_or(Error::Integrity)?;
        tofu_paper::tex_diagnostics::validate_source_records(&sources, main_file)
            .map_err(|error| Error::BadDraft(error.to_string()))?;
    }
    Ok(sources)
}
