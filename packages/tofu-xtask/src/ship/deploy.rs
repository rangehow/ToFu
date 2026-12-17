use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::test_behavior::load_workspace_graph;

use super::inspect::{
    build_frontend_bundle, git_changed_files_since, git_head, inspect_live,
    measure_frontend_bundle, run_smoke_gate, sha256_file, short_hash, TempDirDrop,
    DEFAULT_SERVER_PORT, DEFAULT_SUPERVISOR_PORT,
};
use super::planner::{compute_ship_plan, ProbeOutcome, ShipMode, ShipPlan, VerifyCmdOutcome};
use super::probe::{parse_probe_spec, run_probes, run_verify_cmds};
use super::publish::{
    build_and_activate_release, create_ship_scratch, measure_live_manifest_sha, poll_live_digest,
    prune_old_releases, prune_stale_frontend_assets, run_script_checked, ship_usage,
    ActivatedRelease,
};

pub(super) const SHIP_LOCK_REL_PATH: &str = "data/.ship.lock";

/// Cross-process exclusive advisory lock guarding the full `tofu-xtask ship`
/// lifecycle (from reading `HEAD` and live state through build, publish,
/// restart, verification, rollback, and receipt updates).
///
/// The lock file is intentionally never unlinked on drop so queued waiters
/// always contend on the same inode.
#[derive(Debug)]
pub(super) struct ShipLockGuard {
    file: File,
    path: PathBuf,
    started_at_unix: u64,
    checkout: String,
}

impl ShipLockGuard {
    #[cfg(test)]
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn acquire(root: &Path, head: Option<&str>) -> Result<Self, String> {
        let lock_path = root.join(SHIP_LOCK_REL_PATH);
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create ship lock dir {}: {e}", parent.display()))?;
        }
        if let Ok(meta) = fs::symlink_metadata(&lock_path) {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(format!(
                    "ship lock {} is not a regular file",
                    lock_path.display()
                ));
            }
        }
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&lock_path)
            .map_err(|e| format!("open ship lock {}: {e}", lock_path.display()))?;
        let meta = file
            .metadata()
            .map_err(|e| format!("stat ship lock {}: {e}", lock_path.display()))?;
        if !meta.is_file() {
            return Err(format!(
                "ship lock {} is not a regular file",
                lock_path.display()
            ));
        }

        let contended = loop {
            #[allow(clippy::incompatible_msrv)]
            match file.try_lock() {
                Ok(()) => break false,
                Err(TryLockError::WouldBlock) => break true,
                Err(TryLockError::Error(err)) if err.kind() == io::ErrorKind::Interrupted => {
                    continue;
                }
                Err(TryLockError::Error(err)) => {
                    return Err(format!("lock {}: {err}", lock_path.display()));
                }
            }
        };

        if contended {
            let holder = read_lock_holder_summary(&mut file);
            eprintln!("[ship] waiting for exclusive lock {SHIP_LOCK_REL_PATH} held by {holder}");
            loop {
                #[allow(clippy::incompatible_msrv)]
                match file.lock() {
                    Ok(()) => break,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => return Err(format!("lock {}: {err}", lock_path.display())),
                }
            }
        }

        let started_at_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let checkout = fs::canonicalize(root)
            .unwrap_or_else(|_| root.to_path_buf())
            .to_string_lossy()
            .into_owned();
        let mut guard = Self {
            file,
            path: lock_path,
            started_at_unix,
            checkout,
        };
        if let Err(err) = guard.write_metadata(head.unwrap_or("")) {
            eprintln!("[ship] warning: failed to write {SHIP_LOCK_REL_PATH} metadata: {err}");
        }
        Ok(guard)
    }

    pub(super) fn record_head(&mut self, head: &str) -> Result<(), String> {
        self.write_metadata(head)
    }

    fn write_metadata(&mut self, head: &str) -> Result<(), String> {
        let doc = json!({
            "pid": std::process::id(),
            "startedAtUnix": self.started_at_unix,
            "head": head,
            "checkout": self.checkout,
        });
        let payload = format!("{doc}\n");
        self.file
            .set_len(0)
            .map_err(|e| format!("truncate {}: {e}", self.path.display()))?;
        self.file
            .seek(SeekFrom::Start(0))
            .map_err(|e| format!("seek {}: {e}", self.path.display()))?;
        self.file
            .write_all(payload.as_bytes())
            .map_err(|e| format!("write {}: {e}", self.path.display()))?;
        self.file
            .flush()
            .map_err(|e| format!("flush {}: {e}", self.path.display()))?;
        Ok(())
    }
}

impl Drop for ShipLockGuard {
    fn drop(&mut self) {
        #[allow(clippy::incompatible_msrv)]
        let _ = self.file.unlock();
    }
}

fn read_lock_holder_summary(file: &mut File) -> String {
    if file.seek(SeekFrom::Start(0)).is_err() {
        return "unknown holder".to_owned();
    }
    let mut raw = String::new();
    if file.read_to_string(&mut raw).is_err() {
        return "unknown holder".to_owned();
    }
    format_lock_holder_summary(&raw)
}

fn format_lock_holder_summary(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "unknown holder".to_owned();
    }
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) else {
        return "unknown holder (unparseable metadata)".to_owned();
    };
    let mut parts = Vec::new();
    if let Some(pid) = map.get("pid").and_then(Value::as_u64) {
        parts.push(format!("pid={pid}"));
    }
    if let Some(head) = map
        .get("head")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let short: String = head.chars().take(12).collect();
        parts.push(format!("head={short}"));
    }
    if let Some(started) = map.get("startedAtUnix").and_then(Value::as_u64) {
        parts.push(format!("startedAtUnix={started}"));
    }
    if let Some(checkout) = map
        .get("checkout")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        parts.push(format!("checkout={checkout}"));
    }
    if let Some(command) = map
        .get("command")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        parts.push(format!("command={command}"));
    }
    if parts.is_empty() {
        "unknown holder".to_owned()
    } else {
        parts.join(" ")
    }
}

pub(super) fn acquire_ship_lock_if_needed(
    root: &Path,
    plan_only: bool,
    head: Option<&str>,
) -> Result<Option<ShipLockGuard>, String> {
    if plan_only {
        return Ok(None);
    }
    ShipLockGuard::acquire(root, head).map(Some)
}

pub(crate) fn run_ship(args: &[String], root: &Path) -> Result<ExitCode, String> {
    let mut plan_only = false;
    let mut force_full = false;
    let mut force_frontend_only = false;
    let mut skip_frontend = false;
    let mut no_rollback = false;
    let mut json_output = false;
    let mut probes = Vec::new();
    let mut verify_cmds = Vec::new();
    let mut port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_SERVER_PORT);
    let mut supervisor_port: u16 = std::env::var("TOFU_SUPERVISOR_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_SUPERVISOR_PORT);

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!("{}", ship_usage());
                return Ok(ExitCode::SUCCESS);
            }
            "--plan" => {
                plan_only = true;
                i += 1;
            }
            "--full" => {
                force_full = true;
                i += 1;
            }
            "--frontend-only" => {
                force_frontend_only = true;
                i += 1;
            }
            "--skip-frontend" => {
                skip_frontend = true;
                i += 1;
            }
            "--no-rollback" => {
                no_rollback = true;
                i += 1;
            }
            "--json" => {
                json_output = true;
                i += 1;
            }
            "--probe" => {
                let raw = args.get(i + 1).ok_or("--probe requires a spec")?;
                probes.push(parse_probe_spec(raw)?);
                i += 2;
            }
            "--verify-cmd" => {
                let cmd = args.get(i + 1).ok_or("--verify-cmd requires a command")?;
                verify_cmds.push(cmd.clone());
                i += 2;
            }
            "--port" => {
                let v = args.get(i + 1).ok_or("--port requires a number")?;
                port = v.parse().map_err(|_| format!("invalid --port '{v}'"))?;
                i += 2;
            }
            "--supervisor-port" => {
                let v = args
                    .get(i + 1)
                    .ok_or("--supervisor-port requires a number")?;
                supervisor_port = v
                    .parse()
                    .map_err(|_| format!("invalid --supervisor-port '{v}'"))?;
                i += 2;
            }
            other => return Err(format!("unknown ship argument: {other}")),
        }
    }

    let server_url = format!("http://127.0.0.1:{port}");
    let supervisor_url = format!("http://127.0.0.1:{supervisor_port}");
    let total_started = Instant::now();

    // Serialize mutating ships before reading HEAD, inspecting live state, or
    // planning so queued callers observe the freshly deployed state. Dry-run
    // `--plan` skips the lock and remains non-blocking.
    let mut ship_lock = acquire_ship_lock_if_needed(root, plan_only, None)?;

    let head_at_start = git_head(root)?;
    if let Some(guard) = ship_lock.as_mut() {
        if let Err(err) = guard.record_head(&head_at_start) {
            eprintln!("[ship] warning: failed to update {SHIP_LOCK_REL_PATH} metadata: {err}");
        }
    }
    let live = inspect_live(root, &server_url, &supervisor_url);
    let graph = load_workspace_graph(root)?;
    let changed_files = git_changed_files_since(root, live.running_revision.as_deref());
    let plan = compute_ship_plan(
        &graph,
        &changed_files,
        &live,
        force_full,
        force_frontend_only,
        skip_frontend,
    );

    if plan_only {
        let doc = json!({
            "mode": plan.mode.as_str(),
            "head": head_at_start,
            "runningRevision": live.running_revision,
            "serverUp": live.server_up,
            "managerUp": live.manager_up,
            "releaseSlotVerified": live.release_slot_verified,
            "liveFrontendDegraded": live.live_frontend_degraded,
            "hasTofuDb": live.has_tofu_db,
            "tofuDbSha256": live.tofu_db_sha,
            "multicallEngine": plan.build.uses_multicall_engine(),
            "build": plan.build.built_roles(),
            "reuse": plan.build.reused_roles(),
            "activateManager": plan.activate_manager,
            "changedFilesCount": plan.changed_files.len(),
            "reasons": plan.reasons,
        });
        if json_output {
            println!(
                "{}",
                serde_json::to_string_pretty(&doc).unwrap_or_else(|_| doc.to_string())
            );
        } else {
            println!("Ship plan: mode={}", plan.mode.as_str());
            println!(
                "  HEAD={}  running={}",
                short_hash(&head_at_start),
                live.running_revision
                    .as_deref()
                    .map(short_hash)
                    .unwrap_or("(unknown)")
            );
            println!("  Build:   [{}]", plan.build.built_roles().join(", "));
            println!("  Reuse:   [{}]", plan.build.reused_roles().join(", "));
            for r in &plan.reasons {
                println!("  Reason:  {r}");
            }
        }
        return Ok(ExitCode::SUCCESS);
    }

    let scratch = create_ship_scratch(root)?;
    let _scratch_cleanup = TempDirDrop(scratch.clone());

    let receipt_script = root.join("scripts/deploy_receipt.sh");
    let release_script = root.join("scripts/release_server.sh");
    let restart_script = root.join("scripts/supervisor_restart.sh");
    let manager_script = root.join("scripts/manager_activation.sh");

    let rust_build_ms = 0u64;
    let mut fe_build_ms = 0u64;

    match plan.mode {
        ShipMode::NoOp => {
            let probe_results = run_probes(&server_url, &probes);
            let cmd_results = run_verify_cmds(root, &server_url, port, "ship:no-op", &verify_cmds);
            let ok = probe_results.iter().all(|p| p.ok) && cmd_results.iter().all(|c| c.ok);
            emit_ship_verdict(
                json_output,
                ok,
                if ok { "verified" } else { "failed" },
                &plan,
                &head_at_start,
                &server_url,
                live.running_binary_sha.as_deref().unwrap_or(""),
                live.running_tofu_db_sha.as_deref().unwrap_or(""),
                "",
                0,
                "",
                true,
                "",
                &probe_results,
                &cmd_results,
                rust_build_ms,
                fe_build_ms,
                total_started.elapsed().as_millis() as u64,
                None,
            );
            return Ok(if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            });
        }

        ShipMode::FrontendOnly => {
            if plan.build.frontend {
                fe_build_ms = build_frontend_bundle(root, &scratch, json_output)?;
            }
            let fe_info = measure_frontend_bundle(root)?;
            let manifest_sha = fe_info
                .get("manifestSha256")
                .and_then(Value::as_str)
                .ok_or("missing manifestSha256")?
                .to_owned();
            let live_manifest_sha = measure_live_manifest_sha(&server_url)?;
            if live_manifest_sha != manifest_sha {
                return Err(format!(
                    "frontend-bundle-mismatch: live manifest {} != built {}",
                    short_hash(&live_manifest_sha),
                    short_hash(&manifest_sha)
                ));
            }
            let (smoke_ok, _smoke_rc, _smoke_ms, smoke_tail) =
                run_smoke_gate(root, &server_url, Some(&manifest_sha), &scratch);
            if !smoke_ok {
                return Err(format!(
                    "smoke_server.sh failed after frontend refresh:\n{smoke_tail}"
                ));
            }
            if let Ok(slot_dir) = fs::canonicalize(root.join("data/releases/current")) {
                if slot_dir.join("deploy-receipt.json").is_file() {
                    let fe_json = fe_info.to_string();
                    let _ = run_script_checked(
                        root,
                        &receipt_script,
                        &[
                            "frontend".to_owned(),
                            "--release-dir".to_owned(),
                            slot_dir.to_string_lossy().into_owned(),
                            "--live-frontend-manifest-sha".to_owned(),
                            manifest_sha.clone(),
                            "--detail".to_owned(),
                            format!(
                                "tofu-xtask ship zero-downtime frontend refresh ({}); smoke passed",
                                short_hash(&manifest_sha)
                            ),
                        ],
                        &[("DEPLOY_RECEIPT_FRONTEND", &fe_json)],
                        &scratch,
                    )?;
                }
            }
            let _ = prune_stale_frontend_assets(root);
            let probe_results = run_probes(&server_url, &probes);
            let cmd_results =
                run_verify_cmds(root, &server_url, port, "ship:frontend-only", &verify_cmds);
            let ok = probe_results.iter().all(|p| p.ok) && cmd_results.iter().all(|c| c.ok);
            emit_ship_verdict(
                json_output,
                ok,
                if ok { "verified" } else { "failed" },
                &plan,
                &head_at_start,
                &server_url,
                live.running_binary_sha.as_deref().unwrap_or(""),
                live.running_tofu_db_sha.as_deref().unwrap_or(""),
                &manifest_sha,
                0,
                "",
                true,
                "",
                &probe_results,
                &cmd_results,
                rust_build_ms,
                fe_build_ms,
                total_started.elapsed().as_millis() as u64,
                None,
            );
            return Ok(if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            });
        }

        ShipMode::ReverifyOnly => {
            let slot_dir = fs::canonicalize(root.join("data/releases/current"))
                .map_err(|e| format!("no current release slot to reverify: {e}"))?;
            let fe_info = measure_frontend_bundle(root)?;
            let manifest_sha = fe_info
                .get("manifestSha256")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            // If frontend on disk drifted cleanly while binaries stayed identical, attest it first.
            if live.live_frontend_degraded && !manifest_sha.is_empty() {
                let (smoke_ok, _, _, smoke_tail) =
                    run_smoke_gate(root, &server_url, Some(&manifest_sha), &scratch);
                if !smoke_ok {
                    return Err(format!(
                        "smoke failed before frontend attestation:\n{smoke_tail}"
                    ));
                }
                let fe_json = fe_info.to_string();
                let _ = run_script_checked(
                    root,
                    &receipt_script,
                    &[
                        "frontend".to_owned(),
                        "--release-dir".to_owned(),
                        slot_dir.to_string_lossy().into_owned(),
                        "--live-frontend-manifest-sha".to_owned(),
                        manifest_sha.clone(),
                    ],
                    &[("DEPLOY_RECEIPT_FRONTEND", &fe_json)],
                    &scratch,
                );
            }
            if !live.release_slot_verified {
                run_script_checked(
                    root,
                    &receipt_script,
                    &[
                        "reverify".to_owned(),
                        "--release-dir".to_owned(),
                        slot_dir.to_string_lossy().into_owned(),
                        "--server".to_owned(),
                        server_url.clone(),
                        "--supervisor".to_owned(),
                        supervisor_url.clone(),
                    ],
                    &[],
                    &scratch,
                )?;
            }
            let probe_results = run_probes(&server_url, &probes);
            let cmd_results =
                run_verify_cmds(root, &server_url, port, "ship:reverify-only", &verify_cmds);
            let ok = probe_results.iter().all(|p| p.ok) && cmd_results.iter().all(|c| c.ok);
            emit_ship_verdict(
                json_output,
                ok,
                if ok { "verified" } else { "failed" },
                &plan,
                &head_at_start,
                &server_url,
                live.running_binary_sha.as_deref().unwrap_or(""),
                live.running_tofu_db_sha.as_deref().unwrap_or(""),
                &manifest_sha,
                0,
                "",
                true,
                "",
                &probe_results,
                &cmd_results,
                rust_build_ms,
                fe_build_ms,
                total_started.elapsed().as_millis() as u64,
                Some(slot_dir.join("deploy-receipt.json")),
            );
            return Ok(if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            });
        }

        ShipMode::Incremental | ShipMode::Full => {}
    }

    let ActivatedRelease {
        release_dir,
        release_dir_s,
        prev_slot,
        expected_server_sha,
        tofu_db_sha,
        expected_manifest_sha,
        live_pid,
        live_boot_id,
        rust_build_ms,
        fe_build_ms,
    } = build_and_activate_release(
        root,
        &plan,
        &head_at_start,
        &server_url,
        &supervisor_url,
        &scratch,
        &receipt_script,
        &release_script,
        &restart_script,
        &manager_script,
        json_output,
    )?;

    // Post-restart live verification: manifest digest + smoke + probes + verify-cmds.
    let live_manifest_sha = measure_live_manifest_sha(&server_url)?;
    let manifest_ok = live_manifest_sha == expected_manifest_sha;
    let (smoke_ok, smoke_rc, _smoke_ms, smoke_tail) = if manifest_ok {
        run_smoke_gate(root, &server_url, Some(&expected_manifest_sha), &scratch)
    } else {
        (
            false,
            30,
            0,
            format!(
                "live manifest {} != published {}",
                short_hash(&live_manifest_sha),
                short_hash(&expected_manifest_sha)
            ),
        )
    };
    let _ = Command::new(&receipt_script)
        .args([
            "smoke",
            "--release-dir",
            &release_dir_s,
            "--exit",
            &smoke_rc.to_string(),
            if smoke_ok { "--ok" } else { "--failed" },
            "--detail",
            if smoke_ok {
                "smoke_server.sh passed"
            } else {
                "smoke_server.sh failed"
            },
        ])
        .current_dir(root)
        .env("TMPDIR", &scratch)
        .output();

    let probe_results = if smoke_ok {
        run_probes(&server_url, &probes)
    } else {
        Vec::new()
    };
    let cmd_results = if smoke_ok && probe_results.iter().all(|p| p.ok) {
        run_verify_cmds(root, &server_url, port, "ship:live", &verify_cmds)
    } else {
        Vec::new()
    };

    let all_verified = manifest_ok
        && smoke_ok
        && probe_results.iter().all(|p| p.ok)
        && cmd_results.iter().all(|c| c.ok);

    if all_verified {
        run_script_checked(
            root,
            &receipt_script,
            &[
                "confirm".to_owned(),
                "--release-dir".to_owned(),
                release_dir_s.clone(),
                "--live-digest".to_owned(),
                expected_server_sha.clone(),
                "--live-frontend-manifest-sha".to_owned(),
                expected_manifest_sha.clone(),
                "--detail".to_owned(),
                format!(
                    "tofu-xtask ship verified: smoke + {} probe(s) + {} verify-cmd(s) passed",
                    probe_results.len(),
                    cmd_results.len()
                ),
            ],
            &[],
            &scratch,
        )?;
        prune_old_releases(root);
        let _ = prune_stale_frontend_assets(root);
        emit_ship_verdict(
            json_output,
            true,
            "verified",
            &plan,
            &head_at_start,
            &server_url,
            &expected_server_sha,
            &tofu_db_sha,
            &expected_manifest_sha,
            live_pid,
            &live_boot_id,
            smoke_ok,
            &smoke_tail,
            &probe_results,
            &cmd_results,
            rust_build_ms,
            fe_build_ms,
            total_started.elapsed().as_millis() as u64,
            Some(release_dir.join("deploy-receipt.json")),
        );
        return Ok(ExitCode::SUCCESS);
    }

    // Post-restart verification failed -> auto-rollback if enabled and a prior slot exists.
    let mut final_status = "unverified";
    if !no_rollback {
        if let Some(ref prev) = prev_slot {
            if prev != &release_dir && prev.join("tofu-server").is_file() {
                if !json_output {
                    eprintln!(
                        "[ship] post-restart verification failed; rolling back to {}...",
                        prev.file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("previous")
                    );
                }
                let prev_sha = sha256_file(&prev.join("tofu-server")).unwrap_or_default();
                let _ = Command::new(&receipt_script)
                    .args([
                        "fail",
                        "--release-dir",
                        &release_dir_s,
                        "--state",
                        "rolled-back",
                        "--published-live",
                        "false",
                        "--reason",
                        "post-restart verification failed; rolled back automatically",
                    ])
                    .current_dir(root)
                    .env("TMPDIR", &scratch)
                    .output();
                let current_link = root.join("data/releases/current");
                let tmp_link = root
                    .join("data/releases")
                    .join(format!(".current.rollback.{}", std::process::id()));
                let _ = fs::remove_file(&tmp_link);
                #[cfg(unix)]
                if std::os::unix::fs::symlink(prev, &tmp_link).is_ok() {
                    let _ = fs::rename(&tmp_link, &current_link);
                }
                if !prev_sha.is_empty() {
                    let _ = run_script_checked(
                        root,
                        &restart_script,
                        &[
                            "--supervisor".to_owned(),
                            supervisor_url.clone(),
                            "--server".to_owned(),
                            server_url.clone(),
                            "--expected-sha".to_owned(),
                            prev_sha.clone(),
                            "--project".to_owned(),
                            root.to_string_lossy().into_owned(),
                        ],
                        &[],
                        &scratch,
                    );
                    let _ = poll_live_digest(&server_url, &prev_sha, None);
                }
                final_status = "rolled_back";
            }
        }
    }

    emit_ship_verdict(
        json_output,
        false,
        final_status,
        &plan,
        &head_at_start,
        &server_url,
        &expected_server_sha,
        &tofu_db_sha,
        &live_manifest_sha,
        live_pid,
        &live_boot_id,
        smoke_ok,
        &smoke_tail,
        &probe_results,
        &cmd_results,
        rust_build_ms,
        fe_build_ms,
        total_started.elapsed().as_millis() as u64,
        Some(release_dir.join("deploy-receipt.json")),
    );
    Ok(ExitCode::FAILURE)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_ship_verdict(
    json_output: bool,
    ok: bool,
    status: &str,
    plan: &ShipPlan,
    revision: &str,
    server_url: &str,
    binary_sha: &str,
    tofu_db_sha: &str,
    manifest_sha: &str,
    pid: u32,
    boot_id: &str,
    smoke_ok: bool,
    smoke_tail: &str,
    probes: &[ProbeOutcome],
    cmds: &[VerifyCmdOutcome],
    rust_build_ms: u64,
    fe_build_ms: u64,
    total_ms: u64,
    receipt_path: Option<PathBuf>,
) {
    let doc = json!({
        "status": status,
        "ok": ok,
        "mode": plan.mode.as_str(),
        "revision": revision,
        "built": plan.build.built_roles(),
        "reused": plan.build.reused_roles(),
        "reasons": plan.reasons,
        "timingsMs": {
            "rustBuild": rust_build_ms,
            "frontendBuild": fe_build_ms,
            "total": total_ms,
        },
        "live": {
            "url": server_url,
            "pid": pid,
            "bootId": boot_id,
            "binarySha256": binary_sha,
            "tofuDbSha256": tofu_db_sha,
            "frontendManifestSha256": manifest_sha,
        },
        "checks": {
            "smoke": { "ok": smoke_ok, "tail": if smoke_ok { "" } else { smoke_tail } },
            "probes": probes.iter().map(|p| json!({
                "spec": p.spec, "ok": p.ok, "status": p.status, "elapsedMs": p.elapsed_ms, "detail": p.detail
            })).collect::<Vec<_>>(),
            "verifyCmds": cmds.iter().map(|c| json!({
                "cmd": c.cmd, "ok": c.ok, "exitCode": c.exit_code, "elapsedMs": c.elapsed_ms, "tail": c.output_tail
            })).collect::<Vec<_>>(),
        },
        "receiptPath": receipt_path.map(|p| p.to_string_lossy().into_owned()),
    });

    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&doc).unwrap_or_else(|_| doc.to_string())
        );
    } else {
        println!(
            "ship: {} [{}] in {:.1}s (built=[{}], reused=[{}])",
            status.to_uppercase(),
            plan.mode.as_str(),
            total_ms as f64 / 1000.0,
            plan.build.built_roles().join(","),
            plan.build.reused_roles().join(","),
        );
        if !binary_sha.is_empty() {
            if tofu_db_sha.is_empty() {
                println!(
                    "  live: {} pid={} bootId={} bin={} frontend={}",
                    server_url,
                    pid,
                    short_hash(boot_id),
                    short_hash(binary_sha),
                    short_hash(manifest_sha),
                );
            } else {
                println!(
                    "  live: {} pid={} bootId={} bin={} tofudb={} frontend={}",
                    server_url,
                    pid,
                    short_hash(boot_id),
                    short_hash(binary_sha),
                    short_hash(tofu_db_sha),
                    short_hash(manifest_sha),
                );
            }
        }
        for p in probes {
            println!(
                "  probe [{}] {} -> {}",
                if p.ok { "OK" } else { "FAIL" },
                p.spec,
                p.detail
            );
        }
        for c in cmds {
            println!(
                "  verify-cmd [{}] ({}ms, exit {}): {}",
                if c.ok { "OK" } else { "FAIL" },
                c.elapsed_ms,
                c.exit_code,
                c.cmd
            );
        }
        if !smoke_ok && !smoke_tail.is_empty() {
            eprintln!("smoke failed:\n{smoke_tail}");
        }
    }
}
