//! Stateful & policy utilities: browser timings (`metrics.py`), poll admission HMAC fingerprinting
//! (`poll_admission.py`), site pacing (`site_pacing.py`), and queue registry/operator-ban rules
//! (`queue/_operator_ban.py`, `queue/_registry.py`).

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
//  3. Site Pacing (`lib/browser/site_pacing.py`)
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
//  4. Queue Operator Ban & Registry Policy (`queue/_operator_ban.py`, `queue/_registry.py`)
// ═══════════════════════════════════════════════════════

const PASSIVE_COMMANDS: &[&str] = &[
    "close_tab",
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_poll_admission_and_timings() {
        let mut adm = PollAdmissionInstance::new();
        let (id, fp) = adm.enter("secret-token");
        assert_eq!(fp.len(), 32);
        adm.admit_owner(&id, "41").unwrap();
        assert!(adm.admit_owner(&id, "42").is_err());
        assert_eq!(adm.snapshot()["activeOwners"], 1);
        adm.release(&id).unwrap();
        assert_eq!(adm.snapshot()["active"], 0);

        let s1 = normalize_timing_sample(1.0, 10.0, Some(5.0), false, "read");
        let sum = summarize_timings(&[s1], 0);
        assert_eq!(sum["command_count"], 1);
        assert_eq!(sum["by_phase"]["read"]["commands"], 1);
    }

    #[test]
    fn test_site_pacing() {
        let mut p = SitePacingState::new();
        let cd = p.admit("41", "dev1", "xhs", 5.0, 60.0, 100.0).unwrap();
        assert_eq!(cd, 60.0);
        assert!(p.admit("41", "dev1", "xhs", 5.0, 60.0, 102.0).is_err());
        p.settle("41", "dev1", "xhs", 60.0, false, true, 105.0);
        assert!(p.admit("41", "dev1", "xhs", 5.0, 60.0, 130.0).is_err());
        assert!(p.admit("41", "dev1", "xhs", 5.0, 60.0, 166.0).is_ok());
    }
}
