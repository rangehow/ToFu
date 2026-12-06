//! Scope and durable evidence for an approved fetch-quality rule.
//! The optimizer's existing proposal and action tables own these records.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const FLAG: &str = "native_fetch_quality";
pub const ACTION_TYPE: &str = "block_search_domain";
pub const APPLY: &str = "optimizer.action.record";
pub const REVERT: &str = "optimizer.action.revert";
pub const ACTIVE: &str = "optimizer.action.list";
pub const ID_PREFIX: &str = "fetch-quality:";
const SCHEMA: &str = "tofu.optimizer.fetch-quality/v1";
const MILLIS_PER_DAY: u64 = 86_400_000;
const DEFAULT_TTL_DAYS: u64 = 7;
const MAX_TTL_DAYS: u64 = 30;

pub fn owns_operation(owner: u64, operation: &str, payload: &Map<String, Value>) -> bool {
    if owner == 0
        || payload.get("user_id").and_then(Value::as_u64) != Some(owner)
        || payload.get(FLAG).and_then(Value::as_bool) != Some(true)
    {
        return false;
    }
    match operation {
        APPLY | REVERT => {
            payload.len() == 3
                && payload
                    .get("proposal_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.trim().is_empty() && id.chars().count() <= 128)
        }
        ACTIVE => payload.len() == 2,
        _ => false,
    }
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    schema: String,
    pub domain: String,
    pub expires_at_unix_ms: u64,
}

impl Rule {
    pub fn for_proposal(action_type: &str, args: &str, now_unix_ms: u64) -> Option<Self> {
        if action_type != ACTION_TYPE {
            return None;
        }
        let args: Value = serde_json::from_str(args).ok()?;
        let raw = args["domain"].as_str()?;
        let domain = raw.trim().trim_end_matches('.').to_ascii_lowercase();
        if !valid_domain(&domain) {
            return None;
        }
        let days = match args.get("ttl_days") {
            None => DEFAULT_TTL_DAYS,
            Some(value) => value.as_u64()?,
        };
        if !(1..=MAX_TTL_DAYS).contains(&days) {
            return None;
        }
        Some(Self {
            schema: SCHEMA.to_owned(),
            domain,
            expires_at_unix_ms: now_unix_ms.checked_add(days * MILLIS_PER_DAY)?,
        })
    }

    pub fn from_metric(metric: &str) -> Option<Self> {
        let rule: Self = serde_json::from_str(metric).ok()?;
        (rule.schema == SCHEMA && valid_domain(&rule.domain) && rule.expires_at_unix_ms > 0)
            .then_some(rule)
    }

    pub fn is_active(&self, now_unix_ms: u64) -> bool {
        self.expires_at_unix_ms > now_unix_ms
    }
}

fn valid_domain(domain: &str) -> bool {
    !domain.is_empty()
        && domain.len() <= 253
        && domain.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rule_uses_the_reviewed_domain_and_expires_at_the_exact_boundary() {
        let now = 5000;
        let rule = Rule::for_proposal(
            ACTION_TYPE,
            r#"{"domain":"Example.test.","ttl_days":1}"#,
            now,
        )
        .unwrap();
        assert_eq!(rule.domain, "example.test");
        assert!(rule.is_active(now + MILLIS_PER_DAY - 1));
        assert!(!rule.is_active(now + MILLIS_PER_DAY));
        let serialized = serde_json::to_string(&rule).unwrap();
        assert_eq!(Rule::from_metric(&serialized), Some(rule));
        assert!(Rule::from_metric(r#"{"domain":"example.test"}"#).is_none());
        for args in [
            r#"{"domain":"https://example.test"}"#,
            r#"{"domain":"*.example.test"}"#,
            r#"{"domain":"example.test","ttl_days":0}"#,
            r#"{"domain":"example.test","ttl_days":31}"#,
        ] {
            assert!(
                Rule::for_proposal(ACTION_TYPE, args, now).is_none(),
                "{args}"
            );
        }
    }

    #[test]
    fn native_requests_accept_only_the_owner_and_a_retained_proposal_selector() {
        let command = json!({"user_id":8,FLAG:true,"proposal_id":"owned"});
        assert!(owns_operation(8, APPLY, command.as_object().unwrap()));
        assert!(!owns_operation(9, APPLY, command.as_object().unwrap()));
        assert!(!owns_operation(8, ACTIVE, command.as_object().unwrap()));
        let read = json!({"user_id":8,FLAG:true});
        assert!(owns_operation(8, ACTIVE, read.as_object().unwrap()));
        assert!(!owns_operation(8, REVERT, read.as_object().unwrap()));
    }
}
