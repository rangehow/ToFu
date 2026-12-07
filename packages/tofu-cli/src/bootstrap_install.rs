//! Installer & bounded command tooling (`tofu install`).
//!
//! Dispatches native Rust actions (`source`, `exec`, `tx`, `validate-pkgs`) and
//! cleanly retires legacy Python/pip/conda/mypyc/wheelhouse actions with an
//! explicit pointer to `tofu install source` or `install.sh`.

pub(crate) mod native_source;

use crate::bounded_exec;
use crate::install_tx;
use crate::python_wheels;
use serde_json::json;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

pub const RETIRED_PYTHON_INSTALL_MSG: &str =
    "Python runtime was retired; use `tofu install source` or `install.sh`.";

pub const INSTALL_BLOCKLIST: &[&str] = &[
    "python",
    "python3",
    "gcc",
    "g++",
    "make",
    "cmake",
    "apt",
    "yum",
    "brew",
    "sudo",
    "pip",
    "setuptools",
    "wheel",
];

const MYPYC_PACKAGES: &[&str] = &["charset-normalizer", "black", "mypy"];

fn is_dist_name(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() || !bytes[bytes.len() - 1].is_ascii_alphanumeric() {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn consume_digits(s: &str) -> Option<&str> {
    let n = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if n == 0 {
        None
    } else {
        Some(&s[n..])
    }
}

fn is_dotted_digits(s: &str) -> bool {
    !s.is_empty() && s.split('.').all(is_digits)
}

fn is_pep440_version(raw: &str) -> bool {
    let mut s = raw.strip_prefix('v').unwrap_or(raw);
    if let Some((epoch, rest)) = s.split_once('!') {
        if !is_digits(epoch) {
            return false;
        }
        s = rest;
    }
    // release segment: [0-9]+(\.[0-9]+)*
    let Some(mut rest) = consume_digits(s) else {
        return false;
    };
    while let Some(after_dot) = rest.strip_prefix('.') {
        let Some(next) = consume_digits(after_dot) else {
            break;
        };
        rest = next;
    }
    // optional pre-release: (a|b|rc)[0-9]+
    if let Some(after) = rest
        .strip_prefix("rc")
        .or_else(|| rest.strip_prefix('a'))
        .or_else(|| rest.strip_prefix('b'))
    {
        if let Some(next) = consume_digits(after) {
            rest = next;
        } else {
            return false;
        }
    }
    // optional .post[0-9]+
    if let Some(after) = rest.strip_prefix(".post") {
        if let Some(next) = consume_digits(after) {
            rest = next;
        } else {
            return false;
        }
    }
    // optional .dev[0-9]+
    if let Some(after) = rest.strip_prefix(".dev") {
        if let Some(next) = consume_digits(after) {
            rest = next;
        } else {
            return false;
        }
    }
    // optional local version: +[a-zA-Z0-9]+([._-][a-zA-Z0-9]+)*
    if let Some(local) = rest.strip_prefix('+') {
        if local.is_empty() {
            return false;
        }
        let mut prev_sep = true;
        for b in local.bytes() {
            if b.is_ascii_alphanumeric() {
                prev_sep = false;
            } else if matches!(b, b'.' | b'_' | b'-') && !prev_sep {
                prev_sep = true;
            } else {
                return false;
            }
        }
        return !prev_sep;
    }
    rest.is_empty()
}

fn is_valid_specifier(spec: &str) -> bool {
    if let Some(rest) = spec.strip_prefix("==").or_else(|| spec.strip_prefix("!=")) {
        if let Some(prefix) = rest.strip_suffix(".*") {
            return is_dotted_digits(prefix);
        }
        return is_pep440_version(rest);
    }
    if let Some(rest) = spec
        .strip_prefix("<=")
        .or_else(|| spec.strip_prefix(">="))
        .or_else(|| spec.strip_prefix('<'))
        .or_else(|| spec.strip_prefix('>'))
    {
        return is_pep440_version(rest);
    }
    if let Some(rest) = spec.strip_prefix("~=") {
        let parts: Vec<&str> = rest.split('.').collect();
        return parts.len() >= 2 && parts.iter().all(|p| is_digits(p));
    }
    false
}

fn normalize_dist_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut in_sep = false;
    for ch in name.chars() {
        if matches!(ch, '-' | '_' | '.') {
            if !in_sep {
                out.push('-');
                in_sep = true;
            }
        } else {
            out.push(ch.to_ascii_lowercase());
            in_sep = false;
        }
    }
    out
}

/// Conservative PEP-508 package spec validator.
pub fn safe_package_name(package: &str) -> Option<String> {
    if package.is_empty() || package.len() > 256 || !package.is_ascii() {
        return None;
    }
    // Split dist name from optional `[extras]` and optional version specifiers.
    let name_end = package
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')))
        .unwrap_or(package.len());
    let dist_name = &package[..name_end];
    if !is_dist_name(dist_name) {
        return None;
    }
    let mut rest = &package[name_end..];
    if let Some(after_open) = rest.strip_prefix('[') {
        let close = after_open.find(']')?;
        let extras = &after_open[..close];
        if extras.is_empty() || !extras.split(',').all(is_dist_name) {
            return None;
        }
        rest = &after_open[close + 1..];
    }
    if !rest.is_empty() {
        for part in rest.split(',') {
            if !is_valid_specifier(part) {
                return None;
            }
        }
    }
    Some(normalize_dist_name(dist_name))
}

/// Allowed package names: `requirements.txt` declarations + fixed repair allowlist.
pub fn allowed_repair_packages(root: &Path) -> HashSet<String> {
    let mut allowed: HashSet<String> = MYPYC_PACKAGES.iter().map(|s| (*s).to_owned()).collect();
    let req_path = root.join("requirements.txt");
    if let Ok(bytes) = fs::read(&req_path) {
        if bytes.len() <= 256 * 1024 {
            if let Ok(text) = std::str::from_utf8(&bytes) {
                for line in text.lines() {
                    let clean = line.split('#').next().unwrap_or("").trim();
                    if let Some(name) = safe_package_name(clean) {
                        allowed.insert(name);
                    }
                }
            }
        }
    }
    allowed
}

/// Validate a package specification list offline against the blocklist and project allowlist.
pub fn validate_pip_packages(packages: &[String], root: &Path) -> Result<(), String> {
    if packages.is_empty() || packages.len() > 32 {
        return Err("Expected between 1 and 32 Python package suggestions.".into());
    }
    let allowed = allowed_repair_packages(root);
    for pkg in packages {
        let Some(name) = safe_package_name(pkg) else {
            return Err("Rejected unsafe or undeclared Python package suggestion.".into());
        };
        if INSTALL_BLOCKLIST.contains(&name.as_str()) || !allowed.contains(&name) {
            return Err("Rejected unsafe or undeclared Python package suggestion.".into());
        }
    }
    Ok(())
}

fn print_usage() {
    println!(
        "\
Usage: tofu install <ACTION> [ARGS...]

Installer and bounded execution subcommands:
  source [OPTIONS]             Prepare and start the compiled Rust workspace
  exec [OPTS] -- <CMD...>      Run bounded command with redaction, watchdog & retry
  tx <commit|discard>          Transactional environment marker commit & cleanup
  validate-pkgs [--project P] <PKGS...>  Validate package specs offline against allowlist"
    );
}

fn retire_python_subcommand(action: &str) -> i32 {
    eprintln!("tofu install {action}: {RETIRED_PYTHON_INSTALL_MSG}");
    2
}

/// Top-level `tofu install ...` CLI dispatcher.
pub fn run_cli(args: &[String]) -> i32 {
    let Some(action) = args.first().map(String::as_str) else {
        print_usage();
        return 0;
    };
    let rest = &args[1..];
    match action {
        "-h" | "--help" | "help" => {
            print_usage();
            0
        }
        "source" => native_source::run(rest),
        "exec" => bounded_exec::run_cli(rest),
        "tx" => install_tx::run_cli(rest),
        "wheels" => python_wheels::run_wheels_cli(rest),
        "artifacts" => python_wheels::run_artifacts_cli(rest),
        "pip" | "conda-deps" | "requirements" | "mypyc" | "deps-json" => {
            retire_python_subcommand(action)
        }
        "validate-pkgs" => {
            let mut project = crate::resolve_project_root(None);
            let mut pkgs = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                if rest[i] == "--project" {
                    if let Some(v) = rest.get(i + 1) {
                        project = PathBuf::from(v);
                        i += 2;
                        continue;
                    }
                }
                pkgs.push(rest[i].clone());
                i += 1;
            }
            match validate_pip_packages(&pkgs, &project) {
                Ok(()) => {
                    println!("{}", json!({"ok": true}));
                    0
                }
                Err(msg) => {
                    println!("{}", json!({"ok": false, "error": msg}));
                    1
                }
            }
        }
        other => {
            eprintln!("error: unknown install action `{other}`");
            print_usage();
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_package_name_matches_conservative_pep508() {
        assert_eq!(safe_package_name("requests"), Some("requests".into()));
        assert_eq!(
            safe_package_name("requests>=2.31,<3"),
            Some("requests".into())
        );
        assert_eq!(
            safe_package_name("lxml[html_clean]>=5.3"),
            Some("lxml".into())
        );
        assert_eq!(
            safe_package_name("LXML.HTML_CLEAN==0.4"),
            Some("lxml-html-clean".into())
        );
        assert_eq!(
            safe_package_name("requests!=2.0.*"),
            Some("requests".into())
        );
        assert_eq!(safe_package_name("requests~=2.31"), Some("requests".into()));

        for bad in [
            "",
            "--target=/tmp/x",
            "-e",
            "https://example.invalid/pkg.whl",
            "./pkg",
            "/tmp/pkg",
            "C:\\pkg",
            "requests @ https://example.invalid/pkg",
            "conda:postgresql",
            "requests\n--upgrade",
            "requests;python_version>=\"3\"",
            "requests===anything",
            "requests>=garbage",
            "requests[--bad]",
        ] {
            assert_eq!(safe_package_name(bad), None, "expected None for {bad:?}");
        }
    }

    #[test]
    fn retired_python_install_subcommands_fail_closed() {
        for sub in [
            "pip",
            "conda-deps",
            "requirements",
            "mypyc",
            "wheels",
            "artifacts",
            "deps-json",
        ] {
            assert_eq!(run_cli(&[sub.to_owned()]), 2, "subcommand={sub}");
        }
    }
}
