//! Core LLMDispatcher planning, logical model indexing, benchmark seeding,
//! slot selection/ranking/rotation/fast-tier/sticky-affinity, cooldown & hold
//! analysis, Responses state-binding, and diagnostics.
//!
//! Pure-Rust authority for `lib/llm_dispatch/dispatcher.py`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::{alias_group_for, is_chat_compatible, DISPATCHER_NON_CHAT_CAPS};
use crate::contention::{
    armed_gates, entries_to_map, expire_gates, is_rejecting, map_to_entries, rejecting_credentials,
    rejecting_past_window, ContentionConfig, ContentionStore, GateEntry, GateKey, GateState,
};

// ── Logical Model Index ──

/// Build `{name: logical_model_id}` and conflict warnings from `(model_id, names)`.
pub fn build_logical_index(entry_groups: &[(String, Vec<String>)]) -> Value {
    let mut index: BTreeMap<String, String> = BTreeMap::new();
    let direct: BTreeSet<String> = entry_groups
        .iter()
        .filter(|(mid, _)| !mid.is_empty())
        .map(|(mid, _)| mid.clone())
        .collect();
    for (mid, _) in entry_groups {
        if !mid.is_empty() {
            index.insert(mid.clone(), mid.clone());
        }
    }
    let mut claimed_by: HashMap<String, String> = HashMap::new();
    let mut conflicts: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (model_id, names) in entry_groups {
        for name in names {
            if name.is_empty() || name == model_id {
                continue;
            }
            if direct.contains(name) {
                let entry = conflicts.entry(name.clone()).or_default();
                entry.insert(name.clone());
                entry.insert(model_id.clone());
                continue;
            }
            if let Some(prior) = claimed_by.get(name) {
                if prior != model_id {
                    let entry = conflicts.entry(name.clone()).or_default();
                    entry.insert(prior.clone());
                    entry.insert(model_id.clone());
                    continue;
                }
            }
            claimed_by.insert(name.clone(), model_id.clone());
            index.insert(name.clone(), model_id.clone());
        }
    }
    let conflict_rows: Vec<Value> = conflicts
        .into_iter()
        .map(|(name, claimants)| {
            json!({
                "name": name,
                "claimants": claimants.into_iter().collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({
        "index": index,
        "conflicts": conflict_rows,
    })
}

pub fn route_logical(
    model: &str,
    logical_index: &BTreeMap<String, String>,
    direct_models: &BTreeSet<String>,
) -> Option<String> {
    if model.is_empty() {
        return None;
    }
    if let Some(hit) = logical_index.get(model) {
        if !hit.is_empty() {
            return Some(hit.clone());
        }
    }
    if direct_models.contains(model) {
        return Some(model.to_owned());
    }
    if let Some(group) = alias_group_for(model) {
        let configured: Vec<&str> = group
            .iter()
            .copied()
            .filter(|m| direct_models.contains(*m))
            .collect();
        if configured.len() == 1 {
            return Some(configured[0].to_owned());
        }
    }
    None
}

pub fn slot_matches_prefer(
    slot_model: &str,
    slot_logical_model: &str,
    prefer_model: &str,
    resolved_logical: Option<&str>,
) -> bool {
    match resolved_logical {
        Some(logical) => slot_logical_model == logical,
        None => slot_model == prefer_model || slot_logical_model == prefer_model,
    }
}

// ── Benchmark Seeding ──

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BenchmarkSlotInput {
    pub index: usize,
    pub key_name: String,
    pub api_key: String,
    pub model: String,
}

pub fn plan_benchmark_updates(slots: &[BenchmarkSlotInput], data: &Value) -> Value {
    let Some(models_data) = data.get("models").and_then(Value::as_object) else {
        return json!({"updates": [], "dead_indices": [], "updated": 0});
    };
    let mut bench_label_to_ours: Vec<(String, String)> = Vec::new();
    if let Some(bench_keys) = data.get("keys").and_then(Value::as_object) {
        for (bench_label, suffix_val) in bench_keys {
            let suffix = suffix_val.as_str().unwrap_or("").trim_start_matches('.');
            for slot in slots {
                if slot.api_key.ends_with(suffix) {
                    bench_label_to_ours.push((bench_label.clone(), slot.key_name.clone()));
                    break;
                }
            }
        }
    }

    let mut updates = Vec::new();
    let mut dead_indices = Vec::new();

    for slot in slots {
        let entry_key = format!("{}:{}", slot.key_name, slot.model);
        let mut entry = models_data.get(&entry_key);
        if entry.is_none() {
            for (bench_label, our_name) in &bench_label_to_ours {
                if our_name == &slot.key_name {
                    let alt_key = format!("{bench_label}:{}", slot.model);
                    if let Some(found) = models_data.get(&alt_key) {
                        entry = Some(found);
                        break;
                    }
                }
            }
        }
        let Some(entry) = entry else {
            continue;
        };

        if let Some(probe) = entry.get("probe").and_then(Value::as_object) {
            if probe.get("alive").and_then(Value::as_bool) == Some(false) {
                let err = probe
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_lowercase();
                if err.contains("invalid model")
                    || (err.contains("http 400") && !err.contains("rate"))
                {
                    dead_indices.push(slot.index);
                    continue;
                }
            }
        }

        let mut rpm_ceiling: Option<f64> = None;
        if let Some(rpm_val) = entry
            .get("rpm")
            .and_then(|r| r.get("rpm_effective"))
            .and_then(Value::as_f64)
        {
            if rpm_val <= 0.0 {
                dead_indices.push(slot.index);
                continue;
            }
            rpm_ceiling = Some(rpm_val);
        }

        let speed = entry.get("speed").and_then(Value::as_object);
        let lat = entry.get("latency").and_then(Value::as_object);
        let ttft_ema = speed
            .and_then(|s| s.get("avg_ttft_ms"))
            .and_then(Value::as_f64);
        let latency_ema = if let Some(l) = lat
            .and_then(|l| l.get("avg_latency_ms"))
            .and_then(Value::as_f64)
        {
            Some(l)
        } else if let Some(avg_ttft) = ttft_ema {
            let tps = speed
                .and_then(|s| s.get("avg_tokens_per_sec"))
                .and_then(Value::as_f64)
                .unwrap_or(30.0);
            let avg_tokens = speed
                .and_then(|s| s.get("avg_total_tokens"))
                .and_then(Value::as_f64)
                .unwrap_or(100.0);
            Some(avg_ttft + (avg_tokens / tps.max(1.0)) * 1000.0)
        } else {
            None
        };

        let vision_ok = entry
            .get("vision")
            .and_then(|v| v.get("vision_ok"))
            .and_then(Value::as_bool);

        updates.push(json!({
            "index": slot.index,
            "rpm_ceiling": rpm_ceiling,
            "ttft_ema": ttft_ema,
            "latency_ema": latency_ema,
            "vision_ok": vision_ok,
        }));
    }

    let updated = updates.len();
    json!({
        "updates": updates,
        "dead_indices": dead_indices,
        "updated": updated,
    })
}

// ── Core Slot Selection Engine ──

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CandidateSlotView {
    pub index: usize,
    pub key_name: String,
    pub model: String,
    pub logical_model: String,
    pub provider_id: String,
    #[serde(default)]
    pub routing_provider_id: String,
    pub quota_lane: (String, String, String),
    pub affinity_key: String,
    pub capabilities: Vec<String>,
    pub is_available: bool,
    pub quota_blocked: bool,
    pub key_admitted: bool,
    /// Pre-evaluated score (`None` represents `+inf` / cooling, since JSON lacks `Infinity`).
    pub score: Option<f64>,
    #[serde(default = "default_route_rank")]
    pub route_rank: i64,
    #[serde(default)]
    pub pacing_delay: f64,
    #[serde(default)]
    pub cooldown_until: f64,
    #[serde(default)]
    pub cooldown_reason: String,
    #[serde(default)]
    pub provider_retry_at: f64,
    #[serde(default)]
    pub route_deployment_id: String,
    #[serde(default)]
    pub protocol: String,
}

fn default_route_rank() -> i64 {
    -1
}

impl CandidateSlotView {
    fn model_identity(&self) -> &str {
        if !self.logical_model.is_empty() {
            &self.logical_model
        } else {
            &self.model
        }
    }

    fn effective_score(&self) -> f64 {
        self.score.unwrap_or(f64::INFINITY)
    }

    fn is_cooling(&self) -> bool {
        self.score.is_none() || self.score.is_some_and(f64::is_infinite)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SpeedEvidenceEntry {
    pub fast: bool,
    #[serde(default)]
    pub intelligence: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SelectSlotRequest {
    pub scope: Vec<CandidateSlotView>,
    pub capability: String,
    #[serde(default)]
    pub prefer_model: Option<String>,
    #[serde(default)]
    pub exclude_models: Vec<String>,
    #[serde(default)]
    pub exclude_keys: Vec<String>,
    #[serde(default)]
    pub exclude_pairs: Vec<(String, String)>,
    #[serde(default)]
    pub strict_model: bool,
    #[serde(default)]
    pub pinned_provider: Option<String>,
    #[serde(default)]
    pub sticky_affinity: Option<String>,
    #[serde(default)]
    pub rotate_models: BTreeMap<String, i64>,
    #[serde(default)]
    pub avoided_appids: Option<Vec<(String, String)>>,
    #[serde(default)]
    pub speed_evidence: BTreeMap<String, SpeedEvidenceEntry>,
    #[serde(default)]
    pub logical_index: BTreeMap<String, String>,
    #[serde(default)]
    pub direct_models: BTreeSet<String>,
    #[serde(default)]
    pub contention_entries: Vec<GateEntry>,
    #[serde(default)]
    pub contention_config: ContentionConfig,
    pub selection_now: f64,
}

fn is_non_chat_cap(cap: &str) -> bool {
    DISPATCHER_NON_CHAT_CAPS.contains(&cap)
}

fn slot_selectable(
    slot: &CandidateSlotView,
    required: &str,
    ex_models: &HashSet<&str>,
    ex_keys: &HashSet<&str>,
    ex_pairs: &HashSet<(&str, &str)>,
    check_quota_block: bool,
) -> bool {
    if !slot.is_available || (check_quota_block && slot.quota_blocked) {
        return false;
    }
    if !slot.capabilities.iter().any(|c| c == required) {
        return false;
    }
    if ex_models.contains(slot.model.as_str()) {
        return false;
    }
    if ex_keys.contains(slot.key_name.as_str()) {
        return false;
    }
    if ex_pairs.contains(&(slot.key_name.as_str(), slot.model.as_str())) {
        return false;
    }
    is_non_chat_cap(required) || is_chat_compatible(&slot.capabilities)
}

fn off_credentials<'a>(
    pool: &[&'a CandidateSlotView],
    credentials: &BTreeSet<(String, String)>,
) -> Vec<&'a CandidateSlotView> {
    if credentials.is_empty() {
        return pool.to_vec();
    }
    let filtered: Vec<&CandidateSlotView> = pool
        .iter()
        .copied()
        .filter(|s| !credentials.contains(&(s.quota_lane.0.clone(), s.quota_lane.1.clone())))
        .collect();
    if filtered.is_empty() {
        pool.to_vec()
    } else {
        filtered
    }
}

fn earliest_contention_pool<'a>(
    slots: &[&'a CandidateSlotView],
    gates_map: &BTreeMap<GateKey, GateState>,
    now: f64,
) -> Vec<&'a CandidateSlotView> {
    if slots.len() < 2 {
        return slots.to_vec();
    }
    let delays: Vec<f64> = slots
        .iter()
        .map(|slot| {
            let mut d = slot.pacing_delay.max(0.0);
            for (_, st) in armed_gates(
                gates_map,
                &slot.quota_lane.0,
                &slot.quota_lane.1,
                &slot.quota_lane.2,
            ) {
                let gd = st.next_probe_at - now;
                if gd > d {
                    d = gd;
                }
            }
            d
        })
        .collect();
    let earliest = delays.iter().copied().fold(f64::INFINITY, f64::min);
    slots
        .iter()
        .copied()
        .zip(delays)
        .filter(|(_, d)| *d <= earliest + 1e-6)
        .map(|(s, _)| s)
        .collect()
}

fn sticky_in<'a>(
    pool: &[&'a CandidateSlotView],
    sticky_affinity: Option<&str>,
) -> Option<&'a CandidateSlotView> {
    let target = sticky_affinity.filter(|s| !s.is_empty())?;
    let on_key: Vec<&CandidateSlotView> = pool
        .iter()
        .copied()
        .filter(|s| s.affinity_key == target)
        .collect();
    if on_key.is_empty() {
        return None;
    }
    let best = on_key
        .into_iter()
        .min_by(|a, b| a.effective_score().total_cmp(&b.effective_score()))?;
    if !best.is_cooling() {
        Some(best)
    } else {
        None
    }
}

fn select_from_pool<'a>(
    initial_pool: &[&'a CandidateSlotView],
    gates_map: &BTreeMap<GateKey, GateState>,
    selection_now: f64,
    avoided_appids: Option<&BTreeSet<(String, String)>>,
    sticky_affinity: Option<&str>,
    pinned_provider: Option<&str>,
    cfg: &ContentionConfig,
) -> Option<&'a CandidateSlotView> {
    if initial_pool.is_empty() {
        return None;
    }
    let mut pool = initial_pool.to_vec();
    if let Some(avoided) = avoided_appids {
        let mut combined = avoided.clone();
        combined.extend(rejecting_credentials(gates_map));
        pool = off_credentials(&pool, &combined);
    }
    if let Some(warm) = sticky_in(&pool, sticky_affinity) {
        if !rejecting_past_window(
            gates_map,
            &warm.quota_lane.0,
            &warm.quota_lane.1,
            &warm.quota_lane.2,
            selection_now,
            cfg,
        ) && warm.pacing_delay < cfg.window_s
        {
            return Some(warm);
        }
    }
    pool = earliest_contention_pool(&pool, gates_map, selection_now);
    if let Some(warm) = sticky_in(&pool, sticky_affinity) {
        return Some(warm);
    }
    if pinned_provider.is_some_and(|p| !p.is_empty())
        && !pool.is_empty()
        && pool.iter().all(|s| s.route_rank >= 0)
    {
        let ready: Vec<&CandidateSlotView> =
            pool.iter().copied().filter(|s| !s.is_cooling()).collect();
        let active = if ready.is_empty() { &pool } else { &ready };
        return active.iter().copied().min_by_key(|s| s.route_rank);
    }
    pool.into_iter()
        .min_by(|a, b| a.effective_score().total_cmp(&b.effective_score()))
}

fn rotation_pool<'a>(
    candidates: &[&'a CandidateSlotView],
    rotate_models: &BTreeMap<String, i64>,
    gates_map: &BTreeMap<GateKey, GateState>,
) -> Vec<&'a CandidateSlotView> {
    let rej_creds = rejecting_credentials(gates_map);
    let fresh: Vec<&CandidateSlotView> = candidates
        .iter()
        .copied()
        .filter(|s| !rotate_models.contains_key(s.model_identity()))
        .collect();
    if fresh.is_empty() {
        let oldest = candidates
            .iter()
            .filter_map(|s| rotate_models.get(s.model_identity()).copied())
            .min()
            .unwrap_or(0);
        let oldest_slots: Vec<&CandidateSlotView> = candidates
            .iter()
            .copied()
            .filter(|s| rotate_models.get(s.model_identity()).copied() == Some(oldest))
            .collect();
        return off_credentials(&oldest_slots, &rej_creds);
    }
    let rejecting_models: HashSet<&str> = fresh
        .iter()
        .filter(|s| is_rejecting(gates_map, &s.quota_lane.0, &s.quota_lane.1, &s.quota_lane.2))
        .map(|s| s.model_identity())
        .collect();
    let clean: Vec<&CandidateSlotView> = fresh
        .iter()
        .copied()
        .filter(|s| !rejecting_models.contains(s.model_identity()))
        .collect();
    let base = if clean.is_empty() { &fresh } else { &clean };
    off_credentials(base, &rej_creds)
}

fn fast_preferred_pool<'a>(
    pool: &[&'a CandidateSlotView],
    speed_evidence: &BTreeMap<String, SpeedEvidenceEntry>,
    gates_map: &BTreeMap<GateKey, GateState>,
    now: f64,
) -> Vec<&'a CandidateSlotView> {
    if speed_evidence.is_empty() {
        return Vec::new();
    }
    let fast_slots: Vec<&CandidateSlotView> = pool
        .iter()
        .copied()
        .filter(|s| {
            speed_evidence
                .get(s.model_identity())
                .is_some_and(|ev| ev.fast)
                && !s.is_cooling()
        })
        .collect();
    if fast_slots.is_empty() {
        return Vec::new();
    }
    let soonest = earliest_contention_pool(&fast_slots, gates_map, now);
    let quality = |s: &CandidateSlotView| -> f64 {
        speed_evidence
            .get(s.model_identity())
            .and_then(|ev| ev.intelligence)
            .unwrap_or(f64::NEG_INFINITY)
    };
    let best = soonest
        .iter()
        .map(|s| quality(s))
        .fold(f64::NEG_INFINITY, f64::max);
    soonest.into_iter().filter(|s| quality(s) == best).collect()
}

fn select_slot_core(
    req: &SelectSlotRequest,
    gates_map: &mut BTreeMap<GateKey, GateState>,
) -> (Option<usize>, Vec<GateKey>) {
    let ex_models: HashSet<&str> = req.exclude_models.iter().map(String::as_str).collect();
    let ex_keys: HashSet<&str> = req.exclude_keys.iter().map(String::as_str).collect();
    let ex_pairs: HashSet<(&str, &str)> = req
        .exclude_pairs
        .iter()
        .map(|(k, m)| (k.as_str(), m.as_str()))
        .collect();

    let mut candidates: Vec<&CandidateSlotView> = req
        .scope
        .iter()
        .filter(|s| {
            slot_selectable(s, &req.capability, &ex_models, &ex_keys, &ex_pairs, true)
                && s.key_admitted
        })
        .collect();

    let has_pin = req
        .pinned_provider
        .as_deref()
        .is_some_and(|p| !p.is_empty());
    let has_prefer = req.prefer_model.as_deref().is_some_and(|p| !p.is_empty());

    if candidates.is_empty() {
        if has_pin || (req.strict_model && has_prefer) {
            return (None, Vec::new());
        }
        if req.capability != "text" {
            candidates = req
                .scope
                .iter()
                .filter(|s| {
                    slot_selectable(s, "text", &ex_models, &ex_keys, &ex_pairs, true)
                        && s.key_admitted
                })
                .collect();
        }
        if candidates.is_empty() {
            return (None, Vec::new());
        }
    }

    let cfg = &req.contention_config;
    let taken = std::mem::take(gates_map);
    let (next_map, opened_gates) = expire_gates(taken, req.selection_now, cfg);
    *gates_map = next_map;

    let avoided_set: Option<BTreeSet<(String, String)>> = req
        .avoided_appids
        .as_ref()
        .map(|v| v.iter().cloned().collect());
    let sticky_aff = req.sticky_affinity.as_deref().filter(|s| !s.is_empty());
    let pin_str = req.pinned_provider.as_deref().filter(|s| !s.is_empty());

    let chosen = if let Some(prefer) = req.prefer_model.as_deref().filter(|p| !p.is_empty()) {
        let resolved = route_logical(prefer, &req.logical_index, &req.direct_models);
        let preferred: Vec<&CandidateSlotView> = candidates
            .iter()
            .copied()
            .filter(|s| {
                slot_matches_prefer(&s.model, &s.logical_model, prefer, resolved.as_deref())
            })
            .collect();
        if !preferred.is_empty() {
            select_from_pool(
                &preferred,
                gates_map,
                req.selection_now,
                avoided_set.as_ref(),
                sticky_aff,
                pin_str,
                cfg,
            )
        } else if req.strict_model {
            None
        } else {
            select_from_pool(
                &candidates,
                gates_map,
                req.selection_now,
                avoided_set.as_ref(),
                sticky_aff,
                pin_str,
                cfg,
            )
        }
    } else {
        let pool = if has_pin || sticky_aff.is_some() {
            candidates
        } else {
            rotation_pool(&candidates, &req.rotate_models, gates_map)
        };
        let fast = if !req.speed_evidence.is_empty() {
            fast_preferred_pool(&pool, &req.speed_evidence, gates_map, req.selection_now)
        } else {
            Vec::new()
        };
        let effective = if fast.is_empty() { &pool } else { &fast };
        select_from_pool(
            effective,
            gates_map,
            req.selection_now,
            avoided_set.as_ref(),
            sticky_aff,
            pin_str,
            cfg,
        )
    };

    let chosen = chosen.filter(|c| !(req.strict_model && c.is_cooling()));
    (chosen.map(|c| c.index), opened_gates)
}

pub fn select_slot(req: &SelectSlotRequest) -> Value {
    let mut gates_map = entries_to_map(&req.contention_entries);
    let (chosen_idx, opened_gates) = select_slot_core(req, &mut gates_map);
    json!({
        "chosen_index": chosen_idx,
        "opened_gates": opened_gates,
        "contention_entries": map_to_entries(&gates_map),
    })
}

pub fn select_slot_with_store(req: &SelectSlotRequest, store: &mut ContentionStore) -> Value {
    let (chosen_idx, opened_gates) = select_slot_core(req, &mut store.gates);
    json!({
        "chosen_index": chosen_idx,
        "opened_gates": opened_gates,
    })
}

pub fn pick_top_n(
    scope: &[CandidateSlotView],
    n: usize,
    capability: &str,
    prefer_model: Option<&str>,
    exclude_models: &[String],
    logical_index: &BTreeMap<String, String>,
    direct_models: &BTreeSet<String>,
) -> Vec<usize> {
    let ex_models: HashSet<&str> = exclude_models.iter().map(String::as_str).collect();
    let mut candidates: Vec<&CandidateSlotView> = scope
        .iter()
        .filter(|s| {
            s.capabilities.iter().any(|c| c == capability)
                && !ex_models.contains(s.model.as_str())
                && s.is_available
                && !s.quota_blocked
                && s.key_admitted
        })
        .collect();
    if candidates.is_empty() {
        return Vec::new();
    }
    candidates.sort_by(|a, b| a.effective_score().total_cmp(&b.effective_score()));

    if let Some(prefer) = prefer_model.filter(|p| !p.is_empty()) {
        let resolved = route_logical(prefer, logical_index, direct_models);
        let mut result: Vec<usize> = candidates
            .iter()
            .filter(|s| {
                slot_matches_prefer(&s.model, &s.logical_model, prefer, resolved.as_deref())
            })
            .take(n)
            .map(|s| s.index)
            .collect();
        for s in &candidates {
            if result.len() >= n {
                break;
            }
            if !slot_matches_prefer(&s.model, &s.logical_model, prefer, resolved.as_deref()) {
                result.push(s.index);
            }
        }
        result
    } else {
        candidates.into_iter().take(n).map(|s| s.index).collect()
    }
}

#[allow(clippy::too_many_arguments)]
pub fn has_capable_slots(
    scope: &[CandidateSlotView],
    capability: &str,
    prefer_model: Option<&str>,
    exclude_models: &[String],
    exclude_keys: &[String],
    exclude_pairs: &[(String, String)],
    logical_index: &BTreeMap<String, String>,
    direct_models: &BTreeSet<String>,
) -> bool {
    let ex_models: HashSet<&str> = exclude_models.iter().map(String::as_str).collect();
    let ex_keys: HashSet<&str> = exclude_keys.iter().map(String::as_str).collect();
    let ex_pairs: HashSet<(&str, &str)> = exclude_pairs
        .iter()
        .map(|(k, m)| (k.as_str(), m.as_str()))
        .collect();
    let resolved = prefer_model
        .filter(|p| !p.is_empty())
        .and_then(|p| route_logical(p, logical_index, direct_models));

    scope.iter().any(|s| {
        s.capabilities.iter().any(|c| c == capability)
            && s.is_available
            && !ex_models.contains(s.model.as_str())
            && !ex_keys.contains(s.key_name.as_str())
            && !ex_pairs.contains(&(s.key_name.as_str(), s.model.as_str()))
            && is_chat_compatible(&s.capabilities)
            && prefer_model.filter(|p| !p.is_empty()).is_none_or(|p| {
                slot_matches_prefer(&s.model, &s.logical_model, p, resolved.as_deref())
            })
            && !s.quota_blocked
            && s.key_admitted
    })
}

pub fn responses_state_binding(
    scope: &[CandidateSlotView],
    origin_deployments: &[String],
    prefer_model: Option<&str>,
    logical_index: &BTreeMap<String, String>,
    direct_models: &BTreeSet<String>,
) -> Vec<(String, String)> {
    let origins: HashSet<&str> = origin_deployments.iter().map(String::as_str).collect();
    if origins.is_empty() {
        return Vec::new();
    }
    let resolved = prefer_model
        .filter(|p| !p.is_empty())
        .and_then(|p| route_logical(p, logical_index, direct_models));
    let matches_pref = |s: &CandidateSlotView| {
        prefer_model
            .filter(|p| !p.is_empty())
            .is_none_or(|p| slot_matches_prefer(&s.model, &s.logical_model, p, resolved.as_deref()))
    };
    let origin_in_scope = scope
        .iter()
        .any(|s| origins.contains(s.route_deployment_id.as_str()) && matches_pref(s));
    if !origin_in_scope {
        return Vec::new();
    }
    let mut pairs: BTreeSet<(String, String)> = BTreeSet::new();
    for s in scope {
        if s.protocol == "responses"
            && !origins.contains(s.route_deployment_id.as_str())
            && matches_pref(s)
        {
            pairs.insert((s.key_name.clone(), s.model.clone()));
        }
    }
    pairs.into_iter().collect()
}

pub fn cooling_cause_summary(
    scope: &[CandidateSlotView],
    capability: &str,
    exclude_models: &[String],
    exclude_keys: &[String],
    exclude_pairs: &[(String, String)],
    now: f64,
) -> Vec<String> {
    let ex_models: HashSet<&str> = exclude_models.iter().map(String::as_str).collect();
    let ex_keys: HashSet<&str> = exclude_keys.iter().map(String::as_str).collect();
    let ex_pairs: HashSet<(&str, &str)> = exclude_pairs
        .iter()
        .map(|(k, m)| (k.as_str(), m.as_str()))
        .collect();
    let mut causes = BTreeSet::new();
    for s in scope {
        if !s.capabilities.iter().any(|c| c == capability) {
            continue;
        }
        if ex_models.contains(s.model.as_str())
            || ex_keys.contains(s.key_name.as_str())
            || ex_pairs.contains(&(s.key_name.as_str(), s.model.as_str()))
        {
            continue;
        }
        if !is_chat_compatible(&s.capabilities) {
            continue;
        }
        if s.cooldown_until > now {
            let reason = if s.cooldown_reason.is_empty() {
                "error".to_owned()
            } else {
                s.cooldown_reason.clone()
            };
            causes.insert(reason);
        }
    }
    causes.into_iter().collect()
}

pub fn dominant_cooldown_cause(causes: &[String]) -> String {
    for preferred in ["quota", "contention", "rate_limit"] {
        if causes.iter().any(|c| c == preferred) {
            return preferred.to_owned();
        }
    }
    causes.first().cloned().unwrap_or_default()
}

#[allow(clippy::too_many_arguments)]
pub fn provider_hold(
    scope: &[CandidateSlotView],
    capability: &str,
    prefer_model: Option<&str>,
    exclude_models: &[String],
    exclude_keys: &[String],
    exclude_pairs: &[(String, String)],
    logical_index: &BTreeMap<String, String>,
    direct_models: &BTreeSet<String>,
    now: f64,
) -> Value {
    let ex_models: HashSet<&str> = exclude_models.iter().map(String::as_str).collect();
    let ex_keys: HashSet<&str> = exclude_keys.iter().map(String::as_str).collect();
    let ex_pairs: HashSet<(&str, &str)> = exclude_pairs
        .iter()
        .map(|(k, m)| (k.as_str(), m.as_str()))
        .collect();
    let resolved = prefer_model
        .filter(|p| !p.is_empty())
        .and_then(|p| route_logical(p, logical_index, direct_models));

    let mut best: Option<&CandidateSlotView> = None;
    for s in scope {
        if !s.capabilities.iter().any(|c| c == capability) {
            continue;
        }
        if ex_models.contains(s.model.as_str())
            || ex_keys.contains(s.key_name.as_str())
            || ex_pairs.contains(&(s.key_name.as_str(), s.model.as_str()))
        {
            continue;
        }
        if let Some(p) = prefer_model.filter(|p| !p.is_empty()) {
            if !slot_matches_prefer(&s.model, &s.logical_model, p, resolved.as_deref()) {
                continue;
            }
        }
        if !is_chat_compatible(&s.capabilities) {
            continue;
        }
        if s.cooldown_until <= now {
            continue;
        }
        if !(s.provider_retry_at > now && (s.provider_retry_at - s.cooldown_until).abs() < 0.001) {
            continue;
        }
        if best.is_none_or(|b| s.cooldown_until < b.cooldown_until) {
            best = Some(s);
        }
    }

    match best {
        None => Value::Null,
        Some(b) => json!({
            "until": b.cooldown_until,
            "providerNamed": true,
            "reason": if b.cooldown_reason.is_empty() { "quota" } else { b.cooldown_reason.as_str() },
            "model": b.model,
            "provider": if !b.routing_provider_id.is_empty() { b.routing_provider_id.as_str() } else { b.provider_id.as_str() },
            "action": "",
            "action_hint": "",
        }),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn sticky_cooldown_remaining(
    scope: &[CandidateSlotView],
    sticky_affinity: &str,
    prefer_model: Option<&str>,
    exclude_keys: &[String],
    exclude_pairs: &[(String, String)],
    logical_index: &BTreeMap<String, String>,
    direct_models: &BTreeSet<String>,
    now: f64,
) -> Value {
    let ex_keys: HashSet<&str> = exclude_keys.iter().map(String::as_str).collect();
    let ex_pairs: HashSet<(&str, &str)> = exclude_pairs
        .iter()
        .map(|(k, m)| (k.as_str(), m.as_str()))
        .collect();
    let resolved = prefer_model
        .filter(|p| !p.is_empty())
        .and_then(|p| route_logical(p, logical_index, direct_models));

    let mut best_remaining: Option<f64> = None;
    let mut best_idx: Option<usize> = None;

    for s in scope {
        if s.affinity_key != sticky_affinity {
            continue;
        }
        if ex_keys.contains(s.key_name.as_str())
            || ex_pairs.contains(&(s.key_name.as_str(), s.model.as_str()))
        {
            continue;
        }
        if let Some(p) = prefer_model.filter(|p| !p.is_empty()) {
            if !slot_matches_prefer(&s.model, &s.logical_model, p, resolved.as_deref()) {
                continue;
            }
        }
        if !is_chat_compatible(&s.capabilities) {
            continue;
        }
        let remaining = s.cooldown_until - now;
        if remaining <= 0.0 {
            return Value::Null;
        }
        if best_remaining.is_none_or(|br| remaining < br) {
            best_remaining = Some(remaining);
            best_idx = Some(s.index);
        }
    }

    match (best_remaining, best_idx) {
        (Some(rem), Some(idx)) => json!({
            "remaining_s": rem,
            "slot_index": idx,
        }),
        _ => Value::Null,
    }
}

// ── Route admission, key picking, summaries, resource snapshots, quota hold filtering, slot spec ──

pub fn route_admission(
    scope: &[CandidateSlotView],
    prefer_model: &str,
    capability: &str,
    logical_index: &BTreeMap<String, String>,
    direct_models: &BTreeSet<String>,
    now: f64,
    picked_available: bool,
) -> Value {
    if picked_available {
        return json!({"admissible": true, "holds": []});
    }
    let resolved = if prefer_model.is_empty() {
        None
    } else {
        route_logical(prefer_model, logical_index, direct_models)
    };
    let mut holds = Vec::new();
    for s in scope {
        if !s.capabilities.iter().any(|c| c == capability) {
            continue;
        }
        if !is_chat_compatible(&s.capabilities) {
            continue;
        }
        if !prefer_model.is_empty()
            && !slot_matches_prefer(
                &s.model,
                &s.logical_model,
                prefer_model,
                resolved.as_deref(),
            )
        {
            continue;
        }
        if s.cooldown_until <= now {
            continue;
        }
        holds.push(json!({
            "key": s.key_name,
            "model": s.model,
            "reason": if s.cooldown_reason.is_empty() { "error" } else { s.cooldown_reason.as_str() },
            "until": s.cooldown_until,
            "providerNamed": s.provider_retry_at == s.cooldown_until,
        }));
    }
    json!({"admissible": false, "holds": holds})
}

pub fn pick_key_for_model(scope: &[CandidateSlotView], model: &str) -> Option<usize> {
    scope
        .iter()
        .filter(|s| s.model == model && s.is_available && !s.quota_blocked && s.key_admitted)
        .min_by(|a, b| a.effective_score().total_cmp(&b.effective_score()))
        .map(|s| s.index)
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SummarizeSlotInput {
    #[serde(default)]
    pub key_name: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub current_rpm_usage: f64,
    #[serde(default)]
    pub rpm_limit: f64,
    #[serde(default)]
    pub inflight: i64,
    #[serde(default)]
    pub consecutive_errors: i64,
    #[serde(default)]
    pub score: Option<f64>,
}

pub fn summarize_slots(slots: &[SummarizeSlotInput], capability: Option<&str>) -> String {
    let cap_filter = capability.filter(|c| !c.is_empty());
    let mut filtered: Vec<&SummarizeSlotInput> = slots
        .iter()
        .filter(|s| cap_filter.is_none_or(|c| s.capabilities.iter().any(|sc| sc == c)))
        .collect();
    if filtered.is_empty() {
        return "(no slots)".to_owned();
    }
    filtered.sort_by(|a, b| {
        a.score
            .unwrap_or(f64::INFINITY)
            .total_cmp(&b.score.unwrap_or(f64::INFINITY))
    });
    filtered
        .into_iter()
        .map(|s| {
            format!(
                "{}/{}:rpm={:.0}/{:.0} inf={} err={}",
                s.key_name,
                s.model,
                s.current_rpm_usage,
                s.rpm_limit,
                s.inflight,
                s.consecutive_errors
            )
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SlotInfoInput {
    #[serde(default)]
    pub owner_user_id: i64,
    #[serde(default)]
    pub key_name: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub rpm_limit: f64,
    #[serde(default)]
    pub current_rpm_usage: f64,
    #[serde(default)]
    pub rpm_headroom: f64,
    #[serde(default)]
    pub latency_ema: f64,
    #[serde(default)]
    pub ttft_ema: f64,
    #[serde(default)]
    pub throughput_ema: f64,
    #[serde(default)]
    pub inflight: i64,
    #[serde(default)]
    pub consecutive_errors: i64,
    #[serde(default)]
    pub success_rate: f64,
    #[serde(default)]
    pub total_requests: i64,
    #[serde(default)]
    pub total_errors: i64,
    #[serde(default)]
    pub contention_errors: i64,
    #[serde(default)]
    pub gateway_errors: i64,
    #[serde(default)]
    pub requests_5h: i64,
    #[serde(default)]
    pub provider_id: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub is_available: bool,
    #[serde(default)]
    pub cooldown_until: f64,
    #[serde(default)]
    pub cooldown_reason: String,
    #[serde(default)]
    pub last_success_time: f64,
    #[serde(default)]
    pub last_error_time: f64,
    #[serde(default)]
    pub last_error_msg: String,
    #[serde(default)]
    pub score: Option<f64>,
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

pub fn format_slots_info(slots: &[SlotInfoInput]) -> Vec<Value> {
    let mut ordered: Vec<&SlotInfoInput> = slots.iter().collect();
    ordered.sort_by(|a, b| {
        a.score
            .unwrap_or(f64::INFINITY)
            .total_cmp(&b.score.unwrap_or(f64::INFINITY))
    });
    ordered
        .into_iter()
        .map(|s| {
            let mut caps = s.capabilities.clone();
            caps.sort();
            caps.dedup();
            let score_val = match s.score {
                Some(v) if v.is_finite() => json!(round1(v)),
                _ => Value::Null,
            };
            json!({
                "owner_user_id": s.owner_user_id,
                "key": s.key_name,
                "model": s.model,
                "capabilities": caps,
                "rpm_limit": s.rpm_limit,
                "rpm_current": s.current_rpm_usage,
                "rpm_headroom_pct": round1(s.rpm_headroom * 100.0),
                "latency_ema_ms": round1(s.latency_ema),
                "ttft_ema_ms": round1(s.ttft_ema),
                "throughput_ema_tps": round1(s.throughput_ema),
                "inflight": s.inflight,
                "consecutive_errors": s.consecutive_errors,
                "success_rate": round3(s.success_rate),
                "total_requests": s.total_requests,
                "total_errors": s.total_errors,
                "contention_errors": s.contention_errors,
                "gateway_errors": s.gateway_errors,
                "requests_5h": s.requests_5h,
                "provider_id": s.provider_id,
                "base_url": s.base_url,
                "available": s.is_available,
                "cooldown_until": s.cooldown_until,
                "cooldown_reason": s.cooldown_reason,
                "last_success_time": s.last_success_time,
                "last_error_time": s.last_error_time,
                "last_error_msg": s.last_error_msg,
                "score": score_val,
            })
        })
        .collect()
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ResourceSlotInput {
    #[serde(default)]
    pub inflight: i64,
    #[serde(default)]
    pub total_requests: i64,
    #[serde(default)]
    pub total_errors: i64,
}

pub fn resource_snapshot(
    slots: &[ResourceSlotInput],
    now_monotonic: f64,
    pressure_from_store: Option<bool>,
    last_strike_times: &[f64],
) -> Value {
    let used: i64 = slots.iter().map(|s| s.inflight).sum();
    let completed: i64 = slots
        .iter()
        .map(|s| (s.total_requests - s.inflight).max(0))
        .sum();
    let errors: i64 = slots.iter().map(|s| s.total_errors).sum();
    let pressure = pressure_from_store
        .unwrap_or_else(|| last_strike_times.iter().any(|&t| now_monotonic - t < 15.0));
    json!({
        "capacity": used.max(1),
        "used": used,
        "blocked": 0,
        "completed": completed,
        "errors": errors,
        "pressure": pressure,
    })
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct QuotaHoldSlotInput {
    pub index: usize,
    #[serde(default)]
    pub cooldown_reason: String,
    #[serde(default)]
    pub cooldown_until: f64,
    #[serde(default)]
    pub routing_owner_user_id: i64,
    #[serde(default)]
    pub routing_tenant_id: String,
    #[serde(default)]
    pub bound_account_id: String,
    #[serde(default)]
    pub oauth: String,
}

pub fn filter_quota_holds(
    slots: &[QuotaHoldSlotInput],
    owner_user_id: Option<i64>,
    now: f64,
) -> Value {
    let mut clear_indices: Vec<usize> = Vec::new();
    let mut clear_health_targets: Vec<Value> = Vec::new();
    for s in slots {
        if s.cooldown_reason != "quota" || s.cooldown_until <= now {
            continue;
        }
        if let Some(owner) = owner_user_id {
            if s.routing_owner_user_id != 0 && s.routing_owner_user_id != owner {
                continue;
            }
        }
        clear_indices.push(s.index);
        if !s.bound_account_id.is_empty() && s.routing_owner_user_id != 0 {
            clear_health_targets.push(json!({
                "owner_user_id": s.routing_owner_user_id,
                "tenant_id": s.routing_tenant_id,
                "account_id": s.bound_account_id,
                "oauth": s.oauth,
                "reason_prefix": "subscription_quota_exhausted:",
            }));
        }
    }
    json!({
        "clear_indices": clear_indices,
        "clear_health_targets": clear_health_targets,
    })
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LoadedModelSlotInput {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub logical_model: String,
}

pub fn loaded_model_match(
    initialized: bool,
    model: &str,
    scope_slots: &[LoadedModelSlotInput],
    logical_index: &BTreeMap<String, String>,
    direct_models: &BTreeSet<String>,
) -> Option<bool> {
    if !initialized || model.is_empty() {
        return None;
    }
    let resolved = route_logical(model, logical_index, direct_models);
    Some(
        scope_slots
            .iter()
            .any(|s| slot_matches_prefer(&s.model, &s.logical_model, model, resolved.as_deref())),
    )
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BuildSlotSpecInput {
    #[serde(default)]
    pub credential_id: String,
    #[serde(default)]
    pub deployment_id: String,
    #[serde(default)]
    pub wire_model_id: String,
    #[serde(default)]
    pub model_id: String,
    #[serde(default)]
    pub provider_id: String,
    #[serde(default)]
    pub offering_id: String,
    #[serde(default)]
    pub connection_id: String,
    #[serde(default)]
    pub owner_user_id: i64,
    #[serde(default)]
    pub tenant_id: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub protocol: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub oauth: String,
    #[serde(default)]
    pub codex_account_fingerprints: Vec<String>,
    #[serde(default)]
    pub quota_rpm: f64,
    #[serde(default)]
    pub access_quota_rpm: f64,
    #[serde(default)]
    pub latency_ms: f64,
    #[serde(default)]
    pub pricing_input: f64,
    #[serde(default)]
    pub pricing_output: f64,
    #[serde(default)]
    pub max_output_tokens: i64,
    #[serde(default)]
    pub connection_headers: serde_json::Map<String, Value>,
    #[serde(default)]
    pub deployment_headers: serde_json::Map<String, Value>,
    #[serde(default)]
    pub secret_headers: serde_json::Map<String, Value>,
}

pub fn build_slot_spec(inp: &BuildSlotSpecInput) -> Value {
    if !inp.codex_account_fingerprints.is_empty()
        && (inp.oauth != "codex" || !inp.api_key.is_empty())
    {
        return json!({"skip": true});
    }
    let mut extra_headers = serde_json::Map::new();
    for (k, v) in &inp.connection_headers {
        extra_headers.insert(k.clone(), v.clone());
    }
    for (k, v) in &inp.deployment_headers {
        extra_headers.insert(k.clone(), v.clone());
    }
    for (k, v) in &inp.secret_headers {
        extra_headers.insert(k.clone(), v.clone());
    }
    let rpm_limit = if inp.quota_rpm != 0.0 {
        inp.quota_rpm
    } else if inp.access_quota_rpm != 0.0 {
        inp.access_quota_rpm
    } else {
        30.0
    };
    let latency_ema = if inp.latency_ms != 0.0 {
        inp.latency_ms
    } else {
        3000.0
    };
    let cost_per_1k = (inp.pricing_input + inp.pricing_output) / 2000.0;

    json!({
        "skip": false,
        "spec": {
            "key_name": format!("{}:{}", inp.credential_id, inp.deployment_id),
            "api_key": inp.api_key,
            "model": inp.wire_model_id,
            "logical_model": inp.model_id,
            "base_url": inp.base_url,
            "provider_id": inp.provider_id,
            "routing_provider_id": inp.provider_id,
            "routing_owner_user_id": inp.owner_user_id,
            "routing_tenant_id": inp.tenant_id,
            "route_offering_id": inp.offering_id,
            "route_deployment_id": inp.deployment_id,
            "route_connection_id": inp.connection_id,
            "route_credential_id": inp.credential_id,
            "max_output_tokens": inp.max_output_tokens.max(0),
            "extra_headers": extra_headers,
            "protocol": inp.protocol,
            "oauth": inp.oauth,
            "rpm_limit": rpm_limit,
            "latency_ema": latency_ema,
            "cost_per_1k_tokens": cost_per_1k,
        },
    })
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct QuotaWaitRepickSlotInput {
    #[serde(default)]
    pub cooldown_until: f64,
    #[serde(default)]
    pub quota_blocked: bool,
    #[serde(default)]
    pub key_admitted: bool,
}

pub fn quota_wait_repick(slots: &[QuotaWaitRepickSlotInput], wait_seconds: f64, now: f64) -> Value {
    let first_ready = slots
        .iter()
        .filter(|s| !s.quota_blocked && s.key_admitted)
        .map(|s| (s.cooldown_until - now).max(0.0))
        .fold(wait_seconds, f64::min);
    json!({
        "repick_in": if first_ready < wait_seconds { Some(first_ready) } else { None },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_slot(idx: usize, key: &str, model: &str, score: Option<f64>) -> CandidateSlotView {
        CandidateSlotView {
            index: idx,
            key_name: key.into(),
            model: model.into(),
            logical_model: model.into(),
            provider_id: "p1".into(),
            routing_provider_id: "p1".into(),
            quota_lane: ("p1".into(), key.into(), model.into()),
            affinity_key: key.into(),
            capabilities: vec!["text".into()],
            is_available: true,
            quota_blocked: false,
            key_admitted: true,
            score,
            route_rank: -1,
            pacing_delay: 0.0,
            cooldown_until: 0.0,
            cooldown_reason: String::new(),
            provider_retry_at: 0.0,
            route_deployment_id: format!("dep-{idx}"),
            protocol: "openai".into(),
        }
    }

    #[test]
    fn logical_index_conflict_first_claim_wins_and_direct_owns_name() {
        let out = build_logical_index(&[
            ("m1".into(), vec!["m1".into(), "shared".into(), "m2".into()]),
            ("m2".into(), vec!["m2".into(), "shared".into()]),
        ]);
        assert_eq!(out["index"]["m1"], json!("m1"));
        assert_eq!(out["index"]["m2"], json!("m2"));
        assert_eq!(out["index"]["shared"], json!("m1"));
        assert_eq!(out["conflicts"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn select_slot_honors_sticky_and_strict_cooling() {
        let req = SelectSlotRequest {
            scope: vec![
                mk_slot(0, "k0", "claude", Some(100.0)),
                mk_slot(1, "k1", "claude", Some(500.0)),
            ],
            capability: "text".into(),
            prefer_model: Some("claude".into()),
            exclude_models: vec![],
            exclude_keys: vec![],
            exclude_pairs: vec![],
            strict_model: true,
            pinned_provider: None,
            sticky_affinity: Some("k1".into()),
            rotate_models: BTreeMap::new(),
            avoided_appids: None,
            speed_evidence: BTreeMap::new(),
            logical_index: BTreeMap::new(),
            direct_models: BTreeSet::new(),
            contention_entries: vec![],
            contention_config: ContentionConfig::default(),
            selection_now: 100.0,
        };
        let out = select_slot(&req);
        assert_eq!(out["chosen_index"], json!(1));
    }
}
