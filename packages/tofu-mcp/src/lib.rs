//! Native MCP client and stdio host: rmcp transports, catalog, result
//! normalization, credentials, queue policy and health.
//!
//! Owners: `bridge` (call gates, catalog, lifecycle), `queue_policy`,
//! `stdio_env`/`launcher`/`vendor` (child environment), `network`/`transport`
//! (shared route policy), `result`/`errors`, `health_probe`,
//! `browser_credentials`, `tool_search`/`progressive`, `registry`, `updates`,
//! `relay` (execution-host relay), `rmcp_session` and `host` (JSON-lines
//! host protocol).

pub mod bridge;
pub mod browser_credentials;
pub mod callback;
pub mod coerce;
pub mod connector_guidance;
pub mod errors;
pub mod health_probe;
pub mod host;
pub mod host_cli;
pub mod launcher;
pub mod legacy_sse;
#[cfg(feature = "native-network")]
mod managed_cloud_drive;
#[cfg(feature = "native-network")]
mod managed_colab;
#[cfg(feature = "native-network")]
mod managed_gdrive;
#[cfg(feature = "native-network")]
mod managed_search;
pub mod names;
pub mod network;
pub mod progressive;
pub mod pyjson;
pub mod pyos;
pub mod queue_policy;
pub mod registry;
pub mod relay;
pub mod result;
pub mod rmcp_session;
pub mod stdio_env;
pub mod tool_search;
pub mod transport;
pub mod updates;
pub mod vendor;
