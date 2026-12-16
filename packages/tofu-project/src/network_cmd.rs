//! Pure-Rust network command target analysis, route-policy checks, output
//! classification, and diagnostic formatting (`packages/tofu-project/src`).

use regex::Regex;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;
use url::Url;

use crate::shlex_compat;

const ROUTE_ASSIGNMENT_NAMES: &[&str] = &[
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
    "git_proxy_command",
];
const GIT_NETWORK_SUBCOMMANDS: &[&str] =
    &["clone", "fetch", "ls-remote", "pull", "push", "submodule"];
const HTTP_EXECUTABLES: &[&str] = &["curl", "wget"];

const NETWORK_FAILURE_OUTCOMES: &[&str] = &[
    "dns_failure",
    "connect_timeout",
    "connection_refused",
    "network_unreachable",
    "proxy_connect",
    "tls_handshake",
    "connection_reset",
];

fn assignment_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)^([A-Za-z_][A-Za-z0-9_]*)=(.*)$").expect("assign re"))
}

fn scp_remote_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:(?P<user>[^@\s/:]+)@)?(?P<host>[A-Za-z0-9_.-]+):(?P<path>.+)$")
            .expect("scp re")
    })
}

fn ssh_dash_j_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:^|\s)-j(?:\s|$)").expect("ssh -j re"))
}

fn exit_code_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[exit code: (-?\d+)\]\s*$").expect("exit code re"))
}

fn exit_zero_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[exit code: 0\]\s*$").expect("exit zero re"))
}

fn outcome_patterns() -> &'static Vec<(&'static str, Regex)> {
    static PATS: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();
    PATS.get_or_init(|| {
        vec![
            (
                "dns_failure",
                Regex::new(r"(?i)could not resolve host|temporary failure in name resolution|name or service not known")
                    .expect("valid static regex: dns_failure"),
            ),
            (
                "connect_timeout",
                Regex::new(r"(?i)connection timed out|connect(?:ion)? timeout|operation timed out")
                    .expect("valid static regex: connect_timeout"),
            ),
            (
                "connection_refused",
                Regex::new(r"(?i)connection refused")
                    .expect("valid static regex: connection_refused"),
            ),
            (
                "network_unreachable",
                Regex::new(r"(?i)network is unreachable")
                    .expect("valid static regex: network_unreachable"),
            ),
            (
                "proxy_connect",
                Regex::new(r"(?i)proxy connector failed|proxy error|proxy connect|could not connect to proxy|http 407|407 proxy authentication required")
                    .expect("valid static regex: proxy_connect"),
            ),
            (
                "connection_reset",
                Regex::new(r"(?i)connection reset by peer|remote end hung up")
                    .expect("valid static regex: connection_reset"),
            ),
            (
                "tls_handshake",
                Regex::new(r"(?i)certificate verify failed|ssl certificate problem|tls handshake")
                    .expect("valid static regex: tls_handshake"),
            ),
            (
                "client_configuration",
                Regex::new(r"(?i)unsupported option|bad configuration option|unknown option|host key verification failed")
                    .expect("valid static regex: client_configuration"),
            ),
            (
                "authentication_required",
                Regex::new(r"(?i)unable to update url base from redirection|/sson/login|permission denied \(publickey|authentication failed|could not read username|terminal prompts disabled")
                    .expect("valid static regex: authentication_required"),
            ),
            (
                "repository_access",
                Regex::new(r"(?i)repository not found|does not appear to be a git repository|could not read from remote repository")
                    .expect("valid static regex: repository_access"),
            ),
        ]
    })
}

fn default_port(scheme: &str) -> Option<u16> {
    match scheme {
        "http" => Some(80),
        "https" => Some(443),
        "ssh" => Some(22),
        _ => None,
    }
}

pub fn route_target_key(raw_url: &str) -> String {
    let Ok(parsed) = Url::parse(raw_url) else {
        return String::new();
    };
    let scheme = parsed.scheme().to_ascii_lowercase();
    let Some(host) = parsed.host_str() else {
        return String::new();
    };
    let host_clean = host.trim_matches(['[', ']']).to_ascii_lowercase();
    let Some(port) = parsed.port().or_else(|| default_port(&scheme)) else {
        return String::new();
    };
    if scheme.is_empty() || host_clean.is_empty() || port == 0 {
        return String::new();
    }
    format!("{scheme}://{host_clean}:{port}")
}

pub fn effective_mode(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "0" | "off" | "false" | "no" | "inherit" => "inherit",
        "direct" => "direct",
        "proxy" => "proxy",
        _ => "auto",
    }
}

pub fn split_command_words(segment: &str, _posix: bool) -> (Vec<String>, BTreeMap<String, String>) {
    let Ok(words) = shlex_compat::shlex_split(segment) else {
        return (Vec::new(), BTreeMap::new());
    };
    let mut assignments = BTreeMap::new();
    let mut index = 0usize;
    if let Some(first) = words.first() {
        let base = Path::new(first)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(first);
        if base == "env" {
            index = 1;
            while index < words.len() && words[index].starts_with('-') {
                index += 1;
            }
        }
    }
    while index < words.len() {
        let Some(caps) = assignment_re().captures(&words[index]) else {
            break;
        };
        assignments.insert(caps[1].to_owned(), caps[2].to_owned());
        index += 1;
    }
    (words[index..].to_vec(), assignments)
}

pub fn contains_explicit_route(words: &[String], assignments: &BTreeMap<String, String>) -> bool {
    for name in assignments.keys() {
        if ROUTE_ASSIGNMENT_NAMES.contains(&name.to_ascii_lowercase().as_str()) {
            return true;
        }
    }
    if assignments.contains_key("GIT_SSH_COMMAND") {
        return true;
    }
    let lowered: Vec<String> = words.iter().map(|w| w.to_ascii_lowercase()).collect();
    let first_base = words
        .first()
        .and_then(|w| Path::new(w).file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("");
    for (index, word) in lowered.iter().enumerate() {
        if matches!(
            word.as_str(),
            "--proxy"
                | "--preproxy"
                | "--noproxy"
                | "--resolve"
                | "--connect-to"
                | "--interface"
                | "--unix-socket"
                | "--bind-address"
                | "--no-proxy"
        ) {
            return true;
        }
        if [
            "--proxy=",
            "--preproxy=",
            "--noproxy=",
            "--resolve=",
            "--connect-to=",
            "--interface=",
            "--unix-socket=",
            "--socks4=",
            "--socks4a=",
            "--socks5=",
            "--socks5-hostname=",
        ]
        .iter()
        .any(|p| word.starts_with(p))
        {
            return true;
        }
        if word == "-x" && HTTP_EXECUTABLES.contains(&first_base) {
            return true;
        }
        if matches!(word.as_str(), "-j" | "--proxyjump") {
            return true;
        }
        if word.starts_with("proxycommand=") || word.starts_with("proxyjump=") {
            return true;
        }
        if word == "-c" && index + 1 < lowered.len() && lowered[index + 1].starts_with("http.proxy")
        {
            return true;
        }
        if word.starts_with("-c") && word.contains("http.proxy") {
            return true;
        }
    }
    false
}

pub fn ssh_command_port(command: &str) -> Option<u16> {
    if command.is_empty() {
        return None;
    }
    let words = shlex_compat::shlex_split(command).ok()?;
    for (index, word) in words.iter().enumerate() {
        if word == "-p" && index + 1 < words.len() {
            return words[index + 1].parse::<u16>().ok();
        }
        let lower = word.to_ascii_lowercase();
        if lower.starts_with("-oport=") {
            return word
                .split_once('=')
                .and_then(|(_, v)| v.parse::<u16>().ok());
        }
    }
    None
}

pub fn parse_ssh_g_output(
    stdout: &str,
    host: &str,
    effective_port: Option<u16>,
) -> (String, u16, bool) {
    let mut values: BTreeMap<String, String> = BTreeMap::new();
    for line in stdout.lines() {
        if let Some((key, val)) = line.split_once(' ') {
            if matches!(key, "hostname" | "port" | "proxycommand" | "proxyjump") {
                values.insert(key.to_owned(), val.trim().to_owned());
            }
        }
    }
    let resolved_host = values
        .get("hostname")
        .filter(|s| !s.is_empty())
        .map(String::as_str)
        .unwrap_or(host)
        .to_ascii_lowercase();
    let resolved_port = effective_port
        .or_else(|| values.get("port").and_then(|p| p.parse::<u16>().ok()))
        .unwrap_or(22);
    let proxy_command = values
        .get("proxycommand")
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let proxy_jump = values
        .get("proxyjump")
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let config_owns_route = (!proxy_command.is_empty() && proxy_command != "none")
        || (!proxy_jump.is_empty() && proxy_jump != "none");
    (resolved_host, resolved_port, config_owns_route)
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct NetworkTarget {
    pub command_kind: String,
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub probe_url: String,
}

pub fn sanitized_http_probe_url(raw_url: &str, command_kind: &str) -> Option<NetworkTarget> {
    let parsed = Url::parse(raw_url).ok()?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    let default_p = default_port(&scheme)?;
    let raw_host = parsed.host_str()?;
    let host = raw_host.trim_matches(['[', ']']).to_ascii_lowercase();
    let port = parsed.port().unwrap_or(default_p);
    let mut hostport = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.clone()
    };
    if port != default_p {
        hostport.push_str(&format!(":{port}"));
    }
    let orig_path = if parsed.path().is_empty() {
        "/"
    } else {
        parsed.path()
    };
    let (path, query) = if command_kind.starts_with("git:") {
        (
            format!("{}/info/refs", orig_path.trim_end_matches('/')),
            "service=git-upload-pack",
        )
    } else {
        ("/".to_owned(), "")
    };
    let probe_url = if query.is_empty() {
        format!("{scheme}://{hostport}{path}")
    } else {
        format!("{scheme}://{hostport}{path}?{query}")
    };
    Some(NetworkTarget {
        command_kind: command_kind.to_owned(),
        scheme,
        host,
        port,
        probe_url,
    })
}

/// Pure URL/SSH target extraction: returns either a finalized HTTP target,
/// or an unresolved SSH target `{host, port, command_kind, ssh_command}` for
/// the caller to resolve via `_resolve_ssh_endpoint` (keeping test mocks intact!).
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind")]
pub enum TargetExtraction {
    #[serde(rename = "none")]
    None,
    #[serde(rename = "http")]
    Http { target: NetworkTarget },
    #[serde(rename = "ssh")]
    Ssh {
        command_kind: String,
        host: String,
        port: Option<u16>,
        ssh_command: String,
    },
}

pub fn extract_url_target(token: &str, command_kind: &str, ssh_command: &str) -> TargetExtraction {
    if let Ok(parsed) = Url::parse(token) {
        let scheme = parsed.scheme().to_ascii_lowercase();
        if matches!(scheme.as_str(), "http" | "https") && parsed.host_str().is_some() {
            if let Some(target) = sanitized_http_probe_url(token, command_kind) {
                return TargetExtraction::Http { target };
            }
        }
        if scheme == "ssh" {
            if let Some(h) = parsed.host_str() {
                return TargetExtraction::Ssh {
                    command_kind: command_kind.to_owned(),
                    host: h.trim_matches(['[', ']']).to_owned(),
                    port: parsed.port(),
                    ssh_command: ssh_command.to_owned(),
                };
            }
        }
    }
    if let Some(caps) = scp_remote_re().captures(token) {
        let host = caps.name("host").map(|m| m.as_str()).unwrap_or("");
        let has_user = caps.name("user").is_some();
        if has_user || host.contains('.') || host == "localhost" {
            return TargetExtraction::Ssh {
                command_kind: command_kind.to_owned(),
                host: host.to_owned(),
                port: None,
                ssh_command: ssh_command.to_owned(),
            };
        }
    }
    TargetExtraction::None
}

pub fn extract_git_target(
    words: &[String],
    assignments: &BTreeMap<String, String>,
) -> TargetExtraction {
    let Some(first) = words.first() else {
        return TargetExtraction::None;
    };
    let base = Path::new(first)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(first);
    if base != "git" {
        return TargetExtraction::None;
    }
    let mut subcommand = "";
    let mut sub_idx = 0usize;
    for (idx, word) in words.iter().enumerate().skip(1) {
        if GIT_NETWORK_SUBCOMMANDS.contains(&word.as_str()) {
            subcommand = word.as_str();
            sub_idx = idx;
            break;
        }
    }
    if subcommand.is_empty() {
        return TargetExtraction::None;
    }
    if words[sub_idx + 1..]
        .iter()
        .any(|w| matches!(w.as_str(), "--recurse-submodules" | "--recursive"))
    {
        return TargetExtraction::None;
    }
    let ssh_command = assignments
        .get("GIT_SSH_COMMAND")
        .map(String::as_str)
        .unwrap_or("");
    let kind = format!("git:{subcommand}");
    for token in &words[sub_idx + 1..] {
        let extracted = extract_url_target(token, &kind, ssh_command);
        if !matches!(extracted, TargetExtraction::None) {
            return extracted;
        }
    }
    TargetExtraction::None
}

pub fn extract_http_command_targets(words: &[String]) -> Vec<NetworkTarget> {
    let Some(first) = words.first() else {
        return Vec::new();
    };
    let base = Path::new(first)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(first);
    if !HTTP_EXECUTABLES.contains(&base) {
        return Vec::new();
    }
    let mut out = Vec::new();
    for token in &words[1..] {
        if let TargetExtraction::Http { target } = extract_url_target(token, base, "") {
            out.push(target);
        }
    }
    out
}

pub fn inherited_ssh_allows_proxy(inherited_ssh_command: &str) -> (bool, Option<u16>) {
    let Ok(words) = shlex_compat::shlex_split(inherited_ssh_command) else {
        return (false, None);
    };
    if let Some(first) = words.first() {
        let base = Path::new(first)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(first);
        if base != "ssh" || words.iter().any(|w| w == "-F") {
            return (false, None);
        }
    }
    let lower = inherited_ssh_command.to_ascii_lowercase();
    if lower.contains("proxycommand")
        || lower.contains("proxyjump")
        || ssh_dash_j_re().is_match(&lower)
    {
        return (false, None);
    }
    (true, ssh_command_port(inherited_ssh_command))
}

pub fn classify_network_output(output: &str) -> &'static str {
    let classified = if output.starts_with("$ ") {
        output
            .split_once('\n')
            .map(|(_, rest)| rest)
            .unwrap_or(output)
    } else {
        output
    };
    for (outcome, pat) in outcome_patterns() {
        if pat.is_match(classified) {
            return outcome;
        }
    }
    if let Some(caps) = exit_code_re().captures(output) {
        if caps.get(1).map(|m| m.as_str()) == Some("0") {
            return "success";
        }
    }
    "command_failure"
}

pub fn is_network_failure_outcome(outcome: &str) -> bool {
    NETWORK_FAILURE_OUTCOMES.contains(&outcome)
}

pub fn insert_annotations(output: &str, annotations: &[String]) -> String {
    if annotations.is_empty() {
        return output.to_owned();
    }
    let marker = format!("{}\n", annotations.join("\n"));
    match output.find('\n') {
        None => format!("{output}\n{}", marker.trim_end()),
        Some(pos) => format!("{}{marker}{}", &output[..=pos], &output[pos + 1..]),
    }
}

pub fn finalize_network_output(
    mode: &str,
    route_id: &str,
    display_origin: &str,
    decision_reason: &str,
    probe_ms: f64,
    is_package: bool,
    output: &str,
) -> (String, bool, String) {
    let outcome = classify_network_output(output);
    let route_ok = !is_network_failure_outcome(outcome);
    let mut annotations = vec![format!(
        "[network route: mode={mode} route={route_id} target={display_origin} decision={decision_reason} probe_ms={}]",
        probe_ms.round() as i64
    )];
    if is_package {
        annotations.push(
            "[network scope: package-index probe; artifact/build destinations unverified]"
                .to_owned(),
        );
    }
    if outcome != "success" {
        annotations.push(format!(
            "[network outcome: {outcome}; command_attempts=1; automatic_replay=false]"
        ));
        if exit_zero_re().is_match(output) {
            annotations.push(
                "[network warning: shell pipeline exit code masked an upstream network-command failure]".to_owned(),
            );
        }
    }
    let rendered = insert_annotations(output, &annotations);
    (outcome.to_owned(), route_ok, rendered)
}

pub fn format_network_preflight_failure(
    command: &str,
    display_origin: &str,
    error: &str,
    attempted_route_ids: &[String],
) -> String {
    let attempted = if attempted_route_ids.is_empty() {
        "none".to_owned()
    } else {
        attempted_route_ids.join(", ")
    };
    format!(
        "$ {command}\n\nError: Network route unavailable for {display_origin}. {error} Routes checked: {attempted}. The command was not started and the same command should not be retried until network or proxy configuration changes."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_classification_and_targets() {
        assert_eq!(
            route_target_key("https://Example.COM/foo"),
            "https://example.com:443"
        );
        assert_eq!(
            classify_network_output(
                "$ curl x\ncurl: (6) Could not resolve host: x\n[exit code: 6]"
            ),
            "dns_failure"
        );
        assert_eq!(
            classify_network_output("$ echo hi\nhi\n[exit code: 0]"),
            "success"
        );
        let (words, assigns) = split_command_words("HTTP_PROXY=http://p git fetch origin", true);
        assert!(contains_explicit_route(&words, &assigns));
    }
}
