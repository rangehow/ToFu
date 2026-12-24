//! Portable static `*-unknown-linux-musl` build, ELF audit, and multi-distro
//! Docker execution verifier (`tofu-xtask build-musl`).
//!
//! Ensures portable Linux release binaries are 100% statically linked (`ELF64`
//! `EXEC`, zero `PT_INTERP`, zero `PT_DYNAMIC`, zero `NEEDED` shared libraries,
//! zero `GLIBC_*` version symbols) so they run without warnings or crashes on
//! Alpine (musl), Ubuntu 18.04/20.04/22.04/24.04, Debian, and distroless images.

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use serde_json::{json, Value};
use tofu_bytes_util::sha256_hex;

pub const DEFAULT_MUSL_TARGET: &str = "x86_64-unknown-linux-musl";
const DEFAULT_DOCKER_IMAGES: &[&str] = &["alpine:latest", "ubuntu:20.04", "ubuntu:22.04"];
const REQUIRED_RUSTFLAGS: &str = "-C target-feature=+crt-static -C relocation-model=static";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TargetBinary {
    bin: &'static str,
    package: &'static str,
}

const SUPPORTED_BINARIES: &[TargetBinary] = &[
    TargetBinary {
        bin: "tofu",
        package: "tofu-cli",
    },
    TargetBinary {
        bin: "tofu-server",
        package: "tofu-server",
    },
    TargetBinary {
        bin: "tofu-db",
        package: "tofu-db",
    },
    TargetBinary {
        bin: "tofu-sql-authority",
        package: "tofu-sql-authority",
    },
    TargetBinary {
        bin: "tofu-overleaf-mcp",
        package: "tofu-overleaf-mcp",
    },
    TargetBinary {
        bin: "tofu-node",
        package: "tofu-node",
    },
    TargetBinary {
        bin: "tofu-fabric",
        package: "tofu-resource-fabric",
    },
];

#[derive(Clone, Debug, PartialEq, Eq)]
struct BuildMuslOptions {
    target: String,
    profile: String,
    bins: Vec<String>,
    verify_only: bool,
    explicit_path: Option<PathBuf>,
    docker_verify: bool,
    docker_images: Vec<String>,
    force_sg_docker: bool,
    offline: bool,
    json: bool,
    help: bool,
}

impl Default for BuildMuslOptions {
    fn default() -> Self {
        Self {
            target: DEFAULT_MUSL_TARGET.to_owned(),
            profile: "release".to_owned(),
            bins: Vec::new(),
            verify_only: false,
            explicit_path: None,
            docker_verify: false,
            docker_images: DEFAULT_DOCKER_IMAGES
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            force_sg_docker: false,
            offline: true,
            json: false,
            help: false,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct ReadelfViews {
    header: String,
    segments: String,
    dynamic: String,
    versions: String,
}

#[derive(Clone, Debug)]
struct ElfAuditReport {
    bin: String,
    path: PathBuf,
    target: String,
    size_bytes: u64,
    sha256: String,
    elf_class: Option<String>,
    elf_type: Option<String>,
    elf_machine: Option<String>,
    load_segment_count: usize,
    has_pt_interp: bool,
    has_pt_dynamic: bool,
    needed_libs: Vec<String>,
    glibc_versions: Vec<String>,
    ldd_verdict: String,
    file_description: Option<String>,
    problems: Vec<String>,
}

impl ElfAuditReport {
    fn passed(&self) -> bool {
        self.problems.is_empty()
    }

    fn to_json(&self) -> Value {
        json!({
            "bin": self.bin,
            "path": self.path.to_string_lossy(),
            "target": self.target,
            "sizeBytes": self.size_bytes,
            "sizeMiB": ((self.size_bytes as f64 / (1024.0 * 1024.0)) * 100.0).round() / 100.0,
            "sha256": self.sha256,
            "elfClass": self.elf_class,
            "elfType": self.elf_type,
            "elfMachine": self.elf_machine,
            "loadSegments": self.load_segment_count,
            "hasPtInterp": self.has_pt_interp,
            "hasPtDynamic": self.has_pt_dynamic,
            "neededLibraries": self.needed_libs,
            "glibcVersions": self.glibc_versions,
            "ldd": self.ldd_verdict,
            "file": self.file_description,
            "passed": self.passed(),
            "problems": self.problems,
        })
    }
}

#[derive(Clone, Debug)]
struct DockerCommandCheck {
    args: Vec<String>,
    exit_code: i32,
    stdout_head: String,
    stderr: String,
    passed: bool,
}

#[derive(Clone, Debug)]
struct DockerImageReport {
    image: String,
    commands: Vec<DockerCommandCheck>,
    passed: bool,
}

impl DockerImageReport {
    fn to_json(&self) -> Value {
        json!({
            "image": self.image,
            "passed": self.passed,
            "commands": self.commands.iter().map(|cmd| json!({
                "args": cmd.args,
                "exitCode": cmd.exit_code,
                "stdoutHead": cmd.stdout_head,
                "stderr": cmd.stderr,
                "passed": cmd.passed,
            })).collect::<Vec<_>>(),
        })
    }
}

fn print_usage() {
    println!(
        "\
Usage: tofu-xtask [--root DIR] build-musl [OPTIONS]

Build and statically verify portable Linux musl binaries (zero GLIBC / PT_INTERP / PT_DYNAMIC).

Options:
  --target TRIPLE          Rust musl target triple (default: {DEFAULT_MUSL_TARGET})
  --profile release|dist   Cargo profile (default: release; use `dist` for thin LTO)
  --dist                   Shorthand for --profile dist
  --bin NAME               Binary to build/verify (repeatable; default: tofu)
                           Supported: tofu, tofu-server, tofu-db, tofu-sql-authority,
                           tofu-overleaf-mcp, tofu-node, tofu-fabric
                           (Multicall aliases: tofu-manager -> tofu; tofu-engine,
                           tofu-mcp-host, tofu-project-cli -> tofu-server)
  --all                    Build/verify all 7 supported workspace binaries
  --verify-only            Skip `cargo build` and audit existing target output(s)
  --path FILE              Audit a specific ELF binary file directly (implies --verify-only)
  --docker-verify          Execute the verified `tofu` binary inside real Docker containers
  --docker-images CSV      Comma-separated Docker images (default: alpine:latest,ubuntu:20.04,ubuntu:22.04)
  --sg-docker              Force wrapping docker commands with `sg docker -c ...`
  --online                 Allow Cargo network resolution (default: --offline)
  --json                   Emit structured machine-readable JSON verdict
  -h, --help               Show this help"
    );
}

fn parse_args(args: &[String]) -> Result<BuildMuslOptions, String> {
    let mut opts = BuildMuslOptions::default();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        let next = |idx: usize, flag: &str| -> Result<String, String> {
            args.get(idx + 1)
                .cloned()
                .ok_or_else(|| format!("build-musl: {flag} requires a value"))
        };
        match arg {
            "-h" | "--help" => {
                opts.help = true;
                return Ok(opts);
            }
            "--target" => {
                opts.target = next(i, "--target")?;
                i += 2;
            }
            "--profile" => {
                let p = next(i, "--profile")?;
                if !matches!(p.as_str(), "release" | "dist") {
                    return Err(format!(
                        "build-musl: unsupported --profile {p:?} (expected release or dist)"
                    ));
                }
                opts.profile = p;
                i += 2;
            }
            "--dist" => {
                opts.profile = "dist".to_owned();
                i += 1;
            }
            "--bin" => {
                let name = next(i, "--bin")?;
                if find_supported_binary(&name).is_none() {
                    return Err(format!(
                        "build-musl: unknown --bin {name:?} (expected one of: {})",
                        SUPPORTED_BINARIES
                            .iter()
                            .map(|b| b.bin)
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
                opts.bins.push(name);
                i += 2;
            }
            "--all" => {
                opts.bins = SUPPORTED_BINARIES
                    .iter()
                    .map(|b| b.bin.to_owned())
                    .collect();
                i += 1;
            }
            "--verify-only" => {
                opts.verify_only = true;
                i += 1;
            }
            "--path" => {
                opts.explicit_path = Some(PathBuf::from(next(i, "--path")?));
                opts.verify_only = true;
                i += 2;
            }
            "--docker-verify" => {
                opts.docker_verify = true;
                i += 1;
            }
            "--docker-images" => {
                let raw = next(i, "--docker-images")?;
                let parsed: Vec<String> = raw
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
                if parsed.is_empty() {
                    return Err("build-musl: --docker-images cannot be empty".into());
                }
                opts.docker_images = parsed;
                i += 2;
            }
            "--sg-docker" => {
                opts.force_sg_docker = true;
                i += 1;
            }
            "--offline" => {
                opts.offline = true;
                i += 1;
            }
            "--online" => {
                opts.offline = false;
                i += 1;
            }
            "--json" => {
                opts.json = true;
                i += 1;
            }
            other => return Err(format!("build-musl: unknown argument {other:?}")),
        }
    }
    if !opts.target.contains("musl") {
        return Err(format!(
            "build-musl: --target {:?} must be a musl target triple (e.g. {DEFAULT_MUSL_TARGET})",
            opts.target
        ));
    }
    if opts.bins.is_empty() {
        opts.bins.push("tofu".to_owned());
    } else {
        // Deduplicate while preserving order.
        let mut seen = BTreeSet::new();
        opts.bins.retain(|b| seen.insert(b.clone()));
    }
    Ok(opts)
}

fn find_supported_binary(bin: &str) -> Option<TargetBinary> {
    SUPPORTED_BINARIES.iter().copied().find(|b| b.bin == bin)
}

pub fn run(args: &[String], root: &Path) -> Result<ExitCode, String> {
    let opts = parse_args(args)?;
    if opts.help {
        print_usage();
        return Ok(ExitCode::SUCCESS);
    }

    let cc_tool = if opts.verify_only {
        None
    } else {
        ensure_rustup_target_installed(&opts.target)?;
        let cc = resolve_musl_cc(&opts.target)?;
        run_cargo_musl_build(root, &opts, &cc)?;
        Some(cc)
    };

    let target_dir = resolve_target_dir(root);
    let mut audits = Vec::new();
    if let Some(explicit) = &opts.explicit_path {
        let bin_name = explicit
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("binary")
            .to_owned();
        audits.push(audit_static_elf(&bin_name, explicit, &opts.target)?);
    } else {
        for bin in &opts.bins {
            let bin_path = target_dir.join(&opts.target).join(&opts.profile).join(bin);
            audits.push(audit_static_elf(bin, &bin_path, &opts.target)?);
        }
    }

    let mut docker_reports = Vec::new();
    if opts.docker_verify {
        let cli_bin_path = if let Some(explicit) = &opts.explicit_path {
            explicit.clone()
        } else {
            audits
                .iter()
                .find(|a| a.bin == "tofu")
                .map(|a| a.path.clone())
                .ok_or_else(|| {
                    "build-musl: --docker-verify requires the `tofu` binary (pass --bin tofu or --path FILE)".to_owned()
                })?
        };
        docker_reports =
            verify_in_docker(&cli_bin_path, &opts.docker_images, opts.force_sg_docker)?;
    }

    let all_elf_passed = audits.iter().all(ElfAuditReport::passed);
    let all_docker_passed = docker_reports.iter().all(|r| r.passed);
    let passed = all_elf_passed && all_docker_passed;

    if opts.json {
        let doc = json!({
            "verdict": if passed { "pass" } else { "fail" },
            "target": opts.target,
            "profile": opts.profile,
            "cc": cc_tool,
            "rustflags": REQUIRED_RUSTFLAGS,
            "verifyOnly": opts.verify_only,
            "binaries": audits.iter().map(ElfAuditReport::to_json).collect::<Vec<_>>(),
            "docker": docker_reports.iter().map(DockerImageReport::to_json).collect::<Vec<_>>(),
        });
        let text = serde_json::to_string_pretty(&doc)
            .map_err(|err| format!("build-musl: failed serializing JSON: {err}"))?;
        println!("{text}");
    } else {
        for audit in &audits {
            let mib = audit.size_bytes as f64 / (1024.0 * 1024.0);
            println!(
                "== {} ({})  size={} ({:.2} MiB)  sha256={}",
                audit.bin,
                audit.path.display(),
                audit.size_bytes,
                mib,
                audit.sha256
            );
            if let Some(desc) = &audit.file_description {
                println!("  file: {desc}");
            }
            println!(
                "  elf: class={} type={} machine={} loads={} pt_interp={} pt_dynamic={}",
                audit.elf_class.as_deref().unwrap_or("unknown"),
                audit.elf_type.as_deref().unwrap_or("unknown"),
                audit.elf_machine.as_deref().unwrap_or("unknown"),
                audit.load_segment_count,
                audit.has_pt_interp,
                audit.has_pt_dynamic,
            );
            println!("  ldd: {}", audit.ldd_verdict);
            println!(
                "  needed: {}",
                if audit.needed_libs.is_empty() {
                    "(none)".to_owned()
                } else {
                    audit.needed_libs.join(", ")
                }
            );
            println!(
                "  glibc_versions: {}",
                if audit.glibc_versions.is_empty() {
                    "(none)".to_owned()
                } else {
                    audit.glibc_versions.join(", ")
                }
            );
            if audit.passed() {
                println!("  PASS static musl ELF verified");
            } else {
                for problem in &audit.problems {
                    println!("  FAIL {problem}");
                }
            }
        }
        for report in &docker_reports {
            println!(
                "== docker {} [{}]",
                report.image,
                if report.passed { "PASS" } else { "FAIL" }
            );
            for cmd in &report.commands {
                println!(
                    "  tofu {} -> exit={} stderr_bytes={} stdout={:?}",
                    cmd.args.join(" "),
                    cmd.exit_code,
                    cmd.stderr.len(),
                    cmd.stdout_head
                );
                if !cmd.stderr.is_empty() {
                    println!("    stderr: {}", cmd.stderr.trim());
                }
            }
        }
        println!(
            "{}",
            if passed {
                "PASS build-musl"
            } else {
                "FAIL build-musl"
            }
        );
    }

    Ok(if passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn resolve_target_dir(root: &Path) -> PathBuf {
    match env::var_os("CARGO_TARGET_DIR").filter(|v| !v.is_empty()) {
        Some(dir) => {
            let path = PathBuf::from(dir);
            if path.is_absolute() {
                path
            } else {
                root.join(path)
            }
        }
        None => root.join("target"),
    }
}

fn target_env_key(target: &str) -> String {
    target.replace('-', "_")
}

fn find_in_path(tool: &str) -> Option<PathBuf> {
    let candidate = Path::new(tool);
    if candidate.components().count() > 1 {
        return candidate.is_file().then(|| candidate.to_path_buf());
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let full = dir.join(tool);
        if full.is_file() {
            return Some(full);
        }
    }
    None
}

fn ensure_rustup_target_installed(target: &str) -> Result<(), String> {
    let Ok(output) = Command::new("rustup")
        .args(["target", "list", "--installed"])
        .stdin(Stdio::null())
        .output()
    else {
        return Ok(());
    };
    if !output.status.success() {
        return Ok(());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    if stdout.lines().any(|line| line.trim() == target) {
        return Ok(());
    }
    Err(format!(
        "build-musl: Rust target `{target}` is not installed. Run: rustup target add {target}"
    ))
}

fn resolve_musl_cc(target: &str) -> Result<String, String> {
    let env_name = format!("CC_{}", target_env_key(target));
    if let Ok(explicit) = env::var(&env_name) {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            if find_in_path(trimmed).is_some() {
                return Ok(trimmed.to_owned());
            }
            return Err(format!(
                "build-musl: {env_name}={trimmed:?} was set but could not be found in PATH"
            ));
        }
    }
    let candidates: &[&str] = if target.starts_with("aarch64-") {
        &["aarch64-linux-musl-gcc", "musl-gcc"]
    } else {
        &["musl-gcc", "x86_64-linux-musl-gcc"]
    };
    for candidate in candidates {
        if find_in_path(candidate).is_some() {
            return Ok((*candidate).to_owned());
        }
    }
    Err(format!(
        "build-musl: no musl C compiler found for `{target}` (tried {}). Install `musl-tools` or set {env_name}",
        candidates.join(", ")
    ))
}

fn run_cargo_musl_build(root: &Path, opts: &BuildMuslOptions, cc: &str) -> Result<(), String> {
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let mut cmd = Command::new(&cargo);
    cmd.current_dir(root).arg("build").arg("--locked");
    if opts.offline {
        cmd.arg("--offline");
    }
    cmd.arg("--profile")
        .arg(&opts.profile)
        .arg("--target")
        .arg(&opts.target);
    for bin_name in &opts.bins {
        let spec = find_supported_binary(bin_name)
            .ok_or_else(|| format!("build-musl: unsupported binary {bin_name:?}"))?;
        cmd.arg("-p").arg(spec.package).arg("--bin").arg(spec.bin);
    }

    let cc_key = format!("CC_{}", target_env_key(&opts.target));
    let rustflags_key = format!(
        "CARGO_TARGET_{}_RUSTFLAGS",
        target_env_key(&opts.target).to_ascii_uppercase()
    );
    let merged_rustflags = match env::var(&rustflags_key) {
        Ok(existing) if !existing.trim().is_empty() => {
            let mut out = existing.trim().to_owned();
            for token in ["target-feature=+crt-static", "relocation-model=static"] {
                if !out.contains(token) {
                    out.push_str(" -C ");
                    out.push_str(token);
                }
            }
            out
        }
        _ => REQUIRED_RUSTFLAGS.to_owned(),
    };

    // Match `scripts/build_release_binaries.sh`: disable incremental release
    // sessions so emitted static artifacts bind cleanly to the current tree.
    cmd.env("CARGO_INCREMENTAL", "0")
        .env(&cc_key, cc)
        .env(&rustflags_key, merged_rustflags);

    if opts.json {
        // Keep stdout clean for structured JSON output.
        cmd.stdout(Stdio::null()).stderr(Stdio::inherit());
    }
    let status = cmd
        .status()
        .map_err(|err| format!("build-musl: failed spawning `{cargo}`: {err}"))?;
    if !status.success() {
        return Err(format!(
            "build-musl: `cargo build --target {} --profile {}` failed with {status}",
            opts.target, opts.profile
        ));
    }
    Ok(())
}

fn run_readelf(path: &Path, flag: &str) -> Result<String, String> {
    let output = Command::new("readelf")
        .arg(flag)
        .arg(path)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .map_err(|err| format!("build-musl: running `readelf {flag}` failed: {err}"))?;
    if !output.status.success() {
        return Err(format!(
            "build-musl: `readelf {flag} {}` failed ({}): {}",
            path.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn audit_static_elf(bin: &str, path: &Path, target: &str) -> Result<ElfAuditReport, String> {
    if !path.is_file() {
        return Err(format!(
            "build-musl: expected binary not found at {}",
            path.display()
        ));
    }
    let bytes =
        fs::read(path).map_err(|err| format!("build-musl: reading {}: {err}", path.display()))?;
    let size_bytes = bytes.len() as u64;
    let sha256 = sha256_hex(&bytes);

    let views = ReadelfViews {
        header: run_readelf(path, "-hW")?,
        segments: run_readelf(path, "-lW")?,
        dynamic: run_readelf(path, "-dW")?,
        versions: run_readelf(path, "-VW")?,
    };

    let ldd_output = Command::new("ldd")
        .arg(path)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .ok()
        .map(|out| {
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            combined.trim().to_owned()
        });

    let file_description = Command::new("file")
        .arg("-b")
        .arg(path)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned());

    Ok(evaluate_static_elf_views(
        bin,
        path,
        target,
        size_bytes,
        sha256,
        &views,
        ldd_output.as_deref(),
        file_description,
    ))
}

#[allow(clippy::too_many_arguments)]
fn evaluate_static_elf_views(
    bin: &str,
    path: &Path,
    target: &str,
    size_bytes: u64,
    sha256: String,
    views: &ReadelfViews,
    ldd_output: Option<&str>,
    file_description: Option<String>,
) -> ElfAuditReport {
    let elf_class = read_header_field(&views.header, "Class");
    let elf_data = read_header_field(&views.header, "Data");
    let elf_type = read_header_field(&views.header, "Type");
    let elf_machine = read_header_field(&views.header, "Machine");

    let load_segment_count = count_segments(&views.segments, "LOAD");
    let has_pt_interp = has_segment(&views.segments, "INTERP");
    let has_pt_dynamic = has_segment(&views.segments, "DYNAMIC");
    let needed_libs = parse_needed(&views.dynamic);
    let glibc_versions = parse_glibc_versions(&views.versions);

    let mut problems = Vec::new();
    if elf_class.as_deref() != Some("ELF64") {
        problems.push(format!("ELF Class is {:?}, expected \"ELF64\"", elf_class));
    }
    if elf_data.as_deref() != Some("2's complement, little endian") {
        problems.push(format!(
            "ELF Data is {:?}, expected little-endian",
            elf_data
        ));
    }
    let expected_machine = expected_elf_machine(target);
    if elf_machine.as_deref() != Some(expected_machine) {
        problems.push(format!(
            "ELF Machine is {:?}, expected {expected_machine:?} for {target}",
            elf_machine
        ));
    }
    if !elf_type.as_deref().is_some_and(|t| t.starts_with("EXEC")) {
        problems.push(format!(
            "ELF Type is {:?}, expected static EXEC (build with `-C target-feature=+crt-static -C relocation-model=static`)",
            elf_type
        ));
    }
    if load_segment_count == 0 {
        problems.push("ELF contains no LOAD segment".to_owned());
    }
    if has_pt_interp {
        problems.push("ELF carries a PT_INTERP dynamic loader segment".to_owned());
    }
    if has_pt_dynamic {
        problems.push("ELF carries a PT_DYNAMIC segment".to_owned());
    }
    if !needed_libs.is_empty() {
        problems.push(format!(
            "ELF declares dynamic NEEDED libraries: {}",
            needed_libs.join(", ")
        ));
    }
    if !glibc_versions.is_empty() {
        problems.push(format!(
            "ELF references GLIBC symbol versions: {}",
            glibc_versions.join(", ")
        ));
    }

    let ldd_verdict = match ldd_output {
        Some(raw) => {
            if is_ldd_static_output(raw) {
                raw.lines().next().unwrap_or(raw).trim().to_owned()
            } else {
                problems.push(format!("ldd reports dynamic linkage: {raw}"));
                raw.to_owned()
            }
        }
        None => "ldd unavailable (verified via readelf)".to_owned(),
    };

    if let Some(ref desc) = file_description {
        if desc.to_ascii_lowercase().contains("dynamically linked") {
            problems.push(format!("`file` reports dynamically linked binary: {desc}"));
        }
    }

    ElfAuditReport {
        bin: bin.to_owned(),
        path: path.to_path_buf(),
        target: target.to_owned(),
        size_bytes,
        sha256,
        elf_class,
        elf_type,
        elf_machine,
        load_segment_count,
        has_pt_interp,
        has_pt_dynamic,
        needed_libs,
        glibc_versions,
        ldd_verdict,
        file_description,
        problems,
    }
}

fn expected_elf_machine(target: &str) -> &'static str {
    if target.starts_with("aarch64-") {
        "AArch64"
    } else {
        "Advanced Micro Devices X86-64"
    }
}

fn read_header_field(header: &str, field: &str) -> Option<String> {
    header.lines().find_map(|line| {
        let rest = line.trim_start().strip_prefix(field)?;
        let rest = rest.strip_prefix(':')?;
        Some(rest.trim().to_owned())
    })
}

fn count_segments(segments: &str, kind: &str) -> usize {
    segments
        .lines()
        .filter(|line| {
            line.trim_start()
                .strip_prefix(kind)
                .is_some_and(|rest| rest.chars().next().is_some_and(char::is_whitespace))
        })
        .count()
}

fn has_segment(segments: &str, kind: &str) -> bool {
    count_segments(segments, kind) > 0
}

fn parse_needed(dynamic_view: &str) -> Vec<String> {
    const TAG: &str = "(NEEDED)";
    const PREFIX: &str = "Shared library: [";
    let mut libs = Vec::new();
    for line in dynamic_view.lines() {
        if let Some(idx) = line.find(TAG) {
            let after_tag = line[idx + TAG.len()..].trim_start();
            if let Some(after_prefix) = after_tag.strip_prefix(PREFIX) {
                if let Some(end) = after_prefix.find(']') {
                    if end > 0 {
                        libs.push(after_prefix[..end].to_owned());
                    }
                }
            }
        }
    }
    libs
}

fn parse_glibc_versions(versions_view: &str) -> Vec<String> {
    let mut found = BTreeSet::new();
    for token in
        versions_view.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.')))
    {
        if token.starts_with("GLIBC_") {
            found.insert(token.to_owned());
        }
    }
    found.into_iter().collect()
}

fn is_ldd_static_output(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    (lower.contains("not a dynamic executable") || lower.contains("statically linked"))
        && !lower.contains("=>")
        && !lower.contains("libc.so")
}

fn docker_probe_succeeded(output: &std::process::Output) -> bool {
    output.status.success() && !String::from_utf8_lossy(&output.stdout).trim().is_empty()
}

fn detect_use_sg_docker(force: bool) -> Result<bool, String> {
    if force {
        return Ok(true);
    }
    let direct = Command::new("docker")
        .args(["info", "--format", "{{.ServerVersion}}"])
        .stdin(Stdio::null())
        .output();
    if direct.as_ref().is_ok_and(docker_probe_succeeded) {
        return Ok(false);
    }
    let sg = Command::new("sg")
        .args(["docker", "-c", "docker info --format '{{.ServerVersion}}'"])
        .stdin(Stdio::null())
        .output();
    if sg.as_ref().is_ok_and(docker_probe_succeeded) {
        return Ok(true);
    }
    Err("build-musl: neither `docker` nor `sg docker` can reach the Docker daemon".to_owned())
}

fn sh_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
}

fn run_docker_command(
    use_sg: bool,
    docker_args: &[String],
) -> Result<std::process::Output, String> {
    if use_sg {
        let joined = std::iter::once("docker".to_owned())
            .chain(docker_args.iter().cloned())
            .map(|part| sh_quote(&part))
            .collect::<Vec<_>>()
            .join(" ");
        Command::new("sg")
            .args(["docker", "-c", &joined])
            .stdin(Stdio::null())
            .output()
            .map_err(|err| format!("build-musl: running `sg docker` failed: {err}"))
    } else {
        Command::new("docker")
            .args(docker_args)
            .stdin(Stdio::null())
            .output()
            .map_err(|err| format!("build-musl: running `docker` failed: {err}"))
    }
}

fn verify_in_docker(
    binary_path: &Path,
    images: &[String],
    force_sg: bool,
) -> Result<Vec<DockerImageReport>, String> {
    let canonical = binary_path.canonicalize().map_err(|err| {
        format!(
            "build-musl: cannot canonicalize {}: {err}",
            binary_path.display()
        )
    })?;
    let use_sg = detect_use_sg_docker(force_sg)?;
    let mount = format!("{}:/usr/local/bin/tofu:ro", canonical.display());
    let probes: &[&[&str]] = &[&["--version"], &["--help"], &["doctor", "--help"]];

    let mut reports = Vec::new();
    for image in images {
        let mut commands = Vec::new();
        for probe in probes {
            let mut docker_args = vec![
                "run".to_owned(),
                "--rm".to_owned(),
                "--network".to_owned(),
                "none".to_owned(),
                "-v".to_owned(),
                mount.clone(),
                image.clone(),
                "/usr/local/bin/tofu".to_owned(),
            ];
            docker_args.extend(probe.iter().map(|s| (*s).to_owned()));
            let output = run_docker_command(use_sg, &docker_args)?;
            let exit_code = output.status.code().unwrap_or(-1);
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            let stdout_head = stdout.lines().next().unwrap_or("").trim().to_owned();
            let passed = exit_code == 0 && stderr.trim().is_empty() && !stdout_head.is_empty();
            commands.push(DockerCommandCheck {
                args: probe.iter().map(|s| (*s).to_owned()).collect(),
                exit_code,
                stdout_head,
                stderr,
                passed,
            });
        }
        let image_passed = commands.iter().all(|c| c.passed);
        reports.push(DockerImageReport {
            image: image.clone(),
            commands,
            passed: image_passed,
        });
    }
    Ok(reports)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn static_musl_views() -> ReadelfViews {
        ReadelfViews {
            header: concat!(
                "ELF Header:\n",
                "  Class:                             ELF64\n",
                "  Data:                              2's complement, little endian\n",
                "  Type:                              EXEC (Executable file)\n",
                "  Machine:                           Advanced Micro Devices X86-64\n",
            )
            .to_owned(),
            segments: concat!(
                "Program Headers:\n",
                "  Type           Offset   VirtAddr           PhysAddr           FileSiz  MemSiz   Flg Align\n",
                "  LOAD           0x000000 0x0000000000400000 0x0000000000400000 0x0005f0 0x0005f0 R   0x1000\n",
                "  LOAD           0x001000 0x0000000000401000 0x0000000000401000 0x200000 0x200000 R E 0x1000\n",
            )
            .to_owned(),
            dynamic: "\nThere is no dynamic section in this file.\n".to_owned(),
            versions: "\nNo version information found in this file.\n".to_owned(),
        }
    }

    fn dynamic_glibc_views() -> ReadelfViews {
        ReadelfViews {
            header: concat!(
                "ELF Header:\n",
                "  Class:                             ELF64\n",
                "  Data:                              2's complement, little endian\n",
                "  Type:                              DYN (Position-Independent Executable file)\n",
                "  Machine:                           Advanced Micro Devices X86-64\n",
            )
            .to_owned(),
            segments: concat!(
                "Program Headers:\n",
                "  INTERP         0x000318 0x0000000000000318 0x0000000000000318 0x00001c 0x00001c R   0x1\n",
                "      [Requesting program interpreter: /lib64/ld-linux-x86-64.so.2]\n",
                "  LOAD           0x000000 0x0000000000000000 0x0000000000000000 0x100000 0x100000 R E 0x1000\n",
                "  DYNAMIC        0x100000 0x0000000000100000 0x0000000000100000 0x000200 0x000200 RW  0x8\n",
            )
            .to_owned(),
            dynamic: concat!(
                "  0x0000000000000001 (NEEDED)             Shared library: [libgcc_s.so.1]\n",
                "  0x0000000000000001 (NEEDED)             Shared library: [libc.so.6]\n",
            )
            .to_owned(),
            versions: concat!(
                "  0x0210:   Name: GLIBC_2.34  Flags: none  Version: 2\n",
                "  0x0220:   Name: GLIBC_2.39  Flags: WEAK  Version: 21\n",
            )
            .to_owned(),
        }
    }

    #[test]
    fn accepts_clean_static_musl_elf_and_rejects_glibc_dynamic_elf() {
        let pass = evaluate_static_elf_views(
            "tofu",
            Path::new("target/x86_64-unknown-linux-musl/release/tofu"),
            DEFAULT_MUSL_TARGET,
            60_000_000,
            "deadbeef".to_owned(),
            &static_musl_views(),
            Some("\tnot a dynamic executable"),
            Some(
                "ELF 64-bit LSB executable, x86-64, version 1 (SYSV), statically linked, stripped"
                    .to_owned(),
            ),
        );
        assert!(pass.passed(), "unexpected problems: {:?}", pass.problems);
        assert_eq!(pass.load_segment_count, 2);
        assert!(!pass.has_pt_interp);
        assert!(!pass.has_pt_dynamic);
        assert!(pass.needed_libs.is_empty());
        assert!(pass.glibc_versions.is_empty());

        let fail = evaluate_static_elf_views(
            "tofu",
            Path::new("target/release/tofu"),
            DEFAULT_MUSL_TARGET,
            67_000_000,
            "cafebabe".to_owned(),
            &dynamic_glibc_views(),
            Some("\tlibc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x00007f000000)"),
            Some("ELF 64-bit LSB pie executable, x86-64, dynamically linked".to_owned()),
        );
        assert!(!fail.passed());
        assert!(fail.has_pt_interp);
        assert!(fail.has_pt_dynamic);
        assert_eq!(fail.needed_libs, vec!["libgcc_s.so.1", "libc.so.6"]);
        assert_eq!(fail.glibc_versions, vec!["GLIBC_2.34", "GLIBC_2.39"]);
        assert!(fail.problems.iter().any(|p| p.contains("PT_INTERP")));
        assert!(fail.problems.iter().any(|p| p.contains("GLIBC_2.39")));
        assert!(fail.problems.iter().any(|p| p.contains("ldd")));
    }

    #[test]
    fn parse_args_validates_flags_profiles_and_targets() {
        let opts = parse_args(&[
            "--dist".into(),
            "--bin".into(),
            "tofu".into(),
            "--bin".into(),
            "tofu-server".into(),
            "--docker-verify".into(),
            "--docker-images".into(),
            "alpine:latest,ubuntu:20.04".into(),
            "--json".into(),
        ])
        .expect("valid args");
        assert_eq!(opts.profile, "dist");
        assert_eq!(opts.bins, vec!["tofu", "tofu-server"]);
        assert!(opts.docker_verify);
        assert_eq!(opts.docker_images, vec!["alpine:latest", "ubuntu:20.04"]);
        assert!(opts.json);

        let err = parse_args(&["--target".into(), "x86_64-unknown-linux-gnu".into()])
            .expect_err("gnu target must fail");
        assert!(err.contains("musl"), "{err}");

        let err_bin =
            parse_args(&["--bin".into(), "nonexistent".into()]).expect_err("unknown bin must fail");
        assert!(err_bin.contains("unknown --bin"), "{err_bin}");

        let fabric_opts = parse_args(&["--bin".into(), "tofu-fabric".into()])
            .expect("tofu-fabric must be supported");
        assert_eq!(fabric_opts.bins, vec!["tofu-fabric"]);
        assert_eq!(
            find_supported_binary("tofu-fabric"),
            Some(TargetBinary {
                bin: "tofu-fabric",
                package: "tofu-resource-fabric",
            })
        );

        let all_opts = parse_args(&["--all".into()]).expect("--all must parse");
        assert_eq!(all_opts.bins.len(), 7);
        assert!(all_opts.bins.iter().any(|b| b == "tofu-fabric"));
    }

    #[test]
    fn ldd_classifier_distinguishes_static_from_dynamic() {
        assert!(is_ldd_static_output("\tnot a dynamic executable\n"));
        assert!(is_ldd_static_output("\tstatically linked\n"));
        assert!(!is_ldd_static_output(
            "\tlibc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x0)\n"
        ));
    }
}
