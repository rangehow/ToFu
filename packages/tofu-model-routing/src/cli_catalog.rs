//! Canonicalization, effort-variant folding, and idempotent `tofu.model-routing/v2`
//! reconciliation for local CLI external runtimes (`opencode_acp`, Antigravity `acp`).
//!
//! Local CLI models follow the exact same `(creator_id, model_id)` identity model as
//! HTTP/OAuth providers so the browser Preset Toggle, Default Model selector, and
//! Providers settings page deduplicate and manage them through one authority.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

use crate::auto_discovery::AccessAutoEnablePolicy;
use crate::creator_identity::{
    canonical_key, non_chat_capability_for_kind, normalize_wire_identity,
};
use crate::display_names::canonical_display_name;
use crate::json_util::{as_exact_i64, as_plain_object, py_text_or_empty, py_truthy, sha256_hex};
use crate::subscriptions::LOCAL_CLI_PROVIDER_PREFIX;

const EFFORT_RANK_ORDER: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "max", "ultra"];
const DEFAULT_CLI_CONTEXT_WINDOW: i64 = 128_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliCatalogModel {
    pub wire_model_id: String,
    pub display_name: String,
    pub free: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliCatalogInput {
    pub runtime: String,
    pub subscription: String,
    pub label: String,
    pub brand: String,
    pub models: Vec<CliCatalogModel>,
}

pub fn local_cli_provider_id(subscription: &str) -> String {
    format!("{LOCAL_CLI_PROVIDER_PREFIX}{}", subscription.trim())
}

pub fn local_cli_access_id(subscription: &str) -> String {
    format!("pa_local_cli_{}", subscription.trim())
}

pub fn local_cli_connection_id(subscription: &str) -> String {
    format!("conn_local_cli_{}", subscription.trim())
}

pub fn local_cli_credential_id(subscription: &str) -> String {
    format!("cred_local_cli_{}", subscription.trim())
}

fn creator_display_name(creator_id: &str) -> String {
    crate::creator_identity::creator_display_name(creator_id)
}

fn known_namespace_creator(namespace: &str) -> Option<&'static str> {
    match namespace.to_ascii_lowercase().as_str() {
        "openai" => Some("openai"),
        "anthropic" => Some("anthropic"),
        "google" => Some("google"),
        "deepseek" | "deepseek-ai" => Some("deepseek"),
        "moonshot" | "moonshotai" => Some("moonshot"),
        "zhipu" | "zai" | "zai-org" => Some("zhipu"),
        "minimax" | "minimaxai" => Some("minimax"),
        "bytedance" => Some("bytedance"),
        "meituan" => Some("meituan"),
        "tencent" => Some("tencent"),
        "alibaba" | "qwen" => Some("alibaba"),
        "meta" => Some("meta"),
        "mistral" | "mistralai" => Some("mistral"),
        "xai" | "x-ai" => Some("xai"),
        "stepfun" | "stepfun-ai" => Some("stepfun"),
        "cohere" => Some("cohere"),
        "nvidia" => Some("nvidia"),
        "microsoft" => Some("microsoft"),
        "amazon" => Some("amazon"),
        "perplexity" => Some("perplexity"),
        "xiaomi" => Some("xiaomi"),
        _ => None,
    }
}

fn effort_rank(effort: &str) -> Option<usize> {
    EFFORT_RANK_ORDER.iter().position(|&r| r == effort)
}

fn strip_parenthetical_effort(name: &str) -> (&str, Option<String>) {
    let trimmed = name.trim();
    let Some(open) = trimmed.rfind('(') else {
        return (trimmed, None);
    };
    if !trimmed.ends_with(')') {
        return (trimmed, None);
    }
    let inside = trimmed[open + 1..trimmed.len() - 1]
        .trim()
        .to_ascii_lowercase();
    if effort_rank(&inside).is_some() {
        return (trimmed[..open].trim(), Some(inside));
    }
    (trimmed, None)
}

fn split_wire_effort_suffix(wire_id: &str) -> Option<(&str, &str)> {
    let lower = wire_id.to_ascii_lowercase();
    for &effort in EFFORT_RANK_ORDER {
        let suffix = format!("-{effort}");
        if lower.ends_with(&suffix) && wire_id.len() > suffix.len() {
            let base = &wire_id[..wire_id.len() - suffix.len()];
            if !base.is_empty() {
                return Some((base, effort));
            }
        }
    }
    None
}

fn clean_cli_display_name(raw_name: &str, canonical_model_id: &str) -> String {
    let trimmed = raw_name.trim();
    if trimmed.is_empty() {
        return canonical_display_name(canonical_model_id);
    }
    // Strip leading provider prefix like "OpenCode / " or "OpenCode Go / ".
    let after_slash = match trimmed.split_once(" / ") {
        Some((_, rest)) if !rest.trim().is_empty() => rest.trim(),
        _ => trimmed,
    };
    let (without_effort, _) = strip_parenthetical_effort(after_slash);
    let mut cleaned = without_effort.trim().to_owned();
    let lower = cleaned.to_ascii_lowercase();
    for suffix in [" contributor free", " contributor", " free"] {
        if lower.ends_with(suffix) && cleaned.len() > suffix.len() {
            cleaned.truncate(cleaned.len() - suffix.len());
            break;
        }
    }
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        canonical_display_name(canonical_model_id)
    } else {
        cleaned.to_owned()
    }
}

/// Resolve the exact upstream wire model ID for a `local_cli` Deployment given
/// an optional requested `thinking_depth` (`"default"`, `"low"`, `"medium"`,
/// `"high"`, `"xhigh"`, `"max"`, `"off"`, etc.).
pub fn resolve_local_cli_wire_model(deployment: &Value, thinking_depth: Option<&str>) -> String {
    let fallback = deployment
        .get("wire_model_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let Some(ew_obj) = deployment
        .get("effort_wire_ids")
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty())
    else {
        return fallback;
    };
    let depth = thinking_depth
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if depth.is_empty() || depth == "default" {
        return fallback;
    }
    if let Some(exact) = ew_obj.get(&depth).and_then(Value::as_str) {
        return exact.to_owned();
    }
    let mut available: Vec<(usize, &str, &str)> = ew_obj
        .iter()
        .filter_map(|(k, v)| {
            let rank = effort_rank(k)?;
            let wire = v.as_str()?;
            Some((rank, k.as_str(), wire))
        })
        .collect();
    available.sort_by_key(|(rank, _, _)| *rank);
    if available.is_empty() {
        return fallback;
    }
    if matches!(depth.as_str(), "off" | "lowest" | "none") {
        return available[0].2.to_owned();
    }
    if let Some(target_rank) = effort_rank(&depth) {
        if let Some((_, _, wire)) = available
            .iter()
            .rev()
            .find(|(rank, _, _)| *rank <= target_rank)
        {
            return (*wire).to_owned();
        }
        return available[0].2.to_owned();
    }
    fallback
}

struct CanonicalWireEntry {
    wire_model_id: String,
    free: bool,
    effort: Option<String>,
    priority: i64,
}

struct CanonicalGroup {
    display_name: String,
    model_kind: &'static str,
    service_tier: &'static str,
    entries: Vec<CanonicalWireEntry>,
}

fn companion_http_provider_id(subscription: &str) -> Option<&'static str> {
    match subscription {
        "opencode" => Some("opencode_go"),
        "antigravity" => Some("sub_credit_antigravity"),
        "codex" => Some("oauth_codex"),
        "claude" => Some("oauth_claude"),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_canonical_identity(
    subscription: &str,
    wire_base: &str,
    existing_exact: &BTreeMap<String, Vec<(String, String)>>,
    existing_lower: &BTreeMap<String, Vec<(String, String)>>,
    existing_canonical: &BTreeMap<String, Vec<(String, String)>>,
    companion_http_wire_bindings: &BTreeMap<String, (String, String)>,
    any_http_wire_bindings: &BTreeMap<String, Vec<(String, String)>>,
) -> (String, String, &'static str) {
    let normalized = normalize_wire_identity(wire_base, None);
    let clean_slug = normalized.canonical_slug.as_str();
    let raw_slug = normalized.stripped_wire.as_str();
    let inferred_creator = normalized
        .inferred_creator
        .or_else(|| {
            normalized
                .channel_prefix
                .as_deref()
                .and_then(known_namespace_creator)
        })
        .unwrap_or(subscription);

    let pick_match = |candidates: &[(String, String)]| -> Option<(String, String)> {
        if candidates.len() == 1 {
            return Some(candidates[0].clone());
        }
        let matching_creator: Vec<&(String, String)> = candidates
            .iter()
            .filter(|(c, _)| c == inferred_creator)
            .collect();
        if matching_creator.len() == 1 {
            return Some(matching_creator[0].clone());
        }
        None
    };

    // 1. Companion HTTP provider confirmed wire binding (e.g. `opencode_go` for
    //    `local_cli:opencode`) eliminates split-brain when an HTTP provider already
    //    mapped `wire: "deepseek-v4.1-flash"` to an existing Model row.
    for probe in [clean_slug, raw_slug] {
        let key = probe.to_ascii_lowercase();
        if let Some((cid, mid)) = companion_http_wire_bindings.get(&key) {
            return (cid.clone(), mid.clone(), normalized.model_kind);
        }
    }

    // 2. Existing doc models (exact / case-insensitive).
    for probe in [clean_slug, raw_slug] {
        if let Some(cands) = existing_exact.get(probe) {
            if let Some(found) = pick_match(cands) {
                return (found.0, found.1, normalized.model_kind);
            }
        }
        let lower = probe.to_ascii_lowercase();
        if let Some(cands) = existing_lower.get(&lower) {
            if let Some(found) = pick_match(cands) {
                return (found.0, found.1, normalized.model_kind);
            }
        }
    }

    // 3. Any unambiguous non-CLI HTTP confirmed wire binding matching this bare slug.
    for probe in [clean_slug, raw_slug] {
        let key = probe.to_ascii_lowercase();
        if let Some(cands) = any_http_wire_bindings.get(&key) {
            if let Some(found) = pick_match(cands) {
                return (found.0, found.1, normalized.model_kind);
            }
        }
    }

    // 4. Verified cloud overlay explicit wire_mappings / deprecated_aliases.
    if let Some(overlay) = crate::catalog_overlay::active_catalog_overlay() {
        for probe in [wire_base, raw_slug, clean_slug] {
            if let Some((cid, mid)) = overlay.resolve_mapped_identity(probe, None) {
                return (cid, mid, normalized.model_kind);
            }
        }
    }

    // 5. Existing doc models by canonical_key.
    for probe in [clean_slug, raw_slug] {
        let ckey = canonical_key(probe);
        if !ckey.is_empty() {
            if let Some(cands) = existing_canonical.get(&ckey) {
                if let Some(found) = pick_match(cands) {
                    return (found.0, found.1, normalized.model_kind);
                }
            }
        }
    }

    (
        inferred_creator.to_owned(),
        clean_slug.to_owned(),
        normalized.model_kind,
    )
}

fn deterministic_offering_id_for_tier(
    subscription: &str,
    creator_id: &str,
    model_id: &str,
    service_tier: &str,
) -> String {
    let digest =
        sha256_hex(format!("{subscription}\0{creator_id}\0{model_id}\0{service_tier}").as_bytes());
    format!("off_local_cli_{subscription}_{}", &digest[..12])
}

fn deterministic_deployment_id(
    subscription: &str,
    offering_id: &str,
    wire_model_id: &str,
) -> String {
    let digest = sha256_hex(format!("{subscription}\0{offering_id}\0{wire_model_id}").as_bytes());
    format!("dep_local_cli_{subscription}_{}", &digest[..12])
}

/// Idempotently reconcile one local CLI runtime's discovered catalog into a
/// `tofu.model-routing/v2` document, preserving owner enablement toggles,
/// revocations, and any existing official `Model` rows untouched.
pub fn reconcile_local_cli_catalog(document: &Value, input: &CliCatalogInput) -> Value {
    let Some(mut doc) = document.as_object().cloned() else {
        return document.clone();
    };
    let subscription = input.subscription.trim();
    if subscription.is_empty() {
        return document.clone();
    }

    let provider_id = local_cli_provider_id(subscription);
    let access_id = local_cli_access_id(subscription);
    let connection_id = local_cli_connection_id(subscription);
    let credential_id = local_cli_credential_id(subscription);

    let provider_exists = doc
        .get("providers")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .any(|p| p.get("provider_id").and_then(Value::as_str) == Some(provider_id.as_str()))
        });
    if input.models.is_empty() && !provider_exists {
        return document.clone();
    }

    // Index existing models for canonical deduplication.
    let mut existing_exact: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    let mut existing_lower: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    let mut existing_canonical: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    let mut existing_models: BTreeMap<(String, String), Map<String, Value>> = BTreeMap::new();
    if let Some(models) = doc.get("models").and_then(Value::as_array) {
        for m in models {
            let Some(mobj) = as_plain_object(m) else {
                continue;
            };
            let cid = py_text_or_empty(mobj.get("creator_id"));
            let mid = py_text_or_empty(mobj.get("model_id"));
            if cid.is_empty() || mid.is_empty() {
                continue;
            }
            existing_exact
                .entry(mid.clone())
                .or_default()
                .push((cid.clone(), mid.clone()));
            existing_lower
                .entry(mid.to_ascii_lowercase())
                .or_default()
                .push((cid.clone(), mid.clone()));
            let ckey = canonical_key(&mid);
            if !ckey.is_empty() {
                existing_canonical
                    .entry(ckey)
                    .or_default()
                    .push((cid.clone(), mid.clone()));
            }
            existing_models.insert((cid, mid), mobj.clone());
        }
    }

    // Index existing confirmed non-CLI HTTP wire bindings so CLI reconciliation
    // converges on the exact same canonical `(creator_id, model_id)` as HTTP
    // providers (especially companion providers like `opencode_go` for `opencode`).
    let companion_pid = companion_http_provider_id(subscription);
    let access_provider_map: BTreeMap<String, String> = doc
        .get("provider_accesses")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(as_plain_object)
                .map(|a| {
                    (
                        py_text_or_empty(a.get("provider_access_id")),
                        py_text_or_empty(a.get("provider_id")),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let mut http_offering_model: BTreeMap<String, (String, String, String)> = BTreeMap::new();
    if let Some(offs) = doc.get("offerings").and_then(Value::as_array) {
        for off in offs.iter().filter_map(as_plain_object) {
            if off.get("identity_state").and_then(Value::as_str) != Some("confirmed")
                || off.get("stale").and_then(Value::as_bool) == Some(true)
            {
                continue;
            }
            let aid = py_text_or_empty(off.get("provider_access_id"));
            let Some(pid) = access_provider_map.get(&aid) else {
                continue;
            };
            if pid.starts_with(LOCAL_CLI_PROVIDER_PREFIX) {
                continue;
            }
            let oid = py_text_or_empty(off.get("offering_id"));
            let Some(mref) = off.get("model").and_then(as_plain_object) else {
                continue;
            };
            let cid = py_text_or_empty(mref.get("creator_id"));
            let mid = py_text_or_empty(mref.get("model_id"));
            if !oid.is_empty() && !cid.is_empty() && !mid.is_empty() {
                http_offering_model.insert(oid, (pid.clone(), cid, mid));
            }
        }
    }
    let mut companion_http_wire_bindings: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut any_http_wire_bindings: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    if let Some(deps) = doc.get("deployments").and_then(Value::as_array) {
        for dep in deps.iter().filter_map(as_plain_object) {
            let oid = py_text_or_empty(dep.get("offering_id"));
            let Some((pid, cid, mid)) = http_offering_model.get(&oid) else {
                continue;
            };
            let wire = py_text_or_empty(dep.get("wire_model_id"));
            if wire.is_empty() {
                continue;
            }
            let norm = normalize_wire_identity(&wire, None);
            let bare_key = norm.canonical_slug.to_ascii_lowercase();
            if bare_key.is_empty() {
                continue;
            }
            let pair = (cid.clone(), mid.clone());
            if companion_pid == Some(pid.as_str()) {
                companion_http_wire_bindings
                    .entry(bare_key.clone())
                    .or_insert_with(|| pair.clone());
            }
            let bucket = any_http_wire_bindings.entry(bare_key).or_default();
            if !bucket.contains(&pair) {
                bucket.push(pair);
            }
        }
    }

    // Detect effort-variant families (e.g. Antigravity `gemini-4-neon-{low,medium,high,xhigh}`).
    let mut effort_family_counts: BTreeMap<String, usize> = BTreeMap::new();
    for item in &input.models {
        if let Some((base, _)) = split_wire_effort_suffix(&item.wire_model_id) {
            *effort_family_counts.entry(base.to_owned()).or_insert(0) += 1;
        }
    }

    // Group CLI wires by `(creator_id, model_id, service_tier)` so paid/subscription
    // channels (`opencode-go/*`) and free-tier channels (`opencode/*-free`) NEVER
    // collapse into one `free_tier: true` Offering while still sharing ONE canonical Model.
    let mut groups: BTreeMap<(String, String, &'static str), CanonicalGroup> = BTreeMap::new();
    let mut seen_wire_ids: BTreeSet<String> = BTreeSet::new();
    for item in &input.models {
        let wire = item.wire_model_id.trim();
        if wire.is_empty() || !seen_wire_ids.insert(wire.to_owned()) {
            continue;
        }
        // Only OpenCode's catalog carries an authoritative per-model free
        // marker. Every other CLI (Antigravity, Command Code, Kiro, Copilot,
        // Gemini, Codex, Claude, Qwen, custom ACP) remains a non-free
        // authorized path even if a cached row was mislabeled free.
        let item_is_free = input.runtime.eq_ignore_ascii_case("opencode_acp")
            && subscription.eq_ignore_ascii_case("opencode")
            && item.free;
        let (_, paren_effort) = strip_parenthetical_effort(&item.display_name);
        let (wire_base, effort) = match split_wire_effort_suffix(wire) {
            Some((base, eff))
                if paren_effort.as_deref() == Some(eff)
                    || effort_family_counts.get(base).copied().unwrap_or(0) > 1 =>
            {
                (base, Some(eff.to_owned()))
            }
            _ => (wire, None),
        };
        let (creator_id, model_id, model_kind) = resolve_canonical_identity(
            subscription,
            wire_base,
            &existing_exact,
            &existing_lower,
            &existing_canonical,
            &companion_http_wire_bindings,
            &any_http_wire_bindings,
        );
        let display = existing_models
            .get(&(creator_id.clone(), model_id.clone()))
            .and_then(|m| m.get("display_name"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| clean_cli_display_name(&item.display_name, &model_id));
        let service_tier: &'static str = if item_is_free { "free" } else { "subscription" };
        let priority = if item_is_free { 10 } else { 50 };
        let group = groups
            .entry((creator_id.clone(), model_id.clone(), service_tier))
            .or_insert_with(|| CanonicalGroup {
                display_name: display,
                model_kind,
                service_tier,
                entries: Vec::new(),
            });
        group.entries.push(CanonicalWireEntry {
            wire_model_id: wire.to_owned(),
            free: item_is_free,
            effort,
            priority,
        });
    }

    // Read existing owner revocations for this local_cli credential.
    let mut revoked_models: BTreeSet<(String, String)> = BTreeSet::new();
    if let Some(revs) = doc.get("revocation_history").and_then(Value::as_array) {
        for rev in revs {
            if let Some(robj) = as_plain_object(rev) {
                if py_text_or_empty(robj.get("credential_id")) == credential_id
                    && py_truthy(robj.get("model_revoked"))
                {
                    revoked_models.insert((
                        py_text_or_empty(robj.get("creator_id")),
                        py_text_or_empty(robj.get("model_id")),
                    ));
                }
            }
        }
    }

    // Ensure creators exist.
    let mut creators = doc
        .get("creators")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut existing_creators: BTreeSet<String> = creators
        .iter()
        .filter_map(|c| {
            c.get("creator_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    for (creator_id, _, _) in groups.keys() {
        if existing_creators.insert(creator_id.clone()) {
            creators.push(json!({
                "creator_id": creator_id,
                "name": creator_display_name(creator_id),
            }));
        }
    }
    doc.insert("creators".into(), Value::Array(creators));

    // Ensure models exist (never overwriting existing official models).
    let mut models = doc
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let overlay = crate::catalog_overlay::active_catalog_overlay();
    let info_state = crate::model_info::ModelInfoState::default();
    for ((creator_id, model_id, _tier), group) in &groups {
        if existing_models.contains_key(&(creator_id.clone(), model_id.clone())) {
            continue;
        }
        if let Some(ov_model) = overlay
            .as_ref()
            .and_then(|ov| ov.lookup_model(creator_id, model_id))
            .and_then(as_plain_object)
        {
            let mut row = ov_model.clone();
            row.remove("release_date");
            row.insert(
                "metadata_provenance".into(),
                Value::String("official_catalog".into()),
            );
            existing_models.insert((creator_id.clone(), model_id.clone()), row.clone());
            models.push(Value::Object(row));
            continue;
        }
        let has_effort = group.entries.iter().any(|e| e.effort.is_some());
        let caps = if let Some(non_chat_cap) = non_chat_capability_for_kind(group.model_kind) {
            json!([non_chat_cap])
        } else if has_effort {
            json!(["text", "thinking"])
        } else {
            json!(["text"])
        };
        let known_ctx =
            crate::model_info::op_static_context_profile(&info_state, &json!({"model": model_id}))
                .ok()
                .filter(|p| p.get("exact").and_then(Value::as_bool) == Some(true))
                .and_then(|p| p.get("window").and_then(as_exact_i64))
                .filter(|&w| w > 0)
                .unwrap_or(DEFAULT_CLI_CONTEXT_WINDOW);
        let row = json!({
            "creator_id": creator_id,
            "model_id": model_id,
            "display_name": group.display_name,
            "model_kind": group.model_kind,
            "capabilities": caps,
            "context_window": known_ctx,
            "quality_rank": 0.5,
            "registration_state": "pending_metadata",
            "metadata_provenance": if has_effort { "upstream_reported" } else { "unverified" },
        });
        if let Some(mobj) = row.as_object() {
            existing_models.insert((creator_id.clone(), model_id.clone()), mobj.clone());
        }
        models.push(row);
    }
    doc.insert("models".into(), Value::Array(models));

    // Ensure Provider row.
    let mut providers = doc
        .get("providers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let provider_row = json!({
        "provider_id": provider_id,
        "name": input.label,
        "scope": "public",
        "brand": input.brand,
    });
    if let Some(existing) = providers
        .iter_mut()
        .find(|p| p.get("provider_id").and_then(Value::as_str) == Some(provider_id.as_str()))
    {
        *existing = provider_row;
    } else {
        providers.push(provider_row);
    }
    doc.insert("providers".into(), Value::Array(providers));

    // Ensure ProviderAccess row (preserving existing enabled & quota_policy).
    let mut accesses = doc
        .get("provider_accesses")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut resolved_access_id = access_id.clone();
    if let Some(existing) = accesses
        .iter()
        .find(|a| a.get("provider_id").and_then(Value::as_str) == Some(provider_id.as_str()))
    {
        if let Some(aid) = existing.get("provider_access_id").and_then(Value::as_str) {
            resolved_access_id = aid.to_owned();
        }
    } else {
        accesses.push(json!({
            "provider_access_id": resolved_access_id,
            "provider_id": provider_id,
            "enabled": true,
            "quota_policy": {},
        }));
    }
    doc.insert("provider_accesses".into(), Value::Array(accesses));

    // Ensure Connection row (preserving existing enabled & priority).
    let mut connections = doc
        .get("connections")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut resolved_connection_id = connection_id.clone();
    let existing_conn_pos = connections.iter().position(|c| {
        c.get("provider_access_id").and_then(Value::as_str) == Some(resolved_access_id.as_str())
    });
    if let Some(pos) = existing_conn_pos {
        if let Some(cobj) = connections[pos].as_object_mut() {
            if let Some(cid) = cobj.get("connection_id").and_then(Value::as_str) {
                resolved_connection_id = cid.to_owned();
            }
            cobj.insert("protocol".into(), Value::String("local_cli".into()));
            cobj.insert(
                "base_url".into(),
                Value::String(format!("local-cli://{subscription}")),
            );
            cobj.insert(
                "external_runtime".into(),
                json!({
                    "runtime": input.runtime,
                    "subscription": subscription,
                }),
            );
        }
    } else {
        connections.push(json!({
            "connection_id": resolved_connection_id,
            "provider_access_id": resolved_access_id,
            "base_url": format!("local-cli://{subscription}"),
            "protocol": "local_cli",
            "external_runtime": {
                "runtime": input.runtime,
                "subscription": subscription,
            },
            "enabled": true,
            "priority": 100,
            "extra_headers": {},
        }));
    }
    doc.insert("connections".into(), Value::Array(connections));

    // Index existing offerings for this local_cli ProviderAccess by
    // `(creator_id, model_id, service_tier)` so owner enabled/priority switches
    // are preserved across tier separation without conflating free & paid channels.
    let mut offerings = doc
        .get("offerings")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let access_policy =
        AccessAutoEnablePolicy::from_offerings_for_access(&offerings, &resolved_access_id);
    let mut existing_off_idx_by_model_tier: BTreeMap<(String, String, String), usize> =
        BTreeMap::new();
    let mut legacy_enabled_by_model: BTreeMap<(String, String), bool> = BTreeMap::new();
    let mut owned_offering_ids: BTreeSet<String> = BTreeSet::new();
    for (idx, off) in offerings.iter().enumerate() {
        let Some(oobj) = as_plain_object(off) else {
            continue;
        };
        if oobj.get("provider_access_id").and_then(Value::as_str)
            != Some(resolved_access_id.as_str())
        {
            continue;
        }
        let oid = py_text_or_empty(oobj.get("offering_id"));
        owned_offering_ids.insert(oid);
        if let Some(m) = oobj.get("model").and_then(as_plain_object) {
            let cid = py_text_or_empty(m.get("creator_id"));
            let mid = py_text_or_empty(m.get("model_id"));
            let existing_tier = oobj
                .get("service_tier")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    if oobj.get("free_tier").and_then(Value::as_bool) == Some(true) {
                        "free".to_owned()
                    } else {
                        "subscription".to_owned()
                    }
                });
            let en = py_truthy(oobj.get("enabled"));
            legacy_enabled_by_model
                .entry((cid.clone(), mid.clone()))
                .and_modify(|prev| *prev = *prev && en)
                .or_insert(en);
            existing_off_idx_by_model_tier.insert((cid, mid, existing_tier), idx);
        }
    }

    let mut active_offering_ids: BTreeSet<String> = BTreeSet::new();
    let mut new_deployments: Vec<Value> = Vec::new();
    let mut active_model_keys: BTreeSet<(String, String)> = BTreeSet::new();

    for ((creator_id, model_id, service_tier), group) in &groups {
        active_model_keys.insert((creator_id.clone(), model_id.clone()));
        let model_row = existing_models.get(&(creator_id.clone(), model_id.clone()));
        let model_ctx = model_row
            .and_then(|m| m.get("context_window"))
            .and_then(as_exact_i64)
            .unwrap_or(DEFAULT_CLI_CONTEXT_WINDOW)
            .max(1);
        let model_caps: BTreeSet<String> = model_row
            .and_then(|m| m.get("capabilities"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_else(|| ["text".to_owned()].into_iter().collect());
        let model_reasoning_supported = model_row
            .and_then(|m| m.get("inference_profile"))
            .and_then(as_plain_object)
            .and_then(|ip| ip.get("reasoning"))
            .and_then(as_plain_object)
            .and_then(|r| r.get("support"))
            .and_then(Value::as_str)
            == Some("supported");

        let mut off_caps_set: BTreeSet<String> = BTreeSet::new();
        if let Some(non_chat_cap) = non_chat_capability_for_kind(group.model_kind) {
            off_caps_set.insert(non_chat_cap.to_owned());
        } else {
            if model_caps.contains("text") {
                off_caps_set.insert("text".to_owned());
            } else if let Some(first) = model_caps.iter().next() {
                off_caps_set.insert(first.clone());
            }
            if model_caps.contains("thinking") || model_reasoning_supported {
                off_caps_set.insert("thinking".to_owned());
            }
        }
        let off_caps: Vec<Value> = off_caps_set.into_iter().map(Value::String).collect();

        let is_free_tier = *service_tier == "free";
        let offering_priority = if is_free_tier { 10 } else { 50 };
        let offering_id = if let Some(oobj) = existing_off_idx_by_model_tier
            .get(&(
                creator_id.clone(),
                model_id.clone(),
                (*service_tier).to_owned(),
            ))
            .and_then(|&idx| offerings.get_mut(idx))
            .and_then(Value::as_object_mut)
        {
            let oid = py_text_or_empty(oobj.get("offering_id"));
            oobj.insert("stale".into(), Value::Bool(false));
            oobj.insert("model_kind".into(), Value::String(group.model_kind.into()));
            oobj.insert("service_tier".into(), Value::String((*service_tier).into()));
            oobj.insert("capabilities".into(), Value::Array(off_caps));
            oobj.insert("context_window".into(), Value::Number(model_ctx.into()));
            if is_free_tier {
                oobj.insert("free_tier".into(), Value::Bool(true));
            } else {
                oobj.remove("free_tier");
            }
            oid
        } else {
            let oid = deterministic_offering_id_for_tier(
                subscription,
                creator_id,
                model_id,
                service_tier,
            );
            let model_is_official = model_row
                .and_then(|m| m.get("registration_state"))
                .and_then(Value::as_str)
                == Some("ready");
            let model_prov = model_row
                .and_then(|m| m.get("metadata_provenance"))
                .and_then(Value::as_str)
                .unwrap_or(if model_is_official {
                    "official_catalog"
                } else {
                    "upstream_reported"
                });
            let inherited_enabled = legacy_enabled_by_model
                .get(&(creator_id.clone(), model_id.clone()))
                .copied()
                .unwrap_or_else(|| {
                    access_policy.allows_auto_enable(
                        creator_id,
                        model_id,
                        model_is_official,
                        model_prov,
                    )
                });
            let enable_source = if inherited_enabled {
                "auto_admitted"
            } else {
                "catalog_default"
            };
            let mut oobj = Map::new();
            oobj.insert("offering_id".into(), Value::String(oid.clone()));
            oobj.insert(
                "provider_access_id".into(),
                Value::String(resolved_access_id.clone()),
            );
            oobj.insert("identity_state".into(), Value::String("confirmed".into()));
            oobj.insert(
                "model".into(),
                json!({ "creator_id": creator_id, "model_id": model_id }),
            );
            oobj.insert("enabled".into(), Value::Bool(inherited_enabled));
            oobj.insert(
                "enablement_source".into(),
                Value::String(enable_source.into()),
            );
            oobj.insert("stale".into(), Value::Bool(false));
            oobj.insert("model_kind".into(), Value::String(group.model_kind.into()));
            oobj.insert("service_tier".into(), Value::String((*service_tier).into()));
            if is_free_tier {
                oobj.insert("free_tier".into(), Value::Bool(true));
            }
            oobj.insert("capabilities".into(), Value::Array(off_caps));
            oobj.insert("context_window".into(), Value::Number(model_ctx.into()));
            oobj.insert("priority".into(), Value::Number(offering_priority.into()));
            offerings.push(Value::Object(oobj));
            oid
        };
        active_offering_ids.insert(offering_id.clone());

        // Build deployments for this offering.
        let effort_entries: Vec<&CanonicalWireEntry> = group
            .entries
            .iter()
            .filter(|e| e.effort.is_some())
            .collect();
        if !effort_entries.is_empty() && effort_entries.len() == group.entries.len() {
            // Fold all effort variants into one canonical Deployment with `effort_wire_ids`.
            let mut effort_map = Map::new();
            let mut ranked_efforts: Vec<(usize, String, String)> = Vec::new();
            for entry in &effort_entries {
                if let Some(ref eff) = entry.effort {
                    effort_map.insert(eff.clone(), Value::String(entry.wire_model_id.clone()));
                    ranked_efforts.push((
                        effort_rank(eff).unwrap_or(usize::MAX),
                        eff.clone(),
                        entry.wire_model_id.clone(),
                    ));
                }
            }
            ranked_efforts.sort_by_key(|(rank, _, _)| *rank);
            let supported_efforts: Vec<Value> = ranked_efforts
                .iter()
                .map(|(_, eff, _)| Value::String(eff.clone()))
                .collect();
            let Some((default_effort, default_wire)) = ranked_efforts
                .iter()
                .find(|(_, eff, _)| eff == "high")
                .or_else(|| ranked_efforts.iter().find(|(_, eff, _)| eff == "medium"))
                .or_else(|| ranked_efforts.first())
                .map(|(_, eff, wire)| (eff.clone(), wire.clone()))
            else {
                continue;
            };
            let dep_id = deterministic_deployment_id(subscription, &offering_id, &default_wire);
            let mut dep = json!({
                "deployment_id": dep_id,
                "offering_id": offering_id,
                "connection_id": resolved_connection_id,
                "wire_model_id": default_wire,
                "service_tier": group.service_tier,
                "effort_wire_ids": Value::Object(effort_map),
                "inference_profile": {
                    "reasoning": {
                        "support": "supported",
                        "wire_format": "local_cli_effort_wire",
                        "can_disable": false,
                        "supported_efforts": supported_efforts,
                        "default_effort": default_effort,
                    }
                },
                "identity_confidence": "high",
                "probe_status": "passed",
                "priority": if is_free_tier { 10 } else { 50 },
            });
            if is_free_tier {
                dep["free_tier"] = Value::Bool(true);
            }
            new_deployments.push(dep);
        } else {
            for entry in &group.entries {
                let dep_id =
                    deterministic_deployment_id(subscription, &offering_id, &entry.wire_model_id);
                let mut dep = json!({
                    "deployment_id": dep_id,
                    "offering_id": offering_id,
                    "connection_id": resolved_connection_id,
                    "wire_model_id": entry.wire_model_id,
                    "service_tier": group.service_tier,
                    "identity_confidence": "high",
                    "probe_status": "passed",
                    "priority": entry.priority,
                });
                if entry.free {
                    dep["free_tier"] = Value::Bool(true);
                }
                new_deployments.push(dep);
            }
        }
    }

    // Mark offerings that disappeared from the live CLI catalog as stale.
    for off in &mut offerings {
        let Some(oobj) = off.as_object_mut() else {
            continue;
        };
        if oobj.get("provider_access_id").and_then(Value::as_str)
            != Some(resolved_access_id.as_str())
        {
            continue;
        }
        let oid = py_text_or_empty(oobj.get("offering_id"));
        if !active_offering_ids.contains(&oid) {
            oobj.insert("stale".into(), Value::Bool(true));
        }
    }
    doc.insert("offerings".into(), Value::Array(offerings));

    // Replace deployments belonging to this local_cli ProviderAccess's offerings.
    let mut deployments: Vec<Value> = doc
        .get("deployments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|d| {
            let oid = py_text_or_empty(d.get("offering_id"));
            !owned_offering_ids.contains(&oid) && !active_offering_ids.contains(&oid)
        })
        .collect();
    deployments.extend(new_deployments);
    doc.insert("deployments".into(), Value::Array(deployments));

    // Ensure local_identity Credential row with model grants (respecting owner revocations).
    let mut credentials = doc
        .get("credentials")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let existing_cred_pos = credentials.iter().position(|c| {
        c.get("provider_access_id").and_then(Value::as_str) == Some(resolved_access_id.as_str())
    });

    // Preserve any per-wire exclusions already saved on the credential.
    let mut existing_exclusions: BTreeMap<(String, String), Value> = BTreeMap::new();
    if let Some(pos) = existing_cred_pos {
        if let Some(grants) = credentials[pos]
            .get("authorization")
            .and_then(as_plain_object)
            .and_then(|a| a.get("models"))
            .and_then(Value::as_array)
        {
            for g in grants {
                if let Some(gobj) = as_plain_object(g) {
                    if let Some(excl) = gobj.get("excluded_wire_model_ids") {
                        existing_exclusions.insert(
                            (
                                py_text_or_empty(gobj.get("creator_id")),
                                py_text_or_empty(gobj.get("model_id")),
                            ),
                            excl.clone(),
                        );
                    }
                }
            }
        }
    }

    let granted_models: Vec<Value> = active_model_keys
        .into_iter()
        .filter(|key| !revoked_models.contains(key))
        .map(|(cid, mid)| {
            let mut g = Map::new();
            g.insert("creator_id".into(), Value::String(cid.clone()));
            g.insert("model_id".into(), Value::String(mid.clone()));
            if let Some(excl) = existing_exclusions.get(&(cid, mid)) {
                g.insert("excluded_wire_model_ids".into(), excl.clone());
            }
            Value::Object(g)
        })
        .collect();

    if let Some(pos) = existing_cred_pos {
        if let Some(cobj) = credentials[pos].as_object_mut() {
            cobj.insert("kind".into(), Value::String("local_identity".into()));
            cobj.insert("secret_reference".into(), Value::String(String::new()));
            cobj.insert(
                "authorization".into(),
                json!({
                    "connection_ids": [resolved_connection_id],
                    "models": granted_models,
                }),
            );
        }
    } else {
        credentials.push(json!({
            "credential_id": credential_id,
            "provider_access_id": resolved_access_id,
            "kind": "local_identity",
            "secret_reference": "",
            "key_hint": "Local CLI",
            "enabled": true,
            "authorization": {
                "connection_ids": [resolved_connection_id],
                "models": granted_models,
            },
            "quota_policy": {},
        }));
    }
    doc.insert("credentials".into(), Value::Array(credentials));

    Value::Object(doc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controls::reasoning_controls;
    use crate::domain::{empty_document, normalize_document};
    use crate::model_defaults::ModelDefaultsTable;
    use crate::selection::CompiledAuthority;
    use crate::traversal::{compile_candidates, CompileOptions};

    #[test]
    fn reconciles_opencode_free_and_go_duplicates_into_one_canonical_model() {
        let mut base = empty_document(1);
        base["creators"] = json!([
            {"creator_id": "deepseek", "name": "DeepSeek"},
            {"creator_id": "anthropic", "name": "Anthropic"}
        ]);
        base["models"] = json!([
            {
                "creator_id": "deepseek",
                "model_id": "deepseek-v4.1-flash",
                "display_name": "DeepSeek V4.1 Flash",
                "capabilities": ["text", "vision", "thinking"],
                "context_window": 1_000_000,
                "quality_rank": 1
            },
            {
                "creator_id": "anthropic",
                "model_id": "claude-haiku-5-5",
                "display_name": "Claude Haiku 5.5",
                "capabilities": ["text", "vision", "thinking"],
                "context_window": 1_000_000,
                "quality_rank": 1
            }
        ]);

        let input = CliCatalogInput {
            runtime: "opencode_acp".into(),
            subscription: "opencode".into(),
            label: "OpenCode (CLI)".into(),
            brand: "opencode".into(),
            models: vec![
                CliCatalogModel {
                    wire_model_id: "opencode/muse-ember-1.1-free".into(),
                    display_name: "OpenCode / Muse Ember 1.1 Free".into(),
                    free: true,
                },
                CliCatalogModel {
                    wire_model_id: "opencode-go/muse-ember-1.1-free".into(),
                    display_name: "OpenCode Go / Muse Ember 1.1 Free".into(),
                    free: false,
                },
                CliCatalogModel {
                    wire_model_id: "opencode/deepseek-v4.1-flash-free".into(),
                    display_name: "OpenCode / DeepSeek V4.1 Flash Free".into(),
                    free: true,
                },
                CliCatalogModel {
                    wire_model_id: "opencode-go/deepseek-v4.1-flash".into(),
                    display_name: "OpenCode Go / DeepSeek V4.1 Flash".into(),
                    free: false,
                },
                CliCatalogModel {
                    wire_model_id: "opencode-go/claude-haiku-5-5".into(),
                    display_name: "OpenCode Go / Claude Haiku 5.5".into(),
                    free: false,
                },
            ],
        };

        let reconciled = reconcile_local_cli_catalog(&base, &input);
        let normalized =
            normalize_document(&reconciled, None, &ModelDefaultsTable::default(), &[]).unwrap();

        // Muse Ember 1.1 collapses into ONE canonical meta/muse-ember-1.1 Model,
        // with TWO cleanly separated Offerings: one `free` tier (`free_tier: true`)
        // and one `subscription` tier (`free_tier` absent — never tainted as Free!).
        let muse_models: Vec<&Value> = normalized["models"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["model_id"] == "muse-ember-1.1")
            .collect();
        assert_eq!(muse_models.len(), 1);
        assert_eq!(muse_models[0]["creator_id"], "meta");
        assert_eq!(muse_models[0]["display_name"], "Muse Ember 1.1");
        assert_eq!(muse_models[0]["registration_state"], "pending_metadata");

        let muse_offerings: Vec<&Value> = normalized["offerings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|o| o["model"]["model_id"] == "muse-ember-1.1")
            .collect();
        assert_eq!(muse_offerings.len(), 2);
        let free_off = muse_offerings
            .iter()
            .find(|o| o["service_tier"] == "free")
            .expect("free offering");
        let sub_off = muse_offerings
            .iter()
            .find(|o| o["service_tier"] == "subscription")
            .expect("subscription offering");
        assert_eq!(free_off["free_tier"], true);
        assert!(sub_off.get("free_tier").is_none());

        // DeepSeek V4.1 Flash also keeps paid/subscription separate from free AND
        // preserves `"thinking"` capability from its bound official Model!
        let ds_offerings: Vec<&Value> = normalized["offerings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|o| o["model"]["model_id"] == "deepseek-v4.1-flash")
            .collect();
        assert_eq!(ds_offerings.len(), 2);
        for ds_off in &ds_offerings {
            let caps: Vec<&str> = ds_off["capabilities"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .collect();
            assert!(
                caps.contains(&"thinking"),
                "expected thinking on CLI offering: {caps:?}"
            );
        }

        let authority = CompiledAuthority::from_normalized(normalized.clone()).unwrap();
        let sel = authority
            .resolve_compatible_model("opencode/muse-ember-1.1-free", "", "")
            .unwrap();
        let out = compile_candidates(
            &authority,
            &sel,
            &CompileOptions {
                required_capabilities: vec!["text".into()],
                required_context: 1,
                required_protocols: vec!["openai".into(), "local_cli".into()],
                ..CompileOptions::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(out.candidates.len(), 2);
        // Free deployment ranks ahead of Go CLI deployment.
        assert_eq!(
            out.candidates[0].deployment["wire_model_id"],
            "opencode/muse-ember-1.1-free"
        );
        assert_eq!(out.candidates[0].deployment["free_tier"], true);
        assert_eq!(out.candidates[0].connection["protocol"], "local_cli");
    }

    #[test]
    fn folds_antigravity_effort_variants_and_exposes_reasoning_depths() {
        let mut base = empty_document(1);
        base["creators"] = json!([{"creator_id": "anthropic", "name": "Anthropic"}]);
        base["models"] = json!([{
            "creator_id": "anthropic",
            "model_id": "claude-opus-5-5",
            "display_name": "Claude Opus 5.5",
            "capabilities": ["text", "vision", "thinking"],
            "context_window": 1_000_000,
            "quality_rank": 1
        }]);

        let input = CliCatalogInput {
            runtime: "acp".into(),
            subscription: "antigravity".into(),
            label: "Antigravity (CLI)".into(),
            brand: "antigravity".into(),
            models: vec![
                CliCatalogModel {
                    wire_model_id: "gemini-4-neon-low".into(),
                    display_name: "Gemini 4 Neon (Low)".into(),
                    free: false,
                },
                CliCatalogModel {
                    wire_model_id: "gemini-4-neon-medium".into(),
                    display_name: "Gemini 4 Neon (Medium)".into(),
                    free: false,
                },
                CliCatalogModel {
                    wire_model_id: "gemini-4-neon-high".into(),
                    display_name: "Gemini 4 Neon (High)".into(),
                    free: false,
                },
                CliCatalogModel {
                    wire_model_id: "gemini-4-neon-xhigh".into(),
                    display_name: "Gemini 4 Neon (XHigh)".into(),
                    free: false,
                },
                CliCatalogModel {
                    wire_model_id: "claude-opus-5-5-low".into(),
                    display_name: "Claude Opus 5.5 (Low)".into(),
                    free: false,
                },
                CliCatalogModel {
                    wire_model_id: "claude-opus-5-5-high".into(),
                    display_name: "Claude Opus 5.5 (High)".into(),
                    free: false,
                },
            ],
        };

        let reconciled = reconcile_local_cli_catalog(&base, &input);
        let normalized =
            normalize_document(&reconciled, None, &ModelDefaultsTable::default(), &[]).unwrap();

        // Only 2 offerings: google/gemini-4-neon and anthropic/claude-opus-5-5.
        assert_eq!(normalized["offerings"].as_array().unwrap().len(), 2);
        assert_eq!(normalized["deployments"].as_array().unwrap().len(), 2);

        let neon_dep = normalized["deployments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["wire_model_id"] == "gemini-4-neon-high")
            .unwrap();
        assert_eq!(
            resolve_local_cli_wire_model(neon_dep, Some("xhigh")),
            "gemini-4-neon-xhigh"
        );
        assert_eq!(
            resolve_local_cli_wire_model(neon_dep, Some("max")),
            "gemini-4-neon-xhigh"
        );
        assert_eq!(
            resolve_local_cli_wire_model(neon_dep, Some("off")),
            "gemini-4-neon-low"
        );
        assert_eq!(
            resolve_local_cli_wire_model(neon_dep, Some("default")),
            "gemini-4-neon-high"
        );

        let (rows, _) = reasoning_controls(
            &normalized,
            &ModelDefaultsTable::default(),
            &[],
            &BTreeSet::new(),
            false,
            0.0,
        )
        .unwrap();
        let neon_auto = rows
            .iter()
            .find(|r| r["model_id"] == "gemini-4-neon" && r["provider_id"] == "")
            .unwrap();
        assert_eq!(neon_auto["availability"], "available");
        assert_eq!(neon_auto["support"], "supported");
        assert_eq!(
            neon_auto["depths"],
            json!(["default", "low", "medium", "high", "xhigh"])
        );
    }

    #[test]
    fn non_opencode_cli_free_flags_are_never_promoted_to_free_supply() {
        let mut base = empty_document(1);
        base["creators"] = json!([{"creator_id": "google", "name": "Google"}]);
        base["models"] = json!([{
            "creator_id": "google",
            "model_id": "gemini-4-neon",
            "display_name": "Gemini 4 Neon",
            "capabilities": ["text", "thinking"],
            "context_window": 1_000_000,
            "quality_rank": 1
        }]);
        let input = CliCatalogInput {
            runtime: "acp".into(),
            subscription: "antigravity".into(),
            label: "Antigravity (CLI)".into(),
            brand: "antigravity".into(),
            models: vec![CliCatalogModel {
                wire_model_id: "gemini-4-neon-high".into(),
                display_name: "Gemini 4 Neon (High)".into(),
                // Even a mislabeled cached row must never become free supply
                // outside OpenCode's authoritative catalog.
                free: true,
            }],
        };
        let reconciled = reconcile_local_cli_catalog(&base, &input);
        let normalized =
            normalize_document(&reconciled, None, &ModelDefaultsTable::default(), &[]).unwrap();
        let offering = normalized["offerings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["model"]["model_id"] == "gemini-4-neon")
            .expect("antigravity offering");
        assert_eq!(offering["service_tier"], "subscription");
        assert!(
            offering.get("free_tier").is_none(),
            "Antigravity must not be promoted to free_tier: {offering}"
        );
        let deployment = normalized["deployments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["wire_model_id"] == "gemini-4-neon-high")
            .expect("antigravity deployment");
        assert!(deployment.get("free_tier").is_none());
    }

    #[test]
    fn auto_provider_prefers_native_http_over_local_cli_and_uses_cli_when_sole_route() {
        let mut base = empty_document(1);
        base["creators"] = json!([{"creator_id": "deepseek", "name": "DeepSeek"}]);
        base["models"] = json!([{
            "creator_id": "deepseek",
            "model_id": "deepseek-v4.1-flash",
            "display_name": "DeepSeek V4.1 Flash",
            "capabilities": ["text", "thinking"],
            "context_window": 1_000_000,
            "quality_rank": 1,
            "inference_profile": {
                "reasoning": {
                    "support": "supported",
                    "wire_format": "reasoning_effort",
                    "can_disable": false,
                    "supported_efforts": ["low", "high"],
                    "default_effort": "high"
                }
            }
        }]);
        base["providers"] = json!([{
            "provider_id": "deepseek_api",
            "name": "DeepSeek API",
            "scope": "public"
        }]);
        base["provider_accesses"] = json!([{
            "provider_access_id": "pa_ds",
            "provider_id": "deepseek_api",
            "enabled": true,
            "quota_policy": {}
        }]);
        base["connections"] = json!([{
            "connection_id": "conn_ds",
            "provider_access_id": "pa_ds",
            "base_url": "https://api.deepseek.com/v1",
            "protocol": "openai",
            "enabled": true,
            "priority": 100,
            "extra_headers": {}
        }]);
        base["credentials"] = json!([{
            "credential_id": "cred_ds",
            "provider_access_id": "pa_ds",
            "kind": "api_key",
            "secret_reference": "sec_ds",
            "key_hint": "sk-...1",
            "enabled": true,
            "authorization": {
                "connection_ids": ["conn_ds"],
                "models": [{"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash"}]
            },
            "quota_policy": {}
        }]);
        base["offerings"] = json!([{
            "offering_id": "off_ds",
            "provider_access_id": "pa_ds",
            "identity_state": "confirmed",
            "model": {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash"},
            "enabled": true,
            "capabilities": ["text", "thinking"],
            "context_window": 1_000_000,
            "priority": 200
        }]);
        base["deployments"] = json!([{
            "deployment_id": "dep_ds",
            "offering_id": "off_ds",
            "connection_id": "conn_ds",
            "wire_model_id": "deepseek-v4.1-flash",
            "identity_confidence": "high",
            "probe_status": "passed",
            "priority": 100
        }]);

        let input = CliCatalogInput {
            runtime: "opencode_acp".into(),
            subscription: "opencode".into(),
            label: "OpenCode (CLI)".into(),
            brand: "opencode".into(),
            models: vec![
                CliCatalogModel {
                    wire_model_id: "opencode/deepseek-v4.1-flash-free".into(),
                    display_name: "OpenCode / DeepSeek V4.1 Flash Free".into(),
                    free: true,
                },
                CliCatalogModel {
                    wire_model_id: "opencode/muse-ember-1.1-free".into(),
                    display_name: "OpenCode / Muse Ember 1.1 Free".into(),
                    free: true,
                },
            ],
        };
        let doc = normalize_document(
            &reconcile_local_cli_catalog(&base, &input),
            None,
            &ModelDefaultsTable::default(),
            &[],
        )
        .unwrap();
        let authority = CompiledAuthority::from_normalized(doc.clone()).unwrap();
        let opts = CompileOptions {
            required_capabilities: vec!["text".into()],
            required_context: 1,
            required_protocols: vec!["openai".into(), "local_cli".into()],
            ..CompileOptions::default()
        };

        // 1. Auto mode prefers native HTTP even when HTTP offering priority is lower (200 > 100).
        let auto_ds = authority
            .resolve_compatible_model("deepseek-v4.1-flash", "", "")
            .unwrap();
        let out_auto = compile_candidates(&authority, &auto_ds, &opts, None).unwrap();
        assert_eq!(
            out_auto.candidates[0].provider["provider_id"],
            "deepseek_api"
        );
        assert_eq!(
            out_auto.candidates[1].provider["provider_id"],
            "local_cli:opencode"
        );

        // 2. Explicit CLI provider selection wins.
        let cli_ds = authority
            .resolve_compatible_model("deepseek-v4.1-flash", "", "local_cli:opencode")
            .unwrap();
        let out_cli = compile_candidates(&authority, &cli_ds, &opts, None).unwrap();
        assert_eq!(
            out_cli.candidates[0].provider["provider_id"],
            "local_cli:opencode"
        );

        // 3. CLI-only model (`muse-ember-1.1`) automatically selects local_cli in auto mode.
        let auto_muse = authority
            .resolve_compatible_model("muse-ember-1.1", "", "")
            .unwrap();
        let out_muse = compile_candidates(&authority, &auto_muse, &opts, None).unwrap();
        assert_eq!(
            out_muse.candidates[0].provider["provider_id"],
            "local_cli:opencode"
        );

        // 4. Auto reasoning_controls for DeepSeek keeps native HTTP depths (`low`, `high`)
        //    instead of getting degraded by CLI's unknown reasoning profile!
        let (rows, _) = reasoning_controls(
            &doc,
            &ModelDefaultsTable::default(),
            &[],
            &BTreeSet::new(),
            false,
            0.0,
        )
        .unwrap();
        let ds_auto = rows
            .iter()
            .find(|r| r["model_id"] == "deepseek-v4.1-flash" && r["provider_id"] == "")
            .unwrap();
        assert_eq!(ds_auto["support"], "supported");
        assert_eq!(ds_auto["depths"], json!(["default", "low", "high"]));
    }

    #[test]
    fn pending_metadata_and_pending_identity_are_callable_while_disabled_is_blocked() {
        let mut base = empty_document(1);
        base["creators"] = json!([{"creator_id": "acme", "name": "Acme"}]);
        base["models"] = json!([
            {
                "creator_id": "acme",
                "model_id": "draft-alpha",
                "display_name": "Draft Alpha",
                "capabilities": ["text"],
                "context_window": 128_000,
                "quality_rank": 0.5,
                "registration_state": "pending_metadata"
            },
            {
                "creator_id": "acme",
                "model_id": "retired-beta",
                "display_name": "Retired Beta",
                "capabilities": ["text"],
                "context_window": 128_000,
                "quality_rank": 0.5,
                "registration_state": "disabled"
            }
        ]);
        base["providers"] = json!([{
            "provider_id": "acme_custom",
            "name": "Acme Custom",
            "scope": "public"
        }]);
        base["provider_accesses"] = json!([{
            "provider_access_id": "pa_acme",
            "provider_id": "acme_custom",
            "enabled": true,
            "quota_policy": {}
        }]);
        base["connections"] = json!([{
            "connection_id": "conn_acme",
            "provider_access_id": "pa_acme",
            "base_url": "https://api.acme.example/v1",
            "protocol": "openai",
            "enabled": true,
            "priority": 100,
            "extra_headers": {}
        }]);
        base["credentials"] = json!([{
            "credential_id": "cred_acme",
            "provider_access_id": "pa_acme",
            "kind": "api_key",
            "secret_reference": "sec_acme",
            "key_hint": "sk-...a",
            "enabled": true,
            "authorization": {
                "connection_ids": ["conn_acme"],
                "models": [
                    {"creator_id": "acme", "model_id": "draft-alpha"},
                    {"creator_id": "acme", "model_id": "retired-beta"}
                ],
                "offering_ids": ["off_pending_allowed"]
            },
            "quota_policy": {}
        }]);
        base["offerings"] = json!([
            {
                "offering_id": "off_draft",
                "provider_access_id": "pa_acme",
                "identity_state": "confirmed",
                "model": {"creator_id": "acme", "model_id": "draft-alpha"},
                "enabled": true,
                "capabilities": ["text"],
                "context_window": 128_000,
                "priority": 100
            },
            {
                "offering_id": "off_disabled",
                "provider_access_id": "pa_acme",
                "identity_state": "confirmed",
                "model": {"creator_id": "acme", "model_id": "retired-beta"},
                "enabled": true,
                "capabilities": ["text"],
                "context_window": 128_000,
                "priority": 100
            },
            {
                "offering_id": "off_pending_allowed",
                "provider_access_id": "pa_acme",
                "identity_state": "pending_identity",
                "pending_model_id": "custom/unregistered-v1",
                "enabled": true,
                "capabilities": ["text"],
                "context_window": 128_000,
                "priority": 100
            },
            {
                "offering_id": "off_pending_denied",
                "provider_access_id": "pa_acme",
                "identity_state": "pending_identity",
                "pending_model_id": "custom/unregistered-denied",
                "enabled": true,
                "capabilities": ["text"],
                "context_window": 128_000,
                "priority": 100
            }
        ]);
        base["deployments"] = json!([
            {
                "deployment_id": "dep_draft",
                "offering_id": "off_draft",
                "connection_id": "conn_acme",
                "wire_model_id": "draft-alpha",
                "identity_confidence": "medium",
                "probe_status": "unprobed",
                "priority": 100
            },
            {
                "deployment_id": "dep_disabled",
                "offering_id": "off_disabled",
                "connection_id": "conn_acme",
                "wire_model_id": "retired-beta",
                "identity_confidence": "high",
                "probe_status": "passed",
                "priority": 100
            },
            {
                "deployment_id": "dep_pending_allowed",
                "offering_id": "off_pending_allowed",
                "connection_id": "conn_acme",
                "wire_model_id": "custom/unregistered-v1",
                "identity_confidence": "pending",
                "probe_status": "unprobed",
                "priority": 100
            },
            {
                "deployment_id": "dep_pending_denied",
                "offering_id": "off_pending_denied",
                "connection_id": "conn_acme",
                "wire_model_id": "custom/unregistered-denied",
                "identity_confidence": "pending",
                "probe_status": "unprobed",
                "priority": 100
            }
        ]);

        let doc = normalize_document(&base, None, &ModelDefaultsTable::default(), &[]).unwrap();
        let authority = CompiledAuthority::from_normalized(doc).unwrap();
        let opts = CompileOptions {
            required_capabilities: vec!["text".into()],
            required_context: 1,
            required_protocols: vec!["openai".into()],
            ..CompileOptions::default()
        };

        // 1. pending_metadata model is callable.
        let draft_sel = authority
            .resolve_compatible_model("draft-alpha", "acme", "")
            .unwrap();
        let draft_out = compile_candidates(&authority, &draft_sel, &opts, None).unwrap();
        assert_eq!(draft_out.candidates.len(), 1);
        assert_eq!(
            draft_out.candidates[0].deployment["wire_model_id"],
            "draft-alpha"
        );

        // 2. disabled model is rejected with model_disabled.
        let disabled_sel = authority
            .resolve_compatible_model("retired-beta", "acme", "")
            .unwrap();
        let disabled_out = compile_candidates(&authority, &disabled_sel, &opts, None).unwrap();
        assert!(disabled_out.candidates.is_empty());
        assert!(
            disabled_out.rejections.contains_key("model_disabled"),
            "expected model_disabled rejection, got {:?}",
            disabled_out.rejections
        );

        // 3. pending_identity offering listed in offering_ids is callable.
        let allowed_sel = authority
            .resolve_compatible_model("custom/unregistered-v1", "", "")
            .unwrap();
        let allowed_out = compile_candidates(&authority, &allowed_sel, &opts, None).unwrap();
        assert_eq!(allowed_out.candidates.len(), 1);
        assert_eq!(
            allowed_out.candidates[0].deployment["wire_model_id"],
            "custom/unregistered-v1"
        );

        // 4. pending_identity offering omitted from non-empty offering_ids is rejected.
        let denied_sel = authority
            .resolve_compatible_model("custom/unregistered-denied", "", "")
            .unwrap();
        let denied_out = compile_candidates(&authority, &denied_sel, &opts, None).unwrap();
        assert!(denied_out.candidates.is_empty());
    }

    #[test]
    fn opencode_go_and_local_cli_opencode_converge_without_split_brain_or_free_tainting() {
        let mut base = empty_document(1);
        base["creators"] = json!([
            {"creator_id": "deepseek", "name": "DeepSeek"},
            {"creator_id": "meta", "name": "Meta"}
        ]);
        base["models"] = json!([
            {
                "creator_id": "deepseek",
                "model_id": "deepseek-v4.1-flash-1017",
                "display_name": "DeepSeek V4.1 Flash",
                "capabilities": ["text", "thinking"],
                "context_window": 1_048_576,
                "quality_rank": 92.0
            },
            {
                "creator_id": "meta",
                "model_id": "muse-ember-1.1",
                "display_name": "Muse Ember 1.1",
                "capabilities": ["text"],
                "context_window": 1_048_576,
                "quality_rank": 85.0,
                "inference_profile": {
                    "reasoning": {
                        "support": "supported",
                        "wire_format": "reasoning_effort",
                        "can_disable": true,
                        "supported_efforts": ["low", "high"],
                        "default_effort": "high"
                    }
                }
            }
        ]);
        base["providers"] = json!([{
            "provider_id": "opencode_go",
            "name": "OpenCode Go",
            "scope": "public",
            "brand": "opencode"
        }]);
        base["provider_accesses"] = json!([{
            "provider_access_id": "pa_ocgo",
            "provider_id": "opencode_go",
            "enabled": true,
            "quota_policy": {}
        }]);
        base["connections"] = json!([{
            "connection_id": "conn_ocgo",
            "provider_access_id": "pa_ocgo",
            "base_url": "https://opencode.ai/zen/go/v1",
            "protocol": "openai",
            "enabled": true,
            "priority": 100,
            "extra_headers": {}
        }]);
        base["credentials"] = json!([{
            "credential_id": "cred_ocgo",
            "provider_access_id": "pa_ocgo",
            "kind": "api_key",
            "secret_reference": "sec_ocgo",
            "key_hint": "sk-...g",
            "enabled": true,
            "authorization": {
                "connection_ids": ["conn_ocgo"],
                "models": [
                    {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1017"},
                    {"creator_id": "meta", "model_id": "muse-ember-1.1"}
                ]
            },
            "quota_policy": {}
        }]);
        base["offerings"] = json!([
            {
                "offering_id": "off_ocgo_ds",
                "provider_access_id": "pa_ocgo",
                "identity_state": "confirmed",
                "model": {"creator_id": "deepseek", "model_id": "deepseek-v4.1-flash-1017"},
                "enabled": true,
                "service_tier": "subscription",
                "capabilities": ["text", "thinking"],
                "context_window": 1_048_576,
                "priority": 100
            },
            {
                "offering_id": "off_ocgo_muse",
                "provider_access_id": "pa_ocgo",
                "identity_state": "confirmed",
                "model": {"creator_id": "meta", "model_id": "muse-ember-1.1"},
                "enabled": true,
                "service_tier": "subscription",
                "capabilities": ["text", "thinking"],
                "context_window": 1_048_576,
                "priority": 100
            }
        ]);
        base["deployments"] = json!([
            {
                "deployment_id": "dep_ocgo_ds",
                "offering_id": "off_ocgo_ds",
                "connection_id": "conn_ocgo",
                "wire_model_id": "deepseek-v4.1-flash",
                "identity_confidence": "high",
                "probe_status": "passed",
                "priority": 100
            },
            {
                "deployment_id": "dep_ocgo_muse",
                "offering_id": "off_ocgo_muse",
                "connection_id": "conn_ocgo",
                "wire_model_id": "muse-ember-1.1",
                "identity_confidence": "high",
                "probe_status": "passed",
                "priority": 100
            }
        ]);

        let input = CliCatalogInput {
            runtime: "opencode_acp".into(),
            subscription: "opencode".into(),
            label: "OpenCode (CLI)".into(),
            brand: "opencode".into(),
            models: vec![
                CliCatalogModel {
                    wire_model_id: "opencode-go/deepseek-v4.1-flash".into(),
                    display_name: "OpenCode Go / DeepSeek V4.1 Flash".into(),
                    free: false,
                },
                CliCatalogModel {
                    wire_model_id: "opencode/deepseek-v4.1-flash-free".into(),
                    display_name: "OpenCode / DeepSeek V4.1 Flash Free".into(),
                    free: true,
                },
                CliCatalogModel {
                    wire_model_id: "opencode-go/muse-ember-1.1".into(),
                    display_name: "OpenCode Go / Muse Ember 1.1".into(),
                    free: false,
                },
                CliCatalogModel {
                    wire_model_id: "opencode/muse-ember-1.1-free".into(),
                    display_name: "OpenCode / Muse Ember 1.1 Free".into(),
                    free: true,
                },
            ],
        };

        let reconciled = reconcile_local_cli_catalog(&base, &input);
        let normalized =
            normalize_document(&reconciled, None, &ModelDefaultsTable::default(), &[]).unwrap();

        // 1. ZERO split-brain: DeepSeek stays ONE canonical model row bound by BOTH
        //    `opencode_go` and `local_cli:opencode`.
        let ds_models: Vec<&Value> = normalized["models"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["creator_id"] == "deepseek")
            .collect();
        assert_eq!(ds_models.len(), 1);
        assert_eq!(ds_models[0]["model_id"], "deepseek-v4.1-flash-1017");

        // 2. Capability consistency: `meta::muse-ember-1.1` automatically gains `"thinking"`
        //    in `normalize_document` AND both CLI offerings carry `"thinking"`.
        let muse_model = normalized["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["model_id"] == "muse-ember-1.1")
            .unwrap();
        let muse_caps: Vec<&str> = muse_model["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(muse_caps.contains(&"thinking"), "muse caps: {muse_caps:?}");

        // 3. ZERO free-tier tainting: `local_cli:opencode` separates paid/subscription
        //    and free channels into distinct Offerings for each model.
        let cli_ds_offs: Vec<&Value> = normalized["offerings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|o| {
                o["provider_access_id"] == "pa_local_cli_opencode"
                    && o["model"]["model_id"] == "deepseek-v4.1-flash-1017"
            })
            .collect();
        assert_eq!(cli_ds_offs.len(), 2);
        assert!(cli_ds_offs
            .iter()
            .any(|o| o["service_tier"] == "free" && o["free_tier"] == true));
        assert!(cli_ds_offs
            .iter()
            .any(|o| o["service_tier"] == "subscription" && o.get("free_tier").is_none()));

        // 4. Contradictory `service_tier: "paid"` + `free_tier: true` is rejected by domain validation.
        let mut conflicting = normalized.clone();
        conflicting["offerings"][0]["service_tier"] = json!("paid");
        conflicting["offerings"][0]["free_tier"] = json!(true);
        let err = normalize_document(&conflicting, None, &ModelDefaultsTable::default(), &[])
            .unwrap_err();
        assert_eq!(err.kind, "service_tier_conflict");

        // 5. Undated canonical model beats 4-digit MMDD dated snapshot (`1017`) during alias merge.
        let mut alias_doc = empty_document(1);
        alias_doc["creators"] = json!([{"creator_id": "deepseek", "name": "DeepSeek"}]);
        alias_doc["models"] = json!([
            {
                "creator_id": "deepseek",
                "model_id": "deepseek-v4.1-flash-1017",
                "display_name": "DeepSeek V4.1 Flash",
                "capabilities": ["text", "thinking"],
                "context_window": 1_048_576,
                "quality_rank": 90.0
            },
            {
                "creator_id": "deepseek",
                "model_id": "deepseek-v4.1-flash",
                "display_name": "DeepSeek V4.1 Flash",
                "capabilities": ["text", "thinking"],
                "context_window": 1_048_576,
                "quality_rank": 90.0
            }
        ]);
        let merged =
            normalize_document(&alias_doc, None, &ModelDefaultsTable::default(), &[]).unwrap();
        assert_eq!(merged["models"].as_array().unwrap().len(), 1);
        assert_eq!(merged["models"][0]["model_id"], "deepseek-v4.1-flash");
    }
}
