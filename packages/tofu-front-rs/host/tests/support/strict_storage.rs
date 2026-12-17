//! Strict storage-operation checks for native route test doubles.
//!
//! A route that names a storage operation must fail loudly when the operation
//! is absent from `contracts/storage_operations_v1.json` or when it is sent
//! through the wrong port method. The previous catch-all mock arms returned a
//! successful empty object for every unknown name, so a typo or a removed
//! operation could pass the whole suite and only fail as a 5xx in production.

#![allow(dead_code)]

use serde_json::{json, Value};
use tofu_contracts::generated_storage_operations::{StorageOperationKind, STORAGE_OPERATIONS};

/// Control-plane operations are served by the storage authority itself and
/// intentionally live outside the application operation catalog.
fn control_operation_kind(operation: &str) -> Option<StorageOperationKind> {
    match operation {
        "system.health" | "system.metrics" | "system.schema_version" => {
            Some(StorageOperationKind::Query)
        }
        "system.backup" | "system.reclaim" => Some(StorageOperationKind::Command),
        _ => None,
    }
}

fn operation_kind(operation: &str) -> Option<StorageOperationKind> {
    // Plugin-owned operation catalogs are shipped by the plugin package, not
    // the core application catalog. The fixture still has to answer the name
    // explicitly; the route test fails if the plugin port is not attached.
    if operation.starts_with("plugin.") {
        return Some(StorageOperationKind::Query);
    }
    STORAGE_OPERATIONS
        .iter()
        .find(|entry| entry.name == operation)
        .map(|entry| entry.kind)
        .or_else(|| control_operation_kind(operation))
}

pub fn assert_query_operation(operation: &str) {
    if operation.starts_with("plugin.") {
        return;
    }
    match operation_kind(operation) {
        Some(StorageOperationKind::Query) => {}
        Some(kind) => panic!(
            "storage operation {operation:?} is a {kind:?} operation but the route called query"
        ),
        None => panic!(
            "storage operation {operation:?} is absent from contracts/storage_operations_v1.json; \
             the route addresses a storage interface that does not exist"
        ),
    }
}

pub fn assert_command_operation(operation: &str) {
    if operation.starts_with("plugin.") {
        return;
    }
    match operation_kind(operation) {
        Some(StorageOperationKind::Command | StorageOperationKind::Maintenance) => {}
        Some(kind) => panic!(
            "storage operation {operation:?} is a {kind:?} operation but the route called command"
        ),
        None => panic!(
            "storage operation {operation:?} is absent from contracts/storage_operations_v1.json; \
             the route addresses a storage interface that does not exist"
        ),
    }
}

pub fn known_query_fallback(_operation: &str) -> Value {
    json!({})
}

pub fn known_command_fallback(_operation: &str) -> Value {
    json!({ "ok": true })
}

/// Environment-owned refusals are not route-registration failures. They are
/// explicit service contracts for an unavailable optional surface; every other
/// 5xx must fail the audit. Each entry names the exact route template so an
/// unexpected 5xx on a sibling route under the same prefix can never slip past.
pub fn expected_environment_refusal(status: u16, path: &str) -> bool {
    matches!(
        (status, path),
        (
            503,
            "/api/v4/auth-sources/<domain>/login"
                | "/api/v4/browser/test"
                | "/api/v4/resources/colab/allocate"
                | "/api/v4/resources/colab/oauth/authorize"
                | "/api/v4/resources/remote-access/install"
                | "/api/v4/resources/remote-access/start"
        ) | (
            502,
            "/api/v4/trading/cash"
                | "/api/v4/trading/holdings"
                | "/api/v4/trading/transactions"
                | "/api/v4/trading/reconcile/adoption"
                | "/api/v4/trading/reconcile/plan"
                | "/api/v4/trading/reconcile/target"
                | "/api/v4/trading/reconcile/target/<symbol>"
                | "/api/v4/trading/reconcile/target/<symbol>/approve"
                | "/api/v4/trading/sim/journal/<session_id>"
                | "/api/v4/trading/sim/session/<session_id>"
                | "/api/v4/trading/sim/sessions"
                | "/api/v4/trading/sim/strategies"
        ) | (501, "/api/v4/desktop/build")
    )
}
