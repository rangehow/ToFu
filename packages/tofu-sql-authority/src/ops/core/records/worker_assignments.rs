//! Ownership for Worker assignments in the shared SQL record table.

use serde_json::Value;
use tofu_contracts::worker_assignment::{LEGACY_KEY_PREFIX, NAMESPACE};

use crate::error::{fail, OpResult};
use crate::payload::{integer, Payload};
use crate::session::{Session, SqlValue};

pub(super) struct OwnerScope {
    owner: u64,
    prefix: String,
}

impl OwnerScope {
    pub(super) fn for_namespace(namespace: &str, payload: &Payload) -> OpResult<Option<Self>> {
        if namespace != NAMESPACE {
            return Ok(None);
        }
        if payload.get("tenant_id").is_some_and(|tenant| tenant != "") {
            return fail("database_forbidden", "Worker assignment escaped its owner scope");
        }
        let owner = integer(payload, "user_id", None, Some(1), None)? as u64;
        Ok(Some(Self { owner, prefix: format!("{owner}:") }))
    }

    pub(super) fn owns(&self, key: &str, value: &Value) -> bool {
        if !value.is_object() {
            return false;
        }
        let recorded_owner = value.get("owner").filter(|owner| !owner.is_null());
        if key.strip_prefix(&self.prefix).is_some_and(|id| !id.is_empty()) {
            return recorded_owner.is_none_or(|owner| owner.as_u64() == Some(self.owner));
        }
        key.strip_prefix(LEGACY_KEY_PREFIX).is_some_and(|id| !id.is_empty())
            && recorded_owner.and_then(Value::as_u64) == Some(self.owner)
    }

    pub(super) fn accepts_key(&self, key: &str) -> bool {
        [self.prefix.as_str(), LEGACY_KEY_PREFIX]
            .into_iter()
            .any(|prefix| key.strip_prefix(prefix).is_some_and(|id| !id.is_empty()))
    }

    /// Apply ownership in the query before the existing cursor and page limit.
    pub(super) fn list_predicate(&self, session: &Session<'_>, params: &mut Vec<SqlValue>) -> String {
        let (object, kind, owner_text, number) = if session.sqlite_connection().is_some() {
            (
                "json_valid(value_json) AND json_type(CASE WHEN json_valid(value_json) THEN value_json ELSE '{}' END) = 'object'",
                "json_type(CASE WHEN json_valid(value_json) THEN value_json ELSE '{}' END, '$.owner')",
                "CAST(json_extract(CASE WHEN json_valid(value_json) THEN value_json ELSE '{}' END, '$.owner') AS TEXT)",
                "integer",
            )
        } else {
            (
                "jsonb_typeof(value_json::jsonb) = 'object'",
                "jsonb_typeof(value_json::jsonb -> 'owner')",
                "(value_json::jsonb ->> 'owner')",
                "number",
            )
        };
        let owner_matches = format!("{kind} = '{number}' AND {owner_text} = ?");
        let legacy_length = LEGACY_KEY_PREFIX.len() as i64;
        params.extend([
            SqlValue::from(format!("{}_%", self.prefix)),
            SqlValue::from(self.owner.to_string()),
            SqlValue::Integer(legacy_length),
            SqlValue::from(LEGACY_KEY_PREFIX),
            SqlValue::Integer(legacy_length),
            SqlValue::from(self.owner.to_string()),
        ]);
        format!(
            " AND ({object}) AND (
                (record_key LIKE ? AND ({kind} IS NULL OR {kind} = 'null' OR ({owner_matches})))
                OR (substr(record_key, 1, ?) = ? AND length(record_key) > ? AND {owner_matches})
            )"
        )
    }
}
