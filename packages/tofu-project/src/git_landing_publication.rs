//! Native orchestration for the checkout landing engine. A private recovery
//! record precedes file and index changes. The target ref moves last by CAS.

use super::*;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use tofu_contracts::assignment_publication::DeliveryMode;

use crate::landing_ops_core::{
    cl_land_command, cl_target_write_denial, TargetWriteDenial, CANNOT_WRITE_TARGET_CHECKOUT,
};
use crate::landing_source_pin::{self, SourcePin};

#[path = "git_landing_publication/assignment.rs"]
mod assignment;
pub use assignment::{deliver_assignment_delta, AssignmentDelta};
#[path = "git_landing_publication/input_snapshot.rs"]
mod input_snapshot;
#[path = "git_landing_publication/managed_adoption.rs"]
pub(crate) mod managed_adoption;
pub(crate) use input_snapshot::record_working_input;

const PENDING: &str = "tofu-landing-pending.json";
/// Content identity reported for a checkout with no index file at all. An empty
/// index stages nothing, so it is the empty tree; the marker is spelled apart
/// from any object id so it can never collide with a real tree.
const EMPTY_INDEX_TREE: &str = "tofu-empty-index-tree";

struct IndexLock {
    index: Option<OwnedGitLock>,
    lease: File,
}

struct OwnedGitLock {
    path: PathBuf,
    owner: PathBuf,
}

impl IndexLock {
    fn acquire(index: &Path) -> ProjectResult<Self> {
        let mut opts = OpenOptions::new();
        opts.create(true).truncate(false).write(true);
        crate::fs_compat::set_open_mode(&mut opts, 0o600);
        let lease = opts
            // landing-fix: 166d58ed5 tofu-landing-publication.lock
            .open(index.with_file_name("tofu-landing-publication.lock"))?;
        // Serialize competing native publishers cleanly via blocking flock
        // instead of failing immediately with WorkspaceBusy; an external Git
        // `.git/index.lock` still fails immediately in `OwnedGitLock::acquire`.
        FileExt::lock_exclusive(&lease)?;
        let lock = match OwnedGitLock::acquire(index, "index") {
            Ok(lock) => lock,
            Err(error) => {
                let _ = FileExt::unlock(&lease);
                return Err(error);
            }
        };
        Ok(Self {
            index: Some(lock),
            lease,
        })
    }
}

impl Drop for IndexLock {
    fn drop(&mut self) {
        // Release `.git/index.lock` FIRST before unlocking the native lease so
        // the next waiting publisher never races against our unlink.
        drop(self.index.take());
        let _ = FileExt::unlock(&self.lease);
    }
}

impl OwnedGitLock {
    fn acquire(target: &Path, name: &str) -> ProjectResult<Self> {
        let path = target.with_file_name(format!("{name}.lock"));
        let owner = target.with_file_name(format!("tofu-landing-{name}-owner"));
        // The kernel releases the publication lease on process exit. Matching inodes prove
        // that any surviving Git lock came from this publisher.
        if Self::owns(&path, &owner) {
            fs::remove_file(&path)?;
        }
        match fs::remove_file(&owner) {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        let mut owner_opts = OpenOptions::new();
        owner_opts.write(true).create_new(true);
        crate::fs_compat::set_open_mode(&mut owner_opts, 0o600);
        #[cfg(unix)]
        owner_opts.open(&owner)?;
        #[cfg(not(unix))]
        {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let mut owner_file = owner_opts.open(&owner)?;
            owner_file.write_all(
                format!("tofu-landing-owner:{}:{seq}\n", std::process::id()).as_bytes(),
            )?;
            owner_file.flush()?;
        }
        let lock = Self { path, owner };
        fs::hard_link(&lock.owner, &lock.path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                ProjectError::WorkspaceBusy(format!(
                    "Git {name} lock exists at {}",
                    lock.path.display()
                ))
            } else {
                error.into()
            }
        })?;
        Ok(lock)
    }

    fn owns(path: &Path, owner: &Path) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            match (fs::symlink_metadata(path), fs::symlink_metadata(owner)) {
                (Ok(path), Ok(owner)) => {
                    path.is_file()
                        && owner.is_file()
                        && path.dev() == owner.dev()
                        && path.ino() == owner.ino()
                }
                _ => false,
            }
        }
        #[cfg(not(unix))]
        {
            match (fs::symlink_metadata(path), fs::symlink_metadata(owner)) {
                (Ok(path_meta), Ok(owner_meta))
                    if path_meta.is_file()
                        && owner_meta.is_file()
                        && path_meta.len() > 0
                        && path_meta.len() == owner_meta.len() =>
                {
                    match (fs::read(path), fs::read(owner)) {
                        (Ok(p), Ok(o)) => p.starts_with(b"tofu-landing-owner:") && p == o,
                        _ => false,
                    }
                }
                _ => false,
            }
        }
    }
}

impl Drop for OwnedGitLock {
    fn drop(&mut self) {
        if Self::owns(&self.path, &self.owner) {
            let _ = fs::remove_file(&self.path);
        }
        let _ = fs::remove_file(&self.owner);
    }
}

/// What the attempt that published a pending record actually did before it
/// stopped. The two names are the claim an operator reads, so they spell out the
/// difference between a landing that cost nothing and one that needs recovery.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
enum LandingState {
    /// The record was published and the attempt never reached its first
    /// mutation: no planned path, index byte, delivery ref or branch ref
    /// changed. There is nothing to recover, so the next landing may replace
    /// the record.
    #[serde(rename = "aborted-before-mutation")]
    AbortedBeforeMutation,
    /// The attempt reached its first mutation, so only recovery can tell how
    /// far it got.
    #[serde(rename = "interrupted-mid-mutation")]
    InterruptedMidMutation,
}

impl LandingState {
    const fn name(self) -> &'static str {
        match self {
            Self::AbortedBeforeMutation => "aborted-before-mutation",
            Self::InterruptedMidMutation => "interrupted-mid-mutation",
        }
    }
}

impl Default for LandingState {
    /// A record written by a binary that did not record this may describe a real
    /// interruption, so it keeps blocking until the checkout proves otherwise.
    fn default() -> Self {
        Self::InterruptedMidMutation
    }
}

/// The named outcome an attempt reports when it withdraws its own record.
// landing-fix: f16332b68 aborted-before-mutation
const ABORTED_NOTE: &str = "state=aborted-before-mutation: no planned path, index byte or ref \
changed and the pending landing record was withdrawn, so this landing needs no recovery";

#[derive(Serialize, Deserialize)]
struct PendingLanding {
    branch_ref: String,
    head: String,
    commit: String,
    source: String,
    index_before: String,
    index_after: String,
    prepared_index: String,
    steps: Vec<Value>,
    /// What the attempt did before it stopped. Absent means a real interruption,
    /// because a record that cannot say might be one.
    #[serde(default)]
    state: LandingState,
    #[serde(default)]
    input_snapshot: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    managed_admin: Vec<managed_adoption::AdminWrite>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    delivery_ref: Option<String>,
    #[serde(default, skip_serializing_if = "DeliveryMode::is_working_tree")]
    delivery_mode: DeliveryMode,
}

fn read_regular(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;

    let mut file = crate::fs_compat::open_regular_nofollow(path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn read(path: &Path) -> ProjectResult<Vec<u8>> {
    read_regular(path).map_err(|error| landing_err(format!("reading {}: {error}", path.display())))
}

fn read_record(path: &Path) -> ProjectResult<PendingLanding> {
    let bytes = crate::fs_compat::read_regular_nofollow_bounded(
        path,
        git_lanes_engine::METADATA_SUBPROCESS_MAX_OUTPUT_BYTES as u64,
    )?;
    serde_json::from_slice(&bytes)
        .map_err(|error| landing_err(format!("Invalid publication receipt: {error}")))
}

fn write_record(path: &Path, record: &PendingLanding) -> ProjectResult<()> {
    write_atomic(
        path,
        &serde_json::to_vec(record).map_err(|error| landing_err(error.to_string()))?,
        0o600,
    )
}

/// Say on disk that this attempt is about to mutate the checkout.
///
/// The record is published before the first mutation so a crash is recoverable,
/// but until that first mutation lands the record must not be able to claim an
/// interruption: nothing is mutated while it still says nothing was mutated, and
/// this transition runs immediately before the first mutating call.
fn begin_mutation(record_path: &Path, record: &PendingLanding) -> ProjectResult<()> {
    if record.state == LandingState::InterruptedMidMutation {
        return Ok(());
    }
    let mut mutated =
        serde_json::to_value(record).map_err(|error| landing_err(error.to_string()))?;
    mutated["state"] = json!(LandingState::InterruptedMidMutation.name());
    write_atomic(
        record_path,
        &serde_json::to_vec(&mutated).map_err(|error| landing_err(error.to_string()))?,
        0o600,
    )
}

/// An existing pending record, read without trusting what it claims.
enum PendingRecord {
    Absent,
    Record(Box<PendingLanding>),
    /// Present but unreadable: never treated as harmless.
    Unreadable,
}

fn read_pending(index: &Path) -> PendingRecord {
    let path = pending_path(index);
    if fs::symlink_metadata(&path).is_err() {
        return PendingRecord::Absent;
    }
    match read_record(&path) {
        Ok(record) => PendingRecord::Record(Box::new(record)),
        Err(_) => PendingRecord::Unreadable,
    }
}

/// What a pending record allows an already planned landing to do.
enum PendingVerdict {
    /// No record, or one whose attempt provably mutated nothing. The second
    /// value names a record that this landing may replace.
    Replaceable(Option<LandingState>),
    /// A mutation may have happened, so only recovery may proceed.
    Blocked,
}

/// Does the checkout still prove that the pending attempt mutated nothing?
///
/// Only then may its record be replaced or withdrawn. The branch ref must still
/// point at the recorded `head`, the index the attempt prepared must never have
/// been installed, and every planned path must still hold the preimage the
/// record captured. Any doubt answers `false`, which keeps the refusal.
fn aborted_before_mutation(
    top: &str,
    index: &Path,
    record: &PendingLanding,
    env: &HashMap<String, String>,
) -> bool {
    let root = Path::new(top);
    if record.branch_ref.is_empty() || record.head.is_empty() {
        return false;
    }
    match cl_rev(root, &record.branch_ref, env) {
        Ok(head) if head == record.head => {}
        _ => return false,
    }
    let Ok(live) = read_index(index, true) else {
        return false;
    };
    if hash(&live) != record.index_before {
        // Installing the bytes the plan prepared is the attempt's only index
        // mutation, so live staged content that still differs from them proves
        // the installation never happened. `git status` rewrites identical
        // staged content with new stat data, so the byte digest alone is not
        // enough; an index that cannot be parsed keeps the digest verdict.
        let Ok(prepared) = decode_b64(&record.prepared_index) else {
            return false;
        };
        if prepared.is_empty() || hash(&prepared) != record.index_after {
            return false;
        }
        match (
            index_content_tree(root, &live, env),
            index_content_tree(root, &prepared, env),
        ) {
            (Some(live_tree), Some(prepared_tree)) if live_tree != prepared_tree => {}
            _ => return false,
        }
    }
    for step in &record.steps {
        if step["action"] == "keep" {
            continue;
        }
        let Some(path) = step["path"].as_str() else {
            return false;
        };
        let Ok(current) = cl_read_current(top, path, false) else {
            return false;
        };
        if current["fingerprint"] != step["current"]["fingerprint"] {
            return false;
        }
    }
    true
}

/// Decide what a pending record means for a landing that holds the publication
/// lock.
fn pending_verdict(top: &str, index: &Path, env: &HashMap<String, String>) -> PendingVerdict {
    match read_pending(index) {
        PendingRecord::Absent => PendingVerdict::Replaceable(None),
        PendingRecord::Unreadable => PendingVerdict::Blocked,
        PendingRecord::Record(record) => match record.state {
            // The attempt itself said a mutation was in flight; no later reader
            // gets to decide that it was not.
            LandingState::InterruptedMidMutation => PendingVerdict::Blocked,
            LandingState::AbortedBeforeMutation => {
                if aborted_before_mutation(top, index, &record, env) {
                    PendingVerdict::Replaceable(Some(LandingState::AbortedBeforeMutation))
                } else {
                    PendingVerdict::Blocked
                }
            }
        },
    }
}

fn withdraw_record(record_path: &Path) -> ProjectResult<()> {
    match fs::remove_file(record_path) {
        Ok(()) => sync_parent(record_path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(landing_err(format!(
            "withdrawing {}: {error}",
            record_path.display()
        ))),
    }
}

/// Name the pre-mutation outcome on the error the caller already reports without
/// changing what failed.
fn note_aborted(error: ProjectError, note: &str) -> ProjectError {
    match error {
        ProjectError::Value(message) => ProjectError::Value(format!("{message}; {note}")),
        ProjectError::Type(message) => ProjectError::Type(format!("{message}; {note}")),
        ProjectError::Key(message) => ProjectError::Key(format!("{message}; {note}")),
        ProjectError::Runtime(message) => ProjectError::Runtime(format!("{message}; {note}")),
        ProjectError::Permission(message) => ProjectError::Permission(format!("{message}; {note}")),
        ProjectError::Aborted(message) => ProjectError::Aborted(format!("{message}; {note}")),
        ProjectError::WorkspaceBusy(message) => {
            ProjectError::WorkspaceBusy(format!("{message}; {note}"))
        }
        ProjectError::ProjectDispatch(message) => {
            ProjectError::ProjectDispatch(format!("{message}; {note}"))
        }
        ProjectError::Os(message) => ProjectError::Os(format!("{message}; {note}")),
        ProjectError::FileNotFound(message) => {
            ProjectError::FileNotFound(format!("{message}; {note}"))
        }
        other => other,
    }
}

/// A record may not outlive the attempt that wrote it unless a mutation can have
/// happened. Leaving one behind makes every later landing refuse with `an
/// interrupted landing is pending` because of an interruption that never
/// occurred, so an attempt that stops before mutating withdraws it and says so.
fn settle_attempt<T>(
    top: &str,
    index: &Path,
    record_path: &Path,
    record: &PendingLanding,
    outcome: ProjectResult<T>,
    env: &HashMap<String, String>,
) -> ProjectResult<T> {
    let state = match read_pending(index) {
        // Absent on Ok: the attempt finished and already withdrew its own record.
        // Absent on Err: the attempt failed before publishing its recovery
        // record (or right after withdrawing it); only note pre-mutation when
        // the checkout itself still proves nothing changed.
        PendingRecord::Absent => {
            return match outcome {
                Ok(value) => Ok(value),
                Err(error) if aborted_before_mutation(top, index, record, env) => {
                    Err(note_aborted(error, ABORTED_NOTE))
                }
                Err(error) => Err(error),
            };
        }
        // Unreadable: leave it for recovery to read rather than guess.
        PendingRecord::Unreadable => return outcome,
        PendingRecord::Record(pending) => pending.state,
    };
    // The writing attempt knows its own ordering: it flipped the record before
    // its first mutation, so a record still naming the pre-mutation state proves
    // this attempt mutated nothing. A record that names a mutation in flight is
    // withdrawn only when the checkout itself proves nothing landed.
    if state == LandingState::InterruptedMidMutation
        && !aborted_before_mutation(top, index, record, env)
    {
        return outcome;
    }
    withdraw_record(record_path)?;
    match outcome {
        Ok(value) => Ok(value),
        Err(error) => Err(note_aborted(error, ABORTED_NOTE)),
    }
}

fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn sync(path: &Path) -> ProjectResult<()> {
    #[cfg(not(unix))]
    if path.is_dir() {
        return Ok(());
    }
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(|error| landing_err(format!("syncing {}: {error}", path.display())))
}

fn sync_parent(path: &Path) -> ProjectResult<()> {
    let parent = path
        .parent()
        .ok_or_else(|| landing_err(format!("{} has no parent directory", path.display())))?;
    sync(parent)
}

fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> ProjectResult<()> {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let temporary = path.with_file_name(format!(".tofu-landing-{}-{seq}", std::process::id()));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    crate::fs_compat::set_open_mode(&mut opts, mode);
    let mut output = opts
        .open(&temporary)
        .map_err(|error| landing_err(format!("creating {}: {error}", temporary.display())))?;
    let guard = PreparedLandingIndex(temporary);
    output
        .write_all(bytes)
        .and_then(|_| output.sync_all())
        .map_err(|error| landing_err(format!("writing {}: {error}", guard.0.display())))?;
    fs::rename(&guard.0, path)
        .map_err(|error| landing_err(format!("publishing {}: {error}", path.display())))?;
    sync_parent(path)
}

pub(crate) fn checkout(
    start: &Path,
    env: &HashMap<String, String>,
) -> ProjectResult<(String, PathBuf)> {
    let out = cl_git(
        start,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-path",
            "index",
        ],
        env,
        &[],
        None,
        true,
    )?
    .stdout_str();
    let mut lines = out.lines();
    let top = lines
        .next()
        .filter(|line| !line.is_empty())
        .ok_or_else(|| landing_err("git rev-parse omitted the repository top-level"))?
        .to_owned();
    let index = lines
        .next()
        .filter(|line| !line.is_empty())
        .ok_or_else(|| landing_err("git rev-parse omitted the index path"))?;
    Ok((top, PathBuf::from(index)))
}

pub(super) fn pending_path(index: &Path) -> PathBuf {
    index.with_file_name(PENDING)
}

fn ok(value: &Value) -> bool {
    value["status"] == "ok"
}

fn string<'a>(value: &'a Value, field: &str) -> ProjectResult<&'a str> {
    value[field]
        .as_str()
        .ok_or_else(|| landing_err(format!("landing plan has no {field}")))
}

fn paths(steps: &[Value]) -> Vec<Value> {
    steps
        .iter()
        .map(|step| {
            json!({
                "path": step["path"],
                "old": step["old"],
                "new": step["new"],
                "current_kind": step["current"]["kind"],
                "current_fingerprint": step["current"]["fingerprint"],
            })
        })
        .collect()
}

fn index_entries(steps: &[Value]) -> Vec<Value> {
    steps
        .iter()
        .map(|step| {
            json!({
                "path": step["path"],
                "new_mode": step["new"]["mode"],
                "new_oid": step["new"]["oid"],
            })
        })
        .collect()
}

fn same_file(observed: &Value, expected: &Value) -> bool {
    observed["kind"] == expected["kind"]
        && observed["data_b64"] == expected["data_b64"]
        && observed["executable"] == expected["executable"]
}

fn after(step: &Value) -> Value {
    match step["action"].as_str() {
        Some("write") => json!({
            "kind": if step["new"]["mode"] == "120000" { "link" } else { "file" },
            "data_b64": step["data_b64"],
            "executable": step["executable"],
        }),
        Some("delete") => json!({"kind": "missing", "data_b64": "", "executable": false}),
        _ => step["current"].clone(),
    }
}

/// Refuse a landing whose only unavoidable write — the target checkout's
/// working tree — is outside the write ruleset this process was granted. It runs
/// before the merge commit, the index lock and the recovery record, so the
/// refusal leaves the checkout exactly as it was and names both the boundary and
/// the command a caller outside that ruleset runs.
fn cannot_write_target_checkout(
    top: &str,
    denial: &TargetWriteDenial,
    branch: &str,
    branch_ref: &str,
    target: &str,
    tip: &str,
) -> Value {
    let command = cl_land_command(branch, Path::new(top));
    let mut refused = refused_json(
        &format!(
            "{CANNOT_WRITE_TARGET_CHECKOUT}: {}. Landing has to create, replace or remove entries \
             in that directory, so it stops here instead of failing halfway through the file set.",
            denial.detail()
        ),
        vec![denial.dir.display().to_string()],
        &format!(
            "Run `{command}` from a process whose write ruleset includes {top} (a project \
             conversation, not a worker sandbox); it lands {branch_ref} at tip {tip} into {target}. \
             This refusal mutated nothing, so there is nothing to recover: no merge commit, index \
             byte, working file or record changed."
        ),
    );
    refused["refusal"] = Value::from(CANNOT_WRITE_TARGET_CHECKOUT);
    refused["branch"] = Value::from(branch);
    refused["branchRef"] = Value::from(branch_ref);
    refused["tip"] = Value::from(tip);
    refused["target"] = Value::from(target);
    refused["targetCheckout"] = Value::from(top);
    refused["privilegedCommand"] = Value::from(command);
    refused
}

fn conflicts(paths: Vec<String>) -> Value {
    refused_json(
        "checkout paths changed since the landing plan",
        paths,
        "The recovery record and checkout edits were retained.",
    )
}

fn valid_landing_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains(['\n', '\r', '\0'])
        && path.split('/').all(|component| {
            !component.is_empty()
                && component != "."
                && component != ".."
                && !component.eq_ignore_ascii_case(".git")
        })
}

fn sync_paths_parallel(paths: &[PathBuf]) -> ProjectResult<()> {
    if paths.len() <= 1 {
        for path in paths {
            sync(path)?;
        }
        return Ok(());
    }
    let results: Vec<ProjectResult<()>> = std::thread::scope(|scope| {
        let handles: Vec<_> = paths
            .iter()
            .map(|path| scope.spawn(move || sync(path)))
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(landing_err("fsync worker panicked")))
            })
            .collect()
    });
    for result in results {
        result?;
    }
    Ok(())
}

struct FreshPublication<'a> {
    prepared_index: Option<&'a [u8]>,
}

fn finish(
    top: &str,
    index: &Path,
    record_path: &Path,
    record: &PendingLanding,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    finish_inner(top, index, record_path, record, None, env)
}

fn finish_fresh(
    top: &str,
    index: &Path,
    record_path: &Path,
    record: &PendingLanding,
    prepared_index: Option<&[u8]>,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    finish_inner(
        top,
        index,
        record_path,
        record,
        Some(FreshPublication { prepared_index }),
        env,
    )
}

fn finish_inner(
    top: &str,
    index: &Path,
    record_path: &Path,
    record: &PendingLanding,
    fresh: Option<FreshPublication<'_>>,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let root = Path::new(top);
    let is_fresh = fresh.is_some();
    let (head, owned_prepared_index, fresh_prepared_index): (
        String,
        Option<Vec<u8>>,
        Option<&[u8]>,
    ) = if let Some(fresh_pub) = fresh {
        // Caller already validated branch, HEAD, operations-in-progress,
        // and index under this same IndexLock via `cl_revalidate_rust`.
        (record.head.clone(), None, fresh_pub.prepared_index)
    } else {
        if let Some(reference) = &record.delivery_ref {
            if let Some(published) = assignment::delivery_ref(root, reference, env)? {
                if published != record.commit {
                    return Ok(conflicts(Vec::new()));
                }
                let receipt = assignment::delivery_receipt(
                    root,
                    record.delivery_mode,
                    &record.commit,
                    &record.head,
                    &record.source,
                    env,
                )?;
                fs::remove_file(record_path)?;
                sync_parent(record_path)?;
                return Ok(receipt);
            }
        }
        let branch =
            cl_git(root, &["symbolic-ref", "-q", "HEAD"], env, &[], None, false)?.stdout_str();
        if branch.trim() != record.branch_ref || !cl_operations_in_progress(root, env)?.is_empty() {
            return Ok(conflicts(Vec::new()));
        }
        let head = cl_rev(root, &record.branch_ref, env)?;
        let live_bytes = read_index(index, record.input_snapshot)?;
        let live_index_hash = hash(&live_bytes);
        // A stat-only rewrite of `.git/index` (`git status`, `git write-tree`,
        // `git update-index --refresh`) changes the journal's recorded byte
        // digest without changing a single staged entry, so the comparison is
        // made on staged content: the tree the index describes. The byte digest
        // still matches first, so every state the old check accepted stays
        // accepted, and an unparsable index keeps the byte-level verdict.
        let matched = match_recorded_index(root, &live_bytes, &live_index_hash, record, env);
        if (record.delivery_ref.is_some() && head != record.head)
            || (head != record.head && head != record.commit)
            || !matched.any()
            || (head == record.commit && !matched.after)
        {
            // If a plain branch landing was superseded by a later commit on the
            // same target branch that already contains BOTH `record.head` and
            // `record.source` (e.g. an external `git merge` landed the source
            // branch after an interrupted attempt) and none of the recorded
            // step paths have uncommitted modifications, retire the dead
            // journal safely so subsequent `land` calls are not permanently wedged.
            if !record.input_snapshot
                && record.delivery_ref.is_none()
                && !record.head.is_empty()
                && !record.source.is_empty()
                && head != record.head
                && head != record.commit
            {
                let old_head_in_head = cl_git(
                    root,
                    &["merge-base", "--is-ancestor", &record.head, &head],
                    env,
                    &[],
                    None,
                    false,
                )?
                .code
                    == 0;
                let source_in_head = old_head_in_head
                    && cl_git(
                        root,
                        &["merge-base", "--is-ancestor", &record.source, &head],
                        env,
                        &[],
                        None,
                        false,
                    )?
                    .code
                        == 0;
                if source_in_head {
                    let step_paths: Vec<&str> = record
                        .steps
                        .iter()
                        .filter(|step| step["action"] != "keep")
                        .filter_map(|step| step["path"].as_str())
                        .filter(|p| !p.is_empty())
                        .collect();
                    let steps_clean = if step_paths.is_empty() {
                        true
                    } else {
                        let mut args = vec!["status", "--porcelain", "--"];
                        args.extend(step_paths.iter().copied());
                        cl_git(root, &args, env, &[], None, false)?
                            .stdout_str()
                            .trim()
                            .is_empty()
                    };
                    if steps_clean {
                        fs::remove_file(record_path)
                            .map_err(|error| landing_err(error.to_string()))?;
                        sync_parent(record_path)?;
                        return Ok(json!({
                            "status": "already-landed",
                            "commit": head,
                            "previous_head": record.head,
                            "source": record.source,
                            "carried_paths": [],
                        }));
                    }
                }
            }
            return Ok(conflicts(Vec::new()));
        }
        // The ref CAS publishes `record.commit`, so the checkout's index must
        // hold the staged content the landing plan prepared. When the live
        // index is only cosmetically different the content is already right,
        // but restoring the journal's bytes keeps the published index exactly
        // the one the plan committed to; the bytes are re-verified first.
        let prepared_index =
            if live_index_hash == record.index_after || record.prepared_index.is_empty() {
                None
            } else {
                let bytes = decode_b64(&record.prepared_index)?;
                if hash(&bytes) != record.index_after {
                    return Err(landing_err("recovery index checksum does not match"));
                }
                Some(bytes)
            };
        (head, prepared_index, None)
    };
    let prepared_index_bytes = fresh_prepared_index.or(owned_prepared_index.as_deref());
    let (_config_lock, pending_admin) =
        managed_adoption::prepare_admin(index, &record.managed_admin)?;

    let active_steps: Vec<&Value> = record
        .steps
        .iter()
        .filter(|step| step["action"] != "keep")
        .collect();
    for step in &active_steps {
        let path = string(step, "path")?;
        if !valid_landing_path(path) {
            return Err(landing_err("invalid path in landing recovery record"));
        }
    }
    let observed_pre: Vec<Value> = if active_steps.len() <= 1 {
        let mut out = Vec::with_capacity(active_steps.len());
        for step in &active_steps {
            out.push(cl_read_current(top, string(step, "path")?, true)?);
        }
        out
    } else {
        let workers = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1)
            .min(active_steps.len());
        let chunk_size = active_steps.len().div_ceil(workers);
        let parts: Vec<ProjectResult<Vec<Value>>> = std::thread::scope(|scope| {
            let handles: Vec<_> = active_steps
                .chunks(chunk_size)
                .map(|chunk| {
                    scope.spawn(move || -> ProjectResult<Vec<Value>> {
                        let mut local = Vec::with_capacity(chunk.len());
                        for step in chunk {
                            local.push(cl_read_current(top, string(step, "path")?, true)?);
                        }
                        Ok(local)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err(landing_err("pre-check worker panicked")))
                })
                .collect()
        });
        let mut out = Vec::with_capacity(active_steps.len());
        for part in parts {
            out.extend(part?);
        }
        out
    };
    let mut current_steps = Vec::new();
    let mut changed = Vec::new();
    for (step, current) in active_steps.iter().copied().zip(observed_pre) {
        if same_file(&current, &after(step)) {
            continue;
        }
        if head == record.head && same_file(&current, &step["current"]) {
            current_steps.push((step, current));
        } else {
            changed.push(string(step, "path")?.to_owned());
        }
    }
    if !changed.is_empty() {
        return Ok(conflicts(changed));
    }
    // Everything up to here only read the checkout. Publish the recovery record
    // in `interrupted-mid-mutation` state immediately before the first write:
    // for fresh publications that avoids a redundant pre-mutation write/fsync
    // of the full base64 `.git/index`, while `settle_attempt` still withdraws
    // the record if the first write fails without mutating a byte.
    if is_fresh {
        write_record(record_path, record)?;
    } else {
        begin_mutation(record_path, record)?;
    }

    // Validate the entire remaining delta before writing, then check each
    // path again immediately before its atomic replacement. Disjoint regular
    // file writes run concurrently once their parent directories exist.
    let all_disjoint_writes = current_steps.len() > 1
        && current_steps
            .iter()
            .all(|(step, _)| step["action"] == "write" && step["create_only"] != true);
    if all_disjoint_writes {
        let pid = std::process::id();
        let workers = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1)
            .min(current_steps.len());
        let chunk_size = current_steps.len().div_ceil(workers);
        let outcomes: Vec<ProjectResult<Option<String>>> = std::thread::scope(|scope| {
            let handles: Vec<_> = current_steps
                .chunks(chunk_size)
                .map(|chunk| {
                    scope.spawn(move || -> ProjectResult<Option<String>> {
                        for (step, expected) in chunk {
                            let path = string(step, "path")?;
                            let observed = cl_read_current(top, path, false)?;
                            let still_missing =
                                expected["kind"] == "missing" && observed["kind"] == "missing";
                            if !still_missing && observed["fingerprint"] != expected["fingerprint"]
                            {
                                return Ok(Some(path.to_owned()));
                            }
                            cl_apply_steps(top, std::slice::from_ref(*step), pid)?;
                        }
                        Ok(None)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err(landing_err("step apply worker panicked")))
                })
                .collect()
        });
        for outcome in outcomes {
            if let Some(conflict_path) = outcome? {
                return Ok(conflicts(vec![conflict_path]));
            }
        }
    } else {
        for (step, expected) in current_steps {
            let path = string(step, "path")?;
            let observed = cl_read_current(top, path, false)?;
            // Installing one new file may create the missing directory observed
            // for a later sibling. The sibling is still safe while its leaf is absent.
            let still_missing = expected["kind"] == "missing" && observed["kind"] == "missing";
            if !still_missing && observed["fingerprint"] != expected["fingerprint"] {
                return Ok(conflicts(vec![path.into()]));
            }
            if step["create_only"] == true {
                managed_adoption::install_guidance(root, step)?;
            } else {
                cl_apply_steps(top, std::slice::from_ref(step), std::process::id())?;
            }
        }
    }

    let post_conflicts: Vec<String> = if active_steps.len() <= 1 {
        let mut bad = Vec::new();
        for step in &active_steps {
            let relative = string(step, "path")?;
            if !same_file(&cl_read_current(top, relative, true)?, &after(step)) {
                bad.push(relative.to_owned());
            }
        }
        bad
    } else {
        let workers = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1)
            .min(active_steps.len());
        let chunk_size = active_steps.len().div_ceil(workers);
        let parts: Vec<ProjectResult<Vec<String>>> = std::thread::scope(|scope| {
            let handles: Vec<_> = active_steps
                .chunks(chunk_size)
                .map(|chunk| {
                    scope.spawn(move || -> ProjectResult<Vec<String>> {
                        let mut bad = Vec::new();
                        for step in chunk {
                            let relative = string(step, "path")?;
                            if !same_file(&cl_read_current(top, relative, true)?, &after(step)) {
                                bad.push(relative.to_owned());
                            }
                        }
                        Ok(bad)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err(landing_err("post-verify worker panicked")))
                })
                .collect()
        });
        let mut bad = Vec::new();
        for part in parts {
            bad.extend(part?);
        }
        bad
    };
    if let Some(first_bad) = post_conflicts.into_iter().next() {
        return Ok(conflicts(vec![first_bad]));
    }

    let mut files_to_sync = Vec::new();
    let mut parents = BTreeSet::new();
    for step in &active_steps {
        let relative = string(step, "path")?;
        let path = root.join(relative);
        if step["action"] == "write" && step["new"]["mode"] != "120000" {
            files_to_sync.push(path.clone());
        }
        for parent in path
            .ancestors()
            .skip(1)
            .take_while(|parent| parent.starts_with(root))
        {
            if parent.is_dir() {
                parents.insert(parent.to_path_buf());
            }
        }
    }
    // Preserve durability barrier: sync all written files first, then all
    // affected parent directories, before replacing the Git index or ref.
    sync_paths_parallel(&files_to_sync)?;
    let parent_dirs: Vec<PathBuf> = parents.into_iter().rev().collect();
    sync_paths_parallel(&parent_dirs)?;
    managed_adoption::install_admin(index, pending_admin)?;
    if let Some(bytes) = prepared_index_bytes {
        let mode = match fs::metadata(index) {
            Ok(metadata) => crate::fs_compat::permissions_mode(&metadata),
            Err(error) if record.input_snapshot && error.kind() == std::io::ErrorKind::NotFound => {
                0o600
            }
            Err(error) => return Err(landing_err(error.to_string())),
        };
        write_atomic(index, bytes, mode)?;
    }
    if let Some(reference) = &record.delivery_ref {
        assignment::publish_delivery_ref(root, record, reference, env)?;
    } else if head != record.commit {
        let mut args = Vec::new();
        if record.head.is_empty() {
            args.extend(["-c", "core.fsync=reference"]);
        }
        let previous = if record.head.is_empty() {
            "0".repeat(record.commit.len())
        } else {
            record.head.clone()
        };
        args.extend([
            "update-ref",
            "--no-deref",
            "-m",
            if record.input_snapshot {
                "tofu record project input"
            } else {
                "tofu land"
            },
            &record.branch_ref,
            &record.commit,
            &previous,
        ]);
        cl_git(root, &args, env, &[], None, true)?;
    }
    fs::remove_file(record_path).map_err(|error| landing_err(error.to_string()))?;
    sync_parent(record_path)?;
    let carried: Vec<_> = record
        .steps
        .iter()
        .filter(|step| step["carried"] == true)
        .map(|step| &step["path"])
        .collect();
    if record.delivery_ref.is_some() {
        let mut receipt = assignment::delivery_receipt(
            root,
            record.delivery_mode,
            &record.commit,
            &record.head,
            &record.source,
            env,
        )?;
        receipt["carried_paths"] = json!(carried);
        return Ok(receipt);
    }
    Ok(json!({"status": "landed", "commit": record.commit,
        "previous_head": record.head, "source": record.source, "carried_paths": carried}))
}

fn read_index(index: &Path, allow_missing: bool) -> ProjectResult<Vec<u8>> {
    match read_regular(index) {
        Ok(bytes) => Ok(bytes),
        Err(error) if allow_missing && error.kind() == std::io::ErrorKind::NotFound => {
            Ok(Vec::new())
        }
        Err(error) => Err(landing_err(format!("reading {}: {error}", index.display()))),
    }
}

fn write_staged_index(staged: &Path, index_bytes: &[u8]) -> std::io::Result<()> {
    match fs::symlink_metadata(staged) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to write through symbolic link",
            ));
        }
        Ok(meta) if !meta.is_file() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "staged index path is not a regular file",
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    crate::state_file::write_atomic(staged, index_bytes)
}

/// Content identity of an index: the object id of the tree its staged entries
/// describe. `git status`, `git write-tree`, and `git update-index --refresh`
/// routinely rewrite `.git/index` with byte-different stat data for identical
/// staged content, so recovery compares this instead of a digest of the file
/// bytes. The probe is read-only for the checkout: the candidate bytes are
/// written to a private index, and `--missing-ok` with a private object
/// directory lets git rebuild every tree it needs from the entries themselves.
fn index_content_tree(
    root: &Path,
    index_bytes: &[u8],
    env: &HashMap<String, String>,
) -> Option<String> {
    if index_bytes.is_empty() {
        return Some(EMPTY_INDEX_TREE.to_owned());
    }
    // landing-fix: 7b0483e45 tofu-landing-index-tree-
    let scratch = TempDirGuard::new("tofu-landing-index-tree-").ok()?;
    let staged = scratch.path().join("index");
    write_staged_index(&staged, index_bytes).ok()?;
    let objects = scratch.path().join("objects");
    fs::create_dir(&objects).ok()?;
    let staged = staged.to_string_lossy().into_owned();
    let objects = objects.to_string_lossy().into_owned();
    let out = cl_git(
        root,
        &["write-tree", "--missing-ok"],
        env,
        &[
            ("GIT_INDEX_FILE", staged.as_str()),
            ("GIT_OBJECT_DIRECTORY", objects.as_str()),
        ],
        None,
        false,
    )
    .ok()?;
    if out.code != 0 {
        // An index git cannot parse keeps the caller on the byte digest, which
        // refuses rather than guessing that the content is unchanged.
        return None;
    }
    let tree = out.stdout_str().trim().to_owned();
    (!tree.is_empty()).then_some(tree)
}

/// Content identity of the tree `head` committed: the staged content a plain
/// landing started from before it prepared its index.
fn committed_tree(root: &Path, head: &str, env: &HashMap<String, String>) -> Option<String> {
    if head.is_empty() {
        return None;
    }
    let spec = format!("{head}^{{tree}}");
    let out = cl_git(
        root,
        &["rev-parse", "--verify", "--quiet", &spec],
        env,
        &[],
        None,
        false,
    )
    .ok()?;
    if out.code != 0 {
        return None;
    }
    let tree = out.stdout_str().trim().to_owned();
    (!tree.is_empty()).then_some(tree)
}

/// Which journal index state the live index still describes.
struct IndexMatch {
    before: bool,
    after: bool,
}

impl IndexMatch {
    fn any(&self) -> bool {
        self.before || self.after
    }
}

fn match_recorded_index(
    root: &Path,
    live_bytes: &[u8],
    live_hash: &str,
    record: &PendingLanding,
    env: &HashMap<String, String>,
) -> IndexMatch {
    let mut matched = IndexMatch {
        before: live_hash == record.index_before,
        after: live_hash == record.index_after,
    };
    if matched.after {
        return matched;
    }
    let Some(live_tree) = index_content_tree(root, live_bytes, env) else {
        return matched;
    };
    if !matched.before {
        matched.before =
            committed_tree(root, &record.head, env).as_deref() == Some(live_tree.as_str());
    }
    if !matched.after {
        if let Ok(prepared) = decode_b64(&record.prepared_index) {
            matched.after =
                index_content_tree(root, &prepared, env).as_deref() == Some(live_tree.as_str());
        }
    }
    matched
}

fn verify_generated_tree(
    root: &Path,
    tree: &str,
    family: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<()> {
    let snapshot = TempDirGuard::new("tofu-landing-generated-")?;
    let archive = snapshot.path().join("candidate.tar");
    let archive_arg = format!("--output={}", archive.display());
    let generator = gi_command(family, true, "")?;
    let sources = match family {
        "i18n" | "runtime" | "styles" => {
            let mut roots = gi_family_roots(&[family.to_owned()])?;
            if family == "i18n" && !roots.iter().any(|p| p == "frontend/src/i18n") {
                roots.push("frontend/src/i18n".to_owned());
            }
            let mut ls_args = vec!["ls-tree", "--name-only", tree, "--"];
            ls_args.extend(roots.iter().map(String::as_str));
            let existing = cl_git(root, &ls_args, env, &[], None, true)?;
            let matched: Vec<String> = String::from_utf8_lossy(&existing.stdout)
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(ToOwned::to_owned)
                .collect();
            if matched.is_empty() {
                roots
            } else {
                matched
            }
        }
        _ => {
            return Err(landing_err(format!(
                "unsupported generated family: {family}"
            )))
        }
    };
    let mut archive_arguments = vec!["archive", &archive_arg, tree, "--"];
    archive_arguments.extend(sources.iter().map(String::as_str));
    cl_git(root, &archive_arguments, env, &[], None, true)?;
    let mut tar_cmd = Command::new("tar");
    tar_cmd
        .args(["-xf"])
        .arg(&archive)
        .current_dir(snapshot.path());
    let extracted = git_lanes_engine::git_output_with_input_bounded(
        &mut tar_cmd,
        None,
        git_lanes_engine::METADATA_SUBPROCESS_TIMEOUT,
        git_lanes_engine::METADATA_SUBPROCESS_MAX_OUTPUT_BYTES,
    )
    .map_err(|error| landing_err(format!("extracting merged {family} sources: {error}")))?;
    if !extracted.status.success() {
        return Err(landing_err(format!(
            "could not extract merged {family} sources"
        )));
    }
    if matches!(family, "runtime" | "styles") && root.join("node_modules").is_dir() {
        crate::fs_compat::symlink_auto(
            &root.join("node_modules"),
            &snapshot.path().join("node_modules"),
        )?;
    }
    let mut gen_cmd = Command::new(&generator[0]);
    gen_cmd.args(&generator[1..]).current_dir(snapshot.path());
    let verified = git_lanes_engine::git_output_with_input_bounded_opts(
        &mut gen_cmd,
        None,
        git_lanes_engine::BoundedSubprocessOptions {
            timeout: git_lanes_engine::METADATA_SUBPROCESS_TIMEOUT,
            max_output_bytes: git_lanes_engine::METADATA_SUBPROCESS_MAX_OUTPUT_BYTES,
            fail_on_stdout_truncate: false,
            discard_stdout: true,
        },
    )
    .map_err(|error| landing_err(format!("running the {family} generator: {error}")))?;
    if !verified.status.success() {
        return Err(landing_err(format!(
            "merged {family} artifacts failed verification: {}",
            truncate_chars(String::from_utf8_lossy(&verified.stderr).trim(), 800)
        )));
    }
    Ok(())
}

const RESOLUTION_FORMAT: &str = "tofu.landing-resolution/v1";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ResolutionPath {
    path: String,
    base_sha256: String,
    checkout_sha256: String,
    landed_sha256: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ResolutionManifest {
    format: String,
    branch_ref: String,
    head: String,
    source: String,
    tree: String,
    paths: Vec<ResolutionPath>,
}

struct ConflictInputs {
    path: ResolutionPath,
    base: Vec<u8>,
    checkout: Vec<u8>,
    landed: Vec<u8>,
    automatic: Option<Vec<u8>>,
}

enum PublicationMode<'a> {
    Publish,
    Queued {
        target: &'a str,
        branch: &'a str,
        allow_local_edits: bool,
    },
    Prepare(&'a Path),
    Resolve(&'a Path),
}

pub fn land(start: &Path, branch: &str, env: &HashMap<String, String>) -> ProjectResult<Value> {
    publish(start, branch, PublicationMode::Publish, env)
}

pub(crate) fn verify_queue_checkout(
    start: &Path,
    env: &HashMap<String, String>,
) -> ProjectResult<(String, PathBuf)> {
    let (top, index) = checkout(start, env)?;
    landing_source_pin::verify_for_operation(Path::new(&top), &SourcePin::running())?;
    Ok((top, index))
}

pub(super) fn land_verified(
    top: &str,
    index: &Path,
    branch: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    if branch.is_empty() || branch.starts_with('-') {
        return Err(ProjectError::value("expected a branch name or commit"));
    }
    publish_verified(
        top.to_owned(),
        index.to_path_buf(),
        branch,
        PublicationMode::Publish,
        env,
    )
}

pub(crate) fn land_queued_verified(
    top: &str,
    index: &Path,
    target: &str,
    branch: &str,
    source: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    if source.is_empty() || source.starts_with('-') {
        return Err(ProjectError::value("expected a branch name or commit"));
    }
    publish_verified(
        top.to_owned(),
        index.to_path_buf(),
        source,
        PublicationMode::Queued {
            target,
            branch,
            allow_local_edits: false,
        },
        env,
    )
}

pub(crate) fn land_delivered_verified(
    top: &str,
    index: &Path,
    target: &str,
    branch: &str,
    source: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    if source.is_empty() || source.starts_with('-') {
        return Err(ProjectError::value("expected a branch name or commit"));
    }
    publish_verified(
        top.to_owned(),
        index.to_path_buf(),
        source,
        PublicationMode::Queued {
            target,
            branch,
            allow_local_edits: true,
        },
        env,
    )
}

pub fn prepare_resolution(
    start: &Path,
    branch: &str,
    directory: &Path,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    publish(start, branch, PublicationMode::Prepare(directory), env)
}

pub fn land_resolved(
    start: &Path,
    branch: &str,
    directory: &Path,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    publish(start, branch, PublicationMode::Resolve(directory), env)
}

fn conflict_inputs(
    top: &str,
    step: &Value,
    env: &HashMap<String, String>,
) -> ProjectResult<Option<ConflictInputs>> {
    let path = string(step, "path")?;
    let Some(mode @ ("100644" | "100755")) = step["new"]["mode"].as_str() else {
        return Ok(None);
    };
    if step["current"]["kind"] != "file" {
        return Ok(None);
    }
    let base = match step["old"]["mode"].as_str() {
        Some(old_mode) if old_mode == mode => cl_smudged_rust(
            Path::new(top),
            path,
            mode,
            string(&step["old"], "oid")?,
            env,
        )?,
        None if step["old"].is_null() && step["current"]["executable"] == (mode == "100755") => {
            Vec::new()
        }
        _ => return Ok(None),
    };
    let landed = cl_smudged_rust(
        Path::new(top),
        path,
        mode,
        string(&step["new"], "oid")?,
        env,
    )?;
    let checkout = decode_b64(string(&step["current"], "data_b64")?)?;
    if [&base, &checkout, &landed]
        .iter()
        .any(|bytes| bytes.contains(&0) || std::str::from_utf8(bytes).is_err())
    {
        return Ok(None);
    }
    Ok(Some(ConflictInputs {
        path: ResolutionPath {
            path: path.to_owned(),
            base_sha256: hash(&base),
            checkout_sha256: hash(&checkout),
            landed_sha256: hash(&landed),
        },
        base,
        checkout,
        landed,
        automatic: if step["carried"] == true {
            Some(decode_b64(string(step, "data_b64")?)?)
        } else {
            None
        },
    }))
}

fn write_bundle(
    directory: &Path,
    manifest: &ResolutionManifest,
    inputs: &[ConflictInputs],
) -> ProjectResult<()> {
    crate::fs_compat::create_dir_private(directory)?;
    for input in inputs {
        for (side, bytes) in [
            ("base", &input.base),
            ("checkout", &input.checkout),
            ("landed", &input.landed),
        ] {
            let path = directory.join(side).join(&input.path.path);
            fs::create_dir_all(path.parent().expect("resolution input has a parent"))?;
            write_atomic(&path, bytes, 0o600)?;
        }
        let path = directory.join("resolved").join(&input.path.path);
        fs::create_dir_all(path.parent().expect("resolution output has a parent"))?;
        if let Some(bytes) = &input.automatic {
            write_atomic(&path, bytes, 0o600)?;
        }
    }
    let data =
        serde_json::to_vec_pretty(manifest).map_err(|error| landing_err(error.to_string()))?;
    write_atomic(&directory.join("manifest.json"), &data, 0o600)
}

fn reviewed_text(directory: &Path, path: &str) -> ProjectResult<Option<Vec<u8>>> {
    let output = directory.join("resolved").join(path);
    match fs::symlink_metadata(&output) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let bytes = read(&output)?;
    if bytes.contains(&0)
        || std::str::from_utf8(&bytes).map_or(true, |text| {
            text.lines().any(|line| {
                ["<<<<<<<", "|||||||", ">>>>>>>"].iter().any(|marker| {
                    line.strip_prefix(marker)
                        .is_some_and(|tail| tail.is_empty() || tail.starts_with(' '))
                })
            })
        })
    {
        return Ok(None);
    }
    Ok(Some(bytes))
}

fn publish(
    start: &Path,
    branch: &str,
    mode: PublicationMode<'_>,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    publish_with_pin(start, branch, mode, env, &SourcePin::running())
}

/// Verify the running binary can contain the checkout's own landing fixes
/// before anything is planned, written or locked, then publish.
fn publish_with_pin(
    start: &Path,
    branch: &str,
    mode: PublicationMode<'_>,
    env: &HashMap<String, String>,
    pin: &SourcePin,
) -> ProjectResult<Value> {
    if branch.is_empty() || branch.starts_with('-') {
        return Err(ProjectError::value("expected a branch name or commit"));
    }
    let (top, index) = checkout(start, env)?;
    landing_source_pin::verify_for_operation(Path::new(&top), pin)?;
    publish_verified(top, index, branch, mode, env)
}

fn publish_verified(
    top: String,
    index: PathBuf,
    branch: &str,
    mode: PublicationMode<'_>,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let repo_root = top.clone();
    let outcome = publish_verified_inner(top, index, branch, mode, env)?;
    note_landed_green_spine_sweep(Path::new(&repo_root), &outcome);
    Ok(outcome)
}

/// An accepted landing queues the idempotent post-land Green Spine regression
/// sweep for the exact merged commit (no duplicate per revision).
fn note_landed_green_spine_sweep(repo_root: &Path, outcome: &Value) {
    if outcome.get("status").and_then(Value::as_str) != Some("landed") {
        return;
    }
    let Some(commit) = outcome
        .get("commit")
        .and_then(Value::as_str)
        .filter(|commit| !commit.is_empty())
    else {
        return;
    };
    let _ = crate::green_spine::enqueue_green_spine_sweep(
        repo_root,
        commit,
        crate::green_spine::GreenSpineSweepTrigger::Land,
    );
}

fn publish_verified_inner(
    top: String,
    index: PathBuf,
    branch: &str,
    mode: PublicationMode<'_>,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let record_path = pending_path(&index);
    // A record that names `aborted-before-mutation` describes an attempt that
    // changed nothing, so it does not block this landing: the locked decision
    // below re-proves that against the checkout before replacing it.
    let blocks = match read_pending(&index) {
        PendingRecord::Absent => false,
        PendingRecord::Unreadable => true,
        PendingRecord::Record(record) => record.state == LandingState::InterruptedMidMutation,
    };
    if blocks
        || managed_adoption::pending(Path::new(&top))
        || input_snapshot::policy_journal_path(&index).exists()
    {
        return Ok(refused_json(
            "an interrupted landing is pending",
            Vec::new(),
            "Run recover-landing.",
        ));
    }
    let expected_target = match mode {
        PublicationMode::Queued { target, .. } => Some(target),
        _ => None,
    };
    let preflight = bl_land_now_preflight_and_validate_rust(&top, branch, expected_target, env)?;
    if !ok(&preflight) {
        if preflight["status"] == "already-merged" && !matches!(mode, PublicationMode::Prepare(_)) {
            let _ = crate::worktree_prune::reclaim_settled_integration_worktrees_on_land(
                Path::new(&top),
                Some(branch),
                preflight["source"].as_str(),
                None,
                env,
            );
        }
        return Ok(preflight);
    }
    let target = string(&preflight, "branch_ref")?;
    let source = string(&preflight, "source")?;
    let file_mode = preflight["file_mode"] == true;
    // The label every subsequent report names: the queued intent's branch, else
    // the source label the preflight resolved.
    let label = match mode {
        PublicationMode::Queued { branch, .. } => branch.to_owned(),
        _ => string(&preflight, "label")?.to_owned(),
    };
    // `prepare` only plans; every other mode writes the target working tree.
    let publishes_tree = matches!(
        mode,
        PublicationMode::Publish | PublicationMode::Queued { .. } | PublicationMode::Resolve(_)
    );
    let auto_replan = matches!(
        mode,
        PublicationMode::Publish | PublicationMode::Queued { .. }
    );
    loop {
        let head_state = bl_loop_head_state_rust(&top, target, source, env)?;
        if !ok(&head_state) {
            return Ok(head_state);
        }
        let head = string(&head_state, "head")?;
        let merge = bl_merge_tree_in_memory_rust(&top, head, source, env)?;
        if !ok(&merge) {
            return Ok(merge);
        }
        let tree = string(&merge, "tree")?;
        let delta = cl_git(
            Path::new(&top),
            &[
                "diff",
                "--raw",
                "-z",
                "--no-renames",
                "--no-abbrev",
                "--no-ext-diff",
                head,
                tree,
            ],
            env,
            &[],
            None,
            true,
        )?;
        let delta = std::str::from_utf8(&delta.stdout)
            .map_err(|_| landing_err("landing requires UTF-8 Git paths"))?;
        let changes = cl_parse_changes(delta);
        let changed_paths: Vec<String> = changes
            .iter()
            .filter_map(|change| change[0].as_str().map(str::to_owned))
            .collect();
        if changed_paths.iter().any(|path| !valid_landing_path(path)) {
            return Ok(refused_json(
                "landing includes an unsupported Git path",
                Vec::new(),
                "",
            ));
        }
        // The merge and the index all live under the checkout's `.git`, which a
        // worker write ruleset grants; the working tree does not. Prove the plan
        // can be applied there before anything is committed or locked.
        if publishes_tree && !changed_paths.is_empty() {
            if let Some(denial) = cl_target_write_denial(Path::new(&top), &changed_paths) {
                let tip = cl_rev(Path::new(&top), source, env)?;
                return Ok(cannot_write_target_checkout(
                    &top, &denial, &label, source, target, &tip,
                ));
            }
        }
        let families = gi_affected_families(&changed_paths);
        let verify_family = |family: &str| -> (ProjectResult<()>, &'static str) {
            match family {
                "i18n" => (
                    verify_generated_tree(Path::new(&top), tree, family, env),
                    "npm run generate:i18n",
                ),
                "runtime" => (
                    verify_generated_tree(Path::new(&top), tree, family, env),
                    "npm run generate:runtime",
                ),
                "styles" => (
                    verify_generated_tree(Path::new(&top), tree, family, env),
                    "npm run generate:styles",
                ),
                _ => (
                    Err(landing_err(
                        "landing requires generated-output reconciliation",
                    )),
                    "the owning generator",
                ),
            }
        };
        let family_results: Vec<(String, ProjectResult<()>, &'static str)> = if families.len() <= 1
        {
            families
                .into_iter()
                .map(|family| {
                    let (verification, command) = verify_family(&family);
                    (family, verification, command)
                })
                .collect()
        } else {
            std::thread::scope(|scope| {
                let handles: Vec<_> = families
                    .into_iter()
                    .map(|family| {
                        scope.spawn(move || {
                            let (verification, command) = verify_family(&family);
                            (family, verification, command)
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| {
                        h.join().unwrap_or_else(|_| {
                            (
                                String::new(),
                                Err(landing_err("generated verification worker panicked")),
                                "the owning generator",
                            )
                        })
                    })
                    .collect()
            })
        };
        for (family, verification, command) in family_results {
            if let Err(error) = verification {
                let mut outcome = refused_json(
                    &error.to_string(),
                    vec![family],
                    &format!("Run {command} against the merged sources and retry."),
                );
                outcome["repair_kind"] = json!("generated_outputs");
                return Ok(outcome);
            }
        }
        let mut plan = cl_plan_steps_rust(
            &top,
            head,
            tree,
            file_mode,
            &[],
            &Map::new(),
            Some(&changes),
            env,
        )?;
        let Value::Array(mut steps) = plan["steps"].take() else {
            return Err(landing_err("Git did not return landing steps"));
        };
        let refusals = plan["refusals"]
            .as_array()
            .ok_or_else(|| landing_err("Git did not return landing refusals"))?;
        match mode {
            PublicationMode::Publish | PublicationMode::Queued { .. } => {
                if matches!(
                    mode,
                    PublicationMode::Queued {
                        allow_local_edits: false,
                        ..
                    }
                ) && steps.iter().any(|step| step["carried"] == true)
                {
                    return Err(ProjectError::WorkspaceBusy(
                        "the integration checkout acquired local edits".into(),
                    ));
                }
                if !refusals.is_empty() {
                    return Ok(refused_json(
                        "local edits overlap the landing",
                        refusals
                            .iter()
                            .map(|row| {
                                format!(
                                    "{}: {}",
                                    row[0].as_str().unwrap_or(""),
                                    row[1].as_str().unwrap_or("")
                                )
                            })
                            .collect(),
                        "Use prepare-landing --resolution-dir <new directory> to review overlapping text, or resolve structural changes separately.",
                    ));
                }
            }
            PublicationMode::Prepare(directory) | PublicationMode::Resolve(directory) => {
                let is_prepare = matches!(mode, PublicationMode::Prepare(_));
                let mut inputs = Vec::new();
                let mut blocked = Vec::new();
                for row in refusals {
                    let path = row[0].as_str().unwrap_or_default();
                    let step = steps.iter().find(|step| step["path"] == path);
                    if let Some(step) = step {
                        let reason = row[1].as_str();
                        let text_overlap = reason == Some(LOCAL_TEXT_OVERLAP);
                        let add_collision = step["old"].is_null()
                            && reason == Some(crate::landing_ops_core::LOCAL_ADDITION_COLLISION);
                        if text_overlap || add_collision {
                            if let Some(input) = conflict_inputs(&top, step, env)? {
                                inputs.push(input);
                                continue;
                            }
                        }
                    }
                    blocked.push(format!(
                        "{path}: {}",
                        row[1].as_str().unwrap_or("unsupported conflict")
                    ));
                }
                if !blocked.is_empty() {
                    return Ok(refused_json(
                        "landing has conflicts outside regular text files",
                        blocked,
                        "",
                    ));
                }
                for step in steps
                    .iter()
                    .filter(|step| step["carried"] == true && step["action"] == "write")
                {
                    if let Some(input) = conflict_inputs(&top, step, env)? {
                        inputs.push(input);
                    }
                }
                inputs.sort_by(|left, right| left.path.path.cmp(&right.path.path));
                let manifest = ResolutionManifest {
                    format: RESOLUTION_FORMAT.to_owned(),
                    branch_ref: target.to_owned(),
                    head: head.to_owned(),
                    source: source.to_owned(),
                    tree: tree.to_owned(),
                    paths: inputs.iter().map(|input| input.path.clone()).collect(),
                };
                if is_prepare {
                    if inputs.is_empty() {
                        return Ok(
                            json!({"status":"no_conflicts","previous_head":head,"source":source}),
                        );
                    }
                    write_bundle(directory, &manifest, &inputs)?;
                    return Ok(
                        json!({"status":"prepared","directory":directory,"paths":manifest.paths.iter().map(|entry| &entry.path).collect::<Vec<_>>() }),
                    );
                } else {
                    let manifest_path = directory.join("manifest.json");
                    let manifest_bytes = crate::fs_compat::read_regular_nofollow_bounded(
                        &manifest_path,
                        git_lanes_engine::METADATA_SUBPROCESS_MAX_OUTPUT_BYTES as u64,
                    )
                    .map_err(|error| {
                        landing_err(format!("reading {}: {error}", manifest_path.display()))
                    })?;
                    let expected: ResolutionManifest = serde_json::from_slice(&manifest_bytes)
                        .map_err(|error| {
                            landing_err(format!("invalid resolution manifest: {error}"))
                        })?;
                    if expected != manifest {
                        return Ok(refused_json(
                            "resolution inputs changed",
                            Vec::new(),
                            "Prepare a fresh resolution and review the changed inputs.",
                        ));
                    }
                    for input in &manifest.paths {
                        let Some(bytes) = reviewed_text(directory, &input.path)? else {
                            return Ok(refused_json(
                                "resolution is missing or contains conflict markers",
                                vec![input.path.clone()],
                                "Write the reviewed text under resolved/.",
                            ));
                        };
                        let step = steps
                            .iter_mut()
                            .find(|step| step["path"] == input.path)
                            .ok_or_else(|| {
                                landing_err(format!(
                                    "resolution path {} is missing from the landing plan",
                                    input.path
                                ))
                            })?;
                        step["action"] = json!("write");
                        step["data_b64"] = json!(encode_b64(&bytes));
                        step["carried"] = json!(true);
                        step["executable"] = json!(step["new"]["mode"] == "100755");
                    }
                }
            }
        }
        let unsupported: Vec<String> = steps
            .iter()
            .filter(|step| step["current"]["kind"] == "blocked")
            .filter_map(|step| step["path"].as_str().map(str::to_owned))
            .collect();
        if !unsupported.is_empty() {
            return Ok(refused_json(
                "landing changes a file into a directory",
                unsupported,
                "",
            ));
        }
        let commit = bl_commit_tree_rust(
            &top,
            tree,
            head,
            source,
            &format!("Merge '{}' into '{}'", label, string(&preflight, "target")?),
            env,
        )?;

        if matches!(
            mode,
            PublicationMode::Queued {
                allow_local_edits: false,
                ..
            }
        ) && !cl_git(
            Path::new(&top),
            &["status", "--porcelain", "-z"],
            env,
            &[],
            None,
            true,
        )?
        .stdout
        .is_empty()
        {
            return Err(ProjectError::WorkspaceBusy(
                "the integration checkout has local edits".into(),
            ));
        }
        let lock = IndexLock::acquire(&index)?;
        // Under the lock the record's claim is checked against the checkout. A
        // record that says its attempt aborted before mutating anything, and
        // whose checkout still proves it, carries nothing to recover: replacing
        // it is safe and keeps an aborted attempt from wedging every later
        // landing. A real interruption still stops this landing.
        let replaced = match pending_verdict(&top, &index, env) {
            PendingVerdict::Replaceable(state) => state,
            PendingVerdict::Blocked => {
                return Ok(refused_json(
                    "an interrupted landing is pending",
                    Vec::new(),
                    "Run recover-landing.",
                ))
            }
        };
        if replaced.is_some() {
            withdraw_record(&record_path)?;
        }
        if managed_adoption::pending(Path::new(&top))
            || input_snapshot::policy_journal_path(&index).exists()
        {
            return Ok(refused_json(
                "an interrupted landing is pending",
                Vec::new(),
                "Run recover-landing.",
            ));
        }
        let metadata = paths(&steps);
        let revalidation =
            cl_revalidate_rust(&top, target, head, &metadata, &Map::new(), &[], &[], env)?;
        if !ok(&revalidation) {
            if auto_replan
                && revalidation["status"] == "replan"
                && cl_rev(Path::new(&top), target, env)? != head
            {
                // Another publisher monotonically advanced HEAD while we planned
                // or waited for IndexLock; drop the lock and replan immediately.
                drop(lock);
                continue;
            }
            return Ok(revalidation);
        }
        let before = hash(&read(&index)?);
        let prepared = prepare_landing_index(
            &index,
            &top,
            &index_entries(&steps),
            head.len(),
            std::process::id(),
            env,
        )?;
        let index_bytes = read(&prepared.0)?;
        let record = PendingLanding {
            branch_ref: target.into(),
            head: head.into(),
            commit,
            source: source.into(),
            index_before: before,
            index_after: hash(&index_bytes),
            prepared_index: encode_b64(&index_bytes),
            steps,
            state: LandingState::InterruptedMidMutation,
            input_snapshot: false,
            managed_admin: Vec::new(),
            delivery_ref: None,
            delivery_mode: DeliveryMode::WorkingTree,
        };
        let settled = settle_attempt(
            &top,
            &index,
            &record_path,
            &record,
            finish_fresh(&top, &index, &record_path, &record, Some(&index_bytes), env),
            env,
        );
        if settled.as_ref().is_ok_and(|value| {
            matches!(value["status"].as_str(), Some("landed" | "already-merged"))
        }) {
            let _ = crate::worktree_prune::reclaim_settled_integration_worktrees_on_land(
                Path::new(&top),
                Some(branch),
                Some(source),
                Some(head),
                env,
            );
        }
        return match (replaced, settled) {
            (Some(state), Ok(mut value)) => {
                value["replaced_pending"] = json!(state.name());
                Ok(value)
            }
            (_, outcome) => outcome,
        };
    }
}

pub fn recover(start: &Path, env: &HashMap<String, String>) -> ProjectResult<Value> {
    recover_with_pin(start, env, &SourcePin::running())
}

/// Recovery is the path that a stale binary breaks silently: it compares a
/// re-serialized index against its own old byte digest and refuses a landing
/// that is in fact safe. Verify the running binary first, before the recovery
/// record, the index or any working file is read for action.
fn recover_with_pin(
    start: &Path,
    env: &HashMap<String, String>,
    pin: &SourcePin,
) -> ProjectResult<Value> {
    let (top, index) = checkout(start, env)?;
    landing_source_pin::verify_for_operation(Path::new(&top), pin)?;
    recover_verified(top, index, env)
}

fn recover_verified(
    top: String,
    index: PathBuf,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let repo_root = top.clone();
    let outcome = recover_verified_inner(top, index, env)?;
    note_landed_green_spine_sweep(Path::new(&repo_root), &outcome);
    Ok(outcome)
}

fn recover_verified_inner(
    top: String,
    index: PathBuf,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    if managed_adoption::pending(Path::new(&top)) {
        return Ok(
            match managed_adoption::recover(Path::new(&top), env, || Ok(()))? {
                Some(commit) => json!({"status":"landed","commit":commit,"previous_head":""}),
                None => json!({"status":"no_pending_landing"}),
            },
        );
    }
    let landing_path = pending_path(&index);
    let policy_path = input_snapshot::policy_journal_path(&index);
    if !landing_path.exists() && !policy_path.exists() {
        return Ok(json!({"status": "no_pending_landing"}));
    }
    let _lock = IndexLock::acquire(&index)?;
    if landing_path.exists() && policy_path.exists() {
        return Err(ProjectError::workspace_busy(
            "Two publications need recovery",
        ));
    }
    let record_path = if policy_path.exists() {
        policy_path
    } else {
        landing_path
    };
    if !record_path.exists() {
        return Ok(json!({"status": "no_pending_landing"}));
    }
    let record = read_record(&record_path)?;
    if record_path == input_snapshot::policy_journal_path(&index) {
        input_snapshot::validate_policy_record(&record)?;
    }
    if record.state == LandingState::AbortedBeforeMutation
        && aborted_before_mutation(&top, &index, &record, env)
    {
        // The attempt mutated nothing, so there is no landing to finish: retire the
        // record instead of publishing a merge nobody still asked for.
        withdraw_record(&record_path)?;
        return Ok(json!({
            "status": "no_pending_landing",
            "discarded": LandingState::AbortedBeforeMutation.name(),
        }));
    }
    let outcome = finish(&top, &index, &record_path, &record, env)?;
    if matches!(
        outcome["status"].as_str(),
        Some("landed" | "already-merged")
    ) {
        let _ = crate::worktree_prune::reclaim_settled_integration_worktrees_on_land(
            Path::new(&top),
            None,
            Some(&record.source),
            Some(&record.head),
            env,
        );
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(top: &Path, args: &[&str]) -> String {
        cl_git(top, args, &std::env::vars().collect(), &[], None, true)
            .unwrap()
            .stdout_str()
            .trim()
            .to_owned()
    }

    #[test]
    fn managed_input_recovery_advances_the_same_commit_after_index_installation() {
        let directory = fixture();
        let root = directory.path();
        let env = HashMap::new();
        let (top, index) = checkout(root, &env).unwrap();
        let head = cl_rev(root, "HEAD", &env).unwrap();
        fs::write(root.join("one.txt"), b"current managed input\n").unwrap();
        let mut manifest = json!({"shared":[],"skipped":[]});
        let snapshot =
            crate::git_lanes_engine::capture_managed_input(&top, &env, &mut manifest).unwrap();
        let tree = snapshot["tree"].as_str().unwrap();
        let commit = git(
            root,
            &["commit-tree", tree, "-p", &head, "-m", "fixture input"],
        )
        .trim()
        .to_owned();
        let scratch = TempDirGuard::new("fixture-input-index-").unwrap();
        let temporary = scratch.path().join("index");
        cl_git(
            root,
            &["read-tree", tree],
            &env,
            &[("GIT_INDEX_FILE", temporary.to_str().unwrap())],
            None,
            true,
        )
        .unwrap();
        let before = read(&index).unwrap();
        let after = read(&temporary).unwrap();
        let record = PendingLanding {
            branch_ref: "refs/heads/main".into(),
            head: head.clone(),
            commit: commit.clone(),
            source: commit.clone(),
            index_before: hash(&before),
            index_after: hash(&after),
            prepared_index: encode_b64(&after),
            steps: Vec::new(),
            state: LandingState::InterruptedMidMutation,
            input_snapshot: true,
            managed_admin: Vec::new(),
            delivery_ref: None,
            delivery_mode: DeliveryMode::WorkingTree,
        };
        let journal = pending_path(&index);
        write_atomic(&journal, &serde_json::to_vec(&record).unwrap(), 0o600).unwrap();
        write_atomic(&index, &after, 0o600).unwrap();

        assert_eq!(cl_rev(root, "HEAD", &env).unwrap(), head);
        assert_eq!(record_working_input(root, &env, || Ok(())).unwrap(), commit);
        assert_eq!(cl_rev(root, "HEAD", &env).unwrap(), commit);
        assert_eq!(
            fs::read(root.join("one.txt")).unwrap(),
            b"current managed input\n"
        );
        assert_eq!(read(&index).unwrap(), after);
        assert!(!journal.exists());
    }

    #[test]
    fn owned_worktree_delivery_keeps_head_index_and_later_edits() {
        let repo = fixture();
        let root = repo.path();
        fs::write(root.join("unchanged.txt"), "base text\n").unwrap();
        git(root, &["add", "--", "unchanged.txt"]);
        git(root, &["commit", "-qm", "Base"]);
        let base = git(root, &["rev-parse", "HEAD"]);
        git(root, &["switch", "-qc", "writer"]);
        fs::write(root.join("delivered.txt"), "approved task bytes\n").unwrap();
        git(root, &["add", "--", "delivered.txt"]);
        git(root, &["commit", "-qm", "Writer checkpoint"]);
        let checkpoint = git(root, &["rev-parse", "HEAD"]);
        git(root, &["switch", "-q", "main"]);
        fs::write(root.join("unchanged.txt"), "staged by the owner\n").unwrap();
        git(root, &["add", "--", "unchanged.txt"]);
        fs::write(root.join("private.txt"), "untracked owner bytes\n").unwrap();
        let mut env: HashMap<String, String> = std::env::vars().collect();
        env.insert("TOFU_LINEAR_GIT_CHECKPOINT".into(), "false".into());
        let key = "a".repeat(64);
        let (_, index) = checkout(root, &env).unwrap();
        let before = fs::read(index).unwrap();
        let delta = || AssignmentDelta {
            base: &base,
            checkpoint: &checkpoint,
            delivery_id: &key,
            workspace: &Value::Null,
        };
        let denied = deliver_assignment_delta(root, delta(), |_| false, &env)
            .expect_err("out-of-scope file must be refused");
        assert!(
            matches!(denied, ProjectError::Permission(ref msg) | ProjectError::Runtime(ref msg) if !msg.is_empty()),
            "unexpected refusal for out-of-scope delivery: {denied:?}"
        );
        assert!(!root.join("delivered.txt").exists());
        let apply = || {
            deliver_assignment_delta(root, delta(), |path| path == "delivered.txt", &env).unwrap()
        };
        let delivered = apply();
        assert_eq!(delivered["status"], "delivered", "{delivered}");
        assert_eq!(git(root, &["rev-parse", "HEAD"]), base);
        assert_eq!(fs::read(root.join(".git/index")).unwrap(), before);
        assert_eq!(
            fs::read_to_string(root.join("delivered.txt")).unwrap(),
            "approved task bytes\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("unchanged.txt")).unwrap(),
            "staged by the owner\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("private.txt")).unwrap(),
            "untracked owner bytes\n"
        );
        fs::write(
            root.join("delivered.txt"),
            "owner edited after publication\n",
        )
        .unwrap();
        assert_eq!(apply()["commit"], delivered["commit"]);
        assert_eq!(
            fs::read_to_string(root.join("delivered.txt")).unwrap(),
            "owner edited after publication\n"
        );
    }

    #[test]
    fn owned_branch_delivery_records_already_contained_delta_without_empty_commit() {
        let repo = fixture();
        let root = repo.path();
        git(root, &["commit", "--allow-empty", "-qm", "Base"]);
        let base = git(root, &["rev-parse", "HEAD"]);
        fs::write(root.join("delivered.txt"), "already published\n").unwrap();
        git(root, &["add", "--", "delivered.txt"]);
        git(root, &["commit", "-qm", "Reviewed changes"]);
        let checkpoint = git(root, &["rev-parse", "HEAD"]);
        let delivery_id = "b".repeat(64);
        let workspace = json!({"task_id":"work","origin":{
            "_projectDispatchAdmission":{"assignmentId":"assignment"}
        }});
        let mut env: HashMap<String, String> = std::env::vars().collect();
        env.insert("TOFU_LINEAR_GIT_CHECKPOINT".into(), "true".into());
        let apply = || {
            deliver_assignment_delta(
                root,
                AssignmentDelta {
                    base: &base,
                    checkpoint: &checkpoint,
                    delivery_id: &delivery_id,
                    workspace: &workspace,
                },
                |path| path == "delivered.txt",
                &env,
            )
        };
        let delivered = apply().unwrap();
        assert_eq!(delivered["mode"], "unchanged", "{delivered}");
        assert_eq!(git(root, &["rev-parse", "HEAD"]), checkpoint);
        assert_eq!(apply().unwrap()["commit"], delivered["commit"]);
        git(root, &["update-ref", "refs/heads/main", &base, &checkpoint]);
        let stale_err = apply().expect_err("rewound ref must refuse re-delivery");
        assert!(
            matches!(stale_err, ProjectError::WorkspaceBusy(ref msg) if msg.contains("no longer contains the reviewed delivery")),
            "unexpected error after rewinding main ref: {stale_err:?}"
        );
        assert_eq!(git(root, &["rev-parse", "HEAD"]), base);
    }

    #[test]
    fn generated_i18n_must_match_the_merged_sources_before_publication() {
        let repo = fixture();
        let top = repo.path();
        let source = "frontend/src/i18n/locales/en.json";
        let generated = "frontend/src/i18n/contract.generated.ts";
        let generator = "scripts/gen_i18n_contract.mjs";
        for path in [source, generated, generator] {
            fs::create_dir_all(top.join(path).parent().unwrap()).unwrap();
        }
        fs::write(top.join(source), "original").unwrap();
        fs::write(top.join(generated), "original").unwrap();
        fs::write(
            top.join(generator),
            format!(
                "import {{readFileSync}} from 'node:fs';\nif (readFileSync('{source}', 'utf8') !== readFileSync('{generated}', 'utf8')) process.exit(1);\n"
            ),
        )
        .unwrap();
        git(top, &["add", "."]);
        git(top, &["commit", "-qm", "i18n authority"]);
        let root = git(top, &["rev-parse", "HEAD"]);
        let source_branch = "i18n-update";
        git(top, &["switch", "-qc", source_branch]);
        fs::write(top.join(source), "updated").unwrap();
        git(top, &["commit", "-qam", "update sources"]);
        git(top, &["switch", "--detach", &root]);
        git(top, &["switch", "-qc", "i18n-destination"]);
        let env = std::env::vars().collect();
        let refused = land(top, source_branch, &env).unwrap();
        assert_eq!(refused["status"], "refused", "{refused}");
        assert_eq!(git(top, &["rev-parse", "HEAD"]), root);
        git(top, &["switch", "--quiet", source_branch]);
        fs::write(top.join(generated), "updated").unwrap();
        git(top, &["commit", "-qam", "generate catalogs"]);
        git(top, &["switch", "--quiet", "i18n-destination"]);
        let accepted = land(top, source_branch, &env).unwrap();
        assert_eq!(accepted["status"], "landed", "{accepted}");
        assert_eq!(fs::read_to_string(top.join(generated)).unwrap(), "updated");
    }

    #[test]
    fn generated_i18n_stages_html_template_helper_and_index_html() {
        let repo = fixture();
        let top = repo.path();
        let source = "frontend/src/i18n/locales/en.json";
        let generated = "frontend/src/i18n/generated/en.generated.core.json";
        let generator = "scripts/gen_i18n_contract.mjs";
        let helper = "scripts/i18n_html_templates.mjs";
        let index_html = "index.html";
        for path in [source, generated, generator, helper, index_html] {
            if let Some(parent) = top.join(path).parent() {
                fs::create_dir_all(parent).unwrap();
            }
        }
        fs::write(top.join(source), "original").unwrap();
        fs::write(top.join(generated), "original").unwrap();
        fs::write(top.join(index_html), "<div data-i18n=\"k\"></div>").unwrap();
        fs::write(
            top.join(helper),
            "export const i18nDataAttributes = /data-i18n=\"([^\"]+)\"/g;\n",
        )
        .unwrap();
        fs::write(
            top.join(generator),
            format!(
                "import {{readFileSync}} from 'node:fs';\nimport {{i18nDataAttributes}} from './i18n_html_templates.mjs';\nconst html = readFileSync('{index_html}', 'utf8');\nif (!i18nDataAttributes.test(html) || readFileSync('{source}', 'utf8') !== readFileSync('{generated}', 'utf8')) process.exit(1);\n"
            ),
        )
        .unwrap();
        git(top, &["add", "."]);
        git(top, &["commit", "-qm", "i18n split authority"]);
        git(top, &["switch", "-qc", "i18n-split"]);
        fs::write(top.join(source), "updated").unwrap();
        fs::write(top.join(generated), "updated").unwrap();
        git(top, &["commit", "-qam", "update split catalogs"]);
        git(top, &["switch", "--quiet", "main"]);
        let env = std::env::vars().collect();
        let accepted = land(top, "i18n-split", &env).unwrap();
        assert_eq!(accepted["status"], "landed", "{accepted}");
        assert_eq!(fs::read_to_string(top.join(generated)).unwrap(), "updated");
    }

    #[test]
    fn styles_and_locales_must_both_match_before_publication() {
        let repo = fixture();
        let top = repo.path();
        let locale = "frontend/src/i18n/locales/en.json";
        let locale_out = "frontend/src/i18n/contract.generated.ts";
        let css = "frontend/src/styles/style.css";
        let css_out = "static/styles.css";
        let locale_gen = "scripts/gen_i18n_contract.mjs";
        let css_gen = "scripts/compose_frontend_styles.mjs";
        for path in [locale, locale_out, css, css_out, locale_gen, css_gen] {
            fs::create_dir_all(top.join(path).parent().unwrap()).unwrap();
        }
        for path in [locale, locale_out, css, css_out] {
            fs::write(top.join(path), "original").unwrap();
        }
        for (source, generated, generator) in
            [(locale, locale_out, locale_gen), (css, css_out, css_gen)]
        {
            fs::write(top.join(generator), format!(
                "import {{readFileSync}} from 'node:fs';\nif (readFileSync('{source}', 'utf8') !== readFileSync('{generated}', 'utf8')) process.exit(1);\n"
            )).unwrap();
        }
        fs::write(top.join("scripts/style_token_policy.mjs"), "").unwrap();
        git(top, &["add", "."]);
        git(top, &["commit", "-qm", "presentation authority"]);
        let before = git(top, &["rev-parse", "HEAD"]);
        git(top, &["switch", "-qc", "presentation"]);
        for path in [locale, locale_out, css] {
            fs::write(top.join(path), "updated").unwrap();
        }
        git(top, &["commit", "-qam", "update presentation"]);
        git(top, &["switch", "--quiet", "main"]);
        let env = std::env::vars().collect();
        let refused = land(top, "presentation", &env).unwrap();
        assert_eq!(refused["status"], "refused", "{refused}");
        assert_eq!(refused["paths"], json!(["styles"]));
        assert_eq!(git(top, &["rev-parse", "HEAD"]), before);
        git(top, &["switch", "--quiet", "presentation"]);
        fs::write(top.join(css_out), "updated").unwrap();
        git(top, &["commit", "-qam", "generate styles"]);
        git(top, &["switch", "--quiet", "main"]);
        let landed = land(top, "presentation", &env).unwrap();
        assert_eq!(landed["status"], "landed", "{landed}");
    }

    #[test]
    fn runtime_must_match_the_merged_sources_before_publication() {
        let repo = fixture();
        let top = repo.path();
        let source = "frontend/src/runtime/sections/draft.js";
        let generated = "frontend/src/runtime/app-runtime.js";
        let generator = "scripts/compose_frontend_runtime.mjs";
        let analysis = "scripts/runtime_action_analysis.mjs";
        let panel = "static/settings_panels/general.html";
        for path in [source, generated, generator, analysis, panel] {
            fs::create_dir_all(top.join(path).parent().unwrap()).unwrap();
        }
        for path in [source, generated, "index.html", panel] {
            fs::write(top.join(path), "original").unwrap();
        }
        fs::write(top.join(analysis), "export const valid = true;\n").unwrap();
        fs::write(
            top.join(generator),
            format!(
                "import {{readFileSync}} from 'node:fs';\nimport {{valid}} from './runtime_action_analysis.mjs';\nif (!valid || !readFileSync('index.html') || !readFileSync('{panel}') || readFileSync('{source}', 'utf8') !== readFileSync('{generated}', 'utf8')) process.exit(1);\n"
            ),
        )
        .unwrap();
        git(top, &["add", "."]);
        git(top, &["commit", "-qm", "runtime authority"]);
        let before = git(top, &["rev-parse", "HEAD"]);
        git(top, &["switch", "-qc", "runtime-update"]);
        fs::write(top.join(source), "updated").unwrap();
        git(top, &["commit", "-qam", "update runtime source"]);
        git(top, &["switch", "--quiet", "main"]);
        let env = std::env::vars().collect();
        let refused = land(top, "runtime-update", &env).unwrap();
        assert_eq!(refused["status"], "refused", "{refused}");
        assert_eq!(refused["paths"], json!(["runtime"]));
        assert_eq!(git(top, &["rev-parse", "HEAD"]), before);
        git(top, &["switch", "--quiet", "runtime-update"]);
        fs::write(top.join(generated), "updated").unwrap();
        git(top, &["commit", "-qam", "generate runtime"]);
        git(top, &["switch", "--quiet", "main"]);
        let accepted = land(top, "runtime-update", &env).unwrap();
        assert_eq!(accepted["status"], "landed", "{accepted}");
        assert_eq!(fs::read_to_string(top.join(generated)).unwrap(), "updated");
    }

    fn fixture() -> TempDirGuard {
        let dir = TempDirGuard::new("tofu-publication-test-").unwrap();
        let top = dir.path();
        git(top, &["init", "-b", "main"]);
        git(top, &["config", "user.name", "Landing Test"]);
        git(
            top,
            &["config", "user.email", "landing-test@example.invalid"],
        );
        fs::write(top.join("one.txt"), "first\n2\n3\n4\n5\nlast\n").unwrap();
        fs::write(top.join("two.txt"), "old\n").unwrap();
        git(top, &["add", "."]);
        git(top, &["commit", "-m", "base"]);
        git(top, &["switch", "-c", "topic"]);
        fs::write(top.join("one.txt"), "topic\n2\n3\n4\n5\nlast\n").unwrap();
        fs::write(top.join("two.txt"), "new\n").unwrap();
        git(top, &["commit", "-am", "topic"]);
        git(top, &["switch", "main"]);
        dir
    }

    #[test]
    fn landing_keeps_disjoint_local_lines_and_unrelated_staging() {
        let dir = fixture();
        let top = dir.path();
        let previous = git(top, &["rev-parse", "HEAD"]);
        fs::write(top.join("one.txt"), "first\n2\n3\n4\n5\nlocal\n").unwrap();
        fs::write(top.join("staged.txt"), "unrelated").unwrap();
        git(top, &["add", "staged.txt"]);

        let receipt = land(top, "topic", &std::env::vars().collect()).unwrap();
        assert_eq!(receipt["status"], "landed", "{receipt}");
        assert_eq!(receipt["previous_head"], previous);
        assert_eq!(receipt["carried_paths"], json!(["one.txt"]));
        assert_eq!(git(top, &["rev-parse", "HEAD^1"]), previous);
        assert_eq!(
            git(top, &["rev-parse", "HEAD^2"]),
            git(top, &["rev-parse", "topic"])
        );
        assert_eq!(
            git(top, &["show", "HEAD:one.txt"]),
            "topic\n2\n3\n4\n5\nlast"
        );
        assert_eq!(
            fs::read_to_string(top.join("one.txt")).unwrap(),
            "topic\n2\n3\n4\n5\nlocal\n"
        );
        assert_eq!(git(top, &["diff", "--cached", "--name-only"]), "staged.txt");
        assert!(!top.join(".git").join(PENDING).exists());
        let retry = land(top, "topic", &std::env::vars().collect()).unwrap();
        assert_eq!(retry["status"], "already-merged", "{retry}");
    }

    #[test]
    fn landing_creates_multiple_files_in_a_new_directory() {
        let dir = fixture();
        let top = dir.path();
        git(top, &["switch", "topic"]);
        fs::create_dir_all(top.join("created/nested")).unwrap();
        fs::write(top.join("created/nested/first"), "one").unwrap();
        fs::write(top.join("created/nested/second"), "two").unwrap();
        git(top, &["add", "created"]);
        git(top, &["commit", "-qm", "create new files"]);
        git(top, &["switch", "main"]);

        let receipt = land(top, "topic", &std::env::vars().collect()).unwrap();
        assert_eq!(receipt["status"], "landed", "{receipt}");
        assert_eq!(
            fs::read_to_string(top.join("created/nested/first")).unwrap(),
            "one"
        );
        assert_eq!(
            fs::read_to_string(top.join("created/nested/second")).unwrap(),
            "two"
        );
        assert!(!top.join(".git").join(PENDING).exists());
    }

    #[test]
    fn another_git_index_lock_prevents_publication() {
        let dir = fixture();
        let top = dir.path();
        let previous = git(top, &["rev-parse", "HEAD"]);
        let lock = top.join(".git/index.lock");
        fs::write(&lock, "another writer").unwrap();
        let error = land(top, "topic", &std::env::vars().collect()).unwrap_err();
        assert!(matches!(error, ProjectError::WorkspaceBusy(_)));
        assert_eq!(git(top, &["rev-parse", "HEAD"]), previous);
        assert_eq!(fs::read_to_string(&lock).unwrap(), "another writer");
        assert!(!top.join(".git").join(PENDING).exists());
    }

    #[test]
    fn a_real_overlap_refuses_before_writing_any_path() {
        let dir = fixture();
        let top = dir.path();
        let previous = git(top, &["rev-parse", "HEAD"]);
        let index = top.join(".git/index");
        let before = fs::read(&index).unwrap();
        fs::write(top.join("one.txt"), "mine\n2\n3\n4\n5\nlast\n").unwrap();
        let receipt = land(top, "topic", &std::env::vars().collect()).unwrap();
        assert_eq!(receipt["status"], "refused", "{receipt}");
        assert!(receipt["paths"][0]
            .as_str()
            .unwrap()
            .starts_with("one.txt:"));
        assert_eq!(git(top, &["rev-parse", "HEAD"]), previous);
        assert_eq!(fs::read(index).unwrap(), before);
        assert_eq!(fs::read_to_string(top.join("two.txt")).unwrap(), "old\n");
        assert!(!top.join(".git").join(PENDING).exists());
    }

    #[test]
    fn reviewed_resolution_preserves_work_as_unstaged_and_rejects_stale_inputs() {
        let checkout = fixture();
        let bundle_parent = TempDirGuard::new("tofu-resolution-test-").unwrap();
        let bundle = bundle_parent.path().join("review");
        let top = checkout.path();
        let env = std::env::vars().collect();
        let previous = git(top, &["rev-parse", "HEAD"]);
        fs::write(top.join("one.txt"), "mine\n2\n3\n4\n5\nlast\n").unwrap();
        let prepared = prepare_resolution(top, "topic", &bundle, &env).unwrap();
        assert_eq!(prepared["status"], "prepared", "{prepared}");
        assert_eq!(git(top, &["rev-parse", "HEAD"]), previous);
        assert_eq!(
            fs::read_to_string(bundle.join("checkout/one.txt")).unwrap(),
            "mine\n2\n3\n4\n5\nlast\n"
        );
        fs::write(
            bundle.join("resolved/one.txt"),
            "topic and mine\n2\n3\n4\n5\nlast\n",
        )
        .unwrap();
        fs::write(top.join("one.txt"), "new edit\n2\n3\n4\n5\nlast\n").unwrap();
        assert_eq!(
            land_resolved(top, "topic", &bundle, &env).unwrap()["status"],
            "refused"
        );
        assert_eq!(git(top, &["rev-parse", "HEAD"]), previous);
        assert_eq!(fs::read_to_string(top.join("two.txt")).unwrap(), "old\n");
        fs::write(top.join("one.txt"), "mine\n2\n3\n4\n5\nlast\n").unwrap();

        let receipt = land_resolved(top, "topic", &bundle, &env).unwrap();
        assert_eq!(receipt["status"], "landed", "{receipt}");
        assert_eq!(receipt["carried_paths"], json!(["one.txt"]));
        assert_eq!(
            git(top, &["show", "HEAD:one.txt"]),
            "topic\n2\n3\n4\n5\nlast"
        );
        assert_eq!(
            fs::read_to_string(top.join("one.txt")).unwrap(),
            "topic and mine\n2\n3\n4\n5\nlast\n"
        );
        assert_eq!(git(top, &["diff", "--cached", "--name-only"]), "");
        assert_eq!(fs::read_to_string(top.join("two.txt")).unwrap(), "new\n");
    }

    #[test]
    fn reviewed_text_addition_preserves_an_untracked_edit_without_staging_it() {
        let checkout = fixture();
        let bundle_parent = TempDirGuard::new("tofu-resolution-test-").unwrap();
        let bundle = bundle_parent.path().join("review");
        let top = checkout.path();
        let env = std::env::vars().collect();
        git(top, &["switch", "topic"]);
        fs::write(top.join("added.txt"), "committed version\n").unwrap();
        git(top, &["add", "added.txt"]);
        git(top, &["commit", "-m", "add text file"]);
        git(top, &["switch", "main"]);
        fs::write(top.join("added.txt"), "initial local text\n").unwrap();

        assert_eq!(land(top, "topic", &env).unwrap()["status"], "refused");
        let prepared = prepare_resolution(top, "topic", &bundle, &env).unwrap();
        assert_eq!(prepared["status"], "prepared", "{prepared}");
        assert_eq!(fs::read(bundle.join("base/added.txt")).unwrap(), b"");
        assert_eq!(
            fs::read(bundle.join("checkout/added.txt")).unwrap(),
            b"initial local text\n"
        );
        fs::write(bundle.join("resolved/added.txt"), "reviewed local text\n").unwrap();

        let head = git(top, &["rev-parse", "HEAD"]);
        fs::write(top.join("added.txt"), "concurrent local text\n").unwrap();
        assert_eq!(
            land_resolved(top, "topic", &bundle, &env).unwrap()["status"],
            "refused"
        );
        assert_eq!(git(top, &["rev-parse", "HEAD"]), head);
        assert_eq!(
            fs::read(top.join("added.txt")).unwrap(),
            b"concurrent local text\n"
        );

        fs::write(top.join("added.txt"), "initial local text\n").unwrap();
        let receipt = land_resolved(top, "topic", &bundle, &env).unwrap();
        assert_eq!(receipt["status"], "landed", "{receipt}");
        assert_eq!(git(top, &["show", "HEAD:added.txt"]), "committed version");
        assert_eq!(git(top, &["diff", "--cached", "--name-only"]), "");
        assert_eq!(git(top, &["diff", "--name-only"]), "added.txt");
        assert_eq!(
            fs::read(top.join("added.txt")).unwrap(),
            b"reviewed local text\n"
        );
    }

    #[test]
    fn prepare_keeps_a_compatible_carry_forward_ready_for_review() {
        let checkout = fixture();
        let bundle_parent = TempDirGuard::new("tofu-resolution-test-").unwrap();
        let bundle = bundle_parent.path().join("review");
        let top = checkout.path();
        let env = std::env::vars().collect();
        fs::write(top.join("one.txt"), "first\n2\n3\n4\n5\nlocal\n").unwrap();
        assert_eq!(
            prepare_resolution(top, "topic", &bundle, &env).unwrap()["status"],
            "prepared"
        );
        assert_eq!(
            fs::read_to_string(bundle.join("resolved/one.txt")).unwrap(),
            "topic\n2\n3\n4\n5\nlocal\n"
        );
        fs::write(bundle.join("resolved/one.txt"), "<<<<<<< checkout\n").unwrap();
        assert_eq!(
            land_resolved(top, "topic", &bundle, &env).unwrap()["status"],
            "refused"
        );
    }

    #[test]
    fn recovery_resumes_partial_publication_and_refuses_intervening_edits() {
        let dir = fixture();
        let top = dir.path();
        let env = std::env::vars().collect();
        let (root, index) = checkout(top, &env).unwrap();
        let head = git(top, &["rev-parse", "HEAD"]);
        let source = git(top, &["rev-parse", "topic"]);
        let tree = git(top, &["rev-parse", "topic^{tree}"]);
        let plan =
            cl_plan_steps_rust(&root, &head, &tree, true, &[], &Map::new(), None, &env).unwrap();
        let steps = plan["steps"].as_array().unwrap().clone();
        let prepared = prepare_landing_index(
            &index,
            &root,
            &index_entries(&steps),
            head.len(),
            std::process::id(),
            &env,
        )
        .unwrap();
        let index_bytes = read(&prepared.0).unwrap();
        let commit =
            bl_commit_tree_rust(&root, &tree, &head, &source, "recovery fixture", &env).unwrap();
        let record = PendingLanding {
            branch_ref: "refs/heads/main".into(),
            head: head.clone(),
            commit: commit.clone(),
            source,
            index_before: hash(&read(&index).unwrap()),
            index_after: hash(&index_bytes),
            prepared_index: encode_b64(&index_bytes),
            steps,
            state: LandingState::InterruptedMidMutation,
            input_snapshot: false,
            managed_admin: Vec::new(),
            delivery_ref: None,
            delivery_mode: DeliveryMode::WorkingTree,
        };
        let journal = index.with_file_name(PENDING);
        write_atomic(&journal, &serde_json::to_vec(&record).unwrap(), 0o600).unwrap();
        cl_apply_steps(&root, &record.steps[..1], std::process::id()).unwrap();
        let abandoned_owner = index.with_file_name("tofu-landing-index-owner");
        let abandoned_lock = index.with_file_name("index.lock");
        File::create(&abandoned_owner).unwrap();
        fs::hard_link(&abandoned_owner, &abandoned_lock).unwrap();
        // Simulate a later editor after a publisher stopped mid-way.
        fs::write(top.join("two.txt"), "intervening edit\n").unwrap();
        let refusal = recover(top, &env).unwrap();
        assert_eq!(refusal["status"], "refused", "{refusal}");
        assert_eq!(refusal["paths"], json!(["two.txt"]));
        assert_eq!(git(top, &["rev-parse", "HEAD"]), head);
        assert_eq!(
            fs::read_to_string(top.join("two.txt")).unwrap(),
            "intervening edit\n"
        );
        assert!(journal.exists());
        assert!(!abandoned_lock.exists());
        assert!(!abandoned_owner.exists());

        fs::write(top.join("two.txt"), "old\n").unwrap();
        assert_eq!(recover(top, &env).unwrap()["status"], "landed");
        assert_eq!(git(top, &["rev-parse", "HEAD"]), commit);
        assert_eq!(git(top, &["status", "--porcelain"]), "");
        assert!(!journal.exists());
    }

    #[test]
    fn concurrent_disjoint_landings_all_succeed_via_blocking_lock_and_auto_replan() {
        let dir = TempDirGuard::new("landing-concurrent-replan-").unwrap();
        let top = dir.path();
        let env: HashMap<String, String> = std::env::vars().collect();
        git(top, &["init", "-b", "main"]);
        git(top, &["config", "user.name", "Test"]);
        git(top, &["config", "user.email", "test@example.com"]);
        fs::write(top.join("base.txt"), "base\n").unwrap();
        git(top, &["add", "base.txt"]);
        git(top, &["commit", "-m", "base"]);
        let base_sha = git(top, &["rev-parse", "HEAD"]);

        let mut branches = Vec::new();
        for idx in 0..6 {
            let branch = format!("topic-{idx}");
            git(top, &["checkout", "-b", &branch, &base_sha]);
            let name = format!("dir-{idx}/file-{idx}.txt");
            fs::create_dir_all(top.join(format!("dir-{idx}"))).unwrap();
            fs::write(top.join(&name), format!("content-{idx}\n")).unwrap();
            git(top, &["add", &name]);
            git(top, &["commit", "-m", &format!("add {name}")]);
            let tip = git(top, &["rev-parse", "HEAD"]);
            branches.push((branch, tip, name, format!("content-{idx}\n")));
        }
        git(top, &["checkout", "main"]);

        // Launch all 6 landings simultaneously on the same checkout.
        let barrier = std::sync::Barrier::new(branches.len());
        let outcomes: Vec<Value> = std::thread::scope(|scope| {
            let handles: Vec<_> = branches
                .iter()
                .map(|(branch, _, _, _)| {
                    let b = branch.as_str();
                    let barrier = &barrier;
                    let env = &env;
                    scope.spawn(move || {
                        barrier.wait();
                        land(top, b, env).unwrap()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });

        for receipt in &outcomes {
            assert_eq!(receipt["status"], "landed", "unexpected outcome: {receipt}");
        }
        assert_eq!(git(top, &["status", "--porcelain"]), "");
        for (_, tip, name, expected) in &branches {
            assert_eq!(
                fs::read_to_string(top.join(name)).unwrap(),
                *expected,
                "missing landed content for {name}"
            );
            assert_eq!(
                cl_git(
                    top,
                    &["merge-base", "--is-ancestor", tip, "HEAD"],
                    &env,
                    &[],
                    None,
                    false
                )
                .unwrap()
                .code,
                0,
                "branch tip {tip} must be ancestor of HEAD"
            );
        }
    }

    #[test]
    fn batched_landing_preserves_unfiltered_files_symlinks_and_crlf_attributes() {
        let dir = TempDirGuard::new("landing-batched-smudge-").unwrap();
        let top = dir.path();
        let env: HashMap<String, String> = std::env::vars().collect();
        git(top, &["init", "-b", "main"]);
        git(top, &["config", "user.name", "Test"]);
        git(top, &["config", "user.email", "test@example.com"]);
        fs::write(
            top.join(".gitattributes"),
            "* text=auto eol=lf\n*.bat text eol=crlf\n",
        )
        .unwrap();
        git(top, &["add", ".gitattributes"]);
        git(top, &["commit", "-m", "base"]);

        git(top, &["checkout", "-b", "bulk"]);
        for idx in 0..24 {
            let name = format!("batch/file-{idx:02}.txt");
            fs::create_dir_all(top.join("batch")).unwrap();
            fs::write(top.join(&name), format!("line1-{idx}\nline2-{idx}\n")).unwrap();
        }
        fs::write(top.join("win.bat"), "echo hello\necho world\n").unwrap();
        crate::fs_compat::symlink_auto(Path::new("batch/file-00.txt"), &top.join("link.txt"))
            .unwrap();
        git(top, &["add", "batch", "win.bat", "link.txt"]);
        git(
            top,
            &["commit", "-m", "add bulk files, crlf bat, and symlink"],
        );
        git(top, &["checkout", "main"]);

        let receipt = land(top, "bulk", &env).unwrap();
        assert_eq!(receipt["status"], "landed", "{receipt}");
        assert_eq!(git(top, &["status", "--porcelain"]), "");
        for idx in 0..24 {
            let name = format!("batch/file-{idx:02}.txt");
            assert_eq!(
                fs::read(top.join(&name)).unwrap(),
                format!("line1-{idx}\nline2-{idx}\n").into_bytes()
            );
        }
        // The `.bat` file has `eol=crlf`, so smudge MUST produce CRLF bytes.
        assert_eq!(
            fs::read(top.join("win.bat")).unwrap(),
            b"echo hello\r\necho world\r\n"
        );
        // The symlink target must be preserved verbatim.
        assert_eq!(
            fs::read_link(top.join("link.txt")).unwrap(),
            PathBuf::from("batch/file-00.txt")
        );
    }

    /// Journal a plain landing that stopped before it applied a single step: the
    /// checkout's index and tree are still the plan's `index_before` state, and
    /// `record.prepared_index` holds the bytes the plan staged.
    fn recorded_landing(
        top: &Path,
        env: &HashMap<String, String>,
        state: LandingState,
    ) -> (PathBuf, PendingLanding) {
        let (root, index) = checkout(top, env).unwrap();
        let head = git(top, &["rev-parse", "HEAD"]);
        let source = git(top, &["rev-parse", "topic"]);
        let tree = git(top, &["rev-parse", "topic^{tree}"]);
        let plan =
            cl_plan_steps_rust(&root, &head, &tree, true, &[], &Map::new(), None, env).unwrap();
        let steps = plan["steps"].as_array().unwrap().clone();
        let prepared = prepare_landing_index(
            &index,
            &root,
            &index_entries(&steps),
            head.len(),
            std::process::id(),
            env,
        )
        .unwrap();
        let index_bytes = read(&prepared.0).unwrap();
        let commit =
            bl_commit_tree_rust(&root, &tree, &head, &source, "recovery fixture", env).unwrap();
        let record = PendingLanding {
            branch_ref: "refs/heads/main".into(),
            head,
            commit,
            source,
            index_before: hash(&read(&index).unwrap()),
            index_after: hash(&index_bytes),
            prepared_index: encode_b64(&index_bytes),
            steps,
            state,
            input_snapshot: false,
            managed_admin: Vec::new(),
            delivery_ref: None,
            delivery_mode: DeliveryMode::WorkingTree,
        };
        let journal = pending_path(&index);
        write_atomic(&journal, &serde_json::to_vec(&record).unwrap(), 0o600).unwrap();
        (index, record)
    }

    /// The record a process that reached its mutation window leaves behind.
    fn interrupted_landing(top: &Path, env: &HashMap<String, String>) -> (PathBuf, PendingLanding) {
        recorded_landing(top, env, LandingState::InterruptedMidMutation)
    }

    /// The 2026-12-12 queue stop, reproduced: the attempt plans cleanly and its
    /// first write is denied (a sandbox EPERM creating the first working file's
    /// temporary), so it returns before it changes a single byte. A record left
    /// behind then claims an interruption that never happened, and every later
    /// landing refuses with `an interrupted landing is pending` until a person
    /// runs recover-landing.
    #[cfg(unix)]
    #[test]
    fn a_land_that_aborts_before_mutation_leaves_no_pending_record() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDirGuard::new("landing-pre-mutation-abort-").unwrap();
        let top = dir.path();
        let env: HashMap<String, String> = std::env::vars().collect();
        git(top, &["init", "-b", "main"]);
        git(top, &["config", "user.name", "Landing Test"]);
        git(
            top,
            &["config", "user.email", "landing-test@example.invalid"],
        );
        fs::create_dir(top.join("readonly")).unwrap();
        fs::write(top.join("readonly/one.txt"), "base\n").unwrap();
        git(top, &["add", "."]);
        git(top, &["commit", "-m", "base"]);
        git(top, &["switch", "-c", "topic"]);
        fs::write(top.join("readonly/one.txt"), "topic\n").unwrap();
        git(top, &["commit", "-am", "topic"]);
        git(top, &["switch", "main"]);
        let (_, index) = checkout(top, &env).unwrap();
        let journal = pending_path(&index);
        let head_before = cl_rev(top, "refs/heads/main", &env).unwrap();
        let index_before = fs::read(&index).unwrap();

        fs::set_permissions(top.join("readonly"), fs::Permissions::from_mode(0o500)).unwrap();
        let refusal = land(top, "topic", &env);
        fs::set_permissions(top.join("readonly"), fs::Permissions::from_mode(0o700)).unwrap();

        // The refusal is a report, not a raw errno from the middle of the file
        // set: it types the boundary, names the directory it cannot write and
        // says there is nothing to recover.
        let receipt = refusal.expect("a read-only directory must refuse the landing");
        assert_eq!(receipt["status"], json!("refused"), "{receipt}");
        assert_eq!(
            receipt["refusal"],
            json!("cannot-write-target-checkout"),
            "the failure names the boundary it hit: {receipt}"
        );
        assert_eq!(receipt["branch"], json!("topic"), "{receipt}");
        assert_eq!(
            receipt["paths"],
            json!([top.join("readonly").display().to_string()]),
            "the failure names the directory it cannot write: {receipt}"
        );
        assert!(
            receipt["advice"]
                .as_str()
                .unwrap_or_default()
                .contains("nothing to recover"),
            "the failure must say that no recovery is needed: {receipt}"
        );
        let error = receipt.to_string();
        assert_eq!(cl_rev(top, "refs/heads/main", &env).unwrap(), head_before);
        assert_eq!(
            fs::read(&index).unwrap(),
            index_before,
            "the attempt must abort before the index advances"
        );
        assert_eq!(
            fs::read_to_string(top.join("readonly/one.txt")).unwrap(),
            "base\n"
        );
        assert!(
            !journal.exists(),
            "a landing that mutated nothing must not leave a pending record ({error})"
        );

        // The next landing must not be wedged by an interruption that never
        // happened.
        let receipt = land(top, "topic", &env).unwrap();
        assert_eq!(receipt["status"], json!("landed"), "{receipt}");
        assert_eq!(
            cl_rev(top, "refs/heads/main", &env).unwrap(),
            receipt["commit"].as_str().unwrap()
        );
        assert!(!journal.exists());
    }

    /// The other half of the same stop: an attempt whose process died before it
    /// could withdraw its record leaves one that names `aborted-before-mutation`.
    /// It still points at the landing, but there is nothing to recover, so the
    /// next landing replaces it instead of refusing until a person intervenes.
    #[test]
    fn a_pre_mutation_record_is_replaced_instead_of_wedging_the_next_landing() {
        let dir = fixture();
        let top = dir.path();
        let env: HashMap<String, String> = std::env::vars().collect();
        let (index, record) = recorded_landing(top, &env, LandingState::AbortedBeforeMutation);
        let journal = pending_path(&index);
        let head_before = cl_rev(top, "refs/heads/main", &env).unwrap();
        let index_before = fs::read(&index).unwrap();
        assert_eq!(
            read_record(&journal).unwrap().state,
            LandingState::AbortedBeforeMutation
        );

        let receipt = land(top, "topic", &env).unwrap();
        assert_eq!(receipt["status"], json!("landed"), "{receipt}");
        assert_eq!(
            receipt["replaced_pending"],
            json!("aborted-before-mutation")
        );
        assert_ne!(cl_rev(top, "refs/heads/main", &env).unwrap(), head_before);
        assert_ne!(fs::read(&index).unwrap(), index_before);
        assert_eq!(git(top, &["show", "main:two.txt"]), "new");
        assert_eq!(git(top, &["status", "--porcelain"]), "");
        assert!(!journal.exists(), "the replaced record must be gone");
        assert_ne!(record.commit, head_before);
    }

    /// A real interruption - the attempt reached its mutation window - still
    /// refuses a new landing and still demands recovery. Recording the
    /// pre-mutation outcome must not paper over that case.
    #[test]
    fn a_genuine_interruption_still_refuses_a_new_landing() {
        let dir = fixture();
        let top = dir.path();
        let env: HashMap<String, String> = std::env::vars().collect();
        let (index, record) = interrupted_landing(top, &env);
        let journal = pending_path(&index);
        let head_before = cl_rev(top, "refs/heads/main", &env).unwrap();
        assert_eq!(
            read_record(&journal).unwrap().state,
            LandingState::InterruptedMidMutation
        );

        let refusal = land(top, "topic", &env).unwrap();
        assert_eq!(refusal["status"], json!("refused"), "{refusal}");
        assert_eq!(
            refusal["reason"],
            json!("an interrupted landing is pending")
        );
        assert_eq!(refusal["advice"], json!("Run recover-landing."));
        assert_eq!(cl_rev(top, "refs/heads/main", &env).unwrap(), head_before);
        assert!(journal.exists(), "a real interruption keeps its record");

        // Recovery still finishes the landing the attempt started.
        let recovered = recover(top, &env).unwrap();
        assert_eq!(recovered["status"], json!("landed"), "{recovered}");
        assert_eq!(recovered["commit"], json!(record.commit));
        assert_eq!(git(top, &["rev-parse", "HEAD"]), record.commit);
        assert!(!journal.exists());
    }

    /// Recovery of a record that names `aborted-before-mutation` has nothing to
    /// resume: it retires the record instead of publishing a merge nobody asked
    /// for again.
    #[test]
    fn recovery_retires_a_pre_mutation_record_and_publishes_nothing() {
        let dir = fixture();
        let top = dir.path();
        let env: HashMap<String, String> = std::env::vars().collect();
        let (index, _record) = recorded_landing(top, &env, LandingState::AbortedBeforeMutation);
        let journal = pending_path(&index);
        let head_before = cl_rev(top, "refs/heads/main", &env).unwrap();
        let index_before = fs::read(&index).unwrap();

        let retired = recover(top, &env).unwrap();
        assert_eq!(retired["status"], json!("no_pending_landing"), "{retired}");
        assert_eq!(retired["discarded"], json!("aborted-before-mutation"));
        assert!(!journal.exists());
        assert_eq!(cl_rev(top, "refs/heads/main", &env).unwrap(), head_before);
        assert_eq!(fs::read(&index).unwrap(), index_before);
        assert_eq!(fs::read_to_string(top.join("two.txt")).unwrap(), "old\n");
        assert_eq!(git(top, &["status", "--porcelain"]), "");
    }

    #[test]
    fn recover_accepts_a_stat_refreshed_index_with_identical_content() {
        let dir = fixture();
        let top = dir.path();
        let env: HashMap<String, String> = std::env::vars().collect();
        let (root, _) = checkout(top, &env).unwrap();
        let root = Path::new(&root);
        let (index, record) = interrupted_landing(top, &env);
        let journal = pending_path(&index);
        let planned_tree = committed_tree(root, &record.head, &env).unwrap();

        // The reported trigger: an ordinary `git status` from another process
        // between the interruption and the recovery. It refreshes the cached
        // stat data, rewriting `.git/index` bytes while staging exactly the
        // same content.
        let stale =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        fs::File::options()
            .write(true)
            .open(top.join("one.txt"))
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(stale))
            .unwrap();
        let status = std::process::Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(top)
            .env_remove("GIT_OPTIONAL_LOCKS")
            .output()
            .unwrap();
        assert!(
            status.status.success(),
            "{}",
            String::from_utf8_lossy(&status.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&status.stdout).trim(), "");

        let refreshed = fs::read(&index).unwrap();
        assert_ne!(
            hash(&refreshed),
            record.index_before,
            "the stat refresh must rewrite the recorded index bytes"
        );
        assert_eq!(
            index_content_tree(root, &refreshed, &env).as_deref(),
            Some(planned_tree.as_str()),
            "the staged content must still be the plan's index_before tree"
        );
        assert_eq!(git(top, &["status", "--porcelain"]), "");

        let recovered = recover(top, &env).unwrap();
        assert_eq!(recovered["status"], "landed", "{recovered}");
        assert_eq!(recovered["commit"], record.commit);
        assert_eq!(git(top, &["rev-parse", "HEAD"]), record.commit);
        assert_eq!(
            fs::read(&index).unwrap(),
            decode_b64(&record.prepared_index).unwrap()
        );
        assert_eq!(git(top, &["status", "--porcelain"]), "");
        assert_eq!(fs::read_to_string(top.join("two.txt")).unwrap(), "new\n");
        assert!(!journal.exists());
    }

    #[test]
    fn recover_refuses_an_index_whose_staged_tree_really_changed() {
        let dir = fixture();
        let top = dir.path();
        let env: HashMap<String, String> = std::env::vars().collect();
        let (root, _) = checkout(top, &env).unwrap();
        let root = Path::new(&root);
        let (index, record) = interrupted_landing(top, &env);
        let journal = pending_path(&index);

        // A genuine content change: a new path is staged, so the index tree
        // differs from both the plan's `index_before` and its prepared index.
        fs::write(top.join("staged.txt"), "unrelated staged content\n").unwrap();
        git(top, &["add", "--", "staged.txt"]);
        let staged = fs::read(&index).unwrap();
        let staged_tree = index_content_tree(root, &staged, &env).unwrap();
        assert_ne!(
            Some(staged_tree.as_str()),
            committed_tree(root, &record.head, &env).as_deref()
        );
        assert_ne!(
            Some(staged_tree.as_str()),
            index_content_tree(root, &decode_b64(&record.prepared_index).unwrap(), &env).as_deref()
        );

        let refusal = recover(top, &env).unwrap();
        assert_eq!(refusal["status"], "refused", "{refusal}");
        assert_eq!(
            refusal["reason"],
            "checkout paths changed since the landing plan"
        );
        assert_eq!(git(top, &["rev-parse", "HEAD"]), record.head);
        assert!(journal.exists());
        assert_eq!(
            fs::read(&index).unwrap(),
            staged,
            "the refusal must not touch the index"
        );
        assert_eq!(git(top, &["diff", "--cached", "--name-only"]), "staged.txt");
        assert_eq!(fs::read_to_string(top.join("two.txt")).unwrap(), "old\n");
    }

    #[test]
    fn recover_retires_superseded_pending_record_only_when_source_is_ancestor_and_clean() {
        let directory = fixture();
        let root = directory.path();
        let env: HashMap<String, String> = std::env::vars().collect();
        let (_top, index) = checkout(root, &env).unwrap();
        let old_head = cl_rev(root, "HEAD", &env).unwrap();

        // Create a feature branch and a separate divergent commit on main.
        git(root, &["checkout", "-b", "feature"]);
        fs::write(root.join("feat.txt"), b"feature\n").unwrap();
        git(root, &["add", "feat.txt"]);
        git(root, &["commit", "-m", "feature commit"]);
        let source = cl_rev(root, "HEAD", &env).unwrap();

        git(root, &["checkout", "main"]);
        fs::write(root.join("other.txt"), b"other\n").unwrap();
        git(root, &["add", "other.txt"]);
        git(root, &["commit", "-m", "other commit on main"]);

        let before = read(&index).unwrap();
        let journal = pending_path(&index);
        let record = PendingLanding {
            branch_ref: "refs/heads/main".into(),
            head: old_head.clone(),
            commit: "0".repeat(40),
            source: source.clone(),
            index_before: hash(&before),
            index_after: "1".repeat(64),
            prepared_index: encode_b64(&before),
            steps: vec![json!({"action": "write", "path": "feat.txt"})],
            state: LandingState::InterruptedMidMutation,
            input_snapshot: false,
            managed_admin: Vec::new(),
            delivery_ref: None,
            delivery_mode: DeliveryMode::WorkingTree,
        };
        write_atomic(&journal, &serde_json::to_vec(&record).unwrap(), 0o600).unwrap();

        // 1. `source` is NOT yet on `main` -> recover MUST refuse and retain the journal.
        let refused = recover(root, &env).unwrap();
        assert_eq!(refused["status"], "refused", "{refused}");
        assert!(journal.exists());

        // 2. Merge `feature` externally onto `main`, then dirty `feat.txt` -> still refuses!
        git(
            root,
            &["merge", "--no-ff", "feature", "-m", "merge feature"],
        );
        fs::write(root.join("feat.txt"), b"local uncommitted edit\n").unwrap();
        let dirty_refused = recover(root, &env).unwrap();
        assert_eq!(dirty_refused["status"], "refused", "{dirty_refused}");
        assert!(journal.exists());

        // 3. Restore clean `feat.txt` -> now both `old_head` and `source` are ancestors of `main`
        //    and step paths are clean, so `recover` retires the superseded journal cleanly!
        fs::write(root.join("feat.txt"), b"feature\n").unwrap();
        let retired = recover(root, &env).unwrap();
        assert_eq!(retired["status"], "already-landed", "{retired}");
        assert_eq!(retired["source"], source);
        assert!(!journal.exists());
    }

    /// A checkout that carries the landing tool's crate, as the canonical
    /// checkout does, with a `topic` branch ready to land.
    fn checkout_with_landing_source() -> TempDirGuard {
        let directory = TempDirGuard::new("tofu-publication-source-pin-").unwrap();
        let top = directory.path();
        git(top, &["init", "-b", "main"]);
        git(top, &["config", "user.name", "Landing Test"]);
        git(
            top,
            &["config", "user.email", "landing-test@example.invalid"],
        );
        fs::write(top.join("one.txt"), "base\n").unwrap();
        fs::create_dir_all(top.join("packages/tofu-project/src")).unwrap();
        fs::write(
            top.join("packages/tofu-project/Cargo.toml"),
            "[package]\nname = \"tofu-project\"\n",
        )
        .unwrap();
        fs::write(
            top.join("packages/tofu-project/src/lib.rs"),
            format!(
                "{} 7b0483e45 tofu-landing-index-tree-\npub fn landing() {{}}\n",
                landing_source_pin::MARKER
            ),
        )
        .unwrap();
        fs::create_dir_all(top.join(".tofu")).unwrap();
        fs::write(
            top.join(".tofu/green-spine.json"),
            br#"{"checkCommand":"true"}"#,
        )
        .unwrap();
        git(top, &["add", "-A"]);
        git(top, &["commit", "-qm", "base with the landing source"]);
        git(top, &["switch", "-c", "topic"]);
        fs::write(top.join("one.txt"), "topic\n").unwrap();
        git(top, &["commit", "-am", "topic"]);
        git(top, &["switch", "main"]);
        directory
    }

    /// Every file under `root`, `.git` included, with its bytes.
    fn snapshot(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        fn walk(base: &Path, directory: &Path, into: &mut Vec<(PathBuf, Vec<u8>)>) {
            for entry in fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(base, &path, into);
                } else {
                    let relative = path.strip_prefix(base).unwrap().to_path_buf();
                    into.push((relative, fs::read(&path).unwrap_or_default()));
                }
            }
        }
        let mut files = Vec::new();
        walk(root, root, &mut files);
        files.sort();
        files
    }

    /// The identity of a binary built from this checkout before its source moved
    /// on: the 2026-12-12 shape, where `recover-landing` ran pre-fix code.
    fn stale_pin(root: &Path) -> SourcePin {
        SourcePin::new(
            "0000000000000000000000000000000000000000000000000000000000000000",
            root.join("packages/tofu-project"),
        )
    }

    #[test]
    fn a_current_binary_lands_into_a_checkout_that_carries_the_landing_source() {
        let directory = checkout_with_landing_source();
        let root = directory.path();
        let env = HashMap::new();
        let receipt = publish_with_pin(
            root,
            "topic",
            PublicationMode::Publish,
            &env,
            &SourcePin::running(),
        )
        .unwrap();
        assert_eq!(receipt["status"], json!("landed"), "{receipt}");
        assert_eq!(git(root, &["show", "main:one.txt"]), "topic");
    }

    #[test]
    fn accepted_land_enqueues_the_green_spine_regression_sweep_once_per_commit() {
        use crate::green_spine::{
            green_spine_sweep_receipt, green_spine_sweep_receipts, GreenSpineSweepEnqueue,
            GreenSpineSweepStatus, GreenSpineSweepTrigger,
        };

        let directory = checkout_with_landing_source();
        let root = directory.path();
        let env = HashMap::new();
        let receipt = publish_with_pin(
            root,
            "topic",
            PublicationMode::Publish,
            &env,
            &SourcePin::running(),
        )
        .unwrap();
        assert_eq!(receipt["status"], json!("landed"), "{receipt}");
        let landed_commit = receipt["commit"].as_str().expect("landed commit");

        let sweep = green_spine_sweep_receipt(root, landed_commit)
            .expect("accepted land must enqueue a Green Spine sweep receipt");
        assert_eq!(sweep.revision, landed_commit);
        assert_eq!(sweep.trigger, GreenSpineSweepTrigger::Land);
        assert_eq!(sweep.status, GreenSpineSweepStatus::Pending);
        assert_eq!(green_spine_sweep_receipts(root).len(), 1);

        // The same merged commit, re-reported by the publisher, is a duplicate
        // request and creates no second receipt.
        let duplicate = crate::green_spine::enqueue_green_spine_sweep(
            root,
            landed_commit,
            GreenSpineSweepTrigger::Land,
        )
        .unwrap();
        assert!(
            matches!(duplicate, GreenSpineSweepEnqueue::Duplicate(_)),
            "{duplicate:?}"
        );
        assert_eq!(green_spine_sweep_receipts(root).len(), 1);
    }

    #[test]
    fn a_current_binary_recovers_a_checkout_that_carries_the_landing_source() {
        let directory = checkout_with_landing_source();
        let root = directory.path();
        let env = HashMap::new();
        let recovered = recover_with_pin(root, &env, &SourcePin::running()).unwrap();
        assert_eq!(recovered["status"], json!("no_pending_landing"));
    }

    #[test]
    fn a_stale_binary_refuses_to_land_and_touches_nothing() {
        let directory = checkout_with_landing_source();
        let root = directory.path();
        let env = HashMap::new();
        let (_, index) = checkout(root, &env).unwrap();
        let journal = pending_path(&index);
        let main_before = cl_rev(root, "refs/heads/main", &env).unwrap();
        let before = snapshot(root);

        let error = publish_with_pin(
            root,
            "topic",
            PublicationMode::Publish,
            &env,
            &stale_pin(root),
        )
        .unwrap_err();

        assert_eq!(error.error_type(), "ToolStale");
        let text = error.to_string();
        assert!(
            text.starts_with("tool-stale: landings would run pre-fix behavior;"),
            "{text}"
        );
        assert!(text.contains(landing_source_pin::REBUILD), "{text}");
        assert_eq!(cl_rev(root, "refs/heads/main", &env).unwrap(), main_before);
        assert!(!journal.exists(), "a refusal must not write a journal");
        assert!(!root.join(".git/index.lock").exists());
        assert_eq!(snapshot(root), before, "a refusal must touch nothing");
    }

    #[test]
    fn a_stale_binary_refuses_recovery_before_it_reads_the_journal() {
        let directory = checkout_with_landing_source();
        let root = directory.path();
        let env = HashMap::new();
        let (_, index) = checkout(root, &env).unwrap();
        let journal = pending_path(&index);
        // Junk on purpose: the guard must refuse before the record is read, so
        // the refusal is `tool-stale` and not the record's own parse error.
        fs::write(&journal, b"{\"branch_ref\":\"refs/heads/main\"}\n").unwrap();
        let main_before = cl_rev(root, "refs/heads/main", &env).unwrap();
        let before = snapshot(root);

        let error = recover_with_pin(root, &env, &stale_pin(root)).unwrap_err();
        assert_eq!(error.error_type(), "ToolStale", "{error}");
        assert_eq!(cl_rev(root, "refs/heads/main", &env).unwrap(), main_before);
        assert_eq!(snapshot(root), before, "a refusal must touch nothing");

        // The same repo does read that journal once the source pin matches.
        let read = recover_with_pin(root, &env, &SourcePin::running()).unwrap_err();
        assert_ne!(read.error_type(), "ToolStale", "{read}");
    }

    #[test]
    fn git_landing_publication_rejects_oversized_pending_receipt_and_manifest() {
        let limit = git_lanes_engine::METADATA_SUBPROCESS_MAX_OUTPUT_BYTES;
        let scratch = TempDirGuard::new("tofu-landing-bound-").unwrap();
        let receipt_path = scratch.path().join("pending.json");
        let record = PendingLanding {
            branch_ref: "refs/heads/main".into(),
            head: "a".repeat(40),
            commit: "b".repeat(40),
            source: "c".repeat(40),
            index_before: "0".repeat(64),
            index_after: "1".repeat(64),
            prepared_index: String::new(),
            steps: Vec::new(),
            state: LandingState::AbortedBeforeMutation,
            input_snapshot: false,
            managed_admin: Vec::new(),
            delivery_ref: None,
            delivery_mode: DeliveryMode::WorkingTree,
        };
        let mut encoded = serde_json::to_vec(&record).unwrap();
        encoded.resize(limit, b' ');
        fs::write(&receipt_path, &encoded).unwrap();
        assert_eq!(
            read_record(&receipt_path).unwrap().state,
            LandingState::AbortedBeforeMutation
        );
        encoded.push(b' ');
        fs::write(&receipt_path, &encoded).unwrap();
        let receipt_err = match read_record(&receipt_path) {
            Ok(_) => panic!("oversized PendingLanding receipt must be rejected"),
            Err(err) => err,
        };
        assert!(
            receipt_err.to_string().contains("exceeds maximum size"),
            "{receipt_err}"
        );

        let checkout = fixture();
        let bundle_parent = TempDirGuard::new("tofu-resolution-bound-").unwrap();
        let bundle = bundle_parent.path().join("review");
        let top = checkout.path();
        let env = std::env::vars().collect();
        git(top, &["switch", "topic"]);
        fs::write(top.join("added.txt"), "committed version\n").unwrap();
        git(top, &["add", "added.txt"]);
        git(top, &["commit", "-m", "add text file"]);
        git(top, &["switch", "main"]);
        fs::write(top.join("added.txt"), "initial local text\n").unwrap();
        assert_eq!(
            prepare_resolution(top, "topic", &bundle, &env).unwrap()["status"],
            "prepared"
        );
        fs::write(bundle.join("resolved/added.txt"), "reviewed\n").unwrap();
        let manifest_path = bundle.join("manifest.json");
        let mut manifest = fs::read(&manifest_path).unwrap();
        manifest.resize(limit + 1, b' ');
        fs::write(&manifest_path, &manifest).unwrap();
        let manifest_err = land_resolved(top, "topic", &bundle, &env).unwrap_err();
        assert!(
            manifest_err.to_string().contains("exceeds maximum size"),
            "{manifest_err}"
        );
    }

    #[test]
    fn git_landing_publication_read_index_missing_unbounded_and_nofollow() {
        let scratch = TempDirGuard::new("tofu-landing-index-").unwrap();
        let missing = scratch.path().join("missing-index");
        assert!(read_index(&missing, true).unwrap().is_empty());
        assert!(read_index(&missing, false).is_err());

        let large_len = git_lanes_engine::METADATA_SUBPROCESS_MAX_OUTPUT_BYTES + 1;
        let large = scratch.path().join("large-index");
        fs::write(&large, vec![b'x'; large_len]).unwrap();
        assert_eq!(read_index(&large, false).unwrap().len(), large_len);
        assert_eq!(read(&large).unwrap().len(), large_len);

        #[cfg(unix)]
        {
            let target = scratch.path().join("real-index");
            fs::write(&target, b"DIRC").unwrap();
            let link = scratch.path().join("link-index");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(read_index(&link, false).is_err());
            assert!(read_index(&link, true).is_err());
            assert!(read(&link).is_err());

            let dangling = scratch.path().join("dangling-index");
            std::os::unix::fs::symlink(scratch.path().join("nope"), &dangling).unwrap();
            assert!(read_index(&dangling, true).is_err());

            let fifo = scratch.path().join("fifo-index");
            crate::fs_compat::make_fifo(&fifo);
            let fifo_req = fifo.clone();
            assert!(crate::state_file::run_nonblocking_fifo(
                &fifo,
                "read_index(false)",
                move || { read_index(&fifo_req, false) }
            )
            .is_err());
            let fifo_opt = fifo.clone();
            assert!(crate::state_file::run_nonblocking_fifo(
                &fifo,
                "read_index(true)",
                move || { read_index(&fifo_opt, true) }
            )
            .is_err());
            let fifo_read = fifo.clone();
            assert!(
                crate::state_file::run_nonblocking_fifo(&fifo, "read(fifo)", move || {
                    read(&fifo_read)
                })
                .is_err()
            );

            assert!(write_staged_index(&link, b"new").is_err());
            assert_eq!(fs::read(&target).unwrap(), b"DIRC");
            assert!(write_staged_index(&fifo, b"new").is_err());
        }
    }
}
