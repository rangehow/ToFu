#![forbid(unsafe_code)]
//! Pure-Rust engine for `lib/server/server_network.py`.

use crate::error::{RpcError, RpcResult};
use crate::server::util::{opt_bool, opt_str_or, parse_env_boolean, parse_py_int, py_repr_str};
use serde_json::{json, Value};

pub fn detect_reverse_proxy(env: &Value) -> (bool, &'static str) {
    let non_empty = |key: &str| {
        env.get(key)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
    };
    if non_empty("VSCODE_PROXY_URI") {
        return (true, "VS Code");
    }
    if non_empty("CODESPACES") {
        return (true, "Codespaces");
    }
    if non_empty("GITPOD_WORKSPACE_URL") {
        return (true, "Gitpod");
    }
    if non_empty("JUPYTERHUB_USER")
        || non_empty("JUPYTERHUB_SERVICE_PREFIX")
        || non_empty("JUPYTERHUB_API_URL")
    {
        return (true, "JupyterHub");
    }
    if non_empty("CODELAB_API_URL") {
        return (true, "Codelab");
    }
    (false, "")
}

pub fn resolve_tls_policy(
    no_tls: bool,
    tls_value: &str,
    certfile: &str,
    keyfile: &str,
    behind_proxy: bool,
) -> (bool, &'static str, String) {
    let raw = tls_value.trim();
    let preference = parse_env_boolean(raw);
    if no_tls {
        return (false, "command-line-disabled", String::new());
    }
    if preference == Some(false) {
        return (false, "explicitly-disabled", String::new());
    }
    if preference == Some(true) {
        return (true, "explicitly-enabled", String::new());
    }
    if !certfile.is_empty() && !keyfile.is_empty() {
        return (true, "configured-certificate", String::new());
    }
    if behind_proxy {
        return (false, "reverse-proxy", raw.to_string());
    }
    (false, "proxy-safe-default", raw.to_string())
}

fn parse_port_value(port: &Value) -> i64 {
    match port {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    f.trunc() as i64
                } else {
                    0
                }
            } else {
                0
            }
        }
        Value::Bool(b) => i64::from(*b),
        Value::String(s) => parse_py_int(s).unwrap_or(0),
        _ => 0,
    }
}

pub fn listener_configuration_error(
    port: &Value,
    port_repr: &str,
    no_tls: bool,
    tls_value: &str,
    certfile: &str,
    keyfile: &str,
) -> String {
    let numeric_port = parse_port_value(port);
    if !(1..=65535).contains(&numeric_port) {
        return format!("port must be an integer from 1 to 65535 (got {port_repr})");
    }
    if certfile.is_empty() != keyfile.is_empty() {
        return "--certfile/TLS_CERTFILE and --keyfile/TLS_KEYFILE must be configured together"
            .to_string();
    }
    let raw_tls = tls_value.trim();
    if !raw_tls.is_empty()
        && parse_env_boolean(raw_tls).is_none()
        && !no_tls
        && !(!certfile.is_empty() && !keyfile.is_empty())
    {
        return format!(
            "unsupported TOFU_TLS={}; expected 0/1, false/true, no/yes, off/on, or disabled/enabled",
            py_repr_str(raw_tls)
        );
    }
    String::new()
}

pub fn normalize_bind_host(host: &str) -> &str {
    if matches!(host, "" | "0.0.0.0" | "::") {
        ""
    } else {
        host
    }
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "server.network.detect_reverse_proxy" => {
            let env = payload.get("env").unwrap_or(&Value::Null);
            let (detected, name) = detect_reverse_proxy(env);
            Ok(json!([detected, name]))
        }
        "server.network.resolve_tls_policy" => {
            let (enabled, reason, raw) = resolve_tls_policy(
                opt_bool(payload, "no_tls", false),
                opt_str_or(payload, "tls_value", ""),
                opt_str_or(payload, "certfile", ""),
                opt_str_or(payload, "keyfile", ""),
                opt_bool(payload, "behind_proxy", false),
            );
            Ok(json!([enabled, reason, raw]))
        }
        "server.network.listener_configuration_error" => {
            let port = payload.get("port").unwrap_or(&Value::Null);
            let port_repr = opt_str_or(payload, "port_repr", "None");
            let msg = listener_configuration_error(
                port,
                port_repr,
                opt_bool(payload, "no_tls", false),
                opt_str_or(payload, "tls_value", ""),
                opt_str_or(payload, "certfile", ""),
                opt_str_or(payload, "keyfile", ""),
            );
            Ok(Value::String(msg))
        }
        "server.network.normalize_bind_host" => {
            let host = opt_str_or(payload, "host", "");
            Ok(Value::String(normalize_bind_host(host).to_string()))
        }
        _ => Err(RpcError::value_error(format!("unknown network op: {op}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_known_proxies() {
        assert_eq!(
            detect_reverse_proxy(&json!({"VSCODE_PROXY_URI": "x"})),
            (true, "VS Code")
        );
        assert_eq!(
            detect_reverse_proxy(&json!({"JUPYTERHUB_USER": "u"})),
            (true, "JupyterHub")
        );
        assert_eq!(detect_reverse_proxy(&json!({})), (false, ""));
    }

    #[test]
    fn validates_listener_config() {
        assert!(
            listener_configuration_error(&json!("bad"), "'bad'", false, "", "", "")
                .contains("port must be an integer")
        );
        assert!(
            listener_configuration_error(&json!(15000), "15000", false, "maybe", "", "")
                .contains("unsupported TOFU_TLS")
        );
        assert_eq!(
            listener_configuration_error(&json!(15000), "15000", true, "maybe", "", ""),
            ""
        );
    }
}
