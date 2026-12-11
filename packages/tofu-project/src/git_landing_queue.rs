//! Drives the repository's durable landing intents through native publication.
//! Submission and settlement share a short lock. Merge and repair dispatch
//! run outside it so new submissions and unrelated landings can proceed.

use super::*;
use crate::landing_ops_core::{mq_atomic_write, mq_build_submit_record, mq_read_doc};
use crate::landing_verification::mq_repair_command_id;
use crate::radar_queue_core::{mq_fingerprint, mq_repair_accepted};
use crate::workspace_meta::wt_main_worktree;
use fs2::FileExt;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const IDLE_RECONCILE: Duration = Duration::from_secs(1);

pub struct LandingQueue {
    checkout: PathBuf,
    pending_publication: PathBuf,
    queue_file: String,
    common: PathBuf,
    target: String,
    env: HashMap<String, String>,
}

struct QueueLease(File);

impl Drop for QueueLease {
    fn drop(&mut self) {
        // A concurrently forked Git process may still have a copy of the file
        // description until exec. End the lease when its owner leaves scope.
        let _ = FileExt::unlock(&self.0);
    }
}

fn lock(common: &Path, name: &str) -> ProjectResult<File> {
    Ok(OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(common.join(name))?)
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
        let queue = Self {
            checkout,
            pending_publication: publication::pending_path(&index),
            queue_file,
            common,
            target,
            env,
        };
        // The queue document is replaced atomically via rename, so already-
        // initialized readers and `status()` calls can validate lock-free and
        // acquire `state_lock` only when bootstrapping target metadata.
        let doc = queue.read()?;
        if doc["targetRef"].is_null() {
            let _lock = queue.state_lock()?;
            let mut doc = queue.read()?;
            if doc["targetRef"].is_null() {
                doc["targetRef"] = json!(queue.target);
                doc["targetCheckout"] = json!(queue.checkout);
                queue.save(&doc)?;
            }
        }
        Ok(queue)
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
        if !doc["targetRef"].is_null()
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
        let target = field(&configured, "targetCheckout");
        if target.is_empty() {
            return Err(landing_err(
                "the repository has no configured integration checkout",
            ));
        }
        let queue = Self::open(Path::new(target), env)?;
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
        let branch_ref = queue.checkpoint_branch(&writer, owner, user_id, &source)?;
        let branch = branch_ref
            .strip_prefix("refs/heads/")
            .expect("checked-out branch");
        queue.submit_revision(branch, owner, user_id, Some((&writer, &source)))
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
            && (old["owner"] != owner || old["ownerUserId"] != user_id)
        {
            return Err(landing_err(
                "the pending landing belongs to a different owner",
            ));
        }
        let previous = field(old, "sourceTip").to_owned();
        if previous == source && old["owner"] == owner && old["ownerUserId"] == user_id {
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
            owner,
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
            .expect("the merge queue validates its records map")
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
                .expect("queue record map")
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
            let result = match publication::land_queued(
                &self.checkout,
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
        let mut child = Command::new(dispatcher)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut input = child.stdin.take().expect("dispatcher stdin is piped");
        let sent = input.write_all(request.to_string().as_bytes());
        drop(input);
        let output = child.wait_with_output()?;
        if sent.is_err() || !output.status.success() {
            return Ok(None);
        }
        Ok(serde_json::from_slice(&output.stdout).ok())
    }

    #[cfg(test)]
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn git(path: &Path, args: &[&str]) -> String {
        cl_git(path, args, &std::env::vars().collect(), &[], None, true)
            .unwrap()
            .stdout_str()
            .trim()
            .to_owned()
    }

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
        assert!(queue.submit("blocked", "owner-b", 1).is_err());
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
}
