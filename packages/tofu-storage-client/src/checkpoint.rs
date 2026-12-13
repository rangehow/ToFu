//! Instance-bound native checkpoint control (`packages/tofu-storage-client/src`).
//!
//! The transport supplies one attempt and its scope/close checks. This port
//! keeps no database and no retry loop; a stale binding never auto-refreshes
//! (the daemon's runtime UUID fences capability IDs across a restart).

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

use crate::contract::contract;
use crate::error::{StorageError, StorageResult};
use crate::timed_lock::TimedLock;

/// `(runtime_id, maximum_response_bytes, available)`.
pub type Binding = (String, u64, bool);

#[derive(Default)]
struct BindingState {
    bindings: BTreeMap<u64, Binding>,
    unavailable: Option<Binding>,
    closed: bool,
}

pub(crate) fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or(0.0)
}

pub struct CheckpointPort {
    timeout: Duration,
    negotiation: TimedLock,
    state: Mutex<BindingState>,
}

/// The transport half the port borrows for one call.
pub trait CheckpointTransport {
    fn request_once(
        &self,
        operation: &str,
        payload: Map<String, Value>,
        owner: u64,
        deadline_unix_ms: u64,
    ) -> StorageResult<Value>;
    fn check_scope(&self, owner: u64) -> StorageResult<()>;
    fn is_closed(&self) -> bool;
}

impl CheckpointPort {
    pub fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            negotiation: TimedLock::default(),
            state: Mutex::new(BindingState::default()),
        }
    }

    pub fn close(&self) {
        self.lock_unbounded().closed = true;
    }

    fn lock_unbounded(&self) -> MutexGuard<'_, BindingState> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn open(
        &self,
        transport: &dyn CheckpointTransport,
        owner: u64,
        closed: bool,
    ) -> StorageResult<()> {
        if owner == 0 {
            return Err(StorageError::new(
                "database_forbidden",
                "native checkpoint owner differs",
            ));
        }
        transport.check_scope(owner)?;
        if closed || transport.is_closed() {
            return Err(StorageError::new(
                "database_unavailable",
                "native checkpoint client closed",
            ));
        }
        Ok(())
    }

    pub fn binding(
        &self,
        transport: &dyn CheckpointTransport,
        owner: u64,
        deadline_unix_ms: u64,
    ) -> StorageResult<Binding> {
        let closed = self.lock_unbounded().closed;
        self.open(transport, owner, closed)?;
        let Some(remaining) = crate::policy::compose_stage_budget(
            self.timeout.as_secs_f64(),
            deadline_unix_ms as f64 / 1000.0 - now_seconds(),
        ) else {
            return Err(StorageError::new(
                "database_timeout",
                "checkpoint binding deadline elapsed",
            ));
        };
        // One binding negotiation at a time, for at most the caller's budget.
        let Some(_negotiation) = self.negotiation.acquire(Duration::from_secs_f64(remaining))
        else {
            return Err(StorageError::new(
                "database_timeout",
                "checkpoint binding deadline elapsed",
            ));
        };
        {
            let state = self.lock_unbounded();
            self.open(transport, owner, state.closed)?;
            if let Some(binding) = &state.unavailable {
                return Ok(binding.clone());
            }
            if let Some(binding) = state.bindings.get(&owner) {
                return Ok(binding.clone());
            }
        }
        if deadline_unix_ms as f64 / 1000.0 <= now_seconds() {
            return Err(StorageError::new(
                "database_timeout",
                "checkpoint binding deadline elapsed",
            ));
        }
        let result = transport.request_once(
            &contract().checkpoint_capabilities_operation,
            Map::new(),
            owner,
            deadline_unix_ms,
        )?;
        let binding = validate_capabilities(&result)?;
        let mut state = self.lock_unbounded();
        self.open(transport, owner, state.closed)?;
        if !binding.2 {
            state.unavailable = Some(binding.clone());
            return Ok(binding);
        }
        state.bindings.insert(owner, binding.clone());
        Ok(binding)
    }

    pub fn available(
        &self,
        transport: &dyn CheckpointTransport,
        owner: u64,
    ) -> StorageResult<bool> {
        let deadline = ((now_seconds() + self.timeout.as_secs_f64()) * 1000.0) as u64;
        Ok(self.binding(transport, owner, deadline)?.2)
    }

    pub fn control(
        &self,
        transport: &dyn CheckpointTransport,
        operation: &str,
        payload: Map<String, Value>,
        owner: u64,
        deadline_unix_ms: u64,
        response_bytes: u64,
    ) -> StorageResult<Value> {
        let contract = contract();
        if !contract
            .checkpoint_operations
            .iter()
            .any(|name| name == operation)
            || response_bytes == 0
            || response_bytes > isize::MAX as u64
            || deadline_unix_ms == 0
        {
            return Err(StorageError::new(
                "database_protocol_error",
                "invalid checkpoint control admission",
            ));
        }
        let (runtime_id, _maximum, available) = self.binding(transport, owner, deadline_unix_ms)?;
        if !available {
            return Err(StorageError::new(
                "database_unsupported",
                "selected authority lacks durable native checkpoint control",
            ));
        }
        if deadline_unix_ms as f64 / 1000.0 <= now_seconds() {
            return Err(StorageError::new(
                "database_timeout",
                "checkpoint deadline elapsed before effects",
            ));
        }
        let closed = self.lock_unbounded().closed;
        self.open(transport, owner, closed)?;
        let mut request = Map::new();
        request.insert(
            "format".to_owned(),
            Value::from(contract.checkpoint_transport_format.clone()),
        );
        request.insert("runtime_id".to_owned(), Value::from(runtime_id));
        request.insert("operation".to_owned(), Value::from(operation));
        request.insert("payload".to_owned(), Value::Object(payload));
        request.insert("response_bytes".to_owned(), Value::from(response_bytes));
        let result = transport.request_once(
            &contract.checkpoint_control_operation,
            request,
            owner,
            deadline_unix_ms,
        )?;
        let closed = self.lock_unbounded().closed;
        self.open(transport, owner, closed)?;
        let valid = result.get("format").and_then(Value::as_str)
            == Some(contract.checkpoint_format.as_str())
            && result.get("accepted").is_some_and(Value::is_boolean);
        if !valid {
            return Err(StorageError::new(
                "database_protocol_error",
                "invalid checkpoint control response",
            ));
        }
        Ok(result)
    }
}

fn validate_capabilities(result: &Value) -> StorageResult<Binding> {
    let invalid = || {
        StorageError::new(
            "database_protocol_error",
            "invalid checkpoint capability response",
        )
    };
    let object = result.as_object().ok_or_else(invalid)?;
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    if keys
        != [
            "available",
            "format",
            "maximum_response_bytes",
            "runtime_id",
        ]
    {
        return Err(invalid());
    }
    if object["format"].as_str() != Some(contract().checkpoint_transport_format.as_str()) {
        return Err(invalid());
    }
    let available = object["available"].as_bool().ok_or_else(invalid)?;
    let maximum = match &object["maximum_response_bytes"] {
        Value::Number(number) if number.is_u64() && number.as_u64() > Some(0) => {
            number.as_u64().unwrap()
        }
        _ => return Err(invalid()),
    };
    let runtime_id = object["runtime_id"].as_str().ok_or_else(invalid)?;
    let canonical = uuid::Uuid::parse_str(runtime_id)
        .map(|parsed| parsed.hyphenated().to_string() == runtime_id)
        .unwrap_or(false);
    if !canonical {
        return Err(StorageError::new(
            "database_protocol_error",
            "invalid checkpoint runtime identity",
        ));
    }
    Ok((runtime_id.to_owned(), maximum, available))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;

    struct MockTransport {
        closed: AtomicBool,
        allowed_owner: u64,
        capability_calls: AtomicUsize,
        control_calls: AtomicUsize,
        capability_response: Mutex<StorageResult<Value>>,
        control_response: Mutex<StorageResult<Value>>,
        last_control_payload: Mutex<Option<Map<String, Value>>>,
    }

    impl MockTransport {
        fn new(allowed_owner: u64, available: bool, runtime_id: &str) -> Self {
            let cap = json!({
                "format": contract().checkpoint_transport_format,
                "runtime_id": runtime_id,
                "maximum_response_bytes": 65536,
                "available": available,
            });
            let ctrl = json!({
                "format": contract().checkpoint_format,
                "accepted": true,
            });
            Self {
                closed: AtomicBool::new(false),
                allowed_owner,
                capability_calls: AtomicUsize::new(0),
                control_calls: AtomicUsize::new(0),
                capability_response: Mutex::new(Ok(cap)),
                control_response: Mutex::new(Ok(ctrl)),
                last_control_payload: Mutex::new(None),
            }
        }
    }

    impl CheckpointTransport for MockTransport {
        fn request_once(
            &self,
            operation: &str,
            payload: Map<String, Value>,
            _owner: u64,
            _deadline_unix_ms: u64,
        ) -> StorageResult<Value> {
            if operation == contract().checkpoint_capabilities_operation {
                self.capability_calls.fetch_add(1, Ordering::SeqCst);
                self.capability_response.lock().unwrap().clone()
            } else {
                self.control_calls.fetch_add(1, Ordering::SeqCst);
                *self.last_control_payload.lock().unwrap() = Some(payload);
                self.control_response.lock().unwrap().clone()
            }
        }

        fn check_scope(&self, owner: u64) -> StorageResult<()> {
            if owner != self.allowed_owner {
                return Err(StorageError::new(
                    "database_forbidden",
                    "scope mismatch in test transport",
                ));
            }
            Ok(())
        }

        fn is_closed(&self) -> bool {
            self.closed.load(Ordering::SeqCst)
        }
    }

    fn future_deadline_ms() -> u64 {
        ((now_seconds() + 60.0) * 1000.0) as u64
    }

    #[test]
    fn binding_negotiates_once_caches_per_owner_and_executes_control() {
        let runtime_id = "123e4567-e89b-12d3-a456-426614174000";
        let transport = MockTransport::new(7, true, runtime_id);
        let port = CheckpointPort::new(Duration::from_secs(5));

        assert!(port.available(&transport, 7).expect("available check"));
        assert_eq!(transport.capability_calls.load(Ordering::SeqCst), 1);

        // Second binding reuses cache without another RPC.
        let binding = port.binding(&transport, 7, future_deadline_ms()).unwrap();
        assert_eq!(binding, (runtime_id.to_owned(), 65536, true));
        assert_eq!(transport.capability_calls.load(Ordering::SeqCst), 1);

        // Valid control call sends expected envelope and validates response.
        let op = contract().checkpoint_operations[0].clone();
        let mut body = Map::new();
        body.insert("turnId".into(), json!("t-1"));
        let res = port
            .control(&transport, &op, body, 7, future_deadline_ms(), 1024)
            .expect("control succeeds");
        assert_eq!(res["accepted"], true);
        assert_eq!(transport.control_calls.load(Ordering::SeqCst), 1);

        let sent = transport
            .last_control_payload
            .lock()
            .unwrap()
            .clone()
            .unwrap();
        assert_eq!(sent["format"], contract().checkpoint_transport_format);
        assert_eq!(sent["runtime_id"], runtime_id);
        assert_eq!(sent["operation"], op);
        assert_eq!(sent["response_bytes"], 1024);
        assert_eq!(sent["payload"]["turnId"], "t-1");
    }

    #[test]
    fn unavailable_authority_is_cached_and_refuses_control_with_unsupported() {
        let runtime_id = "123e4567-e89b-12d3-a456-426614174000";
        let transport = MockTransport::new(7, false, runtime_id);
        let port = CheckpointPort::new(Duration::from_secs(5));

        assert!(!port
            .available(&transport, 7)
            .expect("available returns false"));
        assert_eq!(transport.capability_calls.load(Ordering::SeqCst), 1);

        let op = contract().checkpoint_operations[0].clone();
        let err = port
            .control(&transport, &op, Map::new(), 7, future_deadline_ms(), 512)
            .unwrap_err();
        assert_eq!(err.code, "database_unsupported");
        assert_eq!(
            err.message,
            "selected authority lacks durable native checkpoint control"
        );
        assert_eq!(transport.capability_calls.load(Ordering::SeqCst), 1);
        assert_eq!(transport.control_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn refuses_scope_close_deadline_admission_and_malformed_wire_responses() {
        let runtime_id = "123e4567-e89b-12d3-a456-426614174000";
        let transport = MockTransport::new(7, true, runtime_id);
        let port = CheckpointPort::new(Duration::from_secs(5));
        let op = contract().checkpoint_operations[0].clone();

        // Owner == 0 and scope mismatch.
        let zero_err = port
            .binding(&transport, 0, future_deadline_ms())
            .unwrap_err();
        assert_eq!(zero_err.code, "database_forbidden");
        assert_eq!(zero_err.message, "native checkpoint owner differs");

        let scope_err = port
            .binding(&transport, 8, future_deadline_ms())
            .unwrap_err();
        assert_eq!(scope_err.code, "database_forbidden");
        assert_eq!(scope_err.message, "scope mismatch in test transport");

        // Expired deadline fails before RPC.
        let expired_err = port.binding(&transport, 7, 1).unwrap_err();
        assert_eq!(expired_err.code, "database_timeout");
        assert_eq!(expired_err.message, "checkpoint binding deadline elapsed");
        assert_eq!(transport.capability_calls.load(Ordering::SeqCst), 0);

        // Control admission rejections.
        for (bad_op, bad_bytes, bad_deadline) in [
            ("not.a.checkpoint.op", 128u64, future_deadline_ms()),
            (op.as_str(), 0, future_deadline_ms()),
            (op.as_str(), (isize::MAX as u64) + 1, future_deadline_ms()),
            (op.as_str(), 128, 0),
        ] {
            let err = port
                .control(&transport, bad_op, Map::new(), 7, bad_deadline, bad_bytes)
                .unwrap_err();
            assert_eq!(err.code, "database_protocol_error");
            assert_eq!(err.message, "invalid checkpoint control admission");
        }

        // Malformed control response rejected.
        *transport.control_response.lock().unwrap() =
            Ok(json!({"format": "wrong", "accepted": true}));
        let bad_resp = port
            .control(&transport, &op, Map::new(), 7, future_deadline_ms(), 128)
            .unwrap_err();
        assert_eq!(bad_resp.code, "database_protocol_error");
        assert_eq!(bad_resp.message, "invalid checkpoint control response");

        // Closed port and closed transport both fail with database_unavailable.
        let closed_port = CheckpointPort::new(Duration::from_secs(5));
        closed_port.close();
        let closed_err = closed_port
            .binding(&transport, 7, future_deadline_ms())
            .unwrap_err();
        assert_eq!(closed_err.code, "database_unavailable");
        assert_eq!(closed_err.message, "native checkpoint client closed");

        transport.closed.store(true, Ordering::SeqCst);
        let t_closed = port
            .binding(&transport, 7, future_deadline_ms())
            .unwrap_err();
        assert_eq!(t_closed.code, "database_unavailable");
    }

    #[test]
    fn validate_capabilities_enforces_exact_keys_bounds_and_canonical_uuid() {
        let fmt = &contract().checkpoint_transport_format;
        let uuid = "123e4567-e89b-12d3-a456-426614174000";

        let invalid_cases = [
            json!("not-object"),
            json!({"format": fmt, "runtime_id": uuid, "maximum_response_bytes": 1}),
            json!({"format": fmt, "runtime_id": uuid, "maximum_response_bytes": 1, "available": true, "extra": 1}),
            json!({"format": "other", "runtime_id": uuid, "maximum_response_bytes": 1, "available": true}),
            json!({"format": fmt, "runtime_id": uuid, "maximum_response_bytes": 0, "available": true}),
            json!({"format": fmt, "runtime_id": uuid, "maximum_response_bytes": -5, "available": true}),
            json!({"format": fmt, "runtime_id": uuid, "maximum_response_bytes": 1, "available": "yes"}),
        ];
        for case in invalid_cases {
            let err = validate_capabilities(&case).unwrap_err();
            assert_eq!(err.code, "database_protocol_error", "{case}");
            assert_eq!(
                err.message, "invalid checkpoint capability response",
                "{case}"
            );
        }

        // Uppercase or non-UUID runtime_id triggers exact runtime identity error.
        for bad_uuid in [
            "123E4567-E89B-12D3-A456-426614174000",
            "123e4567e89b12d3a456426614174000",
            "not-a-uuid",
        ] {
            let err = validate_capabilities(&json!({
                "format": fmt,
                "runtime_id": bad_uuid,
                "maximum_response_bytes": 1024,
                "available": true,
            }))
            .unwrap_err();
            assert_eq!(err.code, "database_protocol_error");
            assert_eq!(err.message, "invalid checkpoint runtime identity");
        }
    }
}
