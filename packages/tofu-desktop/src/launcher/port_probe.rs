//! Cross-platform loopback TCP port probing and automatic free-port selection.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::time::Duration;

const PORT_SCAN_SPAN: u16 = 200;

/// Strict cross-platform loopback port availability check:
/// 1. No OS process holds a listening IPv4/IPv6 TCP socket on `port`.
/// 2. Neither `127.0.0.1:port` nor `[::1]:port` accepts a connection.
/// 3. `TcpListener::bind((127.0.0.1, port))` succeeds cleanly.
pub(super) fn port_is_available(port: u16) -> bool {
    if port == 0 {
        return false;
    }
    if !tofu_manager::lockstatus::listener_pids(port).is_empty() {
        return false;
    }
    let v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    if TcpStream::connect_timeout(&v4, Duration::from_millis(120)).is_ok() {
        return false;
    }
    let v6 = SocketAddr::from((Ipv6Addr::LOCALHOST, port));
    if TcpStream::connect_timeout(&v6, Duration::from_millis(120)).is_ok() {
        return false;
    }
    TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok()
}

pub(super) fn free_loopback_port_excluding(preferred: u16, excluded: &[u16]) -> u16 {
    let start = preferred.max(1024);
    let end = start.saturating_add(PORT_SCAN_SPAN);
    for port in start..=end {
        if excluded.contains(&port) {
            continue;
        }
        if port_is_available(port) {
            return port;
        }
    }
    for _ in 0..16 {
        if let Ok(listener) = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)) {
            if let Ok(addr) = listener.local_addr() {
                let port = addr.port();
                drop(listener);
                if !excluded.contains(&port) && port_is_available(port) {
                    return port;
                }
            }
        }
    }
    preferred
}

#[cfg(test)]
pub(super) fn free_loopback_port(preferred: u16) -> u16 {
    free_loopback_port_excluding(preferred, &[])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PortResolution {
    Requested(u16),
    AutoSwitched { requested: u16, selected: u16 },
}

impl PortResolution {
    pub(super) fn port(self) -> u16 {
        match self {
            PortResolution::Requested(p) => p,
            PortResolution::AutoSwitched { selected, .. } => selected,
        }
    }
}

/// Resolve the application loopback port:
/// - Explicit `--port N`: honor strictly; if occupied, fail clearly with PID info.
/// - Default / configured port: use it when free, otherwise automatically
///   select the next open loopback port so a busy port 15000 never blocks launch.
pub(super) fn resolve_app_port(
    explicit_port: Option<u16>,
    configured_port: u16,
    excluded: &[u16],
) -> Result<PortResolution, String> {
    if let Some(port) = explicit_port {
        if !excluded.contains(&port) && port_is_available(port) {
            return Ok(PortResolution::Requested(port));
        }
        let pids = tofu_manager::lockstatus::listener_pids(port);
        let detail = if pids.is_empty() {
            format!("port {port} is already in use by another process")
        } else {
            format!("port {port} owned by pid(s) {pids:?}")
        };
        return Err(detail);
    }
    if !excluded.contains(&configured_port) && port_is_available(configured_port) {
        return Ok(PortResolution::Requested(configured_port));
    }
    let next_preferred = configured_port.saturating_add(1);
    let selected = free_loopback_port_excluding(next_preferred, excluded);
    if selected == configured_port && !port_is_available(selected) {
        return Err(format!(
            "port {configured_port} is already in use and no fallback loopback port was available"
        ));
    }
    Ok(PortResolution::AutoSwitched {
        requested: configured_port,
        selected,
    })
}
