//! Protocol-admission and read-only preview specifications.

use super::*;
use crate::ops::registry;

const AUTH: &str = "admission-fixture-token";

fn authority(read_only_preview: bool) -> (tempfile::TempDir, Arc<Backend>, Arc<Server>) {
    let directory = tempfile::tempdir().unwrap();
    let backend =
        Arc::new(Backend::start(crate::backend::Config::for_data_dir(directory.path().to_path_buf())).unwrap());
    let server = Server::new(Arc::clone(&backend), AUTH.to_owned(), read_only_preview);
    (directory, backend, server)
}

fn dispatch(
    authority: &Server,
    kind: &str,
    operation: &str,
    command_id: Option<&str>,
    payload: &Value,
) -> Result<Value, StorageError> {
    let mut authenticated = false;
    let mut frame = json!({
        "protocol": PROTOCOL_VERSION,
        "auth": AUTH,
        "deadline_unix_ms": unix_now_ms() as u64 + 10_000,
        "kind": kind,
        "operation": operation,
        "payload": payload,
    });
    if let Some(command_id) = command_id {
        frame["command_id"] = json!(command_id);
    }
    authority.dispatch(&frame, "admission-fixture", &mut authenticated)
}

#[test]
fn read_only_preview_refuses_maintenance_backup_before_the_special_case() {
    let (_directory, _backend, authority) = authority(true);
    for operation in ["system.backup", "system.integrity_check", "system.preflight", "system.baseline"] {
        let error = dispatch(&authority, "maintenance", operation, None, &json!({}))
            .expect_err("read-only preview must refuse maintenance special cases");
        assert_eq!(error.code, "database_unavailable", "{operation}");
        assert_eq!(error.message, "Distributed preview storage is read-only", "{operation}");
        assert!(error.retryable, "{operation}");
    }
    // Health remains readable in preview mode.
    let health = dispatch(&authority, "health", "system.health", None, &json!({})).unwrap();
    assert_eq!(health["backend"], "sqlite");
}

#[test]
fn event_append_missing_command_id_fails_identically_on_server_and_backend_paths() {
    let (_directory, backend, authority) = authority(false);
    let payload = json!({
        "task_id": "admission-parity",
        "sequence": 1,
        "event": {"type": "progress"},
    });
    let server_error = dispatch(&authority, "command", "event.append", None, &payload)
        .expect_err("server admission must refuse a command without command_id");
    let spec = &registry()["event.append"];
    assert!(!spec.receipt_required, "event.append must remain a non-receipt command");
    let apply = |session: &crate::session::Session<'_>| (spec.handler)(session, payload.as_object().unwrap());
    let backend_error = backend
        .command(
            "event.append",
            &"0".repeat(64),
            None,
            &apply,
            Instant::now() + Duration::from_secs(10),
            false,
            spec.transaction_timeout_s,
        )
        .expect_err("direct backend command must refuse a non-receipt command without command_id");
    assert_eq!(server_error.code, "database_protocol_error");
    assert_eq!(server_error.message, "A valid command_id is required");
    assert_eq!(backend_error, server_error);
}
