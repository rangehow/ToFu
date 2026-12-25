use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::test_behavior::load_workspace_graph;

use super::inspect::{
    build_frontend_stage, check_revision_guard, check_supervisor_project_allowlist,
    git_changed_files_between_revisions, git_changed_files_since, git_head, inspect_live,
    measure_frontend_at, read_regular_nofollow_to_string_bounded, run_smoke_gate, sha256_file,
    short_hash, TempDirDrop, DEFAULT_SERVER_PORT, DEFAULT_SUPERVISOR_PORT,
};
use super::planner::{
    compute_ship_plan, LiveSnapshot, ProbeOutcome, ProbeSpec, ShipMode, ShipPlan, VerifyCmdOutcome,
};
use super::probe::{parse_probe_spec, run_probes, run_verify_cmds};
use super::publish::{
    archive_release_frontend, build_and_activate_release, create_ship_scratch,
    frontend_snapshot_path, measure_live_manifest_sha, poll_live_digest, prune_old_releases,
    prune_stale_frontend_assets, restore_frontend_snapshot, run_script_checked, ship_usage,
    ActivatedRelease, FrontendBuildFn, FrontendCandidate, MeasureFrontendFn, FRONTEND_REL_PATH,
    RELEASE_FRONTEND_DIR_NAME,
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

        let contended = match super::file_lock::try_lock_exclusive(&file) {
            Ok(true) => false,
            Ok(false) => true,
            Err(err) => return Err(format!("lock {}: {err}", lock_path.display())),
        };

        if contended {
            let holder = read_lock_holder_summary(&mut file);
            eprintln!("[ship] waiting for exclusive lock {SHIP_LOCK_REL_PATH} held by {holder}");
            super::inspect::lock_exclusive(&file, &lock_path)?;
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
        let _ = super::file_lock::unlock(&self.file);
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

// Private index and HEAD; share Git objects without registering a worktree.
fn ship_source_in(
    root: &Path,
    revision: &str,
    parent: &Path,
    link_node_modules: bool,
) -> Result<tempfile::TempDir, String> {
    fs::create_dir_all(parent).map_err(|e| format!("ship source parent: {e}"))?;
    let dir = tempfile::Builder::new()
        .prefix("source-")
        .tempdir_in(parent)
        .map_err(|e| format!("ship source: {e}"))?;
    let src = dir.path();
    for command in [
        Command::new("git")
            .args([
                "clone",
                "--quiet",
                "--shared",
                "--no-checkout",
                "--single-branch",
                "--no-tags",
            ])
            .arg(root)
            .arg(src),
        Command::new("git")
            .current_dir(src)
            .args(["checkout", "--quiet", "--detach", revision]),
    ] {
        let result = command.output().map_err(|e| format!("ship source: {e}"))?;
        if !result.status.success() {
            return Err(format!(
                "ship source {revision}: {}",
                String::from_utf8_lossy(&result.stderr)
            ));
        }
    }
    if git_head(src)? != revision || !git_changed_files_since(src, Some(revision))?.is_empty() {
        return Err(format!("ship source does not match {revision}"));
    }
    #[cfg(unix)]
    if link_node_modules && root.join("node_modules").is_dir() {
        std::os::unix::fs::symlink(root.join("node_modules"), src.join("node_modules"))
            .map_err(|e| format!("link ship dependencies: {e}"))?;
    }
    Ok(dir)
}

pub(super) fn ship_source(root: &Path, revision: &str) -> Result<tempfile::TempDir, String> {
    ship_source_in(root, revision, &root.join("data/scratch/ship"), true)
}

fn has_dirty_workspace_manifests(root: &Path) -> bool {
    let out = Command::new("git")
        .args([
            "-C",
            &root.to_string_lossy(),
            "status",
            "--porcelain=v1",
            "--untracked-files=no",
            "--",
            "Cargo.lock",
            ":(glob)**/Cargo.toml",
        ])
        .output();
    match out {
        Ok(o) if o.status.success() => !o.stdout.is_empty(),
        _ => true,
    }
}

/// Resolve the source tree to inspect for planning. Dry-run `--plan` NEVER
/// touches `data/scratch/ship/`: when workspace manifests are clean it inspects
/// `root` directly with zero disk writes, and otherwise stages an ephemeral
/// read-only clone under `$TMPDIR`.
pub(super) fn prepare_plan_source(
    root: &Path,
    revision: &str,
) -> Result<(Option<tempfile::TempDir>, PathBuf), String> {
    if !has_dirty_workspace_manifests(root) {
        return Ok((None, root.to_path_buf()));
    }
    let tmp_parent = std::env::temp_dir();
    let dir = ship_source_in(root, revision, &tmp_parent, false)?;
    let path = dir.path().to_path_buf();
    Ok((Some(dir), path))
}

pub(crate) fn run_ship(args: &[String], root: &Path) -> Result<ExitCode, String> {
    let mut plan_only = false;
    let mut force_full = false;
    let mut force_frontend_only = false;
    let mut skip_frontend = false;
    let mut no_rollback = false;
    let mut allow_rollback = false;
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
            "--allow-rollback" => {
                allow_rollback = true;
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
    let (_snapshot, source_buf) = if plan_only {
        prepare_plan_source(root, &head_at_start)?
    } else {
        let dir = ship_source(root, &head_at_start)?;
        let path = dir.path().to_path_buf();
        (Some(dir), path)
    };
    let source = source_buf.as_path();
    let (live, graph) = std::thread::scope(|scope| {
        let live_handle = scope.spawn(|| inspect_live(root, &server_url, &supervisor_url));
        let graph_res = load_workspace_graph(source);
        let live_snap = live_handle
            .join()
            .expect("inspect_live thread must not panic");
        (live_snap, graph_res)
    });
    let graph = graph?;
    let (revision_guard, changed_files) = std::thread::scope(|scope| {
        let rev_handle = scope
            .spawn(|| check_revision_guard(root, &head_at_start, live.running_revision.as_deref()));
        let changed_res = if plan_only {
            git_changed_files_between_revisions(
                root,
                live.running_revision.as_deref(),
                &head_at_start,
            )
        } else {
            git_changed_files_since(source, live.running_revision.as_deref())
        };
        let rev_guard = rev_handle
            .join()
            .expect("check_revision_guard thread must not panic");
        (rev_guard, changed_res)
    });
    let supervisor_root_check = check_supervisor_project_allowlist(root, &live);
    let changed_files = changed_files?;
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
            "source": "committed-head",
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
            "supervisorRootAllowed": supervisor_root_check.is_ok(),
            "supervisorRootError": supervisor_root_check.as_ref().err(),
            "revisionGuard": {
                "blocked": revision_guard.blocked && !allow_rollback,
                "allowRollback": allow_rollback,
                "commitsBehindRunning": revision_guard.commits_behind_running,
                "commitsBehindMain": revision_guard.commits_behind_main,
                "mainRevision": revision_guard.main_revision,
                "reason": revision_guard.reason,
            },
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
            if let Err(err) = &supervisor_root_check {
                println!("  Warning: {err}");
            }
            if revision_guard.blocked && !allow_rollback {
                if let Some(reason) = &revision_guard.reason {
                    println!("  Warning: {reason}");
                }
            }
        }
        return Ok(ExitCode::SUCCESS);
    }

    // Fail closed BEFORE compiling, staging, or mutating any release slot.
    supervisor_root_check?;
    if revision_guard.blocked && !allow_rollback {
        return Err(revision_guard.reason.unwrap_or_else(|| {
            format!(
                "refusing to ship stale revision {}; pass --allow-rollback explicitly",
                short_hash(&head_at_start)
            )
        }));
    }

    let scratch = create_ship_scratch(root)?;
    let _scratch_cleanup = TempDirDrop(scratch.clone());

    let receipt_script = root.join("scripts/deploy_receipt.sh");
    let release_script = root.join("scripts/release_server.sh");
    let restart_script = root.join("scripts/supervisor_restart.sh");
    let manager_script = root.join("scripts/manager_activation.sh");

    if let Some(outcome) = execute_in_place_ship_with(
        &InPlaceShipContext {
            root,
            plan: &plan,
            live: &live,
            revision: &head_at_start,
            server_url: &server_url,
            supervisor_url: &supervisor_url,
            port,
            scratch: &scratch,
            receipt_script: &receipt_script,
            probes: &probes,
            verify_cmds: &verify_cmds,
            json_output,
            total_started,
        },
        FrontendRefreshHooks {
            build_frontend: super::publish::frontend_from(source),
            ..FrontendRefreshHooks::default()
        },
    )? {
        print_ship_verdict(
            json_output,
            &outcome.verdict,
            outcome.status,
            &plan,
            &server_url,
            live.running_binary_sha.as_deref().unwrap_or(""),
            live.running_tofu_db_sha.as_deref().unwrap_or(""),
            &outcome.manifest_sha,
            outcome.pid,
            &outcome.boot_id,
            true,
            "",
            &outcome.probe_results,
            &outcome.cmd_results,
            outcome.total_ms,
        );
        return Ok(if outcome.ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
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
        source,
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
    let (live_manifest_sha, manifest_err) = match measure_live_manifest_sha(&server_url) {
        Ok(sha) => (sha, None),
        Err(err) => (String::new(), Some(err)),
    };
    let manifest_ok = manifest_err.is_none() && live_manifest_sha == expected_manifest_sha;
    let (smoke_ok, smoke_rc, _smoke_ms, smoke_tail) = if manifest_ok {
        run_smoke_gate(root, &server_url, Some(&expected_manifest_sha), &scratch)
    } else if let Some(err) = manifest_err {
        (false, 31, 0, err)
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
        enqueue_green_spine_sweep_request(root, &head_at_start);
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
    let rollback = attempt_release_rollback(&RollbackContext {
        root,
        release_dir: &release_dir,
        release_dir_s: &release_dir_s,
        prev_slot: prev_slot.as_deref(),
        no_rollback,
        frontend_rebuilt: plan.build.frontend,
        server_url: &server_url,
        supervisor_url: &supervisor_url,
        scratch: &scratch,
        receipt_script: &receipt_script,
        restart_script: &restart_script,
        json_output,
        failed_server_sha: &expected_server_sha,
        failed_manifest_sha: &live_manifest_sha,
        failed_pid: live_pid,
        failed_boot_id: &live_boot_id,
    });

    emit_ship_verdict(
        json_output,
        false,
        rollback.status,
        &plan,
        &head_at_start,
        &server_url,
        &rollback.binary_sha,
        &tofu_db_sha,
        &rollback.manifest_sha,
        rollback.pid,
        &rollback.boot_id,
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

type RefreshLiveManifestFn = Box<dyn FnOnce(&str) -> Result<String, String>>;
type RefreshSmokeFn = Box<dyn FnOnce(&Path, &str, Option<&str>, &Path) -> (bool, i32, u64, String)>;

pub(super) struct FrontendRefreshHooks {
    pub(super) build_frontend: FrontendBuildFn,
    pub(super) measure_frontend: MeasureFrontendFn,
    pub(super) measure_live_manifest: RefreshLiveManifestFn,
    pub(super) run_smoke: RefreshSmokeFn,
}

impl Default for FrontendRefreshHooks {
    fn default() -> Self {
        Self {
            build_frontend: Box::new(build_frontend_stage),
            measure_frontend: Box::new(measure_frontend_at),
            measure_live_manifest: Box::new(measure_live_manifest_sha),
            run_smoke: Box::new(run_smoke_gate),
        }
    }
}

pub(super) struct InPlaceShipContext<'a> {
    pub(super) root: &'a Path,
    pub(super) plan: &'a ShipPlan,
    pub(super) live: &'a LiveSnapshot,
    pub(super) revision: &'a str,
    pub(super) server_url: &'a str,
    pub(super) supervisor_url: &'a str,
    pub(super) port: u16,
    pub(super) scratch: &'a Path,
    pub(super) receipt_script: &'a Path,
    pub(super) probes: &'a [ProbeSpec],
    pub(super) verify_cmds: &'a [String],
    pub(super) json_output: bool,
    pub(super) total_started: Instant,
}

/// Queue one automatic Green Spine regression sweep for `revision` after a
/// successful `ship` verification.
///
/// `tofu-xtask` is a leaf crate and cannot depend on `tofu-project`, so the
/// request is published as the revision-named marker
/// `<git-common-dir>/tofu-green-spine/requests/<revision>`. The integration
/// driver (`tofu-server`) ingests markers into the durable per-revision sweep
/// ledger, which makes the trigger idempotent across both processes.
pub(super) fn enqueue_green_spine_sweep_request(root: &Path, revision: &str) {
    let revision = revision.trim().to_ascii_lowercase();
    if !matches!(revision.len(), 40 | 64) || !revision.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return;
    }
    let Ok(common) = git_common_dir(root) else {
        return;
    };
    let requests = common.join("tofu-green-spine").join("requests");
    if fs::create_dir_all(&requests).is_err() {
        return;
    }
    let _ = fs::write(requests.join(revision), b"");
}

fn git_common_dir(root: &Path) -> Result<PathBuf, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--git-common-dir"])
        .output()
        .map_err(|error| format!("git rev-parse --git-common-dir: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git rev-parse --git-common-dir failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let raw = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if raw.is_empty() {
        return Err("git rev-parse --git-common-dir returned an empty path".to_owned());
    }
    let path = PathBuf::from(&raw);
    Ok(if path.is_absolute() {
        path
    } else {
        root.join(path)
    })
}

#[derive(Clone, Debug)]
pub(super) struct InPlaceShipOutcome {
    pub(super) ok: bool,
    pub(super) status: &'static str,
    pub(super) manifest_sha: String,
    pub(super) pid: u32,
    pub(super) boot_id: String,
    pub(super) probe_results: Vec<ProbeOutcome>,
    pub(super) cmd_results: Vec<VerifyCmdOutcome>,
    pub(super) total_ms: u64,
    pub(super) verdict: Value,
}

fn current_slot_receipt_path(root: &Path) -> Option<PathBuf> {
    let slot_dir = fs::canonicalize(root.join("data/releases/current")).ok()?;
    let receipt_path = slot_dir.join("deploy-receipt.json");
    receipt_path.is_file().then_some(receipt_path)
}

fn reverify_release_slot(
    root: &Path,
    receipt_script: &Path,
    slot_dir: &Path,
    server_url: &str,
    supervisor_url: &str,
    scratch: &Path,
) -> Result<(), String> {
    run_script_checked(
        root,
        receipt_script,
        &[
            "reverify".to_owned(),
            "--release-dir".to_owned(),
            slot_dir.to_string_lossy().into_owned(),
            "--server".to_owned(),
            server_url.to_owned(),
            "--supervisor".to_owned(),
            supervisor_url.to_owned(),
        ],
        &[],
        scratch,
    )?;
    Ok(())
}

pub(super) fn execute_in_place_ship_with(
    ctx: &InPlaceShipContext<'_>,
    hooks: FrontendRefreshHooks,
) -> Result<Option<InPlaceShipOutcome>, String> {
    let rust_build_ms = 0u64;
    let fe_build_ms = 0u64;
    let binary_sha = ctx.live.running_binary_sha.as_deref().unwrap_or("");
    let tofu_db_sha = ctx.live.running_tofu_db_sha.as_deref().unwrap_or("");

    let (ok, manifest_sha, fe_build_ms, probe_results, cmd_results, receipt_path) = match ctx
        .plan
        .mode
    {
        ShipMode::NoOp => {
            let receipt_path = current_slot_receipt_path(ctx.root);
            let manifest_sha = (hooks.measure_live_manifest)(ctx.server_url).unwrap_or_default();
            let probe_results = run_probes(ctx.server_url, ctx.probes);
            let cmd_results = run_verify_cmds(
                ctx.root,
                ctx.server_url,
                ctx.port,
                "ship:no-op",
                ctx.verify_cmds,
            );
            let ok = probe_results.iter().all(|p| p.ok) && cmd_results.iter().all(|c| c.ok);
            (
                ok,
                manifest_sha,
                fe_build_ms,
                probe_results,
                cmd_results,
                receipt_path,
            )
        }
        ShipMode::FrontendOnly => {
            let fe_refresh = run_frontend_only_refresh(
                ctx.root,
                ctx.plan.build.frontend,
                ctx.server_url,
                ctx.scratch,
                ctx.receipt_script,
                ctx.json_output,
                hooks,
            )?;
            let probe_results = run_probes(ctx.server_url, ctx.probes);
            let cmd_results = run_verify_cmds(
                ctx.root,
                ctx.server_url,
                ctx.port,
                "ship:frontend-only",
                ctx.verify_cmds,
            );
            let ok = probe_results.iter().all(|p| p.ok) && cmd_results.iter().all(|c| c.ok);
            // Match `ReverifyOnly`'s `frontend` -> `reverify` ordering: `deploy_receipt.sh frontend`
            // preserves an existing non-verified state (such as `restarting`), so re-derive
            // `verified` from live gates once smoke, probes, and verify commands pass. On refusal,
            // `deploy_receipt.sh reverify` leaves the receipt untouched (still consistent with the
            // smoke-tested refreshed bundle) and we fail closed before pruning old assets.
            if ok && !ctx.live.release_slot_verified {
                if let Some(slot_dir) = fe_refresh.receipt_path.as_deref().and_then(Path::parent) {
                    reverify_release_slot(
                        ctx.root,
                        ctx.receipt_script,
                        slot_dir,
                        ctx.server_url,
                        ctx.supervisor_url,
                        ctx.scratch,
                    )?;
                }
            }
            if ok {
                let _ = prune_stale_frontend_assets(ctx.root);
            }
            (
                ok,
                fe_refresh.manifest_sha,
                fe_refresh.fe_build_ms,
                probe_results,
                cmd_results,
                fe_refresh.receipt_path,
            )
        }
        ShipMode::ReverifyOnly => {
            let slot_matches_live = ctx.live.server_up
                && ctx.live.running_binary_sha.is_some()
                && ctx.live.running_binary_sha == ctx.live.release_slot_sha;
            if !slot_matches_live {
                return Err(
                    "refusing ReverifyOnly: live server is down or serving a different binary than current release slot"
                        .to_owned(),
                );
            }
            let FrontendRefreshHooks {
                measure_frontend,
                run_smoke,
                ..
            } = hooks;
            let slot_dir = fs::canonicalize(ctx.root.join("data/releases/current"))
                .map_err(|e| format!("no current release slot to reverify: {e}"))?;
            let fe_info = measure_frontend(ctx.root, ctx.root)?;
            let manifest_sha = fe_info
                .get("manifestSha256")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            // Always run smoke_server.sh inside ReverifyOnly regardless of any
            // prior receipt's verified flag so a stale receipt can never bypass live checks.
            let expected_manifest = (!manifest_sha.is_empty()).then_some(manifest_sha.as_str());
            let (smoke_ok, _, _, smoke_tail) =
                run_smoke(ctx.root, ctx.server_url, expected_manifest, ctx.scratch);
            if !smoke_ok {
                return Err(format!("reverify smoke failed:\n{smoke_tail}"));
            }
            // If frontend on disk drifted cleanly while binaries stayed identical, attest it first.
            if ctx.live.live_frontend_degraded && !manifest_sha.is_empty() {
                let fe_json = fe_info.to_string();
                if run_script_checked(
                    ctx.root,
                    ctx.receipt_script,
                    &[
                        "frontend".to_owned(),
                        "--release-dir".to_owned(),
                        slot_dir.to_string_lossy().into_owned(),
                        "--live-frontend-manifest-sha".to_owned(),
                        manifest_sha.clone(),
                    ],
                    &[("DEPLOY_RECEIPT_FRONTEND", &fe_json)],
                    ctx.scratch,
                )
                .is_ok()
                {
                    if let Err(err) = archive_release_frontend(ctx.root, &slot_dir) {
                        eprintln!(
                            "[ship] warning: failed to archive attested frontend into {}: {err}",
                            slot_dir.display()
                        );
                    }
                }
            }
            reverify_release_slot(
                ctx.root,
                ctx.receipt_script,
                &slot_dir,
                ctx.server_url,
                ctx.supervisor_url,
                ctx.scratch,
            )?;
            let probe_results = run_probes(ctx.server_url, ctx.probes);
            let cmd_results = run_verify_cmds(
                ctx.root,
                ctx.server_url,
                ctx.port,
                "ship:reverify-only",
                ctx.verify_cmds,
            );
            let ok = probe_results.iter().all(|p| p.ok) && cmd_results.iter().all(|c| c.ok);
            (
                ok,
                manifest_sha,
                fe_build_ms,
                probe_results,
                cmd_results,
                Some(slot_dir.join("deploy-receipt.json")),
            )
        }
        ShipMode::Incremental | ShipMode::Full => return Ok(None),
    };

    let status = if ok { "verified" } else { "failed" };
    let total_ms = ctx.total_started.elapsed().as_millis() as u64;
    let pid = ctx.live.server_pid.unwrap_or(0);
    let boot_id = ctx.live.live_boot_id.as_deref().unwrap_or("");
    let verdict = build_ship_verdict_json(
        ok,
        status,
        ctx.plan,
        ctx.revision,
        ctx.server_url,
        binary_sha,
        tofu_db_sha,
        &manifest_sha,
        pid,
        boot_id,
        true,
        "",
        &probe_results,
        &cmd_results,
        rust_build_ms,
        fe_build_ms,
        total_ms,
        receipt_path,
    );
    if ok {
        enqueue_green_spine_sweep_request(ctx.root, ctx.revision);
    }
    Ok(Some(InPlaceShipOutcome {
        ok,
        status,
        manifest_sha,
        pid,
        boot_id: boot_id.to_owned(),
        probe_results,
        cmd_results,
        total_ms,
        verdict,
    }))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FrontendRefreshOutcome {
    pub(super) fe_build_ms: u64,
    pub(super) manifest_sha: String,
    pub(super) receipt_path: Option<PathBuf>,
}

pub(super) fn run_frontend_only_refresh(
    root: &Path,
    build_frontend: bool,
    server_url: &str,
    scratch: &Path,
    receipt_script: &Path,
    json_output: bool,
    hooks: FrontendRefreshHooks,
) -> Result<FrontendRefreshOutcome, String> {
    let FrontendRefreshHooks {
        build_frontend: run_build,
        measure_frontend,
        measure_live_manifest,
        run_smoke,
    } = hooks;
    let candidate = build_frontend
        .then(|| FrontendCandidate::prepare(root, scratch))
        .transpose()?;
    let output = candidate.as_ref().map_or(root, FrontendCandidate::path);
    let fe_build_ms = if build_frontend {
        run_build(root, output, json_output)?
    } else {
        0
    };
    let fe_info = measure_frontend(root, output)?;
    let manifest_sha = fe_info
        .get("manifestSha256")
        .and_then(Value::as_str)
        .ok_or("missing manifestSha256")?
        .to_owned();
    let mut fe_snapshot = candidate
        .as_ref()
        .map(|c| c.activate(root, scratch, &fe_info, &measure_frontend))
        .transpose()?;
    let live_manifest_sha = measure_live_manifest(server_url)?;
    if live_manifest_sha != manifest_sha {
        return Err(format!(
            "frontend-bundle-mismatch: live manifest {} != built {}",
            short_hash(&live_manifest_sha),
            short_hash(&manifest_sha)
        ));
    }
    let (smoke_ok, _smoke_rc, _smoke_ms, smoke_tail) =
        run_smoke(root, server_url, Some(&manifest_sha), scratch);
    if !smoke_ok {
        return Err(format!(
            "smoke_server.sh failed after frontend refresh:\n{smoke_tail}"
        ));
    }
    let mut receipt_path = None;
    if let Ok(slot_dir) = fs::canonicalize(root.join("data/releases/current")) {
        let candidate = slot_dir.join("deploy-receipt.json");
        if candidate.is_file() {
            let fe_json = fe_info.to_string();
            let _ = run_script_checked(
                root,
                receipt_script,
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
                scratch,
            )?;
            receipt_path = Some(candidate);
        }
        if let Err(err) = archive_release_frontend(output, &slot_dir) {
            eprintln!(
                "[ship] warning: failed to archive refreshed frontend into {}: {err}",
                slot_dir.display()
            );
        }
    }
    if let Some(guard) = fe_snapshot.as_mut() {
        guard.commit_and_cleanup();
    }
    Ok(FrontendRefreshOutcome {
        fe_build_ms,
        manifest_sha,
        receipt_path,
    })
}

pub(super) struct RollbackContext<'a> {
    pub(super) root: &'a Path,
    pub(super) release_dir: &'a Path,
    pub(super) release_dir_s: &'a str,
    pub(super) prev_slot: Option<&'a Path>,
    pub(super) no_rollback: bool,
    pub(super) frontend_rebuilt: bool,
    pub(super) server_url: &'a str,
    pub(super) supervisor_url: &'a str,
    pub(super) scratch: &'a Path,
    pub(super) receipt_script: &'a Path,
    pub(super) restart_script: &'a Path,
    pub(super) json_output: bool,
    pub(super) failed_server_sha: &'a str,
    pub(super) failed_manifest_sha: &'a str,
    pub(super) failed_pid: u32,
    pub(super) failed_boot_id: &'a str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RollbackOutcome {
    pub(super) status: &'static str,
    pub(super) binary_sha: String,
    pub(super) manifest_sha: String,
    pub(super) pid: u32,
    pub(super) boot_id: String,
    pub(super) detail: String,
}

fn normalize_sha256_hex(value: &str) -> Option<String> {
    let digest = value.trim().to_ascii_lowercase();
    if digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(digest)
    } else {
        None
    }
}

/// Read the expected frontend manifest SHA-256 recorded in a slot's
/// `deploy-receipt.json`, matching `tofu-front-rs`'s `frontend_bundle.rs`
/// lookup plus `build.frontend.manifestSha256` written by `provenance`.
pub(super) fn read_receipt_frontend_manifest_sha(receipt_path: &Path) -> Option<String> {
    let text = read_regular_nofollow_to_string_bounded(
        receipt_path,
        crate::api_v4::MAX_STREAMING_BUDGET_BYTES as u64,
    )
    .ok()?;
    let doc: Value = serde_json::from_str(&text).ok()?;
    for value in [
        doc.pointer("/frontend/manifestSha256"),
        doc.pointer("/build/frontend/manifestSha256"),
        doc.get("liveFrontendManifestSha256"),
    ] {
        if let Some(digest) = value.and_then(Value::as_str).and_then(normalize_sha256_hex) {
            return Some(digest);
        }
    }
    for artifact in doc
        .pointer("/build/artifacts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        if artifact.get("role").and_then(Value::as_str) != Some("frontend") {
            continue;
        }
        if let Some(digest) = artifact
            .get("manifestSha256")
            .and_then(Value::as_str)
            .and_then(normalize_sha256_hex)
        {
            return Some(digest);
        }
    }
    None
}

fn attempt_release_rollback(ctx: &RollbackContext<'_>) -> RollbackOutcome {
    attempt_release_rollback_with(ctx, poll_live_digest, measure_live_manifest_sha)
}

pub(super) fn attempt_release_rollback_with<FPoll, FManifest>(
    ctx: &RollbackContext<'_>,
    poll_digest: FPoll,
    measure_live_manifest: FManifest,
) -> RollbackOutcome
where
    FPoll: FnOnce(&str, &str, Option<&str>) -> Result<(u32, String), String>,
    FManifest: FnOnce(&str) -> Result<String, String>,
{
    let mut outcome = RollbackOutcome {
        status: "unverified",
        binary_sha: ctx.failed_server_sha.to_owned(),
        manifest_sha: ctx.failed_manifest_sha.to_owned(),
        pid: ctx.failed_pid,
        boot_id: ctx.failed_boot_id.to_owned(),
        detail: String::new(),
    };
    let Some(prev) = ctx.prev_slot.filter(|_| !ctx.no_rollback) else {
        return outcome;
    };
    if prev == ctx.release_dir || !prev.join("tofu-server").is_file() {
        return outcome;
    }
    if !ctx.json_output {
        eprintln!(
            "[ship] post-restart verification failed; rolling back to {}...",
            prev.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("previous")
        );
    }

    match execute_rollback_steps(ctx, prev, &mut outcome, poll_digest, measure_live_manifest) {
        Ok(()) => {
            outcome.status = "rolled_back";
            let _ = Command::new(ctx.receipt_script)
                .args([
                    "fail",
                    "--release-dir",
                    ctx.release_dir_s,
                    "--state",
                    "rolled-back",
                    "--published-live",
                    "false",
                    "--reason",
                    "post-restart verification failed; rolled back automatically",
                ])
                .current_dir(ctx.root)
                .env("TMPDIR", ctx.scratch)
                .output();
        }
        Err(err) => {
            outcome.status = "rollback_failed";
            eprintln!("[ship] error: rollback to {} failed: {err}", prev.display());
            let reason =
                format!("post-restart verification failed; automatic rollback failed: {err}");
            outcome.detail = err;
            let _ = Command::new(ctx.receipt_script)
                .args([
                    "fail",
                    "--release-dir",
                    ctx.release_dir_s,
                    "--state",
                    "unverified",
                    "--published-live",
                    "unknown",
                    "--reason",
                    &reason,
                ])
                .current_dir(ctx.root)
                .env("TMPDIR", ctx.scratch)
                .output();
        }
    }
    outcome
}

fn execute_rollback_steps<FPoll, FManifest>(
    ctx: &RollbackContext<'_>,
    prev: &Path,
    outcome: &mut RollbackOutcome,
    poll_digest: FPoll,
    measure_live_manifest: FManifest,
) -> Result<(), String>
where
    FPoll: FnOnce(&str, &str, Option<&str>) -> Result<(u32, String), String>,
    FManifest: FnOnce(&str) -> Result<String, String>,
{
    let prev_sha = sha256_file(&prev.join("tofu-server"))
        .map_err(|e| format!("hash previous tofu-server in {}: {e}", prev.display()))?;
    if prev_sha.is_empty() {
        return Err(format!(
            "previous tofu-server in {} hashed empty",
            prev.display()
        ));
    }
    let expected_prev_manifest =
        read_receipt_frontend_manifest_sha(&prev.join("deploy-receipt.json"));

    let current_link = ctx.root.join("data/releases/current");
    let tmp_link = ctx
        .root
        .join("data/releases")
        .join(format!(".current.rollback.{}", std::process::id()));
    let _ = fs::remove_file(&tmp_link);
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(prev, &tmp_link).map_err(|e| {
            format!(
                "create rollback symlink {} -> {}: {e}",
                tmp_link.display(),
                prev.display()
            )
        })?;
        if let Err(err) = fs::rename(&tmp_link, &current_link) {
            let _ = fs::remove_file(&tmp_link);
            return Err(format!(
                "rename rollback symlink {} -> {}: {err}",
                tmp_link.display(),
                current_link.display()
            ));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (&current_link, &tmp_link);
        return Err("atomic release symlink rollback is only supported on unix".to_owned());
    }

    // Restore `static/vite` from the previous slot's archived `frontend/` dir,
    // falling back to `scratch/prev-frontend` when `prev/frontend/` is absent
    // or stale relative to `prev/deploy-receipt.json` (for example, a prior
    // slot whose receipt was refreshed in place before slot-frontend archiving
    // kept `prev/frontend/` in sync). Never fall back past a symlinked archive.
    let prev_frontend = prev.join(RELEASE_FRONTEND_DIR_NAME);
    let scratch_frontend = frontend_snapshot_path(ctx.scratch);
    let prev_frontend_meta = fs::symlink_metadata(&prev_frontend).ok();
    if prev_frontend_meta
        .as_ref()
        .is_some_and(|m| m.file_type().is_symlink())
    {
        return Err(format!(
            "refusing to restore symlinked previous frontend snapshot {}",
            prev_frontend.display()
        ));
    }
    let prev_frontend_exists = prev_frontend_meta.is_some();
    let scratch_frontend_meta = fs::symlink_metadata(&scratch_frontend).ok();
    let scratch_frontend_exists = scratch_frontend_meta.is_some();
    let snapshot_matches_expected = |dir: &Path, meta: Option<&fs::Metadata>| -> bool {
        if !meta.is_some_and(|m| m.file_type().is_dir()) {
            return false;
        }
        let manifest = dir.join("manifest.json");
        if !fs::symlink_metadata(&manifest)
            .ok()
            .is_some_and(|m| m.file_type().is_file())
        {
            return false;
        }
        expected_prev_manifest
            .as_deref()
            .is_some_and(|expected| sha256_file(&manifest).ok().as_deref() == Some(expected))
    };
    let prev_frontend_matches =
        snapshot_matches_expected(&prev_frontend, prev_frontend_meta.as_ref());
    let scratch_frontend_matches =
        snapshot_matches_expected(&scratch_frontend, scratch_frontend_meta.as_ref());
    if prev_frontend_matches {
        restore_frontend_snapshot(ctx.root, &prev_frontend)?;
    } else if scratch_frontend_matches {
        if prev_frontend_exists {
            eprintln!(
                "[ship] warning: {} manifest does not match previous deploy receipt; restoring matching snapshot from {}",
                prev_frontend.display(),
                scratch_frontend.display()
            );
        }
        restore_frontend_snapshot(ctx.root, &scratch_frontend)?;
    } else if prev_frontend_exists {
        restore_frontend_snapshot(ctx.root, &prev_frontend)?;
    } else if scratch_frontend_exists {
        restore_frontend_snapshot(ctx.root, &scratch_frontend)?;
    } else if ctx.frontend_rebuilt && expected_prev_manifest.is_none() {
        return Err(
            "no previous frontend snapshot available to restore after frontend rebuild".to_owned(),
        );
    } else if expected_prev_manifest.is_some() {
        eprintln!(
            "[ship] warning: neither {} nor {} exists; verifying live frontend manifest against previous receipt",
            prev_frontend.display(),
            scratch_frontend.display()
        );
    }

    run_script_checked(
        ctx.root,
        ctx.restart_script,
        &[
            "--supervisor".to_owned(),
            ctx.supervisor_url.to_owned(),
            "--server".to_owned(),
            ctx.server_url.to_owned(),
            "--expected-sha".to_owned(),
            prev_sha.clone(),
            "--project".to_owned(),
            ctx.root.to_string_lossy().into_owned(),
        ],
        &[],
        ctx.scratch,
    )?;

    let (restored_pid, restored_boot_id) = poll_digest(ctx.server_url, &prev_sha, None)?;
    outcome.binary_sha = prev_sha;
    outcome.pid = restored_pid;
    outcome.boot_id = restored_boot_id;

    if let Some(expected_manifest) = expected_prev_manifest {
        let observed_manifest = match measure_live_manifest(ctx.server_url) {
            Ok(sha) => sha,
            Err(err) => {
                outcome.manifest_sha.clear();
                return Err(err);
            }
        };
        outcome.manifest_sha = observed_manifest.clone();
        if observed_manifest != expected_manifest {
            return Err(format!(
                "rollback live frontend manifest {} != expected previous {}",
                short_hash(&observed_manifest),
                short_hash(&expected_manifest)
            ));
        }
    } else {
        outcome.manifest_sha = sha256_file(&ctx.root.join(FRONTEND_REL_PATH).join("manifest.json"))
            .unwrap_or_default();
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_ship_verdict_json(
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
) -> Value {
    json!({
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
    })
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
    let doc = build_ship_verdict_json(
        ok,
        status,
        plan,
        revision,
        server_url,
        binary_sha,
        tofu_db_sha,
        manifest_sha,
        pid,
        boot_id,
        smoke_ok,
        smoke_tail,
        probes,
        cmds,
        rust_build_ms,
        fe_build_ms,
        total_ms,
        receipt_path,
    );

    print_ship_verdict(
        json_output,
        &doc,
        status,
        plan,
        server_url,
        binary_sha,
        tofu_db_sha,
        manifest_sha,
        pid,
        boot_id,
        smoke_ok,
        smoke_tail,
        probes,
        cmds,
        total_ms,
    );
}

#[allow(clippy::too_many_arguments)]
fn print_ship_verdict(
    json_output: bool,
    doc: &Value,
    status: &str,
    plan: &ShipPlan,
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
    total_ms: u64,
) {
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
