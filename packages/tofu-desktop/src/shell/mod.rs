//! Branded loopback splash & recovery UI plus cross-platform surface helpers
//! re-exported from `tofu-desktop-shell`.

pub mod diagnose;
mod splash_html;
pub mod splash_server;

pub use diagnose::{diagnose_startup_error, is_port_conflict_message, StartupDiagnosis};
pub use splash_html::render_splash_html;
pub use splash_server::{DesktopSplashServer, SplashAction, SplashPhase, SplashStep};
pub use tofu_desktop_shell::*;

pub(crate) use crate::EMBEDDED_FAVICON_SVG;

use std::net::SocketAddr;

pub(crate) fn html_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            other => out.push(other),
        }
    }
    out
}

pub fn format_socket_addr_url(addr: SocketAddr) -> String {
    format!("http://{addr}")
}

#[cfg(test)]
mod tests;
