//! Trusted completed/pending-tool recovery over explicit owner/task/binding authority.
//! The host atomically fences each attempt before effects and commits completed
//! state after joined tools/accounting. Uncaptured inflight frontiers remain fenced.
//! Account/deadline recovery belongs to the host; this port grants no new credit.
use serde::{ser::SerializeMap, Serialize, Serializer};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy)]
pub struct Budget {
    pub rounds: Option<usize>,
    pub tool_calls: Option<usize>,
    pub retained_bytes: usize,
    pub feedback_bytes: usize,
}

#[derive(Clone, Copy, Default)]
pub struct Limits {
    pub no_progress_rounds: usize,
    pub nonretryable_failure_rounds: usize,
}

#[derive(Default)]
pub struct Ledger {
    last_calls: Option<[u8; 32]>,
    last_world: String,
    last_evidence: Option<[u8; 32]>,
    last_failure: Option<[u8; 32]>,
    pub no_progress_streak: usize,
    pub nonretryable_failure_streak: usize,
}
impl Ledger {
    pub fn snapshot(&self) -> Value {
        json!({
            "codec": "sha256-token-sequence/v1",
            "last_calls": self.last_calls.map(hex::encode),
            "last_world": self.last_world,
            "last_evidence": self.last_evidence.map(hex::encode),
            "last_failure": self.last_failure.map(hex::encode),
            "no_progress_streak": self.no_progress_streak,
            "failure_streak": self.nonretryable_failure_streak
        })
    }
}

#[derive(Clone, Copy)]
pub struct Identity<'a> {
    pub owner: u64,
    pub task_id: &'a str,
    pub epoch: &'a str,
    pub binding: &'a str,
    pub session: &'a crate::session::ExecutionSession,
}
#[derive(Clone, Copy)]
pub struct View<'a> {
    pub identity: Identity<'a>,
    pub next_round: usize,
    pub tool_calls: usize,
    pub messages: &'a [Value],
    pub usage: &'a [Value],
    pub progress: &'a Ledger,
    pub budget: Budget,
    pub limits: Limits,
    pub model_account: Option<&'a Value>,
    pub deadline_unix_ms: Option<u64>,
}
/// The only caller allowed to supply recovery data is trusted composition.
/// load must acquire an exclusive recovery lease, reject inflight/terminal
/// frontiers and restore financial/time authority before returning state.
/// begin must durably CAS the frontier to inflight before returning success.
/// complete must CAS that same attempt to completed, never overwrite a newer
/// attempt. All callbacks must join their work before returning or unwinding.
pub enum Disposition {
    Continue,
    Suspend,
}
/// A trusted domain query supplies one observation for each exact saved call.
/// A locator alone is insufficient; adapters must refuse unresolved authority.
pub struct ReconciledTool {
    pub call_id: String,
    pub content: Value,
}
pub trait Port {
    fn binding(&self) -> &str;
    fn load(&self, identity: Identity<'_>) -> Result<Option<Value>, Value>;
    fn begin(&self, identity: Identity<'_>, round: usize) -> Result<(), Value>;
    /// Optional write-ahead capture after provider settlement and full-batch
    /// validation, before approvals or tools. Legacy ports remain inflight.
    fn pending(&self, _state: View<'_>) -> Result<(), Value> {
        Ok(())
    }
    /// Only a trusted reconciler may replace saved calls with observations.
    /// Never dispatch the old tools or reserve/pay the old provider round here.
    fn reconcile(
        &self,
        _identity: Identity<'_>,
        _state: &Value,
    ) -> Result<Vec<ReconciledTool>, Value> {
        Err(refused())
    }
    fn complete(&self, state: View<'_>) -> Result<Disposition, Value>;
}
impl View<'_> {
    pub fn capture_pending(&self) -> Value {
        let mut state = self.capture();
        state["tools_pending"] = json!(true);
        state
    }
    /// Explicit capture for a caller that needs owned storage state. The native
    /// driver itself borrows history and never clones it on the disabled path.
    pub fn capture(&self) -> Value {
        let mut state = json!({"format":"tofu.native-agent-checkpoint/v1", "owner_user_id":self.identity.owner,
            "task_id":self.identity.task_id,"epoch":self.identity.epoch,"binding":self.identity.binding,
            "next_round":self.next_round,"tool_calls":self.tool_calls,"messages":self.messages,"usage":self.usage,
            "round_limit":self.budget.rounds,"tool_limit":self.budget.tool_calls,
            "no_progress_limit":self.limits.no_progress_rounds,"failure_limit":self.limits.nonretryable_failure_rounds,
            "progress":self.progress.snapshot()});
        if let Some(account) = self.model_account {
            state["model_account"] = account.clone();
        }
        if let Some(deadline) = self.deadline_unix_ms {
            state["deadline_unix_ms"] = json!(deadline);
        }
        state
    }
}
impl Serialize for View<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.serialize_frontier(serializer, false)
    }
}
impl View<'_> {
    fn serialize_frontier<S: Serializer>(
        &self,
        serializer: S,
        pending: bool,
    ) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(
            14 + usize::from(pending)
                + usize::from(self.model_account.is_some())
                + usize::from(self.deadline_unix_ms.is_some()),
        ))?;
        map.serialize_entry("format", "tofu.native-agent-checkpoint/v1")?;
        map.serialize_entry("owner_user_id", &self.identity.owner)?;
        map.serialize_entry("task_id", self.identity.task_id)?;
        map.serialize_entry("epoch", self.identity.epoch)?;
        map.serialize_entry("binding", self.identity.binding)?;
        map.serialize_entry("next_round", &self.next_round)?;
        map.serialize_entry("tool_calls", &self.tool_calls)?;
        map.serialize_entry("messages", self.messages)?;
        map.serialize_entry("usage", self.usage)?;
        map.serialize_entry("round_limit", &self.budget.rounds)?;
        map.serialize_entry("tool_limit", &self.budget.tool_calls)?;
        map.serialize_entry("no_progress_limit", &self.limits.no_progress_rounds)?;
        map.serialize_entry("failure_limit", &self.limits.nonretryable_failure_rounds)?;
        map.serialize_entry("progress", &self.progress.snapshot())?;
        if let Some(account) = self.model_account {
            map.serialize_entry("model_account", account)?;
        }
        if let Some(deadline) = self.deadline_unix_ms {
            map.serialize_entry("deadline_unix_ms", &deadline)?;
        }
        if pending {
            map.serialize_entry("tools_pending", &true)?;
        }
        map.end()
    }
}

fn field(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

// Hash validated JSON tokens without materializing numeric values. Integer
// spelling stays exact; float bits match IEEE value. Object children sort by
// decoded keys and duplicate keys retain their last value.
const MAX_SIGNATURE_JSON_DEPTH: usize = 128;
struct JsonHash<'a> {
    text: &'a str,
    position: usize,
}
impl JsonHash<'_> {
    fn whitespace(&mut self) {
        while self
            .text
            .as_bytes()
            .get(self.position)
            .is_some_and(u8::is_ascii_whitespace)
        {
            self.position += 1;
        }
    }
    fn string(&mut self) -> Option<String> {
        let start = self.position;
        self.position += 1;
        loop {
            match self.text.as_bytes().get(self.position) {
                Some(b'"') => {
                    self.position += 1;
                    break;
                }
                Some(b'\\') => self.position += 2,
                Some(_) => self.position += 1,
                None => return None,
            }
        }
        serde_json::from_str(&self.text[start..self.position]).ok()
    }
    fn value(&mut self, depth: usize) -> Option<[u8; 32]> {
        let mut hash = Sha256::new();
        self.emit(&mut hash, depth)?;
        Some(hash.finalize().into())
    }
    fn emit(&mut self, hash: &mut Sha256, depth: usize) -> Option<()> {
        if depth > MAX_SIGNATURE_JSON_DEPTH {
            return None;
        }
        self.whitespace();
        let first = *self.text.as_bytes().get(self.position)?;
        match first {
            b'{' => {
                self.position += 1;
                self.whitespace();
                let mut members = BTreeMap::new();
                if self.text.as_bytes().get(self.position) != Some(&b'}') {
                    loop {
                        let key = self.string()?;
                        self.whitespace();
                        self.position += 1;
                        let child = self.value(depth + 1)?;
                        members.insert(key, child);
                        self.whitespace();
                        if self.text.as_bytes().get(self.position) == Some(&b'}') {
                            break;
                        }
                        self.position += 1;
                        self.whitespace();
                    }
                }
                self.position += 1;
                hash.update([6]);
                hash.update((members.len() as u64).to_le_bytes());
                for (key, value) in members {
                    field(hash, key.as_bytes());
                    hash.update(value);
                }
            }
            b'[' => {
                self.position += 1;
                self.whitespace();
                hash.update([5]);
                if self.text.as_bytes().get(self.position) != Some(&b']') {
                    loop {
                        self.emit(hash, depth + 1)?;
                        self.whitespace();
                        if self.text.as_bytes().get(self.position) == Some(&b']') {
                            break;
                        }
                        self.position += 1;
                    }
                }
                self.position += 1;
                hash.update([7]);
            }
            b'"' => {
                hash.update([2]);
                field(hash, self.string()?.as_bytes());
            }
            b't' => {
                self.position += 4;
                hash.update([1, 1]);
            }
            b'f' => {
                self.position += 5;
                hash.update([1, 0]);
            }
            b'N' => {
                self.position += 3;
                hash.update([3]);
                hash.update(f64::NAN.to_bits().to_le_bytes());
            }
            b'I' => {
                self.position += 8;
                hash.update([3]);
                hash.update(f64::INFINITY.to_bits().to_le_bytes());
            }
            b'-' if self.text[self.position..].starts_with("-Infinity") => {
                self.position += 9;
                hash.update([3]);
                hash.update(f64::NEG_INFINITY.to_bits().to_le_bytes());
            }
            b'n' => {
                self.position += 4;
                hash.update([0]);
            }
            _ => {
                let start = self.position;
                while self
                    .text
                    .as_bytes()
                    .get(self.position)
                    .is_some_and(|b| matches!(b, b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E'))
                {
                    self.position += 1;
                }
                let number = &self.text[start..self.position];
                if number.contains(['.', 'e', 'E']) {
                    hash.update([3]);
                    let number = number.parse::<f64>().ok()?;
                    hash.update(number.to_bits().to_le_bytes());
                } else {
                    hash.update([4]);
                    field(
                        hash,
                        if number == "-0" {
                            b"0"
                        } else {
                            number.as_bytes()
                        },
                    );
                }
            }
        }
        Some(())
    }
}

/// Refuse numeric-kind/value changes when validating persisted tool arguments.
fn lossless_arguments(text: &str) -> Option<Value> {
    let value: Value = serde_json::from_str(text).ok()?;
    let encoded = serde_json::to_string(&value).ok()?;
    let original = JsonHash { text, position: 0 }.value(0)?;
    let decoded = JsonHash {
        text: &encoded,
        position: 0,
    }
    .value(0)?;
    (original == decoded).then_some(value)
}

/// Validate the complete saved provider batch independently of a live catalog.
/// Its current execution permission is never inferred from this stored shape.
pub(crate) fn pending_calls(messages: &[Value]) -> Option<&[Value]> {
    let last = messages.last()?;
    if last["role"] != "assistant" {
        return None;
    }
    let calls = last["tool_calls"].as_array()?;
    if calls.is_empty() {
        return None;
    }
    let mut ids = BTreeSet::new();
    for call in calls {
        let id = call["id"].as_str().filter(|id| !id.is_empty())?;
        call["function"]["name"]
            .as_str()
            .filter(|name| !name.is_empty())?;
        if call["type"] != "function" || !ids.insert(id) {
            return None;
        }
        lossless_arguments(call["function"]["arguments"].as_str()?)?;
    }
    Some(calls)
}
// Checkpoint schema vocabulary only. Tool argument admission deliberately
// treats required null as missing and cannot validate persisted digest nulls.
pub(crate) fn valid(schema: &Value, value: &Value) -> bool {
    let supported = [
        "$schema",
        "$id",
        // Opaque application metadata definitions are exported to its owner.
        // References remain unsupported; these definitions add no instance rule.
        "$defs",
        "type",
        "required",
        "properties",
        "additionalProperties",
        "enum",
        "minimum",
        "maximum",
        "minLength",
        "maxLength",
        "minItems",
        "items",
    ];
    if !schema
        .as_object()
        .is_some_and(|node| node.keys().all(|key| supported.contains(&key.as_str())))
    {
        return false;
    }
    let matches = |kind: &str| match kind {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "integer" => value.as_u64().is_some(),
        "number" => value.as_f64().is_some_and(f64::is_finite),
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        _ => false,
    };
    let typed = match &schema["type"] {
        Value::String(kind) => matches(kind),
        Value::Array(kinds) => kinds.iter().any(|kind| kind.as_str().is_some_and(matches)),
        Value::Null => true,
        _ => false,
    };
    if !typed {
        return false;
    }
    if let Some(options) = schema["enum"].as_array() {
        if !options.contains(value) {
            return false;
        }
    }
    if let Some(number) = value.as_u64() {
        if schema["minimum"]
            .as_u64()
            .is_some_and(|minimum| number < minimum)
            || schema["maximum"]
                .as_u64()
                .is_some_and(|maximum| number > maximum)
        {
            return false;
        }
    }
    if value.as_u64().is_none() {
        if let Some(number) = value.as_f64() {
            if schema["minimum"]
                .as_f64()
                .is_some_and(|minimum| number < minimum)
                || schema["maximum"]
                    .as_f64()
                    .is_some_and(|maximum| number > maximum)
            {
                return false;
            }
        }
    }
    if let Some(text) = value.as_str() {
        let length = text.chars().count() as u64;
        if schema["minLength"]
            .as_u64()
            .is_some_and(|minimum| length < minimum)
            || schema["maxLength"]
                .as_u64()
                .is_some_and(|maximum| length > maximum)
        {
            return false;
        }
    }
    if let Some(array) = value.as_array() {
        if schema["minItems"]
            .as_u64()
            .is_some_and(|minimum| (array.len() as u64) < minimum)
        {
            return false;
        }
        if schema["items"].is_object() && array.iter().any(|v| !valid(&schema["items"], v)) {
            return false;
        }
    }
    if let Some(object) = value.as_object() {
        if let Some(required) = schema["required"].as_array() {
            if required
                .iter()
                .any(|key| !key.as_str().is_some_and(|key| object.contains_key(key)))
            {
                return false;
            }
        }
        if let Some(properties) = schema["properties"].as_object() {
            if schema["additionalProperties"] == false
                && object.keys().any(|key| !properties.contains_key(key))
            {
                return false;
            }
            if properties
                .iter()
                .any(|(key, node)| object.get(key).is_some_and(|value| !valid(node, value)))
            {
                return false;
            }
        }
    }
    true
}

fn refused() -> Value {
    json!({"kind":"agent_checkpoint","message":"native recovery frontier refused"})
}

#[cfg(test)]
mod deadline_schema_tests {
    use super::*;

    #[test]
    fn ledger_snapshot_keeps_leading_zeroes_and_absent_digests() {
        let snapshot = Ledger {
            last_calls: Some([0x0a; 32]),
            last_failure: Some([0xff; 32]),
            ..Default::default()
        }
        .snapshot();
        assert_eq!(snapshot["last_calls"], "0a".repeat(32));
        assert_eq!(snapshot["last_failure"], "ff".repeat(32));
        assert_eq!(snapshot["last_evidence"], Value::Null);
    }

    #[test]
    fn shared_deadline_accepts_fractional_seconds_and_rejects_invalid_bounds() {
        let schema = json!({"type":["number","null"],"minimum":0,"maximum":2000000001});
        assert!(valid(&schema, &json!(2000000000.125)));
        assert!(valid(&schema, &Value::Null));
        assert!(!valid(&schema, &json!(-0.125)));
        assert!(!valid(&schema, &json!(2000000001.125)));
        assert!(!valid(&schema, &json!(true)));
        assert!(!valid(&schema, &json!("2000000000.125")));
    }

    #[test]
    fn checkpoint_timestamp_bounds_preserve_exact_unsigned_integers() {
        let schema = json!({"type":"integer","minimum":0,"maximum":18446744073709551615u64});
        assert!(valid(&schema, &json!(0)));
        assert!(valid(&schema, &json!(u64::MAX)));
        assert!(!valid(&schema, &json!(-1)));
        assert!(!valid(&schema, &json!(true)));
        assert!(!valid(&schema, &json!(1.0)));
        assert!(!valid(
            &json!({"type":"integer","maximum":100}),
            &json!(101)
        ));
    }

    #[test]
    fn host_fee_checkpoint_shape_is_closed_and_preserves_integer_rounds() {
        let schema: Value = serde_json::from_str(include_str!(
            "../../../contracts/native_agent_checkpoint_v1.schema.json"
        ))
        .unwrap();
        let mut fees = json!({"format":"tofu.native-fee-checkpoint/v1","owner_user_id":7,
            "tenant_id":"","task_id":"task","logical_model":"alpha","provider_id":"provider-a",
            "wallet_user_id":"","reserved_micro":0,"rounds":[{"round":1,
            "cost":{"amounts":null,"price":{},"credits":{}}}]});
        assert!(valid(&schema["properties"]["host_fee_projection"], &fees));
        fees["rounds"][0]["task_id"] = json!("original-executor");
        assert!(valid(&schema["properties"]["host_fee_projection"], &fees));
        fees["rounds"][0]["billable_task_id"] = json!("original-root");
        assert!(valid(&schema["properties"]["host_fee_projection"], &fees));
        for invalid in [json!(""), json!(false), json!("x".repeat(513))] {
            fees["rounds"][0]["billable_task_id"] = invalid;
            assert!(!valid(&schema["properties"]["host_fee_projection"], &fees));
        }
        fees["rounds"][0]["billable_task_id"] = json!("original-root");
        fees["rounds"][0]["task_id"] = json!("");
        assert!(!valid(&schema["properties"]["host_fee_projection"], &fees));
        fees["rounds"][0]["task_id"] = json!(false);
        assert!(!valid(&schema["properties"]["host_fee_projection"], &fees));
        fees["rounds"][0].as_object_mut().unwrap().remove("task_id");
        fees["rounds"][0]["round"] = json!(true);
        assert!(!valid(&schema["properties"]["host_fee_projection"], &fees));
        fees["rounds"][0]["round"] = json!(1);
        fees["unexpected"] = json!(true);
        assert!(!valid(&schema["properties"]["host_fee_projection"], &fees));
    }
}
