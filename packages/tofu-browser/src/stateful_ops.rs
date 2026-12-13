//! Stateful & policy utilities: browser timings (`metrics`), poll admission HMAC fingerprinting
//! (`poll_admission`), site pacing (`site_pacing`), and queue registry/operator-ban rules
//! (`queue/_operator_ban`, `queue/_registry`).

use hmac::{Hmac, Mac};
use serde_json::{json, Map, Value};
use sha2::Sha256;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

use crate::error::BrowserError;
use crate::protocol::{normalize_capabilities, normalize_protocol_version};
use crate::url_util::{char_len, char_slice, is_valid_positive_owner, val_to_str};

type HmacSha256 = Hmac<Sha256>;

// ═══════════════════════════════════════════════════════
//  1. Metrics (BrowserTimings)
// ═══════════════════════════════════════════════════════

pub fn normalize_timing_sample(
    queue_ms: f64,
    total_ms: f64,
    execution_ms: Option<f64>,
    failed: bool,
    phase: &str,
) -> Value {
    let r2 = |v: f64| (v * 100.0).round() / 100.0;
    let valid_phase = if matches!(phase, "navigation" | "read" | "interaction" | "cleanup") {
        phase
    } else {
        "other"
    };
    let mut row = Map::new();
    row.insert("queue_ms".into(), json!(r2(queue_ms).max(0.0)));
    row.insert("total_ms".into(), json!(r2(total_ms).max(0.0)));
    row.insert("failed".into(), Value::Bool(failed));
    row.insert("phase".into(), Value::String(valid_phase.to_owned()));
    if let Some(ex) = execution_ms {
        let clamped = r2(ex).clamp(0.0, 300_000.0);
        row.insert("execution_ms".into(), json!(clamped));
        let transport = r2(total_ms - queue_ms - clamped).max(0.0);
        row.insert("transport_and_settlement_ms".into(), json!(transport));
    }
    Value::Object(row)
}

pub fn summarize_timings(samples: &[Value], dropped: i64) -> Value {
    let r2 = |v: f64| (v * 100.0).round() / 100.0;
    let failed_commands = samples
        .iter()
        .filter(|r| r.get("failed").and_then(Value::as_bool).unwrap_or(false))
        .count();
    let mut by_phase: Map<String, Value> = Map::new();
    for row in samples {
        let phase = row
            .get("phase")
            .and_then(Value::as_str)
            .unwrap_or("other")
            .to_owned();
        let tms = row.get("total_ms").and_then(Value::as_f64).unwrap_or(0.0);
        let entry = by_phase
            .entry(phase)
            .or_insert_with(|| json!({"commands": 0, "total_ms": 0.0}));
        let cmds = entry["commands"].as_i64().unwrap_or(0) + 1;
        let prev_t = entry["total_ms"].as_f64().unwrap_or(0.0);
        entry["commands"] = json!(cmds);
        entry["total_ms"] = json!(r2(prev_t + tms));
    }
    let mut out = Map::new();
    out.insert("command_count".into(), json!(samples.len()));
    out.insert("dropped_samples".into(), json!(dropped));
    out.insert("failed_commands".into(), json!(failed_commands));
    out.insert("by_phase".into(), Value::Object(by_phase));
    for name in [
        "queue_ms",
        "total_ms",
        "execution_ms",
        "transport_and_settlement_ms",
    ] {
        let mut vals: Vec<f64> = samples
            .iter()
            .filter_map(|r| r.get(name).and_then(Value::as_f64))
            .collect();
        if !vals.is_empty() {
            vals.sort_by(f64::total_cmp);
            let sum: f64 = vals.iter().sum();
            let p50 = vals[(vals.len() - 1) / 2];
            let p95_idx = ((vals.len() as f64) * 0.95) as usize;
            let p95 = vals[p95_idx.min(vals.len() - 1)];
            out.insert(name.into(), json!({"sum": r2(sum), "p50": p50, "p95": p95}));
        }
    }
    Value::Object(out)
}

// ═══════════════════════════════════════════════════════
//  2. Poll Admission (HMAC-SHA256 keyed fingerprinting + leases)
// ═══════════════════════════════════════════════════════

pub struct PollAdmissionInstance {
    salt: [u8; 32],
    leases: HashMap<String, (String, String)>, // identity -> (fingerprint, owner_user_id)
}

impl Default for PollAdmissionInstance {
    fn default() -> Self {
        Self::new()
    }
}

impl PollAdmissionInstance {
    pub fn new() -> Self {
        let mut salt = [0u8; 32];
        salt[..16].copy_from_slice(Uuid::new_v4().as_bytes());
        salt[16..].copy_from_slice(Uuid::new_v4().as_bytes());
        Self {
            salt,
            leases: HashMap::new(),
        }
    }

    pub fn enter(&mut self, credential: &str) -> (String, String) {
        let mut mac = HmacSha256::new_from_slice(&self.salt).expect("hmac key");
        mac.update(credential.as_bytes());
        let full = hex::encode(mac.finalize().into_bytes());
        let fp = full[..32].to_owned();
        let identity = Uuid::new_v4().simple().to_string();
        self.leases
            .insert(identity.clone(), (fp.clone(), String::new()));
        (identity, fp)
    }

    pub fn admit_owner(
        &mut self,
        identity: &str,
        owner_user_id: &str,
    ) -> Result<String, BrowserError> {
        let owner = owner_user_id.trim();
        if !is_valid_positive_owner(owner) {
            return Err(BrowserError::value_error(
                "owner_user_id must be a positive integer",
            ));
        }
        let Some((_, ref mut cur_owner)) = self.leases.get_mut(identity) else {
            return Err(BrowserError::runtime_error(
                "Browser poll lease is released or belongs to another controller",
            ));
        };
        if !cur_owner.is_empty() && cur_owner != owner {
            return Err(BrowserError::runtime_error(
                "Browser poll lease owner cannot change",
            ));
        }
        *cur_owner = owner.to_owned();
        Ok(owner.to_owned())
    }

    pub fn release(&mut self, identity: &str) -> Result<(), BrowserError> {
        if self.leases.remove(identity).is_none() {
            return Err(BrowserError::runtime_error(
                "Browser poll lease belongs to another controller",
            ));
        }
        Ok(())
    }

    pub fn snapshot(&self) -> Value {
        let active_creds: HashSet<&str> = self.leases.values().map(|(fp, _)| fp.as_str()).collect();
        let active_owners: HashSet<&str> = self
            .leases
            .values()
            .filter(|(_, o)| !o.is_empty())
            .map(|(_, o)| o.as_str())
            .collect();
        json!({
            "active": self.leases.len(),
            "activeCredentials": active_creds.len(),
            "activeOwners": active_owners.len(),
            "credentialBuckets": 0,
            "ownerBuckets": 0,
            "protocolCooldowns": 0,
            "rejections": {},
            "limits": {
                "maxInflight": 0,
                "maxInflightPerCredential": 0,
                "maxInflightPerOwner": 0,
                "credentialRpm": 0,
                "ownerRpm": 0,
                "globalRpm": 0,
                "stateEntries": 0,
            }
        })
    }
}

// ═══════════════════════════════════════════════════════
//  3. Site Pacing (`packages/tofu-browser/src`)
// ═══════════════════════════════════════════════════════

const PACING_TTL: f64 = 900.0;

#[derive(Debug, Clone)]
struct PacingEntry {
    seen: f64,
    next: f64,
    empty: i64,
}

#[derive(Default)]
pub struct SitePacingState {
    routes: HashMap<(String, String, String), PacingEntry>,
}

impl SitePacingState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn admit(
        &mut self,
        owner: &str,
        device: &str,
        site: &str,
        interval_s: f64,
        cooldown_s: f64,
        now: f64,
    ) -> Result<f64, BrowserError> {
        if owner.is_empty() || device.is_empty() {
            return Err(BrowserError::site_throttled(
                "Native read requires an explicit owner and device",
            ));
        }
        self.routes.retain(|_, st| now - st.seen <= PACING_TTL);
        let key = (owner.to_owned(), device.to_owned(), site.to_owned());
        let st = self.routes.entry(key).or_insert(PacingEntry {
            seen: now,
            next: 0.0,
            empty: 0,
        });
        if now < st.next {
            return Err(BrowserError::site_throttled(
                "Native site is paced or cooling down; retry later, not through another transport",
            ));
        }
        st.seen = now;
        st.next = now + interval_s.clamp(0.0, 60.0);
        Ok(cooldown_s.clamp(0.0, 600.0))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn settle(
        &mut self,
        owner: &str,
        device: &str,
        site: &str,
        cooldown_s: f64,
        empty: bool,
        blocked: bool,
        now: f64,
    ) {
        let key = (owner.to_owned(), device.to_owned(), site.to_owned());
        if let Some(st) = self.routes.get_mut(&key) {
            st.seen = now;
            st.empty = if empty { st.empty + 1 } else { 0 };
            if blocked || st.empty >= 3 {
                st.next = st.next.max(now + cooldown_s);
                st.empty = 0;
            }
        }
    }

    pub fn clear(&mut self) {
        self.routes.clear();
    }
}

// ═══════════════════════════════════════════════════════
//  4. Queue Operator Ban & Registry Policy (`queue/_operator_ban`, `queue/_registry`)
// ═══════════════════════════════════════════════════════

const PASSIVE_COMMANDS: &[&str] = &[
    "close_tab",
    "cookie_presence",
    "get_bookmarks",
    "get_cookies",
    "get_history",
    "get_interactive_elements",
    "list_tabs",
    "match_cookies",
    "network_capture_start",
    "network_capture_stop",
    "notify",
    "page_snapshot",
    "page_state",
    "read_tab",
    "summarize_page",
    "wait_download",
    "wait_for_element",
];

pub const OPERATOR_BAN_REFUSAL: &str = "browser_policy_unenforceable: Browser command unavailable while search.skip_domains is configured or cannot be read: this browser bridge cannot guarantee blocking redirects and subresources before requests. Direct HTTP fetching remains subject to its own operator-ban enforcement; do not bypass the operator ban using another transport.";

pub fn is_passive_queue_command(command_type: Option<&str>) -> Option<bool> {
    let cmd = command_type?;
    Some(PASSIVE_COMMANDS.binary_search(&cmd).is_ok())
}

pub fn normalize_credit_hub_quota(snapshot: Option<&Value>) -> Result<Option<Value>, BrowserError> {
    let Some(map) = snapshot.and_then(Value::as_object) else {
        return Ok(None);
    };
    if map.is_empty() {
        return Ok(None);
    }
    let to_int = |v: Option<&Value>| -> Result<i64, BrowserError> {
        match v {
            None | Some(Value::Null) => Ok(0),
            Some(Value::Number(n)) => n.as_i64().ok_or_else(|| {
                BrowserError::bad_request(
                    "creditHubQuota counts must be integers",
                    "creditHubQuota",
                )
            }),
            Some(Value::String(s)) if s.is_empty() => Ok(0),
            Some(Value::String(s)) => s.trim().parse::<i64>().map_err(|_| {
                BrowserError::bad_request(
                    "creditHubQuota counts must be integers",
                    "creditHubQuota",
                )
            }),
            Some(Value::Bool(b)) => Ok(i64::from(*b)),
            _ => Err(BrowserError::bad_request(
                "creditHubQuota counts must be integers",
                "creditHubQuota",
            )),
        }
    };
    let fetched = match map
        .get("fetchedAt")
        .filter(|v| !v.is_null() && *v != &json!(0) && *v != &json!(""))
    {
        Some(v) => to_int(Some(v))?,
        None => to_int(map.get("fetched_at"))?,
    };
    Ok(Some(json!({
        "total": to_int(map.get("total"))?,
        "used": to_int(map.get("used"))?,
        "remaining": to_int(map.get("remaining"))?,
        "fetched_at": fetched,
    })))
}

#[allow(clippy::too_many_arguments)]
pub fn validate_mark_poll(
    client_id: &str,
    owner_user_id: &str,
    protocol_version: Option<&Value>,
    capabilities: Option<&Value>,
    profile: &str,
    credit_hub_quota: Option<&Value>,
) -> Result<Value, BrowserError> {
    let cid = client_id.trim();
    let owner = owner_user_id.trim();
    if cid.is_empty() || char_len(cid) > 128 {
        return Err(BrowserError::value_error(
            "client_id must be a non-empty stable device ID",
        ));
    }
    if !is_valid_positive_owner(owner) {
        return Err(BrowserError::value_error(
            "owner_user_id must be a positive integer",
        ));
    }
    let negotiated_version = normalize_protocol_version(protocol_version)?;
    let ver_val = Value::Number(negotiated_version.into());
    let negotiated_caps = normalize_capabilities(capabilities, Some(&ver_val))?;
    let quota = normalize_credit_hub_quota(credit_hub_quota)?;
    Ok(json!({
        "client_id": cid,
        "owner_user_id": owner,
        "protocol_version": negotiated_version,
        "capabilities": negotiated_caps,
        "profile": char_slice(profile, 80),
        "credit_hub_quota": quota,
    }))
}

pub fn project_connected_clients(
    clients: &Map<String, Value>,
    owner_user_id: Option<&str>,
    now: f64,
) -> Vec<Value> {
    let mut out = Vec::new();
    for (cid, info_val) in clients {
        let Some(info) = info_val.as_object() else {
            continue;
        };
        let last_poll = info.get("last_poll").and_then(Value::as_f64).unwrap_or(0.0);
        if now - last_poll >= 15.0 {
            continue;
        }
        let row_owner = val_to_str(info.get("owner_user_id"));
        if let Some(wanted) = owner_user_id {
            if row_owner != wanted {
                continue;
            }
        }
        let secs_ago = ((now - last_poll) * 10.0).round() / 10.0;
        let quota = info
            .get("credit_hub_quota")
            .and_then(Value::as_object)
            .filter(|m| !m.is_empty())
            .map(|m| Value::Object(m.clone()))
            .unwrap_or(Value::Null);
        out.push(json!({
            "client_id": cid,
            "last_poll": last_poll,
            "seconds_ago": secs_ago,
            "name": val_to_str(info.get("name")),
            "poll_count": info.get("poll_count").and_then(Value::as_i64).unwrap_or(0),
            "chrome_major": info.get("chrome_major").and_then(Value::as_i64).unwrap_or(0),
            "first_seen": info.get("first_seen").cloned().unwrap_or(json!(0)),
            "owner_user_id": row_owner,
            "ext_version": val_to_str(info.get("ext_version")),
            "protocol_version": info.get("protocol_version").and_then(Value::as_i64).unwrap_or(0),
            "capabilities": info.get("capabilities").and_then(Value::as_array).cloned().unwrap_or_default(),
            "profile": val_to_str(info.get("profile")),
            "credit_hub_quota": quota,
        }));
    }
    out
}

pub fn project_recovery_notes(
    entries: &[Value],
    owner_user_id: &str,
    ttl_s: f64,
    now: f64,
    include_incompatible_fields: bool,
) -> Result<Vec<Value>, BrowserError> {
    let owner = owner_user_id.trim();
    if !is_valid_positive_owner(owner) {
        return Err(BrowserError::value_error(
            "owner_user_id must be a positive integer",
        ));
    }
    let mut rows: Vec<(f64, Value)> = Vec::new();
    for entry in entries {
        let Some(m) = entry.as_object() else { continue };
        if val_to_str(m.get("owner")) != owner {
            continue;
        }
        let last_seen = m.get("last_seen").and_then(Value::as_f64).unwrap_or(0.0);
        if now - last_seen >= ttl_s {
            continue;
        }
        let secs_ago = ((now - last_seen) * 10.0).round() / 10.0;
        let row = if include_incompatible_fields {
            json!({
                "client_id": val_to_str(m.get("client_id")),
                "ext_version": val_to_str(m.get("ext_version")),
                "protocol_version": m.get("protocol_version").and_then(Value::as_i64).unwrap_or(0),
                "reason": val_to_str(m.get("reason")),
                "fail_count": m.get("fail_count").and_then(Value::as_i64).unwrap_or(0),
                "seconds_ago": secs_ago,
            })
        } else {
            json!({
                "client_id": val_to_str(m.get("client_id")),
                "ext_version": val_to_str(m.get("ext_version")),
                "fail_count": m.get("fail_count").and_then(Value::as_i64).unwrap_or(0),
                "seconds_ago": secs_ago,
            })
        };
        rows.push((secs_ago, row));
    }
    rows.sort_by(|a, b| a.0.total_cmp(&b.0));
    Ok(rows.into_iter().map(|(_, r)| r).collect())
}

pub fn select_best_credit_hub_quota(
    clients: &Map<String, Value>,
    owner_user_id: &str,
    now: f64,
) -> Option<Value> {
    let owner = owner_user_id.trim();
    let mut best: Option<Value> = None;
    let mut best_fetched = i64::MIN;
    for info_val in clients.values() {
        let Some(info) = info_val.as_object() else {
            continue;
        };
        if val_to_str(info.get("owner_user_id")) != owner {
            continue;
        }
        let last_poll = info.get("last_poll").and_then(Value::as_f64).unwrap_or(0.0);
        if now - last_poll >= 15.0 {
            continue;
        }
        if let Some(snap) = info.get("credit_hub_quota").and_then(Value::as_object) {
            if !snap.is_empty() {
                let fa = snap.get("fetched_at").and_then(Value::as_i64).unwrap_or(0);
                if best.is_none() || fa > best_fetched {
                    best_fetched = fa;
                    best = Some(Value::Object(snap.clone()));
                }
            }
        }
    }
    best
}

pub fn normalize_queue_route(
    client_id: &str,
    owner_user_id: &str,
) -> Result<[String; 2], BrowserError> {
    let cid = client_id.trim();
    let owner = owner_user_id.trim();
    if cid.is_empty() {
        return Err(BrowserError::value_error("client_id is required"));
    }
    if !is_valid_positive_owner(owner) {
        return Err(BrowserError::value_error(
            "owner_user_id must be a positive integer",
        ));
    }
    Ok([cid.to_owned(), owner.to_owned()])
}

pub fn validate_positive_owner(owner_user_id: &str) -> Result<String, BrowserError> {
    let owner = owner_user_id.trim();
    if !is_valid_positive_owner(owner) {
        return Err(BrowserError::value_error(
            "owner_user_id must be a positive integer",
        ));
    }
    Ok(owner.to_owned())
}

pub fn validate_wait_connected_args(
    owner_user_id: &str,
    timeout: Option<f64>,
) -> Result<String, BrowserError> {
    let Some(t) = timeout else {
        return Err(BrowserError::value_error(
            "Browser connection wait must be finite and nonnegative",
        ));
    };
    if !t.is_finite() || t < 0.0 {
        return Err(BrowserError::value_error(
            "Browser connection wait must be finite and nonnegative",
        ));
    }
    let owner = owner_user_id.trim();
    if !is_valid_positive_owner(owner) {
        return Err(BrowserError::value_error(
            "Browser connection wait requires an authenticated owner",
        ));
    }
    Ok(owner.to_owned())
}

pub fn sessions_choose_client(
    clients: &[Value],
    client_id: Option<&str>,
) -> Result<Value, BrowserError> {
    let cid = client_id.unwrap_or("").trim();
    if !cid.is_empty() {
        let Some(matched) = clients
            .iter()
            .find(|c| val_to_str(c.get("client_id")) == cid)
        else {
            return Err(BrowserError::runtime_error(format!(
                "Browser client {} is not connected for this user",
                char_slice(cid, 8)
            )));
        };
        return Ok(json!({
            "client_id": cid,
            "profile": val_to_str(matched.get("profile")),
        }));
    }
    let Some(matched) = clients.iter().max_by(|a, b| {
        let la = a.get("last_poll").and_then(Value::as_f64).unwrap_or(0.0);
        let lb = b.get("last_poll").and_then(Value::as_f64).unwrap_or(0.0);
        la.total_cmp(&lb)
    }) else {
        return Err(BrowserError::runtime_error(
            "Browser extension is not connected",
        ));
    };
    Ok(json!({
        "client_id": val_to_str(matched.get("client_id")),
        "profile": val_to_str(matched.get("profile")),
    }))
}

pub fn validate_locked_out_entry(
    client_id: &str,
    owner_user_id: &str,
    ext_version: &str,
) -> Result<Option<Value>, BrowserError> {
    let cid = client_id.trim();
    let owner = owner_user_id.trim();
    if cid.is_empty() {
        return Ok(None);
    }
    if !is_valid_positive_owner(owner) {
        return Err(BrowserError::value_error(
            "owner_user_id must be a positive integer",
        ));
    }
    Ok(Some(json!({
        "client_id": cid,
        "owner_user_id": owner,
        "ext_version": ext_version,
    })))
}

pub fn validate_incompatible_entry(
    client_id: &str,
    owner_user_id: &str,
    ext_version: &str,
    protocol_version: Option<&Value>,
    reason: &str,
) -> Result<Option<Value>, BrowserError> {
    let cid = client_id.trim();
    let owner = owner_user_id.trim();
    if cid.is_empty() || char_len(cid) > 128 {
        return Ok(None);
    }
    if !is_valid_positive_owner(owner) {
        return Err(BrowserError::value_error(
            "owner_user_id must be a positive integer",
        ));
    }
    let reported_protocol = match protocol_version {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        Some(Value::Bool(b)) => i64::from(*b),
        _ => 0,
    };
    let raw_reason = if reason.is_empty() {
        "incompatible browser protocol"
    } else {
        reason
    };
    Ok(Some(json!({
        "client_id": cid,
        "owner_user_id": owner,
        "ext_version": char_slice(ext_version, 32),
        "protocol_version": reported_protocol,
        "reason": char_slice(raw_reason, 240),
    })))
}

pub fn has_retained_client(
    clients: &Map<String, Value>,
    owner_user_id: &str,
    now: f64,
    retention_s: f64,
) -> bool {
    let owner = owner_user_id.trim();
    if !is_valid_positive_owner(owner) {
        return false;
    }
    clients.values().any(|info| {
        info.as_object().is_some_and(|m| {
            val_to_str(m.get("owner_user_id")) == owner
                && now - m.get("last_poll").and_then(Value::as_f64).unwrap_or(0.0) <= retention_s
        })
    })
}

pub fn is_extension_connected(client_info: Option<&Value>, owner_user_id: &str, now: f64) -> bool {
    if owner_user_id.is_empty() {
        return false;
    }
    let Some(m) = client_info.and_then(Value::as_object) else {
        return false;
    };
    val_to_str(m.get("owner_user_id")) == owner_user_id
        && now - m.get("last_poll").and_then(Value::as_f64).unwrap_or(0.0) < 15.0
}

pub fn validate_tool_runtime(
    owner_user_id: &str,
    client_id: &str,
    work_key: &str,
) -> Result<Value, BrowserError> {
    let owner = owner_user_id.trim();
    let client = client_id.trim();
    let wk = work_key.trim();
    if !is_valid_positive_owner(owner) {
        return Err(BrowserError::value_error(
            "owner_user_id must be a positive integer",
        ));
    }
    if client.is_empty() {
        return Err(BrowserError::value_error("client_id is required"));
    }
    if char_len(wk) > 128 {
        return Err(BrowserError::value_error(
            "browser work context is too long",
        ));
    }
    Ok(json!({
        "owner_user_id": owner,
        "client_id": client,
        "work_key": wk,
    }))
}

#[allow(clippy::too_many_arguments)]
pub fn queue_merge_poll_row(
    existing: Option<&Value>,
    now: f64,
    owner: &str,
    protocol_version: i64,
    capabilities: &[Value],
    profile: &str,
    chrome_major: i64,
    ext_version: &str,
    credit_hub_quota: Option<&Value>,
) -> Value {
    let mut row = existing
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(|| {
            let mut m = Map::new();
            m.insert("first_seen".into(), json!(now));
            m.insert("name".into(), Value::String(String::new()));
            m.insert("poll_count".into(), json!(0));
            m.insert("chrome_major".into(), json!(chrome_major));
            m.insert("ext_version".into(), Value::String(ext_version.to_owned()));
            m
        });
    let polls = row.get("poll_count").and_then(Value::as_i64).unwrap_or(0) + 1;
    row.insert("last_poll".into(), json!(now));
    row.insert("poll_count".into(), json!(polls));
    row.insert("owner_user_id".into(), Value::String(owner.to_owned()));
    row.insert("protocol_version".into(), json!(protocol_version));
    row.insert("capabilities".into(), Value::Array(capabilities.to_vec()));
    row.insert("profile".into(), Value::String(profile.to_owned()));
    if chrome_major != 0 {
        row.insert("chrome_major".into(), json!(chrome_major));
    }
    if !ext_version.is_empty() {
        row.insert("ext_version".into(), Value::String(ext_version.to_owned()));
    }
    if let Some(q) = credit_hub_quota.filter(|v| !v.is_null() && **v != json!({})) {
        row.insert("credit_hub_quota".into(), q.clone());
    }
    Value::Object(row)
}

pub fn queue_merge_recovery_row(
    existing: Option<&Value>,
    now: f64,
    ext_version: &str,
    protocol_version: i64,
    reason: &str,
    is_incompatible: bool,
) -> Value {
    let existing_map = existing.and_then(Value::as_object);
    let should_log = match existing_map {
        None => true,
        Some(m) => m.get("reason").and_then(Value::as_str).unwrap_or("") != reason,
    };
    let mut row = existing_map.cloned().unwrap_or_else(|| {
        let mut m = Map::new();
        m.insert("first_seen".into(), json!(now));
        m.insert("ext_version".into(), Value::String(ext_version.to_owned()));
        m.insert("fail_count".into(), json!(0));
        m
    });
    let fails = row.get("fail_count").and_then(Value::as_i64).unwrap_or(0) + 1;
    row.insert("last_seen".into(), json!(now));
    row.insert("fail_count".into(), json!(fails));
    if !ext_version.is_empty() {
        row.insert("ext_version".into(), Value::String(ext_version.to_owned()));
    }
    if is_incompatible {
        row.insert("protocol_version".into(), json!(protocol_version));
        row.insert("reason".into(), Value::String(reason.to_owned()));
    }
    json!({"row": Value::Object(row), "should_log": should_log})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_and_session_validators_report_exact_errors_and_merge_rows() {
        assert_eq!(
            normalize_queue_route(" dev1 ", " 41 ").unwrap(),
            ["dev1".to_owned(), "41".to_owned()]
        );
        let empty_cid = normalize_queue_route("  ", "41").unwrap_err();
        assert_eq!(empty_cid.error_type, "ValueError");
        assert_eq!(empty_cid.message, "client_id is required");

        let zero_owner = normalize_queue_route("dev1", "0").unwrap_err();
        assert_eq!(zero_owner.error_type, "ValueError");
        assert_eq!(
            zero_owner.message,
            "owner_user_id must be a positive integer"
        );

        let neg_wait = validate_wait_connected_args("41", Some(-1.0)).unwrap_err();
        assert_eq!(neg_wait.error_type, "ValueError");
        assert_eq!(
            neg_wait.message,
            "Browser connection wait must be finite and nonnegative"
        );
        let nan_wait = validate_wait_connected_args("41", Some(f64::NAN)).unwrap_err();
        assert_eq!(nan_wait.error_type, "ValueError");
        assert_eq!(
            nan_wait.message,
            "Browser connection wait must be finite and nonnegative"
        );
        let none_wait = validate_wait_connected_args("41", None).unwrap_err();
        assert_eq!(none_wait.error_type, "ValueError");
        assert_eq!(
            none_wait.message,
            "Browser connection wait must be finite and nonnegative"
        );
        let bad_owner_wait = validate_wait_connected_args("0", Some(5.0)).unwrap_err();
        assert_eq!(bad_owner_wait.error_type, "ValueError");
        assert_eq!(
            bad_owner_wait.message,
            "Browser connection wait requires an authenticated owner"
        );
        assert_eq!(
            validate_wait_connected_args(" 41 ", Some(0.0)).unwrap(),
            "41"
        );

        let chosen = sessions_choose_client(
            &[
                json!({"client_id": "b", "last_poll": 20.0, "profile": "p2"}),
                json!({"client_id": "a", "last_poll": 10.0, "profile": "p1"}),
            ],
            None,
        )
        .unwrap();
        assert_eq!(chosen, json!({"client_id": "b", "profile": "p2"}));

        let missing_client = sessions_choose_client(
            &[json!({"client_id": "a", "last_poll": 10.0, "profile": "p1"})],
            Some("abcdefghijkl"),
        )
        .unwrap_err();
        assert_eq!(missing_client.error_type, "RuntimeError");
        assert_eq!(
            missing_client.message,
            "Browser client abcdefgh is not connected for this user"
        );

        let no_clients = sessions_choose_client(&[], None).unwrap_err();
        assert_eq!(no_clients.error_type, "RuntimeError");
        assert_eq!(no_clients.message, "Browser extension is not connected");

        let too_long_wk = validate_tool_runtime("41", "dev1", &"x".repeat(129)).unwrap_err();
        assert_eq!(too_long_wk.error_type, "ValueError");
        assert_eq!(too_long_wk.message, "browser work context is too long");

        let merged = queue_merge_poll_row(
            None,
            10.0,
            "41",
            2,
            &[json!("read")],
            "Work",
            120,
            "1.0",
            Some(&json!({"total": 100, "used": 20, "remaining": 80, "fetched_at": 10})),
        );
        assert_eq!(merged["poll_count"], 1);
        assert_eq!(merged["first_seen"], 10.0);
        assert_eq!(merged["profile"], "Work");
        let merged2 = queue_merge_poll_row(
            Some(&merged),
            20.0,
            "41",
            2,
            &[json!("read"), json!("tabs")],
            "Work",
            0,
            "",
            None,
        );
        assert_eq!(merged2["poll_count"], 2);
        assert_eq!(merged2["first_seen"], 10.0);
        assert_eq!(merged2["last_poll"], 20.0);
        assert_eq!(merged2["chrome_major"], 120);
        assert_eq!(merged2["ext_version"], "1.0");
        assert_eq!(merged2["credit_hub_quota"]["remaining"], 80);

        let rec1 = queue_merge_recovery_row(None, 10.0, "0.9", 1, "old protocol", true);
        assert_eq!(rec1["should_log"], true);
        assert_eq!(rec1["row"]["fail_count"], 1);
        let rec2 =
            queue_merge_recovery_row(Some(&rec1["row"]), 20.0, "0.9", 1, "old protocol", true);
        assert_eq!(rec2["should_log"], false);
        assert_eq!(rec2["row"]["fail_count"], 2);
        let rec3 = queue_merge_recovery_row(Some(&rec2["row"]), 30.0, "0.9", 1, "new reason", true);
        assert_eq!(rec3["should_log"], true);
        assert_eq!(rec3["row"]["fail_count"], 3);
    }

    #[test]
    fn poll_admission_and_timings_enforce_leases_and_percentiles() {
        let mut adm = PollAdmissionInstance::new();
        let (id1, fp1) = adm.enter("secret-token");
        let (id2, fp2) = adm.enter("secret-token");
        let (id3, fp3) = adm.enter("other-token");
        assert_eq!(fp1.len(), 32);
        assert_eq!(fp1, fp2);
        assert_ne!(fp1, fp3);

        assert_eq!(adm.admit_owner(&id1, " 41 ").unwrap(), "41");
        assert_eq!(adm.admit_owner(&id1, "41").unwrap(), "41");

        let bad_owner = adm.admit_owner(&id1, "0").unwrap_err();
        assert_eq!(bad_owner.error_type, "ValueError");
        assert_eq!(
            bad_owner.message,
            "owner_user_id must be a positive integer"
        );

        let owner_change = adm.admit_owner(&id1, "42").unwrap_err();
        assert_eq!(owner_change.error_type, "RuntimeError");
        assert_eq!(
            owner_change.message,
            "Browser poll lease owner cannot change"
        );

        let unknown_lease = adm.admit_owner("missing", "41").unwrap_err();
        assert_eq!(unknown_lease.error_type, "RuntimeError");
        assert_eq!(
            unknown_lease.message,
            "Browser poll lease is released or belongs to another controller"
        );

        let snap = adm.snapshot();
        assert_eq!(snap["active"], 3);
        assert_eq!(snap["activeCredentials"], 2);
        assert_eq!(snap["activeOwners"], 1);

        adm.release(&id1).unwrap();
        let double_release = adm.release(&id1).unwrap_err();
        assert_eq!(double_release.error_type, "RuntimeError");
        assert_eq!(
            double_release.message,
            "Browser poll lease belongs to another controller"
        );
        adm.release(&id2).unwrap();
        adm.release(&id3).unwrap();
        assert_eq!(adm.snapshot()["active"], 0);

        let s1 = normalize_timing_sample(-2.0, 10.0, Some(5.0), false, "read");
        assert_eq!(s1["queue_ms"], 0.0);
        assert_eq!(s1["execution_ms"], 5.0);
        assert_eq!(s1["transport_and_settlement_ms"], 7.0);

        let s2 = normalize_timing_sample(10.0, 100.0, Some(500_000.0), true, "bogus_phase");
        assert_eq!(s2["phase"], "other");
        assert_eq!(s2["execution_ms"], 300_000.0);
        assert_eq!(s2["transport_and_settlement_ms"], 0.0);

        let s3 = normalize_timing_sample(2.0, 30.0, None, false, "read");
        let sum = summarize_timings(&[s1, s2, s3], 4);
        assert_eq!(sum["command_count"], 3);
        assert_eq!(sum["dropped_samples"], 4);
        assert_eq!(sum["failed_commands"], 1);
        assert_eq!(sum["by_phase"]["read"]["commands"], 2);
        assert_eq!(sum["by_phase"]["read"]["total_ms"], 40.0);
        assert_eq!(sum["by_phase"]["other"]["commands"], 1);
        assert_eq!(sum["total_ms"]["sum"], 140.0);
        assert_eq!(sum["total_ms"]["p50"], 30.0);
        assert_eq!(sum["total_ms"]["p95"], 100.0);
    }

    #[test]
    fn site_pacing_enforces_intervals_blocked_cooldown_empty_streak_and_ttl() {
        let mut p = SitePacingState::new();
        let missing = p.admit("", "dev1", "xhs", 5.0, 60.0, 100.0).unwrap_err();
        assert_eq!(missing.error_type, "SiteReadThrottled");
        assert_eq!(
            missing.message,
            "Native read requires an explicit owner and device"
        );

        let cd = p.admit("41", "dev1", "xhs", 5.0, 999.0, 100.0).unwrap();
        assert_eq!(cd, 600.0);

        let paced = p.admit("41", "dev1", "xhs", 5.0, 60.0, 102.0).unwrap_err();
        assert_eq!(paced.error_type, "SiteReadThrottled");
        assert_eq!(
            paced.message,
            "Native site is paced or cooling down; retry later, not through another transport"
        );

        // Blocked settle triggers cooldown immediately.
        p.settle("41", "dev1", "xhs", 60.0, false, true, 105.0);
        let cooled = p.admit("41", "dev1", "xhs", 5.0, 60.0, 130.0).unwrap_err();
        assert_eq!(cooled.error_type, "SiteReadThrottled");
        assert_eq!(
            p.admit("41", "dev1", "xhs", 5.0, 60.0, 166.0).unwrap(),
            60.0
        );

        // Three consecutive empty settles trigger cooldown; non-empty resets the streak.
        p.settle("41", "dev1", "xhs", 40.0, true, false, 167.0);
        p.settle("41", "dev1", "xhs", 40.0, true, false, 168.0);
        p.settle("41", "dev1", "xhs", 40.0, false, false, 169.0);
        assert_eq!(
            p.admit("41", "dev1", "xhs", 5.0, 40.0, 175.0).unwrap(),
            40.0
        );
        p.settle("41", "dev1", "xhs", 40.0, true, false, 176.0);
        p.settle("41", "dev1", "xhs", 40.0, true, false, 177.0);
        p.settle("41", "dev1", "xhs", 40.0, true, false, 178.0);
        let empty_cd = p.admit("41", "dev1", "xhs", 5.0, 40.0, 200.0).unwrap_err();
        assert_eq!(empty_cd.error_type, "SiteReadThrottled");

        // Entries older than PACING_TTL (900s) are evicted.
        assert_eq!(
            p.admit("41", "dev1", "xhs", 5.0, 40.0, 1200.0).unwrap(),
            40.0
        );
        p.clear();
        assert_eq!(
            p.admit("41", "dev1", "xhs", 5.0, 40.0, 1201.0).unwrap(),
            40.0
        );
    }

    #[test]
    fn passive_commands_quota_projection_and_recovery_helpers_preserve_contracts() {
        assert!(PASSIVE_COMMANDS.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(is_passive_queue_command(None), None);
        assert_eq!(is_passive_queue_command(Some("list_tabs")), Some(true));
        assert_eq!(is_passive_queue_command(Some("page_click")), Some(false));

        assert_eq!(normalize_credit_hub_quota(None).unwrap(), None);
        assert_eq!(normalize_credit_hub_quota(Some(&json!({}))).unwrap(), None);
        let quota = normalize_credit_hub_quota(Some(&json!({
            "total": "100",
            "used": 25,
            "remaining": 75,
            "fetchedAt": 1700000,
            "fetched_at": 1000,
        })))
        .unwrap()
        .unwrap();
        assert_eq!(
            quota,
            json!({"total": 100, "used": 25, "remaining": 75, "fetched_at": 1700000})
        );
        let bad_quota = normalize_credit_hub_quota(Some(&json!({"total": "not-int"}))).unwrap_err();
        assert_eq!(bad_quota.error_type, "BadRequest");
        assert_eq!(
            bad_quota.extra.as_ref().unwrap().field.as_deref(),
            Some("creditHubQuota")
        );

        let poll_ok = validate_mark_poll(
            " dev-1 ",
            " 41 ",
            Some(&json!(2)),
            Some(&json!(["tabs", "read"])),
            &"p".repeat(100),
            Some(&json!({"total": 10, "used": 1, "remaining": 9, "fetched_at": 50})),
        )
        .unwrap();
        assert_eq!(poll_ok["client_id"], "dev-1");
        assert_eq!(poll_ok["profile"].as_str().unwrap().len(), 80);
        assert_eq!(poll_ok["credit_hub_quota"]["remaining"], 9);

        let mut clients = Map::new();
        clients.insert(
            "live-old-quota".into(),
            json!({
                "owner_user_id": "41",
                "last_poll": 95.0,
                "credit_hub_quota": {"total": 10, "used": 5, "remaining": 5, "fetched_at": 100},
            }),
        );
        clients.insert(
            "live-new-quota".into(),
            json!({
                "owner_user_id": "41",
                "last_poll": 99.0,
                "credit_hub_quota": {"total": 10, "used": 2, "remaining": 8, "fetched_at": 200},
            }),
        );
        clients.insert(
            "stale".into(),
            json!({
                "owner_user_id": "41",
                "last_poll": 80.0,
                "credit_hub_quota": {"total": 10, "used": 0, "remaining": 10, "fetched_at": 999},
            }),
        );
        clients.insert(
            "other-owner".into(),
            json!({"owner_user_id": "99", "last_poll": 99.5}),
        );

        let projected = project_connected_clients(&clients, Some("41"), 100.0);
        assert_eq!(projected.len(), 2);
        assert!(
            projected
                .iter()
                .all(|row| row["owner_user_id"] == "41"
                    && row["seconds_ago"].as_f64().unwrap() < 15.0)
        );
        assert_eq!(
            select_best_credit_hub_quota(&clients, "41", 100.0).unwrap()["fetched_at"],
            200
        );
        assert!(has_retained_client(&clients, "41", 100.0, 25.0));
        assert!(!has_retained_client(&clients, "0", 100.0, 25.0));
        assert!(is_extension_connected(
            clients.get("live-new-quota"),
            "41",
            100.0
        ));
        assert!(!is_extension_connected(clients.get("stale"), "41", 100.0));

        let notes = project_recovery_notes(
            &[
                json!({"owner": "41", "client_id": "older", "last_seen": 90.0, "fail_count": 2, "protocol_version": 1, "reason": "v1"}),
                json!({"owner": "41", "client_id": "newer", "last_seen": 98.0, "fail_count": 1, "protocol_version": 1, "reason": "v1"}),
                json!({"owner": "41", "client_id": "expired", "last_seen": 10.0, "fail_count": 5}),
                json!({"owner": "99", "client_id": "foreign", "last_seen": 99.0, "fail_count": 1}),
            ],
            "41",
            30.0,
            100.0,
            true,
        )
        .unwrap();
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0]["client_id"], "newer");
        assert_eq!(notes[1]["client_id"], "older");
        assert_eq!(notes[0]["reason"], "v1");

        assert_eq!(validate_locked_out_entry(" ", "41", "1.0").unwrap(), None);
        assert_eq!(
            validate_incompatible_entry("c1", "41", "1.2", Some(&json!("1")), "")
                .unwrap()
                .unwrap()["reason"],
            "incompatible browser protocol"
        );
    }
}
