//! Pre-boot dependency installation & repair heuristics (`tofu install`).
//!
//! Replaces `bootstrap_pkg/install.py` natively inside `tofu`, and dispatches
//! `tofu install <exec|tx|wheels|artifacts|conda-deps|requirements|pip|mypyc>`.

pub(crate) mod native_source;

use crate::bootstrap_status::EventBus;
use crate::bounded_exec;
use crate::install_tx;
use crate::python_wheels;
use crate::runtime_repair;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const PIP_TIMEOUT_SECS: f64 = 300.0;
pub const CONDA_TIMEOUT_SECS: f64 = 600.0;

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

pub const CONDA_PYTHON_DEPS: &[&str] = &[
    "quart>=0.20",
    "hypercorn>=0.17",
    "orjson>=3.9",
    "psycopg>=3.2",
    "psycopg-pool>=3.2",
    "requests>=2.31",
    "psutil>=5.9",
    "trafilatura>=2.3.1",
    "playwright>=1.40",
    "pillow>=13.0.0",
    "python-pptx>=0.6.21",
    "defusedxml>=0.7.1",
    "fonttools>=4.40",
    "brotli>=1.1",
    "lxml>=5.3",
    "lxml_html_clean>=0.4",
    "mcp>=2,<3",
];

pub const CRITICAL_BOOT_PACKAGES: &[&str] = &["quart", "hypercorn", "orjson"];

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

/// Conservative PEP-508 package spec validator matching `bootstrap_pkg.install._safe_package_name`.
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

/// Allowed package names: `requirements.txt` declarations + fixed mypyc repair names.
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

/// Validate the entire LLM package suggestion list before logging or spawning pip.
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

/// True when `prefix` is a verified conda environment (`<prefix>/conda-meta` exists).
pub fn running_in_conda_env(prefix: &Path) -> bool {
    !prefix.as_os_str().is_empty() && prefix.join("conda-meta").is_dir()
}

pub fn python_sys_prefix(python: &str) -> Option<PathBuf> {
    let out = Command::new(python)
        .args(["-c", "import sys; print(sys.prefix)"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if s.is_empty() {
        None
    } else {
        Some(PathBuf::from(s))
    }
}

/// Locate the conda executable reachable from the verified environment.
pub fn find_conda_exe(prefix: &Path) -> Option<PathBuf> {
    for env_name in ["CONDA_EXE", "MAMBA_EXE"] {
        if let Ok(val) = std::env::var(env_name) {
            let p = PathBuf::from(&val);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    if let Ok(path_env) = std::env::var("PATH") {
        for name in ["conda", "mamba"] {
            for dir in std::env::split_paths(&path_env) {
                let cand = dir.join(name);
                if crate::dispatch::is_executable_file(&cand) {
                    return Some(cand);
                }
            }
        }
    }
    if running_in_conda_env(prefix) {
        let mut bases = vec![prefix.to_path_buf()];
        if let Some(grand) = prefix.parent().and_then(Path::parent) {
            bases.push(grand.to_path_buf());
        }
        for up in bases {
            for rel in ["bin/conda", "Scripts/conda.exe"] {
                let cand = up.join(rel);
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    None
}

/// Heuristic: does `stderr_text` look like a missing-package or import error?
pub fn is_import_or_package_error(stderr_text: &str) -> bool {
    [
        "ModuleNotFoundError",
        "ImportError",
        "No module named",
        "cannot import name",
        "pkg_resources.DistributionNotFound",
        "No matching distribution found",
    ]
    .iter()
    .any(|ind| stderr_text.contains(ind))
}

/// Heuristic: does `stderr_text` look like a broken mypyc compiled extension?
pub fn is_mypyc_error(stderr_text: &str) -> bool {
    stderr_text.contains("__mypyc")
}

fn contains_word_boundary(haystack: &str, word: &str, forbid_following: Option<char>) -> bool {
    let bytes = haystack.as_bytes();
    let wlen = word.len();
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(word) {
        let abs = start + pos;
        let left_ok =
            abs == 0 || !(bytes[abs - 1].is_ascii_alphanumeric() || bytes[abs - 1] == b'_');
        let end = abs + wlen;
        let right_ok = if let Some(forbid) = forbid_following {
            end == bytes.len() || bytes[end] as char != forbid
        } else {
            end == bytes.len() || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
        };
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

/// Detect which pip packages have broken mypyc extensions from the traceback.
pub fn detect_mypyc_broken_packages(stderr_text: &str) -> Vec<String> {
    let mut packages: Vec<String> = Vec::new();
    if stderr_text.contains("charset_normalizer") {
        packages.push("charset-normalizer".into());
    }
    if contains_word_boundary(stderr_text, "black", None) {
        packages.push("black".into());
    }
    if contains_word_boundary(stderr_text, "mypy", Some('c')) {
        packages.push("mypy".into());
    }
    if packages.is_empty() && stderr_text.contains("__mypyc") {
        packages.push("charset-normalizer".into());
    }
    packages.sort();
    packages.dedup();
    packages
}

pub fn try_conda_install_deps(
    root: &Path,
    prefix: &Path,
    conda_override: Option<&Path>,
    bus: &EventBus,
) -> bool {
    if !running_in_conda_env(prefix) {
        bus.emit(
            "log",
            "Current interpreter is not a verified conda environment",
        );
        return false;
    }
    let conda = match conda_override {
        Some(p) => Some(p.to_path_buf()),
        None => find_conda_exe(prefix),
    };
    let Some(conda) = conda else {
        bus.emit("log", "conda not found — falling back to pip path");
        return false;
    };

    let env_prefix = fs::canonicalize(prefix).unwrap_or_else(|_| prefix.to_path_buf());
    let env_name = env_prefix
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "conda".into());

    bus.emit_json(
        "phase",
        &json!({
            "id": "conda-deps",
            "label": format!("🐍 Detected conda env ({env_name}) — installing deps from conda-forge"),
            "status": "active",
            "detail": "conda-forge wheels link against older glibc (CentOS 7-compatible). Pip manylinux wheels of lxml often require GLIBC_2.25+.",
        }),
    );

    let mut cmd = vec![
        conda.to_string_lossy().into_owned(),
        "install".into(),
        "-p".into(),
        env_prefix.to_string_lossy().into_owned(),
        "-c".into(),
        "conda-forge".into(),
        "--override-channels".into(),
        "-y".into(),
        "--force-reinstall".into(),
    ];
    cmd.extend(CONDA_PYTHON_DEPS.iter().map(|s| (*s).to_owned()));
    bus.emit("log", &format!("$ {}", cmd.join(" ")));

    let mut emit_line = |line: &str| bus.emit("pip_output", line);
    let (rc, _tail) = bounded_exec::run_command(
        &cmd,
        Some(root),
        CONDA_TIMEOUT_SECS,
        None,
        None,
        Some(&mut emit_line),
    );
    if rc == 0 {
        bus.emit("log", "✅ conda install succeeded");
        bus.emit_json(
            "phase",
            &json!({
                "id": "conda-deps",
                "label": "🐍 Dependencies installed from conda-forge",
                "status": "done",
            }),
        );
        true
    } else {
        bus.emit("log", &format!("❌ conda install failed (exit code {rc})"));
        bus.emit_json(
            "phase",
            &json!({
                "id": "conda-deps",
                "label": "🐍 conda install failed",
                "status": "error",
                "detail": format!("Exit code {rc}. Falling back to pip…"),
            }),
        );
        false
    }
}

fn verify_javascript_runtime(root: &Path, python: &str, bus: &EventBus) -> bool {
    let mut emit_line = |line: &str| bus.emit("pip_output", line);
    let (healthy, detail) =
        runtime_repair::ensure_javascript_runtime(root, python, None, Some(&mut emit_line));
    bus.emit("log", &detail);
    bus.emit_json(
        "phase",
        &json!({
            "id": "javascript-runtime",
            "label": "JavaScript runtime verification",
            "status": if healthy { "done" } else { "error" },
            "detail": detail,
        }),
    );
    healthy
}

pub fn try_requirements_txt(root: &Path, python: &str, prefix: &Path, bus: &EventBus) -> bool {
    let req_path = root.join("requirements.txt");
    if !req_path.is_file() {
        return false;
    }

    if running_in_conda_env(prefix) && try_conda_install_deps(root, prefix, None, bus) {
        return verify_javascript_runtime(root, python, bus);
    }

    bus.emit_json(
        "phase",
        &json!({
            "id": "reqtxt",
            "label": "📋 Found requirements.txt — installing all dependencies…",
            "status": "active",
        }),
    );
    bus.emit("log", &format!("Found {}", req_path.display()));

    let cmd = vec![
        python.to_owned(),
        "-m".into(),
        "pip".into(),
        "install".into(),
        "--no-input".into(),
        "-r".into(),
        req_path.to_string_lossy().into_owned(),
    ];
    bus.emit("log", &format!("$ {}", cmd.join(" ")));

    let mut emit_line = |line: &str| bus.emit("pip_output", line);
    let (rc, _tail) = bounded_exec::run_command(
        &cmd,
        Some(root),
        PIP_TIMEOUT_SECS,
        None,
        None,
        Some(&mut emit_line),
    );
    if rc == 0 {
        if !verify_javascript_runtime(root, python, bus) {
            return false;
        }
        bus.emit("log", "✅ pip install -r requirements.txt succeeded");
        bus.emit_json(
            "phase",
            &json!({
                "id": "reqtxt",
                "label": "📋 requirements.txt — all dependencies installed",
                "status": "done",
            }),
        );
        true
    } else {
        bus.emit(
            "log",
            &format!("❌ pip install -r requirements.txt failed (exit code {rc})"),
        );
        bus.emit_json(
            "phase",
            &json!({
                "id": "reqtxt",
                "label": "📋 requirements.txt — pip install failed",
                "status": "error",
                "detail": format!("Exit code {rc}. Some packages may need system-level deps."),
            }),
        );
        false
    }
}

pub fn pip_install(
    root: &Path,
    python: &str,
    packages: &[String],
    bus: &EventBus,
) -> (bool, String) {
    if let Err(msg) = validate_pip_packages(packages, root) {
        return (false, msg);
    }
    let mut cmd = vec![
        python.to_owned(),
        "-m".into(),
        "pip".into(),
        "install".into(),
        "--no-input".into(),
    ];
    cmd.extend(packages.iter().cloned());
    bus.emit("log", &format!("$ {}", cmd.join(" ")));

    let mut emit_line = |line: &str| bus.emit("pip_output", line);
    let (rc, output) = bounded_exec::run_command(
        &cmd,
        Some(root),
        PIP_TIMEOUT_SECS,
        None,
        None,
        Some(&mut emit_line),
    );
    if rc == 0 {
        bus.emit("log", "✅ pip install succeeded");
        (true, output)
    } else {
        bus.emit("log", &format!("❌ pip install failed (exit code {rc})"));
        (false, output)
    }
}

pub fn try_fix_mypyc(root: &Path, python: &str, stderr_text: &str, bus: &EventBus) -> bool {
    let packages = detect_mypyc_broken_packages(stderr_text);
    if packages.is_empty() {
        return false;
    }
    let pkg_str = packages.join(", ");
    bus.emit_json(
        "phase",
        &json!({
            "id": "mypyc-fix",
            "label": format!("🔧 Fixing broken mypyc extensions: {pkg_str}"),
            "status": "active",
            "detail": "These packages have compiled C extensions that don't match your Python version. Force-reinstalling to get correct wheels…",
        }),
    );
    bus.emit(
        "log",
        &format!("Detected broken mypyc extensions in: {pkg_str}"),
    );
    bus.emit("log", "Running pip install --force-reinstall to fix…");

    let mut cmd = vec![
        python.to_owned(),
        "-m".into(),
        "pip".into(),
        "install".into(),
        "--force-reinstall".into(),
        "--no-input".into(),
    ];
    cmd.extend(packages.iter().cloned());
    bus.emit("log", &format!("$ {}", cmd.join(" ")));

    let mut emit_line = |line: &str| bus.emit("pip_output", line);
    let (rc, _output) = bounded_exec::run_command(
        &cmd,
        Some(root),
        PIP_TIMEOUT_SECS,
        None,
        None,
        Some(&mut emit_line),
    );
    if rc == 0 {
        bus.emit("log", &format!("✅ Force-reinstalled: {pkg_str}"));
        bus.emit_json(
            "phase",
            &json!({
                "id": "mypyc-fix",
                "label": format!("🔧 Fixed mypyc extensions: {pkg_str}"),
                "status": "done",
            }),
        );
        true
    } else {
        bus.emit(
            "log",
            &format!("❌ pip install --force-reinstall failed (exit code {rc})"),
        );
        bus.emit_json(
            "phase",
            &json!({
                "id": "mypyc-fix",
                "label": "🔧 mypyc fix failed",
                "status": "error",
                "detail": format!("Exit code {rc}. Try manually: pip install --force-reinstall {pkg_str}"),
            }),
        );
        false
    }
}

fn print_usage() {
    println!(
        "\
Usage: tofu install <ACTION> [ARGS...]

Installer and pre-boot dependency subcommands:
  source [OPTIONS]             Prepare and start the compiled Rust workspace
  exec [OPTS] -- <CMD...>     Run bounded command with redaction, watchdog & retry
  tx <commit|discard>         Transactional environment marker commit & cleanup
  wheels <ACTION>             Portable Python wheelhouse admission & bundling
  artifacts <ACTION>          tofu-search & Python wheelhouse preparation
  pip [--project P] [--python PY] <PKGS...>  Validated pip package install
  conda-deps [--project P] [--prefix DIR]    Install conda-forge boot deps
  requirements [--project P] [--python PY]   Install requirements.txt + verify JS runtime
  mypyc [--project P] [--python PY]          Fix broken mypyc extensions (reads stderr on stdin)
  validate-pkgs [--project P] <PKGS...>      Validate package specs against allowlist"
    );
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
        "pip" | "conda-deps" | "requirements" | "mypyc" => {
            let mut project = crate::resolve_project_root(None);
            let mut python = "python3".to_owned();
            let mut prefix: Option<PathBuf> = None;
            let mut conda_override: Option<PathBuf> = None;
            let mut positional: Vec<String> = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--project" => {
                        if let Some(v) = rest.get(i + 1) {
                            project = PathBuf::from(v);
                            i += 2;
                            continue;
                        }
                    }
                    "--python" => {
                        if let Some(v) = rest.get(i + 1) {
                            python = v.clone();
                            i += 2;
                            continue;
                        }
                    }
                    "--prefix" => {
                        if let Some(v) = rest.get(i + 1) {
                            prefix = Some(PathBuf::from(v));
                            i += 2;
                            continue;
                        }
                    }
                    "--conda" => {
                        if let Some(v) = rest.get(i + 1) {
                            conda_override = Some(PathBuf::from(v));
                            i += 2;
                            continue;
                        }
                    }
                    other => positional.push(other.to_owned()),
                }
                i += 1;
            }
            let bus = EventBus::new();
            let resolved_prefix = prefix
                .or_else(|| python_sys_prefix(&python))
                .unwrap_or_default();
            match action {
                "pip" => {
                    let (ok, output) = pip_install(&project, &python, &positional, &bus);
                    println!("{}", json!({"ok": ok, "output": output}));
                    if ok {
                        0
                    } else {
                        1
                    }
                }
                "conda-deps" => {
                    let ok = try_conda_install_deps(
                        &project,
                        &resolved_prefix,
                        conda_override.as_deref(),
                        &bus,
                    );
                    if ok {
                        0
                    } else {
                        1
                    }
                }
                "requirements" => {
                    let ok = try_requirements_txt(&project, &python, &resolved_prefix, &bus);
                    if ok {
                        0
                    } else {
                        1
                    }
                }
                "mypyc" => {
                    let mut stderr_text = String::new();
                    let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut stderr_text);
                    let ok = try_fix_mypyc(&project, &python, &stderr_text, &bus);
                    if ok {
                        0
                    } else {
                        1
                    }
                }
                _ => 2,
            }
        }
        "deps-json" => {
            println!(
                "{}",
                Value::Array(
                    CONDA_PYTHON_DEPS
                        .iter()
                        .map(|s| Value::String((*s).to_owned()))
                        .collect()
                )
            );
            0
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
    fn detects_mypyc_and_import_errors() {
        assert!(is_mypyc_error("No module named 'abc123__mypyc'"));
        assert_eq!(
            detect_mypyc_broken_packages("No module named 'abc123__mypyc'"),
            vec!["charset-normalizer"]
        );
        assert_eq!(
            detect_mypyc_broken_packages("error in black and mypy module __mypyc"),
            vec!["black", "mypy"]
        );
        assert!(!is_import_or_package_error(""));
        assert!(is_import_or_package_error(
            "ModuleNotFoundError: No module named 'foo'"
        ));
    }
}
