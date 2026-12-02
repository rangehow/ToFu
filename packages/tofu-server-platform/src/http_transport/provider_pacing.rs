#![forbid(unsafe_code)]
//! Pure-Rust provider rate-limit signal parser and FIFO request pacer engine.
//!
//! Owns HTTP rate-limit header parsing (`Retry-After`, OpenAI `x-ratelimit-*`,
//! Anthropic `anthropic-ratelimit-*`, IETF `RateLimit-*` + `RateLimit-Policy`)
//! and the stateful `ProviderPacer` registry keyed by opaque handle IDs.

use crate::error::{RpcError, RpcResult};
use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::OnceLock;

/// Process-local registry of active `ProviderPacer` instances.
#[derive(Debug, Default)]
pub struct PacerRegistry {
    next_handle: u64,
    pacers: HashMap<u64, PacerEngine>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TicketState {
    Waiting,
    Granted,
    Cancelled,
    Rejected,
    Accepted,
}

impl TicketState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Granted => "granted",
            Self::Cancelled => "cancelled",
            Self::Rejected => "rejected",
            Self::Accepted => "accepted",
        }
    }
}

#[derive(Debug, Clone)]
struct TicketRecord {
    lane_id: u64,
    order: i64,
    state: TicketState,
    granted_at: Option<f64>,
    sent_at: Option<f64>,
    probe: bool,
}

#[derive(Debug, Clone)]
struct LaneState {
    window_s: f64,
    skew_s: f64,
    limit: Option<usize>,
    declared: bool,
    sent: Vec<u64>,
    waiting: Vec<u64>,
    hold_until: f64,
    next_probe_at: f64,
    touched: f64,
}

impl LaneState {
    fn new(window_s: f64, now: f64) -> Self {
        Self {
            window_s,
            skew_s: 0.0,
            limit: None,
            declared: false,
            sent: Vec::new(),
            waiting: Vec::new(),
            hold_until: 0.0,
            next_probe_at: 0.0,
            touched: now,
        }
    }

    fn occupancy_s(&self) -> f64 {
        self.window_s + self.skew_s
    }

    fn is_idle(&self, now: f64, tickets: &HashMap<u64, TicketRecord>) -> bool {
        if !self.waiting.is_empty() || now < self.hold_until {
            return false;
        }
        let cutoff = now - self.occupancy_s();
        self.sent.iter().all(|tid| {
            tickets
                .get(tid)
                .and_then(|t| t.sent_at)
                .is_none_or(|sent_at| sent_at <= cutoff)
        })
    }

    fn expire(&mut self, now: f64, tickets: &HashMap<u64, TicketRecord>) {
        let cutoff = now - self.occupancy_s();
        self.sent.retain(|tid| {
            tickets
                .get(tid)
                .and_then(|t| t.sent_at)
                .is_some_and(|sent_at| sent_at > cutoff)
        });
    }

    fn admissible_at(&self, mut at: f64, sent_at: &[f64], probe_at: f64) -> (f64, bool) {
        at = at.max(self.hold_until);
        let Some(limit) = self.limit else {
            return (at, false);
        };
        let occupancy = self.occupancy_s();
        let max_steps = sent_at.len().saturating_add(4);
        for _ in 0..max_steps {
            let cutoff = at - occupancy;
            let mut recent: Vec<f64> = sent_at
                .iter()
                .copied()
                .filter(|&moment| moment > cutoff)
                .collect();
            recent.sort_by(|a, b| a.total_cmp(b));
            if recent.len() < limit {
                return (at, false);
            }
            if !self.declared && probe_at <= at {
                return (at, true);
            }
            let free_at = recent[recent.len() - limit] + occupancy;
            let next_at = if self.declared {
                free_at
            } else {
                free_at.min(probe_at)
            };
            if next_at <= at {
                return (at, false);
            }
            at = next_at;
        }
        (at, false)
    }
}

#[derive(Debug, Default)]
struct PacerEngine {
    next_order: i64,
    next_ticket_id: u64,
    lane_order: Vec<u64>,
    lanes: HashMap<u64, LaneState>,
    tickets: HashMap<u64, TicketRecord>,
}

#[derive(Debug, Clone)]
struct GrantedInfo {
    ticket_id: u64,
    granted_at: f64,
    sent_at: f64,
    probe: bool,
}

impl GrantedInfo {
    fn to_json(&self) -> Value {
        json!({
            "ticket_id": self.ticket_id,
            "granted_at": self.granted_at,
            "sent_at": self.sent_at,
            "probe": self.probe,
        })
    }
}

impl PacerEngine {
    fn apply_wire_sends(&mut self, payload: &Value) {
        if let Some(items) = payload.get("wire_sends").and_then(Value::as_array) {
            for item in items {
                if let Some(pair) = item.as_array() {
                    if let (Some(tid), Some(ts)) = (
                        pair.first().and_then(Value::as_u64),
                        pair.get(1).and_then(Value::as_f64),
                    ) {
                        if let Some(ticket) = self.tickets.get_mut(&tid) {
                            if ticket.state == TicketState::Granted {
                                ticket.sent_at = Some(ticket.sent_at.map_or(ts, |p| p.max(ts)));
                            }
                        }
                    }
                }
            }
        }
    }

    fn move_lane_to_end(&mut self, lane_id: u64) {
        if let Some(pos) = self.lane_order.iter().position(|&id| id == lane_id) {
            self.lane_order.remove(pos);
        }
        self.lane_order.push(lane_id);
    }

    fn retire_idle(&mut self, now: f64, max_idle_lanes: usize, idle_ttl_s: f64) -> Vec<u64> {
        let idle: Vec<u64> = self
            .lane_order
            .iter()
            .copied()
            .filter(|lane_id| {
                self.lanes
                    .get(lane_id)
                    .is_some_and(|lane| lane.is_idle(now, &self.tickets))
            })
            .collect();
        let mut excess: isize = idle.len() as isize - max_idle_lanes as isize;
        let mut evicted = Vec::new();
        for lane_id in idle {
            let expired = self
                .lanes
                .get(&lane_id)
                .is_some_and(|lane| now - lane.touched >= idle_ttl_s);
            if excess > 0 || expired {
                if let Some(removed) = self.lanes.remove(&lane_id) {
                    for tid in removed.sent {
                        self.tickets.remove(&tid);
                    }
                    for tid in removed.waiting {
                        self.tickets.remove(&tid);
                    }
                }
                if let Some(pos) = self.lane_order.iter().position(|&id| id == lane_id) {
                    self.lane_order.remove(pos);
                }
                evicted.push(lane_id);
                excess -= 1;
            }
        }
        evicted
    }

    fn pump_lane(&mut self, lane_id: u64, now: f64) -> (Vec<GrantedInfo>, bool) {
        let Some(mut lane) = self.lanes.remove(&lane_id) else {
            return (Vec::new(), false);
        };
        lane.expire(now, &self.tickets);
        let mut granted_list = Vec::new();
        while !lane.waiting.is_empty() {
            let sent_at: Vec<f64> = lane
                .sent
                .iter()
                .filter_map(|tid| self.tickets.get(tid).and_then(|t| t.sent_at))
                .collect();
            let (due, probe) = lane.admissible_at(now, &sent_at, lane.next_probe_at);
            if due > now {
                break;
            }
            let tid = lane.waiting.remove(0);
            if let Some(ticket) = self.tickets.get_mut(&tid) {
                ticket.state = TicketState::Granted;
                ticket.probe = probe;
                ticket.granted_at = Some(now);
                ticket.sent_at = Some(now);
            }
            lane.sent.push(tid);
            if probe {
                lane.next_probe_at = now + lane.window_s;
            }
            granted_list.push(GrantedInfo {
                ticket_id: tid,
                granted_at: now,
                sent_at: now,
                probe,
            });
        }
        let changed = !granted_list.is_empty();
        self.lanes.insert(lane_id, lane);
        (granted_list, changed)
    }

    fn lane_sync(&self, lane_id: u64, now: f64) -> Value {
        let Some(lane) = self.lanes.get(&lane_id) else {
            return json!({
                "hold_until": 0.0,
                "synced_at": now,
                "earliest_due_at": Value::Null,
                "waiter_due": [],
                "admission_ready_at": now,
                "admission_valid_until": Value::Null,
            });
        };
        let cutoff = now - lane.occupancy_s();
        let mut sent_at: Vec<f64> = lane
            .sent
            .iter()
            .filter_map(|tid| self.tickets.get(tid).and_then(|t| t.sent_at))
            .filter(|&s| s > cutoff)
            .collect();
        let mut probe_at = lane.next_probe_at;
        let mut at = now;
        let mut waiter_due: Vec<Value> = Vec::with_capacity(lane.waiting.len());
        let mut earliest_due: Option<f64> = None;
        for &queued_id in &lane.waiting {
            let (next_at, probe) = lane.admissible_at(at, &sent_at, probe_at);
            at = next_at;
            if earliest_due.is_none() {
                earliest_due = Some(at);
            }
            waiter_due.push(json!([queued_id, at]));
            sent_at.push(at);
            if probe {
                probe_at = at + lane.window_s;
            }
        }
        let (admission_ready_at, _) = lane.admissible_at(at, &sent_at, probe_at);
        json!({
            "hold_until": lane.hold_until,
            "synced_at": now,
            "earliest_due_at": earliest_due,
            "waiter_due": waiter_due,
            "admission_ready_at": admission_ready_at,
            "admission_valid_until": earliest_due,
        })
    }

    fn join(
        &mut self,
        lane_id: u64,
        window_s: f64,
        order: Option<i64>,
        now: f64,
        max_idle_lanes: usize,
        idle_ttl_s: f64,
    ) -> RpcResult<Value> {
        if !(window_s.is_finite() && window_s > 0.0) {
            return Err(RpcError::value_error(format!(
                "invalid provider window: {window_s}"
            )));
        }
        let mut evicted = Vec::new();
        if let Some(lane) = self.lanes.get_mut(&lane_id) {
            if !lane.declared {
                lane.window_s = window_s;
            }
            self.move_lane_to_end(lane_id);
        } else {
            self.lanes.insert(lane_id, LaneState::new(window_s, now));
            self.lane_order.push(lane_id);
            evicted = self.retire_idle(now, max_idle_lanes, idle_ttl_s);
            self.move_lane_to_end(lane_id);
        }
        if let Some(lane) = self.lanes.get_mut(&lane_id) {
            lane.touched = now;
        }
        let assigned_order = match order {
            Some(o) => o,
            None => {
                let o = self.next_order;
                self.next_order = self.next_order.saturating_add(1);
                o
            }
        };
        self.next_ticket_id = self.next_ticket_id.saturating_add(1);
        let ticket_id = self.next_ticket_id;
        self.tickets.insert(
            ticket_id,
            TicketRecord {
                lane_id,
                order: assigned_order,
                state: TicketState::Waiting,
                granted_at: None,
                sent_at: None,
                probe: false,
            },
        );
        if let Some(lane) = self.lanes.get_mut(&lane_id) {
            let insert_pos = lane.waiting.partition_point(|tid| {
                self.tickets
                    .get(tid)
                    .is_some_and(|queued| queued.order <= assigned_order)
            });
            lane.waiting.insert(insert_pos, ticket_id);
        }
        let sync = self.lane_sync(lane_id, now);
        Ok(json!({
            "ticket_id": ticket_id,
            "order": assigned_order,
            "evicted_lane_ids": evicted,
            "sync": sync,
        }))
    }

    fn poll(&mut self, ticket_id: u64, now: f64) -> RpcResult<Value> {
        let Some(ticket) = self.tickets.get(&ticket_id) else {
            return Err(RpcError::runtime_error("unknown pacing ticket"));
        };
        if ticket.state == TicketState::Granted {
            return Ok(json!({
                "delay": 0.0,
                "already_granted": true,
                "granted": [],
                "changed": false,
            }));
        }
        if ticket.state != TicketState::Waiting {
            return Err(RpcError::runtime_error(format!(
                "pacing ticket is {}",
                ticket.state.as_str()
            )));
        }
        let lane_id = ticket.lane_id;
        if let Some(lane) = self.lanes.get_mut(&lane_id) {
            lane.touched = now;
        }
        let (granted, changed) = self.pump_lane(lane_id, now);
        let granted_json: Vec<Value> = granted.iter().map(GrantedInfo::to_json).collect();
        let sync = self.lane_sync(lane_id, now);
        if self
            .tickets
            .get(&ticket_id)
            .is_some_and(|t| t.state == TicketState::Granted)
        {
            return Ok(json!({
                "delay": 0.0,
                "already_granted": false,
                "granted": granted_json,
                "changed": changed,
                "sync": sync,
            }));
        }
        let due_at = sync
            .get("waiter_due")
            .and_then(Value::as_array)
            .and_then(|rows| {
                rows.iter().find_map(|row| {
                    let pair = row.as_array()?;
                    if pair.first()?.as_u64()? == ticket_id {
                        pair.get(1)?.as_f64()
                    } else {
                        None
                    }
                })
            })
            .ok_or_else(|| RpcError::runtime_error("pacing ticket is not queued on its lane"))?;
        Ok(json!({
            "delay": due_at - now,
            "already_granted": false,
            "granted": granted_json,
            "changed": changed,
            "sync": sync,
        }))
    }

    fn wire_send(&mut self, ticket_id: u64, now: f64) -> Value {
        if let Some((lane_id, updated)) = self.tickets.get_mut(&ticket_id).and_then(|ticket| {
            if ticket.state == TicketState::Granted {
                let updated = ticket.sent_at.map_or(now, |prev| prev.max(now));
                ticket.sent_at = Some(updated);
                Some((ticket.lane_id, updated))
            } else {
                None
            }
        }) {
            let sync = self.lane_sync(lane_id, now);
            return json!({ "sent_at": updated, "sync": sync });
        }
        json!({ "sent_at": Value::Null })
    }

    fn cancel(&mut self, ticket_id: u64, now: Option<f64>) -> Value {
        let Some((lane_id, is_waiting)) = self
            .tickets
            .get(&ticket_id)
            .map(|t| (t.lane_id, t.state == TicketState::Waiting))
        else {
            return json!({ "cancelled": false, "changed": false });
        };
        if !is_waiting {
            return json!({ "cancelled": false, "changed": false });
        }
        let Some(lane) = self.lanes.get_mut(&lane_id) else {
            return json!({ "cancelled": false, "changed": false });
        };
        if let Some(pos) = lane.waiting.iter().position(|&id| id == ticket_id) {
            lane.waiting.remove(pos);
        }
        if let Some(ticket) = self.tickets.get_mut(&ticket_id) {
            ticket.state = TicketState::Cancelled;
        }
        let sync = now.map(|ts| self.lane_sync(lane_id, ts));
        json!({ "cancelled": true, "changed": true, "sync": sync })
    }

    fn rejected(
        &mut self,
        ticket_id: u64,
        now: f64,
        signals: Option<&RateSignalsInput>,
        request_limit: bool,
    ) -> Value {
        let Some((lane_id, state, sent_at)) = self
            .tickets
            .get(&ticket_id)
            .map(|t| (t.lane_id, t.state, t.sent_at))
        else {
            return json!({ "rejected": false, "changed": false });
        };
        if state != TicketState::Granted || !self.lanes.contains_key(&lane_id) {
            return json!({ "rejected": false, "changed": false });
        }
        if let Some(ticket) = self.tickets.get_mut(&ticket_id) {
            ticket.state = TicketState::Rejected;
        }
        let Some(mut lane) = self.lanes.remove(&lane_id) else {
            return json!({ "rejected": false, "changed": false });
        };
        if let Some(pos) = lane.sent.iter().position(|&id| id == ticket_id) {
            lane.sent.remove(pos);
        }
        if let Some(sig) = signals {
            if let Some(w) = sig.window_s {
                if w != 0.0 && w.is_finite() {
                    lane.window_s = w;
                }
            }
        }
        let ticket_sent_at = sent_at.unwrap_or(now);
        lane.skew_s = (now - ticket_sent_at).max(0.0);
        let occupancy = lane.occupancy_s();
        let low = ticket_sent_at - occupancy;
        let admitted = lane
            .sent
            .iter()
            .filter(|tid| {
                self.tickets
                    .get(tid)
                    .and_then(|t| t.sent_at)
                    .is_some_and(|s| s > low && s <= ticket_sent_at)
            })
            .count();
        if let Some(sig) = signals {
            if let Some(limit) = sig.limit {
                if limit > 0 {
                    lane.limit = Some(limit);
                    lane.declared = true;
                }
            } else if request_limit && admitted > 0 && !lane.declared {
                lane.limit = Some(admitted);
            }
        } else if request_limit && admitted > 0 && !lane.declared {
            lane.limit = Some(admitted);
        }
        if lane.limit.is_some() {
            lane.next_probe_at = now + lane.window_s;
        }
        let mut max_hold: Option<f64> = None;
        if let Some(sig) = signals {
            if let Some(ra) = sig.retry_after_s {
                max_hold = Some(max_hold.map_or(ra, |prev| prev.max(ra)));
            }
            if sig.remaining == Some(0) {
                if let Some(rs) = sig.reset_s {
                    max_hold = Some(max_hold.map_or(rs, |prev| prev.max(rs)));
                }
            }
        }
        if let Some(hold) = max_hold {
            lane.hold_until = lane.hold_until.max(now + hold);
        }
        lane.expire(now, &self.tickets);
        self.lanes.insert(lane_id, lane);
        let sync = self.lane_sync(lane_id, now);
        json!({ "rejected": true, "changed": true, "sync": sync })
    }

    fn accepted(&mut self, ticket_id: u64, now: Option<f64>) -> Value {
        let Some((lane_id, state, probe)) = self
            .tickets
            .get(&ticket_id)
            .map(|t| (t.lane_id, t.state, t.probe))
        else {
            return json!({ "accepted": false, "changed": false });
        };
        if state != TicketState::Granted || !self.lanes.contains_key(&lane_id) {
            return json!({ "accepted": false, "changed": false });
        }
        if let Some(ticket) = self.tickets.get_mut(&ticket_id) {
            ticket.state = TicketState::Accepted;
        }
        let mut changed = false;
        if probe {
            if let Some(lane) = self.lanes.get_mut(&lane_id) {
                if !lane.declared {
                    lane.limit = None;
                    changed = true;
                }
            }
        }
        let sync = now.map(|ts| self.lane_sync(lane_id, ts));
        json!({ "accepted": true, "changed": changed, "sync": sync })
    }

    fn wait_cause(&self, lane_id: u64, now: f64) -> &'static str {
        if self
            .lanes
            .get(&lane_id)
            .is_some_and(|lane| lane.hold_until > now)
        {
            "quota"
        } else {
            "rate_limit"
        }
    }

    fn hold_remaining(&self, lane_id: u64, now: f64) -> f64 {
        self.lanes
            .get(&lane_id)
            .map_or(0.0, |lane| (lane.hold_until - now).max(0.0))
    }

    fn admission_delay(&self, lane_id: u64, now: f64) -> f64 {
        let Some(lane) = self.lanes.get(&lane_id) else {
            return 0.0;
        };
        let cutoff = now - lane.occupancy_s();
        let mut sent_at: Vec<f64> = lane
            .sent
            .iter()
            .filter_map(|tid| self.tickets.get(tid).and_then(|t| t.sent_at))
            .filter(|&s| s > cutoff)
            .collect();
        let mut probe_at = lane.next_probe_at;
        let mut at = now;
        for _ in 0..=lane.waiting.len() {
            let (next_at, probe) = lane.admissible_at(at, &sent_at, probe_at);
            at = next_at;
            sent_at.push(at);
            if probe {
                probe_at = at + lane.window_s;
            }
        }
        at - now
    }

    fn snapshot(&mut self, now: f64) -> Vec<Value> {
        let mut rows = Vec::new();
        let order = self.lane_order.clone();
        for lane_id in order {
            let Some(mut lane) = self.lanes.remove(&lane_id) else {
                continue;
            };
            lane.expire(now, &self.tickets);
            let idle = lane.is_idle(now, &self.tickets);
            if !(lane.limit.is_none() && idle) {
                let limit_source = if lane.declared {
                    Some("declared")
                } else if lane.limit.is_some_and(|l| l > 0) {
                    Some("learned")
                } else {
                    None
                };
                let hold_raw = (lane.hold_until - now).max(0.0);
                let hold_s = (hold_raw * 1000.0).round_ties_even() / 1000.0;
                rows.push(json!({
                    "lane_id": lane_id,
                    "limit": lane.limit,
                    "limit_source": limit_source,
                    "window_s": lane.window_s,
                    "in_window": lane.sent.len(),
                    "waiting": lane.waiting.len(),
                    "hold_s": hold_s,
                }));
            }
            self.lanes.insert(lane_id, lane);
        }
        rows
    }
}

#[derive(Debug, Default)]
struct RateSignalsInput {
    retry_after_s: Option<f64>,
    limit: Option<usize>,
    remaining: Option<i64>,
    reset_s: Option<f64>,
    window_s: Option<f64>,
}

impl RateSignalsInput {
    fn from_value(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        Some(Self {
            retry_after_s: obj.get("retry_after_s").and_then(Value::as_f64),
            limit: obj
                .get("limit")
                .and_then(Value::as_i64)
                .and_then(|n| usize::try_from(n).ok()),
            remaining: obj.get("remaining").and_then(Value::as_i64),
            reset_s: obj.get("reset_s").and_then(Value::as_f64),
            window_s: obj.get("window_s").and_then(Value::as_f64),
        })
    }
}

// ── Rate-limit header parsing ─────────────────────────────────────────

fn duration_part_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(\d+(?:\.\d+)?)(ms|h|m|s)").expect("valid duration regex"))
}

fn policy_window_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:^|;)\s*w\s*=\s*(\d+(?:\.\d+)?)").expect("valid policy regex"))
}

fn find_header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    if let Some((_, value)) = headers.iter().find(|(k, _)| k == name) {
        return Some(value.trim());
    }
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.trim())
}

fn parse_non_negative_int(value: Option<&str>) -> Option<i64> {
    let raw = value?;
    let first = raw.split(',').next()?.trim();
    let number = first.parse::<i64>().ok()?;
    (number >= 0).then_some(number)
}

fn parse_seconds(value: &str) -> Option<f64> {
    let number = value.trim().parse::<f64>().ok()?;
    (number.is_finite() && number >= 0.0).then_some(number)
}

fn parse_duration_s(value: &str) -> Option<f64> {
    if value.is_empty() {
        return None;
    }
    let mut reconstructed = String::new();
    let mut total = 0.0;
    let mut matched_any = false;
    for cap in duration_part_re().captures_iter(value) {
        let num_str = cap.get(1)?.as_str();
        let unit = cap.get(2)?.as_str();
        reconstructed.push_str(num_str);
        reconstructed.push_str(unit);
        let num: f64 = num_str.parse().ok()?;
        let mult = match unit {
            "h" => 3600.0,
            "m" => 60.0,
            "s" => 1.0,
            "ms" => 0.001,
            _ => return None,
        };
        total += num * mult;
        matched_any = true;
    }
    if !matched_any || reconstructed != value {
        return parse_seconds(value);
    }
    (total.is_finite() && total >= 0.0).then_some(total)
}

fn parse_until_s(value: &str, now_epoch: f64) -> Option<f64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let starts_with_year = trimmed.len() >= 4
        && trimmed.as_bytes()[..4]
            .iter()
            .all(|byte| byte.is_ascii_digit());
    let dt_utc: DateTime<Utc> = if starts_with_year {
        if let Ok(parsed) = DateTime::parse_from_rfc3339(trimmed) {
            parsed.with_timezone(&Utc)
        } else {
            let normalized = if let Some(stripped) = trimmed.strip_suffix('Z') {
                format!("{stripped}+00:00")
            } else {
                trimmed.to_string()
            };
            if let Ok(parsed) = DateTime::parse_from_str(&normalized, "%Y-%m-%d %H:%M:%S%.f%:z") {
                parsed.with_timezone(&Utc)
            } else if let Ok(parsed) =
                DateTime::parse_from_str(&normalized, "%Y-%m-%dT%H:%M:%S%.f%:z")
            {
                parsed.with_timezone(&Utc)
            } else if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S%.f")
                .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S%.f"))
                .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S"))
                .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S"))
            {
                naive.and_utc()
            } else if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
                date.and_hms_opt(0, 0, 0)?.and_utc()
            } else {
                return None;
            }
        }
    } else if let Ok(parsed) = DateTime::parse_from_rfc2822(trimmed) {
        parsed.with_timezone(&Utc)
    } else if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, "%a, %d %b %Y %H:%M:%S GMT")
        .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%A, %d-%b-%y %H:%M:%S GMT"))
        .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%a %b %e %H:%M:%S %Y"))
    {
        naive.and_utc()
    } else {
        return None;
    };
    let ts = dt_utc.timestamp() as f64 + (dt_utc.timestamp_subsec_nanos() as f64 / 1_000_000_000.0);
    Some((ts - now_epoch).max(0.0))
}

/// Parse provider rate-limit headers into a `RateSignals` JSON object or `null`.
pub fn parse_rate_signals(headers: &[(String, String)], now_epoch: f64) -> Value {
    let retry_after_s = find_header(headers, "Retry-After")
        .filter(|v| !v.is_empty())
        .and_then(|raw| parse_seconds(raw).or_else(|| parse_until_s(raw, now_epoch)));

    let mut limit: Option<i64> = None;
    let mut remaining: Option<i64> = None;
    let mut reset_s: Option<f64> = None;

    enum ResetParser {
        Duration,
        Until,
        Seconds,
    }
    let families = [
        (
            "x-ratelimit-limit-requests",
            "x-ratelimit-remaining-requests",
            "x-ratelimit-reset-requests",
            ResetParser::Duration,
        ),
        (
            "anthropic-ratelimit-requests-limit",
            "anthropic-ratelimit-requests-remaining",
            "anthropic-ratelimit-requests-reset",
            ResetParser::Until,
        ),
        (
            "RateLimit-Limit",
            "RateLimit-Remaining",
            "RateLimit-Reset",
            ResetParser::Seconds,
        ),
    ];

    for (limit_name, remaining_name, reset_name, kind) in families {
        limit = parse_non_negative_int(find_header(headers, limit_name));
        remaining = parse_non_negative_int(find_header(headers, remaining_name));
        reset_s = find_header(headers, reset_name)
            .filter(|v| !v.is_empty())
            .and_then(|raw| match kind {
                ResetParser::Duration => parse_duration_s(raw),
                ResetParser::Until => parse_until_s(raw, now_epoch),
                ResetParser::Seconds => parse_seconds(raw),
            });
        if limit.is_some() || remaining.is_some() || reset_s.is_some() {
            break;
        }
    }

    let window_s = find_header(headers, "RateLimit-Policy")
        .filter(|v| !v.is_empty())
        .and_then(|policy| {
            policy_window_re()
                .captures(policy)
                .and_then(|cap| cap.get(1))
                .and_then(|m| m.as_str().parse::<f64>().ok())
                .filter(|v| v.is_finite())
        });

    if limit == Some(0) {
        limit = None;
    }

    if retry_after_s.is_none()
        && limit.is_none()
        && remaining.is_none()
        && reset_s.is_none()
        && window_s.is_none()
    {
        return Value::Null;
    }

    let mut out = Map::new();
    out.insert(
        "retry_after_s".to_string(),
        retry_after_s.map_or(Value::Null, |v| json!(v)),
    );
    out.insert("limit".to_string(), limit.map_or(Value::Null, |v| json!(v)));
    out.insert(
        "remaining".to_string(),
        remaining.map_or(Value::Null, |v| json!(v)),
    );
    out.insert(
        "reset_s".to_string(),
        reset_s.map_or(Value::Null, |v| json!(v)),
    );
    out.insert(
        "window_s".to_string(),
        window_s.map_or(Value::Null, |v| json!(v)),
    );
    Value::Object(out)
}

// ── RPC dispatch ──────────────────────────────────────────────────────

fn req_u64(payload: &Value, key: &str) -> RpcResult<u64> {
    payload
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| RpcError::value_error(format!("missing u64 field {key}")))
}

fn req_f64(payload: &Value, key: &str) -> RpcResult<f64> {
    payload
        .get(key)
        .and_then(Value::as_f64)
        .ok_or_else(|| RpcError::value_error(format!("missing f64 field {key}")))
}

fn pacer_mut(registry: &mut PacerRegistry, handle: u64) -> RpcResult<&mut PacerEngine> {
    registry
        .pacers
        .get_mut(&handle)
        .ok_or_else(|| RpcError::key_error(format!("unknown pacer handle: {handle}")))
}

fn pacer_ref(registry: &PacerRegistry, handle: u64) -> RpcResult<&PacerEngine> {
    registry
        .pacers
        .get(&handle)
        .ok_or_else(|| RpcError::key_error(format!("unknown pacer handle: {handle}")))
}

pub fn dispatch(
    registry: &mut PacerRegistry,
    op: &str,
    payload: &Value,
) -> RpcResult<Option<Value>> {
    match op {
        "http_transport.parse_rate_signals" => {
            let now_epoch = req_f64(payload, "now_epoch")?;
            let pairs: Vec<(String, String)> = payload
                .get("headers")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| {
                            let pair = item.as_array()?;
                            if pair.len() < 2 {
                                return None;
                            }
                            let k = pair[0].as_str()?.to_string();
                            let v = pair[1].as_str()?.to_string();
                            Some((k, v))
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(Some(parse_rate_signals(&pairs, now_epoch)))
        }
        "http_transport.pacer_create" => {
            registry.next_handle = registry.next_handle.saturating_add(1);
            let handle = registry.next_handle;
            registry.pacers.insert(handle, PacerEngine::default());
            Ok(Some(json!({ "handle": handle })))
        }
        "http_transport.pacer_reset" => {
            let handle = req_u64(payload, "handle")?;
            let removed = registry.pacers.remove(&handle).is_some();
            Ok(Some(json!({ "removed": removed })))
        }
        "http_transport.pacer_join" => {
            let handle = match payload.get("handle").and_then(Value::as_u64) {
                Some(h) if h > 0 => h,
                _ => {
                    registry.next_handle = registry.next_handle.saturating_add(1);
                    let h = registry.next_handle;
                    registry.pacers.insert(h, PacerEngine::default());
                    h
                }
            };
            let lane_id = req_u64(payload, "lane_id")?;
            let window_s = req_f64(payload, "window_s")?;
            let now = req_f64(payload, "now")?;
            let order = payload.get("order").and_then(Value::as_i64);
            let max_idle_lanes = payload
                .get("max_idle_lanes")
                .and_then(Value::as_u64)
                .unwrap_or(64) as usize;
            let idle_ttl_s = payload
                .get("idle_ttl_s")
                .and_then(Value::as_f64)
                .unwrap_or(86_400.0);
            let engine = pacer_mut(registry, handle)?;
            engine.apply_wire_sends(payload);
            let mut out = engine.join(lane_id, window_s, order, now, max_idle_lanes, idle_ttl_s)?;
            if let Some(obj) = out.as_object_mut() {
                obj.insert("handle".to_string(), json!(handle));
            }
            Ok(Some(out))
        }
        "http_transport.pacer_poll" => {
            let handle = req_u64(payload, "handle")?;
            let ticket_id = req_u64(payload, "ticket_id")?;
            let now = req_f64(payload, "now")?;
            let engine = pacer_mut(registry, handle)?;
            engine.apply_wire_sends(payload);
            Ok(Some(engine.poll(ticket_id, now)?))
        }
        "http_transport.pacer_pump" => {
            let handle = req_u64(payload, "handle")?;
            let lane_id = req_u64(payload, "lane_id")?;
            let now = req_f64(payload, "now")?;
            let engine = pacer_mut(registry, handle)?;
            engine.apply_wire_sends(payload);
            let (granted, changed) = engine.pump_lane(lane_id, now);
            let sync = engine.lane_sync(lane_id, now);
            let granted_json: Vec<Value> = granted.iter().map(GrantedInfo::to_json).collect();
            Ok(Some(json!({
                "granted": granted_json,
                "changed": changed,
                "sync": sync,
            })))
        }
        "http_transport.pacer_cancel" => {
            let handle = req_u64(payload, "handle")?;
            let ticket_id = req_u64(payload, "ticket_id")?;
            let now = payload.get("now").and_then(Value::as_f64);
            let engine = pacer_mut(registry, handle)?;
            engine.apply_wire_sends(payload);
            Ok(Some(engine.cancel(ticket_id, now)))
        }
        "http_transport.pacer_wire_send" => {
            let handle = req_u64(payload, "handle")?;
            let ticket_id = req_u64(payload, "ticket_id")?;
            let now = req_f64(payload, "now")?;
            let engine = pacer_mut(registry, handle)?;
            Ok(Some(engine.wire_send(ticket_id, now)))
        }
        "http_transport.pacer_rejected" => {
            let handle = req_u64(payload, "handle")?;
            let ticket_id = req_u64(payload, "ticket_id")?;
            let now = req_f64(payload, "now")?;
            let signals = payload
                .get("signals")
                .and_then(RateSignalsInput::from_value);
            let request_limit = payload
                .get("request_limit")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let engine = pacer_mut(registry, handle)?;
            engine.apply_wire_sends(payload);
            Ok(Some(engine.rejected(
                ticket_id,
                now,
                signals.as_ref(),
                request_limit,
            )))
        }
        "http_transport.pacer_accepted" => {
            let handle = req_u64(payload, "handle")?;
            let ticket_id = req_u64(payload, "ticket_id")?;
            let now = payload.get("now").and_then(Value::as_f64);
            let engine = pacer_mut(registry, handle)?;
            engine.apply_wire_sends(payload);
            Ok(Some(engine.accepted(ticket_id, now)))
        }
        "http_transport.pacer_wait_cause" => {
            let handle = req_u64(payload, "handle")?;
            let lane_id = req_u64(payload, "lane_id")?;
            let now = req_f64(payload, "now")?;
            let engine = pacer_ref(registry, handle)?;
            Ok(Some(json!({ "cause": engine.wait_cause(lane_id, now) })))
        }
        "http_transport.pacer_hold_remaining" => {
            let handle = req_u64(payload, "handle")?;
            let lane_id = req_u64(payload, "lane_id")?;
            let now = req_f64(payload, "now")?;
            let engine = pacer_ref(registry, handle)?;
            Ok(Some(
                json!({ "seconds": engine.hold_remaining(lane_id, now) }),
            ))
        }
        "http_transport.pacer_admission_delay" => {
            let handle = req_u64(payload, "handle")?;
            let lane_id = req_u64(payload, "lane_id")?;
            let now = req_f64(payload, "now")?;
            let engine = pacer_mut(registry, handle)?;
            engine.apply_wire_sends(payload);
            Ok(Some(json!({
                "delay": engine.admission_delay(lane_id, now),
                "sync": engine.lane_sync(lane_id, now),
            })))
        }
        "http_transport.pacer_snapshot" => {
            let handle = req_u64(payload, "handle")?;
            let now = req_f64(payload, "now")?;
            let engine = pacer_mut(registry, handle)?;
            engine.apply_wire_sends(payload);
            Ok(Some(json!({ "rows": engine.snapshot(now) })))
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
        items
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn parses_all_provider_header_families() {
        let now = 1_794_524_400.0; // 2026-11-12T23:00:00Z
        let s1 = parse_rate_signals(&pairs(&[("Retry-After", "30")]), now);
        assert_eq!(s1["retry_after_s"], 30.0);

        let s2 = parse_rate_signals(
            &pairs(&[("retry-after", "Thu, 12 Nov 2026 23:00:30 GMT")]),
            now,
        );
        assert_eq!(s2["retry_after_s"], 30.0);

        let s3 = parse_rate_signals(
            &pairs(&[
                ("x-ratelimit-limit-requests", "60"),
                ("x-ratelimit-remaining-requests", "0"),
                ("x-ratelimit-reset-requests", "1m0.5s"),
            ]),
            now,
        );
        assert_eq!(s3["limit"], 60);
        assert_eq!(s3["remaining"], 0);
        assert_eq!(s3["reset_s"], 60.5);

        let s4 = parse_rate_signals(
            &pairs(&[
                ("x-ratelimit-reset-requests", "20ms"),
                ("x-ratelimit-limit-requests", "5"),
            ]),
            now,
        );
        assert_eq!(s4["limit"], 5);
        assert!((s4["reset_s"].as_f64().unwrap() - 0.02).abs() < 1e-9);

        let s5 = parse_rate_signals(
            &pairs(&[
                ("anthropic-ratelimit-requests-limit", "50"),
                ("anthropic-ratelimit-requests-remaining", "0"),
                ("anthropic-ratelimit-requests-reset", "2026-11-12T23:00:12Z"),
            ]),
            now,
        );
        assert_eq!(s5["limit"], 50);
        assert_eq!(s5["remaining"], 0);
        assert_eq!(s5["reset_s"], 12.0);

        let s6 = parse_rate_signals(
            &pairs(&[
                ("RateLimit-Limit", "10"),
                ("RateLimit-Remaining", "0"),
                ("RateLimit-Reset", "25"),
                ("RateLimit-Policy", "10;w=60"),
            ]),
            now,
        );
        assert_eq!(s6["limit"], 10);
        assert_eq!(s6["window_s"], 60.0);

        assert_eq!(
            parse_rate_signals(&pairs(&[("Content-Type", "application/json")]), now),
            Value::Null
        );
        assert_eq!(
            parse_rate_signals(&pairs(&[("Retry-After", "soon")]), now),
            Value::Null
        );
    }

    #[test]
    fn pacer_learns_limit_and_enforces_fifo() {
        let mut reg = PacerRegistry::default();
        let h = dispatch(&mut reg, "http_transport.pacer_create", &json!({}))
            .unwrap()
            .unwrap()["handle"]
            .as_u64()
            .unwrap();
        let mut now = 1000.0;
        for _ in 0..2 {
            let j = dispatch(
                &mut reg,
                "http_transport.pacer_join",
                &json!({"handle": h, "lane_id": 1, "window_s": 60.0, "now": now}),
            )
            .unwrap()
            .unwrap();
            let tid = j["ticket_id"].as_u64().unwrap();
            let p = dispatch(
                &mut reg,
                "http_transport.pacer_poll",
                &json!({"handle": h, "ticket_id": tid, "now": now}),
            )
            .unwrap()
            .unwrap();
            assert_eq!(p["delay"].as_f64().unwrap(), 0.0);
            now += 1.0;
        }
        let j = dispatch(
            &mut reg,
            "http_transport.pacer_join",
            &json!({"handle": h, "lane_id": 1, "window_s": 60.0, "now": now}),
        )
        .unwrap()
        .unwrap();
        let refused_tid = j["ticket_id"].as_u64().unwrap();
        dispatch(
            &mut reg,
            "http_transport.pacer_poll",
            &json!({"handle": h, "ticket_id": refused_tid, "now": now}),
        )
        .unwrap();
        dispatch(
            &mut reg,
            "http_transport.pacer_rejected",
            &json!({"handle": h, "ticket_id": refused_tid, "now": now, "request_limit": true}),
        )
        .unwrap();
        let snap = dispatch(
            &mut reg,
            "http_transport.pacer_snapshot",
            &json!({"handle": h, "now": now}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(snap["rows"][0]["limit"], 2);
        assert_eq!(snap["rows"][0]["limit_source"], "learned");

        now += 1.0;
        let q = dispatch(
            &mut reg,
            "http_transport.pacer_join",
            &json!({"handle": h, "lane_id": 1, "window_s": 60.0, "now": now}),
        )
        .unwrap()
        .unwrap();
        let q_tid = q["ticket_id"].as_u64().unwrap();
        let p = dispatch(
            &mut reg,
            "http_transport.pacer_poll",
            &json!({"handle": h, "ticket_id": q_tid, "now": now}),
        )
        .unwrap()
        .unwrap();
        assert!((p["delay"].as_f64().unwrap() - (1000.0 + 60.0 - now)).abs() < 1e-6);
    }
}
