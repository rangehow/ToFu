//! Pure-Rust Python bytecode cache workload/namespace/policy analysis
//! (`lib/project_mod/python_bytecode_cache.py`).

use regex::Regex;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::OnceLock;

use crate::shlex_compat;

const OFF_VALUES: &[&str] = &["0", "false", "no", "off", "disabled"];
const ON_VALUES: &[&str] = &["1", "true", "yes", "on", "enabled", "force"];
const AUTO_SEED_MODULES: &[&str] = &[
    "build",
    "compileall",
    "coverage",
    "mypy",
    "nox",
    "pip",
    "pytest",
    "tox",
    "unittest",
];

fn python_exec_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^python(?:\d+(?:\.\d+)*)?(?:\.exe)?$").expect("py exec re"))
}

fn short_flag_cluster_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^-[bBdEhiIOPqRsSuvVx]+$").expect("short flags re"))
}

pub fn parse_cache_mode(raw: &str) -> &'static str {
    let v = raw.trim().to_ascii_lowercase();
    if OFF_VALUES.contains(&v.as_str()) {
        "off"
    } else if ON_VALUES.contains(&v.as_str()) {
        "on"
    } else {
        "auto"
    }
}

pub fn bounded_int(raw: &str, default: i64, minimum: i64, maximum: i64) -> i64 {
    let trimmed = raw.trim();
    let value = if trimmed.is_empty() {
        default
    } else {
        trimmed.parse::<i64>().unwrap_or(default)
    };
    value.clamp(minimum, maximum)
}

pub fn has_shell_control_syntax(source: &str) -> bool {
    let chars: Vec<char> = source.chars().collect();
    let mut in_single = false;
    let mut in_double = false;
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '\\' && !in_single && index + 1 < chars.len() {
            index += 2;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
        } else if ch == '"' && !in_single {
            in_double = !in_double;
        } else if ch == '\n'
            || ch == '\r'
            || (!in_single && !in_double && "$`;&|<>(){}*?[]#".contains(ch))
        {
            return true;
        }
        index += 1;
    }
    in_single || in_double
}

pub fn parse_python_workload(command: &str) -> Option<Vec<String>> {
    let source = command.trim();
    if source.is_empty() || has_shell_control_syntax(source) {
        return None;
    }
    let argv = shlex_compat::shlex_split(source).ok()?;
    if argv.is_empty() {
        return None;
    }
    let base = Path::new(&argv[0])
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&argv[0]);
    if !python_exec_re().is_match(base) {
        return None;
    }
    let arguments = &argv[1..];
    if arguments.is_empty() {
        return None;
    }
    let mut index = 0usize;
    while index < arguments.len() {
        let argument = &arguments[index];
        if argument == "--" {
            return if index + 1 < arguments.len() {
                Some(argv)
            } else {
                None
            };
        }
        if matches!(
            argument.as_str(),
            "-B" | "-c" | "-E" | "-h" | "--help" | "-I" | "-S" | "-V" | "--version"
        ) {
            return None;
        }
        if short_flag_cluster_re().is_match(argument)
            && argument[1..].chars().any(|c| "BEIS".contains(c))
        {
            return None;
        }
        if argument == "-m" {
            return if index + 1 < arguments.len() {
                Some(argv)
            } else {
                None
            };
        }
        if argument == "-X" {
            if index + 1 >= arguments.len() {
                return None;
            }
            if arguments[index + 1].starts_with("pycache_prefix") {
                return None;
            }
            index += 2;
            continue;
        }
        if argument.starts_with("-Xpycache_prefix") {
            return None;
        }
        if argument == "-W" {
            index += 2;
            continue;
        }
        if argument.starts_with('-') {
            index += 1;
            continue;
        }
        return Some(argv);
    }
    None
}

pub fn auto_seed_workload(argv: &[String]) -> bool {
    if argv.len() < 2 {
        return false;
    }
    let arguments = &argv[1..];
    let mut index = 0usize;
    while index < arguments.len() {
        let argument = &arguments[index];
        if argument == "--" {
            if index + 1 >= arguments.len() {
                return false;
            }
            let script_name = Path::new(&arguments[index + 1])
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&arguments[index + 1])
                .to_ascii_lowercase();
            return script_name.starts_with("test_") || script_name.ends_with("_test.py");
        }
        if argument == "-m" {
            if index + 1 >= arguments.len() {
                return false;
            }
            let module = arguments[index + 1]
                .split('.')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            let module_args = &arguments[index + 2..];
            if module_args
                .iter()
                .any(|v| matches!(v.as_str(), "-h" | "--help" | "--version"))
            {
                return false;
            }
            return AUTO_SEED_MODULES.contains(&module.as_str());
        }
        if matches!(argument.as_str(), "-W" | "-X") {
            index += 2;
            continue;
        }
        if argument.starts_with('-') {
            index += 1;
            continue;
        }
        let script_name = Path::new(argument)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(argument)
            .to_ascii_lowercase();
        return script_name.starts_with("test_") || script_name.ends_with("_test.py");
    }
    false
}

pub fn short_hash(value: &str, length: usize) -> String {
    let mut hasher = Sha256::new();
    hasher.update(value.as_bytes());
    let hex_str = hex::encode(hasher.finalize());
    hex_str.chars().take(length).collect()
}

#[allow(clippy::too_many_arguments)]
pub fn namespace_name_from_stats(
    owner_user_id: i64,
    workspace: &str,
    ws_dev: u64,
    ws_ino: u64,
    interpreter: &str,
    ip_dev: u64,
    ip_ino: u64,
    ip_size: u64,
    ip_mtime_ns: i128,
    virtual_env: &str,
) -> String {
    let owner_key = short_hash(&format!("owner:{owner_user_id}"), 12);
    let workspace_key = short_hash(&format!("{workspace}\0{ws_dev}\0{ws_ino}"), 16);
    let interp_input =
        format!("{interpreter}\0{ip_dev}\0{ip_ino}\0{ip_size}\0{ip_mtime_ns}\0{virtual_env}");
    let interpreter_key = short_hash(&interp_input, 16);
    format!("ns-{owner_key}-{workspace_key}-{interpreter_key}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_workload_parsing() {
        assert!(parse_python_workload("python3 -m pytest -q").is_some());
        assert!(parse_python_workload("python3 -c 'print(1)'").is_none());
        assert!(parse_python_workload("python3 -B script.py").is_none());
        assert!(auto_seed_workload(&[
            "python3".into(),
            "-m".into(),
            "pytest".into()
        ]));
        assert!(!auto_seed_workload(&[
            "python3".into(),
            "-m".into(),
            "pytest".into(),
            "--help".into()
        ]));
    }
}
