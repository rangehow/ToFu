//! Shared-contention pre-request gate state machine.
//!
//! Pure-Rust authority for `LLMDispatcher`'s contention backoff, decay/retire,
//! LRU gate eviction, earliest-admissible pool selection, probe reservation,
//! immediate non-mutating admission, success opening, and diagnostics.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::quota_watch::WINDOW_S;

pub const CONTENTION_DECAY_GRACE_S: f64 = 30.0;
pub const CONTENTION_RESET_GRACE_S: f64 = 120.0;
pub const CONTENTION_BASE_RETRY_S: f64 = 0.3;
pub const CONTENTION_PROBE_SPACING_S: f64 = 1.0;
pub const CONTENTION_MAX_PROBE_SPACING_S: f64 = 15.0;
pub const CONTENTION_STRIKES_PER_SPACING_STEP: i64 = 2;
pub const CONTENTION_MAX_WAIT_SLICE_S: f64 = 3.0;
pub const CONTENTION_MAX_GATES: usize = 256;

fn default_decay_grace_s() -> f64 {
    CONTENTION_DECAY_GRACE_S
}
fn default_reset_grace_s() -> f64 {
    CONTENTION_RESET_GRACE_S
}
fn default_base_retry_s() -> f64 {
    CONTENTION_BASE_RETRY_S
}
fn default_probe_spacing_s() -> f64 {
    CONTENTION_PROBE_SPACING_S
}
fn default_max_probe_spacing_s() -> f64 {
    CONTENTION_MAX_PROBE_SPACING_S
}
fn default_strikes_per_step() -> i64 {
    CONTENTION_STRIKES_PER_SPACING_STEP
}
fn default_max_wait_slice_s() -> f64 {
    CONTENTION_MAX_WAIT_SLICE_S
}
fn default_max_gates() -> usize {
    CONTENTION_MAX_GATES
}
fn default_window_s() -> f64 {
    WINDOW_S
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ContentionConfig {
    #[serde(default = "default_decay_grace_s")]
    pub decay_grace_s: f64,
    #[serde(default = "default_reset_grace_s")]
    pub reset_grace_s: f64,
    #[serde(default = "default_base_retry_s")]
    pub base_retry_s: f64,
    #[serde(default = "default_probe_spacing_s")]
    pub probe_spacing_s: f64,
    #[serde(default = "default_max_probe_spacing_s")]
    pub max_probe_spacing_s: f64,
    #[serde(default = "default_strikes_per_step")]
    pub strikes_per_spacing_step: i64,
    #[serde(default = "default_max_wait_slice_s")]
    pub max_wait_slice_s: f64,
    #[serde(default = "default_max_gates")]
    pub max_gates: usize,
    #[serde(default = "default_window_s")]
    pub window_s: f64,
}

impl Default for ContentionConfig {
    fn default() -> Self {
        Self {
            decay_grace_s: CONTENTION_DECAY_GRACE_S,
            reset_grace_s: CONTENTION_RESET_GRACE_S,
            base_retry_s: CONTENTION_BASE_RETRY_S,
            probe_spacing_s: CONTENTION_PROBE_SPACING_S,
            max_probe_spacing_s: CONTENTION_MAX_PROBE_SPACING_S,
            strikes_per_spacing_step: CONTENTION_STRIKES_PER_SPACING_STEP,
            max_wait_slice_s: CONTENTION_MAX_WAIT_SLICE_S,
            max_gates: CONTENTION_MAX_GATES,
            window_s: WINDOW_S,
        }
    }
}

pub type GateKey = (String, String, String);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct GateState {
    pub strikes: i64,
    pub last_strike_at: f64,
    pub next_probe_at: f64,
    #[serde(default)]
    pub rejecting_since: Option<f64>,
    #[serde(default)]
    pub held_until: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GateEntry {
    pub gate: GateKey,
    pub state: GateState,
}

pub fn probe_spacing_s_with_config(strikes: i64, cfg: &ContentionConfig) -> f64 {
    let normalized = strikes.max(1);
    let step_size = cfg.strikes_per_spacing_step.max(1);
    let step = ((normalized - 1) / step_size).min(16) as u32;
    (cfg.probe_spacing_s * (1u64 << step) as f64).min(cfg.max_probe_spacing_s)
}

pub fn probe_spacing_s(strikes: i64) -> f64 {
    probe_spacing_s_with_config(strikes, &ContentionConfig::default())
}

pub fn quiet_from(state: &GateState) -> f64 {
    match state.held_until {
        Some(h) => state.last_strike_at.max(h),
        None => state.last_strike_at,
    }
}

pub fn slot_gates(provider: &str, credential: &str, model: &str) -> [GateKey; 2] {
    [
        (provider.to_owned(), credential.to_owned(), model.to_owned()),
        (provider.to_owned(), String::new(), model.to_owned()),
    ]
}

pub fn entries_to_map(entries: &[GateEntry]) -> BTreeMap<GateKey, GateState> {
    entries
        .iter()
        .map(|e| (e.gate.clone(), e.state.clone()))
        .collect()
}

pub fn map_to_entries(map: &BTreeMap<GateKey, GateState>) -> Vec<GateEntry> {
    map.iter()
        .map(|(g, s)| GateEntry {
            gate: g.clone(),
            state: s.clone(),
        })
        .collect()
}

/// Decay and retire quiet gates; returns `(updated_map, opened_expired_gates)`.
pub fn expire_gates(
    mut map: BTreeMap<GateKey, GateState>,
    now: f64,
    cfg: &ContentionConfig,
) -> (BTreeMap<GateKey, GateState>, Vec<GateKey>) {
    let expired: Vec<GateKey> = map
        .iter()
        .filter(|(_, s)| now >= quiet_from(s) + cfg.reset_grace_s)
        .map(|(k, _)| k.clone())
        .collect();
    for k in &expired {
        map.remove(k);
    }
    for state in map.values_mut() {
        if now < quiet_from(state) + cfg.decay_grace_s {
            continue;
        }
        if state.strikes > 1 {
            state.strikes = 1;
            state.next_probe_at = state.next_probe_at.min(now);
            state.rejecting_since = None;
        } else if state.rejecting_since.is_some() {
            state.rejecting_since = None;
        }
    }
    (map, expired)
}

pub fn armed_gates<'a>(
    map: &'a BTreeMap<GateKey, GateState>,
    provider: &str,
    credential: &str,
    model: &str,
) -> Vec<(GateKey, &'a GateState)> {
    let mut out = Vec::new();
    for gate in slot_gates(provider, credential, model) {
        if let Some(st) = map.get(&gate) {
            out.push((gate, st));
        }
    }
    out
}

pub fn rejecting_past_window(
    map: &BTreeMap<GateKey, GateState>,
    provider: &str,
    credential: &str,
    model: &str,
    now: f64,
    cfg: &ContentionConfig,
) -> bool {
    armed_gates(map, provider, credential, model)
        .into_iter()
        .any(|(_, s)| s.rejecting_since.is_some_and(|rs| now - rs >= cfg.window_s))
}

pub fn is_rejecting(
    map: &BTreeMap<GateKey, GateState>,
    provider: &str,
    credential: &str,
    model: &str,
) -> bool {
    armed_gates(map, provider, credential, model)
        .into_iter()
        .any(|(_, s)| s.rejecting_since.is_some())
}

pub fn rejecting_credentials(map: &BTreeMap<GateKey, GateState>) -> BTreeSet<(String, String)> {
    map.iter()
        .filter(|((_, cred, _), s)| !cred.is_empty() && s.rejecting_since.is_some())
        .map(|((prov, cred, _), _)| (prov.clone(), cred.clone()))
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub fn note_shared_contention(
    entries: &[GateEntry],
    provider: &str,
    credential: &str,
    model: &str,
    per_credential: bool,
    retry_after_s: Option<f64>,
    now: f64,
    cfg: &ContentionConfig,
) -> Value {
    let (mut map, mut opened) = expire_gates(entries_to_map(entries), now, cfg);
    let [lane, project] = slot_gates(provider, credential, model);
    let gate = if per_credential { lane } else { project };
    let cap = cfg.max_gates.max(1);

    let (strikes, mut next_probe_at, rejecting_since, is_new) = match map.get(&gate) {
        None => {
            if map.len() >= cap {
                if let Some(oldest) = map
                    .iter()
                    .min_by(|a, b| a.1.last_strike_at.total_cmp(&b.1.last_strike_at))
                    .map(|(k, _)| k.clone())
                {
                    map.remove(&oldest);
                    opened.push(oldest);
                }
            }
            (1i64, now + cfg.base_retry_s, Some(now), true)
        }
        Some(prev) => {
            let next_strikes = prev.strikes + 1;
            let spacing = probe_spacing_s_with_config(next_strikes, cfg);
            let npa = (now + spacing).max(prev.next_probe_at);
            let rs = prev.rejecting_since.unwrap_or(now);
            (next_strikes, npa, Some(rs), false)
        }
    };

    let mut held_until = None;
    if let Some(ra) = retry_after_s {
        if ra.is_finite() {
            next_probe_at = next_probe_at.max(now + ra);
            held_until = Some(now + ra);
        }
    }

    let next_probe_delay = (next_probe_at - now).max(cfg.base_retry_s);
    let retry_delay = next_probe_delay.min(cfg.max_wait_slice_s);
    let state = GateState {
        strikes,
        last_strike_at: now,
        next_probe_at,
        rejecting_since,
        held_until,
    };
    map.insert(gate.clone(), state.clone());

    let spacing_changed = strikes > 1
        && probe_spacing_s_with_config(strikes, cfg)
            != probe_spacing_s_with_config(strikes - 1, cfg);
    let info_level = strikes <= 3 || spacing_changed || strikes % 100 == 0;

    json!({
        "gate": gate,
        "state": state,
        "is_new": is_new,
        "opened_gates": opened,
        "entries": map_to_entries(&map),
        "retry_delay": retry_delay,
        "next_probe_delay": next_probe_delay,
        "strikes": strikes,
        "info_level": info_level,
    })
}

pub fn reserve_probe(
    entries: &[GateEntry],
    provider: &str,
    credential: &str,
    model: &str,
    now: f64,
    cfg: &ContentionConfig,
) -> Value {
    let (mut map, opened) = expire_gates(entries_to_map(entries), now, cfg);
    let gates: Vec<(GateKey, GateState)> = armed_gates(&map, provider, credential, model)
        .into_iter()
        .map(|(k, s)| (k, s.clone()))
        .collect();
    if gates.is_empty() {
        return json!({
            "delay_s": 0.0,
            "admitted": true,
            "gates": [],
            "wait_s": 0.0,
            "opened_gates": opened,
            "updated": [],
            "entries": map_to_entries(&map),
        });
    }
    let keys: Vec<GateKey> = gates.iter().map(|(k, _)| k.clone()).collect();
    let max_next_probe = gates
        .iter()
        .map(|(_, s)| s.next_probe_at)
        .fold(f64::NEG_INFINITY, f64::max);
    let delay_s = (max_next_probe - now).max(0.0);
    let max_held = gates
        .iter()
        .filter_map(|(_, s)| s.held_until.filter(|&h| h > now))
        .fold(None::<f64>, |acc, h| Some(acc.map_or(h, |a| a.max(h))));
    let wait_s = max_held.map(|h| h - now).unwrap_or(0.0);

    if delay_s > cfg.max_wait_slice_s {
        return json!({
            "delay_s": cfg.max_wait_slice_s,
            "admitted": false,
            "gates": keys,
            "wait_s": wait_s,
            "opened_gates": opened,
            "updated": [],
            "entries": map_to_entries(&map),
        });
    }

    let probe_at = now + delay_s;
    let mut updated = Vec::new();
    for (gate, mut st) in gates {
        st.next_probe_at = probe_at + probe_spacing_s_with_config(st.strikes, cfg);
        map.insert(gate.clone(), st.clone());
        updated.push(GateEntry { gate, state: st });
    }
    json!({
        "delay_s": delay_s,
        "admitted": true,
        "gates": keys,
        "wait_s": wait_s,
        "opened_gates": opened,
        "updated": updated,
        "entries": map_to_entries(&map),
    })
}

pub fn reserve_probe_now(
    entries: &[GateEntry],
    provider: &str,
    credential: &str,
    model: &str,
    now: f64,
    cfg: &ContentionConfig,
) -> Value {
    let (mut map, opened) = expire_gates(entries_to_map(entries), now, cfg);
    let gates: Vec<(GateKey, GateState)> = armed_gates(&map, provider, credential, model)
        .into_iter()
        .map(|(k, s)| (k, s.clone()))
        .collect();
    if gates.is_empty() {
        return json!({
            "delay_s": 0.0,
            "admitted": true,
            "opened_gates": opened,
            "updated": [],
            "entries": map_to_entries(&map),
        });
    }
    let max_next_probe = gates
        .iter()
        .map(|(_, s)| s.next_probe_at)
        .fold(f64::NEG_INFINITY, f64::max);
    let delay_s = (max_next_probe - now).max(0.0);
    if delay_s > 0.0 {
        return json!({
            "delay_s": delay_s,
            "admitted": false,
            "opened_gates": opened,
            "updated": [],
            "entries": map_to_entries(&map),
        });
    }
    let mut updated = Vec::new();
    for (gate, mut st) in gates {
        st.next_probe_at = now + probe_spacing_s_with_config(st.strikes, cfg);
        map.insert(gate.clone(), st.clone());
        updated.push(GateEntry { gate, state: st });
    }
    json!({
        "delay_s": 0.0,
        "admitted": true,
        "opened_gates": opened,
        "updated": updated,
        "entries": map_to_entries(&map),
    })
}

pub fn note_shared_success(
    entries: &[GateEntry],
    provider: &str,
    credential: &str,
    model: &str,
    admitted_at: f64,
    now: f64,
    cfg: &ContentionConfig,
) -> Value {
    let (mut map, mut opened) = expire_gates(entries_to_map(entries), now, cfg);
    let mut recovered_logs = Vec::new();
    let armed: Vec<(GateKey, GateState)> = armed_gates(&map, provider, credential, model)
        .into_iter()
        .map(|(k, s)| (k, s.clone()))
        .collect();
    for (gate, state) in armed {
        if admitted_at <= state.last_strike_at {
            continue;
        }
        map.remove(&gate);
        opened.push(gate.clone());
        recovered_logs.push(json!({
            "gate": gate,
            "elapsed_s": now - state.last_strike_at,
            "strikes": state.strikes,
        }));
    }
    json!({
        "any_opened": !recovered_logs.is_empty(),
        "opened_gates": opened,
        "recovered": recovered_logs,
        "entries": map_to_entries(&map),
    })
}

pub fn shared_contention_info(entries: &[GateEntry], now: f64, cfg: &ContentionConfig) -> Value {
    let (map, opened) = expire_gates(entries_to_map(entries), now, cfg);
    let rows: Vec<Value> = map
        .iter()
        .map(|((provider_id, credential, model), state)| {
            let next_in = ((state.next_probe_at - now).max(0.0) * 1000.0).round() / 1000.0;
            let rej_for = state
                .rejecting_since
                .map(|rs| ((now - rs) * 1000.0).round() / 1000.0);
            json!({
                "provider_id": provider_id,
                "credential": credential,
                "scope": if credential.is_empty() { "project" } else { "credential" },
                "model": model,
                "strikes": state.strikes,
                "probe_spacing_s": probe_spacing_s_with_config(state.strikes, cfg),
                "next_probe_in_s": next_in,
                "rejecting_for_s": rej_for,
            })
        })
        .collect();
    json!({
        "rows": rows,
        "opened_gates": opened,
        "entries": map_to_entries(&map),
    })
}

// ── Stateful ContentionStore (backs LLMDispatcher._contention_strikes) ──

#[derive(Clone, Debug, Default)]
pub struct ContentionStore {
    pub gates: BTreeMap<GateKey, GateState>,
}

impl ContentionStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) -> Vec<GateKey> {
        let opened: Vec<GateKey> = self.gates.keys().cloned().collect();
        self.gates.clear();
        opened
    }

    pub fn get(&self, gate: &GateKey) -> Option<&GateState> {
        self.gates.get(gate)
    }

    pub fn set(&mut self, gate: GateKey, state: GateState) {
        self.gates.insert(gate, state);
    }

    pub fn del(&mut self, gate: &GateKey) -> bool {
        self.gates.remove(gate).is_some()
    }

    pub fn len(&self) -> usize {
        self.gates.len()
    }

    pub fn is_empty(&self) -> bool {
        self.gates.is_empty()
    }

    pub fn keys(&self) -> Vec<GateKey> {
        self.gates.keys().cloned().collect()
    }

    pub fn has_recent_pressure(&self, now_monotonic: f64, window_s: f64) -> bool {
        self.gates
            .values()
            .any(|s| now_monotonic - s.last_strike_at < window_s)
    }

    pub fn expire(&mut self, now: f64, cfg: &ContentionConfig) -> Vec<GateKey> {
        let taken = std::mem::take(&mut self.gates);
        let (next, opened) = expire_gates(taken, now, cfg);
        self.gates = next;
        opened
    }

    pub fn rejecting_past_window(
        &mut self,
        provider: &str,
        credential: &str,
        model: &str,
        now: f64,
        cfg: &ContentionConfig,
    ) -> Value {
        let opened = self.expire(now, cfg);
        let past = rejecting_past_window(&self.gates, provider, credential, model, now, cfg);
        json!({
            "past_window": past,
            "opened_gates": opened,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn note(
        &mut self,
        provider: &str,
        credential: &str,
        model: &str,
        per_credential: bool,
        retry_after_s: Option<f64>,
        now: f64,
        cfg: &ContentionConfig,
    ) -> Value {
        let mut opened = self.expire(now, cfg);
        let [lane, project] = slot_gates(provider, credential, model);
        let gate = if per_credential { lane } else { project };
        let cap = cfg.max_gates.max(1);

        let (strikes, mut next_probe_at, rejecting_since, is_new) = match self.gates.get(&gate) {
            None => {
                if self.gates.len() >= cap {
                    if let Some(oldest) = self
                        .gates
                        .iter()
                        .min_by(|a, b| a.1.last_strike_at.total_cmp(&b.1.last_strike_at))
                        .map(|(k, _)| k.clone())
                    {
                        self.gates.remove(&oldest);
                        opened.push(oldest);
                    }
                }
                (1i64, now + cfg.base_retry_s, Some(now), true)
            }
            Some(prev) => {
                let next_strikes = prev.strikes + 1;
                let spacing = probe_spacing_s_with_config(next_strikes, cfg);
                let npa = (now + spacing).max(prev.next_probe_at);
                let rs = prev.rejecting_since.unwrap_or(now);
                (next_strikes, npa, Some(rs), false)
            }
        };

        let mut held_until = None;
        if let Some(ra) = retry_after_s {
            if ra.is_finite() {
                next_probe_at = next_probe_at.max(now + ra);
                held_until = Some(now + ra);
            }
        }

        let next_probe_delay = (next_probe_at - now).max(cfg.base_retry_s);
        let retry_delay = next_probe_delay.min(cfg.max_wait_slice_s);
        let state = GateState {
            strikes,
            last_strike_at: now,
            next_probe_at,
            rejecting_since,
            held_until,
        };
        self.gates.insert(gate.clone(), state.clone());

        let spacing_changed = strikes > 1
            && probe_spacing_s_with_config(strikes, cfg)
                != probe_spacing_s_with_config(strikes - 1, cfg);
        let info_level = strikes <= 3 || spacing_changed || strikes % 100 == 0;

        json!({
            "gate": gate,
            "state": state,
            "is_new": is_new,
            "opened_gates": opened,
            "retry_delay": retry_delay,
            "next_probe_delay": next_probe_delay,
            "strikes": strikes,
            "info_level": info_level,
        })
    }

    pub fn reserve_probe(
        &mut self,
        provider: &str,
        credential: &str,
        model: &str,
        now: f64,
        cfg: &ContentionConfig,
    ) -> Value {
        let opened = self.expire(now, cfg);
        let gates: Vec<(GateKey, GateState)> =
            armed_gates(&self.gates, provider, credential, model)
                .into_iter()
                .map(|(k, s)| (k, s.clone()))
                .collect();
        if gates.is_empty() {
            return json!({
                "delay_s": 0.0,
                "admitted": true,
                "gates": [],
                "wait_s": 0.0,
                "opened_gates": opened,
                "updated": [],
            });
        }
        let keys: Vec<GateKey> = gates.iter().map(|(k, _)| k.clone()).collect();
        let max_next_probe = gates
            .iter()
            .map(|(_, s)| s.next_probe_at)
            .fold(f64::NEG_INFINITY, f64::max);
        let delay_s = (max_next_probe - now).max(0.0);
        let max_held = gates
            .iter()
            .filter_map(|(_, s)| s.held_until.filter(|&h| h > now))
            .fold(None::<f64>, |acc, h| Some(acc.map_or(h, |a| a.max(h))));
        let wait_s = max_held.map(|h| h - now).unwrap_or(0.0);

        if delay_s > cfg.max_wait_slice_s {
            return json!({
                "delay_s": cfg.max_wait_slice_s,
                "admitted": false,
                "gates": keys,
                "wait_s": wait_s,
                "opened_gates": opened,
                "updated": [],
            });
        }

        let probe_at = now + delay_s;
        let mut updated = Vec::new();
        for (gate, mut st) in gates {
            st.next_probe_at = probe_at + probe_spacing_s_with_config(st.strikes, cfg);
            self.gates.insert(gate.clone(), st.clone());
            updated.push(GateEntry { gate, state: st });
        }
        json!({
            "delay_s": delay_s,
            "admitted": true,
            "gates": keys,
            "wait_s": wait_s,
            "opened_gates": opened,
            "updated": updated,
        })
    }

    pub fn reserve_probe_now(
        &mut self,
        provider: &str,
        credential: &str,
        model: &str,
        now: f64,
        cfg: &ContentionConfig,
    ) -> Value {
        let opened = self.expire(now, cfg);
        let gates: Vec<(GateKey, GateState)> =
            armed_gates(&self.gates, provider, credential, model)
                .into_iter()
                .map(|(k, s)| (k, s.clone()))
                .collect();
        if gates.is_empty() {
            return json!({
                "delay_s": 0.0,
                "admitted": true,
                "opened_gates": opened,
                "updated": [],
            });
        }
        let max_next_probe = gates
            .iter()
            .map(|(_, s)| s.next_probe_at)
            .fold(f64::NEG_INFINITY, f64::max);
        let delay_s = (max_next_probe - now).max(0.0);
        if delay_s > 0.0 {
            return json!({
                "delay_s": delay_s,
                "admitted": false,
                "opened_gates": opened,
                "updated": [],
            });
        }
        let mut updated = Vec::new();
        for (gate, mut st) in gates {
            st.next_probe_at = now + probe_spacing_s_with_config(st.strikes, cfg);
            self.gates.insert(gate.clone(), st.clone());
            updated.push(GateEntry { gate, state: st });
        }
        json!({
            "delay_s": 0.0,
            "admitted": true,
            "opened_gates": opened,
            "updated": updated,
        })
    }

    pub fn note_success(
        &mut self,
        provider: &str,
        credential: &str,
        model: &str,
        admitted_at: f64,
        now: f64,
        cfg: &ContentionConfig,
    ) -> Value {
        let mut opened = self.expire(now, cfg);
        let mut recovered_logs = Vec::new();
        let armed: Vec<(GateKey, GateState)> =
            armed_gates(&self.gates, provider, credential, model)
                .into_iter()
                .map(|(k, s)| (k, s.clone()))
                .collect();
        for (gate, state) in armed {
            if admitted_at <= state.last_strike_at {
                continue;
            }
            self.gates.remove(&gate);
            opened.push(gate.clone());
            recovered_logs.push(json!({
                "gate": gate,
                "elapsed_s": now - state.last_strike_at,
                "strikes": state.strikes,
            }));
        }
        json!({
            "any_opened": !recovered_logs.is_empty(),
            "opened_gates": opened,
            "recovered": recovered_logs,
        })
    }

    pub fn info(&mut self, now: f64, cfg: &ContentionConfig) -> Value {
        let opened = self.expire(now, cfg);
        let rows: Vec<Value> = self
            .gates
            .iter()
            .map(|((provider_id, credential, model), state)| {
                let next_in = ((state.next_probe_at - now).max(0.0) * 1000.0).round() / 1000.0;
                let rej_for = state
                    .rejecting_since
                    .map(|rs| ((now - rs) * 1000.0).round() / 1000.0);
                json!({
                    "provider_id": provider_id,
                    "credential": credential,
                    "scope": if credential.is_empty() { "project" } else { "credential" },
                    "model": model,
                    "strikes": state.strikes,
                    "probe_spacing_s": probe_spacing_s_with_config(state.strikes, cfg),
                    "next_probe_in_s": next_in,
                    "rejecting_for_s": rej_for,
                })
            })
            .collect();
        json!({
            "rows": rows,
            "opened_gates": opened,
        })
    }
}

// ── Contention admission & wait planners (`_api_contention.py`) ──

/// Validate shared-contention admission decision (`mode = "wait"` or `"immediate"`).
pub fn validate_decision(
    mode: &str,
    delay_s: Option<f64>,
    admitted: bool,
    wait_s: Option<f64>,
) -> Result<Value, String> {
    let d = match delay_s {
        Some(v) if v.is_finite() && v >= 0.0 => v,
        _ => {
            return Err(if mode == "immediate" {
                format!("invalid immediate shared-contention delay: {delay_s:?}")
            } else {
                format!("invalid shared-contention delay: {delay_s:?}")
            });
        }
    };
    if mode == "immediate" {
        if admitted {
            if d > 0.0 {
                return Err("immediate shared-contention admission cannot wait".to_owned());
            }
            return Ok(json!({"defer": false, "delay_s": 0.0}));
        }
        if d <= 0.0 {
            return Err("deferred shared-contention admission needs a positive delay".to_owned());
        }
        return Ok(json!({"defer": true, "delay_s": d}));
    }
    let w = match wait_s.unwrap_or(0.0) {
        v if v.is_finite() && v >= 0.0 => v,
        bad => return Err(format!("invalid provider wait: {bad:?}")),
    };
    Ok(json!({
        "delay_s": d,
        "admitted": admitted,
        "wait_s": w,
        "block_s": if w > 0.0 { w } else { d },
    }))
}

/// Resolve the active provider-named hold and plan its wait-scope fields.
pub fn plan_provider_hold(
    now: f64,
    state_provider_retry_at: f64,
    state_provider_wait_cause: Option<&serde_json::Map<String, Value>>,
    dispatcher_hold: Option<&Value>,
    announce: bool,
) -> Value {
    let hold: Option<Value> =
        if state_provider_retry_at.is_finite() && state_provider_retry_at > now {
            let str_or = |key: &str, default: &str| {
                state_provider_wait_cause
                    .and_then(|c| c.get(key))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(default)
                    .to_owned()
            };
            Some(json!({
                "until": state_provider_retry_at,
                "providerNamed": true,
                "reason": str_or("reason", "quota"),
                "model": str_or("model", ""),
                "provider": str_or("provider", ""),
                "action": str_or("action", ""),
                "action_hint": str_or("action_hint", ""),
            }))
        } else {
            dispatcher_hold.filter(|v| v.is_object()).cloned()
        };

    let Some(hold_val) = hold else {
        return json!({
            "active": false,
            "hold": Value::Null,
            "seconds": 0.0,
            "cause": Value::Null,
            "announce": false,
        });
    };

    let provider_named = hold_val
        .get("providerNamed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let until = hold_val.get("until").and_then(Value::as_f64).unwrap_or(0.0);
    let seconds = until - now;
    if !provider_named || !seconds.is_finite() || seconds <= 0.0 {
        return json!({
            "active": false,
            "hold": hold_val,
            "seconds": 0.0,
            "cause": Value::Null,
            "announce": false,
        });
    }

    let get_s = |key: &str, default: &str| {
        hold_val
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(default)
            .to_owned()
    };
    let cause = json!({
        "reason": get_s("reason", "quota"),
        "model": get_s("model", ""),
        "provider": get_s("provider", ""),
        "action": get_s("action", ""),
        "action_hint": get_s("action_hint", ""),
    });
    json!({
        "active": true,
        "hold": hold_val,
        "seconds": seconds,
        "cause": cause,
        "announce": announce,
    })
}

/// Plan `_quota_wait_scope` sleep duration, wait cause, and dedup announcement signature.
#[allow(clippy::too_many_arguments)]
pub fn plan_quota_wait_scope(
    sleep_seconds: f64,
    reset_at: Option<f64>,
    now: f64,
    model: &str,
    provider: &str,
    reason: &str,
    action: &str,
    provider_named: bool,
    previous_announced: Option<&Value>,
) -> Value {
    let seconds = match reset_at {
        Some(ra) if ra.is_finite() => sleep_seconds.min((ra - now).max(0.0)),
        _ => sleep_seconds,
    };
    if !seconds.is_finite() || seconds <= 0.0 {
        return json!({
            "active": false,
            "seconds": 0.0,
            "cause": Value::Null,
            "signature": Value::Null,
            "announce": false,
        });
    }
    let cause = json!({
        "model": model,
        "provider": provider,
        "reason": reason,
        "action": if provider_named { "" } else { action },
        "provider_named": provider_named,
        "dispatch_recovery": true,
        "provider_reset_at": reset_at,
    });
    let signature = json!([model, provider, reason, reset_at]);
    let announce = previous_announced != Some(&signature);
    json!({
        "active": true,
        "seconds": seconds,
        "cause": cause,
        "signature": signature,
        "announce": announce,
    })
}

/// Plan `_note_paced_send_refused` signal stripping and RPM limit classification.
pub fn plan_paced_refusal(
    error_message: &str,
    is_subscription_quota: bool,
    is_subscription_quota_text: bool,
) -> Value {
    let strip_account_hold = is_subscription_quota || is_subscription_quota_text;
    let request_limit = crate::quota_watch::minute_limit(error_message) == Some("rpm");
    json!({
        "strip_account_hold": strip_account_hold,
        "request_limit": request_limit,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_spacing_scales_exponentially_to_15s() {
        assert_eq!(probe_spacing_s(1), 1.0);
        assert_eq!(probe_spacing_s(2), 1.0);
        assert_eq!(probe_spacing_s(3), 2.0);
        assert_eq!(probe_spacing_s(5), 4.0);
        assert_eq!(probe_spacing_s(7), 8.0);
        assert_eq!(probe_spacing_s(9), 15.0);
        assert_eq!(probe_spacing_s(99), 15.0);
    }

    #[test]
    fn contention_strike_reserve_and_success_lifecycle() {
        let cfg = ContentionConfig::default();
        let r1 = note_shared_contention(&[], "p", "c1", "m1", false, None, 100.0, &cfg);
        assert_eq!(r1["strikes"], json!(1));
        assert_eq!(r1["retry_delay"], json!(0.3));
        let entries: Vec<GateEntry> = serde_json::from_value(r1["entries"].clone()).unwrap();

        let res = reserve_probe(&entries, "p", "c1", "m1", 100.1, &cfg);
        assert_eq!(res["admitted"], json!(true));
        assert!((res["delay_s"].as_f64().unwrap() - 0.2).abs() < 1e-6);

        let entries2: Vec<GateEntry> = serde_json::from_value(res["entries"].clone()).unwrap();
        // Success sent before strike does NOT open gate
        let s_old = note_shared_success(&entries2, "p", "c1", "m1", 99.0, 101.0, &cfg);
        assert_eq!(s_old["any_opened"], json!(false));
        // Success sent after strike opens gate
        let s_new = note_shared_success(&entries2, "p", "c1", "m1", 100.5, 101.0, &cfg);
        assert_eq!(s_new["any_opened"], json!(true));
        assert!(s_new["entries"].as_array().unwrap().is_empty());
    }
}
