use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::process::Command;
use std::time::Instant;

use serde_json::Value;

use super::inspect::HTTP_IO_TIMEOUT;
use super::planner::{ProbeOutcome, ProbeSpec, VerifyCmdOutcome};

// ── Probe parsing & HTTP client ─────────────────────────────────────────────

fn is_valid_http_status_list(codes: &str) -> bool {
    !codes.is_empty()
        && codes.split(',').all(|item| {
            !item.is_empty()
                && item.bytes().all(|b| b.is_ascii_digit())
                && item
                    .parse::<u16>()
                    .is_ok_and(|code| (100..=599).contains(&code))
        })
}

fn has_trailing_valid_status_list(prefix: &str) -> bool {
    prefix
        .rsplit_once(':')
        .is_some_and(|(path_part, codes)| !path_part.is_empty() && is_valid_http_status_list(codes))
}

/// Parse `[METHOD:]PATH_WITH_QUERY[:STATUS1,STATUS2][=dot.path:expected]`.
///
/// Correctly preserves `=` inside URL query strings (e.g.
/// `GET:/api/v4/conversations/snapshot?active_only=true:200` or
/// `GET:/api/v4/memory/search?q=worktree:200=data.count:1`) by only treating
/// `=` as the JSON assertion delimiter when it appears outside a query string
/// or immediately after a valid `:STATUS_LIST` suffix.
pub(crate) fn parse_probe_spec(raw: &str) -> Result<ProbeSpec, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty --probe spec".into());
    }

    let (method, after_method) = if trimmed.starts_with('/') {
        ("GET".to_owned(), trimmed)
    } else if let Some((m, r)) = trimmed.split_once(':') {
        let upper = m.trim().to_ascii_uppercase();
        match upper.as_str() {
            "GET" | "HEAD" | "POST" | "PUT" | "DELETE" => (upper, r.trim()),
            _ => {
                return Err(format!(
                    "--probe '{raw}': unsupported HTTP method '{m}' (use GET|HEAD|POST|PUT|DELETE or start with '/')"
                ));
            }
        }
    } else {
        return Err(format!(
            "--probe '{raw}': path must start with '/' (or METHOD:/path[:statuses])"
        ));
    };

    let mut json_split: Option<(&str, &str)> = None;
    for (idx, _) in after_method.match_indices('=') {
        let before = &after_method[..idx];
        if !before.contains('?') || has_trailing_valid_status_list(before) {
            json_split = Some((before.trim(), &after_method[idx + 1..]));
            break;
        }
    }

    let (rest, json_expect) = match json_split {
        Some((left, right)) => {
            let (key, val) = right.split_once(':').ok_or_else(|| {
                format!("--probe '{raw}': JSON expectation after '=' must be 'path:value'")
            })?;
            let key = key.trim();
            if key.is_empty() {
                return Err(format!("--probe '{raw}': empty JSON field path"));
            }
            (left, Some((key.to_owned(), val.trim().to_owned())))
        }
        None => (after_method, None),
    };

    let (path, expected_statuses) = match rest.rsplit_once(':') {
        Some((p, codes))
            if !codes.is_empty() && codes.chars().all(|c| c.is_ascii_digit() || c == ',') =>
        {
            let mut parsed = Vec::new();
            for item in codes.split(',') {
                let code: u16 = item
                    .parse()
                    .map_err(|_| format!("--probe '{raw}': invalid HTTP status '{item}'"))?;
                if !(100..=599).contains(&code) {
                    return Err(format!("--probe '{raw}': status {code} out of 100..=599"));
                }
                parsed.push(code);
            }
            (p.to_owned(), parsed)
        }
        _ => (rest.to_owned(), vec![200]),
    };

    if !path.starts_with('/') {
        return Err(format!(
            "--probe '{raw}': path '{path}' must start with '/'"
        ));
    }

    Ok(ProbeSpec {
        raw: raw.to_owned(),
        method,
        path,
        expected_statuses,
        json_expect,
    })
}

pub(super) fn json_dot_lookup<'a>(doc: &'a Value, dot_path: &str) -> Option<&'a Value> {
    let mut cur = doc;
    for part in dot_path.split('.') {
        cur = cur.get(part)?;
    }
    Some(cur)
}

pub(super) fn json_value_matches(actual: &Value, expected: &str) -> bool {
    match actual {
        Value::Bool(b) => expected.eq_ignore_ascii_case(if *b { "true" } else { "false" }),
        Value::Null => expected.eq_ignore_ascii_case("null"),
        Value::String(s) => s == expected,
        Value::Number(n) => n.to_string() == expected,
        _ => serde_json::to_string(actual).ok().as_deref() == Some(expected),
    }
}

pub(super) struct HttpResponse {
    pub(super) status: u16,
    pub(super) body: Vec<u8>,
}

pub(super) fn parse_loopback_base(base_url: &str) -> Result<(String, u16), String> {
    let stripped = base_url
        .trim()
        .trim_end_matches('/')
        .strip_prefix("http://")
        .ok_or_else(|| format!("expected http:// loopback URL, got '{base_url}'"))?;
    let host_port = stripped.split('/').next().unwrap_or(stripped);
    let (host, port_str) = host_port
        .rsplit_once(':')
        .ok_or_else(|| format!("missing port in URL '{base_url}'"))?;
    let port: u16 = port_str
        .parse()
        .map_err(|_| format!("invalid port in URL '{base_url}'"))?;
    Ok((host.to_owned(), port))
}

pub(super) fn decode_chunked_body(raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < raw.len() {
        let Some(rel_end) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_line = std::str::from_utf8(&raw[pos..pos + rel_end])
            .map_err(|e| format!("chunk size utf8: {e}"))?;
        let hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(hex, 16)
            .map_err(|e| format!("invalid chunk size '{hex}': {e}"))?;
        pos += rel_end + 2;
        if size == 0 {
            break;
        }
        if pos + size > raw.len() {
            return Err("truncated chunked HTTP body".into());
        }
        out.extend_from_slice(&raw[pos..pos + size]);
        pos += size;
        if raw.get(pos..pos + 2) == Some(b"\r\n") {
            pos += 2;
        }
    }
    Ok(out)
}

pub(super) fn parse_http_response(raw: &[u8]) -> Result<HttpResponse, String> {
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response (missing header terminator)".to_owned())?;
    let head = std::str::from_utf8(&raw[..header_end])
        .map_err(|e| format!("HTTP response headers not UTF-8: {e}"))?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| format!("malformed HTTP status line: '{status_line}'"))?;
    let mut chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }
    let body_raw = &raw[header_end + 4..];
    let body = if chunked {
        decode_chunked_body(body_raw)?
    } else {
        body_raw.to_vec()
    };
    Ok(HttpResponse { status, body })
}

pub(super) fn http_request(
    base_url: &str,
    method: &str,
    path: &str,
) -> Result<HttpResponse, String> {
    let (host, port) = parse_loopback_base(base_url)?;
    let addr: SocketAddr = format!("{host}:{port}")
        .parse()
        .map_err(|e| format!("invalid loopback address {host}:{port}: {e}"))?;
    let mut stream = TcpStream::connect_timeout(&addr, HTTP_IO_TIMEOUT)
        .map_err(|e| format!("connect {addr}: {e}"))?;
    let _ = stream.set_read_timeout(Some(HTTP_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HTTP_IO_TIMEOUT));
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}:{port}\r\nUser-Agent: tofu-xtask-ship/1\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("write {method} {path}: {e}"))?;
    let mut buf = Vec::new();
    stream
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {method} {path}: {e}"))?;
    parse_http_response(&buf)
}

pub(super) fn http_get_json(base_url: &str, path: &str) -> Result<(u16, Value), String> {
    let resp = http_request(base_url, "GET", path)?;
    let val = serde_json::from_slice(&resp.body)
        .map_err(|e| format!("GET {path} invalid JSON (HTTP {}): {e}", resp.status))?;
    Ok((resp.status, val))
}

pub(super) fn run_probes(base_url: &str, specs: &[ProbeSpec]) -> Vec<ProbeOutcome> {
    specs
        .iter()
        .map(|spec| {
            let started = Instant::now();
            match http_request(base_url, &spec.method, &spec.path) {
                Err(err) => ProbeOutcome {
                    spec: spec.raw.clone(),
                    ok: false,
                    status: 0,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    detail: err,
                },
                Ok(resp) => {
                    let status_ok = spec.expected_statuses.contains(&resp.status);
                    if !status_ok {
                        return ProbeOutcome {
                            spec: spec.raw.clone(),
                            ok: false,
                            status: resp.status,
                            elapsed_ms: started.elapsed().as_millis() as u64,
                            detail: format!(
                                "HTTP {} not in expected {:?}",
                                resp.status, spec.expected_statuses
                            ),
                        };
                    }
                    if let Some((dot_path, expected)) = &spec.json_expect {
                        match serde_json::from_slice::<Value>(&resp.body) {
                            Err(e) => {
                                return ProbeOutcome {
                                    spec: spec.raw.clone(),
                                    ok: false,
                                    status: resp.status,
                                    elapsed_ms: started.elapsed().as_millis() as u64,
                                    detail: format!("body is not JSON: {e}"),
                                };
                            }
                            Ok(doc) => match json_dot_lookup(&doc, dot_path) {
                                None => {
                                    return ProbeOutcome {
                                        spec: spec.raw.clone(),
                                        ok: false,
                                        status: resp.status,
                                        elapsed_ms: started.elapsed().as_millis() as u64,
                                        detail: format!("JSON field '{dot_path}' missing"),
                                    };
                                }
                                Some(actual) if !json_value_matches(actual, expected) => {
                                    return ProbeOutcome {
                                        spec: spec.raw.clone(),
                                        ok: false,
                                        status: resp.status,
                                        elapsed_ms: started.elapsed().as_millis() as u64,
                                        detail: format!(
                                            "JSON '{dot_path}' = {actual}, expected '{expected}'"
                                        ),
                                    };
                                }
                                Some(_) => {}
                            },
                        }
                    }
                    ProbeOutcome {
                        spec: spec.raw.clone(),
                        ok: true,
                        status: resp.status,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        detail: format!("HTTP {} OK", resp.status),
                    }
                }
            }
        })
        .collect()
}

pub(super) fn tail_lines(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

pub(super) fn run_verify_cmds(
    root: &Path,
    base_url: &str,
    port: u16,
    mode_label: &str,
    cmds: &[String],
) -> Vec<VerifyCmdOutcome> {
    cmds.iter()
        .map(|cmd| {
            let started = Instant::now();
            let output = Command::new("bash")
                .args(["-c", cmd])
                .current_dir(root)
                .env("TOFU_LIVE_URL", base_url)
                .env("TOFU_LIVE_PORT", port.to_string())
                .env("TOFU_PROJECT_PATH", root)
                .env("TOFU_SHIP_MODE", mode_label)
                .output();
            let elapsed_ms = started.elapsed().as_millis() as u64;
            match output {
                Ok(out) => {
                    let combined = format!(
                        "{}{}",
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr)
                    );
                    VerifyCmdOutcome {
                        cmd: cmd.clone(),
                        ok: out.status.success(),
                        exit_code: out.status.code().unwrap_or(-1),
                        elapsed_ms,
                        output_tail: tail_lines(&combined, 12),
                    }
                }
                Err(e) => VerifyCmdOutcome {
                    cmd: cmd.clone(),
                    ok: false,
                    exit_code: -1,
                    elapsed_ms,
                    output_tail: format!("spawn failed: {e}"),
                },
            }
        })
        .collect()
}
