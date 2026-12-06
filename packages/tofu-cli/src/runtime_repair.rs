//! Native JavaScript/Wasmtime runtime check & transactional host-compatible repair.
//!
//! Replaces `bootstrap_pkg/runtime_checks.py` and `bootstrap_pkg/runtime_repair.py`
//! natively inside `tofu repair`.

use crate::bounded_exec::{self, redact};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tofu_manager::certification::sha256_file;
use tofu_manager::envpolicy;
use tofu_manager::runtime::FlockLease;

pub const WASMTIME_VERSION: &str = "49.0.0";
pub const SOURCE_SHA256: &str = "5d5af18b1f21e354186a51958ac2e2a02f186c06df7ff606511542b5d5449459";
pub const MAX_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_SOURCE_BYTES: u64 = 256 * 1024 * 1024;
pub const BUILD_TIMEOUT_SECS: f64 = 1800.0;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

const JAVASCRIPT_PROBE: &str = r#"
from lib.tools.javascript import execute_javascript_program, JavaScriptLimits
value, stats = execute_javascript_program(
    'return (await tools.invoke("probe", {value: 6})).value * 7;',
    search=lambda *args: [],
    call=lambda name, arguments, call_id=None: {
        'status': 'done', 'output': arguments, 'output_truncated': False},
    call_many=lambda *args: [],
    limits=JavaScriptLimits())
if value != 42 or stats['tool_calls'] != 1:
    raise RuntimeError('JavaScript host bridge smoke failed')
print('JavaScript WASM execution and host bridge verified')
"#;

pub fn source_url() -> String {
    format!(
        "https://codeload.github.com/bytecodealliance/wasmtime/tar.gz/refs/tags/v{WASMTIME_VERSION}"
    )
}

fn tail_4096(s: &str) -> String {
    if s.len() <= 4096 {
        return s.trim().to_owned();
    }
    let mut start = s.len() - 4096;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    s[start..].trim().to_owned()
}

/// Check the selected interpreter's Wasmtime JS runtime without downloading or repairing.
pub fn check_javascript_runtime(
    python: &str,
    root: &Path,
    timeout_secs: f64,
    package_root: Option<&Path>,
) -> (bool, String) {
    let probe = match package_root {
        Some(pkg) => format!(
            "import sys; sys.path.insert(0, {})\n{JAVASCRIPT_PROBE}",
            serde_json::json!(pkg.to_string_lossy())
        ),
        None => JAVASCRIPT_PROBE.to_owned(),
    };

    let mut child = match Command::new(python)
        .args(["-c", &probe])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(exc) => {
            return (
                false,
                format!("Cannot start JavaScript runtime check: {exc}"),
            )
        }
    };

    let deadline = Instant::now() + Duration::from_secs_f64(timeout_secs.clamp(0.1, 300.0));
    let timed_out = loop {
        match child.try_wait() {
            Ok(Some(_)) => break false,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break true;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(_) => break true,
        }
    };
    if timed_out {
        return (
            false,
            "JavaScript runtime check timed out; installation is not verified.".into(),
        );
    }

    let output = match child.wait_with_output() {
        Ok(o) => o,
        Err(exc) => {
            return (
                false,
                format!("Cannot start JavaScript runtime check: {exc}"),
            )
        }
    };
    let rc = output.status.code().unwrap_or(-1);
    if rc != 0 {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let raw = if !stderr.is_empty() {
            stderr.as_ref()
        } else {
            stdout.as_ref()
        };
        let detail = tail_4096(raw);
        return (
            false,
            format!(
                "JavaScript runtime check failed (exit {rc}): {detail}\n\
                 Use a Wasmtime build compatible with this host or a supported runtime \
                 environment. Reinstalling the same incompatible wheel or changing tool \
                 arguments will not fix a native loader failure."
            ),
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    (true, tail_4096(&stdout))
}

/// True when `detail` reports a recognized Linux `GLIBC_X.Y ... not found` loader error.
pub fn is_glibc_loader_failure(detail: &str) -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    for line in detail.lines() {
        let mut rest = line;
        while let Some(idx) = rest.find("GLIBC_") {
            let after = &rest[idx + 6..];
            let mut chars = after.chars().peekable();
            let mut major = 0usize;
            while chars.peek().is_some_and(|c| c.is_ascii_digit()) {
                major += 1;
                chars.next();
            }
            if major > 0 && chars.next() == Some('.') {
                let mut minor = 0usize;
                while chars.peek().is_some_and(|c| c.is_ascii_digit()) {
                    minor += 1;
                    chars.next();
                }
                if minor > 0 && after.contains("not found") {
                    return true;
                }
            }
            rest = &rest[idx + 6..];
        }
    }
    false
}

fn make_temp_dir(parent: &Path, prefix: &str) -> io::Result<PathBuf> {
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = parent.join(format!("{prefix}{}-{seq}", std::process::id()));
    fs::create_dir_all(&path)?;
    Ok(path)
}

fn acquire_repair_lock(directory: &Path) -> Result<FlockLease, String> {
    let lock_path = directory.join(".tofu-wasmtime-repair.lock");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(&lock_path)
        .map_err(|e| e.to_string())?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        return Err(
            "Another Wasmtime repair owns this environment; retry after it finishes".into(),
        );
    }
    Ok(FlockLease::from_owned(file.into()))
}

fn find_in_path(name: &str, path_env: &str) -> Option<PathBuf> {
    for dir in std::env::split_paths(path_env) {
        let cand = dir.join(name);
        if crate::dispatch::is_executable_file(&cand) {
            return Some(cand);
        }
    }
    None
}

fn verify_safe_tar_archive(archive: &Path) -> Result<(), String> {
    let list_out = Command::new("tar")
        .args(["-tzvf", &archive.to_string_lossy()])
        .output()
        .map_err(|e| format!("tar inspect failed: {e}"))?;
    if !list_out.status.success() {
        return Err("Wasmtime source archive is unreadable".into());
    }
    let mut total_size: u64 = 0;
    for line in String::from_utf8_lossy(&list_out.stdout).lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 6 {
            continue;
        }
        let mode = fields[0];
        if mode.starts_with('l') || mode.starts_with('h') {
            return Err("Wasmtime source archive contains unsafe link entry".into());
        }
        if let Ok(sz) = fields[2].parse::<u64>() {
            total_size = total_size.saturating_add(sz);
            if total_size > MAX_SOURCE_BYTES {
                return Err("Wasmtime source exceeds extraction size bound".into());
            }
        }
        let name = fields[5..].join(" ");
        let p = Path::new(&name);
        if p.is_absolute()
            || name.contains('\\')
            || p.components().any(|c| {
                matches!(
                    c,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            })
        {
            return Err(format!("Unsafe tar member path rejected: {name}"));
        }
    }
    Ok(())
}

fn download_and_extract_source(destination: &Path) -> Result<PathBuf, String> {
    let archive = destination.join("source.tar.gz");
    let url = source_url();
    let status = Command::new("curl")
        .args([
            "-fsSL",
            "--max-time",
            "120",
            "--connect-timeout",
            "30",
            "--max-filesize",
            &MAX_ARCHIVE_BYTES.to_string(),
            "-o",
            &archive.to_string_lossy(),
            &url,
        ])
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("Wasmtime source download failed: {e}"))?;
    if !status.success() {
        let _ = fs::remove_file(&archive);
        return Err("Wasmtime source download exceeded its size/time bound".into());
    }
    let size = fs::metadata(&archive).map(|m| m.len()).unwrap_or(0);
    if size > MAX_ARCHIVE_BYTES {
        let _ = fs::remove_file(&archive);
        return Err("Wasmtime source download exceeded its size/time bound".into());
    }
    let actual = sha256_file(&archive).map_err(|e| e.to_string())?;
    if actual != SOURCE_SHA256 {
        let _ = fs::remove_file(&archive);
        return Err("Wasmtime source checksum mismatch; refusing build".into());
    }
    verify_safe_tar_archive(&archive)?;
    let extract = Command::new("tar")
        .args([
            "-xzf",
            &archive.to_string_lossy(),
            "-C",
            &destination.to_string_lossy(),
        ])
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("Wasmtime source extract failed: {e}"))?;
    let _ = fs::remove_file(&archive);
    if !extract.success() {
        return Err("Wasmtime source extraction failed".into());
    }
    Ok(destination.join(format!("wasmtime-{WASMTIME_VERSION}")))
}

fn build_wasmtime_library(
    destination: &Path,
    python: &str,
    root: &Path,
    jobs_override: Option<usize>,
    mut emit: &mut dyn FnMut(&str),
) -> Result<PathBuf, String> {
    let mut env: BTreeMap<String, String> = std::env::vars().collect();
    if let Ok(configured) = envpolicy::read_dotenv(&root.join(".env")) {
        for name in [
            "CARGO_HOME",
            "RUSTUP_HOME",
            "PATH",
            "CC",
            "CXX",
            "HOST_CC",
            "HOST_CXX",
            "CARGO_BUILD_JOBS",
        ] {
            if let Some(val) = configured.get(name) {
                env.entry(name.to_owned()).or_insert_with(|| val.clone());
            }
        }
    }

    let path_str = env
        .get("PATH")
        .cloned()
        .unwrap_or_else(|| "/usr/bin:/bin".into());
    let cargo_home = env.get("CARGO_HOME").cloned().unwrap_or_else(|| {
        let home = env.get("HOME").cloned().unwrap_or_else(|| "/root".into());
        format!("{home}/.cargo")
    });
    let cargo = find_in_path("cargo", &path_str)
        .or_else(|| find_in_path("cargo", &format!("{cargo_home}/bin")))
        .ok_or_else(|| {
            "Host-compatible Wasmtime build requires Rust >=1.96 and a C compiler; Cargo was not found"
                .to_owned()
        })?;
    if let Some(cargo_dir) = cargo.parent() {
        let new_path = format!("{}:{path_str}", cargo_dir.display());
        env.insert("PATH".into(), new_path);
    }

    let jobs = jobs_override.unwrap_or(2).max(1);
    env.entry("CARGO_BUILD_JOBS".into())
        .or_insert_with(|| jobs.to_string());
    env.insert(
        "CARGO_TARGET_DIR".into(),
        destination.join("target").to_string_lossy().into_owned(),
    );

    let current_path = env.get("PATH").cloned().unwrap_or_default();
    if find_in_path("cmake", &current_path).is_none() {
        let build_tools = destination.join("build-tools");
        let cmd = vec![
            python.to_owned(),
            "-m".into(),
            "pip".into(),
            "install".into(),
            "--no-input".into(),
            "--no-user".into(),
            "--target".into(),
            build_tools.to_string_lossy().into_owned(),
            "cmake==3.31.6".into(),
        ];
        let (code, tail) =
            bounded_exec::run_command(&cmd, None, 300.0, Some(&env), None, Some(&mut emit));
        if code != 0 {
            return Err(format!(
                "Cannot prepare CMake for Wasmtime build: {}",
                tail_4096(&tail)
            ));
        }
        let cmake_bin = build_tools.join("cmake/data/bin");
        env.insert(
            "PATH".into(),
            format!("{}:{current_path}", cmake_bin.display()),
        );
    }

    emit(&format!(
        "Downloading checksum-pinned Wasmtime {WASMTIME_VERSION} source"
    ));
    let source = download_and_extract_source(destination)?;
    let job_str = env
        .get("CARGO_BUILD_JOBS")
        .cloned()
        .unwrap_or_else(|| "1".into());
    emit(&format!(
        "Building Wasmtime {WASMTIME_VERSION} for this host ({job_str} jobs)"
    ));
    let build_cmd = vec![
        cargo.to_string_lossy().into_owned(),
        "build".into(),
        "--release".into(),
        "--locked".into(),
        "-p".into(),
        "wasmtime-c-api".into(),
    ];
    let (code, tail) = bounded_exec::run_command(
        &build_cmd,
        Some(&source),
        BUILD_TIMEOUT_SECS,
        Some(&env),
        None,
        Some(&mut emit),
    );
    if code != 0 {
        return Err(format!(
            "Wasmtime source build failed (exit {code}): {}",
            tail_4096(&tail)
        ));
    }
    Ok(destination.join("target/release/libwasmtime.so"))
}

fn copy_dir_filtered(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == "__pycache__" || name_str.starts_with(".wasmtime-") {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst.join(&name);
        if src_path.is_dir() {
            copy_dir_filtered(&src_path, &dst_path)?;
        } else {
            fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

/// Atomic replacement followed by verification; restores original on any failure.
pub fn publish_library(
    candidate: &Path,
    target: &Path,
    python: &str,
    root: &Path,
) -> Result<(bool, String), String> {
    if fs::symlink_metadata(target).is_ok_and(|m| m.file_type().is_symlink()) || !target.is_file() {
        return Err("Refusing an absent or symlinked Wasmtime native library".into());
    }
    let parent = target
        .parent()
        .ok_or_else(|| "invalid target path".to_owned())?;
    let staging = make_temp_dir(parent, ".wasmtime-repair-").map_err(|e| e.to_string())?;
    let previous = staging.join("previous.so");
    let incoming = staging.join("incoming.so");

    let outcome = (|| -> Result<(bool, String), String> {
        fs::copy(target, &previous).map_err(|e| e.to_string())?;
        fs::copy(candidate, &incoming).map_err(|e| e.to_string())?;
        fs::rename(&incoming, target).map_err(|e| e.to_string())?;
        let (healthy, detail) = check_javascript_runtime(python, root, 30.0, None);
        if !healthy {
            let _ = fs::rename(&previous, target);
            return Ok((false, detail));
        }
        Ok((
            true,
            format!("Host-compatible Wasmtime {WASMTIME_VERSION} installed. {detail}"),
        ))
    })();
    let _ = fs::remove_dir_all(&staging);
    outcome
}

fn locate_wasmtime_package(python: &str) -> Result<(String, PathBuf), String> {
    let code = "import json; from importlib import metadata; from pathlib import Path; \
                d = metadata.distribution('wasmtime'); \
                print(json.dumps({'version': d.version, 'package': str(Path(d.locate_file('wasmtime')).resolve())}))";
    let out = Command::new(python)
        .args(["-c", code])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
    }
    let val: Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
    let version = val
        .get("version")
        .and_then(Value::as_str)
        .ok_or_else(|| "wasmtime version unavailable".to_owned())?
        .to_owned();
    let package = val
        .get("package")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .ok_or_else(|| "wasmtime package path unavailable".to_owned())?;
    Ok((version, package))
}

fn host_machine() -> &'static str {
    std::env::consts::ARCH
}

/// Rebuild only recognized Linux glibc loader failures, never downgrade.
pub fn repair_javascript_runtime(
    detail: &str,
    root: &Path,
    python: &str,
    jobs_override: Option<usize>,
    mut emit: Option<&mut dyn FnMut(&str)>,
) -> (bool, String) {
    if !is_glibc_loader_failure(detail) {
        return (false, detail.to_owned());
    }
    let mut fallback_emit = |line: &str| {
        let mut stderr = io::stderr().lock();
        let _ = writeln!(stderr, "{}", redact(line, None));
    };
    let emit_fn: &mut dyn FnMut(&str) = match emit.as_mut() {
        Some(cb) => *cb,
        None => &mut fallback_emit,
    };

    let result = (|| -> Result<(bool, String), String> {
        let (version, package) = locate_wasmtime_package(python)?;
        if version != WASMTIME_VERSION {
            return Err(format!(
                "Repair supports only pinned Wasmtime {WASMTIME_VERSION}, found {version}"
            ));
        }
        let machine = host_machine();
        if machine != "x86_64" && machine != "aarch64" {
            return Err(format!(
                "Unsupported Wasmtime build architecture: {machine}"
            ));
        }
        let target = package.join(format!("linux-{machine}/_libwasmtime.so"));
        if fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_symlink())
            || !target.is_file()
        {
            return Err("Refusing an absent or symlinked Wasmtime native library".into());
        }
        let lock_dir = target
            .parent()
            .ok_or_else(|| "invalid target parent".to_owned())?;
        let _lock = acquire_repair_lock(lock_dir)?;
        let staging = make_temp_dir(&std::env::temp_dir(), "tofu-wasmtime-build-")
            .map_err(|e| e.to_string())?;
        let inner = (|| -> Result<(bool, String), String> {
            let library = build_wasmtime_library(&staging, python, root, jobs_override, emit_fn)?;
            let copied_pkg = staging.join("probe/wasmtime");
            copy_dir_filtered(&package, &copied_pkg).map_err(|e| e.to_string())?;
            fs::copy(
                &library,
                copied_pkg.join(format!("linux-{machine}/_libwasmtime.so")),
            )
            .map_err(|e| e.to_string())?;
            let (healthy, probe_detail) =
                check_javascript_runtime(python, root, 30.0, copied_pkg.parent());
            if !healthy {
                return Err(format!(
                    "Host-built Wasmtime execution check failed: {probe_detail}"
                ));
            }
            publish_library(&library, &target, python, root)
        })();
        let _ = fs::remove_dir_all(&staging);
        inner
    })();

    match result {
        Ok(pair) => pair,
        Err(exc) => (
            false,
            format!(
                "{detail}\nAutomatic host-compatible repair failed: {}",
                redact(&exc, None)
            ),
        ),
    }
}

/// Installer admission: execution probe, one compatible repair, verification.
pub fn ensure_javascript_runtime(
    root: &Path,
    python: &str,
    jobs_override: Option<usize>,
    emit: Option<&mut dyn FnMut(&str)>,
) -> (bool, String) {
    let (healthy, detail) = check_javascript_runtime(python, root, 30.0, None);
    if healthy {
        return (healthy, detail);
    }
    repair_javascript_runtime(&detail, root, python, jobs_override, emit)
}

fn default_python(project: &Path) -> String {
    if let Ok(text) = fs::read_to_string(project.join(".tofu_env.json")) {
        if let Ok(doc) = serde_json::from_str::<Value>(&text) {
            if let Some(py) = doc.get("python").and_then(Value::as_str) {
                if crate::dispatch::is_executable_file(Path::new(py)) {
                    return py.to_owned();
                }
            }
        }
    }
    for rel in [".venv/bin/python3", ".venv/bin/python"] {
        let cand = project.join(rel);
        if crate::dispatch::is_executable_file(&cand) {
            return cand.to_string_lossy().into_owned();
        }
    }
    "python3".into()
}

fn print_usage() {
    println!(
        "\
Usage: tofu repair [OPTIONS]

Verify or repair the isolated JavaScript (Wasmtime) native runtime.

Options:
  --check              Read-only verification only (no download or build)
  --repair             Enable transactional host-compatible Wasmtime rebuild on glibc failure
  --project PATH       Project root directory (default: auto-detected)
  --python PATH        Python interpreter to check/repair
  --package-root PATH  Optional sys.path root for staged probe
  --timeout SECONDS    Probe timeout (default: 30)
  --jobs N             Explicit Cargo build job count override
  -h, --help           Show this help"
    );
}

/// CLI entrypoint for `tofu repair ...`.
pub fn run_cli(args: &[String]) -> i32 {
    let mut do_repair = false;
    let mut project = crate::resolve_project_root(None);
    let mut python: Option<String> = None;
    let mut package_root: Option<PathBuf> = None;
    let mut timeout_secs: f64 = 30.0;
    let mut jobs_override: Option<usize> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            "--check" => {
                do_repair = false;
                i += 1;
            }
            "--repair" => {
                do_repair = true;
                i += 1;
            }
            "--project" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("error: --project requires a path");
                    return 2;
                };
                project = PathBuf::from(v);
                i += 2;
            }
            "--python" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("error: --python requires a path");
                    return 2;
                };
                python = Some(v.clone());
                i += 2;
            }
            "--package-root" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("error: --package-root requires a path");
                    return 2;
                };
                package_root = Some(PathBuf::from(v));
                i += 2;
            }
            "--timeout" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("error: --timeout requires a number");
                    return 2;
                };
                match v.trim().parse::<f64>() {
                    Ok(t) if t.is_finite() && t > 0.0 => timeout_secs = t,
                    _ => {
                        eprintln!("error: invalid --timeout");
                        return 2;
                    }
                }
                i += 2;
            }
            "--jobs" => {
                let Some(v) = args.get(i + 1) else {
                    eprintln!("error: --jobs requires an integer");
                    return 2;
                };
                match v.trim().parse::<usize>() {
                    Ok(j) if j >= 1 => jobs_override = Some(j),
                    _ => {
                        eprintln!("error: invalid --jobs");
                        return 2;
                    }
                }
                i += 2;
            }
            other => {
                eprintln!("error: unknown option `{other}` for `tofu repair`");
                return 2;
            }
        }
    }

    let python = python.unwrap_or_else(|| default_python(&project));
    let (healthy, detail) = if do_repair {
        ensure_javascript_runtime(&project, &python, jobs_override, None)
    } else {
        check_javascript_runtime(&python, &project, timeout_secs, package_root.as_deref())
    };
    if healthy {
        println!("{detail}");
        0
    } else {
        eprintln!("{detail}");
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::BorrowedFd;

    #[test]
    fn recognizes_only_linux_glibc_loader_failures() {
        assert!(is_glibc_loader_failure("GLIBC_2.18 not found"));
        assert!(is_glibc_loader_failure(
            "/lib64/libc.so.6: version `GLIBC_2.28' not found"
        ));
        assert!(!is_glibc_loader_failure("timed out"));
        assert!(!is_glibc_loader_failure("WASM checksum mismatch"));
        assert!(!is_glibc_loader_failure("missing wasmtime"));
    }

    #[test]
    fn repair_lock_is_mutually_exclusive() {
        let dir = std::env::temp_dir().join(format!("tofu-cli-rlock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let inherited_descriptor = {
            let first = acquire_repair_lock(&dir).unwrap();
            let err = acquire_repair_lock(&dir).err().unwrap();
            assert!(err.contains("Another Wasmtime repair"), "{err}");
            // A child between fork and exec holds another descriptor for this
            // open file description. SAFETY: first owns the borrowed descriptor
            // until try_clone_to_owned returns.
            unsafe { BorrowedFd::borrow_raw(first.as_raw_fd()) }
                .try_clone_to_owned()
                .unwrap()
        };
        let second = acquire_repair_lock(&dir).unwrap();
        drop(inherited_descriptor);
        let err = acquire_repair_lock(&dir).err().unwrap();
        assert!(err.contains("Another Wasmtime repair"), "{err}");
        drop(second);
        let _ = fs::remove_dir_all(&dir);
    }
}
