//! Bounded runtime health table and failure classification, ported from
//! `packages/tofu-model-routing/src`.

use serde_json::{json, Value};

pub const CREDENTIAL_SOURCE_UNAVAILABLE: &str = "credential_source_unavailable";

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HealthTarget {
    pub scope: String,
    pub entity_id: String,
    pub related_id: String,
}

impl HealthTarget {
    pub fn new(
        scope: impl Into<String>,
        entity_id: impl Into<String>,
        related_id: impl Into<String>,
    ) -> Self {
        Self {
            scope: scope.into(),
            entity_id: entity_id.into(),
            related_id: related_id.into(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct HealthEntry {
    pub failures: u32,
    pub unavailable_until: f64,
    pub expires_at: f64,
    pub reason: String,
}

/// Map one typed failure to its narrowest truthful health scope.
pub fn classify_failure(status_code: Option<i64>, kind: &str) -> &'static str {
    let normalized = kind.to_lowercase();
    if matches!(
        normalized.as_str(),
        "subscription_quota_exhausted" | "subscription_account_rejected"
    ) {
        return "subscription_account";
    }
    if status_code == Some(404)
        || matches!(
            normalized.as_str(),
            "route_missing"
                | "model_not_found"
                | "deployment_not_found"
                | "upstream_model_not_found"
        )
    {
        return "deployment";
    }
    if matches!(status_code, Some(401 | 402))
        || matches!(
            normalized.as_str(),
            "credential_rejected"
                | "payment_required"
                | "invalid_api_key"
                | "credential_source_unavailable"
        )
    {
        return "credential";
    }
    if status_code == Some(403)
        || matches!(
            normalized.as_str(),
            "credential_deployment_forbidden" | "model_entitlement_denied"
        )
    {
        return "credential_deployment";
    }
    if matches!(
        normalized.as_str(),
        "network"
            | "connect_timeout"
            | "connection_error"
            | "tls_error"
            | "proxy_error"
            | "stream_idle_timeout"
    ) {
        return "connection";
    }
    "deployment"
}

pub fn target_for_failure(
    provider_id: &str,
    deployment_id: &str,
    connection_id: &str,
    credential_id: &str,
    subscription_account_id: &str,
    status_code: Option<i64>,
    kind: &str,
) -> HealthTarget {
    let scope = classify_failure(status_code, kind);
    match scope {
        "subscription_account" => {
            if !subscription_account_id.is_empty() {
                HealthTarget::new(scope, subscription_account_id, provider_id)
            } else {
                HealthTarget::new("credential", credential_id, "")
            }
        }
        "connection" => HealthTarget::new(scope, connection_id, ""),
        "credential" => HealthTarget::new(scope, credential_id, ""),
        "credential_deployment" => HealthTarget::new(scope, credential_id, deployment_id),
        _ => HealthTarget::new("deployment", deployment_id, ""),
    }
}

/// Process-local LRU-bounded health table matching `RouteHealthRegistry`.
#[derive(Clone, Debug)]
pub struct HealthTable {
    pub max_entries: usize,
    pub ttl_seconds: f64,
    // Ordered oldest-to-newest (matches Python OrderedDict with move_to_end/popitem(last=False)).
    entries: Vec<(HealthTarget, HealthEntry)>,
}

impl HealthTable {
    pub fn new(max_entries: i64, ttl_seconds: f64) -> Self {
        Self {
            max_entries: max_entries.clamp(64, 16_384) as usize,
            ttl_seconds: ttl_seconds.clamp(60.0, 24.0 * 3600.0),
            entries: Vec::new(),
        }
    }

    pub fn prune(&mut self, now: f64) -> usize {
        let before = self.entries.len();
        self.entries.retain(|(_, entry)| entry.expires_at > now);
        let expired = before - self.entries.len();
        if self.entries.len() > self.max_entries {
            let drop_count = self.entries.len() - self.max_entries;
            self.entries.drain(0..drop_count);
        }
        expired
    }

    pub fn clear_failure(&mut self, target: &HealthTarget, reason_prefix: &str) -> bool {
        let Some(pos) = self.entries.iter().position(|(t, _)| t == target) else {
            return false;
        };
        if !reason_prefix.is_empty() && !self.entries[pos].1.reason.starts_with(reason_prefix) {
            return false;
        }
        self.entries.remove(pos);
        true
    }

    pub fn clear_target(&mut self, target: &HealthTarget) {
        if let Some(pos) = self.entries.iter().position(|(t, _)| t == target) {
            self.entries.remove(pos);
        }
    }

    pub fn record_failure(
        &mut self,
        target: HealthTarget,
        reason: &str,
        cooldown_seconds: Option<f64>,
        now: f64,
    ) {
        self.prune(now);
        if let Some(pos) = self.entries.iter().position(|(t, _)| t == &target) {
            if cooldown_seconds.is_none() && self.entries[pos].1.unavailable_until > now {
                let item = self.entries.remove(pos);
                self.entries.push(item);
                return;
            }
            let (_, prev) = self.entries.remove(pos);
            let failures = (prev.failures + 1).min(16);
            self.insert_entry(target, failures, reason, cooldown_seconds, now);
        } else {
            self.insert_entry(target, 1, reason, cooldown_seconds, now);
        }
        self.prune(now);
    }

    fn insert_entry(
        &mut self,
        target: HealthTarget,
        failures: u32,
        reason: &str,
        cooldown_seconds: Option<f64>,
        now: f64,
    ) {
        let base = match target.scope.as_str() {
            "deployment" => 60.0,
            "connection" => 30.0,
            "credential" => 300.0,
            "credential_deployment" => 600.0,
            "subscription_account" => 300.0,
            _ => 60.0,
        };
        let cooldown = match cooldown_seconds {
            Some(c) => c.max(0.0).min(self.ttl_seconds),
            None => (base * 2.0f64.powi((failures as i32) - 1)).min(self.ttl_seconds),
        };
        let reason_text = if reason.is_empty() { "failure" } else { reason };
        let bounded_reason: String = reason_text.chars().take(256).collect();
        self.entries.push((
            target,
            HealthEntry {
                failures,
                unavailable_until: now + cooldown,
                expires_at: now + self.ttl_seconds,
                reason: bounded_reason,
            },
        ));
    }

    pub fn record_success(
        &mut self,
        provider_id: &str,
        deployment_id: &str,
        connection_id: &str,
        credential_id: &str,
        subscription_account_id: &str,
    ) {
        let mut targets = vec![
            HealthTarget::new("deployment", deployment_id, ""),
            HealthTarget::new("connection", connection_id, ""),
            HealthTarget::new("credential", credential_id, ""),
            HealthTarget::new("credential_deployment", credential_id, deployment_id),
        ];
        if !subscription_account_id.is_empty() {
            targets.push(HealthTarget::new(
                "subscription_account",
                subscription_account_id,
                provider_id,
            ));
        }
        self.entries.retain(|(t, _)| !targets.contains(t));
    }

    pub fn target_unavailable(&self, target: &HealthTarget, now: f64) -> bool {
        self.entries
            .iter()
            .find(|(t, _)| t == target)
            .is_some_and(|(_, entry)| entry.unavailable_until > now)
    }

    pub fn candidate_state(
        &mut self,
        provider_id: &str,
        deployment_id: &str,
        connection_id: &str,
        credential_id: &str,
        subscription_account_id: &str,
        now: f64,
    ) -> (bool, f64, Vec<String>) {
        let mut targets = vec![
            HealthTarget::new("deployment", deployment_id, ""),
            HealthTarget::new("connection", connection_id, ""),
            HealthTarget::new("credential", credential_id, ""),
            HealthTarget::new("credential_deployment", credential_id, deployment_id),
        ];
        if !subscription_account_id.is_empty() {
            targets.push(HealthTarget::new(
                "subscription_account",
                subscription_account_id,
                provider_id,
            ));
        }
        self.prune(now);
        let mut penalty = 0.0;
        let mut reasons = Vec::new();
        let mut unavailable = false;
        for target in &targets {
            if let Some(pos) = self.entries.iter().position(|(t, _)| t == target) {
                let item = self.entries.remove(pos);
                penalty += f64::from(item.1.failures);
                if item.1.unavailable_until > now {
                    unavailable = true;
                    reasons.push(format!("{}:{}", item.0.scope, item.1.reason));
                }
                self.entries.push(item);
            }
        }
        (unavailable, penalty, reasons)
    }

    pub fn snapshot(&mut self, limit: i64, now: f64) -> Value {
        let pruned = self.prune(now);
        let capped = limit.clamp(1, 256) as usize;
        let start = self.entries.len().saturating_sub(capped);
        let rows: Vec<Value> = self.entries[start..]
            .iter()
            .map(|(target, entry)| {
                json!({
                    "scope": target.scope,
                    "entity_id": target.entity_id,
                    "related_id": target.related_id,
                    "failures": entry.failures,
                    "cooldown_remaining": (entry.unavailable_until - now).max(0.0),
                    "expires_in": (entry.expires_at - now).max(0.0),
                    "reason": entry.reason,
                })
            })
            .collect();
        json!({
            "entries": rows,
            "count": self.entries.len(),
            "capacity": self.max_entries,
            "ttl_seconds": self.ttl_seconds,
            "pruned": pruned,
        })
    }
}
