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

#[path = "git_landing_queue_status.rs"]
mod status_readonly;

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
    /// The lease permits reconciliation (repair dispatch and publication both
    /// run under it), but holding it is not itself evidence of progress. The
    /// probe opens an existing lock file read-only, never waits and never
    /// creates the file, so reading a queue cannot disturb or invent a driver.
    fn driver_lease_held(&self) -> ProjectResult<bool> {
        let path = self.common.join("tofu-merge-queue.driver.lock");
        let lease = match OpenOptions::new().read(true).open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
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
        let binding = mq_binding_source(&self.common, &self.checkout, &self.env);
        self.driver_report_for(Some(binding), "bound")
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
        let active_ops = cl_operations_in_progress(&writer, &queue.env)?;
        let porcelain = cl_git(
            &writer,
            &["status", "--porcelain", "-z"],
            &queue.env,
            &[],
            None,
            true,
        )?
        .stdout;
        if !active_ops.is_empty() || !porcelain.is_empty() {
            let mut details = Vec::new();
            if !active_ops.is_empty() {
                details.push(format!(
                    "in-progress git operations: {}",
                    active_ops.join(", ")
                ));
            }
            if !porcelain.is_empty() {
                let dirty_entries = format_porcelain_z_entries(&porcelain);
                if !dirty_entries.is_empty() {
                    details.push(format!(
                        "dirty worktree entries ({}): {}",
                        dirty_entries.len(),
                        dirty_entries.join(", ")
                    ));
                }
            }
            let message = if details.is_empty() {
                "commit the verified writer changes before submitting the checkpoint".to_owned()
            } else {
                format!(
                    "commit the verified writer changes before submitting the checkpoint ({})",
                    details.join("; ")
                )
            };
            return Err(landing_err(&message));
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
        self.land_branch_with_options(branch, owner, user_id, &publication::LandOptions::default())
    }

    pub fn land_branch_with_options(
        &self,
        branch: &str,
        owner: &str,
        user_id: i64,
        options: &publication::LandOptions,
    ) -> ProjectResult<Value> {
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
        let result = publication::land_verified_with_options(
            &verified_top,
            &verified_index,
            branch,
            options,
            &self.env,
        )?;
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
            if !matches!(
                field(&recovered, "status"),
                "no_pending_landing" | "landed" | "already-merged"
            ) {
                return Err(landing_err(format!(
                    "cannot recover the integration checkout: {recovered}"
                )));
            }
            if matches!(field(&recovered, "status"), "landed" | "already-merged") {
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
            // Validate commit ID before invoking Git.
            if !matches!(source.len(), 40 | 64)
                || !source.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                errors.push(format!("invalid commit ID for queued branch {branch}"));
                continue;
            }
            if field(&record, "state") == "blocked" && field(&record, "fingerprint") == fingerprint
            {
                // Retire blocked records whose commit has already landed onto target.
                if bl_is_ancestor(&self.checkout, source, &head, &self.env).unwrap_or(false) {
                    let already = json!({
                        "status": "already-merged",
                        "commit": head,
                        "previous_head": head,
                        "source": source,
                    });
                    self.settle(&record, &already, &head)?;
                    progressed = true;
                }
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
            } else if matches!(status, "replan" | "already-merged") {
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

/// Parse NUL-delimited `git status --porcelain -z` output into compact
/// `XY path` (or `XY old -> new` for renames/copies) entries so checkpoint
/// refusal diagnostics name the exact uncommitted/untracked files.
fn format_porcelain_z_entries(stdout: &[u8]) -> Vec<String> {
    let mut entries = Vec::new();
    let mut parts = stdout.split(|&b| b == 0).peekable();
    while let Some(raw) = parts.next() {
        if raw.is_empty() {
            continue;
        }
        let text = String::from_utf8_lossy(raw);
        let Some((xy, path)) = text.split_at_checked(3) else {
            entries.push(text.trim().to_owned());
            continue;
        };
        let status = xy.trim();
        let is_rename_or_copy = xy
            .as_bytes()
            .get(..2)
            .is_some_and(|pair| pair.iter().any(|&c| c == b'R' || c == b'C'));
        if is_rename_or_copy {
            if let Some(orig) = parts.next().filter(|p| !p.is_empty()) {
                entries.push(format!(
                    "{status} {} -> {path}",
                    String::from_utf8_lossy(orig)
                ));
                continue;
            }
        }
        entries.push(format!("{status} {path}"));
    }
    entries
}

#[cfg(test)]
#[path = "git_landing_queue_tests.rs"]
mod tests;
