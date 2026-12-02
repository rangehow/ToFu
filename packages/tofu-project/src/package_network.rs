//! Pure-Rust port of `lib/project_mod/package_network.py`:
//! config-proven `uv` / `pip` package registry recognizer.

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::OnceLock;
use url::Url;

use crate::command_setup::scan;
use crate::shell_lex::mask_quoted_literals;
use crate::shlex_compat::{posix_basename, posix_join, shlex_split};

const DEFAULT_INDEX: &str = "https://pypi.org/simple";

const FLAGS: &[&str] = &[
    "-q",
    "-qq",
    "-qqq",
    "--quiet",
    "-v",
    "-vv",
    "-vvv",
    "--verbose",
    "-U",
    "--upgrade",
    "--reinstall",
    "--force",
    "--no-cache",
    "--no-cache-dir",
    "--no-progress",
    "--no-input",
    "--disable-pip-version-check",
    "--no-deps",
    "--no-build",
    "--no-python-downloads",
    "--no-managed-python",
];

const VALUES: &[&str] = &[
    "--cache-dir",
    "--python",
    "-p",
    "--timeout",
    "--retries",
    "--color",
    "--link-mode",
    "--target",
    "-t",
    "--prefix",
];

const PROXY_NAMES: &[&str] = &["http_proxy", "https_proxy", "all_proxy", "pip_proxy"];

const UV_OPAQUE_ENV: &[&str] = &[
    "UV_INDEX",
    "UV_EXTRA_INDEX_URL",
    "UV_FIND_LINKS",
    "UV_CONFIG_FILE",
    "UV_CONSTRAINT",
    "UV_OVERRIDE",
    "UV_EXCLUDE",
    "UV_BUILD_CONSTRAINT",
    "UV_TORCH_BACKEND",
    "UV_PROJECT",
    "UV_WORKING_DIR",
    "UV_WORKING_DIRECTORY",
    "UV_PYTHON_INSTALL_MIRROR",
    "UV_PYTHON_PYPY_MIRROR",
    "UV_PYTHON_GRAALPY_MIRROR",
    "UV_PYTHON_DOWNLOADS_JSON_URL",
    "UV_INSECURE_HOST",
    "UV_KEYRING_PROVIDER",
];

const PIP_OPAQUE_ENV: &[&str] = &[
    "PIP_EXTRA_INDEX_URL",
    "PIP_FIND_LINKS",
    "PIP_REQUIREMENT",
    "PIP_CONSTRAINT",
    "PIP_BUILD_CONSTRAINT",
    "PIP_TRUSTED_HOST",
    "PIP_CERT",
    "PIP_CLIENT_CERT",
    "PIP_KEYRING_PROVIDER",
    "PIP_ISOLATED",
];

fn requirement_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\A[A-Za-z0-9][A-Za-z0-9_.-]*(?:\[[A-Za-z0-9_.,-]+\])?(?:(?:===|==|!=|~=|<=|>=|<|>)[A-Za-z0-9.*+!_-]+(?:,(?:===|==|!=|~=|<=|>=|<|>)[A-Za-z0-9.*+!_-]+)*)?\z",
        )
        .expect("requirement_re")
    })
}

fn python_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\Apython(?:\d+(?:\.\d+)*)?(?:\.exe)?\z").expect("python_re"))
}

fn pip_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\Apip(?:\d+(?:\.\d+)*)?(?:\.exe)?\z").expect("pip_re"))
}

fn filter_flag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\A(?:-[A-Za-z]+|-?\d+)\z").expect("filter_flag_re"))
}

fn pure_path_name(p: &str) -> &str {
    // Matches Python PurePath(p).name on POSIX (last non-empty slash segment).
    let trimmed = p.trim_end_matches('/');
    posix_basename(trimmed)
}

fn install_arguments(
    words: &[String],
) -> Option<(&'static str, &'static str, Option<Vec<String>>)> {
    if words.is_empty() {
        return None;
    }
    let mut executable = pure_path_name(&words[0]).to_lowercase();
    let mut working_words: Vec<String> = words.to_vec();
    if matches!(executable.as_str(), "uv" | "uv.exe") {
        for pos in 1..working_words.len().saturating_sub(1) {
            let pair = (working_words[pos].as_str(), working_words[pos + 1].as_str());
            if matches!(pair, ("tool", "install") | ("pip", "install")) {
                let op = if pair.0 == "tool" { "tool" } else { "pip" };
                let prefix = &working_words[1..pos];
                if prefix
                    .iter()
                    .any(|w| !FLAGS.contains(&w.as_str()) && w != "--no-config")
                {
                    return Some(("uv", op, None));
                }
                let mut args = prefix.to_vec();
                args.extend(working_words[pos + 2..].iter().cloned());
                return Some(("uv", op, Some(args)));
            }
        }
    }
    if python_re().is_match(&executable) {
        if let Some(rel_pos) = working_words[1..].iter().position(|w| w == "-m") {
            let pos = rel_pos + 1;
            if working_words.get(pos + 1).map(String::as_str) == Some("pip")
                && working_words[pos + 2..].iter().any(|w| w == "install")
            {
                if pos != 1 {
                    return Some(("pip", "install", None));
                }
                let mut rebuilt = vec!["pip".to_owned()];
                rebuilt.extend(working_words[pos + 2..].iter().cloned());
                working_words = rebuilt;
                executable = "pip".to_owned();
            }
        }
    }
    if pip_re().is_match(&executable) {
        if let Some(rel_pos) = working_words[1..].iter().position(|w| w == "install") {
            let pos = rel_pos + 1;
            if working_words[1..pos]
                .iter()
                .all(|w| FLAGS.contains(&w.as_str()))
            {
                return Some(("pip", "install", Some(working_words[pos + 1..].to_vec())));
            }
            return Some(("pip", "install", None));
        }
    }
    None
}

fn truth(val: &str) -> bool {
    matches!(
        val.trim().to_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

pub fn path_is_absent(path: &str) -> bool {
    match fs::symlink_metadata(path) {
        Ok(_) => false,
        Err(err) => matches!(
            err.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
        ),
    }
}

fn uv_config_paths_to_check(
    operation: &str,
    env: &HashMap<String, String>,
    cwd: Option<&str>,
    platform: &str,
) -> Option<Vec<String>> {
    if platform != "linux" {
        return None;
    }
    let home = env.get("HOME").filter(|h| !h.is_empty())?;
    let xdg_home = env
        .get("XDG_CONFIG_HOME")
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| posix_join(home, ".config"));
    let xdg_dirs_raw = env
        .get("XDG_CONFIG_DIRS")
        .filter(|s| !s.is_empty())
        .map(String::as_str)
        .unwrap_or("/etc/xdg");
    let xdg_dirs: Vec<&str> = xdg_dirs_raw.split(':').collect();
    if xdg_dirs.len() > 16 || xdg_dirs.iter().any(|p| !p.starts_with('/')) {
        return None;
    }
    if !home.starts_with('/') || !xdg_home.starts_with('/') {
        return None;
    }
    let mut paths = vec![
        posix_join(&xdg_home, "uv/uv.toml"),
        "/etc/uv/uv.toml".to_owned(),
    ];
    for d in xdg_dirs {
        paths.push(posix_join(d, "uv/uv.toml"));
    }
    if operation != "tool" {
        let cwd_str = cwd.filter(|c| c.starts_with('/'))?;
        let physical = fs::canonicalize(cwd_str).ok()?;
        if !physical.is_dir() {
            return None;
        }
        let mut parents = Vec::new();
        let mut cur: Option<&Path> = Some(physical.as_path());
        while let Some(p) = cur {
            parents.push(p.to_string_lossy().into_owned());
            cur = p.parent();
        }
        if parents.len() > 64 {
            return None;
        }
        for p in &parents {
            paths.push(posix_join(p, "uv.toml"));
            paths.push(posix_join(p, "pyproject.toml"));
        }
    }
    Some(paths)
}

fn parse_requirements(
    arguments: Option<&[String]>,
    family: &str,
    operation: &str,
) -> Option<(Option<String>, bool)> {
    let args = arguments?;
    let mut packages = Vec::new();
    let mut indexes = Vec::new();
    let mut no_config = false;
    let mut cursor = 0usize;
    while cursor < args.len() {
        let argument = args[cursor].as_str();
        let (option, equal, mut value) = match argument.split_once('=') {
            Some((o, v)) => (o, true, v),
            None => (argument, false, ""),
        };
        if argument == "--no-config" && family == "uv" {
            no_config = true;
        } else if FLAGS.contains(&argument) {
            // known flag
        } else if matches!(option, "--index-url" | "-i" | "--default-index") {
            if option == "--default-index" && family != "uv" {
                return None;
            }
            if !equal {
                cursor += 1;
                if cursor == args.len() {
                    return None;
                }
                value = args[cursor].as_str();
            }
            indexes.push(value.to_owned());
        } else if matches!(option, "--with" | "-w") && family == "uv" && operation == "tool" {
            if !equal {
                cursor += 1;
                if cursor == args.len() {
                    return None;
                }
                value = args[cursor].as_str();
            }
            if !requirement_re().is_match(value) {
                return None;
            }
            packages.push(value.to_owned());
        } else if VALUES.contains(&option) {
            if !equal {
                cursor += 1;
                if cursor == args.len() {
                    return None;
                }
                value = args[cursor].as_str();
            }
            if value.is_empty() || value.starts_with('-') {
                return None;
            }
        } else if !requirement_re().is_match(argument) {
            return None;
        } else {
            packages.push(argument.to_owned());
        }
        cursor += 1;
    }
    if packages.is_empty() || indexes.len() > 1 {
        return None;
    }
    Some((indexes.into_iter().next(), no_config))
}

/// Parse URL with `url::Url`, matching Python `urlsplit` checks for http(s),
/// non-empty host, no whitespace, and non-zero explicit port.
fn validate_index_url(index: &str) -> Option<(String, Option<u16>)> {
    if index.chars().any(char::is_whitespace) {
        return None;
    }
    // Check explicit `:0` port before `Url::parse` (which might reject or accept port 0).
    let parsed = Url::parse(index).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?.to_owned();
    if host.is_empty() {
        return None;
    }
    if parsed.port() == Some(0) {
        return None;
    }
    // Extract explicit port (matching Python `urlsplit(index).port`, which returns None
    // if no explicit port was given in the URL string, even for 80/443 — wait: `Url::port()`
    // returns `None` when the port equals the default port for http/https, which matches
    // `proxy_bypass_environment` check ONLY if the port wasn't explicitly specified as :80/:443).
    // Check explicit port directly from authority so `:443` is preserved for bypass matching!
    let explicit_port = extract_explicit_port(index);
    if explicit_port == Some(0) {
        return None;
    }
    // Strip brackets from IPv6 host to match Python `urlsplit.hostname`!
    let hostname = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&host)
        .to_lowercase();
    Some((hostname, explicit_port))
}

fn extract_explicit_port(url_str: &str) -> Option<u16> {
    let after_scheme = url_str.split_once("://")?.1;
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    if let Some(rest) = hostport.strip_prefix('[') {
        let after_bracket = rest.split_once(']')?.1;
        let port_str = after_bracket.strip_prefix(':')?;
        port_str.parse::<u16>().ok()
    } else {
        let (_, port_str) = hostport.rsplit_once(':')?;
        port_str.parse::<u16>().ok()
    }
}

fn known_index(
    family: &str,
    env: &HashMap<String, String>,
    explicit: Option<&str>,
) -> Option<(String, String, Option<u16>)> {
    let opaque = if family == "uv" {
        UV_OPAQUE_ENV
    } else {
        PIP_OPAQUE_ENV
    };
    if opaque.iter().any(|&name| env.contains_key(name)) {
        return None;
    }
    let mut candidates: Vec<&str> = Vec::new();
    if family == "uv" {
        if truth(env.get("UV_OFFLINE").map_or("", String::as_str))
            || truth(env.get("UV_NO_INDEX").map_or("", String::as_str))
        {
            return None;
        }
        for name in ["UV_DEFAULT_INDEX", "UV_INDEX_URL"] {
            if let Some(v) = env.get(name) {
                candidates.push(v.as_str());
            }
        }
        let uniq: HashSet<&str> = candidates.iter().copied().collect();
        if uniq.len() > 1 {
            return None;
        }
    } else {
        if let Some(no_idx) = env.get("PIP_NO_INDEX") {
            if !matches!(no_idx.to_lowercase().as_str(), "0" | "false" | "no" | "off") {
                return None;
            }
        }
        if let Some(v) = env.get("PIP_INDEX_URL") {
            candidates.push(v.as_str());
        }
    }
    let index = explicit
        .map(str::to_owned)
        .or_else(|| candidates.first().map(|s| (*s).to_owned()))
        .unwrap_or_else(|| DEFAULT_INDEX.to_owned());
    let (host, port) = validate_index_url(&index)?;
    Some((index, host, port))
}

/// Exact port of Python `urllib.request.proxy_bypass_environment(host, {'no': no_proxy})`.
fn proxy_bypass_no_proxy(host_and_port: &str, no_proxy: &str) -> bool {
    let hostonly = match host_and_port.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => h,
        _ => host_and_port,
    };
    let hostonly_lower = hostonly.to_lowercase();
    let hostport_lower = host_and_port.to_lowercase();
    for raw_name in no_proxy.split(',') {
        let name = raw_name.trim();
        if name.is_empty() {
            continue;
        }
        if name == "*" {
            return true;
        }
        let mut pat = name.to_lowercase();
        let has_leading_dot = pat.starts_with('.');
        if has_leading_dot {
            pat = pat[1..].to_owned();
        }
        let target = if pat.contains(':') {
            hostport_lower.as_str()
        } else {
            hostonly_lower.as_str()
        };
        if target == pat || target.ends_with(&format!(".{pat}")) {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackageRegistryResult {
    pub handled: bool,
    pub kind: String,
    pub index_url: String,
    pub pending_absent_paths: Vec<String>,
}

pub fn prepare_package_registry(
    command: &str,
    groups: &[(Vec<String>, HashMap<String, String>)],
    child_env: &HashMap<String, String>,
    cwd: Option<&str>,
    platform: &str,
    defer_config_check: bool,
) -> PackageRegistryResult {
    let unhandled = PackageRegistryResult {
        handled: false,
        kind: String::new(),
        index_url: String::new(),
        pending_absent_paths: Vec::new(),
    };
    let opaque = PackageRegistryResult {
        handled: true,
        kind: String::new(),
        index_url: String::new(),
        pending_absent_paths: Vec::new(),
    };

    let installs: Vec<_> = groups
        .iter()
        .enumerate()
        .filter_map(|(i, (words, _))| install_arguments(words).map(|p| (i, p)))
        .collect();
    if installs.is_empty() {
        return unhandled;
    }
    if command.chars().count() > 16_384 || installs.len() != 1 || installs[0].0 != 0 {
        return opaque;
    }
    let Ok(raw_groups) = scan(command, false) else {
        return opaque;
    };
    if raw_groups.len() != groups.len()
        || raw_groups
            .iter()
            .any(|(_, sep)| !matches!(sep.as_str(), "" | "|"))
        || command.chars().any(|c| matches!(c, '$' | '`' | '\\'))
        || mask_quoted_literals(command)
            .chars()
            .any(|c| matches!(c, '<' | '>' | '*' | '?' | '[' | ']' | '~' | '{' | '}'))
    {
        return opaque;
    }
    let Ok(raw_words) = shlex_split(&raw_groups[0].0) else {
        return opaque;
    };
    if raw_words
        .first()
        .is_some_and(|w| pure_path_name(w) == "env")
        && raw_words.get(1).is_some_and(|w| w.starts_with('-'))
    {
        return opaque;
    }
    let total_words: usize = groups.iter().map(|(w, _)| w.len()).sum();
    if total_words > 256 {
        return opaque;
    }
    for (words, assignments) in &groups[1..] {
        if !assignments.is_empty()
            || words.is_empty()
            || !matches!(words[0].as_str(), "head" | "tail" | "wc")
            || words[1..].iter().any(|w| !filter_flag_re().is_match(w))
        {
            return opaque;
        }
    }
    let (words, assignments) = &groups[0];
    if words.is_empty()
        || pure_path_name(&words[0]) == "env"
        || ["PATH", "PWD", "VIRTUAL_ENV"]
            .iter()
            .any(|&k| assignments.contains_key(k))
    {
        return opaque;
    }
    let mut env = child_env.clone();
    for (k, v) in assignments {
        env.insert(k.clone(), v.clone());
    }
    if env
        .keys()
        .any(|k| PROXY_NAMES.contains(&k.to_lowercase().as_str()))
    {
        return opaque;
    }
    if [
        "SSL_CLIENT_CERT",
        "REQUESTS_CA_BUNDLE",
        "CURL_CA_BUNDLE",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
    ]
    .iter()
    .any(|&k| env.contains_key(k))
    {
        return opaque;
    }
    let (family, operation, ref arguments) = installs[0].1;
    let Some((explicit_index, no_config)) =
        parse_requirements(arguments.as_deref(), family, operation)
    else {
        return opaque;
    };
    let Some((index, host, port)) = known_index(family, &env, explicit_index.as_deref()) else {
        return opaque;
    };

    // Check config neutrality (or defer lstat checks to Python if test monkeypatched `_absent`).
    let mut pending_absent_paths = Vec::new();
    let config_neutral = if family == "uv"
        && (no_config || truth(env.get("UV_NO_CONFIG").map_or("", String::as_str)))
    {
        true
    } else if family == "pip" {
        env.get("PIP_CONFIG_FILE").map(String::as_str) == Some("/dev/null")
    } else {
        match uv_config_paths_to_check(operation, &env, cwd, platform) {
            None => false,
            Some(paths) => {
                if defer_config_check {
                    pending_absent_paths = paths;
                    true
                } else {
                    paths.iter().all(|p| path_is_absent(p))
                }
            }
        }
    };
    if !config_neutral {
        return opaque;
    }

    let bypasses: Vec<&str> = ["no_proxy", "NO_PROXY"]
        .iter()
        .filter_map(|&k| env.get(k).map(String::as_str))
        .collect();
    let uniq_bypasses: HashSet<&str> = bypasses.iter().copied().collect();
    if uniq_bypasses.len() > 1 || bypasses.iter().any(|v| v.contains('/')) {
        return opaque;
    }
    if let Some(&bp) = bypasses.first() {
        let hostport = match port {
            Some(p) => format!("{host}:{p}"),
            None => host,
        };
        if proxy_bypass_no_proxy(&hostport, bp) {
            return opaque;
        }
    }
    PackageRegistryResult {
        handled: true,
        kind: format!("package:{family}:{operation}"),
        index_url: index,
        pending_absent_paths,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_uv_no_config_install() {
        let groups = vec![(
            vec![
                "uv".into(),
                "pip".into(),
                "install".into(),
                "--no-config".into(),
                "requests>=2.31".into(),
            ],
            HashMap::new(),
        )];
        let res = prepare_package_registry(
            "uv pip install --no-config 'requests>=2.31'",
            &groups,
            &HashMap::new(),
            Some("/tmp"),
            "linux",
            false,
        );
        assert!(res.handled);
        assert_eq!(res.kind, "package:uv:pip");
        assert_eq!(res.index_url, DEFAULT_INDEX);
    }
}
