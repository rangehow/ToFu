#![forbid(unsafe_code)]
//! Pure-Rust engine for `lib/server/server_boot_report.py`.

use crate::error::{RpcError, RpcResult};
use crate::server::util::{opt_bool, opt_f64, opt_i64, opt_str_or};
use serde_json::Value;

pub fn display_url_host(bind_host: &str) -> String {
    let host = bind_host.trim();
    if matches!(host, "" | "0.0.0.0" | "::" | "[::]") {
        return "localhost".to_string();
    }
    if host.contains(':') && !host.starts_with('[') {
        return format!("[{host}]");
    }
    host.to_string()
}

#[allow(clippy::too_many_arguments)]
pub fn render_ready_banner(
    version: &str,
    host: &str,
    port: i64,
    tls_enabled: bool,
    configured_cert: bool,
    tls_requested: bool,
    behind_proxy: bool,
    force_no_tls: bool,
    vscode_proxy: &str,
    feishu_ok: bool,
    mcp_count: i64,
    auth_mode: &str,
    bootstrap_token: &str,
    boot_elapsed_s: f64,
) -> String {
    let protocol = if tls_enabled { "https" } else { "http" };
    let h2_status = if tls_enabled {
        if configured_cert {
            "HTTP/2 + HTTP/1.1 (TLS, configured certificate)"
        } else {
            "HTTP/2 + HTTP/1.1 (TLS, development certificate)"
        }
    } else if tls_requested {
        "HTTP/1.1 (TLS requested but unavailable)"
    } else if behind_proxy {
        "HTTP/1.1 (proxy provides HTTP/2)"
    } else if force_no_tls {
        "HTTP/1.1 only (TLS disabled)"
    } else {
        "HTTP/1.1 (proxy-safe default; TLS is opt-in)"
    };

    let display_url = format!("{protocol}://{}:{port}", display_url_host(host));
    let bar = "=".repeat(56);
    let mut lines: Vec<String> = vec![
        bar.clone(),
        format!("  🫧 Tofu Server  v{version}  [ASYNC]"),
    ];
    if behind_proxy && !vscode_proxy.is_empty() {
        lines.push(format!(
            "  {}",
            vscode_proxy.replace("{{port}}", &port.to_string())
        ));
    }
    lines.push(format!("  {display_url}"));
    lines.push(format!("  Protocol: {h2_status}"));
    lines.push("  Server: Hypercorn (ASGI)".to_string());

    if tls_enabled && !configured_cert {
        lines.push(
            "  🔐  Development self-signed cert (not device-trusted; use a trusted ingress for production)"
                .to_string(),
        );
    }
    if feishu_ok {
        lines.push("  💬  Feishu Bot: ON".to_string());
    }
    if mcp_count > 0 {
        lines.push(format!("  🔌  MCP Apps: {mcp_count} server(s)"));
    }
    if auth_mode == "open" {
        lines.push("  🔓  Auth: OPEN — no token required".to_string());
        if !matches!(host, "127.0.0.1" | "localhost" | "::1") {
            lines.push(format!(
                "  ⚠️   Bound to {host}: API is reachable on the LAN WITHOUT auth unless an outer container/proxy publishes loopback only."
            ));
            lines.push(
                "      Keep that outer boundary local, or switch to private mode / set TOFU_AUTH_MODE=private."
                    .to_string(),
            );
        }
    } else if auth_mode == "private" {
        lines.push("  🔒  Auth: PRIVATE — Bearer token required".to_string());
    } else if auth_mode == "multi-user" {
        lines.push("  👥  Auth: MULTI-USER — Bearer token required".to_string());
    }

    if !bootstrap_token.is_empty() {
        lines.push("  🔑  Personal admin key minted (first boot)".to_string());
        lines.push(format!("      Token: {bootstrap_token}"));
        lines.push(format!(
            "      Open: {display_url}/?token={bootstrap_token}"
        ));
        lines.push("      Saved to data/config/.first_run_token (chmod 0600)".to_string());
        lines.push("      (auto-cleared when this bootstrap key is revoked)".to_string());
    }

    if matches!(host, "127.0.0.1" | "localhost" | "::1") && !vscode_proxy.trim().is_empty() {
        lines.push(
            "  ⚠️   Bound to loopback behind a cloud-IDE proxy: remote desktop agents can NEVER reach this server"
                .to_string(),
        );
        lines.push(
            "      (the SSO edge rejects cookieless clients). Unset BIND_HOST / use --host 0.0.0.0 and restart to allow"
                .to_string(),
        );
        lines.push(
            "      direct LAN attach, or rely on the agent-side ssh self-tunnel.".to_string(),
        );
    }

    lines.push(format!("  ⏱  Boot time: {boot_elapsed_s:.1}s"));
    lines.push(bar);
    lines.join("\n")
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "server.boot_report.display_url_host" => {
            let bind_host = opt_str_or(payload, "bind_host", "");
            Ok(Value::String(display_url_host(bind_host)))
        }
        "server.boot_report.render_ready_banner" => Ok(Value::String(render_ready_banner(
            opt_str_or(payload, "version", ""),
            opt_str_or(payload, "host", ""),
            opt_i64(payload, "port").unwrap_or(15000),
            opt_bool(payload, "tls_enabled", false),
            opt_bool(payload, "configured_cert", false),
            opt_bool(payload, "tls_requested", false),
            opt_bool(payload, "behind_proxy", false),
            opt_bool(payload, "force_no_tls", false),
            opt_str_or(payload, "vscode_proxy", ""),
            opt_bool(payload, "feishu_ok", false),
            opt_i64(payload, "mcp_count").unwrap_or(0),
            opt_str_or(payload, "auth_mode", ""),
            opt_str_or(payload, "bootstrap_token", ""),
            opt_f64(payload, "boot_elapsed_s").unwrap_or(0.0),
        ))),
        _ => Err(RpcError::value_error(format!(
            "unknown boot_report op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_host_handles_ipv6_and_wildcards() {
        assert_eq!(display_url_host("0.0.0.0"), "localhost");
        assert_eq!(display_url_host("::"), "localhost");
        assert_eq!(display_url_host("::1"), "[::1]");
        assert_eq!(display_url_host("2001:db8::5"), "[2001:db8::5]");
        assert_eq!(display_url_host("127.0.0.1"), "127.0.0.1");
    }

    #[test]
    fn banner_contains_urls_and_warning() {
        let banner = render_ready_banner(
            "1.0.0", "0.0.0.0", 15000, false, false, false, false, false, "", false, 0, "open",
            "tok123", 1.2,
        );
        assert!(banner.contains("http://localhost:15000"));
        assert!(banner.contains("Open: http://localhost:15000/?token=tok123"));
        assert!(banner.contains("Bound to 0.0.0.0"));
    }
}
