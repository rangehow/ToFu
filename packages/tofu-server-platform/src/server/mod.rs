#![forbid(unsafe_code)]
//! Pure-Rust domain engine for `lib/server/`.

pub mod assembly;
pub mod background_services;
pub mod boot_report;
pub mod fault_watchdog;
pub mod logging;
pub mod loop_debug;
pub mod loop_runtime;
pub mod loop_watchdog;
pub mod misc;
pub mod mlock;
pub mod network;
pub mod reexec;
pub mod restart_notice;
pub mod shutdown;
pub mod tls;
pub mod util;

use crate::error::{RpcError, RpcResult};
use serde_json::Value;

#[derive(Debug, Default)]
pub struct ServerState;

pub fn dispatch(_state: &mut ServerState, op: &str, payload: &Value) -> RpcResult<Value> {
    if op.starts_with("server.restart_notice.") {
        return restart_notice::dispatch(op, payload);
    }
    if op.starts_with("server.fault_watchdog.") {
        return fault_watchdog::dispatch(op, payload);
    }
    if op.starts_with("server.shutdown.") {
        return shutdown::dispatch(op, payload);
    }
    if op.starts_with("server.logging.") {
        return logging::dispatch(op, payload);
    }
    if op.starts_with("server.background_services.") {
        return background_services::dispatch(op, payload);
    }
    if op.starts_with("server.reexec.") {
        return reexec::dispatch(op, payload);
    }
    if op.starts_with("server.assembly.") {
        return assembly::dispatch(op, payload);
    }
    if op.starts_with("server.boot_report.") {
        return boot_report::dispatch(op, payload);
    }
    if op.starts_with("server.mlock.") {
        return mlock::dispatch(op, payload);
    }
    if op.starts_with("server.network.") {
        return network::dispatch(op, payload);
    }
    if op.starts_with("server.tls.") {
        return tls::dispatch(op, payload);
    }
    if op.starts_with("server.loop_runtime.") {
        return loop_runtime::dispatch(op, payload);
    }
    if op.starts_with("server.loop_watchdog.") {
        return loop_watchdog::dispatch(op, payload);
    }
    if op.starts_with("server.loop_debug.") {
        return loop_debug::dispatch(op, payload);
    }
    if op.starts_with("server.misc.") {
        return misc::dispatch(op, payload);
    }
    Err(RpcError::value_error(format!("unknown server op: {op}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unknown_server_op_fails_closed() {
        let mut st = ServerState;
        let err = dispatch(&mut st, "server.nope", &json!({})).unwrap_err();
        assert_eq!(err.error_type, "ValueError");
    }

    #[test]
    fn dispatch_routes_all_subdomains() {
        let mut st = ServerState;
        assert_eq!(
            dispatch(
                &mut st,
                "server.boot_report.display_url_host",
                &json!({"bind_host": "::"})
            )
            .unwrap(),
            "localhost"
        );
        assert_eq!(
            dispatch(
                &mut st,
                "server.logging.log_queue_capacity",
                &json!({"raw": "20000"})
            )
            .unwrap(),
            20000
        );
        assert_eq!(
            dispatch(
                &mut st,
                "server.network.normalize_bind_host",
                &json!({"host": "0.0.0.0"})
            )
            .unwrap(),
            ""
        );
    }
}
