//! Tofu node program: join a Home as an equal node, pair devices and run the
//! desktop_node_v1 / desktop_bridge_v3 client.

pub mod autostart;
pub mod cli;
pub mod commands;
pub mod companion;
pub mod config;
pub mod contract;
pub mod host_identity;
pub mod http;
pub mod inventory;
pub mod journal;
pub mod links;
pub mod log;
pub mod pairing;
mod peer_page;
pub mod permissions;
pub mod poll;
pub mod post_install;
pub mod relay;
pub mod runtime;
#[cfg(unix)]
mod tcp_forward;
pub mod tray;
pub mod util;
pub mod ws;
