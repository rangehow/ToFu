//! Owner-scoped HTTP handoff for the authority's exact literal readiness check.

use super::{local_iso_now, random_hex, timer_identity, NativeRoutes, RouteStorageError};
use serde_json::{json, Value};
use tofu_contracts::timer_management::literal_condition;

pub(super) async fn check_literal(
    routes: &NativeRoutes,
    owner: u64,
    timer_id: &str,
    timer: &Value,
    due: bool,
) -> Result<Value, RouteStorageError> {
    let Some(count) = timer["poll_count"]
        .as_i64()
        .filter(|count| (0..i64::MAX).contains(count))
    else {
        return Ok(json!({"outcome":"unsupported"}));
    };
    if literal_condition(timer).is_none() {
        return Ok(json!({"outcome":"unsupported"}));
    }
    let nonce = random_hex(16).map_err(|_| {
        RouteStorageError::new(
            "database_internal",
            "Cannot assign a timer check",
            false,
            None,
            None,
        )
    })?;
    let mut check = json!({
        "poll_count":count, "now":local_iso_now(), "worker_id":format!("timer-check:{nonce}"),
    });
    if due {
        check["due"] = json!(true);
    }
    let mut payload = timer_identity(owner, timer_id);
    payload.insert("literal_check".into(), check);
    routes
        .command(
            "timer.update",
            payload,
            Some(format!("timer.check:{nonce}")),
        )
        .await
}
