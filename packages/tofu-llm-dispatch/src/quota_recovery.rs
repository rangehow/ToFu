//! Stateful per-dispatcher provider quota recovery store.
//!
//! Pure-Rust authority for `lib/llm_dispatch/_quota_recovery.py`:
//!   - `QuotaRecovery` hold table, expiry, billing receipt reconciliation,
//!     probe reservation/commit/ownership verification, wait selection,
//!     and probe settlement.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::dispatch_policy::compute_quota_recovery_reject;
use crate::outage::backoff_delay;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct QuotaSlotIdentity {
    #[serde(default)]
    pub owner_user_id: i64,
    #[serde(default)]
    pub tenant_id: String,
    #[serde(default)]
    pub key_stats_provider_id: String,
    #[serde(default)]
    pub key_stats_key_name: String,
    #[serde(default)]
    pub oauth: String,
    #[serde(default)]
    pub bound_account_id: String,
    #[serde(default)]
    pub model: String,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct HoldKey {
    owner_user_id: i64,
    tenant_id: String,
    is_subscription: bool,
    cred_a: String, // provider_id or oauth
    cred_b: String, // key_name or bound_account_id
    scope: &'static str,
    model: String,
}

impl QuotaSlotIdentity {
    fn identities(&self) -> [HoldKey; 3] {
        let (is_sub, a, b) = if !self.oauth.is_empty() {
            (true, self.oauth.clone(), self.bound_account_id.clone())
        } else {
            (
                false,
                self.key_stats_provider_id.clone(),
                self.key_stats_key_name.clone(),
            )
        };
        let make = |scope: &'static str, model: String| HoldKey {
            owner_user_id: self.owner_user_id,
            tenant_id: self.tenant_id.clone(),
            is_subscription: is_sub,
            cred_a: a.clone(),
            cred_b: b.clone(),
            scope,
            model,
        };
        [
            make("key", String::new()),
            make("model", self.model.clone()),
            make("plan", String::new()),
        ]
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ReconcileStopInput {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub receipt: Option<String>,
    #[serde(default)]
    pub retry_at: Option<f64>,
    #[serde(default)]
    pub step: usize,
    #[serde(default)]
    pub provider_named: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WaitingCandidateInput {
    pub index: usize,
    pub slot: QuotaSlotIdentity,
    #[serde(default)]
    pub stops: Vec<ReconcileStopInput>,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub cooldown_until: f64,
}

#[derive(Clone, Debug)]
struct HoldEntry {
    hold_id: u64,
    signal_id: u64,
    retry_at: f64,
    step: usize,
    provider_named: bool,
    action: String,
    reason: String,
    probing: bool,
    receipt: Option<String>,
    committing: bool,
}

#[derive(Clone, Debug, Default)]
pub struct QuotaRecoveryStore {
    next_hold_id: u64,
    next_signal_id: u64,
    holds: BTreeMap<HoldKey, HoldEntry>,
}

impl QuotaRecoveryStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn alloc_hold_id(&mut self) -> u64 {
        self.next_hold_id += 1;
        self.next_hold_id
    }

    fn alloc_signal_id(&mut self) -> u64 {
        self.next_signal_id += 1;
        self.next_signal_id
    }

    fn matching_keys(&self, slot: &QuotaSlotIdentity) -> Vec<HoldKey> {
        slot.identities()
            .into_iter()
            .filter(|k| self.holds.contains_key(k))
            .collect()
    }

    fn matching_hold_ids(&self, slot: &QuotaSlotIdentity) -> Vec<u64> {
        slot.identities()
            .iter()
            .filter_map(|k| self.holds.get(k).map(|h| h.hold_id))
            .collect()
    }

    pub fn blocks(&self, slot: &QuotaSlotIdentity) -> bool {
        if self.holds.is_empty() {
            return false;
        }
        slot.identities().iter().any(|k| self.holds.contains_key(k))
    }

    pub fn still_owns(&self, slot: &QuotaSlotIdentity, hold_ids: &[u64]) -> bool {
        let current = self.matching_hold_ids(slot);
        current == hold_ids
    }

    #[allow(clippy::too_many_arguments)]
    pub fn reject(
        &mut self,
        slot: &QuotaSlotIdentity,
        billing: bool,
        account_wide: bool,
        subscription: bool,
        seconds: f64,
        now: f64,
        health_cache_ttl_s: f64,
        receipt_override: Option<String>,
    ) -> Value {
        let mut published_signals: Vec<u64> = Vec::new();
        let expired_keys: Vec<HoldKey> = self
            .holds
            .iter()
            .filter(|(_, h)| !h.probing && h.retry_at + health_cache_ttl_s < now)
            .map(|(k, _)| k.clone())
            .collect();
        for old_key in expired_keys {
            if let Some(old) = self.holds.remove(&old_key) {
                published_signals.push(old.signal_id);
            }
        }

        let keys = slot.identities();
        let key = if account_wide {
            keys[0].clone()
        } else if subscription {
            keys[2].clone()
        } else {
            keys[1].clone()
        };

        let safe_seconds = if seconds.is_finite() { seconds } else { 0.0 };
        let (prev_retry_at, prev_step, prev_named) = match self.holds.get(&key) {
            Some(p) => (Some(p.retry_at), Some(p.step), p.provider_named),
            None => (None, None, false),
        };
        let plan = compute_quota_recovery_reject(
            now,
            safe_seconds,
            billing,
            subscription,
            prev_retry_at,
            prev_step,
            prev_named,
        );
        let retry_at = plan["retry_at"].as_f64().unwrap_or(now);
        let step = plan["step"].as_u64().unwrap_or(0) as usize;
        let provider_named = plan["provider_named"].as_bool().unwrap_or(false);
        let action = plan["action"].as_str().unwrap_or("").to_owned();
        let reason = plan["reason"].as_str().unwrap_or("").to_owned();

        let hold_id = self.alloc_hold_id();
        let signal_id = self.alloc_signal_id();
        let receipt = if billing {
            Some(
                receipt_override
                    .filter(|r| !r.is_empty())
                    .unwrap_or_else(|| format!("qr-{hold_id:016x}")),
            )
        } else {
            None
        };

        let entry = HoldEntry {
            hold_id,
            signal_id,
            retry_at,
            step,
            provider_named,
            action,
            reason,
            probing: false,
            receipt: receipt.clone(),
            committing: billing,
        };
        if let Some(prev) = self.holds.insert(key, entry) {
            published_signals.push(prev.signal_id);
        }

        let evidence = if billing {
            json!({
                "receipt": receipt.unwrap_or_default(),
                "retry_at": retry_at,
                "provider_named": provider_named,
                "step": step,
            })
        } else {
            Value::Null
        };

        json!({
            "evidence": evidence,
            "hold_id": hold_id,
            "signal_id": signal_id,
            "published_signal_ids": published_signals,
        })
    }

    pub fn recorded(&mut self, slot: &QuotaSlotIdentity, receipt: &str) -> Value {
        let mut published_signals: Vec<u64> = Vec::new();
        let mut updated = 0usize;
        for key in slot.identities() {
            if let Some(hold) = self.holds.get_mut(&key) {
                if hold.receipt.as_deref() == Some(receipt) {
                    hold.committing = false;
                    let old_sig = hold.signal_id;
                    let new_sig = self.next_signal_id + 1;
                    self.next_signal_id = new_sig;
                    hold.signal_id = new_sig;
                    published_signals.push(old_sig);
                    updated += 1;
                }
            }
        }
        json!({
            "updated": updated,
            "published_signal_ids": published_signals,
        })
    }

    fn reconcile_stop_inner(
        &mut self,
        key: &HoldKey,
        stop: Option<&ReconcileStopInput>,
        now: f64,
        published_signals: &mut Vec<u64>,
    ) {
        if let Some(prev) = self.holds.get(key) {
            if prev.committing {
                return;
            }
        }
        let Some(stop) = stop else {
            let should_pop = self
                .holds
                .get(key)
                .is_some_and(|prev| prev.receipt.is_some());
            if should_pop {
                if let Some(prev) = self.holds.remove(key) {
                    published_signals.push(prev.signal_id);
                }
            }
            return;
        };
        if let Some(prev) = self.holds.get_mut(key) {
            if prev.receipt == stop.receipt {
                if stop.provider_named && stop.retry_at.unwrap_or(0.0) > prev.retry_at {
                    prev.retry_at = stop.retry_at.unwrap_or(0.0);
                    prev.provider_named = true;
                    let old_sig = prev.signal_id;
                    self.next_signal_id += 1;
                    prev.signal_id = self.next_signal_id;
                    published_signals.push(old_sig);
                }
                return;
            }
        }
        let retry_at = stop
            .retry_at
            .filter(|&v| v.is_finite() && v != 0.0)
            .unwrap_or_else(|| now + backoff_delay(0));
        let hold_id = self.alloc_hold_id();
        let signal_id = self.alloc_signal_id();
        let entry = HoldEntry {
            hold_id,
            signal_id,
            retry_at,
            step: stop.step,
            provider_named: stop.provider_named,
            action: "recharge".to_owned(),
            reason: "quota".to_owned(),
            probing: false,
            receipt: stop.receipt.clone(),
            committing: false,
        };
        if let Some(prev) = self.holds.insert(key.clone(), entry) {
            published_signals.push(prev.signal_id);
        }
    }

    fn reconcile_slot_stops(
        &mut self,
        slot: &QuotaSlotIdentity,
        stops: &[ReconcileStopInput],
        now: f64,
        published_signals: &mut Vec<u64>,
    ) {
        let [key_scope, model_scope, _] = slot.identities();
        let mut key_stop: Option<&ReconcileStopInput> = None;
        let mut model_stop: Option<&ReconcileStopInput> = None;
        for stop in stops {
            if !stop.model.is_empty() {
                model_stop = Some(stop);
            } else {
                key_stop = Some(stop);
            }
        }
        self.reconcile_stop_inner(&key_scope, key_stop, now, published_signals);
        self.reconcile_stop_inner(&model_scope, model_stop, now, published_signals);
    }

    pub fn reconcile(
        &mut self,
        slot: &QuotaSlotIdentity,
        stops: &[ReconcileStopInput],
        now: f64,
    ) -> Value {
        let mut published_signals = Vec::new();
        self.reconcile_slot_stops(slot, stops, now, &mut published_signals);
        let hold_ids = self.matching_hold_ids(slot);
        json!({
            "has_matching": !hold_ids.is_empty(),
            "hold_ids": hold_ids,
            "published_signal_ids": published_signals,
        })
    }

    pub fn check_reserve(
        &mut self,
        slot: &QuotaSlotIdentity,
        stops: &[ReconcileStopInput],
        now: f64,
        cooldown_until: f64,
    ) -> Value {
        let mut published_signals = Vec::new();
        self.reconcile_slot_stops(slot, stops, now, &mut published_signals);
        let keys = self.matching_keys(slot);
        if keys.is_empty() {
            return json!({
                "eligible": false,
                "hold_ids": [],
                "published_signal_ids": published_signals,
            });
        }
        let blocked = cooldown_until > now
            || keys.iter().any(|k| {
                self.holds
                    .get(k)
                    .is_some_and(|h| h.retry_at > now || h.probing || h.committing)
            });
        if blocked {
            return json!({
                "eligible": false,
                "hold_ids": [],
                "published_signal_ids": published_signals,
            });
        }
        let hold_ids: Vec<u64> = keys
            .iter()
            .filter_map(|k| self.holds.get(k).map(|h| h.hold_id))
            .collect();
        json!({
            "eligible": true,
            "hold_ids": hold_ids,
            "published_signal_ids": published_signals,
        })
    }

    pub fn commit_probe(&mut self, slot: &QuotaSlotIdentity, hold_ids: &[u64]) -> Value {
        let current = self.matching_hold_ids(slot);
        if current != hold_ids || hold_ids.is_empty() {
            return json!({
                "committed": false,
                "hold_ids": [],
            });
        }
        for key in slot.identities() {
            if let Some(hold) = self.holds.get_mut(&key) {
                if hold_ids.contains(&hold.hold_id) {
                    hold.probing = true;
                }
            }
        }
        json!({
            "committed": true,
            "hold_ids": hold_ids,
        })
    }

    pub fn waiting(&mut self, candidates: &[WaitingCandidateInput], now: f64) -> Value {
        let mut published_signals = Vec::new();
        let mut all_openings: BTreeSet<u64> = BTreeSet::new();
        let mut best: Option<(f64, Value)> = None;

        for cand in candidates {
            self.reconcile_slot_stops(&cand.slot, &cand.stops, now, &mut published_signals);
            let matching_keys = self.matching_keys(&cand.slot);
            if matching_keys.is_empty() {
                continue;
            }
            let holds: Vec<&HoldEntry> = matching_keys
                .iter()
                .filter_map(|k| self.holds.get(k))
                .collect();
            if holds.is_empty() {
                continue;
            }
            for h in &holds {
                all_openings.insert(h.signal_id);
            }
            let top = holds
                .iter()
                .max_by(|a, b| {
                    a.retry_at
                        .total_cmp(&b.retry_at)
                        .then_with(|| a.provider_named.cmp(&b.provider_named))
                })
                .unwrap();
            let mut retry_at = top.retry_at.max(cand.cooldown_until);
            if retry_at <= now {
                retry_at = now + backoff_delay(top.step);
            }
            let named = top.provider_named && retry_at == top.retry_at;
            let seconds = retry_at - now;
            let decision = json!({
                "slot_index": cand.index,
                "seconds": seconds,
                "provider_named": named,
                "model": cand.model,
                "provider": cand.provider,
                "action": top.action,
                "reason": top.reason,
                "reset_at": if named { Value::from(top.retry_at) } else { Value::Null },
                "changed_signal_id": top.signal_id,
            });
            if best.as_ref().is_none_or(|(s, _)| seconds < *s) {
                best = Some((seconds, decision));
            }
        }

        let wait_val = match best {
            Some((_, mut dec)) => {
                let changed_sig = dec["changed_signal_id"].as_u64().unwrap_or(0);
                let others: Vec<u64> = all_openings
                    .into_iter()
                    .filter(|&sid| sid != changed_sig)
                    .collect();
                if let Some(obj) = dec.as_object_mut() {
                    obj.insert("other_signal_ids".into(), json!(others));
                }
                dec
            }
            None => Value::Null,
        };

        json!({
            "wait": wait_val,
            "published_signal_ids": published_signals,
        })
    }

    pub fn settle(&mut self, hold_ids: &[u64], served: bool, now: f64) -> Value {
        let mut published_signals: Vec<u64> = Vec::new();
        for &hid in hold_ids {
            let matching_key = self
                .holds
                .iter()
                .find(|(_, h)| h.hold_id == hid)
                .map(|(k, _)| k.clone());
            if let Some(key) = matching_key {
                if served {
                    if let Some(old) = self.holds.remove(&key) {
                        published_signals.push(old.signal_id);
                    }
                } else if let Some(hold) = self.holds.get_mut(&key) {
                    let old_sig = hold.signal_id;
                    hold.retry_at = now + backoff_delay(hold.step);
                    hold.provider_named = false;
                    hold.probing = false;
                    self.next_signal_id += 1;
                    hold.signal_id = self.next_signal_id;
                    published_signals.push(old_sig);
                }
            }
        }
        json!({
            "published_signal_ids": published_signals,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_slot() -> QuotaSlotIdentity {
        QuotaSlotIdentity {
            owner_user_id: 1,
            tenant_id: "default".into(),
            key_stats_provider_id: "u1:openai".into(),
            key_stats_key_name: "k1".into(),
            oauth: String::new(),
            bound_account_id: String::new(),
            model: "gpt-5".into(),
        }
    }

    #[test]
    fn quota_recovery_full_lifecycle_reject_probe_and_settle() {
        let mut store = QuotaRecoveryStore::new();
        let slot = sample_slot();
        assert!(!store.blocks(&slot));

        let rej = store.reject(
            &slot,
            true,
            false,
            false,
            10.0,
            100.0,
            300.0,
            Some("rcpt-1".into()),
        );
        assert!(store.blocks(&slot));
        assert_eq!(rej["evidence"]["receipt"], json!("rcpt-1"));
        assert_eq!(rej["evidence"]["retry_at"], json!(110.0));

        // While committing, check_reserve is blocked
        let chk0 = store.check_reserve(&slot, &[], 115.0, 0.0);
        assert_eq!(chk0["eligible"], json!(false));

        let rec = store.recorded(&slot, "rcpt-1");
        assert_eq!(rec["updated"], json!(1));
        assert_eq!(rec["published_signal_ids"].as_array().unwrap().len(), 1);

        // Reconcile with the same stop receipt so the hold stays active
        let stop = ReconcileStopInput {
            model: "gpt-5".into(),
            receipt: Some("rcpt-1".into()),
            retry_at: Some(110.0),
            step: 0,
            provider_named: true,
        };
        let chk1 = store.check_reserve(&slot, std::slice::from_ref(&stop), 115.0, 0.0);
        assert_eq!(chk1["eligible"], json!(true));
        let hids: Vec<u64> = chk1["hold_ids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_u64().unwrap())
            .collect();

        let commit = store.commit_probe(&slot, &hids);
        assert_eq!(commit["committed"], json!(true));
        assert!(store.still_owns(&slot, &hids));

        // Second check_reserve while probing must be blocked
        let chk2 = store.check_reserve(&slot, &[stop], 116.0, 0.0);
        assert_eq!(chk2["eligible"], json!(false));

        // Settle served=true clears the hold
        let set = store.settle(&hids, true, 117.0);
        assert_eq!(set["published_signal_ids"].as_array().unwrap().len(), 1);
        assert!(!store.blocks(&slot));
    }

    #[test]
    fn quota_recovery_waiting_picks_earliest_and_gathers_other_signals() {
        let mut store = QuotaRecoveryStore::new();
        let mut s1 = sample_slot();
        s1.model = "m1".into();
        let mut s2 = sample_slot();
        s2.model = "m2".into();

        store.reject(&s1, false, false, false, 60.0, 100.0, 300.0, None);
        store.reject(&s2, false, false, false, 15.0, 100.0, 300.0, None);

        let w = store.waiting(
            &[
                WaitingCandidateInput {
                    index: 0,
                    slot: s1,
                    stops: vec![],
                    model: "m1".into(),
                    provider: "openai".into(),
                    cooldown_until: 0.0,
                },
                WaitingCandidateInput {
                    index: 1,
                    slot: s2,
                    stops: vec![],
                    model: "m2".into(),
                    provider: "openai".into(),
                    cooldown_until: 0.0,
                },
            ],
            100.0,
        );
        assert_eq!(w["wait"]["slot_index"], json!(1));
        assert_eq!(w["wait"]["seconds"], json!(15.0));
        assert_eq!(w["wait"]["other_signal_ids"].as_array().unwrap().len(), 1);
    }
}
