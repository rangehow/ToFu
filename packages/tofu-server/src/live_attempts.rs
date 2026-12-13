//! The engine's live attempts, as this front-door process can observe them.
//!
//! `GET /health/quiescence` must answer from the process that *owns* the
//! attempts (`tofu_front_host::routes::quiescence`), and which process that is
//! depends on the topology the manager composed:
//!
//! * **This process runs the engine** (`resident_control == None`, the
//!   standalone and in-process deployments): every attempt registers into
//!   `NativeEnginePortsFactory::command_registry`, the same
//!   `Arc<ActiveTurnRegistry>` the launcher holds, so `active_count()` is the
//!   count itself rather than a copy of it.
//! * **This process is the split API front door** (`TOFU_PROCESS_ROLE=api`): the
//!   attempts live in the resident execution host and are observable exactly the
//!   way `tofu-manager` observes them — a `command_control_v1` `health` call on
//!   the published endpoint, whose `activeTurns` is that registry's
//!   `active_count()`.
//!
//! Both ports answer `Unobservable { reason }` — never a number — when they
//! cannot see the engine: a missing service record, a record that is not
//! `ready`, an incarnation that is gone, or a control call that fails. That is
//! the whole point of the endpoint: `quiet` is a claim only a measurement may
//! make.

use crate::execution_host::engine::{
    ActiveTurnRegistry, CommandControlClient, ControlEndpoint, EXECUTION_SERVICE_STATE_NAME,
};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tofu_front_host::routes::quiescence::{LiveAttempts, LiveAttemptsProbe};

/// `source` for the in-process registry reading.
pub const SOURCE_REGISTRY: &str = "engine_registry";

/// `source` for the resident control-surface reading.
pub const SOURCE_CONTROL: &str = "engine_control_health";

/// Reply budget for the resident `health` call. Below the front host's own
/// `routes::quiescence::PROBE_DEADLINE` so a slow engine is reported as
/// `unknown` by this probe, with its reason, instead of by the route's backstop.
pub const CONTROL_REPLY_BUDGET_MS: u64 = 1_500;

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// The engine's attempts, counted in this process's own registry.
pub struct RegistryLiveAttempts {
    registry: Arc<ActiveTurnRegistry>,
}

impl RegistryLiveAttempts {
    pub fn new(registry: Arc<ActiveTurnRegistry>) -> Self {
        Self { registry }
    }
}

impl LiveAttemptsProbe for RegistryLiveAttempts {
    fn live_attempts(&self) -> LiveAttempts {
        LiveAttempts::counted(SOURCE_REGISTRY, self.registry.active_count() as u64)
    }
}

/// The resident execution host's attempts, read over its published control
/// endpoint (`health` -> `activeTurns`).
pub struct ResidentLiveAttempts {
    state_file: PathBuf,
    owner_id: u64,
}

impl ResidentLiveAttempts {
    /// `state_file` is `data/execution-service.json`; `owner_id` is the scope the
    /// control call is made in (the registry count itself is owner-independent,
    /// but a control call is always owner-scoped).
    pub fn new(state_file: PathBuf, owner_id: u64) -> Self {
        Self {
            state_file,
            owner_id,
        }
    }

    /// The record's own name, for reasons a reader can act on.
    pub fn state_file(&self) -> &Path {
        &self.state_file
    }
}

impl LiveAttemptsProbe for ResidentLiveAttempts {
    fn live_attempts(&self) -> LiveAttempts {
        let endpoint = match ControlEndpoint::from_current_service_state(&self.state_file) {
            Ok(endpoint) => endpoint,
            Err(reason) => return LiveAttempts::unobservable(SOURCE_CONTROL, reason),
        };
        let deadline = now_unix_ms() + CONTROL_REPLY_BUDGET_MS;
        match CommandControlClient::call(
            &endpoint,
            "health",
            "",
            self.owner_id,
            Value::Object(serde_json::Map::new()),
            Some(deadline),
        ) {
            Ok(reply) => match reply.get("activeTurns").and_then(Value::as_u64) {
                Some(count) => LiveAttempts::counted(SOURCE_CONTROL, count),
                None => LiveAttempts::unobservable(
                    SOURCE_CONTROL,
                    "the engine's health reply carries no activeTurns count",
                ),
            },
            Err(error) => LiveAttempts::unobservable(
                SOURCE_CONTROL,
                format!("{}: {}", error.code, error.detail),
            ),
        }
    }
}

/// The probe a front door with `resident_control` should attach.
///
/// Split API process -> the resident record (the attempts are not here);
/// standalone/in-process -> this process's own registry.
pub fn for_front_door(
    resident_control: Option<&Path>,
    owner_id: u64,
    registry: Option<Arc<ActiveTurnRegistry>>,
) -> Option<Arc<dyn LiveAttemptsProbe>> {
    match resident_control {
        Some(path) => Some(Arc::new(ResidentLiveAttempts::new(
            path.to_path_buf(),
            owner_id,
        ))),
        None => registry.map(|registry| {
            Arc::new(RegistryLiveAttempts::new(registry)) as Arc<dyn LiveAttemptsProbe>
        }),
    }
}

/// The record file name `for_front_door` expects, for callers that only have a
/// data directory.
pub fn state_file_in(data_dir: &Path) -> PathBuf {
    data_dir.join(EXECUTION_SERVICE_STATE_NAME)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tofu_core_rs::engine::cancel::CancelToken;
    use tofu_core_rs::engine::resident::{
        ActiveTurnGuard, ActiveTurnRegistration, CommandControlServer, ResidentControlHandler,
    };

    fn scratch(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "tofu-server-live-attempts-{label}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn process_start_ticks() -> u64 {
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
        stat.rsplit_once(')')
            .unwrap()
            .1
            .split_whitespace()
            .nth(19)
            .unwrap()
            .parse()
            .unwrap()
    }

    /// Registers a live attempt; the returned guard keeps it registered.
    fn register(
        registry: &Arc<ActiveTurnRegistry>,
        owner: u64,
        task_id: &str,
    ) -> (CancelToken, ActiveTurnGuard) {
        let cancel = CancelToken::new();
        let guard = registry
            .register(ActiveTurnRegistration {
                owner_user_id: owner,
                task_id: task_id.into(),
                conversation_id: "conv-quiescence".into(),
                turn_id: "turn-1".into(),
                attempt_id: "att-1".into(),
                status: "running".into(),
                cancel: cancel.clone(),
                pid: None,
            })
            .unwrap();
        (cancel, guard)
    }

    fn publish(path: &Path, endpoint: &ControlEndpoint) {
        std::fs::write(
            path,
            serde_json::json!({
                "format": "tofu.execution-service/v1",
                "state": "ready",
                "serviceId": endpoint.service_id,
                "commandControl": endpoint.to_json(),
                "pid": std::process::id(),
                "processStartTime": process_start_ticks(),
            })
            .to_string(),
        )
        .unwrap();
    }

    #[test]
    fn the_in_process_registry_counts_what_the_engine_registered() {
        let registry = ActiveTurnRegistry::new();
        let port = RegistryLiveAttempts::new(Arc::clone(&registry));
        assert_eq!(
            port.live_attempts(),
            LiveAttempts::counted(SOURCE_REGISTRY, 0),
            "an idle engine is a measured zero"
        );
        let _first = register(&registry, 1, "task-1");
        let _second = register(&registry, 1, "task-2");
        let live = port.live_attempts();
        assert_eq!(live, LiveAttempts::counted(SOURCE_REGISTRY, 2), "{live:?}");
        drop(_second);
        assert_eq!(
            port.live_attempts(),
            LiveAttempts::counted(SOURCE_REGISTRY, 1),
            "the count follows the registry, not a snapshot taken once"
        );
        drop(_first);
        assert_eq!(
            port.live_attempts(),
            LiveAttempts::counted(SOURCE_REGISTRY, 0)
        );
    }

    #[test]
    fn the_resident_port_reads_the_engines_own_active_turn_count() {
        let registry = ActiveTurnRegistry::new();
        let handler = ResidentControlHandler::new(Arc::clone(&registry));
        let server = CommandControlServer::start("quiescence-fixture", handler, None).unwrap();
        let endpoint = server.endpoint().clone();
        let root = scratch("resident");
        let state_file = state_file_in(root.join("data").as_path());
        std::fs::create_dir_all(state_file.parent().unwrap()).unwrap();
        publish(&state_file, &endpoint);

        let port = ResidentLiveAttempts::new(state_file.clone(), 1);
        assert_eq!(
            port.live_attempts(),
            LiveAttempts::counted(SOURCE_CONTROL, 0)
        );

        let _turn = register(&registry, 1, "task-live");
        assert_eq!(
            port.live_attempts(),
            LiveAttempts::counted(SOURCE_CONTROL, 1),
            "the count must come from the engine that owns the attempt"
        );

        drop(server);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_resident_port_without_a_ready_record_says_unknown_with_the_reason() {
        let root = scratch("missing");
        let state_file = state_file_in(&root.join("data"));
        let port = ResidentLiveAttempts::new(state_file.clone(), 1);
        let missing = port.live_attempts();
        assert_eq!(missing.count(), None, "{missing:?}");
        assert_eq!(missing.state(), "unknown");
        let LiveAttempts::Unobservable { source, reason } = missing else {
            panic!("a missing service record is not a count");
        };
        assert_eq!(source, SOURCE_CONTROL);
        assert!(
            !reason.is_empty(),
            "the reason must say why the engine could not be read"
        );

        // A record that is still booting is not a count either.
        std::fs::create_dir_all(state_file.parent().unwrap()).unwrap();
        let registry = ActiveTurnRegistry::new();
        let handler = ResidentControlHandler::new(registry);
        let server = CommandControlServer::start("quiescence-booting", handler, None).unwrap();
        let endpoint = server.endpoint().clone();
        publish(&state_file, &endpoint);
        let mut record: Value =
            serde_json::from_str(&std::fs::read_to_string(&state_file).unwrap()).unwrap();
        record["state"] = Value::String("starting".into());
        std::fs::write(&state_file, record.to_string()).unwrap();
        let booting = port.live_attempts();
        assert_eq!(booting.count(), None, "{booting:?}");
        match booting {
            LiveAttempts::Unobservable { reason, .. } => {
                assert!(reason.contains("not ready"), "{reason}")
            }
            LiveAttempts::Counted { .. } => panic!("a booting engine is not quiet"),
        }

        drop(server);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_front_door_port_follows_the_topology() {
        let registry = ActiveTurnRegistry::new();
        let _turn = register(&registry, 1, "task-1");
        let in_process = for_front_door(None, 1, Some(Arc::clone(&registry))).unwrap();
        assert_eq!(
            in_process.live_attempts(),
            LiveAttempts::counted(SOURCE_REGISTRY, 1)
        );
        assert!(
            for_front_door(None, 1, None).is_none(),
            "no registry and no resident record is no source at all, not a zero"
        );
        let resident = for_front_door(
            Some(Path::new("/nonexistent/execution-service.json")),
            1,
            None,
        )
        .unwrap();
        assert_eq!(
            resident.live_attempts().count(),
            None,
            "a split front door must ask the resident engine, never answer from its own empty registry"
        );
    }
}
