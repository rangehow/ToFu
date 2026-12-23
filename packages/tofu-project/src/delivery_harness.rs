//! Harness-First Deterministic Delivery State Machine.
//!
//! Coordinates zero-LLM-token happy-path delivery across ToFu and any external
//! Git repository that declares `tofu.delivery.json`:
//!
//! 1. `ToolStale` auto-self-rebuild (single deterministic transition guarded by
//!    `TOFU_DELIVERY_SELF_REBUILT`, zero retry knobs).
//! 2. Durable serialized queue via [`LandingQueue`] (`tofu-merge-queue.json`).
//! 3. Isolated temporary candidate worktree merge against `manifest.land_branch`,
//!    automatic execution of declared `generators` (committing refreshed
//!    artifacts when changed), and minimal gate `verifyCmd`.
//! 4. Atomic crash-recoverable publication onto `manifest.land_branch` via
//!    [`publication::land_delivered_verified`] with ancestry proof, followed by
//!    safe cleanup of clean linked writer worktrees and merged branches.
//! 5. Coalesced Release Train with **zero debounce timers or magic constants**:
//!    executes `shipCmd` strictly on the exact queue-drained state predicate
//!    (`no_ready_pending && head != last_shipped_head`), then re-checks the
//!    queue immediately after shipping for concurrent arrivals under a
//!    linearizable `driver_lock -> state_lock` handoff.
//! 6. On-demand LLM exception handler: **only** on genuine 3-way merge conflict,
//!    generator/verification failure, ship rollback, or failed tool self-rebuild
//!    emits a structured [`ResolverPacketV1`] (with both sides' commit intents,
//!    conflict hunks or failing command/rollback receipt, and `resumeCommand`)
//!    and invokes the optional configured `resolverHook` executable.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fs2::FileExt;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::generated_delivery_manifest::{
    CommitSummaryV1, DeliveryManifestV1, DeliveryStateV1, PostLandPolicy, ResolverKind,
    ResolverPacketV1, SCHEMA_VERSION, SELF_REBUILD_ENV_SENTINEL, STATE_FILENAME,
};

use crate::delivery_manifest::load_manifest;
use crate::error::{ProjectError, ProjectResult};
use crate::git_landing_engine::{
    bl_common_dir, bl_is_ancestor, cl_git, cl_rev, publication,
    queue::{LandingQueue, QueueLease},
    TempDirGuard,
};
use crate::git_lanes_engine::{
    git_output_with_input_bounded_opts, BoundedSubprocessOptions,
    METADATA_SUBPROCESS_MAX_OUTPUT_BYTES,
};
use crate::landing_source_pin::{self, SourcePin};
use crate::radar_queue_core::mq_fingerprint;
use crate::state_file;
use crate::workspace_meta::{wt_main_worktree, wt_worktree_with_branch};
use crate::worktree_prune::{
    current_caller_cwd, live_process_cwds, reclaim_verified_linked_worktree,
    ExpectedWorktreeTarget, LinkedWorktreeRemoval, PreRemovalContext,
};

const STATE_STORE_KIND: &str = "delivery-state";
const SHIP_BLOCK_KEY: &str = "__ship__";
const TOOL_BLOCK_KEY: &str = "__tool__";

/// Execution options for `deliver` and `drain-delivery`.
#[derive(Debug, Clone)]
pub struct DeliveryOptions {
    pub manifest_path: Option<PathBuf>,
    pub allow_self_rebuild: bool,
    pub retry_ship: bool,
    pub cli_args: Vec<String>,
}

impl Default for DeliveryOptions {
    fn default() -> Self {
        Self {
            manifest_path: None,
            allow_self_rebuild: true,
            retry_ship: false,
            cli_args: Vec::new(),
        }
    }
}

/// Result of re-executing a freshly rebuilt binary after `ToolStale`.
#[derive(Debug, Clone)]
pub struct ReexecResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Dependency-injection seam for `ToolStale` detection and single-shot
/// self-rebuild + re-exec (keeps tests deterministic without compiling Cargo).
pub trait SelfRebuildHooks {
    fn check_source_pin(&self, checkout: &Path) -> ProjectResult<Value>;
    fn locate_rebuilt_binary(
        &self,
        checkout: &Path,
        env: &HashMap<String, String>,
    ) -> ProjectResult<PathBuf>;
    fn reexec_binary(
        &self,
        binary: &Path,
        cli_args: &[String],
        env: &HashMap<String, String>,
    ) -> ProjectResult<ReexecResult>;
}

/// Production `SelfRebuildHooks` backed by `landing_source_pin` and process
/// execution of the freshly built `tofu-project-cli`.
pub struct DefaultSelfRebuildHooks;

impl SelfRebuildHooks for DefaultSelfRebuildHooks {
    fn check_source_pin(&self, checkout: &Path) -> ProjectResult<Value> {
        landing_source_pin::verify_for_operation(checkout, &SourcePin::running())
    }

    fn locate_rebuilt_binary(
        &self,
        checkout: &Path,
        env: &HashMap<String, String>,
    ) -> ProjectResult<PathBuf> {
        let mut candidates = Vec::new();
        if let Some(target_dir) = env.get("CARGO_TARGET_DIR").filter(|v| !v.trim().is_empty()) {
            candidates.push(PathBuf::from(target_dir).join("release/tofu-project-cli"));
        }
        candidates.push(checkout.join("target/release/tofu-project-cli"));
        if let Ok(exe) = std::env::current_exe() {
            candidates.push(exe);
        }
        candidates
            .into_iter()
            .find(|path| path.is_file())
            .ok_or_else(|| {
                ProjectError::not_found(
                    "rebuilt tofu-project-cli binary not found after toolRebuildCmd",
                )
            })
    }

    fn reexec_binary(
        &self,
        binary: &Path,
        cli_args: &[String],
        env: &HashMap<String, String>,
    ) -> ProjectResult<ReexecResult> {
        let mut cmd = Command::new(binary);
        cmd.args(cli_args);
        cmd.env_clear();
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd.env(SELF_REBUILD_ENV_SENTINEL, "1");
        cmd.stdin(Stdio::null());
        let output = git_output_with_input_bounded_opts(
            &mut cmd,
            None,
            BoundedSubprocessOptions {
                timeout: Duration::MAX,
                max_output_bytes: METADATA_SUBPROCESS_MAX_OUTPUT_BYTES,
                fail_on_stdout_truncate: true,
                discard_stdout: false,
            },
        )
        .map_err(|err| {
            ProjectError::os(format!(
                "failed to re-exec rebuilt binary {}: {err}",
                binary.display()
            ))
        })?;
        Ok(ReexecResult {
            exit_code: output.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

struct StateLease(File);

impl Drop for StateLease {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.0);
    }
}

/// RAII temporary detached candidate worktree removed cleanly on drop.
struct CandidateWorktree<'a> {
    checkout: &'a Path,
    env: &'a HashMap<String, String>,
    _guard: TempDirGuard,
    repo_dir: PathBuf,
}

impl<'a> CandidateWorktree<'a> {
    fn create(
        checkout: &'a Path,
        source_tip: &str,
        env: &'a HashMap<String, String>,
    ) -> ProjectResult<Self> {
        let guard = TempDirGuard::new("tofu-delivery-cand-")?;
        let repo_dir = guard.path().join("repo");
        let repo_str = repo_dir.to_string_lossy().into_owned();
        cl_git(
            checkout,
            &[
                "worktree", "add", "--quiet", "--detach", "--", &repo_str, source_tip,
            ],
            env,
            &[],
            None,
            true,
        )?;
        Ok(Self {
            checkout,
            env,
            _guard: guard,
            repo_dir,
        })
    }

    fn path(&self) -> &Path {
        &self.repo_dir
    }
}

impl Drop for CandidateWorktree<'_> {
    fn drop(&mut self) {
        let repo_str = self.repo_dir.to_string_lossy().into_owned();
        let _ = cl_git(
            self.checkout,
            &["worktree", "remove", "--force", "--", &repo_str],
            self.env,
            &[],
            None,
            false,
        );
        let _ = cl_git(
            self.checkout,
            &["worktree", "prune"],
            self.env,
            &[],
            None,
            false,
        );
    }
}

struct ShellOutput {
    exit_code: i32,
    stdout: String,
    stderr: String,
}

#[derive(Default)]
struct RunSummary {
    landed: Vec<Value>,
    already_merged: Vec<Value>,
    blocked: Vec<Value>,
    cleanups: Vec<Value>,
    ships: Vec<Value>,
    ship_blocked: bool,
    self_rebuilt: bool,
}

/// Deterministic project delivery harness bound to one target checkout and its
/// declarative `tofu.delivery.json` manifest.
pub struct DeliveryHarness {
    checkout: PathBuf,
    common: PathBuf,
    manifest: DeliveryManifestV1,
    manifest_path: PathBuf,
    state_path: PathBuf,
    queue: LandingQueue,
    env: HashMap<String, String>,
}

impl DeliveryHarness {
    /// Open the delivery harness for `checkout`, validating `tofu.delivery.json`
    /// and verifying that `checkout` has `manifest.land_branch` checked out.
    pub fn open(
        checkout: &Path,
        manifest_path: Option<&Path>,
        env: HashMap<String, String>,
    ) -> ProjectResult<Self> {
        let checkout = checkout.canonicalize()?;
        let (manifest, resolved_manifest) = load_manifest(&checkout, manifest_path, &env)?;
        let common = bl_common_dir(&checkout, &env)?;
        let expected_ref = format!("refs/heads/{}", manifest.land_branch);
        let current_ref = LandingQueue::current_branch_of(&checkout, &env)?;
        if current_ref != expected_ref {
            return Err(ProjectError::value(format!(
                "delivery target checkout {} is on {current_ref}, but manifest {} declares landBranch {:?}",
                checkout.display(),
                resolved_manifest.display(),
                manifest.land_branch
            )));
        }
        let queue = LandingQueue::open(&checkout, env.clone())?;
        let state_path = common.join(STATE_FILENAME);
        Ok(Self {
            checkout,
            common,
            manifest,
            manifest_path: resolved_manifest,
            state_path,
            queue,
            env,
        })
    }

    pub fn manifest(&self) -> &DeliveryManifestV1 {
        &self.manifest
    }

    pub fn checkout(&self) -> &Path {
        &self.checkout
    }

    pub fn common_dir(&self) -> &Path {
        &self.common
    }

    /// Inspect current delivery manifest, queue state, persisted release-train
    /// state, and whether an unshipped head is awaiting coalesced shipping.
    pub fn status(&self) -> ProjectResult<Value> {
        let queue_doc = self.queue.status()?;
        let state = self.load_state()?;
        let head = self.current_target_head()?;
        let ready = self.ready_records_from(&queue_doc, &head)?;
        let pending_ship = self.evaluate_ship_predicate(&state, &head, ready.is_empty(), false);
        Ok(json!({
            "status": "ok",
            "checkout": self.checkout,
            "repository": self.common,
            "manifestPath": self.manifest_path,
            "manifest": self.manifest,
            "currentHead": head,
            "readyQueueCount": ready.len(),
            "pendingShip": pending_ship,
            "queue": queue_doc,
            "deliveryState": state,
        }))
    }

    /// Enqueue `branch` into `LandingQueue` and drive the deterministic delivery
    /// train if no other driver currently holds `driver_lock`.
    ///
    /// If another driver is already draining or shipping, returns immediately
    /// with `status: "queued", driverActive: true`; the active driver is
    /// guaranteed to pick up this submission before releasing its lock.
    pub fn deliver(
        &self,
        branch: &str,
        owner: &str,
        user_id: i64,
        opts: &DeliveryOptions,
    ) -> ProjectResult<Value> {
        self.deliver_with_hooks(branch, owner, user_id, opts, &DefaultSelfRebuildHooks)
    }

    pub fn deliver_with_hooks(
        &self,
        branch: &str,
        owner: &str,
        user_id: i64,
        opts: &DeliveryOptions,
        hooks: &dyn SelfRebuildHooks,
    ) -> ProjectResult<Value> {
        if let Some(early) = self.ensure_fresh_binary_or_reexec(opts, hooks)? {
            return Ok(early);
        }
        let submitted = self.queue.submit(branch, owner, user_id)?;
        match self.queue.try_acquire_driver_lock() {
            Ok(driver_lease) => {
                let mut receipt = self.drive_locked(driver_lease, opts)?;
                if let Some(obj) = receipt.as_object_mut() {
                    obj.insert("submitted".into(), submitted);
                }
                Ok(receipt)
            }
            Err(ProjectError::WorkspaceBusy(_)) => Ok(json!({
                "status": "queued",
                "driverActive": true,
                "branch": branch,
                "sourceTip": submitted["sourceTip"],
                "submitted": submitted,
            })),
            Err(err) => Err(err),
        }
    }

    /// Drain all currently ready intents in `LandingQueue` and execute at most
    /// one coalesced `shipCmd` once the queue drains (re-checking immediately
    /// after shipping for concurrent arrivals).
    pub fn drain(&self, opts: &DeliveryOptions) -> ProjectResult<Value> {
        self.drain_with_hooks(opts, &DefaultSelfRebuildHooks)
    }

    pub fn drain_with_hooks(
        &self,
        opts: &DeliveryOptions,
        hooks: &dyn SelfRebuildHooks,
    ) -> ProjectResult<Value> {
        if let Some(early) = self.ensure_fresh_binary_or_reexec(opts, hooks)? {
            return Ok(early);
        }
        let driver_lease = self.queue.try_acquire_driver_lock()?;
        self.drive_locked(driver_lease, opts)
    }

    /// Stage A: verify running binary against checkout source pin; on
    /// `ToolStale`, perform a single deterministic self-rebuild + re-exec
    /// guarded by `TOFU_DELIVERY_SELF_REBUILT`.
    fn ensure_fresh_binary_or_reexec(
        &self,
        opts: &DeliveryOptions,
        hooks: &dyn SelfRebuildHooks,
    ) -> ProjectResult<Option<Value>> {
        match hooks.check_source_pin(&self.checkout) {
            Ok(_) => {
                self.clear_blocked_packet(TOOL_BLOCK_KEY)?;
                Ok(None)
            }
            Err(ProjectError::ToolStale { message, details }) => {
                if !opts.allow_self_rebuild {
                    return Err(ProjectError::tool_stale(message, details));
                }
                let head = self.current_target_head().unwrap_or_default();
                let rebuild_cmd = self
                    .manifest
                    .tool_rebuild_cmd
                    .as_deref()
                    .unwrap_or(landing_source_pin::REBUILD);
                let already_rebuilt = self
                    .env
                    .get(SELF_REBUILD_ENV_SENTINEL)
                    .is_some_and(|v| !v.trim().is_empty());
                if already_rebuilt {
                    let packet = self.build_resolver_packet(
                        ResolverKind::ToolRebuildFailed,
                        None,
                        None,
                        None,
                        None,
                        &head,
                        None,
                        Vec::new(),
                        Vec::new(),
                        None,
                        Some(rebuild_cmd.to_owned()),
                        Some(1),
                        String::new(),
                        format!(
                            "binary remained stale after single self-rebuild ({SELF_REBUILD_ENV_SENTINEL}=1): {message}"
                        ),
                        None,
                        format!(
                            "tofu-project-cli drain-delivery --into {}",
                            self.checkout.display()
                        ),
                    );
                    let dispatch = self.record_and_dispatch_packet(TOOL_BLOCK_KEY, &packet)?;
                    return Ok(Some(json!({
                        "status": "blocked",
                        "reason": "tool_rebuild_failed",
                        "selfRebuilt": false,
                        "resolverPackets": [packet],
                        "resolverDispatches": dispatch.into_iter().collect::<Vec<_>>(),
                    })));
                }
                let mut cmd_env = self.base_command_env(&head);
                cmd_env.insert("TOFU_DELIVERY_STALE_REASON".into(), message.clone());
                let rebuild_out = run_shell_command(&self.checkout, rebuild_cmd, &cmd_env, None)?;
                if rebuild_out.exit_code != 0 {
                    let packet = self.build_resolver_packet(
                        ResolverKind::ToolRebuildFailed,
                        None,
                        None,
                        None,
                        None,
                        &head,
                        None,
                        Vec::new(),
                        Vec::new(),
                        None,
                        Some(rebuild_cmd.to_owned()),
                        Some(rebuild_out.exit_code),
                        rebuild_out.stdout,
                        rebuild_out.stderr,
                        None,
                        format!(
                            "tofu-project-cli drain-delivery --into {}",
                            self.checkout.display()
                        ),
                    );
                    let dispatch = self.record_and_dispatch_packet(TOOL_BLOCK_KEY, &packet)?;
                    return Ok(Some(json!({
                        "status": "blocked",
                        "reason": "tool_rebuild_failed",
                        "selfRebuilt": false,
                        "resolverPackets": [packet],
                        "resolverDispatches": dispatch.into_iter().collect::<Vec<_>>(),
                    })));
                }
                let rebuilt_bin = match hooks.locate_rebuilt_binary(&self.checkout, &self.env) {
                    Ok(path) => path,
                    Err(err) => {
                        let packet = self.build_resolver_packet(
                            ResolverKind::ToolRebuildFailed,
                            None,
                            None,
                            None,
                            None,
                            &head,
                            None,
                            Vec::new(),
                            Vec::new(),
                            None,
                            Some(rebuild_cmd.to_owned()),
                            Some(1),
                            rebuild_out.stdout,
                            err.to_string(),
                            None,
                            format!(
                                "tofu-project-cli drain-delivery --into {}",
                                self.checkout.display()
                            ),
                        );
                        let dispatch = self.record_and_dispatch_packet(TOOL_BLOCK_KEY, &packet)?;
                        return Ok(Some(json!({
                            "status": "blocked",
                            "reason": "tool_rebuild_failed",
                            "selfRebuilt": false,
                            "resolverPackets": [packet],
                            "resolverDispatches": dispatch.into_iter().collect::<Vec<_>>(),
                        })));
                    }
                };
                let reexec = hooks.reexec_binary(&rebuilt_bin, &opts.cli_args, &self.env)?;
                if let Ok(mut parsed) = serde_json::from_str::<Value>(reexec.stdout.trim()) {
                    if let Some(obj) = parsed.as_object_mut() {
                        obj.insert("selfRebuilt".into(), json!(true));
                        obj.insert("rebuiltBinary".into(), json!(rebuilt_bin));
                        obj.insert("reexecExitCode".into(), json!(reexec.exit_code));
                    }
                    return Ok(Some(parsed));
                }
                if reexec.exit_code == 0 {
                    Ok(Some(json!({
                        "status": "ok",
                        "selfRebuilt": true,
                        "rebuiltBinary": rebuilt_bin,
                        "reexecExitCode": 0,
                        "stdout": reexec.stdout,
                    })))
                } else {
                    let packet = self.build_resolver_packet(
                        ResolverKind::ToolRebuildFailed,
                        None,
                        None,
                        None,
                        None,
                        &head,
                        None,
                        Vec::new(),
                        Vec::new(),
                        None,
                        Some(rebuilt_bin.to_string_lossy().into_owned()),
                        Some(reexec.exit_code),
                        reexec.stdout,
                        reexec.stderr,
                        None,
                        format!(
                            "tofu-project-cli drain-delivery --into {}",
                            self.checkout.display()
                        ),
                    );
                    let dispatch = self.record_and_dispatch_packet(TOOL_BLOCK_KEY, &packet)?;
                    Ok(Some(json!({
                        "status": "blocked",
                        "reason": "tool_rebuild_failed",
                        "selfRebuilt": true,
                        "rebuiltBinary": rebuilt_bin,
                        "resolverPackets": [packet],
                        "resolverDispatches": dispatch.into_iter().collect::<Vec<_>>(),
                    })))
                }
            }
            Err(err) => Err(err),
        }
    }

    /// Linearizable driver loop holding `driver_lock`:
    /// drains every ready queue record, executes one coalesced `shipCmd` when
    /// the queue is empty and unshipped commits exist, immediately re-checks
    /// for concurrent arrivals after shipping, and performs lock-ordered
    /// release (`driver_lock -> state_lock -> recheck -> drop driver -> drop state`)
    /// so no concurrent submission is ever lost.
    fn drive_locked(
        &self,
        driver_lease: QueueLease,
        opts: &DeliveryOptions,
    ) -> ProjectResult<Value> {
        let mut driver_lease = Some(driver_lease);
        let mut summary = RunSummary::default();
        let mut packets: Vec<ResolverPacketV1> = Vec::new();
        let mut dispatches: Vec<Value> = Vec::new();
        let mut retry_ship = opts.retry_ship;

        loop {
            // 1. Drain all currently ready queue records in FIFO order.
            self.drain_ready_pass(&mut summary, &mut packets, &mut dispatches)?;

            // 2. If new ready records arrived while landing, keep coalescing!
            let ready_before_ship = self.ready_records_for_current_head()?;
            if ready_before_ship.iter().any(|r| {
                let b = r["branch"].as_str().unwrap_or_default();
                let s = r["sourceTip"].as_str().unwrap_or_default();
                !summary.blocked.iter().any(|blk| {
                    blk["branch"].as_str() == Some(b) && blk["sourceTip"].as_str() == Some(s)
                })
            }) {
                continue;
            }

            // 3. Exact queue-drained coalesced ship check (zero debounce/sleep).
            let state = self.load_state()?;
            let head = self.current_target_head()?;
            if self.evaluate_ship_predicate(&state, &head, true, retry_ship) {
                retry_ship = false;
                let shipped_ok = self.run_coalesced_ship(
                    &state,
                    &head,
                    &mut summary,
                    &mut packets,
                    &mut dispatches,
                )?;
                if shipped_ok && self.has_unseen_ready_records(&summary)? {
                    // Concurrent arrival during `shipCmd`: immediately drain next batch!
                    continue;
                }
            }

            // 4. Linearizable lock-ordered shutdown check:
            //    Acquire `state_lock` while still holding `driver_lock`.
            let state_lease = self.queue.acquire_state_lock()?;
            let head = self.current_target_head()?;
            let has_ready = self.has_unseen_ready_records(&summary)?;
            let current_state = self.load_state()?;
            let needs_ship = !summary.ship_blocked
                && self.evaluate_ship_predicate(&current_state, &head, !has_ready, false);
            if has_ready || needs_ship {
                drop(state_lease);
                continue;
            }
            // Drop `driver_lock` BEFORE `state_lock` so any submitter that
            // completes its `state_lock` section after us is guaranteed to
            // observe `driver_lock` free.
            drop(driver_lease.take());
            drop(state_lease);
            break;
        }

        let final_head = self.current_target_head()?;
        let final_state = self.load_state()?;
        let status = if summary.ship_blocked
            || (!summary.blocked.is_empty()
                && summary.landed.is_empty()
                && summary.ships.is_empty())
        {
            "blocked"
        } else if !summary.blocked.is_empty() {
            "partial"
        } else {
            "ok"
        };
        Ok(json!({
            "status": status,
            "checkout": self.checkout,
            "landBranch": self.manifest.land_branch,
            "head": final_head,
            "selfRebuilt": summary.self_rebuilt,
            "landed": summary.landed,
            "alreadyMerged": summary.already_merged,
            "blocked": summary.blocked,
            "cleanups": summary.cleanups,
            "ships": summary.ships,
            "shipCount": summary.ships.len(),
            "shipBlocked": summary.ship_blocked,
            "resolverPackets": packets,
            "resolverDispatches": dispatches,
            "deliveryState": final_state,
        }))
    }

    fn drain_ready_pass(
        &self,
        summary: &mut RunSummary,
        packets: &mut Vec<ResolverPacketV1>,
        dispatches: &mut Vec<Value>,
    ) -> ProjectResult<()> {
        let interrupted = self.queue.pending_publication_path().try_exists()?;
        if interrupted {
            let recovered = publication::recover(&self.checkout, &self.env)?;
            if !matches!(
                recovered["status"].as_str(),
                Some("no_pending_landing" | "landed")
            ) {
                return Err(ProjectError::runtime(format!(
                    "cannot recover interrupted landing in {}: {recovered}",
                    self.checkout.display()
                )));
            }
        }
        let target_ref = format!("refs/heads/{}", self.manifest.land_branch);
        if LandingQueue::current_branch_of(&self.checkout, &self.env)? != target_ref {
            return Err(ProjectError::runtime(format!(
                "delivery target checkout {} changed branches away from {target_ref}",
                self.checkout.display()
            )));
        }
        let (verified_top, verified_index) = publication::checkout(&self.checkout, &self.env)?;
        // Track `(branch, source_tip)` pairs already diagnosed as blocked during
        // this drain pass so an unrelated merge advancing `landBranch` does not
        // re-evaluate or re-dispatch the same unfixed conflict in the same pass.
        let mut blocked_this_pass: HashSet<(String, String)> = HashSet::new();

        loop {
            let records = self.queue.pending_records()?;
            if records.is_empty() {
                break;
            }
            let head = self.current_target_head()?;
            let mut processed_any = false;
            for record in records {
                let branch = record["branch"].as_str().unwrap_or_default();
                let source_tip = record["sourceTip"].as_str().unwrap_or_default();
                let owner = record["owner"].as_str().map(str::to_owned);
                let owner_user_id = record["ownerUserId"].as_i64();
                if branch.is_empty() || source_tip.is_empty() {
                    continue;
                }
                if blocked_this_pass.contains(&(branch.to_owned(), source_tip.to_owned())) {
                    continue;
                }
                let fp = mq_fingerprint(&head, source_tip, "");
                if record["state"].as_str() == Some("blocked")
                    && record["fingerprint"].as_str() == Some(fp.as_str())
                {
                    continue;
                }
                if !matches!(source_tip.len(), 40 | 64)
                    || !source_tip.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Err(ProjectError::value(format!(
                        "invalid commit ID {source_tip:?} for queued branch {branch:?}"
                    )));
                }
                processed_any = true;
                let blocked_before = summary.blocked.len();
                self.process_single_record(
                    &verified_top,
                    &verified_index,
                    &target_ref,
                    &record,
                    branch,
                    source_tip,
                    owner.as_deref(),
                    owner_user_id,
                    summary,
                    packets,
                    dispatches,
                )?;
                if summary.blocked.len() > blocked_before {
                    blocked_this_pass.insert((branch.to_owned(), source_tip.to_owned()));
                }
                // Re-read pending records from top so any newly arrived
                // commits or moved target HEAD are seen immediately.
                break;
            }
            if !processed_any {
                break;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn process_single_record(
        &self,
        verified_top: &str,
        verified_index: &Path,
        target_ref: &str,
        record: &Value,
        branch: &str,
        source_tip: &str,
        owner: Option<&str>,
        owner_user_id: Option<i64>,
        summary: &mut RunSummary,
        packets: &mut Vec<ResolverPacketV1>,
        dispatches: &mut Vec<Value>,
    ) -> ProjectResult<()> {
        let target_head = self.current_target_head()?;
        // Fast path: already contained in land_branch.
        if source_tip == target_head
            || bl_is_ancestor(&self.checkout, source_tip, &target_head, &self.env)?
        {
            self.queue
                .settle_record(record, &json!({"status": "already-merged"}), &target_head)?;
            self.clear_blocked_packet(branch)?;
            if self.manifest.cleanup_worktree {
                let cleanup = self.cleanup_branch_and_worktree(branch, source_tip)?;
                summary.cleanups.push(cleanup);
            }
            summary.already_merged.push(json!({
                "branch": branch,
                "sourceTip": source_tip,
                "targetHead": target_head,
            }));
            return Ok(());
        }

        // Prepare isolated temporary candidate worktree at `source_tip`.
        let candidate = CandidateWorktree::create(&self.checkout, source_tip, &self.env)?;
        let cand_path = candidate.path();
        let author_flags = self.commit_identity_args(cand_path);

        // 1. Deterministic 3-way merge of `target_head` into candidate.
        let mut merge_args: Vec<&str> = Vec::new();
        for flag in &author_flags {
            merge_args.push(flag.as_str());
        }
        merge_args.extend(["merge", "--no-edit", &target_head]);
        let merge_out = cl_git(cand_path, &merge_args, &self.env, &[], None, false)?;
        if merge_out.code != 0 {
            let conflict_paths = self.unmerged_paths(cand_path)?;
            let conflict_diff = self.conflict_diff(cand_path)?;
            let _ = cl_git(
                cand_path,
                &["merge", "--abort"],
                &self.env,
                &[],
                None,
                false,
            );
            drop(candidate);

            let source_intent = self.commit_summary(source_tip).ok();
            let target_intent = self.target_intents_since_base(source_tip, &target_head);
            let reason = format!(
                "merge conflict merging {} into {}",
                branch, self.manifest.land_branch
            );
            let block_result = json!({
                "status": "blocked",
                "reason": reason,
                "conflict_stages": conflict_paths.join("\n"),
                "paths": conflict_paths,
            });
            self.queue
                .settle_record(record, &block_result, &target_head)?;

            let packet = self.build_resolver_packet(
                ResolverKind::MergeConflict,
                Some(branch.to_owned()),
                owner.map(str::to_owned),
                owner_user_id,
                Some(source_tip.to_owned()),
                &target_head,
                source_intent,
                target_intent,
                conflict_paths.clone(),
                Some(conflict_diff),
                Some(format!("git merge --no-edit {target_head}")),
                Some(merge_out.code),
                merge_out.stdout_str(),
                merge_out.stderr_str(),
                None,
                self.resume_deliver_command(branch, owner, owner_user_id),
            );
            let dispatch = self.record_and_dispatch_packet(branch, &packet)?;
            summary.blocked.push(json!({
                "branch": branch,
                "sourceTip": source_tip,
                "targetHead": target_head,
                "kind": ResolverKind::MergeConflict.as_str(),
                "packetId": packet.packet_id,
                "conflictPaths": conflict_paths,
            }));
            packets.push(packet);
            if let Some(d) = dispatch {
                dispatches.push(d);
            }
            return Ok(());
        }

        // 2. Run declared generators in candidate worktree.
        let mut cmd_env = self.candidate_command_env(cand_path, branch, source_tip, &target_head);
        for gen_cmd in &self.manifest.generators {
            let gen_out = run_shell_command(cand_path, gen_cmd, &cmd_env, None)?;
            if gen_out.exit_code != 0 {
                drop(candidate);
                return self.record_verify_failure(
                    record,
                    branch,
                    source_tip,
                    owner,
                    owner_user_id,
                    &target_head,
                    gen_cmd,
                    gen_out,
                    summary,
                    packets,
                    dispatches,
                );
            }
        }
        // Commit any regenerated files cleanly on top of the candidate commit.
        let status_after_gen = cl_git(
            cand_path,
            &["status", "--porcelain"],
            &self.env,
            &[],
            None,
            true,
        )?
        .stdout_str();
        let mut generated_commit = None;
        if !status_after_gen.trim().is_empty() {
            cl_git(cand_path, &["add", "-A"], &self.env, &[], None, true)?;
            let mut commit_args: Vec<&str> = Vec::new();
            for flag in &author_flags {
                commit_args.push(flag.as_str());
            }
            let msg = format!("chore(delivery): refresh generated artifacts for {branch}");
            commit_args.extend(["commit", "--quiet", "-m", &msg]);
            cl_git(cand_path, &commit_args, &self.env, &[], None, true)?;
            generated_commit = Some(cl_rev(cand_path, "HEAD", &self.env)?);
        }

        // 3. Run minimal verification gate in candidate worktree.
        if let Some(verify_cmd) = self.manifest.verify_cmd.as_deref() {
            let cand_head_now = cl_rev(cand_path, "HEAD", &self.env)?;
            cmd_env.insert("TOFU_DELIVERY_CANDIDATE_HEAD".into(), cand_head_now);
            let verify_out = run_shell_command(cand_path, verify_cmd, &cmd_env, None)?;
            if verify_out.exit_code != 0 {
                drop(candidate);
                return self.record_verify_failure(
                    record,
                    branch,
                    source_tip,
                    owner,
                    owner_user_id,
                    &target_head,
                    verify_cmd,
                    verify_out,
                    summary,
                    packets,
                    dispatches,
                );
            }
        }

        let candidate_tip = cl_rev(cand_path, "HEAD", &self.env)?;
        // Drop temp candidate worktree BEFORE atomic publication onto checkout.
        drop(candidate);

        // 4. Atomic crash-recoverable publication onto `manifest.land_branch`.
        let pub_result = publication::land_delivered_verified(
            verified_top,
            verified_index,
            target_ref,
            branch,
            &candidate_tip,
            &self.env,
        )?;
        match pub_result["status"].as_str() {
            Some("replan") => {
                // `land_branch` HEAD moved concurrently during candidate prep;
                // leave record pending so the outer loop replans immediately.
                Ok(())
            }
            Some("landed") => {
                let new_head = cl_rev(&self.checkout, target_ref, &self.env)?;
                if new_head.is_empty()
                    || !bl_is_ancestor(&self.checkout, source_tip, &new_head, &self.env)?
                    || !bl_is_ancestor(&self.checkout, &candidate_tip, &new_head, &self.env)?
                {
                    return Err(ProjectError::runtime(format!(
                        "delivery of {branch} reported landed but ancestry check failed (source={source_tip}, candidate={candidate_tip}, head={new_head})"
                    )));
                }
                let attempted_head = pub_result["previous_head"].as_str().unwrap_or(&target_head);
                self.queue
                    .settle_record(record, &pub_result, attempted_head)?;
                self.record_landed_head(branch, &new_head)?;
                if self.manifest.cleanup_worktree {
                    let cleanup = self.cleanup_branch_and_worktree(branch, source_tip)?;
                    summary.cleanups.push(cleanup);
                }
                summary.landed.push(json!({
                    "branch": branch,
                    "sourceTip": source_tip,
                    "candidateTip": candidate_tip,
                    "generatedCommit": generated_commit,
                    "previousHead": attempted_head,
                    "commit": new_head,
                }));
                Ok(())
            }
            Some("already-merged") => {
                self.queue
                    .settle_record(record, &pub_result, &target_head)?;
                self.clear_blocked_packet(branch)?;
                if self.manifest.cleanup_worktree {
                    let cleanup = self.cleanup_branch_and_worktree(branch, source_tip)?;
                    summary.cleanups.push(cleanup);
                }
                summary.already_merged.push(json!({
                    "branch": branch,
                    "sourceTip": source_tip,
                    "targetHead": target_head,
                }));
                Ok(())
            }
            _ => {
                let reason = pub_result["reason"]
                    .as_str()
                    .unwrap_or("publication refused")
                    .to_owned();
                let conflict_paths: Vec<String> = pub_result["paths"]
                    .as_array()
                    .or_else(|| pub_result["remaining"].as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let attempted_head = pub_result["previous_head"].as_str().unwrap_or(&target_head);
                self.queue
                    .settle_record(record, &pub_result, attempted_head)?;
                let source_intent = self.commit_summary(source_tip).ok();
                let target_intent = self.target_intents_since_base(source_tip, &target_head);
                let packet = self.build_resolver_packet(
                    ResolverKind::MergeConflict,
                    Some(branch.to_owned()),
                    owner.map(str::to_owned),
                    owner_user_id,
                    Some(source_tip.to_owned()),
                    &target_head,
                    source_intent,
                    target_intent,
                    conflict_paths.clone(),
                    None,
                    None,
                    Some(1),
                    pub_result.to_string(),
                    reason.clone(),
                    None,
                    self.resume_deliver_command(branch, owner, owner_user_id),
                );
                let dispatch = self.record_and_dispatch_packet(branch, &packet)?;
                summary.blocked.push(json!({
                    "branch": branch,
                    "sourceTip": source_tip,
                    "targetHead": target_head,
                    "kind": ResolverKind::MergeConflict.as_str(),
                    "packetId": packet.packet_id,
                    "reason": reason,
                    "conflictPaths": conflict_paths,
                }));
                packets.push(packet);
                if let Some(d) = dispatch {
                    dispatches.push(d);
                }
                Ok(())
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record_verify_failure(
        &self,
        record: &Value,
        branch: &str,
        source_tip: &str,
        owner: Option<&str>,
        owner_user_id: Option<i64>,
        target_head: &str,
        command: &str,
        out: ShellOutput,
        summary: &mut RunSummary,
        packets: &mut Vec<ResolverPacketV1>,
        dispatches: &mut Vec<Value>,
    ) -> ProjectResult<()> {
        let reason = format!(
            "verification command failed (exit {}): {command}",
            out.exit_code
        );
        let block_result = json!({
            "status": "blocked",
            "reason": reason,
            "paths": [],
        });
        self.queue
            .settle_record(record, &block_result, target_head)?;
        let source_intent = self.commit_summary(source_tip).ok();
        let target_intent = self.target_intents_since_base(source_tip, target_head);
        let packet = self.build_resolver_packet(
            ResolverKind::VerifyFailed,
            Some(branch.to_owned()),
            owner.map(str::to_owned),
            owner_user_id,
            Some(source_tip.to_owned()),
            target_head,
            source_intent,
            target_intent,
            Vec::new(),
            None,
            Some(command.to_owned()),
            Some(out.exit_code),
            out.stdout,
            out.stderr,
            None,
            self.resume_deliver_command(branch, owner, owner_user_id),
        );
        let dispatch = self.record_and_dispatch_packet(branch, &packet)?;
        summary.blocked.push(json!({
            "branch": branch,
            "sourceTip": source_tip,
            "targetHead": target_head,
            "kind": ResolverKind::VerifyFailed.as_str(),
            "packetId": packet.packet_id,
            "command": command,
            "exitCode": out.exit_code,
        }));
        packets.push(packet);
        if let Some(d) = dispatch {
            dispatches.push(d);
        }
        Ok(())
    }

    fn run_coalesced_ship(
        &self,
        state: &DeliveryStateV1,
        head: &str,
        summary: &mut RunSummary,
        packets: &mut Vec<ResolverPacketV1>,
        dispatches: &mut Vec<Value>,
    ) -> ProjectResult<bool> {
        let Some(ship_cmd) = self.manifest.ship_cmd.as_deref() else {
            return Ok(false);
        };
        let mut cmd_env = self.base_command_env(head);
        cmd_env.insert("TOFU_DELIVERY_HEAD".into(), head.to_owned());
        cmd_env.insert(
            "TOFU_DELIVERY_PREV_SHIPPED".into(),
            state.last_shipped_head.clone().unwrap_or_default(),
        );
        let out = run_shell_command(&self.checkout, ship_cmd, &cmd_env, None)?;
        let parsed_receipt = parse_json_object(&out.stdout);
        if out.exit_code == 0 {
            let receipt_map = parsed_receipt.unwrap_or_else(|| {
                let mut m = Map::new();
                m.insert("rawStdout".into(), Value::String(out.stdout.clone()));
                m
            });
            self.record_shipped_head(head, receipt_map.clone())?;
            summary.ships.push(json!({
                "status": "shipped",
                "head": head,
                "previousShippedHead": state.last_shipped_head,
                "receipt": receipt_map,
            }));
            Ok(true)
        } else {
            let target_intent = match state.last_shipped_head.as_deref() {
                Some(prev) if !prev.is_empty() => self.commit_range_summaries(prev, head),
                _ => self.commit_summary(head).into_iter().collect(),
            };
            let packet = self.build_resolver_packet(
                ResolverKind::ShipRollback,
                None,
                None,
                None,
                None,
                head,
                None,
                target_intent,
                Vec::new(),
                None,
                Some(ship_cmd.to_owned()),
                Some(out.exit_code),
                out.stdout,
                out.stderr,
                parsed_receipt,
                format!(
                    "tofu-project-cli drain-delivery --into {} --retry-ship",
                    self.checkout.display()
                ),
            );
            let dispatch = self.record_and_dispatch_packet(SHIP_BLOCK_KEY, &packet)?;
            summary.ship_blocked = true;
            summary.ships.push(json!({
                "status": "rollback_blocked",
                "head": head,
                "previousShippedHead": state.last_shipped_head,
                "exitCode": out.exit_code,
                "packetId": packet.packet_id,
            }));
            packets.push(packet);
            if let Some(d) = dispatch {
                dispatches.push(d);
            }
            Ok(false)
        }
    }

    /// Exact zero-hyperparameter Coalesced Release Train trigger predicate:
    /// - Policy must be `PostLandPolicy::CoalescedShip` with a non-empty `shipCmd`.
    /// - Queue must contain ZERO ready (unblocked) records (`queue_drained == true`).
    /// - Either a previously shipped head exists and differs from `current_head`,
    ///   or at least one branch has landed (`last_landed_head.is_some()`) and
    ///   nothing has shipped yet (`last_shipped_head.is_none()`).
    /// - No existing `ship_rollback` block pinned to this exact `current_head`
    ///   (unless caller explicitly passed `--retry-ship`).
    fn evaluate_ship_predicate(
        &self,
        state: &DeliveryStateV1,
        current_head: &str,
        queue_drained: bool,
        retry_ship: bool,
    ) -> bool {
        if !queue_drained
            || self.manifest.post_land_policy != PostLandPolicy::CoalescedShip
            || self.manifest.ship_cmd.is_none()
            || current_head.is_empty()
        {
            return false;
        }
        let unshipped = match (&state.last_landed_head, &state.last_shipped_head) {
            (_, Some(shipped)) => shipped != current_head,
            (Some(_), None) => true,
            (None, None) => false,
        };
        if !unshipped {
            return false;
        }
        if !retry_ship {
            if let Some(existing_ship_block) = state.blocked_packets.get(SHIP_BLOCK_KEY) {
                if existing_ship_block.target_head == current_head {
                    return false;
                }
            }
        }
        true
    }

    fn ready_records_for_current_head(&self) -> ProjectResult<Vec<Value>> {
        let doc = self.queue.status()?;
        let head = self.current_target_head()?;
        self.ready_records_from(&doc, &head)
    }

    fn has_unseen_ready_records(&self, summary: &RunSummary) -> ProjectResult<bool> {
        let ready = self.ready_records_for_current_head()?;
        Ok(ready.iter().any(|r| {
            let b = r["branch"].as_str().unwrap_or_default();
            let s = r["sourceTip"].as_str().unwrap_or_default();
            !summary.blocked.iter().any(|blk| {
                blk["branch"].as_str() == Some(b) && blk["sourceTip"].as_str() == Some(s)
            })
        }))
    }

    fn ready_records_from(&self, queue_doc: &Value, head: &str) -> ProjectResult<Vec<Value>> {
        let Some(records) = queue_doc["records"].as_object() else {
            return Ok(Vec::new());
        };
        let mut ready = Vec::new();
        for record in records.values() {
            let source_tip = record["sourceTip"].as_str().unwrap_or_default();
            if source_tip.is_empty() {
                continue;
            }
            let fp = mq_fingerprint(head, source_tip, "");
            if record["state"].as_str() == Some("blocked")
                && record["fingerprint"].as_str() == Some(fp.as_str())
            {
                continue;
            }
            ready.push(record.clone());
        }
        ready.sort_by_key(|r| r["submittedAt"].as_i64().unwrap_or_default());
        Ok(ready)
    }

    fn current_target_head(&self) -> ProjectResult<String> {
        let target_ref = format!("refs/heads/{}", self.manifest.land_branch);
        cl_rev(&self.checkout, &target_ref, &self.env)
    }

    fn cleanup_branch_and_worktree(&self, branch: &str, landed_tip: &str) -> ProjectResult<Value> {
        let branch_ref = format!("refs/heads/{branch}");
        let target_ref = format!("refs/heads/{}", self.manifest.land_branch);
        if branch_ref == target_ref {
            return Ok(json!({
                "branch": branch,
                "worktreeRemoved": false,
                "branchDeleted": false,
                "skippedReason": "refusing to clean up landBranch",
            }));
        }
        let mut worktree_removed = false;
        let mut removed_worktree_path: Option<String> = None;
        let mut skipped_reason: Option<String> = None;

        if let Some(raw_wt) = wt_worktree_with_branch(&self.common.to_string_lossy(), &branch_ref)?
        {
            let raw_wt_path = PathBuf::from(&raw_wt);
            let wt_path = raw_wt_path
                .canonicalize()
                .unwrap_or_else(|_| raw_wt_path.clone());
            let main_wt = PathBuf::from(wt_main_worktree(&self.common.to_string_lossy()));
            let main_wt = main_wt.canonicalize().unwrap_or(main_wt);
            if wt_path == self.checkout || wt_path == main_wt {
                skipped_reason = Some("refusing to remove target or main worktree".into());
            } else {
                let wt_head = cl_rev(&wt_path, "HEAD", &self.env).unwrap_or_default();
                let wt_dirty = cl_git(
                    &wt_path,
                    &["status", "--porcelain"],
                    &self.env,
                    &[],
                    None,
                    false,
                )
                .map(|o| !o.stdout_str().trim().is_empty())
                .unwrap_or(true);
                if wt_head != landed_tip {
                    skipped_reason = Some(
                        "linked worktree moved past landed commit; preserving unlanded work".into(),
                    );
                } else if wt_dirty {
                    skipped_reason =
                        Some("linked worktree has uncommitted edits; preserving user work".into());
                } else {
                    let expected_target = ExpectedWorktreeTarget {
                        branch_ref: Some(&branch_ref),
                        detached_oid: None,
                    };
                    let ctx = PreRemovalContext {
                        raw_path: &raw_wt_path,
                        wt_real: &wt_path,
                        main_checkout: &self.checkout,
                        git_common_dir: &self.common,
                        required_root: None,
                        also_accept_candidate_ref: false,
                        expected_target: Some(expected_target),
                        env: Some(&self.env),
                    };
                    let caller_cwd = current_caller_cwd();
                    let mut proc_cwds = live_process_cwds;
                    match reclaim_verified_linked_worktree(
                        &ctx,
                        caller_cwd.as_deref(),
                        &mut proc_cwds,
                    ) {
                        LinkedWorktreeRemoval::Removed { .. } => {
                            let _ = cl_git(
                                &self.checkout,
                                &["worktree", "prune"],
                                &self.env,
                                &[],
                                None,
                                false,
                            );
                            worktree_removed = true;
                            removed_worktree_path = Some(wt_path.to_string_lossy().into_owned());
                        }
                        LinkedWorktreeRemoval::Protected { reason, .. } => {
                            skipped_reason = Some(format!(
                                "linked worktree protected ({reason}); preserving worktree"
                            ));
                        }
                        LinkedWorktreeRemoval::Failed {
                            error,
                            spawn_error: true,
                            ..
                        } => {
                            return Err(ProjectError::runtime(error));
                        }
                        LinkedWorktreeRemoval::Failed {
                            error,
                            spawn_error: false,
                            ..
                        } => {
                            skipped_reason = Some(format!("git worktree remove refused: {error}"));
                        }
                    }
                }
            }
        }

        let mut branch_deleted = false;
        let current_branch_tip = cl_rev(&self.checkout, &branch_ref, &self.env).unwrap_or_default();
        if skipped_reason.is_none() && current_branch_tip == landed_tip {
            let del_out = cl_git(
                &self.checkout,
                &["branch", "-d", "--", branch],
                &self.env,
                &[],
                None,
                false,
            )?;
            if del_out.code == 0 {
                branch_deleted = true;
            } else {
                skipped_reason = Some(format!(
                    "git branch -d refused: {}",
                    del_out.stderr_str().trim()
                ));
            }
        } else if skipped_reason.is_none() && !current_branch_tip.is_empty() {
            skipped_reason = Some("branch ref moved past landed commit; preserving branch".into());
        }

        Ok(json!({
            "branch": branch,
            "worktreeRemoved": worktree_removed,
            "worktreePath": removed_worktree_path,
            "branchDeleted": branch_deleted,
            "skippedReason": skipped_reason,
        }))
    }

    fn state_lock(&self) -> ProjectResult<StateLease> {
        let file = crate::fs_compat::open_lockfile_nofollow(
            &self.common.join("tofu-delivery-state.lock"),
        )?;
        FileExt::lock_exclusive(&file)?;
        Ok(StateLease(file))
    }

    fn empty_state(&self) -> DeliveryStateV1 {
        DeliveryStateV1 {
            schema_version: SCHEMA_VERSION,
            land_branch: self.manifest.land_branch.clone(),
            last_landed_head: None,
            last_shipped_head: None,
            last_ship_at: None,
            last_ship_receipt: None,
            blocked_packets: BTreeMap::new(),
        }
    }

    fn load_state(&self) -> ProjectResult<DeliveryStateV1> {
        let loaded = state_file::load_document(
            &self.state_path,
            STATE_STORE_KIND,
            |bytes| {
                let state: DeliveryStateV1 =
                    serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
                if state.schema_version != SCHEMA_VERSION {
                    return Err(format!(
                        "unsupported delivery state schemaVersion {}",
                        state.schema_version
                    ));
                }
                Ok(state)
            },
            || self.empty_state(),
        )?;
        Ok(loaded.value)
    }

    fn save_state(&self, state: &DeliveryStateV1) -> ProjectResult<()> {
        let bytes = serde_json::to_vec_pretty(state)
            .map_err(|err| ProjectError::value(format!("serialize delivery state: {err}")))?;
        state_file::write_document(&self.state_path, STATE_STORE_KIND, &bytes)?;
        Ok(())
    }

    fn record_landed_head(&self, branch: &str, new_head: &str) -> ProjectResult<()> {
        let _lock = self.state_lock()?;
        let mut state = self.load_state()?;
        state.land_branch = self.manifest.land_branch.clone();
        state.last_landed_head = Some(new_head.to_owned());
        state.blocked_packets.remove(branch);
        if let Some(ship_pkt) = state.blocked_packets.get(SHIP_BLOCK_KEY) {
            if ship_pkt.target_head != new_head {
                state.blocked_packets.remove(SHIP_BLOCK_KEY);
            }
        }
        self.save_state(&state)
    }

    fn record_shipped_head(&self, head: &str, receipt: Map<String, Value>) -> ProjectResult<()> {
        let _lock = self.state_lock()?;
        let mut state = self.load_state()?;
        state.land_branch = self.manifest.land_branch.clone();
        state.last_shipped_head = Some(head.to_owned());
        state.last_ship_at = Some(now_secs());
        state.last_ship_receipt = Some(receipt);
        state.blocked_packets.remove(SHIP_BLOCK_KEY);
        self.save_state(&state)
    }

    fn clear_blocked_packet(&self, key: &str) -> ProjectResult<()> {
        let _lock = self.state_lock()?;
        let mut state = self.load_state()?;
        if state.blocked_packets.remove(key).is_some() {
            self.save_state(&state)?;
        }
        Ok(())
    }

    fn record_and_dispatch_packet(
        &self,
        key: &str,
        packet: &ResolverPacketV1,
    ) -> ProjectResult<Option<Value>> {
        let already_dispatched_same_cause = {
            let _lock = self.state_lock()?;
            let mut state = self.load_state()?;
            let duplicate = state.blocked_packets.get(key).is_some_and(|existing| {
                existing.kind == packet.kind
                    && existing.branch == packet.branch
                    && existing.source_tip == packet.source_tip
                    && existing.conflict_paths == packet.conflict_paths
                    && existing.command == packet.command
            });
            state.land_branch = self.manifest.land_branch.clone();
            state.blocked_packets.insert(key.to_owned(), packet.clone());
            self.save_state(&state)?;
            duplicate
        };
        if already_dispatched_same_cause {
            return Ok(None);
        }
        self.invoke_resolver_hook(packet)
    }

    fn invoke_resolver_hook(&self, packet: &ResolverPacketV1) -> ProjectResult<Option<Value>> {
        let Some(hook_cmd) = self.manifest.resolver_hook.as_deref() else {
            return Ok(None);
        };
        let payload = serde_json::to_vec(packet)
            .map_err(|err| ProjectError::value(format!("serialize ResolverPacket: {err}")))?;
        let mut hook_env = self.base_command_env(&packet.target_head);
        hook_env.insert("TOFU_DELIVERY_PACKET_ID".into(), packet.packet_id.clone());
        hook_env.insert(
            "TOFU_DELIVERY_RESOLVER_KIND".into(),
            packet.kind.as_str().to_owned(),
        );
        if let Some(branch) = packet.branch.as_deref() {
            hook_env.insert("TOFU_DELIVERY_BRANCH".into(), branch.to_owned());
        }
        let out = run_shell_command(&self.checkout, hook_cmd, &hook_env, Some(&payload))?;
        let response = parse_json_object(&out.stdout).map(Value::Object);
        Ok(Some(json!({
            "packetId": packet.packet_id,
            "kind": packet.kind.as_str(),
            "hook": hook_cmd,
            "exitCode": out.exit_code,
            "ok": out.exit_code == 0,
            "response": response,
            "stdout": out.stdout,
            "stderr": out.stderr,
        })))
    }

    #[allow(clippy::too_many_arguments)]
    fn build_resolver_packet(
        &self,
        kind: ResolverKind,
        branch: Option<String>,
        owner: Option<String>,
        owner_user_id: Option<i64>,
        source_tip: Option<String>,
        target_head: &str,
        source_intent: Option<CommitSummaryV1>,
        target_intent: Vec<CommitSummaryV1>,
        conflict_paths: Vec<String>,
        conflict_diff: Option<String>,
        command: Option<String>,
        exit_code: Option<i32>,
        stdout: String,
        stderr: String,
        rollback_receipt: Option<Map<String, Value>>,
        resume_command: String,
    ) -> ResolverPacketV1 {
        let mut hasher = Sha256::new();
        hasher.update(kind.as_str().as_bytes());
        hasher.update(b"\0");
        hasher.update(self.common.to_string_lossy().as_bytes());
        hasher.update(b"\0");
        hasher.update(branch.as_deref().unwrap_or_default().as_bytes());
        hasher.update(b"\0");
        hasher.update(source_tip.as_deref().unwrap_or_default().as_bytes());
        hasher.update(b"\0");
        hasher.update(target_head.as_bytes());
        hasher.update(b"\0");
        hasher.update(command.as_deref().unwrap_or_default().as_bytes());
        hasher.update(b"\0");
        for p in &conflict_paths {
            hasher.update(p.as_bytes());
            hasher.update(b"\0");
        }
        let packet_id = hex::encode(hasher.finalize());
        ResolverPacketV1 {
            schema_version: SCHEMA_VERSION,
            packet_id,
            kind,
            repository: self.common.to_string_lossy().into_owned(),
            checkout: self.checkout.to_string_lossy().into_owned(),
            land_branch: self.manifest.land_branch.clone(),
            branch,
            owner,
            owner_user_id,
            source_tip,
            target_head: target_head.to_owned(),
            source_intent,
            target_intent,
            conflict_paths,
            conflict_diff,
            command,
            exit_code,
            stdout,
            stderr,
            rollback_receipt,
            resume_command,
            created_at: now_secs(),
        }
    }

    fn resume_deliver_command(
        &self,
        branch: &str,
        owner: Option<&str>,
        owner_user_id: Option<i64>,
    ) -> String {
        let mut cmd = format!(
            "tofu-project-cli deliver {} --into {}",
            crate::shlex_compat::shlex_quote(branch),
            crate::shlex_compat::shlex_quote(&self.checkout.to_string_lossy()),
        );
        if let Some(o) = owner.filter(|s| !s.is_empty()) {
            cmd.push_str(&format!(" --owner {}", crate::shlex_compat::shlex_quote(o)));
        }
        if let Some(uid) = owner_user_id.filter(|&id| id > 0) {
            cmd.push_str(&format!(" --user-id {uid}"));
        }
        cmd
    }

    fn unmerged_paths(&self, cand_path: &Path) -> ProjectResult<Vec<String>> {
        let out = cl_git(
            cand_path,
            &[
                "-c",
                "core.quotepath=false",
                "diff",
                "--name-only",
                "-z",
                "--diff-filter=U",
            ],
            &self.env,
            &[],
            None,
            false,
        )?;
        Ok(out
            .stdout_str()
            .split('\0')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect())
    }

    fn conflict_diff(&self, cand_path: &Path) -> ProjectResult<String> {
        let out = cl_git(
            cand_path,
            &["diff", "--no-color", "--no-ext-diff"],
            &self.env,
            &[],
            None,
            false,
        )?;
        Ok(out.stdout_str())
    }

    fn commit_summary(&self, rev: &str) -> ProjectResult<CommitSummaryV1> {
        let out = cl_git(
            &self.checkout,
            &["log", "-1", "--format=%H%x1f%s%x1f%b", rev],
            &self.env,
            &[],
            None,
            true,
        )?
        .stdout_str();
        let mut parts = out.splitn(3, '\x1f');
        Ok(CommitSummaryV1 {
            sha: parts.next().unwrap_or_default().trim().to_owned(),
            subject: parts.next().unwrap_or_default().trim().to_owned(),
            body: parts.next().unwrap_or_default().trim().to_owned(),
        })
    }

    fn target_intents_since_base(
        &self,
        source_tip: &str,
        target_head: &str,
    ) -> Vec<CommitSummaryV1> {
        let base = cl_git(
            &self.checkout,
            &["merge-base", source_tip, target_head],
            &self.env,
            &[],
            None,
            false,
        )
        .ok()
        .filter(|o| o.code == 0)
        .map(|o| o.stdout_str().trim().to_owned())
        .unwrap_or_default();
        if base.is_empty() {
            return self.commit_summary(target_head).into_iter().collect();
        }
        self.commit_range_summaries(&base, target_head)
    }

    fn commit_range_summaries(&self, base: &str, head: &str) -> Vec<CommitSummaryV1> {
        let range = format!("{base}..{head}");
        let Ok(out) = cl_git(
            &self.checkout,
            &["log", "-z", "--format=%H%x1f%s%x1f%b", &range],
            &self.env,
            &[],
            None,
            false,
        ) else {
            return Vec::new();
        };
        if out.code != 0 {
            return Vec::new();
        }
        out.stdout_str()
            .split('\0')
            .filter_map(|rec| {
                let trimmed = rec.trim();
                if trimmed.is_empty() {
                    return None;
                }
                let mut parts = trimmed.splitn(3, '\x1f');
                let sha = parts.next()?.trim().to_owned();
                if sha.is_empty() {
                    return None;
                }
                Some(CommitSummaryV1 {
                    sha,
                    subject: parts.next().unwrap_or_default().trim().to_owned(),
                    body: parts.next().unwrap_or_default().trim().to_owned(),
                })
            })
            .collect()
    }

    fn commit_identity_args(&self, repo_path: &Path) -> Vec<String> {
        let mut args = Vec::new();
        let has_name = cl_git(
            repo_path,
            &["config", "--get", "user.name"],
            &self.env,
            &[],
            None,
            false,
        )
        .is_ok_and(|o| o.code == 0 && !o.stdout_str().trim().is_empty());
        let has_email = cl_git(
            repo_path,
            &["config", "--get", "user.email"],
            &self.env,
            &[],
            None,
            false,
        )
        .is_ok_and(|o| o.code == 0 && !o.stdout_str().trim().is_empty());
        if !has_name {
            args.push("-c".into());
            args.push("user.name=ToFu Delivery Harness".into());
        }
        if !has_email {
            args.push("-c".into());
            args.push("user.email=delivery@tofu.local".into());
        }
        args
    }

    fn base_command_env(&self, target_head: &str) -> HashMap<String, String> {
        let mut env = self.env.clone();
        env.insert(
            "TOFU_DELIVERY_CHECKOUT".into(),
            self.checkout.to_string_lossy().into_owned(),
        );
        env.insert(
            "TOFU_DELIVERY_LAND_BRANCH".into(),
            self.manifest.land_branch.clone(),
        );
        env.insert("TOFU_DELIVERY_TARGET_HEAD".into(), target_head.to_owned());
        env.insert(
            "TOFU_DELIVERY_MANIFEST".into(),
            self.manifest_path.to_string_lossy().into_owned(),
        );
        env.insert(
            "TOFU_DELIVERY_PROBES".into(),
            self.manifest.probes.join(","),
        );
        env
    }

    fn candidate_command_env(
        &self,
        cand_path: &Path,
        branch: &str,
        source_tip: &str,
        target_head: &str,
    ) -> HashMap<String, String> {
        let mut env = self.base_command_env(target_head);
        env.insert(
            "TOFU_DELIVERY_CANDIDATE".into(),
            cand_path.to_string_lossy().into_owned(),
        );
        env.insert("TOFU_DELIVERY_BRANCH".into(), branch.to_owned());
        env.insert("TOFU_DELIVERY_SOURCE_TIP".into(), source_tip.to_owned());
        env
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn run_shell_command(
    cwd: &Path,
    command: &str,
    env: &HashMap<String, String>,
    stdin_bytes: Option<&[u8]>,
) -> ProjectResult<ShellOutput> {
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(command);
    cmd.current_dir(cwd);
    cmd.env_clear();
    for (k, v) in env {
        // Strip inherited GIT_DIR / GIT_WORK_TREE / GIT_INDEX_FILE so nested
        // commands inside temporary candidate worktrees operate on `cwd`.
        let up = k.to_ascii_uppercase();
        if matches!(
            up.as_str(),
            "GIT_DIR" | "GIT_WORK_TREE" | "GIT_INDEX_FILE" | "GIT_COMMON_DIR"
        ) {
            continue;
        }
        cmd.env(k, v);
    }
    let output = git_output_with_input_bounded_opts(
        &mut cmd,
        stdin_bytes,
        BoundedSubprocessOptions {
            timeout: Duration::MAX,
            max_output_bytes: METADATA_SUBPROCESS_MAX_OUTPUT_BYTES,
            fail_on_stdout_truncate: false,
            discard_stdout: false,
        },
    )
    .map_err(|err| ProjectError::os(format!("failed to run command {command:?}: {err}")))?;
    Ok(ShellOutput {
        exit_code: output.status.code().unwrap_or(1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// Extract a JSON object from stdout (full document first, then last non-empty
/// JSON line for commands that emit logs before a trailing JSON verdict).
fn parse_json_object(stdout: &str) -> Option<Map<String, Value>> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
        return Some(map);
    }
    for line in trimmed.lines().rev() {
        let candidate = line.trim();
        if candidate.starts_with('{') && candidate.ends_with('}') {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(candidate) {
                return Some(map);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tempdir_guard::TempDirGuard as TestTempDir;
    use std::fs;
    use tofu_contracts::generated_delivery_manifest::MANIFEST_FILENAME;

    fn test_env() -> HashMap<String, String> {
        std::env::vars()
            .filter(|(k, _)| {
                let up = k.to_ascii_uppercase();
                !up.starts_with("GIT_") && up != SELF_REBUILD_ENV_SENTINEL
            })
            .collect()
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("LC_ALL", "C")
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} in {} failed:\nstdout: {}\nstderr: {}",
            args,
            dir.display(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn setup_merged_worktree_with_target(
        label: &str,
        branch: &str,
    ) -> (TestTempDir, PathBuf, PathBuf, String, PathBuf) {
        let tmp = TestTempDir::new(&format!("tofu-dh-{label}-")).expect("tempdir");
        let root = tmp.path().canonicalize().expect("canon tempdir");
        let main_dir = root.join("main");
        fs::create_dir_all(&main_dir).expect("mkdir main");
        git(&main_dir, &["init", "-qb", "main"]);
        git(&main_dir, &["config", "user.name", "Delivery Unit"]);
        git(&main_dir, &["config", "user.email", "unit@example.invalid"]);
        fs::write(main_dir.join(".gitignore"), "target/\n").expect("write gitignore");
        let manifest = json!({
            "schemaVersion": 1,
            "landBranch": "main",
            "generators": [],
            "verifyCmd": "true",
            "shipCmd": "true",
            "postLandPolicy": "coalesced_ship",
            "cleanupWorktree": true,
            "probes": []
        });
        fs::write(
            main_dir.join(MANIFEST_FILENAME),
            serde_json::to_string(&manifest).expect("encode manifest"),
        )
        .expect("write manifest");
        git(&main_dir, &["add", "."]);
        git(&main_dir, &["commit", "-qm", "init"]);

        let wt_dir = root.join(format!("wt-{branch}"));
        git(
            &main_dir,
            &[
                "worktree",
                "add",
                "-qb",
                branch,
                wt_dir.to_str().expect("utf8 wt"),
            ],
        );
        let wt_dir = wt_dir.canonicalize().expect("canon wt");
        fs::write(wt_dir.join("feature.txt"), "ok\n").expect("write feature");
        git(&wt_dir, &["add", "feature.txt"]);
        git(&wt_dir, &["commit", "-qm", "feat"]);
        let landed_tip = git(&wt_dir, &["rev-parse", "HEAD"]);
        git(&main_dir, &["merge", "--ff-only", "-q", &landed_tip]);

        let target_file = wt_dir.join("target/keep.bin");
        fs::create_dir_all(target_file.parent().expect("target parent")).expect("mkdir target");
        fs::write(&target_file, b"keep-me").expect("write target cache");
        (tmp, main_dir, wt_dir, landed_tip, target_file)
    }

    #[test]
    fn cleanup_refuses_locked_worktree_and_preserves_target_cache() {
        let (_tmp, main_dir, wt_dir, landed_tip, target_file) =
            setup_merged_worktree_with_target("locked", "feat-locked");
        git(
            &main_dir,
            &[
                "worktree",
                "lock",
                "--reason",
                "active build",
                wt_dir.to_str().expect("utf8 wt"),
            ],
        );

        let harness = DeliveryHarness::open(&main_dir, None, test_env()).expect("open harness");
        let report = harness
            .cleanup_branch_and_worktree("feat-locked", &landed_tip)
            .expect("cleanup should not error");
        assert_eq!(report["worktreeRemoved"], json!(false), "{report}");
        assert_eq!(report["branchDeleted"], json!(false), "{report}");
        assert!(report["skippedReason"].as_str().is_some(), "{report}");
        assert!(wt_dir.is_dir(), "locked worktree must remain on disk");
        assert_eq!(
            fs::read(&target_file).ok().as_deref(),
            Some(b"keep-me".as_slice()),
            "locked worktree target/ cache must not be wiped before refusal"
        );
    }

    #[test]
    fn cleanup_refuses_in_progress_git_operation_and_preserves_target_cache() {
        let (_tmp, main_dir, wt_dir, landed_tip, target_file) =
            setup_merged_worktree_with_target("merge", "feat-merge");
        let raw_git_dir = git(&wt_dir, &["rev-parse", "--git-dir"]);
        let git_dir = if Path::new(&raw_git_dir).is_absolute() {
            PathBuf::from(raw_git_dir)
        } else {
            wt_dir.join(raw_git_dir)
        };
        fs::write(git_dir.join("MERGE_HEAD"), format!("{landed_tip}\n")).expect("write MERGE_HEAD");

        let harness = DeliveryHarness::open(&main_dir, None, test_env()).expect("open harness");
        let report = harness
            .cleanup_branch_and_worktree("feat-merge", &landed_tip)
            .expect("cleanup should not error");
        assert_eq!(report["worktreeRemoved"], json!(false), "{report}");
        assert_eq!(report["branchDeleted"], json!(false), "{report}");
        assert!(wt_dir.is_dir(), "worktree with MERGE_HEAD must remain");
        assert!(
            target_file.is_file(),
            "worktree target/ cache must not be wiped during in-progress git op"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cleanup_refuses_active_process_cwd_and_preserves_target_cache() {
        use std::io::Read as _;

        struct ChildGuard {
            stdin: Option<std::process::ChildStdin>,
            child: std::process::Child,
        }
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                self.stdin.take();
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }

        let (_tmp, main_dir, wt_dir, landed_tip, target_file) =
            setup_merged_worktree_with_target("active", "feat-active");
        let mut child = Command::new("sh")
            .args(["-c", "printf x; read _"])
            .current_dir(&wt_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn active cwd child");
        let stdin = child.stdin.take();
        let mut stdout = child.stdout.take().expect("child stdout");
        let mut guard = ChildGuard { stdin, child };
        let mut ready = [0u8; 1];
        stdout.read_exact(&mut ready).expect("child ready byte");
        assert_eq!(&ready, b"x");

        let harness = DeliveryHarness::open(&main_dir, None, test_env()).expect("open harness");
        let report = harness
            .cleanup_branch_and_worktree("feat-active", &landed_tip)
            .expect("cleanup should not error");
        guard.stdin.take();
        let _ = guard.child.wait();
        drop(guard);

        assert_eq!(report["worktreeRemoved"], json!(false), "{report}");
        assert_eq!(report["branchDeleted"], json!(false), "{report}");
        assert!(wt_dir.is_dir(), "worktree with active cwd must remain");
        assert!(
            target_file.is_file(),
            "worktree target/ cache must not be wiped while a process cwd is inside it"
        );
    }

    #[test]
    fn cleanup_removes_clean_unlocked_merged_worktree_and_target_cache() {
        let (_tmp, main_dir, wt_dir, landed_tip, target_file) =
            setup_merged_worktree_with_target("clean", "feat-clean");

        let harness = DeliveryHarness::open(&main_dir, None, test_env()).expect("open harness");
        let report = harness
            .cleanup_branch_and_worktree("feat-clean", &landed_tip)
            .expect("cleanup should succeed");
        assert_eq!(report["worktreeRemoved"], json!(true), "{report}");
        assert_eq!(report["branchDeleted"], json!(true), "{report}");
        assert_eq!(report["skippedReason"], Value::Null, "{report}");
        assert!(!wt_dir.exists(), "clean merged worktree should be removed");
        assert!(!target_file.exists(), "target/ cache should be removed");
    }

    #[cfg(unix)]
    #[test]
    fn state_lock_creates_0600_and_rejects_symlink() {
        let (_tmp, main_dir, ..) = setup_merged_worktree_with_target("lock-sym", "feat-lock-sym");
        let harness = DeliveryHarness::open(&main_dir, None, test_env()).expect("open harness");
        let lock_path = harness.common_dir().join("tofu-delivery-state.lock");

        let lease = harness.state_lock().expect("acquire fresh state lock");
        let meta = fs::symlink_metadata(&lock_path).expect("lock metadata");
        assert!(meta.is_file());
        assert_eq!(crate::fs_compat::permissions_mode(&meta) & 0o777, 0o600);
        drop(lease);

        let victim = main_dir.join("victim.txt");
        fs::write(&victim, b"untouched").expect("write victim");
        fs::remove_file(&lock_path).expect("remove lock");
        std::os::unix::fs::symlink(&victim, &lock_path).expect("symlink lock");
        assert!(
            harness.state_lock().is_err(),
            "state_lock must reject symlinked lockfile"
        );
        assert_eq!(fs::read(&victim).expect("read victim"), b"untouched");

        let missing_victim = main_dir.join("missing-victim.txt");
        fs::remove_file(&lock_path).expect("remove symlink");
        std::os::unix::fs::symlink(&missing_victim, &lock_path).expect("dangling symlink lock");
        assert!(
            harness.state_lock().is_err(),
            "state_lock must reject dangling symlink lockfile"
        );
        assert!(!missing_victim.exists());
    }

    #[cfg(unix)]
    #[test]
    fn state_lock_rejects_fifo_without_blocking() {
        let (_tmp, main_dir, ..) = setup_merged_worktree_with_target("lock-fifo", "feat-lock-fifo");
        let harness = DeliveryHarness::open(&main_dir, None, test_env()).expect("open harness");
        let lock_path = harness.common_dir().join("tofu-delivery-state.lock");
        crate::fs_compat::make_fifo(&lock_path);
        assert!(
            harness.state_lock().is_err(),
            "state_lock must reject FIFO lockfile without blocking"
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_shell_command_handles_large_stdin_echo_without_deadlock() {
        let tmp = TestTempDir::new("tofu-dh-pipe-").expect("tempdir");
        let payload = "x".repeat(300 * 1024);
        let out = run_shell_command(tmp.path(), "cat", &test_env(), Some(payload.as_bytes()))
            .expect("run_shell_command cat");
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.stdout, payload);
        assert!(out.stderr.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn run_shell_command_preserves_nonzero_diagnostic_on_early_exit() {
        let tmp = TestTempDir::new("tofu-dh-early-").expect("tempdir");
        let payload = "y".repeat(300 * 1024);
        let out = run_shell_command(
            tmp.path(),
            "echo boom >&2; exit 7",
            &test_env(),
            Some(payload.as_bytes()),
        )
        .expect("run_shell_command early exit");
        assert_eq!(out.exit_code, 7);
        assert!(out.stderr.contains("boom"), "stderr: {}", out.stderr);
    }

    #[cfg(unix)]
    #[test]
    fn reexec_binary_detaches_stdin_to_null() {
        let hooks = DefaultSelfRebuildHooks;
        let res = hooks
            .reexec_binary(
                Path::new("sh"),
                &["-c".to_owned(), "cat".to_owned()],
                &test_env(),
            )
            .expect("reexec sh -c cat");
        assert_eq!(res.exit_code, 0);
        assert!(res.stdout.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn reexec_binary_rejects_oversized_stdout() {
        let tmp = TestTempDir::new("tofu-dh-reexec-bound-").expect("tempdir");
        let limit = crate::git_lanes_engine::METADATA_SUBPROCESS_MAX_OUTPUT_BYTES;
        let exact = tmp.path().join("exact.txt");
        fs::write(&exact, vec![b'a'; limit]).expect("write exact");
        let over = tmp.path().join("over.txt");
        fs::write(&over, vec![b'a'; limit + 1]).expect("write over");

        let hooks = DefaultSelfRebuildHooks;
        let ok = hooks
            .reexec_binary(
                Path::new("cat"),
                &[exact.to_string_lossy().into_owned()],
                &test_env(),
            )
            .expect("exact 8 MiB stdout must succeed");
        assert_eq!(ok.exit_code, 0);
        assert_eq!(ok.stdout.len(), limit);

        let err = match hooks.reexec_binary(
            Path::new("cat"),
            &[over.to_string_lossy().into_owned()],
            &test_env(),
        ) {
            Ok(res) => panic!(
                "stdout > 8 MiB must fail (got exit_code={}, {} bytes)",
                res.exit_code,
                res.stdout.len()
            ),
            Err(err) => err,
        };
        assert!(err.to_string().contains("exceeded"), "err: {err}");

        let shell_out = run_shell_command(
            tmp.path(),
            "cat over.txt; echo tail-err >&2; exit 5",
            &test_env(),
            None,
        )
        .expect("run_shell_command must cap stdout without failing");
        assert_eq!(shell_out.exit_code, 5);
        assert_eq!(shell_out.stdout.len(), limit);
        assert!(
            shell_out.stderr.contains("tail-err"),
            "stderr: {}",
            shell_out.stderr
        );
    }

    #[test]
    fn resume_command_quotes_args_and_commit_range_uses_nul_delimiters() {
        let (_tmp, main_dir, _wt_dir, _landed_tip, _target) =
            setup_merged_worktree_with_target("resume-quoting", "feat/resume");
        let harness = DeliveryHarness::open(&main_dir, None, test_env()).expect("open harness");
        let cmd = harness.resume_deliver_command("feat/a b", Some("owner's name"), Some(7));
        let parsed = crate::shlex_compat::shlex_split(&cmd).expect("valid shell command");
        assert_eq!(parsed[0], "tofu-project-cli");
        assert_eq!(parsed[1], "deliver");
        assert_eq!(parsed[2], "feat/a b");
        assert_eq!(parsed[3], "--into");
        assert_eq!(parsed[4], main_dir.to_string_lossy());
        assert_eq!(parsed[5], "--owner");
        assert_eq!(parsed[6], "owner's name");
        assert_eq!(parsed[7], "--user-id");
        assert_eq!(parsed[8], "7");

        // Commit body containing ASCII RS (\x1e) must stay intact with -z record separation.
        let base = cl_rev(&main_dir, "HEAD", &test_env()).expect("base rev");
        fs::write(main_dir.join("note.txt"), "one\n").expect("write note");
        git(&main_dir, &["add", "note.txt"]);
        git(
            &main_dir,
            &["commit", "-m", "subject one\n\nbody\x1ewith-rs"],
        );
        let head = cl_rev(&main_dir, "HEAD", &test_env()).expect("head rev");
        let summaries = harness.commit_range_summaries(&base, &head);
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].sha, head);
        assert_eq!(summaries[0].subject, "subject one");
        assert_eq!(summaries[0].body, "body\x1ewith-rs");
    }
}
