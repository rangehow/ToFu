//! Retry HUD i18n field synthesis, cooldown wait labels, and bounded retry-phase
//! emission budgets.
//!
//! Pure-Rust authority for `lib/llm_dispatch/retry_i18n.py`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde_json::{json, Map, Value};

pub const GATEWAY_RETRY_TOKEN: &str = "Upstream error";
pub const ROUTE_UNAVAILABLE_REASON_PREFIX: &str = "Model route unavailable: ";

pub const RETRY_REASON_KEYS: &[(&str, &str)] = &[
    (
        "Waiting for network recovery",
        "stream.retryReason.networkRecovery",
    ),
    (
        "Endpoint unreachable",
        "stream.retryReason.endpointUnreachable",
    ),
    ("Request timed out", "stream.retryReason.requestTimedOut"),
    (
        "Waiting for model (rate-limited)",
        "stream.retryReason.waitingForModel",
    ),
    (
        "Key balance exhausted",
        "stream.retryReason.keyBalanceExhausted",
    ),
    ("Upstream error", "stream.retryReason.upstreamError"),
    (
        "Waiting for model (retry backoff)",
        "stream.retryReason.waitingBackoff",
    ),
    (
        "Waiting for model (shared project limit)",
        "stream.retryReason.waitingSharedProject",
    ),
    ("Rate limited (429)", "stream.retryReason.rateLimited"),
    (
        "Subscription quota reached",
        "stream.retryReason.subscriptionQuotaReached",
    ),
];

pub const COOLDOWN_WAIT_REASON_TOKENS: &[&str] = &[
    "Waiting for network recovery",
    "Waiting for model (retry backoff)",
    "Waiting for model (shared project limit)",
];

pub fn retry_reason_key(reason: &str) -> Option<&'static str> {
    RETRY_REASON_KEYS
        .iter()
        .find(|(k, _)| *k == reason)
        .map(|(_, v)| *v)
}

pub fn retry_reason_keys_map() -> BTreeMap<String, String> {
    RETRY_REASON_KEYS
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

pub fn constants_json() -> Value {
    json!({
        "gateway_retry_token": GATEWAY_RETRY_TOKEN,
        "route_unavailable_reason_prefix": ROUTE_UNAVAILABLE_REASON_PREFIX,
        "retry_reason_keys": retry_reason_keys_map(),
        "cooldown_wait_reason_tokens": COOLDOWN_WAIT_REASON_TOKENS,
    })
}

pub fn cooldown_wait_label(causes: &BTreeSet<String>) -> (&'static str, i64) {
    if causes.contains("quota") {
        return ("Subscription quota reached", 429);
    }
    if causes.contains("contention") {
        return ("Waiting for model (shared project limit)", 0);
    }
    if !causes.is_empty() && !causes.contains("rate_limit") {
        return ("Waiting for model (retry backoff)", 0);
    }
    ("Waiting for model (rate-limited)", 429)
}

pub fn retry_phase_fields(
    model: &str,
    attempt: i64,
    reason: &str,
    status_code: i64,
    legacy_detail: &str,
) -> Value {
    let label = if model.is_empty() { "the model" } else { model };
    let (detail_key, detail_args): (&str, Map<String, Value>) = if reason == "Network recovered" {
        let mut args = Map::new();
        args.insert("model".into(), json!(label));
        ("stream.phase.connectingModel", args)
    } else if reason == "Subscription quota reached" {
        let mut args = Map::new();
        args.insert("model".into(), json!(label));
        args.insert("attempt".into(), json!(attempt));
        ("stream.phase.subscriptionQuotaReached", args)
    } else if let Some(msg) = reason.strip_prefix(ROUTE_UNAVAILABLE_REASON_PREFIX) {
        let mut args = Map::new();
        args.insert("model".into(), json!(label));
        args.insert("attempt".into(), json!(attempt));
        args.insert("message".into(), json!(msg));
        ("stream.phase.retryRouteUnavailable", args)
    } else if reason == "Key balance exhausted" {
        let mut args = Map::new();
        args.insert("reason".into(), json!(reason));
        args.insert("model".into(), json!(label));
        args.insert("attempt".into(), json!(attempt));
        if let Some(rk) = retry_reason_key(reason) {
            args.insert("reasonKey".into(), json!(rk));
        }
        ("stream.phase.retryReason", args)
    } else if COOLDOWN_WAIT_REASON_TOKENS.contains(&reason) {
        let mut args = Map::new();
        args.insert("reason".into(), json!(reason));
        args.insert("model".into(), json!(label));
        if let Some(rk) = retry_reason_key(reason) {
            args.insert("reasonKey".into(), json!(rk));
        }
        if status_code != 0 {
            args.insert("attempt".into(), json!(attempt));
        }
        ("stream.phase.retryCooldownWait", args)
    } else if status_code == 429 {
        let mut args = Map::new();
        args.insert("model".into(), json!(label));
        args.insert("attempt".into(), json!(attempt));
        ("stream.phase.retryRateLimited", args)
    } else if reason == GATEWAY_RETRY_TOKEN {
        let mut args = Map::new();
        args.insert("model".into(), json!(label));
        args.insert("attempt".into(), json!(attempt));
        if status_code != 0 {
            args.insert("status".into(), json!(status_code));
        }
        ("stream.phase.retryGateway", args)
    } else if !reason.is_empty() {
        let mut args = Map::new();
        args.insert("reason".into(), json!(reason));
        args.insert("model".into(), json!(label));
        args.insert("attempt".into(), json!(attempt));
        if let Some(rk) = retry_reason_key(reason) {
            args.insert("reasonKey".into(), json!(rk));
        }
        ("stream.phase.retryReason", args)
    } else {
        let mut args = Map::new();
        args.insert("model".into(), json!(label));
        args.insert("attempt".into(), json!(attempt));
        ("stream.phase.retryGeneric", args)
    };

    json!({
        "detail": legacy_detail,
        "detailKey": detail_key,
        "detailArgs": detail_args,
    })
}

#[derive(Clone, Debug, Default)]
pub struct RetryPhaseEventBudget {
    pub max_signatures: usize,
    pub max_events_per_signature: usize,
    occurrences: HashMap<String, usize>,
    pending_waits: HashSet<String>,
}

impl RetryPhaseEventBudget {
    pub const DEFAULT_MAX_SIGNATURES: usize = 8;
    pub const DEFAULT_MAX_EVENTS_PER_SIGNATURE: usize = 16;

    pub fn new(max_signatures: usize, max_events_per_signature: usize) -> Self {
        Self {
            max_signatures,
            max_events_per_signature,
            occurrences: HashMap::new(),
            pending_waits: HashSet::new(),
        }
    }

    pub fn maximum_events(&self) -> usize {
        self.max_signatures * self.max_events_per_signature
    }

    pub fn should_emit(&mut self, sig_key: &str) -> bool {
        if !self.occurrences.contains_key(sig_key) {
            if self.occurrences.len() >= self.max_signatures {
                return false;
            }
            self.occurrences.insert(sig_key.to_owned(), 0);
        }
        let occ = self.occurrences.get_mut(sig_key).unwrap();
        *occ += 1;
        let occurrence = *occ;
        let shift = self.max_events_per_signature.saturating_sub(1);
        let limit = 1usize.checked_shl(shift as u32).unwrap_or(usize::MAX);
        if occurrence > limit {
            return false;
        }
        (occurrence & (occurrence - 1)) == 0
    }

    pub fn should_emit_wait(&mut self, sig_key: &str) -> bool {
        let emit = self.should_emit(sig_key);
        let half_shift = (self.max_events_per_signature / 2).saturating_sub(1);
        let half_limit = 1usize.checked_shl(half_shift as u32).unwrap_or(usize::MAX);
        if self.occurrences.get(sig_key).copied().unwrap_or(0) > half_limit {
            return false;
        }
        if emit {
            self.pending_waits.insert(sig_key.to_owned());
        }
        emit
    }

    pub fn complete_wait(&mut self, sig_key: &str) -> bool {
        self.pending_waits.remove(sig_key)
    }

    pub fn step_emit(&mut self, sig_key: &str, advance: usize, wait_mode: bool) -> Value {
        if !self.occurrences.contains_key(sig_key) {
            if self.occurrences.len() >= self.max_signatures {
                return json!({"emit": false, "skip": Value::Null, "full": true});
            }
            self.occurrences.insert(sig_key.to_owned(), 0);
        }
        let occ = self.occurrences.get_mut(sig_key).unwrap();
        *occ = occ.saturating_add(advance).saturating_add(1);
        let occurrence = *occ;
        let full = self.occurrences.len() >= self.max_signatures;
        let shift = self.max_events_per_signature.saturating_sub(1);
        let limit = 1usize.checked_shl(shift as u32).unwrap_or(usize::MAX);
        let half_shift = (self.max_events_per_signature / 2).saturating_sub(1);
        let half_limit = 1usize.checked_shl(half_shift as u32).unwrap_or(usize::MAX);
        let effective_limit = if wait_mode { half_limit } else { limit };
        let emit = occurrence <= effective_limit && (occurrence & (occurrence - 1)) == 0;
        if wait_mode && emit {
            self.pending_waits.insert(sig_key.to_owned());
        }
        let skip: Option<usize> = if occurrence >= limit {
            None
        } else {
            let next_pow2 = occurrence
                .checked_add(1)
                .and_then(usize::checked_next_power_of_two);
            match next_pow2 {
                Some(next) if next <= limit => Some(next - occurrence - 1),
                _ => None,
            }
        };
        json!({"emit": emit, "skip": skip, "full": full})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_emits_powers_of_two_and_caps_signatures() {
        let mut b = RetryPhaseEventBudget::new(8, 16);
        assert_eq!(b.maximum_events(), 128);
        let mut emitted = 0;
        for _ in 0..100_000 {
            if b.should_emit("sig0") {
                emitted += 1;
            }
        }
        assert_eq!(emitted, 16);
        for i in 1..8 {
            assert!(b.should_emit(&format!("sig{i}")));
        }
        assert!(!b.should_emit("sig8"));
    }

    #[test]
    fn cooldown_wait_label_precedence() {
        let s: BTreeSet<String> = ["quota", "contention", "rate_limit"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(cooldown_wait_label(&s), ("Subscription quota reached", 429));
        let s2: BTreeSet<String> = ["contention", "rate_limit"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            cooldown_wait_label(&s2),
            ("Waiting for model (shared project limit)", 0)
        );
        let s3: BTreeSet<String> = ["error"].into_iter().map(String::from).collect();
        assert_eq!(
            cooldown_wait_label(&s3),
            ("Waiting for model (retry backoff)", 0)
        );
    }

    #[test]
    fn retry_phase_fields_branches() {
        let f = retry_phase_fields("claude-opus-5", 2, "Upstream error", 502, "legacy");
        assert_eq!(f["detailKey"], json!("stream.phase.retryGateway"));
        assert_eq!(f["detailArgs"]["status"], json!(502));
        let f2 = retry_phase_fields(
            "claude-opus-5",
            1,
            "Model route unavailable: no channel",
            503,
            "legacy",
        );
        assert_eq!(f2["detailKey"], json!("stream.phase.retryRouteUnavailable"));
        assert_eq!(f2["detailArgs"]["message"], json!("no channel"));
    }
}
