//! Production quota watch: per-AppId per-minute limit sliding-window episode
//! detector, horizon timer planner, and Watchdog transition formatter.
//!
//! Pure-Rust authority for `lib/llm_dispatch/quota_watch.py`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::model_policy::median_f64;

pub const WINDOW_S: f64 = 60.0;
pub const CLOSE_RECOVERED: &str = "recovered";
pub const CLOSE_LAPSED: &str = "lapsed";

static MINUTE_LIMIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"App:\*+([0-9A-Za-z]+)在模型:\S+?(每分钟请求次数超过限制|的tpm超过限制)").unwrap()
});

/// `'rpm'` or `'tpm'` when a 429 body names the gateway's per-AppId minute limit.
pub fn minute_limit(message: &str) -> Option<&'static str> {
    let caps = MINUTE_LIMIT_RE.captures(message)?;
    let kind = caps.get(2)?.as_str();
    if kind.starts_with("每分钟") {
        Some("rpm")
    } else {
        Some("tpm")
    }
}

/// Extract masked AppId tail from a 429 body (fallback when `slot.api_key` is empty).
pub fn extract_masked_appid_tail(message: &str) -> String {
    let Some(caps) = MINUTE_LIMIT_RE.captures(message) else {
        return String::new();
    };
    let token = caps.get(1).map(|m| m.as_str()).unwrap_or("");
    let chars: Vec<char> = token.chars().collect();
    let start = chars.len().saturating_sub(4);
    chars[start..].iter().collect()
}

pub fn lane_digest(identity: &(String, String, String)) -> String {
    // Matches Python `hashlib.sha256(json.dumps(ref.identity, ensure_ascii=False).encode()).hexdigest()[:16]`
    // Note Python's default separator is `", "` inside arrays!
    let a = serde_json::to_string(&identity.0).unwrap_or_default();
    let b = serde_json::to_string(&identity.1).unwrap_or_default();
    let c = serde_json::to_string(&identity.2).unwrap_or_default();
    let py_json = format!("[{a}, {b}, {c}]");
    let mut hasher = Sha256::new();
    hasher.update(py_json.as_bytes());
    hex::encode(hasher.finalize())[..16].to_owned()
}

fn to_ms(seconds: f64) -> i64 {
    (seconds * 1000.0) as i64
}

fn format_hold(ms: f64) -> String {
    format!("{:.1} s", ms / 1000.0)
}

/// Howard Hinnant civil-from-days UTC formatter matching Python `strftime('%Y-%m-%d %H:%M:%S')`.
pub fn format_utc(seconds: f64) -> String {
    let total_us = (seconds * 1_000_000.0).round() as i64;
    let total_secs = total_us.div_euclid(1_000_000);
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }
    format!("{y:04}-{m:02}-{d:02} {hour:02}:{minute:02}:{second:02}")
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LaneRefInput {
    pub provider_id: String,
    pub credential: String,
    pub key_tail: String,
    pub model: String,
}

impl LaneRefInput {
    pub fn identity(&self) -> (String, String, String) {
        (
            self.provider_id.clone(),
            self.credential.clone(),
            self.model.clone(),
        )
    }
}

#[derive(Clone, Debug)]
struct WatchEvent {
    at: f64,
    owner: Option<i64>,
    limit: Option<String>,
    wait_ms: f64,
    ttft_ms: Option<f64>,
    retry_after_s: Option<f64>,
}

impl WatchEvent {
    fn horizon(&self, window_s: f64) -> f64 {
        let win = if window_s > 0.0 && window_s.is_finite() {
            window_s
        } else {
            WINDOW_S
        };
        let hold = match self.retry_after_s {
            Some(ra) if ra > win => ra,
            _ => win,
        };
        self.at + hold
    }
}

struct WindowSummary {
    accepted: usize,
    rejected: usize,
    production_accepted: usize,
    production_rejected: usize,
    production_held: usize,
    longest_wait_ms: f64,
    rpm: usize,
    tpm: usize,
    ttfts: Vec<f64>,
    first_rejection_at: f64,
    last_rejection_at: f64,
    rejection_owners: Vec<i64>,
}

impl WindowSummary {
    fn of(events: &VecDeque<WatchEvent>) -> Self {
        let mut accepted = 0usize;
        let mut rejected = 0usize;
        let mut production_total = 0usize;
        let mut production_rejected = 0usize;
        let mut production_held = 0usize;
        let mut longest_wait_ms = 0.0f64;
        let mut rpm = 0usize;
        let mut tpm = 0usize;
        let mut ttfts = Vec::new();
        let mut first_rejection_at = 0.0f64;
        let mut last_rejection_at = 0.0f64;
        let mut rejection_owners = Vec::new();

        for ev in events {
            let is_rej = ev.limit.is_some();
            if is_rej {
                rejected += 1;
            } else {
                accepted += 1;
            }
            if let Some(owner) = ev.owner {
                production_total += 1;
                if ev.wait_ms > 0.0 {
                    production_held += 1;
                    if ev.wait_ms > longest_wait_ms {
                        longest_wait_ms = ev.wait_ms;
                    }
                }
                if let Some(ref lim) = ev.limit {
                    if production_rejected == 0 {
                        first_rejection_at = ev.at;
                    }
                    last_rejection_at = ev.at;
                    production_rejected += 1;
                    if lim == "rpm" {
                        rpm += 1;
                    } else if lim == "tpm" {
                        tpm += 1;
                    }
                    if !rejection_owners.contains(&owner) {
                        rejection_owners.push(owner);
                    }
                } else if let Some(ttft) = ev.ttft_ms {
                    ttfts.push(ttft);
                }
            }
        }
        Self {
            accepted,
            rejected,
            production_accepted: production_total - production_rejected,
            production_rejected,
            production_held,
            longest_wait_ms,
            rpm,
            tpm,
            ttfts,
            first_rejection_at,
            last_rejection_at,
            rejection_owners,
        }
    }
}

#[derive(Clone, Debug)]
struct Episode {
    opened_at: f64,
    first_rejected_at: f64,
    last_rejected_at: f64,
    production_rejected: usize,
    held: usize,
    longest_wait_ms: f64,
    horizon: f64,
    /// Ordered owner list preserving insertion order.
    owners: Vec<i64>,
    production_accepted_since: usize,
    auxiliary_accepted_since: usize,
    timer_at: Option<f64>,
}

impl Episode {
    fn note(&mut self, ev: &WatchEvent, window_s: f64) {
        if ev.limit.is_some() {
            self.horizon = self.horizon.max(ev.horizon(window_s));
            self.production_accepted_since = 0;
            self.auxiliary_accepted_since = 0;
            if ev.owner.is_none() {
                return;
            }
            self.production_rejected += 1;
            self.last_rejected_at = ev.at;
        } else if ev.owner.is_none() {
            self.auxiliary_accepted_since += 1;
            return;
        } else {
            self.production_accepted_since += 1;
        }
        if ev.wait_ms > 0.0 {
            self.held += 1;
            if ev.wait_ms > self.longest_wait_ms {
                self.longest_wait_ms = ev.wait_ms;
            }
        }
    }
}

#[derive(Clone, Debug)]
struct Lane {
    provider_id: String,
    credential: String,
    key_tail: String,
    model: String,
    digest: String,
    events: VecDeque<WatchEvent>,
    clean_capacity: usize,
    production_rejected_total: usize,
    auxiliary_rejected_total: usize,
    episode: Option<Episode>,
}

impl Lane {
    fn prune(&mut self, now: f64, window_s: f64) {
        let win = if window_s > 0.0 && window_s.is_finite() {
            window_s
        } else {
            WINDOW_S
        };
        while let Some(front) = self.events.front() {
            if front.at <= now - win {
                self.events.pop_front();
            } else {
                break;
            }
        }
    }
}

/// Output of every state-changing `QuotaWatchEngine` call: transitions to publish
/// plus any new horizon timers `(delay_s, fire_at)` the Python shell should arm.
#[derive(Clone, Debug)]
pub struct WatchOutput {
    pub transitions: Vec<Value>,
    pub arm_timers: Vec<(f64, f64)>,
}

#[derive(Clone, Debug, Default)]
pub struct QuotaWatchEngine {
    lanes: BTreeMap<(String, String, String), Lane>,
    has_scheduler: bool,
}

impl QuotaWatchEngine {
    pub fn new(has_scheduler: bool) -> Self {
        Self {
            lanes: BTreeMap::new(),
            has_scheduler,
        }
    }

    fn maybe_arm(&self, episode: &mut Episode, now: f64, arm_timers: &mut Vec<(f64, f64)>) {
        if !self.has_scheduler {
            return;
        }
        if episode.timer_at == Some(episode.horizon) {
            return;
        }
        if let Some(t) = episode.timer_at {
            if t < episode.horizon {
                return;
            }
        }
        let at = episode.horizon;
        episode.timer_at = Some(at);
        arm_timers.push(((at - now).max(0.0), at));
    }

    fn close_due_inner(&mut self, now: f64, reporter: &str) -> WatchOutput {
        let mut transitions = Vec::new();
        let mut arm_timers = Vec::new();
        let keys: Vec<_> = self.lanes.keys().cloned().collect();
        for key in keys {
            let due = self
                .lanes
                .get(&key)
                .and_then(|l| l.episode.as_ref())
                .map(|ep| now >= ep.horizon);
            match due {
                Some(true) => {
                    let lane = self.lanes.get_mut(&key).unwrap();
                    let ep = lane.episode.take().unwrap();
                    for &owner in &ep.owners {
                        transitions.push(build_close_transition(lane, &ep, owner, now, reporter));
                    }
                }
                Some(false) => {
                    let has_sched = self.has_scheduler;
                    let lane = self.lanes.get_mut(&key).unwrap();
                    if let Some(ref mut ep) = lane.episode {
                        if has_sched
                            && ep.timer_at != Some(ep.horizon)
                            && !ep.timer_at.is_some_and(|t| t < ep.horizon)
                        {
                            let at = ep.horizon;
                            ep.timer_at = Some(at);
                            arm_timers.push(((at - now).max(0.0), at));
                        }
                    }
                }
                None => {}
            }
        }
        WatchOutput {
            transitions,
            arm_timers,
        }
    }

    pub fn open_appids(
        &mut self,
        now: f64,
        reporter: &str,
    ) -> (Vec<(String, String)>, WatchOutput) {
        let out = self.close_due_inner(now, reporter);
        let mut set = BTreeSet::new();
        for lane in self.lanes.values() {
            if lane.episode.is_some() {
                set.insert((lane.provider_id.clone(), lane.credential.clone()));
            }
        }
        (set.into_iter().collect(), out)
    }

    pub fn settle(&mut self, now: f64, reporter: &str) -> WatchOutput {
        self.close_due_inner(now, reporter)
    }

    pub fn on_timer(&mut self, at: f64, now: f64, reporter: &str) -> WatchOutput {
        for lane in self.lanes.values_mut() {
            if let Some(ref mut ep) = lane.episode {
                if ep.timer_at == Some(at) {
                    ep.timer_at = None;
                }
            }
        }
        self.close_due_inner(now, reporter)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn observe(
        &mut self,
        lane_ref: &LaneRefInput,
        now: f64,
        owner: Option<i64>,
        limit: Option<String>,
        queue_wait_ms: f64,
        ttft_ms: Option<f64>,
        retry_after_s: Option<f64>,
        reporter: &str,
        window_s: f64,
    ) -> WatchOutput {
        let win = if window_s > 0.0 && window_s.is_finite() {
            window_s
        } else {
            WINDOW_S
        };
        let identity = lane_ref.identity();
        if !self.lanes.contains_key(&identity) {
            let digest = lane_digest(&identity);
            self.lanes.insert(
                identity.clone(),
                Lane {
                    provider_id: lane_ref.provider_id.clone(),
                    credential: lane_ref.credential.clone(),
                    key_tail: lane_ref.key_tail.clone(),
                    model: lane_ref.model.clone(),
                    digest,
                    events: VecDeque::new(),
                    clean_capacity: 0,
                    production_rejected_total: 0,
                    auxiliary_rejected_total: 0,
                    episode: None,
                },
            );
        }

        let event = WatchEvent {
            at: now,
            owner,
            limit,
            wait_ms: queue_wait_ms.max(0.0),
            ttft_ms,
            retry_after_s,
        };

        let window = {
            let lane = self.lanes.get_mut(&identity).unwrap();
            lane.events.push_back(event.clone());
            if event.limit.is_some() {
                if event.owner.is_none() {
                    lane.auxiliary_rejected_total += 1;
                } else {
                    lane.production_rejected_total += 1;
                }
            }
            lane.prune(event.at, win);
            let w = WindowSummary::of(&lane.events);
            if w.rejected == 0 {
                lane.clean_capacity = lane.clean_capacity.max(w.accepted);
            }
            if event.limit.is_none() {
                if let Some(ref mut ep) = lane.episode {
                    ep.note(&event, win);
                }
            }
            w
        };

        let mut out = self.close_due_inner(event.at, reporter);
        let has_episode = self.lanes[&identity].episode.is_some();

        if !has_episode {
            if window.production_rejected > 0 && window.production_held > 0 {
                let (horizon, last_rejection, prod_since, aux_since) = {
                    let lane = &self.lanes[&identity];
                    let horizon = lane
                        .events
                        .iter()
                        .filter(|e| e.limit.is_some())
                        .map(|e| e.horizon(win))
                        .fold(f64::NEG_INFINITY, f64::max);
                    let last_rej = lane
                        .events
                        .iter()
                        .filter(|e| e.limit.is_some())
                        .map(|e| e.at)
                        .fold(f64::NEG_INFINITY, f64::max);
                    let mut p_since = 0usize;
                    let mut a_since = 0usize;
                    for e in &lane.events {
                        if e.at > last_rej && e.limit.is_none() {
                            if e.owner.is_none() {
                                a_since += 1;
                            } else {
                                p_since += 1;
                            }
                        }
                    }
                    (horizon, last_rej, p_since, a_since)
                };
                let _ = last_rejection;
                let mut ep = Episode {
                    opened_at: event.at,
                    first_rejected_at: window.first_rejection_at,
                    last_rejected_at: window.last_rejection_at,
                    production_rejected: window.production_rejected,
                    held: window.production_held,
                    longest_wait_ms: window.longest_wait_ms,
                    horizon,
                    owners: window.rejection_owners.clone(),
                    production_accepted_since: prod_since,
                    auxiliary_accepted_since: aux_since,
                    timer_at: None,
                };
                self.maybe_arm(&mut ep, event.at, &mut out.arm_timers);
                self.lanes.get_mut(&identity).unwrap().episode = Some(ep);
                let evidence = self.build_evidence(&identity, &window, event.at, win);
                let lane = &self.lanes[&identity];
                let ep_ref = lane.episode.as_ref().unwrap();
                for &ow in &window.rejection_owners {
                    out.transitions
                        .push(build_open_transition(lane, ep_ref, ow, &evidence, reporter));
                }
            }
            return out;
        }

        if event.limit.is_none() {
            return out;
        }

        let need_new_owner = {
            let has_sched = self.has_scheduler;
            let lane = self.lanes.get_mut(&identity).unwrap();
            let ep = lane.episode.as_mut().unwrap();
            ep.note(&event, win);
            if has_sched
                && ep.timer_at != Some(ep.horizon)
                && !ep.timer_at.is_some_and(|t| t < ep.horizon)
            {
                let at = ep.horizon;
                ep.timer_at = Some(at);
                out.arm_timers.push(((at - event.at).max(0.0), at));
            }
            match event.owner {
                Some(ow) if !ep.owners.contains(&ow) => {
                    ep.owners.push(ow);
                    Some(ow)
                }
                _ => None,
            }
        };

        if let Some(ow) = need_new_owner {
            let evidence = self.build_evidence(&identity, &window, event.at, win);
            let lane = &self.lanes[&identity];
            let ep_ref = lane.episode.as_ref().unwrap();
            out.transitions
                .push(build_open_transition(lane, ep_ref, ow, &evidence, reporter));
        }

        out
    }

    fn build_evidence(
        &mut self,
        target_id: &(String, String, String),
        window: &WindowSummary,
        now: f64,
        window_s: f64,
    ) -> Value {
        let target_prov = self.lanes[target_id].provider_id.clone();
        let target_model = self.lanes[target_id].model.clone();
        let mut others = Vec::new();
        for (id, other) in self.lanes.iter_mut() {
            if id == target_id || other.provider_id != target_prov || other.model != target_model {
                continue;
            }
            other.prune(now, window_s);
            if !other.events.is_empty() {
                let counts = WindowSummary::of(&other.events);
                others.push(json!({
                    "keyTail": other.key_tail,
                    "accepted": counts.accepted,
                    "rejected": counts.rejected,
                }));
            }
        }
        others.sort_by(|a, b| {
            a.get("keyTail")
                .and_then(Value::as_str)
                .unwrap_or("")
                .cmp(b.get("keyTail").and_then(Value::as_str).unwrap_or(""))
        });
        let clean_capacity = self.lanes[target_id].clean_capacity;
        let ttft_median = median_f64(&window.ttfts);
        let ttft_max = window.ttfts.iter().copied().reduce(f64::max);

        json!({
            "window": {"startMs": to_ms(now - window_s), "endMs": to_ms(now)},
            "production": {
                "accepted": window.production_accepted,
                "rejected": window.production_rejected,
                "held": window.production_held,
                "longestWaitMs": window.longest_wait_ms,
                "ttftMedianMs": ttft_median,
                "ttftMaxMs": ttft_max,
            },
            "auxiliary": {
                "accepted": window.accepted - window.production_accepted,
                "rejected": window.rejected - window.production_rejected,
            },
            "limits": {"rpm": window.rpm, "tpm": window.tpm},
            "ownAnswered": window.accepted + window.rejected,
            "cleanCapacity": clean_capacity,
            "otherAppIds": others,
        })
    }

    pub fn snapshot(
        &mut self,
        now: f64,
        reporter: &str,
        window_s: f64,
    ) -> (Vec<Value>, WatchOutput) {
        let out = self.close_due_inner(now, reporter);
        let mut rows = Vec::new();
        for lane in self.lanes.values_mut() {
            lane.prune(now, window_s);
            let ep_json = match lane.episode {
                None => Value::Null,
                Some(ref ep) => {
                    let mut sorted_owners = ep.owners.clone();
                    sorted_owners.sort();
                    json!({
                        "openedAtMs": to_ms(ep.opened_at),
                        "owners": sorted_owners,
                    })
                }
            };
            rows.push(json!({
                "providerId": lane.provider_id,
                "keyTail": lane.key_tail,
                "model": lane.model,
                "windowEvents": lane.events.len(),
                "cleanCapacity": lane.clean_capacity,
                "productionRejectedTotal": lane.production_rejected_total,
                "auxiliaryRejectedTotal": lane.auxiliary_rejected_total,
                "episode": ep_json,
            }));
        }
        (rows, out)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn observe_event(
        &mut self,
        event_kind: &str,
        provider_id: &str,
        credential: &str,
        api_key_or_tail: &str,
        model: &str,
        message: &str,
        owner: Option<i64>,
        queue_wait_ms: f64,
        ttft_ms: Option<f64>,
        retry_after_s: Option<f64>,
        now: f64,
        reporter: &str,
        window_s: f64,
    ) -> Value {
        let limit = if event_kind == "rejection" {
            match minute_limit(message) {
                Some(lim) => Some(lim.to_owned()),
                None => {
                    return json!({
                        "observed": false,
                        "limit": Value::Null,
                        "transitions": [],
                        "arm_timers": [],
                    });
                }
            }
        } else {
            None
        };

        let mut tail_chars: Vec<char> = api_key_or_tail.chars().rev().take(4).collect();
        tail_chars.reverse();
        let mut key_tail: String = tail_chars.into_iter().collect();
        if key_tail.is_empty() && !message.is_empty() {
            key_tail = extract_masked_appid_tail(message);
        }

        let lane_ref = LaneRefInput {
            provider_id: provider_id.to_owned(),
            credential: credential.to_owned(),
            key_tail,
            model: model.to_owned(),
        };
        let out = self.observe(
            &lane_ref,
            now,
            owner,
            limit.clone(),
            queue_wait_ms.max(0.0),
            ttft_ms,
            retry_after_s,
            reporter,
            window_s,
        );
        json!({
            "observed": true,
            "limit": limit,
            "transitions": out.transitions,
            "arm_timers": out.arm_timers,
        })
    }
}

fn open_detail(lane: &Lane, evidence: &Value) -> String {
    let prod = &evidence["production"];
    let aux = &evidence["auxiliary"];
    let win = &evidence["window"];
    let ttft = match prod["ttftMedianMs"].as_f64() {
        None => "none accepted".to_owned(),
        Some(med) => {
            let max_v = prod["ttftMaxMs"].as_f64().unwrap_or(med);
            format!("median {}, max {}", format_hold(med), format_hold(max_v))
        }
    };
    let others_list: Vec<String> = evidence["otherAppIds"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|entry| {
                    format!(
                        "…{} accepted {}, rejected {}",
                        entry["keyTail"].as_str().unwrap_or(""),
                        entry["accepted"].as_u64().unwrap_or(0),
                        entry["rejected"].as_u64().unwrap_or(0),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let others = if others_list.is_empty() {
        "none".to_owned()
    } else {
        others_list.join("; ")
    };

    let start_utc = format_utc(win["startMs"].as_i64().unwrap_or(0) as f64 / 1000.0);
    let end_utc = format_utc(win["endMs"].as_i64().unwrap_or(0) as f64 / 1000.0);

    [
        format!(
            "Conversation rounds on AppId …{} at provider {}, model {}, were rejected by the provider's per-AppId per-minute limit and held by the dispatcher.",
            lane.key_tail, lane.provider_id, lane.model
        ),
        format!(
            "Window {} to {} UTC (one provider minute): conversation rounds accepted {}, rejected {} (requests per minute {}, tokens per minute {}), held {} (longest hold {}); TTFT of accepted rounds {}. Auxiliary requests accepted {}, rejected {}.",
            start_utc,
            end_utc,
            prod["accepted"].as_u64().unwrap_or(0),
            prod["rejected"].as_u64().unwrap_or(0),
            evidence["limits"]["rpm"].as_u64().unwrap_or(0),
            evidence["limits"]["tpm"].as_u64().unwrap_or(0),
            prod["held"].as_u64().unwrap_or(0),
            format_hold(prod["longestWaitMs"].as_f64().unwrap_or(0.0)),
            ttft,
            aux["accepted"].as_u64().unwrap_or(0),
            aux["rejected"].as_u64().unwrap_or(0),
        ),
        format!(
            "Tofu's own load on this AppId and model: {} requests answered in the window; the most it accepted in one window without a rejection since this process started: {}.",
            evidence["ownAnswered"].as_u64().unwrap_or(0),
            evidence["cleanCapacity"].as_u64().unwrap_or(0),
        ),
        format!("Other AppIds serving {} in the window: {}.", lane.model, others),
    ]
    .join("\n")
}

fn build_open_transition(
    lane: &Lane,
    ep: &Episode,
    owner: i64,
    evidence: &Value,
    reporter: &str,
) -> Value {
    json!({
        "kind": "open",
        "owner": owner,
        "providerId": lane.provider_id,
        "lane": lane.digest,
        "credential": lane.credential,
        "reporter": reporter,
        "keyTail": lane.key_tail,
        "model": lane.model,
        "openedAtMs": to_ms(ep.opened_at),
        "evidence": evidence,
        "detail": open_detail(lane, evidence),
    })
}

fn build_close_transition(
    lane: &Lane,
    ep: &Episode,
    owner: i64,
    now: f64,
    reporter: &str,
) -> Value {
    let totals = json!({
        "productionRejected": ep.production_rejected,
        "held": ep.held,
        "longestWaitMs": ep.longest_wait_ms,
        "firstRejectedAtMs": to_ms(ep.first_rejected_at),
        "lastRejectedAtMs": to_ms(ep.last_rejected_at),
        "horizonMs": to_ms(ep.horizon),
        "productionAcceptedSince": ep.production_accepted_since,
        "auxiliaryAcceptedSince": ep.auxiliary_accepted_since,
    });
    let lane_name = format!(
        "AppId …{} ({}, model {})",
        lane.key_tail, lane.provider_id, lane.model
    );
    let (cause, outcome) = if ep.production_accepted_since > 0 {
        (
            CLOSE_RECOVERED,
            format!(
                "Recovered at {} UTC: conversation rounds on {lane_name} were accepted with no per-minute limit rejection for a full provider minute. ",
                format_utc(now)
            ),
        )
    } else {
        (
            CLOSE_LAPSED,
            format!(
                "Lapsed at {} UTC: no conversation round used {lane_name} in the provider minute (and any hold the provider named) after its last per-minute limit rejection, so none was rejected or held; auxiliary requests accepted on it meanwhile: {}. Tofu sent no probe to close this; the limit's state since is unobserved, and a new rejection of held rounds opens a new episode. ",
                format_utc(now),
                ep.auxiliary_accepted_since
            ),
        )
    };
    let resolution = format!(
        "{outcome}Episode from {} to {} UTC: {} conversation rounds rejected, {} held (longest hold {}).",
        format_utc(ep.first_rejected_at),
        format_utc(ep.last_rejected_at),
        ep.production_rejected,
        ep.held,
        format_hold(ep.longest_wait_ms),
    );
    json!({
        "kind": "close",
        "owner": owner,
        "providerId": lane.provider_id,
        "lane": lane.digest,
        "credential": lane.credential,
        "reporter": reporter,
        "keyTail": lane.key_tail,
        "model": lane.model,
        "openedAtMs": to_ms(ep.opened_at),
        "closedAtMs": to_ms(now),
        "cause": cause,
        "evidence": {"episode": totals},
        "resolution": resolution,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minute_limit_regex_detects_rpm_and_tpm() {
        assert_eq!(
            minute_limit("App:**4861在模型:hy4每分钟请求次数超过限制"),
            Some("rpm")
        );
        assert_eq!(
            minute_limit("App:**0733在模型:gpt-6-luna的tpm超过限制"),
            Some("tpm")
        );
        assert_eq!(minute_limit("insufficient_quota"), None);
        assert_eq!(
            extract_masked_appid_tail("App:**4861在模型:hy4每分钟请求次数超过限制"),
            "4861"
        );
    }

    #[test]
    fn utc_formatting_matches_python() {
        assert_eq!(format_utc(0.0), "1970-01-01 00:00:00");
        assert_eq!(format_utc(1_794_200_000.0), "2026-11-09 04:53:20");
    }

    #[test]
    fn episode_opens_on_held_rejection_and_closes_recovered() {
        let mut engine = QuotaWatchEngine::new(false);
        let lr = LaneRefInput {
            provider_id: "sankuai".into(),
            credential: "cred-1".into(),
            key_tail: "0733".into(),
            model: "claude-opus-5.5".into(),
        };
        let o1 = engine.observe(
            &lr,
            1000.0,
            Some(7),
            Some("rpm".into()),
            250.0,
            None,
            None,
            "rep1",
            WINDOW_S,
        );
        assert_eq!(o1.transitions.len(), 1);
        assert_eq!(o1.transitions[0]["kind"], json!("open"));

        let o2 = engine.observe(
            &lr,
            1020.0,
            Some(7),
            None,
            0.0,
            Some(500.0),
            None,
            "rep1",
            WINDOW_S,
        );
        assert!(o2.transitions.is_empty());

        let o3 = engine.settle(1060.0, "rep1");
        assert_eq!(o3.transitions.len(), 1);
        assert_eq!(o3.transitions[0]["kind"], json!("close"));
        assert_eq!(o3.transitions[0]["cause"], json!("recovered"));
    }
}
