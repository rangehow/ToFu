//! Pure-Rust ExecutionClock math, TerminalDelivery validation, and Principal key resolution.
//!
//! Mirrors `lib/agent_core/execution_clock.py`, `lib/agent_core/terminal_delivery.py`,
//! and `lib/agent_core/principal.py`.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::CoreError;

pub const TERMINAL_STATUSES: &[&str] = &["done", "error", "aborted", "interrupted"];

pub fn is_terminal_status(status: &str) -> bool {
    TERMINAL_STATUSES.contains(&status)
}

// ── ExecutionClock ───────────────────────────────────────────────────

pub fn clock_now_ms(origin_at_ms: i64, origin_monotonic_ns: i128, now_monotonic_ns: i128) -> i64 {
    let delta_ns = (now_monotonic_ns - origin_monotonic_ns).max(0);
    origin_at_ms.saturating_add((delta_ns / 1_000_000) as i64)
}

pub fn clock_at_monotonic_ms(
    origin_at_ms: i64,
    origin_monotonic_ns: i128,
    monotonic_seconds: f64,
) -> i64 {
    let target_ns = (monotonic_seconds * 1_000_000_000.0) as i128;
    let delta_ns = (target_ns - origin_monotonic_ns).max(0);
    origin_at_ms.saturating_add((delta_ns / 1_000_000) as i64)
}

/// Decide which execution clock fields to stamp on `event` (returns None if already stamped or relayed).
#[allow(clippy::too_many_arguments)]
pub fn compute_clock_stamps(
    origin_at_ms: i64,
    origin_monotonic_ns: i128,
    clock_id: &str,
    now_monotonic_ns: i128,
    task_id: Option<&str>,
    task_attempt_id: Option<&str>,
    event_task_id: Option<&str>,
    event_attempt_id: Option<&str>,
    event_type: Option<&str>,
    has_execution_at_ms: bool,
) -> Option<Value> {
    if let Some(etid) = event_task_id {
        if !etid.is_empty() && Some(etid) != task_id {
            return None;
        }
    }
    if let Some(eaid) = event_attempt_id {
        if !eaid.is_empty() && Some(eaid) != task_attempt_id {
            return None;
        }
    }
    if has_execution_at_ms {
        return None;
    }
    let at_ms = clock_now_ms(origin_at_ms, origin_monotonic_ns, now_monotonic_ns);
    if event_type == Some("delta") {
        Some(json!({ "executionAtMs": at_ms }))
    } else {
        Some(json!({
            "executionAtMs": at_ms,
            "executionOriginAtMs": origin_at_ms,
            "executionClockId": clock_id,
        }))
    }
}

// ── TerminalDelivery ─────────────────────────────────────────────────

pub fn terminal_persistence_identity(status: &str, content_epoch: i64, content: &str) -> Value {
    let digest = hex::encode(Sha256::digest(content.as_bytes()));
    json!([status, content_epoch, digest])
}

pub fn validate_terminal_identity(
    expected_task_id: &str,
    expected_owner_user_id: i64,
    actual_task_id: Option<&str>,
    actual_owner_user_id: Option<i64>,
) -> Result<(), CoreError> {
    if actual_task_id != Some(expected_task_id)
        || actual_owner_user_id != Some(expected_owner_user_id)
    {
        return Err(CoreError::value("terminal delivery identity changed"));
    }
    Ok(())
}

pub fn canonicalize_terminal_payload(value: &Value) -> Result<Value, CoreError> {
    if !value.is_object() {
        return Err(CoreError::value(
            "terminal persistence payload must be an object",
        ));
    }
    let encoded = serde_json::to_string(value)
        .map_err(|e| CoreError::value(format!("terminal persistence payload not JSON: {e}")))?;
    serde_json::from_str(&encoded).map_err(|e| {
        CoreError::value(format!(
            "terminal persistence payload roundtrip failed: {e}"
        ))
    })
}

/// Stateful per-task `TerminalDelivery` handle held in `RpcState.terminal_deliveries`.
#[derive(Debug, Clone)]
pub struct TerminalDeliveryState {
    pub task_id: String,
    pub owner_user_id: i64,
    pub prepared: Option<Value>,
    pub preparation_identity: Option<Value>,
    pub preparing: bool,
    pub acknowledged: bool,
    pub delivering: bool,
}

impl TerminalDeliveryState {
    pub fn new(
        task_id: &str,
        owner_user_id: &Value,
        validate_bind: bool,
        receiver_callable: bool,
        already_bound: bool,
        has_preparer: bool,
        preparer_callable: bool,
    ) -> Result<Self, CoreError> {
        let uid = if owner_user_id.is_boolean() {
            None
        } else {
            owner_user_id.as_i64()
        };
        if validate_bind {
            if task_id.is_empty() || uid.is_none_or(|n| n < 1) {
                return Err(CoreError::value(
                    "terminal delivery requires owned task identity",
                ));
            }
            if !receiver_callable || already_bound {
                return Err(CoreError::value(
                    "terminal delivery requires one callable receiver",
                ));
            }
            if has_preparer && !preparer_callable {
                return Err(CoreError::value(
                    "terminal persistence preparer must be callable",
                ));
            }
        }
        Ok(Self {
            task_id: task_id.to_owned(),
            owner_user_id: uid.unwrap_or(0),
            prepared: None,
            preparation_identity: None,
            preparing: false,
            acknowledged: false,
            delivering: false,
        })
    }

    pub fn begin_prepare(
        &mut self,
        actual_task_id: Option<&str>,
        actual_owner_user_id: Option<i64>,
        status: &str,
        content: &str,
        content_epoch: i64,
        has_preparer: bool,
    ) -> Result<Value, CoreError> {
        validate_terminal_identity(
            &self.task_id,
            self.owner_user_id,
            actual_task_id,
            actual_owner_user_id,
        )?;
        if !is_terminal_status(status) || !has_preparer {
            return Ok(json!({ "action": "none" }));
        }
        let identity = terminal_persistence_identity(status, content_epoch, content);
        if let Some(ref prepared) = self.prepared {
            if Some(&identity) != self.preparation_identity.as_ref() {
                return Err(CoreError::value("terminal persistence input changed"));
            }
            return Ok(json!({ "action": "cached", "prepared": prepared }));
        }
        if self.preparing {
            return Err(CoreError::runtime(
                "recursive terminal persistence preparation",
            ));
        }
        self.preparing = true;
        Ok(json!({ "action": "prepare", "identity": identity }))
    }

    pub fn finish_prepare(
        &mut self,
        succeeded: bool,
        value: Option<&Value>,
        identity: Option<&Value>,
    ) -> Result<Value, CoreError> {
        self.preparing = false;
        if !succeeded {
            return Ok(Value::Null);
        }
        let canon = canonicalize_terminal_payload(value.unwrap_or(&Value::Null))?;
        self.prepared = Some(canon.clone());
        self.preparation_identity = identity.cloned();
        Ok(json!({ "prepared": canon }))
    }

    pub fn begin_deliver(
        &mut self,
        actual_task_id: Option<&str>,
        actual_owner_user_id: Option<i64>,
        status: &str,
    ) -> Result<Value, CoreError> {
        validate_terminal_identity(
            &self.task_id,
            self.owner_user_id,
            actual_task_id,
            actual_owner_user_id,
        )?;
        if !is_terminal_status(status) || self.acknowledged {
            return Ok(json!({ "action": "skip" }));
        }
        if self.delivering {
            return Err(CoreError::runtime("recursive terminal delivery"));
        }
        self.delivering = true;
        Ok(json!({ "action": "deliver" }))
    }

    pub fn finish_deliver(&mut self, acknowledged: bool, failed: bool) -> Result<Value, CoreError> {
        self.delivering = false;
        if !failed {
            if !acknowledged {
                return Err(CoreError::runtime("terminal receiver did not acknowledge"));
            }
            self.acknowledged = true;
        }
        Ok(Value::Bool(true))
    }
}

// ── Principal ────────────────────────────────────────────────────────

pub fn resolve_principal_key(
    owner_user_id: Option<&Value>,
    key_id: Option<&str>,
    remote_addr: Option<&str>,
) -> String {
    if let Some(uid) = owner_user_id {
        if !uid.is_null() {
            let s = match uid {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => {
                    if *b {
                        "True".to_owned()
                    } else {
                        "False".to_owned()
                    }
                }
                other => other.to_string(),
            };
            return format!("owner:{s}");
        }
    }
    if let Some(kid) = key_id {
        if !kid.is_empty() {
            return format!("key:{kid}");
        }
    }
    let ip = match remote_addr.map(str::trim) {
        Some(addr) if !addr.is_empty() => addr.split('%').next().unwrap_or("unknown"),
        _ => "unknown",
    };
    format!("ip:{ip}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_principal_key_precedence_and_ipv6_zone() {
        assert_eq!(
            resolve_principal_key(Some(&json!(42)), Some("k1"), Some("1.2.3.4")),
            "owner:42"
        );
        assert_eq!(
            resolve_principal_key(None, Some("k1"), Some("1.2.3.4")),
            "key:k1"
        );
        assert_eq!(
            resolve_principal_key(None, None, Some("fe80::1%eth0")),
            "ip:fe80::1"
        );
        assert_eq!(resolve_principal_key(None, None, None), "ip:unknown");
    }

    #[test]
    fn stamps_clock_only_once_and_skips_delta_origin() {
        let s1 = compute_clock_stamps(
            1000,
            500_000_000,
            "clk",
            750_000_000,
            Some("t1"),
            None,
            Some("t1"),
            None,
            Some("delta"),
            false,
        )
        .unwrap();
        assert_eq!(s1["executionAtMs"], json!(1250));
        assert!(s1.get("executionOriginAtMs").is_none());

        let s2 = compute_clock_stamps(
            1000,
            500_000_000,
            "clk",
            750_000_000,
            Some("t1"),
            None,
            Some("t1"),
            None,
            Some("done"),
            false,
        )
        .unwrap();
        assert_eq!(s2["executionOriginAtMs"], json!(1000));
        assert_eq!(s2["executionClockId"], json!("clk"));

        // Relayed child frame skipped
        assert!(compute_clock_stamps(
            1000,
            500_000_000,
            "clk",
            750_000_000,
            Some("t1"),
            None,
            Some("other"),
            None,
            Some("done"),
            false
        )
        .is_none());
    }
}
