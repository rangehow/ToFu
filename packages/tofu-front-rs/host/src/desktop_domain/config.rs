//! Contract-derived bridge policy: protocol version, liveness window, TTLs and
//! batch ceiling. The checked-in contracts stay the single source of truth;
//! this module only reads them.

use std::sync::OnceLock;

use serde_json::Value;

const BRIDGE_CONTRACT: &str =
    include_str!("../../../../../contracts/desktop_bridge_v3.schema.json");
const ROUTING_CONTRACT: &str =
    include_str!("../../../../../contracts/device_routing_v1.schema.json");

fn bridge_contract() -> &'static Value {
    static CONTRACT: OnceLock<Value> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        serde_json::from_str(BRIDGE_CONTRACT)
            .expect("contracts/desktop_bridge_v3.schema.json parses")
    })
}

fn routing_contract() -> &'static Value {
    static CONTRACT: OnceLock<Value> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        serde_json::from_str(ROUTING_CONTRACT)
            .expect("contracts/device_routing_v1.schema.json parses")
    })
}

pub fn protocol_version() -> i64 {
    bridge_contract()["x-protocol-version"]
        .as_i64()
        .expect("x-protocol-version is an integer")
}

pub fn connected_window_s() -> f64 {
    routing_contract()["x-liveness-window-seconds"]
        .as_f64()
        .expect("x-liveness-window-seconds is a number")
}

pub fn command_ttl_s() -> f64 {
    bridge_contract()["x-resource-limits"]["replay_retention_seconds"]
        .as_f64()
        .expect("replay_retention_seconds is a number")
}

pub fn command_batch_limit() -> usize {
    bridge_contract()["x-resource-limits"]["command_batch"]
        .as_u64()
        .expect("command_batch is an integer") as usize
}

/// Combined serialized item budget of the two outboxes sent in one poll.
pub fn poll_output_byte_budget() -> usize {
    let limits = &bridge_contract()["x-resource-limits"];
    let results = limits["result_bytes_floor"]
        .as_u64()
        .expect("result_bytes_floor is an integer") as usize;
    let streams = limits["stream_bytes_floor"]
        .as_u64()
        .expect("stream_bytes_floor is an integer") as usize;
    results + streams
}
