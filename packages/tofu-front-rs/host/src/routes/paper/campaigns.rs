//! Owner-scoped conference deadline (DDL) smart submission campaigns and
//! submission artifact collection routes:
//! - `GET` / `HEAD` `/api/v4/paper/campaigns`
//! - `POST` `/api/v4/paper/campaigns`
//! - `PUT` / `DELETE` `/api/v4/paper/campaigns/{campaign_id}`
//! - `POST` `/api/v4/paper/campaigns/{campaign_id}/bundle.zip`
//! - `POST` `/api/v4/paper/campaigns/{campaign_id}/export`
//! - `POST` `/api/v4/paper/submissions/bundle.zip`
//! - `POST` `/api/v4/paper/submissions/export`
//!
//! Campaigns persist through the storage authority (`record.get`/`record.list`/
//! `record.put`/`record.delete`) under namespace `paper.submission_campaign.v1`,
//! keyed by `{owner_user_id}:{campaign_id}`, so TofuDB, SQLite, and PostgreSQL
//! behave identically with strict owner/tenant isolation (`AGENTS.md` Principle 1).

use super::project_overview::{
    asset_url_prefix_for, load_or_analyze_paper_overview_without_git_status_sync,
    resolve_owned_projects, OwnedProject,
};
use super::*;
use crate::routes::{is_personal_deployment, tenant_id_str};
use http::header::{
    HeaderName, HeaderValue, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_TYPE,
    X_CONTENT_TYPE_OPTIONS,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;
use tofu_paper::project_overview::{
    PaperManuscriptOverview, PaperOverviewInput, PaperProjectOverview,
};
use tofu_paper::submission_bundle::{
    build_submission_bundle_zip, export_submission_bundle_to_dir, normalize_venue, slugify_id,
    submission_policy_venue_id, venue_matches_campaign, BundleOptions, BundlePaperInput,
    NormalizedVenue, AUDIT_RECEIPT_FILENAMES,
};

pub(super) use tofu_storage_client::contract::PAPER_SUBMISSION_CAMPAIGN_NAMESPACE as CAMPAIGN_NAMESPACE;
const CAMPAIGN_SCHEMA: &str = "paper.submission_campaign.v1";
const RECORD_LIST_PAGE: i64 = 500;
const VALID_SUBMISSION_STAGES: [&str; 6] = [
    "drafting",
    "auditing",
    "ready",
    "packaged",
    "submitted",
    "withdrawn",
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CampaignManuscriptRef {
    project_id: String,
    project_path: String,
    manuscript_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CampaignManuscriptStatus {
    status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    submission_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    updated_at_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SubmissionCampaignRecord {
    schema: String,
    owner: i64,
    tenant_id: String,
    id: String,
    title: String,
    venue: String,
    #[serde(default)]
    venue_aliases: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cycle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    abstract_deadline_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    submission_deadline_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    deadline_timezone: Option<String>,
    #[serde(default = "default_true")]
    auto_collect: bool,
    #[serde(default)]
    pinned_manuscripts: Vec<CampaignManuscriptRef>,
    #[serde(default)]
    excluded_manuscripts: Vec<CampaignManuscriptRef>,
    #[serde(default)]
    manuscript_statuses: BTreeMap<String, CampaignManuscriptStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    export_dir: Option<String>,
    #[serde(default)]
    archived: bool,
    created_at_ms: i64,
    updated_at_ms: i64,
}

fn default_true() -> bool {
    true
}

fn manuscript_composite_key(project_id: &str, manuscript_id: &str) -> String {
    format!("{project_id}:{manuscript_id}")
}

fn is_valid_campaign_id(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty()
        && trimmed.len() <= 128
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn campaign_storage_key(owner_id: i64, campaign_id: &str) -> String {
    format!("{owner_id}:{campaign_id}")
}

fn opt_trimmed_string(val: Option<&Value>, max_chars: usize) -> Option<String> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.chars().count() <= max_chars)
        .map(str::to_owned)
}

fn parse_string_list(val: Option<&Value>, max_items: usize, max_chars: usize) -> Vec<String> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in arr.iter().take(max_items) {
        if let Some(s) = opt_trimmed_string(Some(item), max_chars) {
            let key = s.to_ascii_lowercase();
            if seen.insert(key) {
                out.push(s);
            }
        }
    }
    out
}

fn parse_manuscript_ref(val: &Value) -> Option<CampaignManuscriptRef> {
    let obj = val.as_object()?;
    let project_id = opt_trimmed_string(obj.get("project_id"), 128)?;
    let manuscript_id = opt_trimmed_string(obj.get("manuscript_id"), 128)?;
    let project_path = opt_trimmed_string(obj.get("project_path"), 4096).unwrap_or_default();
    Some(CampaignManuscriptRef {
        project_id,
        project_path,
        manuscript_id,
    })
}

fn parse_manuscript_refs(val: Option<&Value>) -> Vec<CampaignManuscriptRef> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in arr {
        if let Some(r) = parse_manuscript_ref(item) {
            let key = manuscript_composite_key(&r.project_id, &r.manuscript_id);
            if seen.insert(key) {
                out.push(r);
            }
        }
    }
    out
}

fn ref_matches(r: &CampaignManuscriptRef, project_id: &str, manuscript_id: &str) -> bool {
    r.project_id == project_id && r.manuscript_id == manuscript_id
}

#[derive(Clone)]
struct DiscoveredManuscript {
    key: String,
    project: OwnedProject,
    manuscript: PaperManuscriptOverview,
    target_venue: Option<String>,
    normalized_venue: Option<NormalizedVenue>,
    has_audit_receipts: bool,
    panel_score: Option<f64>,
    panel_scale_max: Option<f64>,
    panel_decision: Option<String>,
    panel_accepted_ccfa: Option<bool>,
}

fn manuscript_has_audit_receipts(canon_root: &Path, ms: &PaperManuscriptOverview) -> bool {
    let ms_dir = ms
        .main_tex_path
        .as_deref()
        .and_then(|rel| canon_root.join(rel).parent().map(Path::to_path_buf))
        .or_else(|| {
            ms.pdf_rel_path
                .as_deref()
                .and_then(|rel| canon_root.join(rel).parent().map(Path::to_path_buf))
        })
        .unwrap_or_else(|| canon_root.to_path_buf());
    let tofu_dir = ms_dir.join(".tofu");
    AUDIT_RECEIPT_FILENAMES
        .iter()
        .any(|name| std::fs::symlink_metadata(tofu_dir.join(name)).is_ok_and(|m| m.is_file()))
}

fn panel_metrics_of(
    ms: &PaperManuscriptOverview,
) -> (Option<f64>, Option<f64>, Option<String>, Option<bool>) {
    let Some(obj) = ms
        .submission_readiness
        .multi_model_panel
        .as_ref()
        .and_then(Value::as_object)
    else {
        return (None, None, None, None);
    };
    let score = obj
        .get("mean_venue_overall")
        .or_else(|| obj.get("ac_venue_overall"))
        .and_then(Value::as_f64);
    let scale = obj.get("scale_max").and_then(Value::as_f64);
    let decision = obj
        .get("consensus_decision")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let accepted = obj.get("accepted_ccfa").and_then(Value::as_bool);
    (score, scale, decision, accepted)
}

async fn scan_owned_paper_inventory(
    routes: &NativeRoutes,
    owner_id: i64,
    tenant_id: &str,
) -> (Vec<DiscoveredManuscript>, i64) {
    let owned = resolve_owned_projects(routes, owner_id).await;
    let now_ms = now_millis();

    let scan_tasks = owned.into_iter().map(|project| {
        let tenant_for_task = tenant_id.to_owned();
        let input = PaperOverviewInput {
            project_id: project.id.clone(),
            project_path: project.canon_path.clone(),
            project_name: project.name.clone(),
            asset_url_prefix: asset_url_prefix_for(&project),
            retained_builds: Vec::new(),
            cached_review: None,
            now_ms,
        };
        crate::spawn_blocking(move || {
            let ov: Arc<PaperProjectOverview> =
                load_or_analyze_paper_overview_without_git_status_sync(
                    owner_id,
                    tenant_for_task,
                    input,
                );
            let receipts_flags: Vec<bool> = ov
                .manuscripts
                .iter()
                .map(|ms| manuscript_has_audit_receipts(&project.canon_path, ms))
                .collect();
            (project, ov, receipts_flags)
        })
    });

    let results = futures_util::future::join_all(scan_tasks).await;
    let mut by_canon_file: HashMap<PathBuf, DiscoveredManuscript> = HashMap::new();
    let mut max_scanned_ms = 0i64;

    for res in results {
        let Ok((project, overview, receipts_flags)) = res else {
            continue;
        };
        if !overview.is_paper_project {
            continue;
        }
        max_scanned_ms = max_scanned_ms.max(overview.scanned_at_ms);
        for (ms, has_receipts) in overview.manuscripts.iter().cloned().zip(receipts_flags) {
            let leaf_rel = ms
                .main_tex_path
                .as_deref()
                .or(ms.pdf_rel_path.as_deref())
                .unwrap_or(&ms.id);
            let canon_leaf = project.canon_path.join(leaf_rel);
            let target_venue = ms
                .submission_readiness
                .venue
                .clone()
                .or_else(|| ms.venue_hint.clone());
            let normalized_venue = normalize_venue(
                target_venue.as_deref(),
                ms.main_tex_path.as_deref().or(ms.pdf_rel_path.as_deref()),
            );
            let (panel_score, panel_scale_max, panel_decision, panel_accepted_ccfa) =
                panel_metrics_of(&ms);
            let key = manuscript_composite_key(&project.id, &ms.id);
            let item = DiscoveredManuscript {
                key,
                project: project.clone(),
                manuscript: ms,
                target_venue,
                normalized_venue,
                has_audit_receipts: has_receipts,
                panel_score,
                panel_scale_max,
                panel_decision,
                panel_accepted_ccfa,
            };
            match by_canon_file.get(&canon_leaf) {
                Some(existing)
                    if existing.project.lead_conversation_id.is_some()
                        && item.project.lead_conversation_id.is_none() => {}
                _ => {
                    by_canon_file.insert(canon_leaf, item);
                }
            }
        }
    }

    let mut items: Vec<DiscoveredManuscript> = by_canon_file.into_values().collect();
    items.sort_by(|a, b| {
        let rank = |m: &DiscoveredManuscript| -> (u8, i64, String) {
            let v_rank = match m.manuscript.submission_readiness.verdict.as_str() {
                "green" => 0,
                "amber" => 1,
                "red" => 2,
                _ => 3,
            };
            (
                v_rank,
                -m.manuscript.compiled_at_ms.unwrap_or(0),
                m.manuscript.title.to_ascii_lowercase(),
            )
        };
        rank(a).cmp(&rank(b))
    });

    (items, max_scanned_ms)
}

fn default_submission_status(ms: &PaperManuscriptOverview) -> &'static str {
    let verdict = ms.submission_readiness.verdict.as_str();
    if verdict == "green" && ms.compile_status == "compiled" && !ms.pdf_is_stale {
        "ready"
    } else if ms.compile_status == "compiled" {
        "auditing"
    } else {
        "drafting"
    }
}

fn project_paper_item(
    item: &DiscoveredManuscript,
    source_origin: &str,
    status_override: Option<&CampaignManuscriptStatus>,
) -> Value {
    let ms = &item.manuscript;
    let force_submit = ms
        .submission_readiness
        .user_override
        .as_ref()
        .is_some_and(|o| o.force_submit);
    let force_submit_reason = ms
        .submission_readiness
        .user_override
        .as_ref()
        .filter(|o| o.force_submit && !o.reason.trim().is_empty())
        .map(|o| o.reason.clone());
    let submission_status = status_override
        .map(|s| s.status.as_str())
        .unwrap_or_else(|| default_submission_status(ms));
    let submission_id = status_override.and_then(|s| s.submission_id.clone());
    let submission_note = status_override.and_then(|s| s.note.clone());
    json!({
        "key": item.key,
        "project_id": item.project.id,
        "project_path": item.project.display_path,
        "project_name": item.project.name,
        "lead_conversation_id": item.project.lead_conversation_id,
        "lead_name": item.project.lead_name,
        "manuscript_id": ms.id,
        "title": ms.title,
        "authors": ms.authors,
        "abstract_text": ms.abstract_text,
        "venue_hint": ms.venue_hint,
        "target_venue": item.target_venue,
        "normalized_venue": item.normalized_venue,
        "main_tex_path": ms.main_tex_path,
        "pdf_rel_path": ms.pdf_rel_path,
        "pdf_url": ms.pdf_url,
        "compile_status": ms.compile_status,
        "compiled_at_ms": ms.compiled_at_ms,
        "pdf_is_stale": ms.pdf_is_stale,
        "page_count": ms.page_count,
        "figure_count": ms.figure_count,
        "table_count": ms.table_count,
        "citation_count": ms.citation_count,
        "verdict": if ms.submission_readiness.verdict.is_empty() { "unknown" } else { ms.submission_readiness.verdict.as_str() },
        "open_blocker_count": ms.check_health.open_blocker_count,
        "warning_count": ms.check_health.warning_count,
        "force_submit": force_submit,
        "force_submit_reason": force_submit_reason,
        "panel_score": item.panel_score,
        "panel_scale_max": item.panel_scale_max,
        "panel_decision": item.panel_decision,
        "panel_accepted_ccfa": item.panel_accepted_ccfa,
        "review_score": ms.check_health.review_score,
        "blocking_gaps": ms.submission_readiness.blocking_gaps,
        "next_actions": ms.submission_readiness.next_actions,
        "source_origin": source_origin,
        "submission_status": submission_status,
        "submission_id": submission_id,
        "submission_note": submission_note,
        "has_audit_receipts": item.has_audit_receipts,
    })
}

fn venue_policy_summary_json(venue: &str) -> Value {
    let Some(policy_id) = submission_policy_venue_id(venue) else {
        return Value::Null;
    };
    let Ok(file) = tofu_research::research::submission_policy::bundled_policy_file() else {
        return Value::Null;
    };
    let Some(vp) = file.venues.into_iter().find(|v| v.venue_id == policy_id) else {
        return Value::Null;
    };
    let rules: Vec<Value> = vp
        .rules
        .into_iter()
        .map(|r| {
            json!({
                "rule_id": r.rule_id,
                "label": r.label,
                "limit": r.limit,
                "status": r.status,
            })
        })
        .collect();
    json!({
        "venue_id": vp.venue_id,
        "display_name": vp.display_name,
        "edition": vp.edition,
        "source_url": vp.source_url,
        "quote": vp.quote,
        "rules": rules,
    })
}

fn venue_presets_json() -> Vec<Value> {
    let catalogue = tofu_research::research::venue::shipped_catalogue();
    let mut presets: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    if let Some(editions) = catalogue.get("editions").and_then(Value::as_array) {
        for ed in editions {
            if ed.get("status").and_then(Value::as_str) != Some("pinned") {
                continue;
            }
            let Some(id) = ed.get("id").and_then(Value::as_str) else {
                continue;
            };
            let Some(conference) = ed.get("conference").and_then(Value::as_str) else {
                continue;
            };
            if !seen.insert(id.to_owned()) {
                continue;
            }
            presets.push(json!({
                "id": id,
                "label": conference,
                "venue": ed.get("venue").and_then(Value::as_str).unwrap_or(id),
                "year": ed.get("year").and_then(Value::as_u64),
            }));
        }
    }
    presets.sort_by(|a, b| {
        let a_lbl = a.get("label").and_then(Value::as_str).unwrap_or("");
        let b_lbl = b.get("label").and_then(Value::as_str).unwrap_or("");
        a_lbl.cmp(b_lbl)
    });
    presets
}

async fn load_owned_campaigns(
    routes: &NativeRoutes,
    owner_id: i64,
    tenant_id: &str,
) -> Result<Vec<(SubmissionCampaignRecord, u64)>, RouteStorageError> {
    let prefix = format!("{owner_id}:");
    let mut after_key = String::new();
    let mut out = Vec::new();
    loop {
        let mut payload = Map::new();
        payload.insert(
            "namespace".to_owned(),
            Value::String(CAMPAIGN_NAMESPACE.to_owned()),
        );
        payload.insert("prefix".to_owned(), Value::String(prefix.clone()));
        payload.insert("user_id".to_owned(), Value::from(owner_id));
        payload.insert("limit".to_owned(), Value::from(RECORD_LIST_PAGE));
        if !after_key.is_empty() {
            payload.insert("after_key".to_owned(), Value::String(after_key.clone()));
        }
        let rows = match routes.query("record.list", payload).await {
            Ok(Value::Array(items)) => items,
            Ok(_) => break,
            Err(err) => return Err(err),
        };
        let count = rows.len() as i64;
        let last_key = rows
            .last()
            .and_then(|r| r.get("key"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        for row in rows {
            let version = row.get("version").and_then(Value::as_u64).unwrap_or(1);
            let Some(val) = row.get("value") else {
                continue;
            };
            let Ok(rec) = serde_json::from_value::<SubmissionCampaignRecord>(val.clone()) else {
                continue;
            };
            if rec.owner == owner_id && rec.tenant_id == tenant_id {
                out.push((rec, version));
            }
        }
        if count < RECORD_LIST_PAGE || last_key.is_empty() || last_key == after_key {
            break;
        }
        after_key = last_key;
    }
    Ok(out)
}

async fn load_one_campaign(
    routes: &NativeRoutes,
    owner_id: i64,
    tenant_id: &str,
    campaign_id: &str,
) -> Result<Option<(SubmissionCampaignRecord, u64)>, RouteStorageError> {
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(CAMPAIGN_NAMESPACE.to_owned()),
    );
    payload.insert(
        "key".to_owned(),
        Value::String(campaign_storage_key(owner_id, campaign_id)),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    let row = routes.query("record.get", payload).await?;
    if row.is_null() {
        return Ok(None);
    }
    let version = row.get("version").and_then(Value::as_u64).unwrap_or(1);
    let Some(val) = row.get("value") else {
        return Ok(None);
    };
    let Ok(rec) = serde_json::from_value::<SubmissionCampaignRecord>(val.clone()) else {
        return Ok(None);
    };
    if rec.owner != owner_id || rec.tenant_id != tenant_id {
        return Ok(None);
    }
    Ok(Some((rec, version)))
}

async fn save_campaign_record(
    routes: &NativeRoutes,
    owner_id: i64,
    record: &SubmissionCampaignRecord,
    expected_version: u64,
) -> Result<(), RouteStorageError> {
    let value = serde_json::to_value(record).map_err(|err| {
        RouteStorageError::new(
            "serialization_error",
            err.to_string(),
            false,
            None,
            Some("record.put".to_owned()),
        )
    })?;
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(CAMPAIGN_NAMESPACE.to_owned()),
    );
    payload.insert(
        "key".to_owned(),
        Value::String(campaign_storage_key(owner_id, &record.id)),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("value".to_owned(), value);
    payload.insert("expected_version".to_owned(), Value::from(expected_version));
    let suffix = random_hex(8).unwrap_or_else(|_| format!("{}", now_millis()));
    let cmd_id = format!(
        "paper-campaign-put:{owner_id}:{}:{expected_version}:{suffix}",
        record.id
    );
    routes
        .command("record.put", payload, Some(cmd_id))
        .await
        .map(|_| ())
}

fn match_campaign_papers<'a>(
    campaign: &SubmissionCampaignRecord,
    inventory: &'a [DiscoveredManuscript],
) -> Vec<(&'a DiscoveredManuscript, &'static str)> {
    let mut matched: Vec<(&'a DiscoveredManuscript, &'static str)> = Vec::new();
    let mut seen_keys: HashSet<&str> = HashSet::new();

    for pin in &campaign.pinned_manuscripts {
        if let Some(found) = inventory.iter().find(|item| {
            item.project.id == pin.project_id && item.manuscript.id == pin.manuscript_id
        }) {
            if seen_keys.insert(found.key.as_str()) {
                matched.push((found, "pinned"));
            }
        }
    }

    if campaign.auto_collect {
        for item in inventory {
            if seen_keys.contains(item.key.as_str()) {
                continue;
            }
            if campaign
                .excluded_manuscripts
                .iter()
                .any(|ex| ref_matches(ex, &item.project.id, &item.manuscript.id))
            {
                continue;
            }
            let path_hint = item
                .manuscript
                .main_tex_path
                .as_deref()
                .or(item.manuscript.pdf_rel_path.as_deref());
            if venue_matches_campaign(
                item.target_venue.as_deref(),
                path_hint,
                &campaign.venue,
                &campaign.venue_aliases,
            ) {
                seen_keys.insert(item.key.as_str());
                matched.push((item, "auto"));
            }
        }
    }

    matched
}

fn project_campaign(
    campaign: &SubmissionCampaignRecord,
    inventory: &[DiscoveredManuscript],
) -> Value {
    let matched = match_campaign_papers(campaign, inventory);
    let mut ready_count = 0usize;
    let mut attention_count = 0usize;
    let mut blocker_count = 0usize;
    let mut submitted_count = 0usize;
    let mut packaged_count = 0usize;
    let mut missing_pdf_count = 0usize;
    let mut projected_items = Vec::with_capacity(matched.len());

    for (item, origin) in matched {
        let status_ov = campaign.manuscript_statuses.get(&item.key);
        let eff_status = status_ov
            .map(|s| s.status.as_str())
            .unwrap_or_else(|| default_submission_status(&item.manuscript));
        match eff_status {
            "submitted" => submitted_count += 1,
            "packaged" => packaged_count += 1,
            _ => {}
        }
        let verdict = item.manuscript.submission_readiness.verdict.as_str();
        if item.manuscript.pdf_rel_path.is_none() || item.manuscript.compile_status != "compiled" {
            missing_pdf_count += 1;
        }
        if verdict == "green"
            && !item.manuscript.pdf_is_stale
            && item.manuscript.compile_status == "compiled"
        {
            ready_count += 1;
        } else if verdict == "red" || item.manuscript.check_health.open_blocker_count > 0 {
            blocker_count += 1;
        } else {
            attention_count += 1;
        }
        projected_items.push(project_paper_item(item, origin, status_ov));
    }

    json!({
        "id": campaign.id,
        "title": campaign.title,
        "venue": campaign.venue,
        "normalized_venue": normalize_venue(Some(&campaign.venue), None),
        "venue_aliases": campaign.venue_aliases,
        "cycle": campaign.cycle,
        "target_count": campaign.target_count,
        "abstract_deadline_ms": campaign.abstract_deadline_ms,
        "submission_deadline_ms": campaign.submission_deadline_ms,
        "deadline_timezone": campaign.deadline_timezone,
        "auto_collect": campaign.auto_collect,
        "pinned_manuscripts": campaign.pinned_manuscripts,
        "excluded_manuscripts": campaign.excluded_manuscripts,
        "export_dir": campaign.export_dir,
        "archived": campaign.archived,
        "created_at_ms": campaign.created_at_ms,
        "updated_at_ms": campaign.updated_at_ms,
        "collected_count": projected_items.len(),
        "ready_count": ready_count,
        "attention_count": attention_count,
        "blocker_count": blocker_count,
        "submitted_count": submitted_count,
        "packaged_count": packaged_count,
        "missing_pdf_count": missing_pdf_count,
        "policy": venue_policy_summary_json(&campaign.venue),
        "items": projected_items,
    })
}

fn build_smart_venue_groups(inventory: &[DiscoveredManuscript]) -> Vec<Value> {
    struct GroupAcc<'a> {
        venue_display: String,
        family: String,
        year: Option<u32>,
        items: Vec<&'a DiscoveredManuscript>,
    }
    let mut groups: BTreeMap<String, GroupAcc<'_>> = BTreeMap::new();
    for item in inventory {
        let (key, display, family, year) = match &item.normalized_venue {
            Some(nv) => (
                nv.canonical_key.clone(),
                nv.display.clone(),
                nv.family.clone(),
                nv.year,
            ),
            None => (
                "unassigned".to_owned(),
                "Unassigned Venue".to_owned(),
                "unassigned".to_owned(),
                None,
            ),
        };
        groups
            .entry(key)
            .or_insert_with(|| GroupAcc {
                venue_display: display,
                family,
                year,
                items: Vec::new(),
            })
            .items
            .push(item);
    }

    let mut out: Vec<(usize, bool, String, Value)> = Vec::with_capacity(groups.len());
    for (key, acc) in groups {
        let mut ready_count = 0usize;
        let mut attention_count = 0usize;
        let mut blocker_count = 0usize;
        let mut items_json = Vec::with_capacity(acc.items.len());
        for item in &acc.items {
            let verdict = item.manuscript.submission_readiness.verdict.as_str();
            if verdict == "green"
                && !item.manuscript.pdf_is_stale
                && item.manuscript.compile_status == "compiled"
            {
                ready_count += 1;
            } else if verdict == "red" || item.manuscript.check_health.open_blocker_count > 0 {
                blocker_count += 1;
            } else {
                attention_count += 1;
            }
            items_json.push(project_paper_item(item, "auto", None));
        }
        let policy = if key == "unassigned" {
            Value::Null
        } else {
            venue_policy_summary_json(&acc.venue_display)
        };
        let count = acc.items.len();
        let is_unassigned = key == "unassigned";
        let val = json!({
            "key": key,
            "venue": acc.venue_display,
            "family": acc.family,
            "year": acc.year,
            "paper_count": count,
            "ready_count": ready_count,
            "attention_count": attention_count,
            "blocker_count": blocker_count,
            "policy": policy,
            "items": items_json,
        });
        out.push((count, is_unassigned, key, val));
    }
    // Assigned venues first (most papers first), unassigned last.
    out.sort_by(|a, b| {
        a.1.cmp(&b.1)
            .then_with(|| b.0.cmp(&a.0))
            .then_with(|| a.2.cmp(&b.2))
    });
    out.into_iter().map(|(_, _, _, v)| v).collect()
}

/// `GET` / `HEAD` / `POST` `/api/v4/paper/campaigns`
pub(super) async fn handle_paper_campaigns(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !paper_document_tenant_matches(routes, principal) {
        return v4_not_found(method, "Not found", path, request_id);
    }
    let tenant_id = tenant_id_str(principal);

    if matches!(method, &Method::GET | &Method::HEAD) {
        let (campaigns_res, (inventory, scanned_at_ms)) = tokio::join!(
            load_owned_campaigns(routes, owner_id, &tenant_id),
            scan_owned_paper_inventory(routes, owner_id, &tenant_id),
        );
        let mut records = match campaigns_res {
            Ok(list) => list.into_iter().map(|(r, _)| r).collect::<Vec<_>>(),
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        records.sort_by(|a, b| {
            a.archived
                .cmp(&b.archived)
                .then_with(|| {
                    a.submission_deadline_ms
                        .unwrap_or(i64::MAX)
                        .cmp(&b.submission_deadline_ms.unwrap_or(i64::MAX))
                })
                .then_with(|| b.updated_at_ms.cmp(&a.updated_at_ms))
        });

        let campaigns: Vec<Value> = records
            .iter()
            .map(|c| project_campaign(c, &inventory))
            .collect();
        let smart_venue_groups = build_smart_venue_groups(&inventory);
        let all_papers: Vec<Value> = inventory
            .iter()
            .map(|item| project_paper_item(item, "auto", None))
            .collect();
        let payload = json!({
            "campaigns": campaigns,
            "smart_venue_groups": smart_venue_groups,
            "all_papers": all_papers,
            "venue_presets": venue_presets_json(),
            "scanned_at_ms": scanned_at_ms,
        });
        return v4_conditional_read_response(method, headers, &payload, request_id);
    }

    if *method == Method::POST {
        let data = match parse_json_body(
            body,
            headers,
            false,
            false,
            Some(&[
                "id",
                "title",
                "venue",
                "venue_aliases",
                "cycle",
                "target_count",
                "abstract_deadline_ms",
                "submission_deadline_ms",
                "deadline_timezone",
                "auto_collect",
                "pinned_manuscripts",
                "excluded_manuscripts",
                "export_dir",
            ]),
        ) {
            Ok(map) => map,
            Err(detail) => return v4_bad_request(method, &detail, path, request_id),
        };
        let Some(title) = opt_trimmed_string(data.get("title"), 200) else {
            return v4_bad_request(method, "title is required", path, request_id);
        };
        let Some(venue) = opt_trimmed_string(data.get("venue"), 128) else {
            return v4_bad_request(method, "venue is required", path, request_id);
        };
        let id = match opt_trimmed_string(data.get("id"), 128) {
            Some(raw) if is_valid_campaign_id(&raw) => raw,
            Some(_) => return v4_bad_request(method, "invalid campaign id", path, request_id),
            None => {
                let slug = slugify_id(&venue);
                let suffix = random_hex(4).unwrap_or_else(|_| format!("{}", now_millis() % 100000));
                if slug.is_empty() {
                    format!("ddl-{suffix}")
                } else {
                    format!("ddl-{slug}-{suffix}")
                }
            }
        };
        let target_count = match data.get("target_count") {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_u64().and_then(|n| u32::try_from(n).ok()) {
                Some(n) if (1..=100).contains(&n) => Some(n),
                _ => {
                    return v4_bad_request(
                        method,
                        "target_count must be between 1 and 100",
                        path,
                        request_id,
                    );
                }
            },
        };
        let now_ms = now_millis();
        let record = SubmissionCampaignRecord {
            schema: CAMPAIGN_SCHEMA.to_owned(),
            owner: owner_id,
            tenant_id: tenant_id.clone(),
            id: id.clone(),
            title,
            venue,
            venue_aliases: parse_string_list(data.get("venue_aliases"), 16, 128),
            cycle: opt_trimmed_string(data.get("cycle"), 64),
            target_count,
            abstract_deadline_ms: data.get("abstract_deadline_ms").and_then(Value::as_i64),
            submission_deadline_ms: data.get("submission_deadline_ms").and_then(Value::as_i64),
            deadline_timezone: opt_trimmed_string(data.get("deadline_timezone"), 64),
            auto_collect: data
                .get("auto_collect")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            pinned_manuscripts: parse_manuscript_refs(data.get("pinned_manuscripts")),
            excluded_manuscripts: parse_manuscript_refs(data.get("excluded_manuscripts")),
            manuscript_statuses: BTreeMap::new(),
            export_dir: opt_trimmed_string(data.get("export_dir"), 2048),
            archived: false,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        };
        if let Err(err) = save_campaign_record(routes, owner_id, &record, 0).await {
            return v4_storage_problem(method, &err, path, request_id, false);
        }
        let (inventory, _) = scan_owned_paper_inventory(routes, owner_id, &tenant_id).await;
        let projected = project_campaign(&record, &inventory);
        return v4_json_response(
            method,
            StatusCode::CREATED,
            &json!({ "campaign": projected }),
            request_id,
        );
    }

    v4_bad_request(method, "Unsupported method", path, request_id)
}

/// `PUT` / `DELETE` `/api/v4/paper/campaigns/{campaign_id}`
pub(super) async fn handle_paper_campaign_by_id(
    routes: &NativeRoutes,
    campaign_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !paper_document_tenant_matches(routes, principal) || !is_valid_campaign_id(campaign_id) {
        return v4_not_found(method, "Campaign not found", path, request_id);
    }
    let tenant_id = tenant_id_str(principal);

    let loaded = match load_one_campaign(routes, owner_id, &tenant_id, campaign_id).await {
        Ok(Some(pair)) => pair,
        Ok(None) => return v4_not_found(method, "Campaign not found", path, request_id),
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let (mut record, version) = loaded;

    if *method == Method::DELETE {
        let mut payload = Map::new();
        payload.insert(
            "namespace".to_owned(),
            Value::String(CAMPAIGN_NAMESPACE.to_owned()),
        );
        payload.insert(
            "key".to_owned(),
            Value::String(campaign_storage_key(owner_id, campaign_id)),
        );
        payload.insert("user_id".to_owned(), Value::from(owner_id));
        payload.insert("expected_version".to_owned(), Value::from(version));
        let suffix = random_hex(8).unwrap_or_else(|_| format!("{}", now_millis()));
        let cmd_id = format!("paper-campaign-del:{owner_id}:{campaign_id}:{version}:{suffix}");
        if let Err(err) = routes.command("record.delete", payload, Some(cmd_id)).await {
            return v4_storage_problem(method, &err, path, request_id, false);
        }
        return v4_json_response(
            method,
            StatusCode::OK,
            &json!({ "deleted": true, "id": campaign_id }),
            request_id,
        );
    }

    if *method == Method::PUT {
        let data = match parse_json_body(
            body,
            headers,
            false,
            false,
            Some(&[
                "title",
                "venue",
                "venue_aliases",
                "cycle",
                "target_count",
                "abstract_deadline_ms",
                "submission_deadline_ms",
                "deadline_timezone",
                "auto_collect",
                "pinned_manuscripts",
                "excluded_manuscripts",
                "pin_manuscript",
                "unpin_manuscript",
                "exclude_manuscript",
                "include_manuscript",
                "manuscript_status",
                "export_dir",
                "archived",
            ]),
        ) {
            Ok(map) => map,
            Err(detail) => return v4_bad_request(method, &detail, path, request_id),
        };

        if let Some(v) = data.get("title") {
            let Some(title) = opt_trimmed_string(Some(v), 200) else {
                return v4_bad_request(method, "title must be non-empty", path, request_id);
            };
            record.title = title;
        }
        if let Some(v) = data.get("venue") {
            let Some(venue) = opt_trimmed_string(Some(v), 128) else {
                return v4_bad_request(method, "venue must be non-empty", path, request_id);
            };
            record.venue = venue;
        }
        if data.contains_key("venue_aliases") {
            record.venue_aliases = parse_string_list(data.get("venue_aliases"), 16, 128);
        }
        if data.contains_key("cycle") {
            record.cycle = opt_trimmed_string(data.get("cycle"), 64);
        }
        if let Some(v) = data.get("target_count") {
            if v.is_null() {
                record.target_count = None;
            } else {
                match v.as_u64().and_then(|n| u32::try_from(n).ok()) {
                    Some(n) if (1..=100).contains(&n) => record.target_count = Some(n),
                    _ => {
                        return v4_bad_request(
                            method,
                            "target_count must be between 1 and 100",
                            path,
                            request_id,
                        );
                    }
                }
            }
        }
        if data.contains_key("abstract_deadline_ms") {
            record.abstract_deadline_ms = data.get("abstract_deadline_ms").and_then(Value::as_i64);
        }
        if data.contains_key("submission_deadline_ms") {
            record.submission_deadline_ms =
                data.get("submission_deadline_ms").and_then(Value::as_i64);
        }
        if data.contains_key("deadline_timezone") {
            record.deadline_timezone = opt_trimmed_string(data.get("deadline_timezone"), 64);
        }
        if let Some(auto) = data.get("auto_collect").and_then(Value::as_bool) {
            record.auto_collect = auto;
        }
        if data.contains_key("pinned_manuscripts") {
            record.pinned_manuscripts = parse_manuscript_refs(data.get("pinned_manuscripts"));
        }
        if data.contains_key("excluded_manuscripts") {
            record.excluded_manuscripts = parse_manuscript_refs(data.get("excluded_manuscripts"));
        }
        if let Some(pin) = data.get("pin_manuscript").and_then(parse_manuscript_ref) {
            record
                .excluded_manuscripts
                .retain(|e| !ref_matches(e, &pin.project_id, &pin.manuscript_id));
            if !record
                .pinned_manuscripts
                .iter()
                .any(|p| ref_matches(p, &pin.project_id, &pin.manuscript_id))
            {
                record.pinned_manuscripts.push(pin);
            }
        }
        if let Some(unpin) = data.get("unpin_manuscript").and_then(parse_manuscript_ref) {
            record
                .pinned_manuscripts
                .retain(|p| !ref_matches(p, &unpin.project_id, &unpin.manuscript_id));
        }
        if let Some(ex) = data
            .get("exclude_manuscript")
            .and_then(parse_manuscript_ref)
        {
            record
                .pinned_manuscripts
                .retain(|p| !ref_matches(p, &ex.project_id, &ex.manuscript_id));
            if !record
                .excluded_manuscripts
                .iter()
                .any(|e| ref_matches(e, &ex.project_id, &ex.manuscript_id))
            {
                record.excluded_manuscripts.push(ex);
            }
        }
        if let Some(inc) = data
            .get("include_manuscript")
            .and_then(parse_manuscript_ref)
        {
            record
                .excluded_manuscripts
                .retain(|e| !ref_matches(e, &inc.project_id, &inc.manuscript_id));
        }
        if let Some(status_obj) = data.get("manuscript_status").and_then(Value::as_object) {
            let key = opt_trimmed_string(status_obj.get("key"), 260).or_else(|| {
                let pid = opt_trimmed_string(status_obj.get("project_id"), 128)?;
                let mid = opt_trimmed_string(status_obj.get("manuscript_id"), 128)?;
                Some(manuscript_composite_key(&pid, &mid))
            });
            let stage = opt_trimmed_string(status_obj.get("status"), 32);
            let (Some(key), Some(stage)) = (key, stage) else {
                return v4_bad_request(
                    method,
                    "manuscript_status requires key (or project_id+manuscript_id) and status",
                    path,
                    request_id,
                );
            };
            if !VALID_SUBMISSION_STAGES.contains(&stage.as_str()) {
                return v4_bad_request(method, "invalid submission status", path, request_id);
            }
            record.manuscript_statuses.insert(
                key,
                CampaignManuscriptStatus {
                    status: stage,
                    submission_id: opt_trimmed_string(status_obj.get("submission_id"), 128),
                    note: opt_trimmed_string(status_obj.get("note"), 500),
                    updated_at_ms: now_millis(),
                },
            );
        }
        if data.contains_key("export_dir") {
            record.export_dir = opt_trimmed_string(data.get("export_dir"), 2048);
        }
        if let Some(archived) = data.get("archived").and_then(Value::as_bool) {
            record.archived = archived;
        }
        record.updated_at_ms = now_millis();

        if let Err(err) = save_campaign_record(routes, owner_id, &record, version).await {
            return v4_storage_problem(method, &err, path, request_id, false);
        }
        let (inventory, _) = scan_owned_paper_inventory(routes, owner_id, &tenant_id).await;
        let projected = project_campaign(&record, &inventory);
        return v4_json_response(
            method,
            StatusCode::OK,
            &json!({ "campaign": projected }),
            request_id,
        );
    }

    v4_bad_request(method, "Unsupported method", path, request_id)
}

fn expand_user_export_dir(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 2048 {
        return Err("export_dir is required".to_owned());
    }
    if trimmed.contains('\0') {
        return Err("export_dir contains invalid null byte".to_owned());
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        let home = std::env::var_os("HOME")
            .ok_or_else(|| "HOME environment variable is unavailable to expand `~/`".to_owned())?;
        Ok(PathBuf::from(home).join(rest))
    } else if trimmed == "~" {
        let home = std::env::var_os("HOME")
            .ok_or_else(|| "HOME environment variable is unavailable to expand `~`".to_owned())?;
        Ok(PathBuf::from(home))
    } else {
        let p = PathBuf::from(trimmed);
        if !p.is_absolute() {
            return Err("export_dir must be an absolute path or start with `~/`".to_owned());
        }
        Ok(p)
    }
}

fn build_bundle_inputs_from_matched(
    matched: &[(&DiscoveredManuscript, Option<&CampaignManuscriptStatus>)],
) -> Vec<BundlePaperInput> {
    matched
        .iter()
        .map(|(item, status_ov)| BundlePaperInput {
            project_id: item.project.id.clone(),
            project_name: item.project.name.clone(),
            canon_project_root: item.project.canon_path.clone(),
            lead_name: item.project.lead_name.clone(),
            lead_conversation_id: item.project.lead_conversation_id.clone(),
            submission_status: status_ov
                .map(|s| s.status.clone())
                .unwrap_or_else(|| default_submission_status(&item.manuscript).to_owned()),
            submission_note: status_ov.and_then(|s| s.note.clone()),
            manuscript: item.manuscript.clone(),
        })
        .collect()
}

fn zip_attachment_response(
    bundle_name: &str,
    zip_bytes: Vec<u8>,
    paper_count: usize,
    request_id: &str,
) -> Response<BoxBody> {
    let safe_name = {
        let s = slugify_id(bundle_name);
        if s.is_empty() {
            "submission-bundle".to_owned()
        } else {
            s
        }
    };
    let mut resp = Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, HeaderValue::from_static("application/zip"))
        .header(CACHE_CONTROL, HeaderValue::from_static("private, no-store"))
        .header(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"))
        .body(crate::full_body(bytes::Bytes::from(zip_bytes)))
        .unwrap_or_else(|_| Response::new(crate::full_body(bytes::Bytes::new())));
    if let Ok(val) = HeaderValue::from_str(&format!("attachment; filename=\"{safe_name}.zip\"")) {
        resp.headers_mut().insert(CONTENT_DISPOSITION, val);
    }
    if let Ok(val) = HeaderValue::from_str(&paper_count.to_string()) {
        resp.headers_mut()
            .insert(HeaderName::from_static("x-tofu-bundle-papers"), val);
    }
    if let Ok(val) = HeaderValue::from_str(request_id) {
        resp.headers_mut()
            .insert(HeaderName::from_static("x-request-id"), val);
    }
    resp
}

fn select_campaign_inputs(
    campaign: &SubmissionCampaignRecord,
    inventory: &[DiscoveredManuscript],
    only_keys: Option<&HashSet<String>>,
) -> Vec<BundlePaperInput> {
    let matched = match_campaign_papers(campaign, inventory);
    let pairs: Vec<(&DiscoveredManuscript, Option<&CampaignManuscriptStatus>)> = matched
        .into_iter()
        .filter(|(item, _)| only_keys.is_none_or(|set| set.contains(&item.key)))
        .map(|(item, _)| (item, campaign.manuscript_statuses.get(&item.key)))
        .collect();
    build_bundle_inputs_from_matched(&pairs)
}

fn select_adhoc_inputs(
    inventory: &[DiscoveredManuscript],
    venue_key: Option<&str>,
    manuscript_keys: &[String],
    manuscripts: &[CampaignManuscriptRef],
) -> Vec<BundlePaperInput> {
    let mut selected: Vec<(&DiscoveredManuscript, Option<&CampaignManuscriptStatus>)> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();

    if !manuscript_keys.is_empty() || !manuscripts.is_empty() {
        let key_set: HashSet<&str> = manuscript_keys.iter().map(String::as_str).collect();
        for item in inventory {
            let by_key = key_set.contains(item.key.as_str());
            let by_ref = manuscripts
                .iter()
                .any(|r| ref_matches(r, &item.project.id, &item.manuscript.id));
            if (by_key || by_ref) && seen.insert(item.key.as_str()) {
                selected.push((item, None));
            }
        }
    } else if let Some(vk) = venue_key.map(str::trim).filter(|s| !s.is_empty()) {
        for item in inventory {
            let item_vk = item
                .normalized_venue
                .as_ref()
                .map(|nv| nv.canonical_key.as_str())
                .unwrap_or("unassigned");
            if item_vk.eq_ignore_ascii_case(vk) && seen.insert(item.key.as_str()) {
                selected.push((item, None));
            }
        }
    }
    build_bundle_inputs_from_matched(&selected)
}

/// `POST /api/v4/paper/campaigns/{campaign_id}/bundle.zip`
pub(super) async fn handle_paper_campaign_bundle_zip(
    routes: &NativeRoutes,
    campaign_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !paper_document_tenant_matches(routes, principal) || !is_valid_campaign_id(campaign_id) {
        return v4_not_found(method, "Campaign not found", path, request_id);
    }
    let tenant_id = tenant_id_str(principal);
    let data = if body.is_empty() {
        Map::new()
    } else {
        match parse_json_body(
            body,
            headers,
            true,
            false,
            Some(&["manuscript_keys", "bundle_name"]),
        ) {
            Ok(map) => map,
            Err(detail) => return v4_bad_request(method, &detail, path, request_id),
        }
    };
    let (campaign, _) = match load_one_campaign(routes, owner_id, &tenant_id, campaign_id).await {
        Ok(Some(pair)) => pair,
        Ok(None) => return v4_not_found(method, "Campaign not found", path, request_id),
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let (inventory, _) = scan_owned_paper_inventory(routes, owner_id, &tenant_id).await;
    let only_keys: Option<HashSet<String>> = data.get("manuscript_keys").and_then(|v| {
        let list = parse_string_list(Some(v), 200, 260);
        (!list.is_empty()).then(|| list.into_iter().collect())
    });
    let inputs = select_campaign_inputs(&campaign, &inventory, only_keys.as_ref());
    if inputs.is_empty() {
        return v4_bad_request(
            method,
            "No papers matched this campaign to collect",
            path,
            request_id,
        );
    }
    let bundle_name = opt_trimmed_string(data.get("bundle_name"), 128)
        .unwrap_or_else(|| format!("{}-submission-bundle", slugify_id(&campaign.venue)));
    let opts = BundleOptions {
        bundle_name: bundle_name.clone(),
        campaign_id: Some(campaign.id.clone()),
        campaign_title: Some(campaign.title.clone()),
        venue: Some(campaign.venue.clone()),
        cycle: campaign.cycle.clone(),
        generated_at_ms: now_millis(),
    };
    let built = crate::spawn_blocking(move || build_submission_bundle_zip(&inputs, &opts)).await;
    match built {
        Ok(Ok((zip_bytes, receipt))) => zip_attachment_response(
            &receipt.bundle_name,
            zip_bytes,
            receipt.paper_count,
            request_id,
        ),
        Ok(Err(detail)) => v4_bad_request(method, &detail, path, request_id),
        Err(_) => v4_internal_error(
            method,
            "Failed to build submission bundle",
            path,
            request_id,
        ),
    }
}

/// `POST /api/v4/paper/campaigns/{campaign_id}/export`
pub(super) async fn handle_paper_campaign_export(
    routes: &NativeRoutes,
    campaign_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !paper_document_tenant_matches(routes, principal) || !is_valid_campaign_id(campaign_id) {
        return v4_not_found(method, "Campaign not found", path, request_id);
    }
    // TODO(enterprise): replace host directory export with object-storage upload in multi-user mode.
    if !is_personal_deployment() {
        return v4_forbidden(
            method,
            "Local directory export is only available in personal local deployments; download the ZIP archive instead",
            path,
            request_id,
        );
    }
    let tenant_id = tenant_id_str(principal);
    let data = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&[
            "export_dir",
            "bundle_name",
            "manuscript_keys",
            "mark_packaged",
        ]),
    ) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let (mut campaign, version) =
        match load_one_campaign(routes, owner_id, &tenant_id, campaign_id).await {
            Ok(Some(pair)) => pair,
            Ok(None) => return v4_not_found(method, "Campaign not found", path, request_id),
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
    let raw_export_dir = opt_trimmed_string(data.get("export_dir"), 2048)
        .or_else(|| campaign.export_dir.clone())
        .unwrap_or_default();
    let export_root = match expand_user_export_dir(&raw_export_dir) {
        Ok(p) => p,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let (inventory, _) = scan_owned_paper_inventory(routes, owner_id, &tenant_id).await;
    let only_keys: Option<HashSet<String>> = data.get("manuscript_keys").and_then(|v| {
        let list = parse_string_list(Some(v), 200, 260);
        (!list.is_empty()).then(|| list.into_iter().collect())
    });
    let inputs = select_campaign_inputs(&campaign, &inventory, only_keys.as_ref());
    if inputs.is_empty() {
        return v4_bad_request(
            method,
            "No papers matched this campaign to collect",
            path,
            request_id,
        );
    }
    let bundle_name = opt_trimmed_string(data.get("bundle_name"), 128)
        .unwrap_or_else(|| format!("{}-submission-bundle", slugify_id(&campaign.venue)));
    let opts = BundleOptions {
        bundle_name,
        campaign_id: Some(campaign.id.clone()),
        campaign_title: Some(campaign.title.clone()),
        venue: Some(campaign.venue.clone()),
        cycle: campaign.cycle.clone(),
        generated_at_ms: now_millis(),
    };
    let mark_packaged = data
        .get("mark_packaged")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let packaged_keys: Vec<String> = inputs
        .iter()
        .map(|i| manuscript_composite_key(&i.project_id, &i.manuscript.id))
        .collect();
    let exported = crate::spawn_blocking(move || {
        export_submission_bundle_to_dir(&inputs, &opts, &export_root)
    })
    .await;
    match exported {
        Ok(Ok(receipt)) => {
            // Remember the last used export_dir (and optionally mark items packaged).
            let mut dirty = false;
            if campaign.export_dir.as_deref() != Some(raw_export_dir.as_str()) {
                campaign.export_dir = Some(raw_export_dir);
                dirty = true;
            }
            if mark_packaged {
                let ts = now_millis();
                for k in packaged_keys {
                    let already_submitted = campaign
                        .manuscript_statuses
                        .get(&k)
                        .is_some_and(|s| s.status == "submitted");
                    if !already_submitted {
                        campaign.manuscript_statuses.insert(
                            k,
                            CampaignManuscriptStatus {
                                status: "packaged".to_owned(),
                                submission_id: None,
                                note: None,
                                updated_at_ms: ts,
                            },
                        );
                        dirty = true;
                    }
                }
            }
            if dirty {
                campaign.updated_at_ms = now_millis();
                let _ = save_campaign_record(routes, owner_id, &campaign, version).await;
            }
            v4_json_response(
                method,
                StatusCode::OK,
                &json!({ "receipt": receipt }),
                request_id,
            )
        }
        Ok(Err(detail)) => v4_bad_request(method, &detail, path, request_id),
        Err(_) => v4_internal_error(
            method,
            "Failed to export submission bundle",
            path,
            request_id,
        ),
    }
}

/// `POST /api/v4/paper/submissions/bundle.zip`
pub(super) async fn handle_paper_submissions_bundle_zip(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !paper_document_tenant_matches(routes, principal) {
        return v4_not_found(method, "Not found", path, request_id);
    }
    let tenant_id = tenant_id_str(principal);
    let data = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&[
            "venue_key",
            "venue",
            "manuscript_keys",
            "manuscripts",
            "bundle_name",
        ]),
    ) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let venue_key = opt_trimmed_string(data.get("venue_key"), 128);
    let venue_label = opt_trimmed_string(data.get("venue"), 128).or_else(|| venue_key.clone());
    let keys = parse_string_list(data.get("manuscript_keys"), 200, 260);
    let refs = parse_manuscript_refs(data.get("manuscripts"));
    let (inventory, _) = scan_owned_paper_inventory(routes, owner_id, &tenant_id).await;
    let inputs = select_adhoc_inputs(&inventory, venue_key.as_deref(), &keys, &refs);
    if inputs.is_empty() {
        return v4_bad_request(
            method,
            "No matching owned manuscripts found for collection",
            path,
            request_id,
        );
    }
    let default_name = if inputs.len() == 1 {
        format!("{}-submission", slugify_id(&inputs[0].manuscript.title))
    } else if let Some(ref v) = venue_label {
        format!("{}-submission-bundle", slugify_id(v))
    } else {
        "paper-submission-bundle".to_owned()
    };
    let bundle_name = opt_trimmed_string(data.get("bundle_name"), 128).unwrap_or(default_name);
    let opts = BundleOptions {
        bundle_name,
        campaign_id: None,
        campaign_title: venue_label.clone(),
        venue: venue_label,
        cycle: None,
        generated_at_ms: now_millis(),
    };
    let built = crate::spawn_blocking(move || build_submission_bundle_zip(&inputs, &opts)).await;
    match built {
        Ok(Ok((zip_bytes, receipt))) => zip_attachment_response(
            &receipt.bundle_name,
            zip_bytes,
            receipt.paper_count,
            request_id,
        ),
        Ok(Err(detail)) => v4_bad_request(method, &detail, path, request_id),
        Err(_) => v4_internal_error(
            method,
            "Failed to build submission bundle",
            path,
            request_id,
        ),
    }
}

/// `POST /api/v4/paper/submissions/export`
pub(super) async fn handle_paper_submissions_export(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !paper_document_tenant_matches(routes, principal) {
        return v4_not_found(method, "Not found", path, request_id);
    }
    // TODO(enterprise): replace host directory export with object-storage upload in multi-user mode.
    if !is_personal_deployment() {
        return v4_forbidden(
            method,
            "Local directory export is only available in personal local deployments; download the ZIP archive instead",
            path,
            request_id,
        );
    }
    let tenant_id = tenant_id_str(principal);
    let data = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&[
            "export_dir",
            "venue_key",
            "venue",
            "manuscript_keys",
            "manuscripts",
            "bundle_name",
        ]),
    ) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let raw_export_dir = opt_trimmed_string(data.get("export_dir"), 2048).unwrap_or_default();
    let export_root = match expand_user_export_dir(&raw_export_dir) {
        Ok(p) => p,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let venue_key = opt_trimmed_string(data.get("venue_key"), 128);
    let venue_label = opt_trimmed_string(data.get("venue"), 128).or_else(|| venue_key.clone());
    let keys = parse_string_list(data.get("manuscript_keys"), 200, 260);
    let refs = parse_manuscript_refs(data.get("manuscripts"));
    let (inventory, _) = scan_owned_paper_inventory(routes, owner_id, &tenant_id).await;
    let inputs = select_adhoc_inputs(&inventory, venue_key.as_deref(), &keys, &refs);
    if inputs.is_empty() {
        return v4_bad_request(
            method,
            "No matching owned manuscripts found for collection",
            path,
            request_id,
        );
    }
    let default_name = if inputs.len() == 1 {
        format!("{}-submission", slugify_id(&inputs[0].manuscript.title))
    } else if let Some(ref v) = venue_label {
        format!("{}-submission-bundle", slugify_id(v))
    } else {
        "paper-submission-bundle".to_owned()
    };
    let bundle_name = opt_trimmed_string(data.get("bundle_name"), 128).unwrap_or(default_name);
    let opts = BundleOptions {
        bundle_name,
        campaign_id: None,
        campaign_title: venue_label.clone(),
        venue: venue_label,
        cycle: None,
        generated_at_ms: now_millis(),
    };
    let exported = crate::spawn_blocking(move || {
        export_submission_bundle_to_dir(&inputs, &opts, &export_root)
    })
    .await;
    match exported {
        Ok(Ok(receipt)) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({ "receipt": receipt }),
            request_id,
        ),
        Ok(Err(detail)) => v4_bad_request(method, &detail, path, request_id),
        Err(_) => v4_internal_error(
            method,
            "Failed to export submission bundle",
            path,
            request_id,
        ),
    }
}
