//! Drives the repository's durable landing intents through native publication.
//! Submission and settlement share a short lock. Merge and repair dispatch
//! run outside it so new submissions and unrelated landings can proceed.

use super::*;
use crate::landing_ops_core::{
    cl_dir_write_denial, cl_land_command, mq_atomic_write, mq_build_submit_record, mq_read_doc,
    CANNOT_WRITE_TARGET_CHECKOUT,
};
use crate::landing_verification::mq_repair_command_id;
use crate::radar_queue_core::{mq_fingerprint, mq_repair_accepted};
use crate::workspace_meta::wt_main_worktree;
use fs2::FileExt;
use std::fs::{File, OpenOptions};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const IDLE_RECONCILE: Duration = Duration::from_secs(1);

pub struct LandingQueue {
    checkout: PathBuf,
    pending_publication: PathBuf,
    queue_file: String,
    common: PathBuf,
    target: String,
    env: HashMap<String, String>,
}

pub(crate) struct QueueLease(File);

impl Drop for QueueLease {
    fn drop(&mut self) {
        // A concurrently forked Git process may still have a copy of the file
        // description until exec. End the lease when its owner leaves scope.
        let _ = FileExt::unlock(&self.0);
    }
}

fn lock(common: &Path, name: &str) -> ProjectResult<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).truncate(false).write(true);
    crate::fs_compat::set_open_mode(&mut opts, 0o600);
    Ok(opts.open(common.join(name))?)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn field<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

/// The single canonical owner identity the queue records and guards for
/// `owner`.
///
/// A Worker branch has two names in coordination: its assignment id
/// (`asgn-*`, held by the Coordinator's `review_project_work`) and the Worker
/// conversation id (`worker_conversation_id(assignment_id)`), which
/// `integration_checkpoint` submits as its own `conversation_id` and the
/// authoritative assignment record stores as `worker_conversation_id`. The
/// queue stores and compares the Worker conversation id, so either name
/// resolves to the same owner while a different owner is still refused.
fn canonical_landing_owner(owner: &str) -> String {
    if owner.starts_with(tofu_contracts::worker_assignment::LEGACY_KEY_PREFIX) {
        tofu_contracts::worker_assignment::worker_conversation_id(owner)
    } else {
        owner.to_owned()
    }
}

/// Whether the queue document carries no target metadata yet: either the file
/// does not exist (`mq_read_doc` serves an empty document for a missing file)
/// or the fields that bind it to a checkout are blank. Only this state is
/// bootstrapped; a bound document is never rewritten.
fn mq_doc_unbound(doc: &Value) -> bool {
    doc["targetRef"].is_null() || field(doc, "targetCheckout").is_empty()
}

/// Which checkout a queue document binds, and whether that binding can drain.
/// Every checkpoint reports one of these, whether it created the document or
/// found it already bound: a report that is merely absent would read as
/// healthy, which is the state this report exists to rule out.
#[derive(Clone, Copy)]
enum MqBindingSource {
    /// A checkout named by `TOFU_INTEGRATION_CHECKOUTS` /
    /// `TOFU_INTEGRATION_CHECKOUT`: the checkout the service drives.
    Configured,
    /// Another dedicated checkout the document already names.
    Dedicated,
    /// The repository's own canonical (main worktree) checkout.
    Canonical,
}

impl MqBindingSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Configured => "configured integration checkout",
            Self::Dedicated => "dedicated checkout the document already names",
            Self::Canonical => "canonical checkout, no integration checkout configured",
        }
    }

    fn id(self) -> &'static str {
        match self {
            Self::Configured => "configured-integration-checkout",
            Self::Dedicated => "dedicated-checkout",
            Self::Canonical => "canonical-checkout",
        }
    }

    /// Only a configured integration checkout is a checkout the integration
    /// service drives. Binding the canonical checkout is an honest degradation:
    /// the intent is durable, but nothing merges it until a driver runs on that
    /// checkout, so the checkpoint has to say so instead of reporting success
    /// for a path that may never drain.
    fn degraded(self) -> bool {
        matches!(self, Self::Canonical)
    }

    fn detail(self) -> &'static str {
        match self {
            Self::Configured =>
                "the queue is bound to the configured integration checkout",
            Self::Dedicated =>
                "the queue document already binds a dedicated checkout; only a driver that reconciles that checkout merges this intent",
            Self::Canonical =>
                "the queue is bound to this repository's canonical checkout because no integration checkout is configured (TOFU_INTEGRATION_CHECKOUT/TOFU_INTEGRATION_CHECKOUTS); only a driver run on that checkout merges this intent, and a worktree of a clone the integration service does not serve is never merged at all",
        }
    }
}

/// What a checkpoint did with the queue document, reported to the caller: the
/// document, the checkout it binds, and whether that binding can drain.
fn mq_binding_report(path: &Path, checkout: &Path, source: MqBindingSource, state: &str) -> Value {
    json!({
        "document": path,
        "state": state,
        "targetCheckout": checkout,
        "source": source.id(),
        "degraded": source.degraded(),
        "detail": source.detail(),
    })
}

/// The configured integration checkouts of `common`, in declaration order.
fn mq_configured_checkouts(common: &Path, env: &HashMap<String, String>) -> Vec<PathBuf> {
    let mut configured: Vec<PathBuf> = Vec::new();
    for key in ["TOFU_INTEGRATION_CHECKOUTS", "TOFU_INTEGRATION_CHECKOUT"] {
        configured.extend(
            env.get(key)
                .map(String::as_str)
                .unwrap_or_default()
                .split([',', ':'])
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .map(PathBuf::from),
        );
    }
    let shared = common
        .canonicalize()
        .unwrap_or_else(|_| common.to_path_buf());
    configured
        .into_iter()
        .filter_map(|candidate| {
            let checkout = candidate.canonicalize().ok()?;
            let found = bl_common_dir(&checkout, env).ok()?;
            (found.canonicalize().unwrap_or(found) == shared).then_some(checkout)
        })
        .collect()
}

/// Classify a checkout the document already binds: configured, another
/// dedicated checkout, or this repository's canonical checkout.
fn mq_binding_source(
    common: &Path,
    checkout: &Path,
    env: &HashMap<String, String>,
) -> MqBindingSource {
    if mq_configured_checkouts(common, env)
        .iter()
        .any(|known| known == checkout)
    {
        return MqBindingSource::Configured;
    }
    let canonical = Path::new(&wt_main_worktree(&common.to_string_lossy())).to_path_buf();
    let canonical = canonical.canonicalize().unwrap_or(canonical);
    if canonical == checkout {
        return MqBindingSource::Canonical;
    }
    MqBindingSource::Dedicated
}

/// Exact command that runs the resident driver for `checkout`: the process that
/// reconciles pending intents until it is stopped.
fn mq_serve_command(checkout: &Path) -> String {
    format!(
        "tofu-project-cli serve-landing-queue --into {} --repair-dispatcher <executable>",
        checkout.display()
    )
}

/// Exact command that runs one publication pass for `checkout`.
fn mq_drain_command(checkout: &Path) -> String {
    format!(
        "tofu-project-cli drain-landing-queue --into {}",
        checkout.display()
    )
}

/// The checkout that owns a queue document bootstrapped from `common`, with the
/// path it came from: the configured integration checkout when it belongs to
/// this repository, otherwise the repository's own canonical (main worktree)
/// checkout.
fn mq_bootstrap_checkout(
    common: &Path,
    env: &HashMap<String, String>,
) -> Result<(PathBuf, MqBindingSource), String> {
    let canonical = PathBuf::from(wt_main_worktree(&common.to_string_lossy()));
    let candidates = mq_configured_checkouts(common, env)
        .into_iter()
        .map(|checkout| (checkout, MqBindingSource::Configured))
        .chain(std::iter::once((canonical, MqBindingSource::Canonical)));
    for (candidate, source) in candidates {
        let Ok(checkout) = candidate.canonicalize() else {
            continue;
        };
        let Ok(found) = bl_common_dir(&checkout, env) else {
            continue;
        };
        if found.canonicalize().unwrap_or(found)
            == common
                .canonicalize()
                .unwrap_or_else(|_| common.to_path_buf())
        {
            return Ok((checkout, source));
        }
    }
    Err(format!(
        "no checkout of {} can own the merge queue",
        common.display()
    ))
}

fn mq_bootstrap_err(path: &Path, detail: impl std::fmt::Display) -> ProjectError {
    landing_err(format!(
        "cannot create the merge queue document {}: {detail}",
        path.display()
    ))
}

fn mq_error_detail(error: ProjectError) -> String {
    let text = error.to_string();
    match text.strip_prefix("LANDING_ERROR:") {
        Some(detail) => detail.to_owned(),
        None => text,
    }
}

impl LandingQueue {
    pub fn open_service(checkout: &Path, env: HashMap<String, String>) -> ProjectResult<Self> {
        let checkout = checkout.canonicalize()?;
        let common = bl_common_dir(&checkout, &env)?;
        if checkout == Path::new(&wt_main_worktree(&common.to_string_lossy())).canonicalize()? {
            return Err(landing_err(
                "the integration service requires a dedicated linked checkout",
            ));
        }
        Self::open(&checkout, env)
    }

    pub fn open(checkout: &Path, env: HashMap<String, String>) -> ProjectResult<Self> {
        let queue = Self::probe(checkout, env)?;
        // The queue document is replaced atomically via rename, so already-
        // initialized readers and `status()` calls can validate lock-free and
        // acquire `state_lock` only when bootstrapping target metadata.
        queue.bootstrap()?;
        Ok(queue)
    }

    fn probe(checkout: &Path, env: HashMap<String, String>) -> ProjectResult<Self> {
        let checkout = checkout.canonicalize()?;
        let (top, index) = publication::checkout(&checkout, &env)?;
        if Path::new(&top).canonicalize()? != checkout {
            return Err(landing_err("expected the root of the integration checkout"));
        }
        let target = Self::current_branch(&checkout, &env)?;
        let common = bl_common_dir(&checkout, &env)?;
        let queue_file = common
            .join("tofu-merge-queue.json")
            .to_str()
            .ok_or_else(|| landing_err("the merge queue requires a UTF-8 Git directory"))?
            .to_owned();
        Ok(Self {
            checkout,
            pending_publication: publication::pending_path(&index),
            queue_file,
            common,
            target,
            env,
        })
    }

    /// Bind the document to this checkout the first time the repository is
    /// used. A missing document and a document whose target metadata is blank
    /// are the same state: nothing has bound the repository to a queue yet.
    fn bootstrap(&self) -> ProjectResult<()> {
        if !mq_doc_unbound(&self.read()?) {
            return Ok(());
        }
        let _lock = self.state_lock()?;
        let mut doc = self.read()?;
        if mq_doc_unbound(&doc) {
            doc["targetRef"] = json!(self.target);
            doc["targetCheckout"] = json!(self.checkout);
            self.save(&doc)?;
        }
        Ok(())
    }

    fn current_branch(checkout: &Path, env: &HashMap<String, String>) -> ProjectResult<String> {
        let output = cl_git(
            checkout,
            &["symbolic-ref", "-q", "HEAD"],
            env,
            &[],
            None,
            true,
        )?;
        let branch = output.stdout_str().trim_end_matches('\n').to_owned();
        if !branch.starts_with("refs/heads/") {
            return Err(landing_err(
                "the integration checkout must have a checked-out branch",
            ));
        }
        Ok(branch)
    }

    fn state_lock(&self) -> ProjectResult<QueueLease> {
        let lease = lock(&self.common, "tofu-merge-queue.lock")?;
        FileExt::lock_exclusive(&lease)?;
        Ok(QueueLease(lease))
    }

    fn driver_lock(&self) -> ProjectResult<QueueLease> {
        let lease = lock(&self.common, "tofu-merge-queue.driver.lock")?;
        lease.try_lock_exclusive().map_err(|error| {
            if error.kind() == std::io::ErrorKind::WouldBlock {
                ProjectError::WorkspaceBusy("The merge queue already has a driver".into())
            } else {
                error.into()
            }
        })?;
        Ok(QueueLease(lease))
    }

    fn read(&self) -> ProjectResult<Value> {
        let doc = mq_read_doc(&self.queue_file)?;
        if !mq_doc_unbound(&doc)
            && (doc["targetRef"] != self.target || doc["targetCheckout"] != json!(self.checkout))
        {
            return Err(landing_err(
                "the merge queue belongs to a different integration checkout",
            ));
        }
        if let Some(records) = doc["records"].as_object() {
            for (branch, record) in records {
                if !record.is_object() || field(record, "branch") != branch {
                    return Err(landing_err(
                        "the merge queue contains an invalid submission",
                    ));
                }
            }
        }
        Ok(doc)
    }

    fn save(&self, doc: &Value) -> ProjectResult<()> {
        mq_atomic_write(&self.queue_file, doc)
    }

    pub fn status(&self) -> ProjectResult<Value> {
        self.read()
    }

    /// Whether some process holds the queue's exclusive driver lease right now.
    /// The lease is the only durable evidence that pending intents will be
    /// reconciled, because repair dispatch and publication both run under it.
    /// The probe never waits and never creates the lock file, so reading a
    /// queue cannot disturb or invent a driver.
    fn driver_lease_held(&self) -> ProjectResult<bool> {
        let name = "tofu-merge-queue.driver.lock";
        if !self.common.join(name).try_exists()? {
            return Ok(false);
        }
        let lease = lock(&self.common, name)?;
        match FileExt::try_lock_exclusive(&lease) {
            Ok(()) => {
                let _ = FileExt::unlock(&lease);
                Ok(false)
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(true),
            Err(error) => Err(error.into()),
        }
    }

    /// What would drain this queue, and whether anything drives it now. A
    /// queued intent no process reconciles is stranded, so every submission
    /// receipt and status read names the missing driver, the checkout it would
    /// run against, and the exact command that processes the queue.
    pub fn driver_report(&self) -> ProjectResult<Value> {
        let live = self.driver_lease_held()?;
        let binding = mq_binding_source(&self.common, &self.checkout, &self.env);
        let command = mq_serve_command(&self.checkout);
        let detail = if live {
            "a driver holds the merge queue driver lease (tofu-merge-queue.driver.lock) and reconciles this checkout"
                .to_owned()
        } else {
            format!(
                "no process holds the merge queue driver lease (tofu-merge-queue.driver.lock): {}; `{command}` would process it",
                binding.detail()
            )
        };
        Ok(json!({
            "state": if live { "live" } else { "absent" },
            "process": "serve-landing-queue",
            "command": command,
            "drainCommand": mq_drain_command(&self.checkout),
            "checkout": self.checkout,
            "source": binding.id(),
            "degraded": binding.degraded(),
            "detail": detail,
        }))
    }

    /// The pending intents as records with their age and whether anything will
    /// drain them. Age is the only evidence a human has that an intent has been
    /// waiting, so it travels with the record instead of leaving orphaned
    /// landings as silence.
    fn pending_view(&self, live: bool) -> ProjectResult<Vec<Value>> {
        let read_at = now();
        Ok(self
            .pending()?
            .into_iter()
            .map(|record| {
                let submitted = record["submittedAt"].as_i64().filter(|at| *at > 0);
                json!({
                    "branch": field(&record, "branch"),
                    "owner": field(&record, "owner"),
                    "ownerUserId": record["ownerUserId"],
                    "state": field(&record, "state"),
                    "sourceTip": field(&record, "sourceTip"),
                    "submittedAt": submitted,
                    "ageSeconds": submitted.map(|at| read_at.saturating_sub(at as u64)),
                    "stranded": !live,
                    "repairId": field(&record, "repairId"),
                    "reason": field(&record, "reason"),
                    "paths": record["paths"],
                })
            })
            .collect())
    }

    /// Every pending intent with its age, and whether anything will drain it.
    /// `landing-queue-status` prints this, so a queue with no driver enumerates
    /// each stranded intent, its age and the command that would process it
    /// instead of serving a document that reads as idle.
    pub fn status_report(&self) -> ProjectResult<Value> {
        let driver = self.driver_report()?;
        let live = field(&driver, "state") == "live";
        let pending = self.pending_view(live)?;
        let oldest = pending
            .iter()
            .filter_map(|record| record["ageSeconds"].as_u64())
            .max();
        Ok(json!({
            "document": self.queue_file,
            "targetRef": self.target,
            "targetCheckout": self.checkout,
            "driver": driver,
            "pendingCount": pending.len(),
            "strandedCount": pending.iter().filter(|record| record["stranded"] == true).count(),
            "oldestAgeSeconds": oldest,
            "records": pending,
        }))
    }

    /// Report a durable submission that this process does not drive. The record
    /// keeps the state it was stored with (`recordState`); the receipt states
    /// whether any process will merge it, because `queued` alone reads as
    /// success while the intent may never be reconciled.
    pub fn annotate_submission(&self, receipt: &mut Value) -> ProjectResult<()> {
        let driver = self.driver_report()?;
        let live = field(&driver, "state") == "live";
        let pending = self.pending_view(live)?;
        let durable = receipt
            .get("recordState")
            .and_then(Value::as_str)
            .or_else(|| receipt["state"].as_str())
            .unwrap_or_default()
            .to_owned();
        let repair_id = field(receipt, "repairId").to_owned();
        let reason = field(receipt, "reason").to_owned();
        let stranded = pending
            .iter()
            .filter(|record| record["stranded"] == true)
            .count();
        let oldest = pending
            .iter()
            .filter_map(|record| record["ageSeconds"].as_u64())
            .max();
        let write_block = cl_dir_write_denial(&self.checkout).map(|denial| {
            let branch = field(receipt, "branch").to_owned();
            let tip = field(receipt, "sourceTip").to_owned();
            json!({
                "kind": CANNOT_WRITE_TARGET_CHECKOUT,
                "detail": format!(
                    "{}: no process confined by this checkout's write ruleset can merge the \
                     queued intent, so queuing it would only look scheduled",
                    denial.detail()
                ),
                "path": denial.dir.to_string_lossy(),
                "branch": branch,
                "tip": tip,
                "command": cl_land_command(&branch, &self.checkout),
                "driver": driver["state"],
            })
        });
        let blocked_reason = if live && durable != "blocked" {
            Value::Null
        } else if live {
            json!({
                "kind": "source-blocked",
                "detail": "the queued source cannot merge until its repair lands",
                "repairId": repair_id,
                "reason": reason,
            })
        } else if let Some(write_block) = write_block {
            write_block
        } else {
            json!({
                "kind": "no-driver",
                "detail": driver["detail"],
                "process": driver["process"],
                "command": driver["command"],
                "drainCommand": driver["drainCommand"],
            })
        };
        receipt["recordState"] = json!(durable);
        receipt["pendingCount"] = json!(pending.len());
        receipt["strandedCount"] = json!(stranded);
        receipt["oldestAgeSeconds"] = json!(oldest);
        receipt["driver"] = driver;
        receipt["blocked"] = json!(blocked_reason.is_object());
        if blocked_reason.is_object() {
            receipt["state"] = json!("blocked");
            receipt["blockedReason"] = blocked_reason;
        } else {
            receipt["state"] = json!(durable);
        }
        Ok(())
    }

    pub(crate) fn pending_publication_path(&self) -> &Path {
        &self.pending_publication
    }

    pub(crate) fn current_branch_of(
        checkout: &Path,
        env: &HashMap<String, String>,
    ) -> ProjectResult<String> {
        Self::current_branch(checkout, env)
    }

    pub(crate) fn acquire_state_lock(&self) -> ProjectResult<QueueLease> {
        self.state_lock()
    }

    pub(crate) fn try_acquire_driver_lock(&self) -> ProjectResult<QueueLease> {
        self.driver_lock()
    }

    pub(crate) fn pending_records(&self) -> ProjectResult<Vec<Value>> {
        self.pending()
    }

    pub(crate) fn settle_record(
        &self,
        record: &Value,
        result: &Value,
        head: &str,
    ) -> ProjectResult<()> {
        self.settle(record, result, head)
    }

    /// Submit the committed checkpoint of the caller's existing writer
    /// worktree. The configured repository binding selects the receiver.
    pub fn checkpoint(
        writer: &Path,
        owner: &str,
        user_id: i64,
        env: HashMap<String, String>,
    ) -> ProjectResult<Value> {
        if owner.is_empty() || user_id <= 0 {
            return Err(landing_err(
                "a checkpoint requires an owning conversation and user",
            ));
        }
        let owner = canonical_landing_owner(owner);
        let writer = writer.canonicalize()?;
        let (top, _) = publication::checkout(&writer, &env)?;
        let common = bl_common_dir(&writer, &env)?;
        let common = common.to_string_lossy();
        if Path::new(&top).canonicalize()? != writer
            || Path::new(&wt_main_worktree(&common)).canonicalize()? == writer
        {
            return Err(landing_err(
                "checkpoint submission requires a dedicated writer worktree",
            ));
        }
        let path = Path::new(common.as_ref()).join("tofu-merge-queue.json");
        let configured = mq_read_doc(&path.to_string_lossy())?;
        let target = field(&configured, "targetCheckout").to_owned();
        let mut created = None;
        let queue = if target.is_empty() {
            // `mq_read_doc` serves an empty document for a missing file, so a
            // repository that was never bound to a queue and a document without
            // target metadata are the same state. Bootstrap it exactly as
            // `open` does instead of reporting configuration that never existed,
            // and report which checkout it bound so a degraded binding is never
            // mistaken for a healthy queue.
            let (checkout, source) = mq_bootstrap_checkout(Path::new(common.as_ref()), &env)
                .map_err(|detail| mq_bootstrap_err(&path, detail))?;
            eprintln!(
                "tofu: bootstrapped the merge queue document {} for {} ({})",
                path.display(),
                checkout.display(),
                source.as_str()
            );
            created = Some(mq_binding_report(
                &path,
                &checkout,
                source,
                if path.exists() { "repaired" } else { "created" },
            ));
            Self::open(&checkout, env)
                .map_err(|error| mq_bootstrap_err(&path, mq_error_detail(error)))?
        } else {
            Self::open(Path::new(&target), env)?
        };
        if queue.common.canonicalize()? != Path::new(common.as_ref()).canonicalize()?
            || queue.checkout == writer
        {
            return Err(landing_err(
                "the writer is outside the integration checkout's repository",
            ));
        }
        if !cl_operations_in_progress(&writer, &queue.env)?.is_empty()
            || !cl_git(
                &writer,
                &["status", "--porcelain", "-z"],
                &queue.env,
                &[],
                None,
                true,
            )?
            .stdout
            .is_empty()
        {
            return Err(landing_err(
                "commit the verified writer changes before submitting the checkpoint",
            ));
        }
        let source = cl_rev(&writer, "HEAD", &queue.env)?;
        let branch_ref = queue.checkpoint_branch(&writer, &owner, user_id, &source)?;
        let branch = branch_ref
            .strip_prefix("refs/heads/")
            .ok_or_else(|| landing_err("checked-out ref is not a local branch"))?;
        let mut receipt =
            queue.submit_revision(branch, &owner, user_id, Some((&writer, &source)))?;
        // Every checkpoint states the binding verdict, including one that found
        // the document already bound: an absent report would read as healthy.
        receipt["queueDocument"] = created.unwrap_or_else(|| {
            let common = Path::new(common.as_ref());
            mq_binding_report(
                &path,
                &queue.checkout,
                mq_binding_source(common, &queue.checkout, &queue.env),
                "bound",
            )
        });
        // A checkpoint that leaves the intent for someone else must state
        // whether anyone drains it: `state: queued` alone reads as success while
        // a queue with no driver keeps the intent forever.
        queue.annotate_submission(&mut receipt)?;
        Ok(receipt)
    }

    fn checkpoint_branch(
        &self,
        writer: &Path,
        owner: &str,
        user_id: i64,
        source: &str,
    ) -> ProjectResult<String> {
        let branch = cl_git(
            writer,
            &["symbolic-ref", "-q", "HEAD"],
            &self.env,
            &[],
            None,
            false,
        )?;
        if branch.code == 0 {
            return Self::current_branch(writer, &self.env);
        }
        let key = mq_fingerprint(&format!("{user_id}:{owner}"), "", &writer.to_string_lossy());
        let name = format!("tofu/checkpoints/{key}");
        let reference = format!("refs/heads/{name}");
        let existing = cl_rev(writer, &reference, &self.env)?;
        if existing.is_empty() {
            cl_git(
                writer,
                &["switch", "--quiet", "-c", &name, source],
                &self.env,
                &[],
                None,
                true,
            )?;
        } else if existing == source {
            cl_git(
                writer,
                &["switch", "--quiet", "--no-guess", &name],
                &self.env,
                &[],
                None,
                true,
            )?;
        } else {
            return Err(landing_err(
                "the writer checkpoint branch already contains different work",
            ));
        }
        Ok(reference)
    }

    pub fn submit(&self, branch: &str, owner: &str, user_id: i64) -> ProjectResult<Value> {
        self.submit_revision(branch, owner, user_id, None)
    }

    fn submit_revision(
        &self,
        branch: &str,
        owner: &str,
        user_id: i64,
        writer: Option<(&Path, &str)>,
    ) -> ProjectResult<Value> {
        if owner.is_empty() || user_id <= 0 {
            return Err(landing_err(
                "a landing requires an owning conversation and user",
            ));
        }
        let owner = canonical_landing_owner(owner);
        let branch_ref = format!("refs/heads/{branch}");
        cl_git(
            &self.checkout,
            &["check-ref-format", &branch_ref],
            &self.env,
            &[],
            None,
            true,
        )?;
        if branch_ref == self.target {
            return Err(landing_err(
                "the source and integration branches must be different",
            ));
        }
        let _lock = self.state_lock()?;
        let mut doc = self.read()?;
        let source = cl_rev(&self.checkout, &branch_ref, &self.env)?;
        if source.is_empty() {
            return Err(landing_err("the branch does not name a commit"));
        }
        if let Some((path, expected)) = writer {
            if source != expected || Self::current_branch(path, &self.env)? != branch_ref {
                return Err(landing_err(
                    "the writer checkpoint changed during submission",
                ));
            }
        }
        let old = &doc["records"][branch];
        if !field(old, "owner").is_empty()
            && (canonical_landing_owner(field(old, "owner")) != owner
                || old["ownerUserId"] != user_id)
        {
            return Err(landing_err(
                "the pending landing belongs to a different owner",
            ));
        }
        let previous = field(old, "sourceTip").to_owned();
        if previous == source && field(old, "owner") == owner && old["ownerUserId"] == user_id {
            return Ok(old.clone());
        }
        if !previous.is_empty() && !bl_is_ancestor(&self.checkout, &previous, &source, &self.env)? {
            return Err(landing_err(
                "the new submission does not contain the pending commit",
            ));
        }
        let head = cl_rev(&self.checkout, &self.target, &self.env)?;
        let record = mq_build_submit_record(
            old,
            branch,
            writer
                .and_then(|(path, _)| path.to_str())
                .unwrap_or_default(),
            &owner,
            user_id,
            &source,
            &head,
            "",
            &mq_fingerprint(&head, &source, ""),
            now() as i64,
        );
        self.pin(branch, &source, false)?;
        doc["records"][branch] = record.clone();
        self.save(&doc)?;
        if !previous.is_empty() && previous != source {
            self.pin(branch, &previous, true)?;
        }
        Ok(record)
    }

    fn pin(&self, branch: &str, source: &str, remove: bool) -> ProjectResult<()> {
        // Keep submitted objects reachable even after a task branch is deleted.
        let key = mq_fingerprint("", branch, "");
        let name = format!("refs/tofu/merge-queue/{key}/{source}");
        let args = if remove {
            vec!["update-ref", "-d", &name, source]
        } else {
            vec!["update-ref", &name, source]
        };
        cl_git(&self.checkout, &args, &self.env, &[], None, true)?;
        Ok(())
    }

    fn pending(&self) -> ProjectResult<Vec<Value>> {
        let mut records: Vec<Value> = self.read()?["records"]
            .as_object()
            .ok_or_else(|| landing_err("merge queue records map is missing"))?
            .values()
            .cloned()
            .collect();
        records.sort_by_key(|record| record["submittedAt"].as_i64().unwrap_or_default());
        Ok(records)
    }

    fn settle(&self, record: &Value, result: &Value, head: &str) -> ProjectResult<()> {
        let branch = field(record, "branch");
        let source = field(record, "sourceTip");
        let _lock = self.state_lock()?;
        let mut doc = self.read()?;
        let current = &mut doc["records"][branch];
        if field(current, "sourceTip") != source {
            return Ok(());
        }
        if matches!(field(result, "status"), "landed" | "already-merged") {
            doc["records"]
                .as_object_mut()
                .ok_or_else(|| landing_err("merge queue records map is missing"))?
                .remove(branch);
            self.save(&doc)?;
            return self.pin(branch, source, true);
        }
        let conflict = field(result, "conflict_stages");
        let repair_id = if !conflict.is_empty() {
            mq_repair_command_id(
                &self.common.to_string_lossy(),
                branch,
                &mq_fingerprint("", source, conflict),
            )
        } else if field(result, "repair_kind") == "generated_outputs" {
            mq_repair_command_id(
                &self.common.to_string_lossy(),
                branch,
                &mq_fingerprint("", source, &result["paths"].to_string()),
            )
        } else {
            String::new()
        };
        if field(current, "repairId") != repair_id {
            current["repair"] = json!({});
            current["repairTarget"] = json!(head);
            current["repairReason"] = result
                .get("reason")
                .cloned()
                .unwrap_or_else(|| json!(field(result, "status")));
        }
        current["repairId"] = json!(repair_id);
        current["state"] = json!("blocked");
        current["reason"] = result
            .get("reason")
            .cloned()
            .unwrap_or_else(|| json!(field(result, "status")));
        current["paths"] = result
            .get("paths")
            .or_else(|| result.get("remaining"))
            .cloned()
            .unwrap_or_else(|| json!([]));
        current["fingerprint"] = json!(mq_fingerprint(head, source, ""));
        current["lastTrunkTip"] = json!(head);
        current["updatedAt"] = json!(now());
        self.save(&doc)
    }

    pub fn drain(&self) -> ProjectResult<()> {
        let _driver = self.driver_lock()?;
        self.reconcile().map(|_| ())
    }

    /// Submit and immediately publish a single branch through the verified
    /// merge queue path (`submit` -> `driver_lock` -> crash recovery ->
    /// `publication::land_verified` -> `settle` -> ancestor verification).
    ///
    /// Uses `PublicationMode::Publish` so unrelated local edits in a user's
    /// canonical checkout are preserved while overlapping edits are still
    /// refused atomically under `index.lock`.
    ///
    /// Returns a structured receipt:
    /// - `status: "landed", landed: true, commit, base, branch_tip` when commits
    ///   were verified to reach `self.target`
    /// - `status: "already-merged", landed: false, base, branch_tip, reason` when
    ///   the branch tip has no commits beyond `base`
    /// - `status: "branch_tip_unavailable", landed: false, base, branch_tip: null, reason`
    ///   when `branch` does not resolve to a commit
    /// - `status: "refused" | "replan"` with refusal diagnostics when publication
    ///   is refused or blocked.
    pub fn land_branch(&self, branch: &str, owner: &str, user_id: i64) -> ProjectResult<Value> {
        let base = cl_rev(&self.checkout, &self.target, &self.env)?;
        if base.is_empty() {
            return Err(landing_err(format!(
                "cannot resolve target ref {} in {}",
                self.target,
                self.checkout.display()
            )));
        }
        let branch_ref = format!("refs/heads/{branch}");
        let branch_tip = cl_rev(&self.checkout, &branch_ref, &self.env)?;
        if branch_tip.is_empty() {
            return Ok(json!({
                "status": "branch_tip_unavailable",
                "landed": false,
                "base": base,
                "branch_tip": Value::Null,
                "reason": format!(
                    "cannot resolve branch tip {branch:?} in {}",
                    self.checkout.display()
                ),
            }));
        }
        let already_contained =
            branch_tip == base || bl_is_ancestor(&self.checkout, &branch_tip, &base, &self.env)?;
        if already_contained {
            return Ok(json!({
                "status": "already-merged",
                "landed": false,
                "base": base,
                "branch_tip": branch_tip,
                "reason": format!("branch {branch} has no commits beyond base; nothing to land"),
            }));
        }

        let record = self.submit(branch, owner, user_id)?;
        let _driver = self.driver_lock()?;
        if Self::current_branch(&self.checkout, &self.env)? != self.target {
            return Err(landing_err("the integration checkout changed branches"));
        }
        if self.pending_publication.try_exists()? {
            let recovered = publication::recover(&self.checkout, &self.env)?;
            if !matches!(field(&recovered, "status"), "no_pending_landing" | "landed") {
                return Err(landing_err(format!(
                    "cannot recover the integration checkout: {recovered}"
                )));
            }
        }
        let (verified_top, verified_index) =
            publication::verify_queue_checkout(&self.checkout, &self.env)?;
        let result = publication::land_verified(&verified_top, &verified_index, branch, &self.env)?;
        let status = field(&result, "status");
        if status != "replan"
            && field(&result, "reason") != "local edits overlap the landing"
            && !field(&result, "reason").contains("operation in progress")
        {
            let attempted_head = result
                .get("previous_head")
                .and_then(Value::as_str)
                .unwrap_or(&base);
            self.settle(&record, &result, attempted_head)?;
        }
        match status {
            "landed" => {
                let merged_head = cl_rev(&self.checkout, &self.target, &self.env)?;
                let verified = !merged_head.is_empty()
                    && merged_head != base
                    && bl_is_ancestor(&self.checkout, &branch_tip, &merged_head, &self.env)?;
                if !verified {
                    return Err(landing_err(format!(
                        "landing of {branch} reported landed but {branch_tip} is not an ancestor of {} ({merged_head}, base {base})",
                        self.target
                    )));
                }
                Ok(json!({
                    "status": "landed",
                    "landed": true,
                    "commit": merged_head,
                    "base": base,
                    "branch_tip": branch_tip,
                }))
            }
            "already-merged" => Ok(json!({
                "status": "already-merged",
                "landed": false,
                "base": base,
                "branch_tip": branch_tip,
                "reason": format!("branch {branch} has no commits beyond base; nothing to land"),
            })),
            _ => {
                let mut annotated = result;
                if let Some(obj) = annotated.as_object_mut() {
                    obj.insert("landed".into(), json!(false));
                    obj.insert("base".into(), json!(base));
                    obj.insert("branch_tip".into(), json!(branch_tip));
                }
                Ok(annotated)
            }
        }
    }

    fn queue_file_stamp(&self) -> Option<(u64, Option<SystemTime>)> {
        fs::metadata(&self.queue_file)
            .ok()
            .map(|meta| (meta.len(), meta.modified().ok()))
    }

    fn reconcile(&self) -> ProjectResult<bool> {
        let records = self.pending()?;
        let interrupted = self.pending_publication.try_exists()?;
        if records.is_empty() && !interrupted {
            return Ok(false);
        }
        if Self::current_branch(&self.checkout, &self.env)? != self.target {
            return Err(landing_err("the integration checkout changed branches"));
        }
        let mut progressed = false;
        if interrupted {
            let recovered = publication::recover(&self.checkout, &self.env)?;
            if !matches!(field(&recovered, "status"), "no_pending_landing" | "landed") {
                return Err(landing_err(format!(
                    "cannot recover the integration checkout: {recovered}"
                )));
            }
            if field(&recovered, "status") == "landed" {
                progressed = true;
            }
        }
        if records.is_empty() {
            return Ok(progressed);
        }
        // Verify the checkout path and landing source pin once per reconcile
        // batch instead of re-hashing the crate on every queued branch.
        let (verified_top, verified_index) =
            publication::verify_queue_checkout(&self.checkout, &self.env)?;
        let mut head = cl_rev(&self.checkout, &self.target, &self.env)?;
        let mut errors = Vec::new();
        for record in records {
            let branch = field(&record, "branch");
            let source = field(&record, "sourceTip");
            let fingerprint = mq_fingerprint(&head, source, "");
            if field(&record, "state") == "blocked" && field(&record, "fingerprint") == fingerprint
            {
                continue;
            }
            // The old queue stored full commit IDs as well. Reject revision
            // expressions before handing any source to Git.
            if !matches!(source.len(), 40 | 64)
                || !source.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                errors.push(format!("invalid commit ID for queued branch {branch}"));
                continue;
            }
            let result = match publication::land_queued_verified(
                &verified_top,
                &verified_index,
                &self.target,
                branch,
                source,
                &self.env,
            ) {
                Ok(result) => result,
                Err(error) => {
                    errors.push(format!("{branch}: {error}"));
                    continue;
                }
            };
            let status = field(&result, "status");
            if status != "replan"
                && field(&result, "reason") != "local edits overlap the landing"
                && !field(&result, "reason").contains("operation in progress")
            {
                let attempted_head = result
                    .get("previous_head")
                    .and_then(Value::as_str)
                    .unwrap_or(&head);
                self.settle(&record, &result, attempted_head)?;
            }
            if status == "landed" {
                head = field(&result, "commit").to_owned();
                progressed = true;
            } else if status == "replan" {
                progressed = true;
            }
        }
        if errors.is_empty() {
            Ok(progressed)
        } else {
            Err(landing_err(errors.join("\n")))
        }
    }

    pub fn repair_checkout(&self, branch: &str, source: &str) -> ProjectResult<Option<PathBuf>> {
        let branch_ref = format!("refs/heads/{branch}");
        let Some(path) = wt_worktree_with_branch(&self.common.to_string_lossy(), &branch_ref)?
        else {
            return Ok(None);
        };
        let path = PathBuf::from(path).canonicalize()?;
        if path == self.checkout
            || path
                == Path::new(&wt_main_worktree(&self.common.to_string_lossy())).canonicalize()?
            || Self::current_branch(&path, &self.env)? != branch_ref
            || bl_common_dir(&path, &self.env)?.canonicalize()? != self.common.canonicalize()?
            || cl_rev(&path, "HEAD", &self.env)? != source
        {
            return Ok(None);
        }
        Ok(Some(path))
    }

    pub fn project_checkout(&self, path: &Path) -> ProjectResult<bool> {
        Ok(bl_common_dir(path, &self.env)?.canonicalize()? == self.common.canonicalize()?)
    }

    fn dispatch_repairs(
        &self,
        dispatch: &impl Fn(&Value) -> ProjectResult<Option<Value>>,
    ) -> ProjectResult<bool> {
        let mut dispatched = false;
        for record in self.pending()? {
            let id = field(&record, "repairId");
            let owner = field(&record, "owner");
            if id.is_empty()
                || owner.is_empty()
                || record["ownerUserId"].as_i64().unwrap_or(0) <= 0
                || mq_repair_accepted(&record)
            {
                continue;
            }
            let request = json!({
                "commandId": id,
                "owner": owner,
                "ownerUserId": record["ownerUserId"],
                "branch": record["branch"],
                "source": record["sourceTip"],
                "targetRef": self.target,
                "target": record["repairTarget"],
                "repository": self.common,
                "reason": record["repairReason"],
                "paths": record["paths"],
            });
            let receipt = match dispatch(&request) {
                Ok(Some(receipt)) => receipt,
                Ok(None) => continue,
                Err(error) => {
                    eprintln!("dispatch {id}: {error}");
                    continue;
                }
            };
            if receipt["commandId"] != id || !mq_repair_accepted(&json!({"repair": receipt})) {
                continue;
            }
            let _lock = self.state_lock()?;
            let mut doc = self.read()?;
            let current = &mut doc["records"][field(&record, "branch")];
            if current["repairId"] == id {
                current["repair"] = receipt;
                self.save(&doc)?;
                dispatched = true;
            }
        }
        Ok(dispatched)
    }

    fn dispatch_executable(dispatcher: &Path, request: &Value) -> ProjectResult<Option<Value>> {
        let payload = request.to_string();
        let mut cmd = Command::new(dispatcher);
        // Keep all three streams explicitly piped at the call site (also
        // preserves `Stdio` imported by parent `git_landing_engine.rs` via
        // `use super::*`).
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = match crate::git_lanes_engine::git_output_with_input_bounded(
            &mut cmd,
            Some(payload.as_bytes()),
            crate::git_lanes_engine::METADATA_SUBPROCESS_TIMEOUT,
            crate::git_lanes_engine::METADATA_SUBPROCESS_MAX_OUTPUT_BYTES,
        ) {
            Ok(output) => output,
            Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        if !output.status.success() {
            return Ok(None);
        }
        Ok(serde_json::from_slice(&output.stdout).ok())
    }

    #[cfg(all(test, unix))]
    fn repairs(&self, dispatcher: &Path) -> ProjectResult<()> {
        self.dispatch_repairs(&|request| Self::dispatch_executable(dispatcher, request))
            .map(|_| ())
    }

    pub fn serve(&self, dispatcher: &Path) -> ProjectResult<()> {
        let dispatcher = dispatcher.canonicalize()?;
        self.serve_with_dispatch(&AtomicBool::new(false), &|request| {
            Self::dispatch_executable(&dispatcher, request)
        })
    }

    pub fn serve_with_dispatch(
        &self,
        stopping: &AtomicBool,
        dispatch: &(impl Fn(&Value) -> ProjectResult<Option<Value>> + Sync),
    ) -> ProjectResult<()> {
        let _driver = self.driver_lock()?;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !stopping.load(Ordering::Acquire) {
                    let before = self.queue_file_stamp();
                    let progressed = match self.dispatch_repairs(dispatch) {
                        Ok(progressed) => progressed,
                        Err(error) => {
                            eprintln!("{error}");
                            false
                        }
                    };
                    if !progressed && self.queue_file_stamp() == before {
                        std::thread::sleep(IDLE_RECONCILE);
                    }
                }
            });
            while !stopping.load(Ordering::Acquire) {
                let before = self.queue_file_stamp();
                let progressed = match self.reconcile() {
                    Ok(progressed) => progressed,
                    Err(error) => {
                        eprintln!("{error}");
                        false
                    }
                };
                // Immediately re-reconcile whenever a landing succeeded, hit
                // replan, or new queue entries arrived during the pass; sleep
                // only when truly idle.
                if !progressed && self.queue_file_stamp() == before {
                    std::thread::sleep(IDLE_RECONCILE);
                }
            }
        });
        Ok(())
    }
}

/// One `refs/tofu/merge-queue` orphan pin found or repaired by
/// [`reconcile_merge_queue_pins_in_common_dir`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MergeQueuePinRepair {
    pub ref_name: String,
    pub path: String,
    pub size_bytes: u64,
    pub action: String,
    pub error: Option<String>,
}

#[derive(Default)]
pub(crate) struct MergeQueuePinReport {
    pub entries: Vec<MergeQueuePinRepair>,
    pub repaired: usize,
    pub errors: usize,
}

fn pin_oid_component(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse_merge_queue_doc_for_pins(bytes: &[u8]) -> Option<Value> {
    let payload: Value = serde_json::from_slice(bytes).ok()?;
    if !payload.is_object() || !payload.get("records").is_some_and(Value::is_object) {
        return None;
    }
    Some(payload)
}

fn read_merge_queue_doc_for_pins(common: &Path) -> Option<Value> {
    let bytes = crate::fs_compat::read_regular_nofollow_bounded(
        &common.join("tofu-merge-queue.json"),
        tofu_contracts::generated_storage_v2::MAX_PAYLOAD_BYTES as u64,
    )
    .ok()?;
    parse_merge_queue_doc_for_pins(&bytes)
}

fn live_merge_queue_pin_names(doc: &Value) -> HashSet<String> {
    let mut live = HashSet::new();
    let Some(records) = doc.get("records").and_then(Value::as_object) else {
        return live;
    };
    for (branch, record) in records {
        let source = record
            .get("sourceTip")
            .and_then(Value::as_str)
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        if !pin_oid_component(&source) {
            continue;
        }
        let key = mq_fingerprint("", branch, "");
        live.insert(format!("refs/tofu/merge-queue/{key}/{source}"));
    }
    live
}

/// Reconcile `refs/tofu/merge-queue/{key}/{source}` pins with the durable
/// `tofu-merge-queue.json` records.
///
/// Safety invariants (fail-closed, matching
/// `worktree_prune::inspect_or_repair_corrupt_git_refs_in_common_dir`):
/// - A 0-byte loose ref or a pin with an active `.lock` sibling is never
///   touched here; 0-byte refs are owned by the generic ref repair pass.
/// - Only regular files reached without following symlinks are inspected.
/// - Only refs whose path is a well-formed pin (`<64-hex key>/<40|64-hex oid>`)
///   and is absent from the live record set are deleted.
/// - If the queue document is missing, unreadable or malformed, no pin is
///   deleted (the live set is unprovable).
/// - In `apply` mode the queue state lock is held while re-reading the document
///   and deleting, so a concurrent `submit`/`settle` (which holds the same lock
///   around `pin` and `save`) cannot race a fresh pin ahead of its record.
pub(crate) fn reconcile_merge_queue_pins_in_common_dir(
    git_common_dir: &Path,
    apply: bool,
) -> MergeQueuePinReport {
    let mut report = MergeQueuePinReport::default();
    let Some(mut doc) = read_merge_queue_doc_for_pins(git_common_dir) else {
        return report;
    };
    let _lease = if apply {
        let lock_path = git_common_dir.join("tofu-merge-queue.lock");
        let file = match crate::fs_compat::open_lockfile_nofollow(&lock_path) {
            Ok(file) => file,
            Err(_) => return report,
        };
        if FileExt::lock_exclusive(&file).is_err() {
            return report;
        }
        match read_merge_queue_doc_for_pins(git_common_dir) {
            Some(fresh) => doc = fresh,
            None => return report,
        }
        Some(file)
    } else {
        None
    };
    let live = live_merge_queue_pin_names(&doc);
    let namespace_root = git_common_dir.join("refs/tofu/merge-queue");
    if !namespace_root.is_dir() {
        return report;
    }
    let refs_root = git_common_dir.join("refs");
    let mut files = Vec::new();
    crate::worktree_prune::walk_regular_files_no_symlinks(&namespace_root, &mut files);
    for (file, len) in files {
        if file
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".lock"))
        {
            continue;
        }
        if len == 0 || crate::worktree_prune::has_active_lock_file(&file) {
            continue;
        }
        let Ok(rel) = file.strip_prefix(git_common_dir) else {
            continue;
        };
        let ref_name = rel.to_string_lossy().replace('\\', "/");
        let Some((key, oid)) = ref_name
            .strip_prefix("refs/tofu/merge-queue/")
            .and_then(|rest| rest.split_once('/'))
        else {
            continue;
        };
        if key.len() != 64 || !pin_oid_component(key) || !pin_oid_component(oid) {
            continue;
        }
        if live.contains(&ref_name) {
            continue;
        }
        let path_str = file.to_string_lossy().into_owned();
        if apply {
            // Re-verify immediately before unlinking (fail-closed).
            let still_safe = fs::symlink_metadata(&file)
                .is_ok_and(|meta| meta.file_type().is_file() && meta.len() != 0)
                && !crate::worktree_prune::has_active_lock_file(&file);
            if !still_safe {
                continue;
            }
            match fs::remove_file(&file) {
                Ok(()) => {
                    report.repaired += 1;
                    crate::worktree_prune::prune_empty_ref_ancestors(&file, &refs_root);
                    report.entries.push(MergeQueuePinRepair {
                        ref_name,
                        path: path_str,
                        size_bytes: len,
                        action: "removed".into(),
                        error: None,
                    });
                }
                Err(error) => {
                    report.errors += 1;
                    report.entries.push(MergeQueuePinRepair {
                        ref_name,
                        path: path_str,
                        size_bytes: len,
                        action: "remove_failed".into(),
                        error: Some(error.to_string()),
                    });
                }
            }
        } else {
            report.entries.push(MergeQueuePinRepair {
                ref_name,
                path: path_str,
                size_bytes: len,
                action: "would_remove".into(),
                error: None,
            });
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn git(path: &Path, args: &[&str]) -> String {
        cl_git(path, args, &std::env::vars().collect(), &[], None, true)
            .unwrap()
            .stdout_str()
            .trim()
            .to_owned()
    }

    fn env() -> HashMap<String, String> {
        std::env::vars().collect()
    }

    /// A repository whose canonical checkout is `main` and whose writer is a
    /// dedicated linked worktree holding one committed change.
    fn repository(root: &TempDirGuard) -> (PathBuf, PathBuf) {
        let main = root.path().join("main");
        fs::create_dir(&main).unwrap();
        git(&main, &["init", "-qb", "main"]);
        git(&main, &["config", "user.name", "Test"]);
        git(&main, &["config", "user.email", "tests@example.invalid"]);
        fs::write(main.join("file"), "base\n").unwrap();
        git(&main, &["add", "."]);
        git(&main, &["commit", "-qm", "base"]);
        let writer = root.path().join("writer");
        git(
            &main,
            &["worktree", "add", "-qb", "writer", writer.to_str().unwrap()],
        );
        fs::write(writer.join("file"), "writer\n").unwrap();
        git(&writer, &["commit", "-qam", "writer edit"]);
        (main.canonicalize().unwrap(), writer.canonicalize().unwrap())
    }

    fn queue_document(main: &Path) -> PathBuf {
        main.join(".git").join("tofu-merge-queue.json")
    }

    #[cfg(unix)]
    #[test]
    fn blocked_branch_does_not_hold_ready_commits_or_dispatch_again_after_an_unrelated_merge() {
        let root = TempDirGuard::new("tofu-merge-queue-test-").unwrap();
        let writer = root.path().join("writer");
        let target = root.path().join("integration");
        fs::create_dir(&writer).unwrap();
        git(&writer, &["init", "-qb", "writer"]);
        git(&writer, &["config", "user.name", "Test"]);
        git(&writer, &["config", "user.email", "tests@example.invalid"]);
        fs::write(writer.join("conflict"), "origin\n").unwrap();
        git(&writer, &["add", "."]);
        git(&writer, &["commit", "-qm", "base"]);
        git(&writer, &["branch", "ready"]);
        git(&writer, &["branch", "blocked"]);
        git(
            &writer,
            &["worktree", "add", "-qb", "main", target.to_str().unwrap()],
        );
        fs::write(target.join("conflict"), "target\n").unwrap();
        git(&target, &["commit", "-qam", "target edit"]);
        git(&writer, &["switch", "-q", "blocked"]);
        fs::write(writer.join("conflict"), "source\n").unwrap();
        let source = {
            git(&writer, &["commit", "-qam", "source edit"]);
            git(&writer, &["rev-parse", "HEAD"])
        };
        git(&writer, &["switch", "-q", "ready"]);
        fs::write(writer.join("ready"), "submitted\n").unwrap();
        git(&writer, &["add", "ready"]);
        git(&writer, &["commit", "-qm", "ready"]);
        let env: HashMap<String, String> = std::env::vars().collect();
        let queue = LandingQueue::open(&target, env.clone()).unwrap();
        queue.submit("blocked", "owner-a", 1).unwrap();
        queue.reconcile().unwrap();
        let first_id = field(&queue.status().unwrap()["records"]["blocked"], "repairId").to_owned();
        assert!(!first_id.is_empty());
        let conflict_owner = queue
            .submit("blocked", "owner-b", 1)
            .expect_err("re-submitting blocked branch under another owner must fail");
        assert!(
            matches!(conflict_owner, ProjectError::Runtime(ref msg) | ProjectError::WorkspaceBusy(ref msg) | ProjectError::Permission(ref msg) | ProjectError::Value(ref msg) if !msg.is_empty()),
            "unexpected error for conflicting owner submit: {conflict_owner:?}"
        );
        queue.submit("ready", "owner-b", 1).unwrap();
        fs::write(writer.join("ready"), "later, unsubmitted\n").unwrap();
        git(&writer, &["commit", "-qam", "further work"]);
        fs::write(writer.join("conflict"), "uncommitted working edit\n").unwrap();
        let before = git(&writer, &["status", "--porcelain"]);
        drop(queue);

        let queue = LandingQueue::open(&target, env.clone()).unwrap();
        queue.drain().unwrap();
        let driver = queue.driver_lock().unwrap();
        let inherited = driver.0.try_clone().unwrap();
        drop(driver);
        queue
            .drain()
            .expect("an inherited descriptor must not retain the previous driver's lease");
        drop(inherited);
        assert_eq!(
            fs::read_to_string(target.join("ready")).unwrap(),
            "submitted\n"
        );
        assert_eq!(
            fs::read_to_string(writer.join("conflict")).unwrap(),
            "uncommitted working edit\n"
        );
        assert_eq!(git(&writer, &["status", "--porcelain"]), before);
        let state = queue.status().unwrap();
        assert_eq!(state["records"]["blocked"]["repairId"], first_id);
        assert_eq!(state["records"]["blocked"]["paths"], json!(["conflict"]));
        assert!(state["records"]["ready"].is_null());

        let dispatcher = root.path().join("dispatch");
        fs::write(
            &dispatcher,
            r#"#!/bin/sh
set -eu
request=$(cat)
case "$request" in *'"owner":"owner-a"'*) ;; *) exit 1 ;; esac
state="$0.received"
if test ! -f "$state"; then printf '%s' "$request" > "$state"; exit 1; fi
test "$(cat "$state")" = "$request"
id=$(printf '%s' "$request" | sed -n 's/^.*"commandId":"\([^"]*\)".*$/\1/p')
printf '{"commandId":"%s","disposition":"replayed"}\n' "$id"
"#,
        )
        .unwrap();
        fs::set_permissions(&dispatcher, fs::Permissions::from_mode(0o700)).unwrap();
        queue.repairs(&dispatcher).unwrap();
        assert!(queue.status().unwrap()["records"]["blocked"]["repair"]["commandId"].is_null());
        drop(queue);
        let queue = LandingQueue::open(&target, env).unwrap();
        queue.repairs(&dispatcher).unwrap();
        assert_eq!(
            queue.status().unwrap()["records"]["blocked"]["repair"]["commandId"],
            first_id
        );

        fs::write(writer.join("conflict"), "origin\n").unwrap();
        git(&writer, &["switch", "-q", "blocked"]);
        git(&writer, &["merge", "-s", "ours", "--no-edit", "main"]);
        fs::write(writer.join("conflict"), "target and source\n").unwrap();
        git(&writer, &["commit", "-qam", "repair"]);
        let repaired = queue.submit("blocked", "owner-a", 1).unwrap();
        assert_ne!(repaired["sourceTip"], source);
        queue.drain().unwrap();
        assert_eq!(
            fs::read_to_string(target.join("conflict")).unwrap(),
            "target and source\n"
        );
        assert_eq!(queue.status().unwrap()["records"], json!({}));
        assert!(git(&target, &["for-each-ref", "refs/tofu/merge-queue"]).is_empty());
    }

    #[test]
    fn a_missing_queue_document_is_bootstrapped_instead_of_refused() {
        let root = TempDirGuard::new("tofu-merge-queue-test-").unwrap();
        let (main, writer) = repository(&root);
        let path = queue_document(&main);
        assert!(!path.exists());

        let receipt = LandingQueue::checkpoint(&writer, "conversation", 1, env())
            .expect("an unbound repository bootstraps its queue document");

        assert_eq!(
            receipt["sourceTip"],
            json!(git(&writer, &["rev-parse", "HEAD"]))
        );
        let doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(doc["targetRef"], json!("refs/heads/main"));
        assert_eq!(doc["targetCheckout"], json!(main.to_str().unwrap()));
        assert!(!field(&doc, "targetCheckout").is_empty());
        // Honest degradation: with no integration checkout configured the intent
        // is bound to the developer's canonical checkout, and the caller is told
        // that instead of being told it landed on a healthy queue.
        let document = &receipt["queueDocument"];
        assert_eq!(document["state"], json!("created"));
        assert_eq!(document["source"], json!("canonical-checkout"));
        assert_eq!(document["degraded"], json!(true));
        assert_eq!(document["targetCheckout"], json!(main.to_str().unwrap()));
        assert!(field(document, "detail").contains("no integration checkout is configured"));
    }

    #[test]
    fn a_configured_integration_checkout_is_preferred_over_the_canonical_checkout() {
        let root = TempDirGuard::new("tofu-merge-queue-test-").unwrap();
        let (main, writer) = repository(&root);
        let integration = root.path().join("integration");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-qb",
                "integration",
                integration.to_str().unwrap(),
            ],
        );
        let integration = integration.canonicalize().unwrap();
        let mut configured = env();
        configured.insert(
            "TOFU_INTEGRATION_CHECKOUT".into(),
            integration.to_str().unwrap().into(),
        );

        let receipt = LandingQueue::checkpoint(&writer, "conversation", 1, configured)
            .expect("a configured integration checkout owns the bootstrapped document");

        let doc: Value = serde_json::from_slice(&fs::read(queue_document(&main)).unwrap()).unwrap();
        assert_eq!(doc["targetCheckout"], json!(integration.to_str().unwrap()));
        assert_eq!(doc["targetRef"], json!("refs/heads/integration"));
        assert_ne!(doc["targetCheckout"], json!(main.to_str().unwrap()));
        // The configured binding is the non-degraded path: the service drives it.
        let document = &receipt["queueDocument"];
        assert_eq!(document["source"], json!("configured-integration-checkout"));
        assert_eq!(document["degraded"], json!(false));
        assert_eq!(
            document["targetCheckout"],
            json!(integration.to_str().unwrap())
        );
    }

    #[test]
    fn a_blank_target_checkout_is_bootstrapped_instead_of_refused() {
        let root = TempDirGuard::new("tofu-merge-queue-test-").unwrap();
        let (main, writer) = repository(&root);
        let path = queue_document(&main);
        fs::write(
            &path,
            br#"{"targetRef":"refs/heads/main","targetCheckout":"","records":{}}"#,
        )
        .unwrap();

        let receipt = LandingQueue::checkpoint(&writer, "conversation", 1, env())
            .expect("a document without target metadata bootstraps itself");

        assert_eq!(
            receipt["sourceTip"],
            json!(git(&writer, &["rev-parse", "HEAD"]))
        );
        let doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(doc["targetCheckout"], json!(main.to_str().unwrap()));
        assert_eq!(doc["targetRef"], json!("refs/heads/main"));
        assert_eq!(receipt["queueDocument"]["state"], json!("repaired"));
        assert_eq!(receipt["queueDocument"]["degraded"], json!(true));
    }

    #[test]
    fn a_document_already_bound_to_the_canonical_checkout_is_reported_as_degraded() {
        let root = TempDirGuard::new("tofu-merge-queue-test-").unwrap();
        let (main, writer) = repository(&root);
        let path = queue_document(&main);
        fs::write(
            &path,
            format!(
                r#"{{"targetRef":"refs/heads/main","targetCheckout":{},"records":{{}}}}"#,
                json!(main.to_str().unwrap())
            ),
        )
        .unwrap();

        let receipt = LandingQueue::checkpoint(&writer, "conversation", 1, env())
            .expect("a bound document still accepts a checkpoint");

        // The document was not created here, but the receipt must still state
        // the verdict: an absent report would look as healthy as a configured
        // integration checkout.
        let document = &receipt["queueDocument"];
        assert_eq!(document["state"], json!("bound"));
        assert_eq!(document["source"], json!("canonical-checkout"));
        assert_eq!(document["degraded"], json!(true));
        assert_eq!(document["targetCheckout"], json!(main.to_str().unwrap()));
    }

    #[test]
    fn a_document_already_bound_to_a_dedicated_checkout_is_reported_as_healthy() {
        let root = TempDirGuard::new("tofu-merge-queue-test-").unwrap();
        let (main, writer) = repository(&root);
        let integration = root.path().join("integration");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-qb",
                "integration",
                integration.to_str().unwrap(),
            ],
        );
        let integration = integration.canonicalize().unwrap();
        let path = queue_document(&main);
        fs::write(
            &path,
            format!(
                r#"{{"targetRef":"refs/heads/integration","targetCheckout":{},"records":{{}}}}"#,
                json!(integration.to_str().unwrap())
            ),
        )
        .unwrap();

        let receipt = LandingQueue::checkpoint(&writer, "conversation", 1, env())
            .expect("a dedicated checkout bound by the document accepts a checkpoint");

        let document = &receipt["queueDocument"];
        assert_eq!(document["state"], json!("bound"));
        assert_eq!(document["source"], json!("dedicated-checkout"));
        assert_eq!(document["degraded"], json!(false));
        assert_eq!(
            document["targetCheckout"],
            json!(integration.to_str().unwrap())
        );
    }

    #[test]
    fn a_bound_queue_document_is_never_rewritten() {
        let root = TempDirGuard::new("tofu-merge-queue-test-").unwrap();
        let (main, writer) = repository(&root);
        let path = queue_document(&main);
        let bound = format!(
            r#"{{"targetRef":"refs/heads/main","targetCheckout":{},"records":{{}},"note":"keep"}}"#,
            json!(main.to_str().unwrap())
        );
        fs::write(&path, &bound).unwrap();
        let stamp = fs::metadata(&path).unwrap().modified().unwrap();

        let queue = LandingQueue::open(&main, env()).unwrap();
        assert_eq!(field(&queue.status().unwrap(), "note"), "keep");

        // A checkpoint that refuses before submission must leave the bound
        // document byte-identical instead of bootstrapping over it.
        fs::write(writer.join("file"), "uncommitted\n").unwrap();
        let error = LandingQueue::checkpoint(&writer, "conversation", 1, env())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("commit the verified writer changes before submitting"),
            "{error}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), bound);
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), stamp);
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_bootstrap_names_what_failed_instead_of_a_missing_configuration() {
        let root = TempDirGuard::new("tofu-merge-queue-test-").unwrap();
        let (main, writer) = repository(&root);
        let common = main.join(".git");
        let path = queue_document(&main);
        assert!(!path.exists());

        // Seal the common Git directory so the bootstrap can create neither its
        // lock nor the document. A privileged run ignores the mode bits, so it
        // gets a canonical checkout with no branch to bind instead: both are a
        // genuine bootstrap failure rather than a missing configuration.
        fs::set_permissions(&common, fs::Permissions::from_mode(0o500)).unwrap();
        if fs::write(common.join("probe"), b"").is_ok() {
            fs::remove_file(common.join("probe")).unwrap();
            git(&main, &["checkout", "-q", "--detach"]);
        }
        let error = LandingQueue::checkpoint(&writer, "conversation", 1, env())
            .unwrap_err()
            .to_string();
        fs::set_permissions(&common, fs::Permissions::from_mode(0o700)).unwrap();

        assert!(
            error.contains("cannot create the merge queue document"),
            "{error}"
        );
        assert!(
            !error.contains("no configured integration checkout"),
            "{error}"
        );
        assert!(!path.exists());
    }

    /// Four branches queued at four known ages with no process holding the
    /// driver lease: the shape a silently orphaned queue actually has.
    fn stranded_queue(root: &TempDirGuard) -> (PathBuf, LandingQueue) {
        let (main, _writer) = repository(root);
        let queue = LandingQueue::open(&main, env()).unwrap();
        let ages = [7200_i64, 5400, 3600, 1800];
        for index in 0..ages.len() {
            let branch = format!("feat-{index}");
            git(&main, &["branch", &branch, "main"]);
            queue.submit(&branch, "owner-a", 1).unwrap();
        }
        let path = queue_document(&main);
        let mut doc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        for (index, age) in ages.iter().enumerate() {
            doc["records"][format!("feat-{index}")]["submittedAt"] = json!(now() as i64 - age);
        }
        mq_atomic_write(&path.to_string_lossy(), &doc).unwrap();
        (main, queue)
    }

    #[test]
    fn a_queued_intent_without_a_driver_reports_the_missing_driver() {
        let root = TempDirGuard::new("tofu-merge-queue-test-").unwrap();
        let (main, writer) = repository(&root);
        assert!(
            !main
                .join(".git")
                .join("tofu-merge-queue.driver.lock")
                .exists(),
            "no driver ever ran on this repository"
        );

        let receipt = LandingQueue::checkpoint(&writer, "conversation", 1, env())
            .expect("the intent is durably submitted");

        // `queued` alone reads as success. The receipt has to say nothing will
        // merge it, which driver is missing, and what would process it.
        assert_eq!(receipt["recordState"], json!("queued"));
        assert_eq!(receipt["state"], json!("blocked"));
        assert_eq!(receipt["blocked"], json!(true));
        assert_eq!(receipt["blockedReason"]["kind"], json!("no-driver"));
        assert_eq!(receipt["driver"]["state"], json!("absent"));
        assert_eq!(receipt["driver"]["process"], json!("serve-landing-queue"));
        let command = field(&receipt["driver"], "command");
        assert!(command.contains("serve-landing-queue"), "{command}");
        assert!(command.contains(main.to_str().unwrap()), "{command}");
        let reason = &receipt["blockedReason"];
        assert_eq!(reason["process"], json!("serve-landing-queue"));
        assert!(field(reason, "detail").contains("no process holds"));
        assert_eq!(receipt["pendingCount"], json!(1));
        assert_eq!(receipt["strandedCount"], json!(1));

        // The durable intent is untouched: it still names its queued record so a
        // driver can settle it, and the document was not rewritten to blocked.
        let doc: Value = serde_json::from_slice(&fs::read(queue_document(&main)).unwrap()).unwrap();
        assert_eq!(doc["records"]["writer"]["state"], json!("queued"));
        assert_eq!(doc["records"]["writer"]["sourceTip"], receipt["sourceTip"]);
        // Reporting the verdict must not invent the driver it reports missing.
        assert!(!main
            .join(".git")
            .join("tofu-merge-queue.driver.lock")
            .exists());
    }

    #[test]
    fn a_live_driver_keeps_a_queued_intent_reported_as_queued() {
        let root = TempDirGuard::new("tofu-merge-queue-test-").unwrap();
        let (main, writer) = repository(&root);
        let queue = LandingQueue::open(&main, env()).unwrap();
        let _driver = queue
            .try_acquire_driver_lock()
            .expect("this test is the live driver");

        let receipt = LandingQueue::checkpoint(&writer, "conversation", 1, env())
            .expect("a driven queue accepts a checkpoint");

        assert_eq!(receipt["driver"]["state"], json!("live"));
        assert_eq!(receipt["state"], json!("queued"));
        assert_eq!(receipt["recordState"], json!("queued"));
        assert_eq!(receipt["blocked"], json!(false));
        assert_eq!(receipt["strandedCount"], json!(0));
        assert!(receipt.get("blockedReason").is_none());
    }

    #[test]
    fn stranded_intents_are_enumerable_with_their_age() {
        let root = TempDirGuard::new("tofu-merge-queue-test-").unwrap();
        let (_main, queue) = stranded_queue(&root);

        let report = queue.status_report().expect("the queue reports itself");
        assert_eq!(report["driver"]["state"], json!("absent"));
        assert_eq!(report["pendingCount"], json!(4));
        assert_eq!(report["strandedCount"], json!(4));
        assert!(
            report["oldestAgeSeconds"].as_u64().unwrap() >= 7200,
            "{report}"
        );
        let records = report["records"].as_array().expect("records enumerate");
        assert_eq!(records.len(), 4);
        for (index, age) in [7200_u64, 5400, 3600, 1800].iter().enumerate() {
            let record = records
                .iter()
                .find(|record| record["branch"] == json!(format!("feat-{index}")))
                .unwrap_or_else(|| panic!("feat-{index} is enumerated in {report}"));
            assert_eq!(record["stranded"], json!(true));
            assert!(
                record["ageSeconds"].as_u64().unwrap() >= *age,
                "feat-{index} age: {record}"
            );
        }

        // A live driver turns the same four records into four intents that are
        // being reconciled, so the report cannot be a hardcoded warning.
        let _driver = queue.try_acquire_driver_lock().unwrap();
        let driven = queue.status_report().unwrap();
        assert_eq!(driven["driver"]["state"], json!("live"));
        assert_eq!(driven["strandedCount"], json!(0));
        assert_eq!(driven["pendingCount"], json!(4));
        assert!(
            driven["oldestAgeSeconds"].as_u64().unwrap() >= 7200,
            "age survives the driver verdict: {driven}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn dispatch_executable_normal_output_parity() {
        let request = json!({"commandId": "cmd-1", "owner": "alice"});
        let echoed =
            LandingQueue::dispatch_executable(Path::new("cat"), &request).expect("dispatch cat");
        assert_eq!(echoed, Some(request.clone()));

        let failed = LandingQueue::dispatch_executable(Path::new("false"), &request)
            .expect("dispatch false");
        assert_eq!(failed, None);

        let empty =
            LandingQueue::dispatch_executable(Path::new("true"), &request).expect("dispatch true");
        assert_eq!(empty, None);
    }

    #[cfg(unix)]
    #[test]
    fn dispatch_executable_handles_large_stdin_without_deadlock() {
        let request = json!({
            "commandId": "cmd-large",
            "blob": "z".repeat(300 * 1024),
        });
        let echoed = LandingQueue::dispatch_executable(Path::new("cat"), &request)
            .expect("dispatch large cat");
        assert_eq!(echoed, Some(request));
    }

    #[cfg(unix)]
    #[test]
    fn dispatch_executable_returns_none_on_broken_pipe_exit_zero() {
        let request = json!({
            "commandId": "cmd-broken-pipe",
            "blob": "b".repeat(512 * 1024),
        });
        let res = LandingQueue::dispatch_executable(Path::new("true"), &request)
            .expect("dispatch true on large payload");
        assert_eq!(res, None);
    }

    /// A Worker branch has two names for one owner: its assignment id
    /// (`asgn-*`, held by the Coordinator's `review_project_work`) and the
    /// Worker conversation id (`worker-<sha256(assignment_id)[:16]>`, recorded
    /// by `integration_checkpoint` as its own `conversation_id`). A checkpoint
    /// written under the Worker conversation must be landable under the
    /// assignment id and keep the same canonical owner fields; a different
    /// owner must still be refused.
    #[test]
    fn a_worker_checkpoint_lands_under_its_assignment_identity() {
        let root = TempDirGuard::new("tofu-merge-queue-test-").unwrap();
        let (main, writer) = repository(&root);
        let assignment_id = "asgn-711fda8d669e";
        let worker = format!(
            "worker-{}",
            &tofu_bytes_util::sha256_hex(assignment_id.as_bytes())[..16]
        );
        let owner_user = 7;
        let branch = LandingQueue::current_branch(&writer, &env())
            .unwrap()
            .strip_prefix("refs/heads/")
            .expect("checked-out branch")
            .to_owned();

        let checked = LandingQueue::checkpoint(&writer, &worker, owner_user, env())
            .expect("the worker checkpoint is queued");
        assert_eq!(checked["owner"], json!(worker));
        assert_eq!(checked["ownerUserId"], json!(owner_user));

        let queue = LandingQueue::open(&main, env()).unwrap();
        let submitted = queue
            .submit(&branch, assignment_id, owner_user)
            .expect("the assignment id names the same owner as the worker checkpoint");
        assert_eq!(
            submitted["owner"],
            json!(worker),
            "the canonical owner is the Worker conversation"
        );
        assert_eq!(submitted["ownerUserId"], json!(owner_user));

        let foreign = queue
            .submit(&branch, "asgn-someone-else", owner_user)
            .expect_err("a foreign owner must still be refused");
        assert!(foreign.to_string().contains("different owner"), "{foreign}");

        let receipt = queue
            .land_branch(&branch, assignment_id, owner_user)
            .expect("the Coordinator lands the Worker's checkpoint");
        assert_eq!(receipt["landed"], json!(true), "{receipt}");
        assert_eq!(fs::read_to_string(main.join("file")).unwrap(), "writer\n");
    }

    fn merge_queue_ref_path(main: &Path, key: &str, oid: &str) -> PathBuf {
        main.join(".git")
            .join("refs/tofu/merge-queue")
            .join(key)
            .join(oid)
    }

    #[test]
    fn merge_queue_pin_reconcile_removes_zero_byte_and_orphan_pins_but_never_live_pins() {
        let root = TempDirGuard::new("tofu-merge-queue-pins-").unwrap();
        let (main, writer) = repository(&root);
        let branch = LandingQueue::current_branch(&writer, &env())
            .unwrap()
            .strip_prefix("refs/heads/")
            .expect("checked-out branch")
            .to_owned();
        let queue = LandingQueue::open(&main, env()).unwrap();
        let submitted = queue.submit(&branch, "owner-a", 1).unwrap();
        let source = submitted["sourceTip"].as_str().unwrap().to_owned();
        let live_key = mq_fingerprint("", &branch, "");
        let live_path = merge_queue_ref_path(&main, &live_key, &source);
        assert_eq!(fs::metadata(&live_path).unwrap().len(), 41);
        assert_eq!(
            fs::read_to_string(&live_path).unwrap(),
            format!("{source}\n")
        );

        // 0-byte interrupted-write residue inside the merge-queue namespace.
        let zero_key = "a".repeat(64);
        let zero_oid = "b".repeat(40);
        let zero_path = merge_queue_ref_path(&main, &zero_key, &zero_oid);
        fs::create_dir_all(zero_path.parent().unwrap()).unwrap();
        fs::write(&zero_path, b"").unwrap();

        // Non-zero pin whose branch/source no longer exists in the queue document.
        let orphan_key = "c".repeat(64);
        let head = git(&main, &["rev-parse", "HEAD"]);
        let orphan_ref = format!("refs/tofu/merge-queue/{orphan_key}/{head}");
        git(&main, &["update-ref", &orphan_ref, &head]);
        let orphan_path = merge_queue_ref_path(&main, &orphan_key, &head);
        assert_eq!(fs::metadata(&orphan_path).unwrap().len(), 41);

        // A pin with an active `.lock` sibling is in flight and must survive.
        let locked_oid = "d".repeat(40);
        let locked_path = merge_queue_ref_path(&main, &"e".repeat(64), &locked_oid);
        fs::create_dir_all(locked_path.parent().unwrap()).unwrap();
        fs::write(&locked_path, format!("{locked_oid}\n")).unwrap();
        let locked_lock = PathBuf::from(format!("{}.lock", locked_path.to_string_lossy()));
        fs::write(&locked_lock, b"").unwrap();

        #[cfg(unix)]
        let symlink_path = {
            let p = merge_queue_ref_path(&main, &"f".repeat(64), &"1".repeat(40));
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&live_path, &p).unwrap();
            p
        };

        let common = PathBuf::from(git(
            &main,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        ));
        let dry =
            crate::worktree_prune::inspect_or_repair_corrupt_git_refs_in_common_dir(&common, false);
        assert_eq!(dry.errors, 0, "{dry:?}");
        assert_eq!(dry.repaired, 0, "{dry:?}");
        assert!(dry.corrupt_refs.iter().any(|r| r.kind == "loose_ref"
            && r.ref_name == format!("refs/tofu/merge-queue/{zero_key}/{zero_oid}")
            && r.action == "would_remove"));
        assert!(dry
            .corrupt_refs
            .iter()
            .any(|r| r.kind == "merge_queue_orphan_pin"
                && r.ref_name == orphan_ref
                && r.action == "would_remove"));
        assert!(zero_path.exists(), "dry-run must not delete");
        assert!(orphan_path.exists(), "dry-run must not delete");
        assert!(live_path.exists());
        assert!(locked_path.exists());

        let applied =
            crate::worktree_prune::inspect_or_repair_corrupt_git_refs_in_common_dir(&common, true);
        assert_eq!(applied.errors, 0, "{applied:?}");
        assert_eq!(applied.repaired, 2, "{applied:?}");
        assert!(
            !zero_path.exists(),
            "0-byte merge-queue ref must be removed"
        );
        assert!(!orphan_path.exists(), "orphan pin must be removed");
        assert!(live_path.exists(), "live documented pin must be preserved");
        assert_eq!(fs::metadata(&live_path).unwrap().len(), 41);
        assert_eq!(
            fs::read_to_string(&live_path).unwrap(),
            format!("{source}\n")
        );
        assert!(locked_path.exists(), "locked pin must be preserved");
        #[cfg(unix)]
        assert!(
            fs::symlink_metadata(&symlink_path)
                .unwrap()
                .file_type()
                .is_symlink(),
            "symlink must never be followed or removed"
        );

        // Re-entrant: a second apply finds nothing and keeps every live pin.
        let again =
            crate::worktree_prune::inspect_or_repair_corrupt_git_refs_in_common_dir(&common, true);
        assert_eq!(again.errors, 0, "{again:?}");
        assert_eq!(again.repaired, 0, "{again:?}");
        assert!(live_path.exists());
        assert!(locked_path.exists());

        // Releasing the in-flight lock lets the next apply reconcile that pin too.
        fs::remove_file(&locked_lock).unwrap();
        let after_lock =
            crate::worktree_prune::inspect_or_repair_corrupt_git_refs_in_common_dir(&common, true);
        assert_eq!(after_lock.errors, 0, "{after_lock:?}");
        assert_eq!(after_lock.repaired, 1, "{after_lock:?}");
        assert!(!locked_path.exists());
        assert!(live_path.exists());
    }

    #[test]
    fn merge_queue_pin_reconcile_fails_closed_on_corrupt_document_and_recovers() {
        let root = TempDirGuard::new("tofu-merge-queue-pins-corrupt-").unwrap();
        let (main, writer) = repository(&root);
        let branch = LandingQueue::current_branch(&writer, &env())
            .unwrap()
            .strip_prefix("refs/heads/")
            .expect("checked-out branch")
            .to_owned();
        let queue = LandingQueue::open(&main, env()).unwrap();
        let submitted = queue.submit(&branch, "owner-a", 1).unwrap();
        let source = submitted["sourceTip"].as_str().unwrap().to_owned();
        let live_key = mq_fingerprint("", &branch, "");
        let live_path = merge_queue_ref_path(&main, &live_key, &source);

        let zero_path = merge_queue_ref_path(&main, &"2".repeat(64), &"3".repeat(40));
        fs::create_dir_all(zero_path.parent().unwrap()).unwrap();
        fs::write(&zero_path, b"").unwrap();
        let orphan_key = "4".repeat(64);
        let orphan_oid = "5".repeat(40);
        let orphan_path = merge_queue_ref_path(&main, &orphan_key, &orphan_oid);
        fs::create_dir_all(orphan_path.parent().unwrap()).unwrap();
        fs::write(&orphan_path, format!("{orphan_oid}\n")).unwrap();

        let doc_path = queue_document(&main);
        let healthy_doc = fs::read(&doc_path).unwrap();
        fs::write(&doc_path, b"{not-json").unwrap();

        let common = PathBuf::from(git(
            &main,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        ));
        let unprovable =
            crate::worktree_prune::inspect_or_repair_corrupt_git_refs_in_common_dir(&common, true);
        assert_eq!(unprovable.errors, 0, "{unprovable:?}");
        // 0-byte corruption is removed unconditionally; non-zero pins are unprovable
        // while the document is unreadable, so nothing else is deleted.
        assert!(!zero_path.exists());
        assert_eq!(unprovable.repaired, 1, "{unprovable:?}");
        assert!(
            orphan_path.exists(),
            "fail-closed: orphan pin stays without a doc"
        );
        assert!(
            live_path.exists(),
            "fail-closed: live pin stays without a doc"
        );

        // Restoring the document makes the same pass converge on the orphan only.
        fs::write(&doc_path, &healthy_doc).unwrap();
        let recovered =
            crate::worktree_prune::inspect_or_repair_corrupt_git_refs_in_common_dir(&common, true);
        assert_eq!(recovered.errors, 0, "{recovered:?}");
        assert_eq!(recovered.repaired, 1, "{recovered:?}");
        assert!(!orphan_path.exists());
        assert!(live_path.exists());
        assert_eq!(fs::metadata(&live_path).unwrap().len(), 41);
    }
}
