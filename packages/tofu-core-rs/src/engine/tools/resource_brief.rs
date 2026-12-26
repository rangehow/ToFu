//! Unified read-only `resource_brief` tool and shared owner-scoped Resource
//! Charter / Supply Health storage helpers.
//!
//! Single engine authority so Global Router (L0), Project Coordinators (L1),
//! Attended Coordinators, Delegated Workers (L2), and ordinary chats can all
//! inspect live intelligence supply (free quotas, OpenCode free models,
//! expiring subscriptions, companion API credits, local GPU LLMs, BYO APIs,
//! active circuit-breaker cooldowns), compute/GPU, cloud storage, network exits,
//! controllable computers/browsers, and charter grants — with zero secrets.

use super::storage_tools::StorageToolContext;
use super::tool_role_policy::SessionRole;
use crate::engine::types::ToolRun;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use tofu_model_routing::subscriptions::{
    classify_provider, known_plan_subscription_ids, ProviderRole,
};
use tofu_resource_fabric::colab::{
    Authorization as ColabAuth, AUTHORIZATION_NAMESPACE as COLAB_NS,
};
use tofu_resource_fabric::gdrive::{
    Authorization as GdriveAuth, AUTHORIZATION_NAMESPACE as GDRIVE_NS,
};
use tofu_resource_fabric::hub::{CustomResourceRecord, HUB_ITEMS_NAMESPACE};
use tofu_resource_fabric::supply::{
    build_waterfall_with_credentials, plan_supply_with_credentials,
    project_routing_provider_supply, ResourceCharter, ResourceOpportunity, RoutingProviderKind,
    SupplyFailureClass, SupplyHealthLedger, SupplyTier, SupplyUnit, WorkClass, CHARTER_NAMESPACE,
    FREE_TIER_PROVIDER_IDS, SUPPLY_HEALTH_NAMESPACE,
};
use tofu_storage_client::StorageV2Client;

pub const NAME: &str = "resource_brief";

pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn specification() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": NAME,
            "description": "Inspect live owner resources across intelligence supply (free models, subscriptions, credits, local GPU, cooldowns), compute/Colab, storage, network exits, desktops/browsers, and charter grants.",
            "parameters": {
                "type": "object",
                "properties": {
                    "domain": {
                        "type": "string",
                        "enum": ["all", "supply", "compute", "storage", "network", "interaction", "opportunities"]
                    },
                    "work_class": {
                        "type": "string",
                        "enum": ["bulk_free", "standard_coding", "deep_reasoning", "independent_review", "local_private"]
                    }
                },
                "additionalProperties": false
            }
        }
    })
}

fn record_get_with_version(
    client: &StorageV2Client,
    owner_user_id: u64,
    namespace: &str,
    key: &str,
) -> Option<(Option<Value>, u64)> {
    let req = json!({
        "namespace": namespace,
        "key": key,
        "user_id": owner_user_id,
    });
    match client.query("record.get", req.as_object(), None, None) {
        Ok(Value::Null) => Some((None, 0)),
        Ok(row) => {
            let version = row.get("version").and_then(Value::as_u64).unwrap_or(0);
            Some((Some(row["value"].clone()), version))
        }
        Err(_) => None,
    }
}

fn record_get(
    client: &StorageV2Client,
    owner_user_id: u64,
    namespace: &str,
    key: &str,
) -> Option<Value> {
    record_get_with_version(client, owner_user_id, namespace, key).and_then(|(val, _)| val)
}

fn list_records(
    client: &StorageV2Client,
    namespace: &str,
    prefix: &str,
    limit: usize,
) -> Vec<Value> {
    let req = json!({
        "namespace": namespace,
        "prefix": prefix,
        "after_key": "",
        "limit": limit,
    });
    match client.query("record.list", req.as_object(), None, None) {
        Ok(Value::Array(rows)) => rows,
        _ => Vec::new(),
    }
}

fn supply_health_command_id(
    op_tag: &str,
    owner_user_id: u64,
    supply_id: &str,
    now_ms: i64,
    expected_version: u64,
    payload: &Value,
) -> String {
    let payload_bytes = serde_json::to_vec(payload).unwrap_or_default();
    let digest = Sha256::digest(&payload_bytes);
    let digest_prefix = hex::encode(&digest[..6]);
    let nonce = crate::round::random_hex(6);
    format!(
        "supply-health-{op_tag}:{owner_user_id}:{supply_id}:{now_ms}:v{expected_version}:{digest_prefix}:{nonce}"
    )
}

fn update_supply_health_cas(
    client: &StorageV2Client,
    owner_user_id: u64,
    op_tag: &str,
    supply_id: &str,
    now_ms: i64,
    mut mutate: impl FnMut(&mut SupplyHealthLedger) -> bool,
) {
    let key = SupplyHealthLedger::storage_key(owner_user_id);
    for _ in 0..4u32 {
        let Some((existing_value, expected_version)) =
            record_get_with_version(client, owner_user_id, SUPPLY_HEALTH_NAMESPACE, &key)
        else {
            return;
        };
        let mut ledger = existing_value
            .and_then(|val| serde_json::from_value::<SupplyHealthLedger>(val).ok())
            .unwrap_or_default();
        if !mutate(&mut ledger) {
            return;
        }
        let Ok(val) = serde_json::to_value(&ledger) else {
            return;
        };
        let cmd = supply_health_command_id(
            op_tag,
            owner_user_id,
            supply_id,
            now_ms,
            expected_version,
            &val,
        );
        let req = json!({
            "namespace": SUPPLY_HEALTH_NAMESPACE,
            "key": key,
            "value": val,
            "user_id": owner_user_id,
            "expected_version": expected_version,
        });
        match client.command("record.put", req.as_object(), Some(&cmd), None) {
            Ok(_) => return,
            Err(err) if err.code == "database_conflict" => continue,
            Err(_) => return,
        }
    }
}

/// Build the ordered `record.get` queries (`project` override first if present,
/// then `global`) for [`load_effective_charter`] so callers can pipeline them
/// inside a single `query_many` batch.
pub(crate) fn effective_charter_record_queries(
    owner_user_id: u64,
    project_path: Option<&str>,
) -> Vec<(String, Option<serde_json::Map<String, Value>>)> {
    let mut reqs = Vec::with_capacity(2);
    if let Some(raw_path) = project_path.map(str::trim).filter(|p| !p.is_empty()) {
        let canonical = Path::new(raw_path)
            .canonicalize()
            .ok()
            .and_then(|p| p.to_str().map(str::to_owned))
            .unwrap_or_else(|| raw_path.to_owned());
        let pkey = ResourceCharter::project_storage_key(owner_user_id, &canonical);
        reqs.push((
            "record.get".to_owned(),
            json!({
                "namespace": CHARTER_NAMESPACE,
                "key": pkey,
                "user_id": owner_user_id,
            })
            .as_object()
            .cloned(),
        ));
    }
    let gkey = ResourceCharter::global_storage_key(owner_user_id);
    reqs.push((
        "record.get".to_owned(),
        json!({
            "namespace": CHARTER_NAMESPACE,
            "key": gkey,
            "user_id": owner_user_id,
        })
        .as_object()
        .cloned(),
    ));
    reqs
}

/// Resolve the ordered `record.get` row responses produced by
/// [`effective_charter_record_queries`] into the effective [`ResourceCharter`].
pub(crate) fn resolve_effective_charter_rows(
    rows: &[Option<Value>],
    now_ms: i64,
) -> ResourceCharter {
    for row in rows {
        if let Some(val) = row.as_ref().and_then(|r| r.get("value")) {
            if let Ok(charter) = serde_json::from_value::<ResourceCharter>(val.clone()) {
                return charter;
            }
        }
    }
    ResourceCharter::global_default(now_ms)
}

/// Build the `record.get` query for [`load_supply_health`] so callers can
/// pipeline it inside a single `query_many` batch.
pub(crate) fn supply_health_record_query(
    owner_user_id: u64,
) -> (String, Option<serde_json::Map<String, Value>>) {
    let key = SupplyHealthLedger::storage_key(owner_user_id);
    (
        "record.get".to_owned(),
        json!({
            "namespace": SUPPLY_HEALTH_NAMESPACE,
            "key": key,
            "user_id": owner_user_id,
        })
        .as_object()
        .cloned(),
    )
}

/// Decode the `record.get` row response from [`supply_health_record_query`].
pub(crate) fn parse_supply_health_record_row(row: Option<Value>) -> SupplyHealthLedger {
    row.and_then(|r| r.get("value").cloned())
        .and_then(|val| serde_json::from_value::<SupplyHealthLedger>(val).ok())
        .unwrap_or_default()
}

/// Resolve the effective Resource Charter for `(owner, project_path)`.
/// Project-scoped charter overrides global charter when present; absent records
/// default to `ResourceCharter::global_default` (`free_first`, automatic failover on).
pub fn load_effective_charter(
    client: &StorageV2Client,
    owner_user_id: u64,
    project_path: Option<&str>,
    now_ms: i64,
) -> ResourceCharter {
    let reqs = effective_charter_record_queries(owner_user_id, project_path);
    let rows: Vec<Option<Value>> = client
        .query_many(&reqs, None)
        .into_iter()
        .map(|res| res.ok().filter(|v| !v.is_null()))
        .collect();
    resolve_effective_charter_rows(&rows, now_ms)
}

pub fn load_supply_health(client: &StorageV2Client, owner_user_id: u64) -> SupplyHealthLedger {
    let key = SupplyHealthLedger::storage_key(owner_user_id);
    record_get(client, owner_user_id, SUPPLY_HEALTH_NAMESPACE, &key)
        .and_then(|val| serde_json::from_value::<SupplyHealthLedger>(val).ok())
        .unwrap_or_default()
}

pub fn record_supply_failure(
    client: &StorageV2Client,
    owner_user_id: u64,
    supply_id: &str,
    class: SupplyFailureClass,
    detail: &str,
    retry_after_ms: Option<i64>,
    now_ms: i64,
) {
    update_supply_health_cas(client, owner_user_id, "fail", supply_id, now_ms, |ledger| {
        ledger.record_failure(supply_id, class, detail, retry_after_ms, now_ms);
        true
    });
}

/// Persist an upstream-declared quota exhaustion with its exact reset timestamp
/// (`exact_reset_at_ms`) into the owner's durable `SupplyHealthLedger`.
pub fn record_supply_quota_exhausted(
    client: &StorageV2Client,
    owner_user_id: u64,
    supply_id: &str,
    detail: &str,
    exact_reset_at_ms: Option<i64>,
    now_ms: i64,
) {
    if owner_user_id == 0 || supply_id.is_empty() {
        return;
    }
    update_supply_health_cas(
        client,
        owner_user_id,
        "quota",
        supply_id,
        now_ms,
        |ledger| {
            ledger.record_quota_exhausted_until(supply_id, detail, exact_reset_at_ms, now_ms);
            true
        },
    );
}

pub fn record_supply_success(
    client: &StorageV2Client,
    owner_user_id: u64,
    supply_id: &str,
    now_ms: i64,
) {
    update_supply_health_cas(client, owner_user_id, "ok", supply_id, now_ms, |ledger| {
        let was_unhealthy = !ledger.is_admissible(supply_id, now_ms)
            || ledger
                .entries
                .get(supply_id)
                .is_some_and(|e| e.consecutive_failures > 0);
        if !was_unhealthy {
            return false;
        }
        ledger.record_success(supply_id, now_ms);
        true
    });
}

/// Read all cached OpenCode free model IDs (`free == true`) for `owner_user_id`.
pub fn read_opencode_free_models(data_root: &Path, owner_user_id: u64) -> Vec<String> {
    let path = data_root
        .join("runtime-catalog-cache")
        .join(format!("opencode_u{owner_user_id}.json"));
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    let Ok(doc) = serde_json::from_slice::<Value>(&bytes) else {
        return Vec::new();
    };
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    if let Some(models) = doc.get("models").and_then(Value::as_array) {
        for row in models {
            if row["free"].as_bool() != Some(true) {
                continue;
            }
            if let Some(id) = row["id"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                if seen.insert(id.to_owned()) {
                    out.push(id.to_owned());
                }
            }
        }
    }
    out
}

/// Read all cached Antigravity CLI model IDs for `owner_user_id`.
///
/// These models belong to an independently authorized non-free CLI path; they
/// are never classified as free supply even when the CLI is installed, healthy,
/// or has an existing vendor quota.
pub fn read_antigravity_models(data_root: &Path, owner_user_id: u64) -> Vec<String> {
    let path = data_root
        .join("runtime-catalog-cache")
        .join(format!("antigravity_u{owner_user_id}.json"));
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    let Ok(doc) = serde_json::from_slice::<Value>(&bytes) else {
        return Vec::new();
    };
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    if let Some(models) = doc.get("models").and_then(Value::as_array) {
        for row in models {
            if let Some(id) = row["id"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                if seen.insert(id.to_owned()) {
                    out.push(id.to_owned());
                }
            }
        }
    }
    out
}

fn rank_cli_models_by_capability(
    models: Vec<String>,
    aa: Option<&tofu_model_routing::capability_rank::AaCapabilitySnapshot>,
    now_secs: f64,
) -> Vec<String> {
    if models.len() <= 1 {
        return models;
    }
    let mut entries: Vec<tofu_model_routing::capability_rank::CapabilityEntry> = models
        .iter()
        .map(|id| {
            let is_speed = tofu_model_routing::creator_identity::is_speed_premium_model_id(id);
            tofu_model_routing::capability_rank::build_capability_entry(
                "",
                id,
                None,
                None,
                None,
                false,
                false,
                is_speed,
                false,
                0,
                0,
                Some(0.0),
                aa,
                now_secs,
            )
        })
        .collect();
    tofu_model_routing::capability_rank::annotate_pool_dominance(
        &mut entries,
        tofu_model_routing::capability_rank::CapabilityGoal::QualityFirst,
    );
    let any_aa = entries.iter().any(|e| e.aa_intelligence.is_some());
    let mut paired: Vec<(
        usize,
        String,
        tofu_model_routing::capability_rank::CapabilityEntry,
    )> = models
        .into_iter()
        .zip(entries)
        .enumerate()
        .map(|(idx, (id, entry))| (idx, id, entry))
        .collect();
    paired.sort_by(|(idx_a, _, a), (idx_b, _, b)| {
        tofu_model_routing::capability_rank::compare_capability(
            a,
            b,
            tofu_model_routing::capability_rank::CapabilityGoal::QualityFirst,
            any_aa,
        )
        .then_with(|| idx_a.cmp(idx_b))
    });
    paired.into_iter().map(|(_, id, _)| id).collect()
}

pub(crate) fn filter_healthy_cli_candidates_with_intelligence(
    subscription: &str,
    cached_models: Vec<String>,
    ledger: &SupplyHealthLedger,
    explicit_model: Option<&str>,
    now_ms: i64,
    aa: Option<&tofu_model_routing::capability_rank::AaCapabilitySnapshot>,
) -> (Vec<String>, Vec<String>) {
    let explicit_trimmed = explicit_model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut seen = BTreeSet::new();
    let mut tail_candidates = Vec::new();
    if let Some(ref exp) = explicit_trimmed {
        seen.insert(exp.clone());
    }
    for id in cached_models {
        if seen.insert(id.clone()) {
            tail_candidates.push(id);
        }
    }
    let ranked_tail = rank_cli_models_by_capability(tail_candidates, aa, now_ms as f64 / 1000.0);
    let mut ordered_candidates = Vec::with_capacity(ranked_tail.len() + 1);
    if let Some(exp) = explicit_trimmed {
        ordered_candidates.push(exp);
    }
    ordered_candidates.extend(ranked_tail);

    let mut healthy = Vec::new();
    let mut skipped = Vec::new();
    for id in ordered_candidates {
        let supply_id = format!("{subscription}:{id}");
        if ledger.is_admissible(&supply_id, now_ms) {
            healthy.push(id);
        } else {
            skipped.push(id);
        }
    }
    (healthy, skipped)
}

#[cfg(test)]
pub(crate) fn filter_healthy_cli_candidates(
    subscription: &str,
    cached_models: Vec<String>,
    ledger: &SupplyHealthLedger,
    explicit_model: Option<&str>,
    now_ms: i64,
) -> (Vec<String>, Vec<String>) {
    filter_healthy_cli_candidates_with_intelligence(
        subscription,
        cached_models,
        ledger,
        explicit_model,
        now_ms,
        None,
    )
}

#[cfg(test)]
pub(crate) fn filter_healthy_opencode_candidates(
    cached_free: Vec<String>,
    ledger: &SupplyHealthLedger,
    explicit_model: Option<&str>,
    now_ms: i64,
) -> (Vec<String>, Vec<String>) {
    filter_healthy_cli_candidates("opencode", cached_free, ledger, explicit_model, now_ms)
}

/// Return `(healthy_ordered_models, skipped_cooled_models)` for OpenCode free workers.
/// If `explicit_model` is provided and admissible, it is placed first while keeping
/// remaining healthy free models ranked by capability in the rotation tail.
pub fn select_healthy_opencode_models(
    data_root: &Path,
    client: &StorageV2Client,
    owner_user_id: u64,
    explicit_model: Option<&str>,
    now_ms: i64,
) -> (Vec<String>, Vec<String>) {
    let ledger = load_supply_health(client, owner_user_id);
    let cached_free = read_opencode_free_models(data_root, owner_user_id);
    let aa = tofu_model_routing::capability_rank::load_cached_aa_snapshot(
        data_root,
        now_ms as f64 / 1000.0,
    );
    filter_healthy_cli_candidates_with_intelligence(
        "opencode",
        cached_free,
        &ledger,
        explicit_model,
        now_ms,
        aa.as_deref(),
    )
}

/// Return `(healthy_ordered_models, skipped_cooled_models)` for Antigravity CLI
/// workers/swarms from `runtime-catalog-cache/antigravity_u{owner}.json`, ranked
/// by the unified capability authority (with `explicit_model` pinned first when set).
pub fn select_healthy_antigravity_models(
    data_root: &Path,
    client: &StorageV2Client,
    owner_user_id: u64,
    explicit_model: Option<&str>,
    now_ms: i64,
) -> (Vec<String>, Vec<String>) {
    let ledger = load_supply_health(client, owner_user_id);
    let cached = read_antigravity_models(data_root, owner_user_id);
    let aa = tofu_model_routing::capability_rank::load_cached_aa_snapshot(
        data_root,
        now_ms as f64 / 1000.0,
    );
    filter_healthy_cli_candidates_with_intelligence(
        "antigravity",
        cached,
        &ledger,
        explicit_model,
        now_ms,
        aa.as_deref(),
    )
}

/// Select the ordered candidate models for an explicit external CLI runtime.
/// OpenCode rotates only through models carrying its authoritative `free: true`
/// marker; Antigravity remains available only as an explicit authorized
/// non-free CLI path; other CLIs defer to their registry default model.
pub fn select_external_runtime_default_models(
    data_root: Option<&Path>,
    client: &StorageV2Client,
    owner_user_id: u64,
    runtime: &str,
    now_ms: i64,
) -> Vec<String> {
    match runtime {
        "opencode_acp" => {
            data_root
                .map(|root| {
                    select_healthy_opencode_models(root, client, owner_user_id, None, now_ms)
                })
                .unwrap_or_default()
                .0
        }
        "acp" => {
            data_root
                .map(|root| {
                    select_healthy_antigravity_models(root, client, owner_user_id, None, now_ms)
                })
                .unwrap_or_default()
                .0
        }
        other => tofu_agent_runtime::registry::find_spec_by_driver(other)
            .map(|spec| spec.default_worker_model.to_owned())
            .filter(|model| !model.trim().is_empty())
            .into_iter()
            .collect(),
    }
}

fn extend_antigravity_supply_units(
    units: &mut Vec<SupplyUnit>,
    seen_ids: &mut BTreeSet<String>,
    data_root: &Path,
    owner_user_id: u64,
    ag_cli_present: bool,
    ag_verified: bool,
) {
    if !ag_cli_present || !ag_verified {
        return;
    }
    for model_id in read_antigravity_models(data_root, owner_user_id) {
        let sid = format!("antigravity:{model_id}");
        if seen_ids.insert(sid.clone()) {
            units.push(SupplyUnit {
                id: sid,
                label: format!("Antigravity CLI · {model_id}"),
                provider: "Antigravity (CLI)".into(),
                // Antigravity is an independently authorized non-free CLI
                // path. Only OpenCode's authoritative per-model `free` marker
                // may create free CLI supply units.
                tier: SupplyTier::Subscription,
                runtime: Some("acp".into()),
                model_id: Some(model_id),
                family: Some("google".into()),
                local_only: false,
                enabled: true,
                resets_at_ms: None,
                expires_at_ms: None,
                used_percent: None,
                unit_cost_usd_per_mtok: None,
            });
        }
    }
}

/// Collect normalized intelligence supply units across OpenCode free CLI,
/// Antigravity CLI, OAuth subscriptions, companion API credits, zero-cost API
/// offerings, local-hosted models, and paid BYO providers, reusing a Turn's
/// preloaded `model_routing.get` authority snapshot when available to avoid a
/// duplicate storage roundtrip.
pub fn collect_owner_supply_units_with_authority(
    client: &StorageV2Client,
    data_root: Option<&Path>,
    owner_user_id: u64,
    preloaded_authority: Option<&Value>,
) -> Vec<SupplyUnit> {
    collect_owner_supply_and_credentials_with_authority(
        client,
        data_root,
        owner_user_id,
        preloaded_authority,
    )
    .0
}

pub(super) fn collect_owner_supply_and_credentials_with_authority(
    client: &StorageV2Client,
    data_root: Option<&Path>,
    owner_user_id: u64,
    preloaded_authority: Option<&Value>,
) -> (Vec<SupplyUnit>, BTreeMap<String, Vec<String>>) {
    let mut units = Vec::new();
    let mut seen_ids = BTreeSet::new();

    // 1. OpenCode free CLI pool & Antigravity CLI pool & installed external CLIs
    //    Only probe host $PATH CLIs when external runtimes are admitted for this owner/host.
    let installed_clis = if super::coordination_runtime::delegate_external_runtime_admitted(
        data_root,
        owner_user_id,
    ) {
        tofu_agent_runtime::registry::discover_installed_clis()
    } else {
        Vec::new()
    };
    if let Some(root) = data_root {
        let cli_present = tofu_oauth::opencode::find_cli().is_some();
        for model_id in read_opencode_free_models(root, owner_user_id) {
            let sid = format!("opencode:{model_id}");
            if seen_ids.insert(sid.clone()) {
                units.push(SupplyUnit {
                    id: sid,
                    label: format!("OpenCode Free · {model_id}"),
                    provider: "OpenCode CLI".into(),
                    tier: SupplyTier::Free,
                    runtime: Some("opencode_acp".into()),
                    model_id: Some(model_id),
                    family: Some("opencode".into()),
                    local_only: false,
                    enabled: cli_present,
                    resets_at_ms: None,
                    expires_at_ms: None,
                    used_percent: None,
                    unit_cost_usd_per_mtok: Some(0.0),
                });
            }
        }
    }

    // 2. Owner's model-routing v2 authority (subscriptions, companion credits,
    //    local-hosted GPU models, :free API models, paid BYO).
    let fetched_authority;
    let authority_opt: Option<&Value> = match preloaded_authority {
        Some(existing) if !existing.is_null() => Some(existing),
        _ => {
            let routing_req = json!({
                "owner_user_id": owner_user_id,
                "tenant_id": "",
            });
            fetched_authority = client
                .query("model_routing.get", routing_req.as_object(), None, None)
                .ok();
            fetched_authority.as_ref()
        }
    };
    if let Some(root) = data_root {
        let ag_cli_present = tofu_oauth::antigravity::find_cli().is_some();
        let ag_verified = authority_opt
            .and_then(tofu_oauth::antigravity::verified_account)
            .is_some();
        extend_antigravity_supply_units(
            &mut units,
            &mut seen_ids,
            root,
            owner_user_id,
            ag_cli_present,
            ag_verified,
        );
    }
    for cli in &installed_clis {
        if matches!(cli.driver.as_str(), "opencode_acp" | "acp") {
            continue;
        }
        let sid = format!("cli:{}", cli.driver);
        if seen_ids.insert(sid.clone()) {
            units.push(SupplyUnit {
                id: sid,
                label: cli.display_name.clone(),
                provider: cli.display_name.clone(),
                // Installed/healthy CLIs with an existing vendor allowance are
                // independently authorized non-free routes; no CLI other than
                // OpenCode's explicit `free: true` catalog can be free.
                tier: SupplyTier::Subscription,
                runtime: Some(cli.driver.clone()),
                model_id: None,
                family: Some(cli.subscription.clone()),
                local_only: false,
                enabled: true,
                resets_at_ms: None,
                expires_at_ms: None,
                used_percent: None,
                unit_cost_usd_per_mtok: None,
            });
        }
    }
    let mut known_credentials: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if let Some(authority) = authority_opt {
        let plan_ids = known_plan_subscription_ids();
        let projected = project_routing_provider_supply(authority, |pid_lower| {
            let (role, linked_sub) = classify_provider(pid_lower, &plan_ids);
            let kind = match role {
                ProviderRole::SubscriptionPrimary => RoutingProviderKind::SubscriptionPrimary,
                ProviderRole::SubscriptionApiCredit => RoutingProviderKind::SubscriptionApiCredit,
                ProviderRole::Standalone => RoutingProviderKind::Standalone,
            };
            (kind, linked_sub)
        });
        for provider in projected {
            let pid = provider.provider_id;
            if !provider.credential_health_keys.is_empty() {
                known_credentials.insert(pid.clone(), provider.credential_health_keys);
            }
            let tier = if provider.is_local_hosted {
                SupplyTier::LocalHosted
            } else {
                match provider.kind {
                    RoutingProviderKind::SubscriptionPrimary => SupplyTier::Subscription,
                    RoutingProviderKind::SubscriptionApiCredit => SupplyTier::CompanionCredit,
                    RoutingProviderKind::Standalone => SupplyTier::PaidByo,
                }
            };
            let sid = format!("provider:{pid}");
            // Local-hosted providers (vLLM / Ollama / local_serve) are native
            // `tofu_native` routes; carry their first enabled offering model id
            // so supply planning does not drop the unit as model-less.
            let provider_model_id = if provider.is_local_hosted {
                provider.model_ids.first().cloned()
            } else {
                None
            };
            if seen_ids.insert(sid.clone()) {
                units.push(SupplyUnit {
                    id: sid,
                    label: provider.label.clone(),
                    provider: provider.label.clone(),
                    tier,
                    runtime: Some(provider.runtime.into()),
                    model_id: provider_model_id,
                    family: provider.linked_subscription.or_else(|| Some(pid.clone())),
                    local_only: provider.is_local_hosted,
                    enabled: true,
                    resets_at_ms: None,
                    expires_at_ms: None,
                    used_percent: None,
                    unit_cost_usd_per_mtok: if provider.is_local_hosted {
                        Some(0.0)
                    } else {
                        None
                    },
                });
            }
            for mid in provider.free_models {
                let fsid = format!("free_api:{pid}:{mid}");
                if seen_ids.insert(fsid.clone()) {
                    units.push(SupplyUnit {
                        id: fsid,
                        label: format!("{} (Free) · {mid}", provider.label),
                        provider: provider.label.clone(),
                        tier: SupplyTier::Free,
                        runtime: Some(provider.runtime.into()),
                        model_id: Some(mid),
                        family: Some(pid.clone()),
                        local_only: false,
                        enabled: true,
                        resets_at_ms: None,
                        expires_at_ms: None,
                        used_percent: None,
                        unit_cost_usd_per_mtok: Some(0.0),
                    });
                }
            }
        }
    }

    (units, known_credentials)
}

pub fn execute(
    ctx: &StorageToolContext<'_>,
    data_root: Option<&Path>,
    project_path: Option<&str>,
    role: SessionRole,
    args: &Value,
) -> ToolRun {
    let now_ms = now_unix_ms();
    let domain = args
        .get("domain")
        .and_then(Value::as_str)
        .unwrap_or("all")
        .trim()
        .to_ascii_lowercase();
    let requested_class = args
        .get("work_class")
        .and_then(Value::as_str)
        .and_then(WorkClass::parse);

    let charter = load_effective_charter(ctx.client, ctx.owner_user_id, project_path, now_ms);
    let ledger = load_supply_health(ctx.client, ctx.owner_user_id);
    let (supply_units, known_credentials) = collect_owner_supply_and_credentials_with_authority(
        ctx.client,
        data_root,
        ctx.owner_user_id,
        None,
    );
    let waterfall =
        build_waterfall_with_credentials(&supply_units, &ledger, Some(&known_credentials), now_ms);
    let active_incidents = ledger.active_incidents(now_ms);

    let prefix = format!("{}:", ctx.owner_user_id);
    let custom_items: Vec<CustomResourceRecord> =
        list_records(ctx.client, HUB_ITEMS_NAMESPACE, &prefix, 200)
            .into_iter()
            .filter_map(|row| {
                serde_json::from_value::<CustomResourceRecord>(row["value"].clone()).ok()
            })
            .filter(|item| item.enabled)
            .collect();

    let colab_connected = data_root
        .is_some_and(|r| tofu_resource_fabric::colab::has_client(&r.join("config")))
        && record_get(
            ctx.client,
            ctx.owner_user_id,
            COLAB_NS,
            &ctx.owner_user_id.to_string(),
        )
        .and_then(|v| serde_json::from_value::<ColabAuth>(v).ok())
        .and_then(|a| a.grant)
        .and_then(|grant| grant.resolve_client(&data_root?.join("config")))
        .is_some();

    let gdrive_grant = data_root
        .is_some_and(|r| tofu_resource_fabric::gdrive::has_client(&r.join("config")))
        .then(|| {
            record_get(
                ctx.client,
                ctx.owner_user_id,
                GDRIVE_NS,
                &ctx.owner_user_id.to_string(),
            )
            .and_then(|v| serde_json::from_value::<GdriveAuth>(v).ok())
            .and_then(|a| a.grant)
        })
        .flatten();

    let mut paired_nodes = Vec::new();
    for row in list_records(ctx.client, "desktop.node.v1", &prefix, 64) {
        let node = &row["value"];
        if node["owner"].as_u64() != Some(ctx.owner_user_id) || node["state"] != "active" {
            continue;
        }
        paired_nodes.push(json!({
            "node_id": node["nodeId"],
            "name": node["name"].as_str().or_else(|| node["nodeId"].as_str()).unwrap_or("node"),
            "kind": node["kind"].as_str().unwrap_or("node"),
        }));
    }

    let opencode_cli_installed = tofu_oauth::opencode::find_cli().is_some();
    let (opencode_healthy, opencode_cooled) = match data_root {
        Some(root) => {
            select_healthy_opencode_models(root, ctx.client, ctx.owner_user_id, None, now_ms)
        }
        None => (Vec::new(), Vec::new()),
    };
    let (antigravity_healthy, antigravity_cooled) = match data_root {
        Some(root) => {
            select_healthy_antigravity_models(root, ctx.client, ctx.owner_user_id, None, now_ms)
        }
        None => (Vec::new(), Vec::new()),
    };
    let ag_verified = ctx
        .client
        .query(
            "model_routing.get",
            json!({"owner_user_id": ctx.owner_user_id, "tenant_id": ""}).as_object(),
            None,
            None,
        )
        .ok()
        .and_then(|row| tofu_oauth::antigravity::verified_account(&row).map(str::to_owned))
        .is_some();
    let installed_clis = tofu_agent_runtime::registry::discover_installed_clis();
    let external_cli_rows: Vec<Value> = installed_clis
        .iter()
        .map(|cli| {
            let (healthy_models, cooled_models, ready) = match cli.driver.as_str() {
                "opencode_acp" => (
                    opencode_healthy.clone(),
                    opencode_cooled.clone(),
                    !opencode_healthy.is_empty(),
                ),
                "acp" => (
                    antigravity_healthy.clone(),
                    antigravity_cooled.clone(),
                    ag_verified && !antigravity_healthy.is_empty(),
                ),
                _ => (Vec::new(), Vec::new(), true),
            };
            json!({
                "driver": cli.driver,
                "subscription": cli.subscription,
                "name": cli.display_name,
                "protocol": cli.protocol.as_str(),
                "executable": cli.executable_name,
                "installed": true,
                "ready": ready,
                "has_free_or_cli_quota": cli.has_free_or_cli_quota,
                "authoritative_free_models": tofu_agent_runtime::registry::driver_has_authoritative_free_models(&cli.driver),
                "requires_verified_account": cli.requires_verified_account,
                "healthy_models": healthy_models,
                "cooled_models": cooled_models,
                "usage_hint": format!("Pass runtime=\"{}\" on delegate_project_work or spawn_agents", cli.driver),
            })
        })
        .collect();

    let mut opportunities: Vec<ResourceOpportunity> = Vec::new();
    if !opencode_healthy.is_empty() {
        opportunities.push(ResourceOpportunity {
            id: "free:opencode_ready".into(),
            kind: "free_ready".into(),
            title: format!("{} OpenCode free model(s) ready", opencode_healthy.len()),
            detail: "Pass work_class='bulk_free' or runtime='opencode_acp' on delegate_project_work / spawn_agents to run zero-cost workers with automatic failover.".into(),
            tone: "accent".into(),
            action_kind: None,
            action_target: None,
        });
    } else if !opencode_cli_installed {
        opportunities.push(ResourceOpportunity {
            id: "free:opencode_unconfigured".into(),
            kind: "unconfigured_free".into(),
            title: "OpenCode Free CLI not installed".into(),
            detail: "Owner can install OpenCode in Settings -> Subscription Login -> OpenCode for free coding worker quotas.".into(),
            tone: "info".into(),
            action_kind: Some("open_settings_tab".into()),
            action_target: Some("subscriptions".into()),
        });
    }
    if !active_incidents.is_empty() {
        opportunities.push(ResourceOpportunity {
            id: "resilience:active_failover".into(),
            kind: "failover_active".into(),
            title: format!(
                "{} free/external supply route(s) currently cooling",
                active_incidents.len()
            ),
            detail:
                "Automatic circuit breaker is routing around cooled entries until reset/recovery."
                    .into(),
            tone: "warn".into(),
            action_kind: None,
            action_target: None,
        });
    }
    if !colab_connected {
        opportunities.push(ResourceOpportunity {
            id: "free:colab_unconfigured".into(),
            kind: "unconfigured_free".into(),
            title: "Google Colab free GPU not connected".into(),
            detail: "Connect Google Colab in Resource Hub to give Leads & Workers free T4/L4/A100 GPU execution via resource_execute.".into(),
            tone: "info".into(),
            action_kind: Some("open_colab".into()),
            action_target: None,
        });
    }

    let mut out = serde_json::Map::new();
    out.insert("role".into(), json!(role.as_str()));
    out.insert(
        "charter".into(),
        serde_json::to_value(&charter).unwrap_or(Value::Null),
    );

    let include = |target: &str| domain == "all" || domain == target;
    if include("supply") {
        let mut supply_obj = json!({
            "waterfall": waterfall,
            "external_clis": external_cli_rows,
            "opencode_free": {
                "cli_installed": opencode_cli_installed,
                "healthy_models": opencode_healthy,
                "cooled_models": opencode_cooled,
            },
            "antigravity_cli": {
                "cli_installed": tofu_oauth::antigravity::find_cli().is_some(),
                "account_verified": ag_verified,
                "free": false,
                "healthy_models": antigravity_healthy,
                "cooled_models": antigravity_cooled,
            },
            "known_free_api_providers": FREE_TIER_PROVIDER_IDS,
            "active_cooldowns": active_incidents,
            "auto_failover_policy": "Only OpenCode models explicitly marked free:true by its authoritative vendor catalog enter the free pool and rotate through healthy candidates; other installed CLIs (Antigravity, Command Code, Kiro, Copilot, Gemini, Codex, Claude, Qwen, custom ACP) remain explicit authorized non-free paths and are never auto-selected as free. If OpenCode free candidates fail or cool, delegated workers and Swarm sub-agents automatically fail over to owner subscription -> companion API credit -> BYO native route without dropping worktree state.",
        });
        if let Some(wc) = requested_class {
            let plan = plan_supply_with_credentials(
                &supply_units,
                wc,
                charter.strategy,
                None,
                &ledger,
                Some(&known_credentials),
                now_ms,
            );
            supply_obj["recommended_plan"] = serde_json::to_value(plan).unwrap_or(Value::Null);
        }
        out.insert("intelligence_supply".into(), supply_obj);
    }
    if include("compute") {
        let custom_compute: Vec<Value> = custom_items
            .iter()
            .filter(|i| i.category.as_str() == "compute")
            .map(|i| {
                json!({
                    "id": i.id,
                    "name": i.name,
                    "subtype": i.subtype,
                    "endpoint": i.endpoint,
                    "notes": i.notes,
                })
            })
            .collect();
        out.insert(
            "compute".into(),
            json!({
                "colab_gpu": {
                    "connected": colab_connected,
                    "worker_granted": charter.worker_grants.compute,
                    "tool": "resource_execute",
                },
                "paired_nodes": paired_nodes,
                "custom_compute": custom_compute,
            }),
        );
    }
    if include("storage") {
        let custom_storage: Vec<Value> = custom_items
            .iter()
            .filter(|i| {
                matches!(i.category.as_str(), "storage" | "knowledge") && i.supports_file_browser()
            })
            .map(|i| {
                json!({
                    "id": i.id,
                    "name": i.name,
                    "category": i.category.as_str(),
                    "subtype": i.subtype,
                    "native_driver": i.cloud_driver().map(|d| d.as_str()),
                    "mount_path": i.mount_path,
                    "endpoint": i.endpoint,
                    "access_mode": i.access_mode,
                    "tool": "resource_storage",
                })
            })
            .collect();
        out.insert(
            "storage".into(),
            json!({
                "google_drive": {
                    "connected": gdrive_grant.is_some(),
                    "access": gdrive_grant.as_ref().map(|g| g.access_scope.as_str()),
                    "worker_granted": charter.worker_grants.storage,
                    "tool": "resource_storage (resource_id='google_drive')",
                },
                "mounted_drives": custom_storage,
            }),
        );
    }
    if include("network") {
        let custom_net: Vec<Value> = custom_items
            .iter()
            .filter(|i| i.category.as_str() == "network")
            .map(|i| {
                json!({
                    "id": i.id,
                    "name": i.name,
                    "subtype": i.subtype,
                    "endpoint": i.endpoint,
                })
            })
            .collect();
        out.insert(
            "network".into(),
            json!({
                "worker_egress_granted": charter.worker_grants.network,
                "custom_endpoints": custom_net,
                "usage": "Use web_fetch/download_file or tofu://service/<id> — Resource Fabric automatically handles authorized single-hop paired-node relays on direct DNS/TCP failure.",
            }),
        );
    }
    if include("interaction") {
        out.insert(
            "interaction".into(),
            json!({
                "paired_computers": paired_nodes,
                "granted_desktop_nodes": charter.worker_grants.desktop_nodes,
                "isolated_browser_granted": charter.worker_grants.isolated_browser,
                "personal_browser_domains": charter.worker_grants.personal_browser_domains,
                "policy": "Owner personal logged-in browser is guarded for attended turns unless explicitly domain-leased; Workers needing ungranted GUI/personal browser should report a concrete resource_request to their Coordinator.",
            }),
        );
    }
    if include("opportunities") {
        out.insert(
            "opportunities".into(),
            serde_json::to_value(&opportunities).unwrap_or(Value::Array(Vec::new())),
        );
    }

    ToolRun::Finished {
        output: Value::Object(out).to_string(),
        is_error: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_opencode_free_models_filters_only_free_and_dedups() {
        let dir = std::env::temp_dir().join(format!(
            "tofu_resource_brief_test_{}_{}",
            std::process::id(),
            now_unix_ms()
        ));
        let cache_dir = dir.join("runtime-catalog-cache");
        std::fs::create_dir_all(&cache_dir).expect("mkdir");
        std::fs::write(
            cache_dir.join("opencode_u1.json"),
            serde_json::to_vec(&json!({
                "models": [
                    {"id": "opencode/minimax-m2.5-free", "free": true},
                    {"id": "opencode/paid-pro", "free": false},
                    {"id": "opencode/unmarked-free-name", "name": "Unmarked"},
                    {"id": "opencode/unknown-flag", "free": "true"},
                    {"id": "opencode/null-flag", "free": null},
                    {"id": "opencode/minimax-m2.5-free", "free": true},
                    {"id": "opencode/nemotron-3-super-free", "free": true},
                    {"id": "  ", "free": true}
                ]
            }))
            .unwrap(),
        )
        .expect("write");

        let models = read_opencode_free_models(&dir, 1);
        assert_eq!(
            models,
            vec![
                "opencode/minimax-m2.5-free".to_owned(),
                "opencode/nemotron-3-super-free".to_owned(),
            ]
        );
        assert!(read_opencode_free_models(&dir, 99).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn filter_healthy_opencode_candidates_skips_cooled_and_self_heals_on_expiry() {
        let now = 1_700_000_000_000i64;
        let mut ledger = SupplyHealthLedger::default();
        ledger.record_failure(
            "opencode:opencode/minimax-m2.5-free",
            SupplyFailureClass::RateLimited,
            "HTTP 429",
            Some(30_000),
            now,
        );
        let cached = vec![
            "opencode/minimax-m2.5-free".to_owned(),
            "opencode/nemotron-3-super-free".to_owned(),
            "opencode/gpt-5-nano".to_owned(),
        ];

        // While minimax is cooled, nemotron promotes to head while minimax is skipped.
        let (healthy, skipped) = filter_healthy_opencode_candidates(
            cached.clone(),
            &ledger,
            Some("opencode/minimax-m2.5-free"),
            now + 10_000,
        );
        assert_eq!(
            healthy,
            vec![
                "opencode/nemotron-3-super-free".to_owned(),
                "opencode/gpt-5-nano".to_owned(),
            ]
        );
        assert_eq!(skipped, vec!["opencode/minimax-m2.5-free".to_owned()]);

        // Once cooldown elapses, minimax self-heals back to the head of the pool.
        let (healed, skipped_after) = filter_healthy_opencode_candidates(
            cached,
            &ledger,
            Some("opencode/minimax-m2.5-free"),
            now + 31_000,
        );
        assert_eq!(healed[0], "opencode/minimax-m2.5-free");
        assert!(skipped_after.is_empty());
    }

    #[test]
    fn read_antigravity_models_and_filter_healthy_rotates_cooled_tiers() {
        let dir = std::env::temp_dir().join(format!(
            "tofu_ag_brief_test_{}_{}",
            std::process::id(),
            now_unix_ms()
        ));
        let cache_dir = dir.join("runtime-catalog-cache");
        std::fs::create_dir_all(&cache_dir).expect("mkdir");
        std::fs::write(
            cache_dir.join("antigravity_u1.json"),
            serde_json::to_vec(&json!({
                "runtime": "acp",
                "subscription": "antigravity",
                "models": [
                    {"id": "gemini-4-neon-high", "name": "Neon High"},
                    {"id": "gemini-4-carbon-high", "name": "Carbon High"},
                    {"id": "gemini-4-neon-high", "name": "Neon High Duplicate"}
                ]
            }))
            .unwrap(),
        )
        .expect("write");

        let models = read_antigravity_models(&dir, 1);
        assert_eq!(
            models,
            vec![
                "gemini-4-neon-high".to_owned(),
                "gemini-4-carbon-high".to_owned(),
            ]
        );

        let now = 1_750_000_000_000i64;
        let mut ledger = SupplyHealthLedger::default();
        ledger.record_failure(
            "antigravity:gemini-4-neon-high",
            SupplyFailureClass::RateLimited,
            "429",
            Some(60_000),
            now,
        );
        let (healthy, skipped) = filter_healthy_cli_candidates(
            "antigravity",
            models,
            &ledger,
            Some("gemini-4-neon-high"),
            now + 10_000,
        );
        assert_eq!(healthy, vec!["gemini-4-carbon-high".to_owned()]);
        assert_eq!(skipped, vec!["gemini-4-neon-high".to_owned()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cached_antigravity_models_are_subscription_supply_never_free() {
        let dir = std::env::temp_dir().join(format!(
            "tofu_ag_tier_test_{}_{}",
            std::process::id(),
            now_unix_ms()
        ));
        let cache_dir = dir.join("runtime-catalog-cache");
        std::fs::create_dir_all(&cache_dir).expect("mkdir");
        std::fs::write(
            cache_dir.join("antigravity_u1.json"),
            serde_json::to_vec(&json!({
                "runtime": "acp",
                "subscription": "antigravity",
                "models": [
                    {"id": "gemini-4-neon-high", "name": "Neon High"},
                    {"id": "gemini-4-carbon-high", "name": "Carbon High"}
                ]
            }))
            .unwrap(),
        )
        .expect("write");

        let mut units = Vec::new();
        let mut seen = BTreeSet::new();
        extend_antigravity_supply_units(&mut units, &mut seen, &dir, 1, true, true);
        assert_eq!(units.len(), 2, "cached Antigravity models stay visible");
        assert!(
            units
                .iter()
                .all(|unit| unit.tier == SupplyTier::Subscription
                    && unit.unit_cost_usd_per_mtok.is_none()),
            "Antigravity models are authorized non-free supply: {units:?}"
        );
        let waterfall =
            build_waterfall_with_credentials(&units, &SupplyHealthLedger::default(), None, 1_000);
        let free = waterfall
            .iter()
            .find(|tier| tier.tier == SupplyTier::Free)
            .unwrap();
        assert_eq!(free.total, 0, "no Antigravity model may enter Free tier");
        let subscription = waterfall
            .iter()
            .find(|tier| tier.tier == SupplyTier::Subscription)
            .unwrap();
        assert_eq!(subscription.total, 2);
        assert_eq!(subscription.sources, vec!["Antigravity (CLI)".to_owned()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn authoritative_free_model_marker_is_opencode_only() {
        let free = vec!["opencode/minimax-free".to_owned()];
        assert!(
            tofu_resource_fabric::supply::is_authoritative_free_cli_model(
                "opencode_acp",
                "opencode/minimax-free",
                &free
            )
        );
        assert!(
            !tofu_resource_fabric::supply::is_authoritative_free_cli_model(
                "opencode_acp",
                "opencode/unmarked-free",
                &free
            )
        );
        assert!(
            !tofu_resource_fabric::supply::is_authoritative_free_cli_model(
                "acp",
                "gemini-4-neon-high",
                &["gemini-4-neon-high".to_owned()]
            )
        );
        assert!(
            !tofu_resource_fabric::supply::is_authoritative_free_cli_model(
                "command_code_acp",
                "recorded-free-name",
                &["recorded-free-name".to_owned()]
            )
        );
    }

    #[test]
    fn swarm_external_runtime_default_model_rotates_only_opencode_authoritative_free() {
        use tofu_storage_client::ClientConfig;

        let dir = std::env::temp_dir().join(format!(
            "tofu_swarm_free_pool_test_{}_{}",
            std::process::id(),
            now_unix_ms()
        ));
        let cache_dir = dir.join("runtime-catalog-cache");
        std::fs::create_dir_all(&cache_dir).expect("mkdir");
        std::fs::write(
            cache_dir.join("opencode_u1.json"),
            serde_json::to_vec(&json!({
                "models": [
                    {"id": "opencode/unmarked-paid", "free": false},
                    {"id": "opencode/marked-free", "free": true},
                    {"id": "opencode/unmarked-free-name"}
                ]
            }))
            .unwrap(),
        )
        .expect("write opencode cache");
        std::fs::write(
            cache_dir.join("antigravity_u1.json"),
            serde_json::to_vec(&json!({
                "runtime": "acp",
                "subscription": "antigravity",
                "models": [{"id": "gemini-4-neon-high"}]
            }))
            .unwrap(),
        )
        .expect("write antigravity cache");
        let client = StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            1,
            b"swarm-free-pool-test-secret-01234567",
            1,
            Some(1),
        ))
        .expect("client");

        assert_eq!(
            select_external_runtime_default_models(Some(&dir), &client, 1, "opencode_acp", 1_000),
            vec!["opencode/marked-free".to_owned()],
            "only explicitly free-marked OpenCode models enter free rotation"
        );
        // Authorized explicit Antigravity path remains available as non-free supply.
        assert_eq!(
            select_external_runtime_default_models(Some(&dir), &client, 1, "acp", 1_000),
            vec!["gemini-4-neon-high".to_owned()]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn supply_health_command_ids_are_unique_within_same_millisecond() {
        let payload = json!({"entries": {"openai:gpt-5": {"consecutiveFailures": 1}}});
        let a = supply_health_command_id("fail", 1, "openai:gpt-5", 1_700_000_000_000, 3, &payload);
        let b = supply_health_command_id("fail", 1, "openai:gpt-5", 1_700_000_000_000, 3, &payload);
        assert_ne!(a, b);
        assert!(a.contains(":v3:"));
    }

    #[test]
    fn collect_owner_supply_units_classifies_local_cli_joins_v2_accesses_and_drops_12_cap() {
        use tofu_storage_client::ClientConfig;

        assert_eq!(
            tofu_resource_fabric::supply::LOCAL_CLI_PROVIDER_PREFIX,
            tofu_model_routing::subscriptions::LOCAL_CLI_PROVIDER_PREFIX
        );

        let client = StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            1,
            b"resource-brief-test-secret-0123456789",
            1,
            Some(1),
        ))
        .expect("build unused client for preloaded authority");

        let mut offerings = vec![
            json!({
                "offering_id": "off-ag-free",
                "provider_access_id": "pa-ag",
                "enabled": true,
                "model": {"model_id": "gemini-2.5-flash:free"},
            }),
            json!({
                "offering_id": "off-vllm-primary",
                "provider_access_id": "pa-vllm",
                "enabled": true,
                "model": {"model_id": "qwen2.5-7b-instruct"},
            }),
            json!({
                "offering_id": "off-vllm-second",
                "provider_access_id": "pa-vllm",
                "enabled": true,
                "model": {"model_id": "qwen2.5-7b-instruct"},
            }),
            json!({
                "offering_id": "off-oc-marked-free",
                "provider_access_id": "pa-oc",
                "enabled": true,
                "service_tier": "free",
                "free_tier": true,
                "model": {"model_id": "big-pickle"},
            }),
            json!({
                "offering_id": "off-oc-unmarked-suffix",
                "provider_access_id": "pa-oc",
                "enabled": true,
                "model": {"model_id": "opencode/unmarked-free"},
            }),
            json!({
                "offering_id": "off-oc-subscription",
                "provider_access_id": "pa-oc",
                "enabled": true,
                "service_tier": "subscription",
                "model": {"model_id": "opencode/paid:free"},
            }),
            json!({
                "offering_id": "off-or-disabled-flag",
                "provider_access_id": "pa-or",
                "enabled": false,
                "model": {"model_id": "disabled-model:free"},
            }),
            json!({
                "offering_id": "off-or-stale",
                "provider_access_id": "pa-or",
                "enabled": true,
                "stale": true,
                "model": {"model_id": "stale-model:free"},
            }),
            json!({
                "offering_id": "off-or-disabled-access",
                "provider_access_id": "pa-or-disabled",
                "enabled": true,
                "model": {"model_id": "blocked-access-model:free"},
            }),
        ];
        for i in 1..=15 {
            offerings.push(json!({
                "offering_id": format!("off-or-{i:02}"),
                "provider_access_id": "pa-or",
                "enabled": true,
                "model": {"model_id": format!("open-model-{i:02}:free")},
            }));
        }

        let authority = json!({
            "document": {
                "providers": [
                    {"provider_id": "local_cli:antigravity", "name": "Antigravity CLI", "enabled": true},
                    {"provider_id": "local_cli:opencode", "name": "OpenCode CLI", "enabled": true},
                    {"provider_id": "custom_vllm", "name": "Local vLLM", "enabled": true},
                    {"provider_id": "openrouter", "name": "OpenRouter", "enabled": true},
                ],
                "provider_accesses": [
                    {"provider_access_id": "pa-ag", "provider_id": "local_cli:antigravity", "enabled": true},
                    {"provider_access_id": "pa-oc", "provider_id": "local_cli:opencode", "enabled": true},
                    {"provider_access_id": "pa-vllm", "provider_id": "custom_vllm", "enabled": true},
                    {"provider_access_id": "pa-or", "provider_id": "openrouter", "enabled": true},
                    {"provider_access_id": "pa-or-disabled", "provider_id": "openrouter", "enabled": false},
                ],
                "connections": [
                    {"connection_id": "c-ag", "provider_access_id": "pa-ag", "base_url": "http://127.0.0.1:9999", "enabled": true},
                    {"connection_id": "c-oc", "provider_access_id": "pa-oc", "base_url": "local-cli://opencode", "enabled": true},
                    {"connection_id": "c-vllm", "provider_access_id": "pa-vllm", "base_url": "http://127.0.0.1:8000", "enabled": true},
                    {"connection_id": "c-or", "provider_access_id": "pa-or", "base_url": "https://openrouter.ai/api/v1", "enabled": true},
                ],
                "offerings": offerings,
            }
        });

        let units = collect_owner_supply_units_with_authority(&client, None, 1, Some(&authority));

        let ag_provider = units
            .iter()
            .find(|u| u.id == "provider:local_cli:antigravity")
            .expect("antigravity provider unit");
        assert_eq!(ag_provider.runtime.as_deref(), Some("local_cli"));
        assert_ne!(ag_provider.tier, SupplyTier::LocalHosted);
        assert_eq!(ag_provider.tier, SupplyTier::Subscription);
        assert!(!ag_provider.local_only);
        assert_eq!(ag_provider.model_id, None);

        assert!(
            !units.iter().any(|u| {
                u.tier == SupplyTier::Free
                    && (u.label.contains("Antigravity") || u.id.contains("local_cli:antigravity"))
            }),
            "Antigravity must never be classified free: {units:?}"
        );
        assert!(
            !units
                .iter()
                .any(|u| u.id == "free_api:local_cli:antigravity:gemini-2.5-flash:free"),
            "Antigravity offering name heuristics must not create a free unit"
        );

        let opencode_provider = units
            .iter()
            .find(|u| u.id == "provider:local_cli:opencode")
            .expect("opencode provider unit");
        assert_eq!(opencode_provider.tier, SupplyTier::Subscription);
        let opencode_free: Vec<&SupplyUnit> = units
            .iter()
            .filter(|u| u.id.starts_with("free_api:local_cli:opencode:"))
            .collect();
        assert_eq!(
            opencode_free.len(),
            1,
            "only the explicitly free-marked OpenCode offering is free: {opencode_free:?}"
        );
        assert_eq!(opencode_free[0].model_id.as_deref(), Some("big-pickle"));
        assert_eq!(opencode_free[0].runtime.as_deref(), Some("local_cli"));
        assert_eq!(opencode_free[0].tier, SupplyTier::Free);

        let vllm = units
            .iter()
            .find(|u| u.id == "provider:custom_vllm")
            .expect("vllm provider unit");
        assert_eq!(vllm.tier, SupplyTier::LocalHosted);
        assert!(vllm.local_only);
        assert_eq!(vllm.runtime.as_deref(), Some("tofu_native"));
        // vLLM(auto) must not be dropped as a model-less local_hosted unit:
        // the provider unit carries the first enabled offering model id.
        assert_eq!(vllm.model_id.as_deref(), Some("qwen2.5-7b-instruct"));

        let or_free: Vec<&SupplyUnit> = units
            .iter()
            .filter(|u| u.id.starts_with("free_api:openrouter:"))
            .collect();
        assert_eq!(
            or_free.len(),
            15,
            "all 15 enabled non-stale free offerings must be emitted without a 12-item cap: {or_free:?}"
        );
        assert!(or_free
            .iter()
            .all(|u| u.runtime.as_deref() == Some("tofu_native") && u.model_id.is_some()));
    }

    #[test]
    fn cli_candidate_selector_ranks_by_aa_and_lineage_while_honoring_explicit_pin() {
        let now_ms = 1_800_000_000_000i64;
        let now_secs = now_ms as f64 / 1000.0;
        let aa = tofu_model_routing::capability_rank::AaCapabilitySnapshot::from_rows(
            vec![
                json!({
                    "aa_slug": "gemini-4-neon",
                    "aa_name": "Gemini 4 Neon",
                    "aa_creator": "Google",
                    "intelligence": 59.0,
                    "release_date": "2026-11-12"
                }),
                json!({
                    "aa_slug": "gemini-helium",
                    "aa_name": "Gemini Helium",
                    "aa_creator": "Google",
                    "intelligence": 55.0,
                    "release_date": "2026-12-18"
                }),
            ],
            now_secs,
        );
        let ledger = SupplyHealthLedger::default();
        let raw_models = vec![
            "gemini-3.5-flash".to_owned(),
            "gemini-3.8-flash".to_owned(),
            "gemini-helium".to_owned(),
            "gemini-4-neon".to_owned(),
        ];

        // 1. Auto selection ranks AA frontier models first, then newer lineage,
        //    then superseded `gemini-3.5-flash` last.
        let (ranked, skipped) = filter_healthy_cli_candidates_with_intelligence(
            "antigravity",
            raw_models.clone(),
            &ledger,
            None,
            now_ms,
            Some(&aa),
        );
        assert!(skipped.is_empty());
        assert_eq!(
            ranked,
            vec![
                "gemini-4-neon".to_owned(),
                "gemini-helium".to_owned(),
                "gemini-3.8-flash".to_owned(),
                "gemini-3.5-flash".to_owned(),
            ]
        );

        // 2. Without AA cache, `gemini-3.8-flash` still supersedes `gemini-3.5-flash`.
        let (offline, _) = filter_healthy_cli_candidates_with_intelligence(
            "antigravity",
            vec!["gemini-3.5-flash".to_owned(), "gemini-3.8-flash".to_owned()],
            &ledger,
            None,
            now_ms,
            None,
        );
        assert_eq!(
            offline,
            vec!["gemini-3.8-flash".to_owned(), "gemini-3.5-flash".to_owned()]
        );

        // 3. Explicit pin stays strictly first while the failover tail stays capability-ranked.
        let (pinned, _) = filter_healthy_cli_candidates_with_intelligence(
            "antigravity",
            raw_models,
            &ledger,
            Some("gemini-3.5-flash"),
            now_ms,
            Some(&aa),
        );
        assert_eq!(
            pinned,
            vec![
                "gemini-3.5-flash".to_owned(),
                "gemini-4-neon".to_owned(),
                "gemini-helium".to_owned(),
                "gemini-3.8-flash".to_owned(),
            ]
        );
    }
}
