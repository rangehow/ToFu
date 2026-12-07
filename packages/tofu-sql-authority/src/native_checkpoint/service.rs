//! Lazy-admitting, instance-bound native checkpoint RPC service
//! (`lib/storage_authority_sql/native_checkpoint_service.py`).

use std::collections::BTreeSet;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use serde_json::{Map, Value};

use super::config::NativeCheckpointConfiguration;
use super::controller::{NativeControlError, NativeSqlCheckpoint};
use super::{
    CAPABILITIES_OPERATION, CONTROL_OPERATION, ENVELOPE_BYTES, OPERATIONS, TRANSPORT_FORMAT, TRANSPORT_OWNER_FIELD,
};
use crate::backend::Backend;
use crate::error::StorageError;
use crate::server::MAX_FRAME_BYTES;
use crate::sync_util::{lock_unpoisoned, wait_timeout_unpoisoned, wait_unpoisoned};

struct ServiceState {
    closed: bool,
    loading: bool,
    controller: Option<Arc<NativeSqlCheckpoint>>,
    failure: Option<String>,
}

pub struct NativeCheckpointService {
    backend: Arc<Backend>,
    configuration: Option<NativeCheckpointConfiguration>,
    read_only: bool,
    runtime_id: String,
    state: Mutex<ServiceState>,
    condvar: Condvar,
}

impl NativeCheckpointService {
    pub fn new(backend: Arc<Backend>, configuration: Option<NativeCheckpointConfiguration>, read_only: bool) -> Self {
        Self {
            backend,
            configuration,
            read_only,
            runtime_id: uuid::Uuid::new_v4().to_string(),
            state: Mutex::new(ServiceState { closed: false, loading: false, controller: None, failure: None }),
            condvar: Condvar::new(),
        }
    }

    pub fn runtime_id(&self) -> &str {
        &self.runtime_id
    }

    fn verify_owner(&self, payload: &Value) -> Result<u64, StorageError> {
        let owner = payload
            .as_object()
            .and_then(|map| map.get(TRANSPORT_OWNER_FIELD))
            .and_then(|value| match value {
                Value::Number(number) if number.is_u64() => number.as_u64(),
                _ => None,
            })
            .filter(|value| *value > 0);
        let Some(owner) = owner else {
            return Err(StorageError::new("database_forbidden", "native checkpoint owner differs"));
        };
        if let Some(config) = &self.configuration {
            if owner != config.owner_user_id {
                return Err(StorageError::new("database_forbidden", "native checkpoint owner differs"));
            }
        }
        Ok(owner)
    }

    fn get_controller(&self, deadline: Instant) -> Result<Option<Arc<NativeSqlCheckpoint>>, StorageError> {
        let config = {
            let mut state = lock_unpoisoned(&self.state);
            if state.closed {
                return Err(StorageError::new("database_unavailable", "native checkpoint service closed"));
            }
            while state.loading {
                let now = Instant::now();
                if now >= deadline {
                    return Err(StorageError::new(
                        "database_timeout",
                        "native checkpoint initialization deadline elapsed",
                    ));
                }
                let (next, _) = wait_timeout_unpoisoned(&self.condvar, state, deadline - now);
                state = next;
                if state.closed {
                    return Err(StorageError::new("database_unavailable", "native checkpoint service closed"));
                }
            }
            if Instant::now() >= deadline {
                return Err(StorageError::new("database_timeout", "native checkpoint initialization deadline elapsed"));
            }
            if let Some(controller) = &state.controller {
                return Ok(Some(Arc::clone(controller)));
            }
            if state.failure.is_some() {
                return Err(StorageError::new("database_unavailable", "native checkpoint image admission failed"));
            }
            let Some(config) = self.configuration.clone().filter(|_| !self.read_only) else {
                return Ok(None);
            };
            state.loading = true;
            config
        };

        let opened = NativeSqlCheckpoint::open(Arc::clone(&self.backend), config, self.read_only);
        let (controller, failure) = match opened {
            Ok(controller) => (Some(controller), None),
            Err(error) => (None, Some(error)),
        };

        {
            let mut state = lock_unpoisoned(&self.state);
            state.controller = controller.clone();
            state.failure = failure.clone();
            state.loading = false;
            self.condvar.notify_all();
            if state.closed {
                return Err(StorageError::new("database_unavailable", "native checkpoint service closed"));
            }
        }

        if failure.is_some() {
            return Err(StorageError::new("database_unavailable", "native checkpoint image admission failed"));
        }
        if Instant::now() >= deadline {
            return Err(StorageError::new("database_timeout", "native checkpoint initialization deadline elapsed"));
        }
        Ok(controller)
    }

    pub fn dispatch(
        &self,
        kind: &str,
        operation: &str,
        payload: &Value,
        deadline: Instant,
    ) -> Result<Value, StorageError> {
        self.verify_owner(payload)?;
        let Some(map) = payload.as_object() else {
            return Err(StorageError::protocol("invalid checkpoint capability admission"));
        };
        let maximum = MAX_FRAME_BYTES - ENVELOPE_BYTES;

        if operation == CAPABILITIES_OPERATION {
            if kind != "query" || map.len() != 1 || !map.contains_key(TRANSPORT_OWNER_FIELD) {
                return Err(StorageError::protocol("invalid checkpoint capability admission"));
            }
            let controller = self.get_controller(deadline)?;
            let max_response = match &controller {
                Some(ctrl) => maximum.min(ctrl.maximum()),
                None => maximum,
            };
            let mut result = Map::new();
            result.insert("format".into(), Value::String(TRANSPORT_FORMAT.into()));
            result.insert("available".into(), Value::Bool(controller.is_some()));
            result.insert("runtime_id".into(), Value::String(self.runtime_id.clone()));
            result.insert("maximum_response_bytes".into(), Value::from(max_response as i64));
            return Ok(Value::Object(result));
        }

        let keys: BTreeSet<&str> = map.keys().map(String::as_str).collect();
        let expected: BTreeSet<&str> =
            [TRANSPORT_OWNER_FIELD, "format", "runtime_id", "operation", "payload", "response_bytes"]
                .into_iter()
                .collect();
        let response_bytes = map.get("response_bytes").and_then(|v| match v {
            Value::Number(n) if n.is_i64() => n.as_i64(),
            _ => None,
        });
        let response_bytes = response_bytes.filter(|v| *v > 0 && (*v as usize) <= maximum);
        let control_op = map.get("operation").and_then(Value::as_str);

        let Some(control_op) = control_op.filter(|op| OPERATIONS.contains(op)) else {
            return Err(StorageError::protocol("invalid or stale checkpoint control admission"));
        };
        let Some(response_bytes) = response_bytes else {
            return Err(StorageError::protocol("invalid or stale checkpoint control admission"));
        };
        if operation != CONTROL_OPERATION
            || kind != "command"
            || keys != expected
            || map["format"].as_str() != Some(TRANSPORT_FORMAT)
            || map["runtime_id"].as_str() != Some(self.runtime_id.as_str())
            || !map["payload"].is_object()
        {
            return Err(StorageError::protocol("invalid or stale checkpoint control admission"));
        }

        let controller = self.get_controller(deadline)?;
        let Some(controller) = controller else {
            return Err(StorageError::new(
                "database_unsupported",
                "selected authority lacks durable native checkpoint control",
            ));
        };

        match controller.control(control_op, &map["payload"], deadline, response_bytes as usize) {
            Ok(value) => Ok(value),
            Err(NativeControlError::Storage(error)) => Err(error),
            Err(NativeControlError::Native(_)) => Err(StorageError::protocol("native checkpoint invocation refused")),
        }
    }

    pub fn close(&self) {
        let controller = {
            let mut state = lock_unpoisoned(&self.state);
            state.closed = true;
            self.condvar.notify_all();
            while state.loading {
                state = wait_unpoisoned(&self.condvar, state);
            }
            state.controller.clone()
        };
        if let Some(controller) = controller {
            let _ = controller.close();
        }
    }
}
