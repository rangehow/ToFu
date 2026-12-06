//! Tofu node program: join a Home as an equal node, pair devices and run the
//! desktop_node_v1 / desktop_bridge_v3 client.

pub mod autostart;
pub mod cli;
pub mod commands;
pub mod config;
pub mod contract;
pub mod host_identity;
pub mod http;
mod peer_page;
#[cfg(unix)]
mod tcp_forward;
pub mod inventory;
pub mod journal;
pub mod links;
pub mod log;
pub mod pairing;
pub mod permissions;
pub mod poll;
pub mod post_install;
pub mod relay;
pub mod runtime;
pub mod tray;
pub mod util;
