#![forbid(unsafe_code)]
//! Pure-Rust engine for `server_runtime_lifecycle.py`, `server_linkage_forensics.py`,
//! `server_boot_readiness.py`, and `server_runtime_probes.py`.

use crate::error::{RpcError, RpcResult};
use crate::server::util::{
    opt_f64, opt_str, opt_str_or, parse_py_int, py_str_val, py_truthy, truncate_chars,
};
use serde_json::{json, Value};

pub fn resolve_runtime_endpoint(
    host: &Value,
    port: &Value,
    env_runtime_host: Option<&str>,
    env_host: Option<&str>,
    env_runtime_port: Option<&str>,
    env_port: Option<&str>,
) -> Value {
    let runtime_host = if py_truthy(host) {
        py_str_val(host)
    } else if let Some(h) = env_runtime_host.filter(|s| !s.is_empty()) {
        h.to_string()
    } else if let Some(h) = env_host.filter(|s| !s.is_empty()) {
        h.to_string()
    } else {
        "0.0.0.0".to_string()
    };

    let (parsed_port, invalid_err) = if !port.is_null() {
        match port {
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    (i, None)
                } else if let Some(f) = n.as_f64() {
                    if f.is_finite() {
                        (f.trunc() as i64, None)
                    } else {
                        (
                            15000,
                            Some("cannot convert float infinity/NaN to integer".to_string()),
                        )
                    }
                } else {
                    (15000, Some("invalid port number".to_string()))
                }
            }
            Value::Bool(b) => (i64::from(*b), None),
            Value::String(s) => match parse_py_int(s) {
                Ok(i) => (i, None),
                Err(e) => (15000, Some(e)),
            },
            _ => (15000, Some("invalid port type".to_string())),
        }
    } else {
        let raw = env_runtime_port
            .filter(|s| !s.is_empty())
            .or_else(|| env_port.filter(|s| !s.is_empty()))
            .unwrap_or("15000");
        match parse_py_int(raw) {
            Ok(i) => (i, None),
            Err(e) => (15000, Some(e)),
        }
    };

    let runtime_port = if (1..=65535).contains(&parsed_port) {
        parsed_port
    } else {
        15000
    };
    json!({
        "host": runtime_host,
        "port": runtime_port,
        "invalid_port_error": invalid_err,
    })
}

pub fn parse_maps_libstdcxx(maps_text: &str) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    for line in maps_text.lines() {
        if line.contains("libstdc++") {
            let token = line.rsplit(' ').next().unwrap_or("").trim();
            if !token.is_empty() && !paths.iter().any(|p| p == token) {
                paths.push(token.to_string());
            }
        }
    }
    paths
}

pub fn format_linkage_forensics(
    state_kind: &str,
    paths: &[String],
    error: Option<&str>,
    ld_preload: Option<&str>,
    ld_library_path: Option<&str>,
) -> String {
    let state = match state_kind {
        "mapped" => format!("mapped={}", paths.join(",")),
        "would_resolve" => {
            if paths.is_empty() {
                "unresolvable".to_string()
            } else {
                format!("would-resolve={}", paths.join(","))
            }
        }
        "probe_failed" => format!("probe-failed:{}", truncate_chars(error.unwrap_or(""), 80)),
        _ => "unresolvable".to_string(),
    };
    let preload = ld_preload.filter(|s| !s.is_empty()).unwrap_or("<unset>");
    let lib_path = ld_library_path
        .filter(|s| !s.is_empty())
        .unwrap_or("<unset>");
    format!("libstdc++ soname -> {state} | LD_PRELOAD={preload} | LD_LIBRARY_PATH={lib_path}")
}

pub fn project_boot_snapshot(
    snapshot: &Value,
    readiness: &Value,
    phase_key: &str,
    phase_label: &str,
) -> Value {
    if snapshot.get("status").and_then(Value::as_str) != Some("ready") {
        return snapshot.clone();
    }
    let state = readiness
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("ready");
    if state == "ready" {
        return snapshot.clone();
    }
    let starting = state == "starting";
    let error = if starting {
        Value::Null
    } else {
        let err_text = py_str_val(readiness.get("error").unwrap_or(&Value::Null));
        Value::String(format!(
            "{err_text}; inspect `tofu ctl status` for recovery or restart instructions"
        ))
    };
    let phases_existing = snapshot
        .get("phases")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let phase_total_existing = snapshot
        .get("phaseTotal")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total = phase_total_existing.max(phases_existing.len() as u64) + 1;
    let status_str = if starting { "running" } else { "failed" };
    let phase = json!({
        "index": total,
        "key": phase_key,
        "label": phase_label,
        "status": status_str,
        "duration_s": null,
        "error": error,
    });

    let mut out = snapshot.as_object().cloned().unwrap_or_default();
    let mut phases = phases_existing;
    phases.push(phase.clone());
    out.insert("status".to_string(), Value::String(status_str.to_string()));
    out.insert("phaseTotal".to_string(), json!(total));
    out.insert("phases".to_string(), Value::Array(phases));
    out.insert(
        "currentPhase".to_string(),
        if starting { phase.clone() } else { Value::Null },
    );
    out.insert(
        "failedPhase".to_string(),
        if starting { Value::Null } else { phase },
    );
    out.insert("error".to_string(), error);
    out.insert(
        "retryCount".to_string(),
        snapshot
            .get("retryCount")
            .cloned()
            .unwrap_or_else(|| json!(0)),
    );
    out.insert("readyAt".to_string(), Value::Null);
    Value::Object(out)
}

pub fn format_stall_pressure(
    load1: Option<&str>,
    pct: Option<f64>,
    effective_pct: Option<f64>,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(l) = load1.filter(|s| !s.is_empty()) {
        parts.push(format!("load1={l}"));
    }
    if let Some(raw_pct) = pct {
        if let Some(eff) = effective_pct {
            parts.push(format!("cgmem={raw_pct:.1}%/eff={eff:.1}%"));
        } else {
            parts.push(format!("cgmem={raw_pct:.1}%"));
        }
    }
    parts.join(" ")
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "server.misc.resolve_runtime_endpoint" => Ok(resolve_runtime_endpoint(
            payload.get("host").unwrap_or(&Value::Null),
            payload.get("port").unwrap_or(&Value::Null),
            opt_str(payload, "env_runtime_host"),
            opt_str(payload, "env_host"),
            opt_str(payload, "env_runtime_port"),
            opt_str(payload, "env_port"),
        )),
        "server.misc.parse_maps_libstdcxx" => {
            let maps = opt_str_or(payload, "maps_text", "");
            Ok(json!(parse_maps_libstdcxx(maps)))
        }
        "server.misc.format_linkage_forensics" => {
            let state_kind = opt_str_or(payload, "state_kind", "unresolvable");
            let paths: Vec<String> = payload
                .get("paths")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            Ok(Value::String(format_linkage_forensics(
                state_kind,
                &paths,
                opt_str(payload, "error"),
                opt_str(payload, "ld_preload"),
                opt_str(payload, "ld_library_path"),
            )))
        }
        "server.misc.project_boot_snapshot" => Ok(project_boot_snapshot(
            payload.get("snapshot").unwrap_or(&Value::Null),
            payload.get("readiness").unwrap_or(&Value::Null),
            opt_str_or(payload, "phase_key", ""),
            opt_str_or(payload, "phase_label", ""),
        )),
        "server.misc.format_stall_pressure" => Ok(Value::String(format_stall_pressure(
            opt_str(payload, "load1"),
            opt_f64(payload, "pct"),
            opt_f64(payload, "effective_pct"),
        ))),
        _ => Err(RpcError::value_error(format!("unknown misc op: {op}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_endpoint_bounds() {
        let r = resolve_runtime_endpoint(
            &Value::Null,
            &json!(70000),
            Some("h1"),
            Some("h2"),
            Some("16000"),
            Some("17000"),
        );
        assert_eq!(r["host"], "h1");
        assert_eq!(r["port"], 15000);
    }

    #[test]
    fn formats_stall_pressure_variants() {
        assert_eq!(
            format_stall_pressure(None, Some(91.42), None),
            "cgmem=91.4%"
        );
        assert_eq!(
            format_stall_pressure(Some("7.20"), Some(97.5), Some(41.0)),
            "load1=7.20 cgmem=97.5%/eff=41.0%"
        );
    }
}
