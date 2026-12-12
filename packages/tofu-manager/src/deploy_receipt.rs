//! Durable deploy receipts: publishing must never look like verification.
//!
//! `scripts/release_server.sh` flips `data/releases/current` to a new slot
//! *before* a restarted manager serves that binary and before
//! `scripts/smoke_server.sh` has run. Anything that kills the deploy in that
//! window — an operator's Ctrl-C, a supervisor bounce, an OOM, a killed agent —
//! leaves a release that is LIVE and completely unaudited: no restart record,
//! no smoke result, no exit status. The manager used to accept such a slot on
//! `manifest.json` alone, so the next `automatic-recovery` respawn served it as
//! though a deploy had confirmed it (measured 2026-12-12: revision
//! `7b0483e45e14` went live with no verification at all and was only
//! reconstructed afterwards from `data/releases/`, pids and journald).
//!
//! The publish step therefore writes one receipt *inside the slot it
//! publishes* (`data/releases/<sha256>/deploy-receipt.json`) and moves it
//! through explicit states (`started` → `published` → `restarting` →
//! `verified`). [`evaluate`] is the single Rust reader of that contract: a
//! slot whose receipt is absent, unreadable, bound to another slot or short of
//! `state=verified` with a smoke result is reported as *unverified*, and the
//! manager projects that verdict into its `/status` document instead of
//! silently trusting the release.
//!
//! Race safety against a kill at any point rests on three properties:
//!
//! * the receipt never claims more than the deploy actually finished — every
//!   state is written *after* the step it names, so a kill leaves the last
//!   completed step, never a step that did not happen;
//! * the receipt lives in the slot itself, so `current` cannot point at a slot
//!   that has no receipt (a killed deploy still leaves `state=published` or
//!   `state=restarting`, and a missing file means exactly "no deploy recorded
//!   this slot");
//! * every write is temp-file + fsync + rename + directory fsync, so a reader
//!   sees the previous complete document or the next complete document and
//!   never a truncated one. An interrupted writer leaves a
//!   `.deploy-receipt.json.<pid>.tmp` sibling, which is ignored.
//!
//! Publishing a *manager* is a third step that used to be invisible here: the
//! `manager-current` flip changes no running process, and the supervisor keeps
//! executing whatever image it was re-exec'd into. A receipt can therefore look
//! `verified` while the manager reading it is the previous build — it reports
//! no `releaseVerification`, projects a stale `workerRuntime` and never warns.
//! Schema `v2` carries the deploy's measurement (`managerSha256`,
//! `managerRunningSha256`, `managerActive`, `managerActivation`, measured by
//! `scripts/manager_activation.sh` from `/proc/<pid>/exe` or the manager's own
//! `/health` `binarySha256` — never from `argv[0]`, which a `/reload` re-exec
//! leaves naming the slot the process was launched from). [`evaluate`] refuses
//! a receipt whose published manager is not proven executing. Legacy `v1`
//! receipts stay readable; one that published a manager cannot be verified.
//!
//! The predicate below is reproduced by `scripts/deploy_receipt.sh show` (used
//! by `supervisor.sh` and `deploy_local.sh --status`); the tests in this module
//! drive both readers over the same trees and fail if they disagree.

use crate::json::{read_object, Object, ObjectExt};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

pub const SCHEMA: &str = "tofu.deploy-receipt/v2";
/// Receipts written before the deploy measured manager activation. They stay
/// readable, but a v1 receipt that published a manager cannot be verified: the
/// schema never asked which image was executing.
pub const SCHEMA_V1: &str = "tofu.deploy-receipt/v1";
pub const RECEIPT_FILE: &str = "deploy-receipt.json";
pub const MANIFEST_FILE: &str = "manifest.json";
pub const CURRENT_LINK: &str = "current";
pub const RELEASES_RELATIVE: &str = "data/releases";

pub const STATE_STARTED: &str = "started";
pub const STATE_PUBLISHED: &str = "published";
pub const STATE_RESTARTING: &str = "restarting";
pub const STATE_VERIFIED: &str = "verified";
pub const STATE_FAILED: &str = "failed";
pub const STATE_ROLLED_BACK: &str = "rolled-back";

/// Reason codes shared with `scripts/deploy_receipt.sh`; the parity test fails
/// when the two readers disagree on any of them.
pub const REASON_NO_CURRENT: &str = "no-current-release";
pub const REASON_NO_RECEIPT: &str = "no-receipt";
pub const REASON_UNREADABLE: &str = "unreadable-receipt";
pub const REASON_UNKNOWN_SCHEMA: &str = "unknown-schema";
pub const REASON_NO_FINISHED_AT: &str = "no-finished-at";
pub const REASON_SMOKE_NOT_RUN: &str = "smoke-not-run";
pub const REASON_SMOKE_FAILED: &str = "smoke-failed";
pub const REASON_SLOT_MISMATCH: &str = "slot-mismatch";
pub const REASON_MANIFEST_MISMATCH: &str = "manifest-mismatch";
pub const REASON_REVISION_MISMATCH: &str = "revision-mismatch";
/// The receipt names a published manager that is not proven to be the image
/// the running supervisor executes.
pub const REASON_MANAGER_NOT_ACTIVE: &str = "manager-not-active";
/// A legacy `v1` receipt that published a manager: activation was never asked.
pub const REASON_MANAGER_UNRECORDED: &str = "manager-activation-unrecorded";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trust {
    /// The slot carries a completed receipt that names this exact slot, the
    /// manifest digest and a passing smoke result.
    Verified,
    /// The slot is current but no completed receipt proves it was verified.
    Unverified,
    /// No `data/releases/current` at all: nothing is published.
    Absent,
}

impl Trust {
    pub fn as_str(self) -> &'static str {
        match self {
            Trust::Verified => "verified",
            Trust::Unverified => "unverified",
            Trust::Absent => "absent",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ReleaseTrust {
    pub trust: Trust,
    /// Empty when verified; a stable reason code otherwise.
    pub reason: String,
    /// The resolved `current` slot directory (empty when absent).
    pub release_dir: PathBuf,
    /// Slot directory name (the published `tofu-server` digest).
    pub slot: String,
    /// The receipt document as found on disk (`{}` when absent/unreadable).
    pub receipt: Object,
    pub manifest: Object,
}

impl ReleaseTrust {
    pub fn verified(&self) -> bool {
        self.trust == Trust::Verified
    }

    pub fn state(&self) -> String {
        self.receipt.str_of("state").to_owned()
    }

    pub fn deploy_id(&self) -> String {
        self.receipt.str_of("deployId").to_owned()
    }

    fn short_slot(&self) -> String {
        self.slot.chars().take(12).collect()
    }

    /// Did this deploy publish a manager at all?
    pub fn publishes_manager(&self) -> bool {
        !self.receipt.str_of("managerSha256").is_empty()
    }

    /// The manager activation clause of a one-sentence verdict: empty when the
    /// deploy published no manager, otherwise what was measured.
    fn manager_clause(&self) -> String {
        if !self.publishes_manager() {
            return String::new();
        }
        let published: String = self
            .receipt
            .str_of("managerSha256")
            .chars()
            .take(12)
            .collect();
        let activation = self.receipt.str_of("managerActivation");
        if activation.is_empty() {
            return format!(", manager {published} activation 'unrecorded'");
        }
        let running: String = self
            .receipt
            .str_of("managerRunningSha256")
            .chars()
            .take(12)
            .collect();
        let pid = self.receipt.i64_of("managerRunningPid").unwrap_or(0);
        let pid_clause = if pid > 0 {
            format!(" pid {pid}")
        } else {
            String::new()
        };
        if activation == "active" {
            let pid_clause = if pid > 0 {
                format!(" as pid {pid}")
            } else {
                String::new()
            };
            return format!(", manager {published} executing{pid_clause}");
        }
        if running.is_empty() {
            format!(", manager {published} activation '{activation}'")
        } else {
            format!(
                ", manager {published} activation '{activation}' (running {running}{pid_clause})"
            )
        }
    }

    /// One sentence an operator or a log line can carry unchanged.
    pub fn summary(&self) -> String {
        match self.trust {
            Trust::Absent => {
                "no published release: data/releases/current does not resolve".to_owned()
            }
            Trust::Verified => format!(
                "release {} is VERIFIED (deploy {} finished {}, smoke ok: {}{})",
                self.short_slot(),
                if self.deploy_id().is_empty() {
                    "?".to_owned()
                } else {
                    self.deploy_id()
                },
                self.receipt.str_of("finishedAt"),
                self.receipt
                    .get("smoke")
                    .and_then(|smoke| smoke.get("detail"))
                    .and_then(Value::as_str)
                    .filter(|detail| !detail.is_empty())
                    .unwrap_or("ok"),
                self.manager_clause(),
            ),
            Trust::Unverified => format!(
                "release {} is LIVE BUT UNVERIFIED ({}): deploy {} last recorded state '{}' at {}, \
                 finishedAt={}, smoke={}{} — treat it as an unconfirmed publish, not a verified deploy",
                self.short_slot(),
                self.reason,
                if self.deploy_id().is_empty() {
                    "?".to_owned()
                } else {
                    self.deploy_id()
                },
                if self.state().is_empty() {
                    "none".to_owned()
                } else {
                    self.state()
                },
                if self.receipt.str_of("updatedAt").is_empty() {
                    "unknown".to_owned()
                } else {
                    self.receipt.str_of("updatedAt").to_owned()
                },
                if self.receipt.str_of("finishedAt").is_empty() {
                    "none".to_owned()
                } else {
                    self.receipt.str_of("finishedAt").to_owned()
                },
                match self.receipt.get("smoke") {
                    Some(Value::Object(_)) => json!({
                        "ran": self.receipt.obj_of("smoke").truthy("ran"),
                        "ok": self.receipt.obj_of("smoke").truthy("ok"),
                    })
                    .to_string(),
                    _ => "not-recorded".to_owned(),
                },
                self.manager_clause(),
            ),
        }
    }

    /// The warning the manager logs when it serves an unverified release.
    pub fn warning(&self) -> Option<String> {
        (!self.verified() && self.trust == Trust::Unverified).then(|| {
            format!(
                "{}; continuing on the live binary, but the deploy is not confirmed",
                self.summary()
            )
        })
    }

    /// The manager `/status` projection of this verdict.
    pub fn status_projection(&self) -> Value {
        let smoke = self.receipt.get("smoke").cloned().unwrap_or(Value::Null);
        let history = self
            .receipt
            .get("history")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        json!({
            "trust": self.trust.as_str(),
            "trusted": self.verified(),
            "reason": self.reason,
            "summary": self.summary(),
            "receiptPath": self.receipt_path().to_string_lossy(),
            "releaseDir": self.slot,
            "path": self.release_dir.to_string_lossy(),
            "state": self.state(),
            "deployId": self.deploy_id(),
            "sourceRevision": if self.receipt.str_of("sourceRevision").is_empty() {
                self.manifest.str_of("sourceRevision").to_owned()
            } else {
                self.receipt.str_of("sourceRevision").to_owned()
            },
            "serverSha256": self.receipt.str_of("serverSha256"),
            "managerSha256": self.receipt.str_of("managerSha256"),
            "managerRunningSha256": self.receipt.str_of("managerRunningSha256"),
            "managerRunningPid": self.receipt.i64_of("managerRunningPid").unwrap_or(0),
            "managerActive": self.receipt.get("managerActive").cloned().unwrap_or(Value::Null),
            "managerActivation": self.receipt.str_of("managerActivation"),
            "startedAt": self.receipt.str_of("startedAt"),
            "updatedAt": self.receipt.str_of("updatedAt"),
            "finishedAt": self.receipt.str_of("finishedAt"),
            "smoke": smoke,
            "history": history,
        })
    }

    fn receipt_path(&self) -> PathBuf {
        if self.release_dir.as_os_str().is_empty() {
            PathBuf::new()
        } else {
            self.release_dir.join(RECEIPT_FILE)
        }
    }
}

fn absent(reason: &str) -> ReleaseTrust {
    ReleaseTrust {
        trust: Trust::Absent,
        reason: reason.to_owned(),
        release_dir: PathBuf::new(),
        slot: String::new(),
        receipt: Object::new(),
        manifest: Object::new(),
    }
}

fn unverified(reason: String, mut trust: ReleaseTrust) -> ReleaseTrust {
    trust.trust = Trust::Unverified;
    trust.reason = reason;
    trust
}

fn read_json_object(path: &Path) -> Result<Object, String> {
    let bytes = fs::read(path).map_err(|error| error.to_string())?;
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err("receipt is not a JSON object".to_owned()),
    }
}

/// Resolve `current` inside one release root (`data/releases`).
fn current_slot(root: &Path) -> Option<PathBuf> {
    let link = root.join(CURRENT_LINK);
    let target = fs::read_link(&link)
        .map(|target| {
            if target.is_absolute() {
                target
            } else {
                root.join(target)
            }
        })
        .or_else(|_| fs::canonicalize(&link))
        .ok()?;
    target.is_dir().then_some(target)
}

/// Read the deploy receipt of the slot `data/releases/current` points at.
pub fn evaluate(project: &Path) -> ReleaseTrust {
    evaluate_root(&project.join(RELEASES_RELATIVE))
}

/// Read the deploy receipt of `current` inside an explicit release root.
pub fn evaluate_root(root: &Path) -> ReleaseTrust {
    let Some(release_dir) = current_slot(root) else {
        return absent(REASON_NO_CURRENT);
    };
    let slot = release_dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let manifest = read_object(&release_dir.join(MANIFEST_FILE));
    let mut trust = ReleaseTrust {
        trust: Trust::Unverified,
        reason: String::new(),
        release_dir: release_dir.clone(),
        slot,
        receipt: Object::new(),
        manifest,
    };
    let receipt_path = release_dir.join(RECEIPT_FILE);
    match read_json_object(&receipt_path) {
        Ok(document) => trust.receipt = document,
        Err(error) => {
            let reason = if is_missing(&receipt_path) {
                REASON_NO_RECEIPT.to_owned()
            } else {
                format!("{REASON_UNREADABLE}: {error}")
            };
            return unverified(reason, trust);
        }
    }

    let receipt = trust.receipt.clone();
    let field = |key: &str| {
        receipt
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    if field("schema") != SCHEMA && field("schema") != SCHEMA_V1 {
        return unverified(REASON_UNKNOWN_SCHEMA.to_owned(), trust);
    }
    let legacy_schema = field("schema") == SCHEMA_V1;
    let state = field("state");
    if state != STATE_VERIFIED {
        let reason = if state.is_empty() {
            "state-missing".to_owned()
        } else {
            format!("state-{state}")
        };
        trust.reason = reason.clone();
        return unverified(reason, trust);
    }
    let finished_at = field("finishedAt");
    if finished_at.is_empty() {
        return unverified(REASON_NO_FINISHED_AT.to_owned(), trust);
    }
    let smoke = receipt.get("smoke").cloned().unwrap_or(Value::Null);
    let smoke_object = match &smoke {
        Value::Object(map) => Some(map.clone()),
        _ => None,
    };
    let Some(smoke_object) = smoke_object else {
        return unverified(REASON_SMOKE_NOT_RUN.to_owned(), trust);
    };
    if !smoke_object.truthy("ran") {
        return unverified(REASON_SMOKE_NOT_RUN.to_owned(), trust);
    }
    if !smoke_object.truthy("ok") {
        return unverified(REASON_SMOKE_FAILED.to_owned(), trust);
    }
    let declared_slot = field("releaseSha256");
    if declared_slot != trust.slot {
        return unverified(REASON_SLOT_MISMATCH.to_owned(), trust);
    }
    let manifest_sha = trust.manifest.str_of("sha256").to_owned();
    if !manifest_sha.is_empty() && field("serverSha256") != manifest_sha {
        return unverified(REASON_MANIFEST_MISMATCH.to_owned(), trust);
    }
    let manifest_revision = trust.manifest.str_of("sourceRevision").to_owned();
    if !manifest_revision.is_empty() && field("sourceRevision") != manifest_revision {
        return unverified(REASON_REVISION_MISMATCH.to_owned(), trust);
    }
    // Publishing a manager is not activating it. A receipt whose published
    // manager is not the image the supervisor executes describes a manager
    // that is not reading receipts, not projecting `releaseVerification` and
    // not warning, so it cannot be reported as trusted.
    if trust.publishes_manager() {
        if legacy_schema {
            return unverified(REASON_MANAGER_UNRECORDED.to_owned(), trust);
        }
        if !manager_executing(&receipt) {
            return unverified(REASON_MANAGER_NOT_ACTIVE.to_owned(), trust);
        }
    }
    trust.trust = Trust::Verified;
    trust.reason.clear();
    trust
}

/// The measured activation must say `true` *and* the digest it recorded must
/// still name the published manager; either alone is a weaker claim than the
/// receipt is supposed to carry.
fn manager_executing(receipt: &Object) -> bool {
    let published = receipt.str_of("managerSha256");
    if published.is_empty() {
        return true;
    }
    if !receipt.truthy("managerActive") {
        return false;
    }
    let running = receipt.str_of("managerRunningSha256");
    running.is_empty() || running == published
}

fn is_missing(path: &Path) -> bool {
    matches!(fs::metadata(path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value as Json;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    const REVISION: &str = "7b0483e45e1430139f068b2117a44d79c2b6dc05";

    fn scratch(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "tofu-deploy-receipt-{label}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn script(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../scripts")
            .join(name)
    }

    fn make_exec(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).unwrap();
    }

    fn bash(arguments: &[String]) -> std::process::Output {
        let output = Command::new("bash").args(arguments).output().unwrap();
        output
    }

    fn bash_ok(arguments: &[String]) -> String {
        let output = bash(arguments);
        assert!(
            output.status.success(),
            "command failed: {:?}\nstdout: {}\nstderr: {}",
            arguments,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// The verdict `scripts/deploy_receipt.sh show` reports, as `(trust, reason)`.
    fn shell_verdict(project: &Path) -> (String, String) {
        let output = bash(&[
            script("deploy_receipt.sh").to_string_lossy().into_owned(),
            "show".into(),
            "--release-root".into(),
            project
                .join(RELEASES_RELATIVE)
                .to_string_lossy()
                .into_owned(),
            "--json".into(),
        ]);
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let document: Json = serde_json::from_str(stdout.trim()).unwrap_or_else(|error| {
            panic!(
                "deploy_receipt.sh show did not print a JSON verdict ({error}): {stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            )
        });
        (
            document["trust"].as_str().unwrap_or("").to_owned(),
            document["reason"].as_str().unwrap_or("").to_owned(),
        )
    }

    /// Publish one release through the real `scripts/release_server.sh` and
    /// stop exactly where a killed deploy stops: after the `current` flip,
    /// before any restart or smoke evidence exists.
    ///
    /// The fixture is a `--project` whose `scripts/` resolves to this
    /// checkout's scripts, exactly as a real deploy does (`$PROJECT/scripts`).
    fn publish_without_verification(root: &Path) -> PathBuf {
        let binary = root.join("build/tofu-server");
        make_exec(&binary, "#!/bin/sh\nexit 0\n");
        std::os::unix::fs::symlink(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts"),
            root.join("scripts"),
        )
        .unwrap();
        bash_ok(&[
            script("release_server.sh").to_string_lossy().into_owned(),
            binary.to_string_lossy().into_owned(),
            "--release-root".into(),
            root.join("data/releases").to_string_lossy().into_owned(),
            "--project".into(),
            root.to_string_lossy().into_owned(),
            "--source-revision".into(),
            REVISION.into(),
            "--no-restart".into(),
        ]);
        fs::read_link(root.join("data/releases/current")).unwrap()
    }

    #[test]
    fn a_deploy_killed_between_publish_and_verification_is_reported_unverified() {
        let root = scratch("killed");
        let published = publish_without_verification(&root);

        // The kill window itself: `current` already names the new slot, so the
        // supervisor bounce or manager recovery serves it without asking.
        assert_eq!(
            fs::canonicalize(root.join("data/releases/current")).unwrap(),
            fs::canonicalize(&published).unwrap()
        );
        assert!(
            published.join("manifest.json").is_file(),
            "the publish step must still record its manifest"
        );

        let trust = evaluate(&root);
        assert_eq!(trust.trust, Trust::Unverified);
        assert_eq!(trust.reason, "state-published");
        let summary = trust.summary();
        assert!(
            summary.contains("LIVE BUT UNVERIFIED"),
            "unverified summary must say so, got: {summary}"
        );
        // Publishing alone must never be reported as a verified deploy.
        assert!(!trust.warning().unwrap_or_default().is_empty());
        assert_eq!(
            shell_verdict(&root),
            ("unverified".to_owned(), "state-published".to_owned()),
            "the shell reporter and the Rust reader must agree on the killed deploy"
        );

        // The manager projects the verdict instead of trusting the slot.
        let projection = trust.status_projection();
        assert_eq!(projection["trust"], json!("unverified"));
        assert_eq!(projection["trusted"], json!(false));
        assert_eq!(projection["state"], json!("published"));
        assert_eq!(projection["sourceRevision"], json!(REVISION));
        assert_eq!(projection["smoke"]["ran"], json!(false));
        assert_eq!(projection["smoke"]["ok"], json!(false));
        assert!(projection["summary"]
            .as_str()
            .unwrap_or_default()
            .contains("LIVE BUT UNVERIFIED"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_deploy_killed_while_waiting_for_the_restarted_worker_is_reported_unverified() {
        let root = scratch("killed-restart");
        let published = publish_without_verification(&root);
        let release = root.join("data/releases").join(
            published
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
        );
        // The deploy reached the restart request and died waiting for the new
        // digest, which is where the 2026-12-12 deploy was killed.
        bash_ok(&[
            script("deploy_receipt.sh").to_string_lossy().into_owned(),
            "stage".into(),
            "--release-dir".into(),
            release.to_string_lossy().into_owned(),
            "--state".into(),
            STATE_RESTARTING.into(),
            "--detail".into(),
            "POST /restart issued".into(),
        ]);
        let trust = evaluate(&root);
        assert_eq!(trust.trust, Trust::Unverified);
        assert_eq!(trust.reason, "state-restarting");
        assert_eq!(shell_verdict(&root).1, "state-restarting");
        let history = trust.status_projection()["history"].clone();
        assert_eq!(
            history.as_array().map(Vec::len).unwrap_or(0),
            3,
            "the receipt must keep the publish trail an operator needs: {history}"
        );
        assert_eq!(history[0]["state"], json!(STATE_STARTED));
        assert_eq!(history[1]["state"], json!(STATE_PUBLISHED));
        assert_eq!(history[2]["state"], json!(STATE_RESTARTING));
        let _ = fs::remove_dir_all(&root);
    }

    fn free_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    }

    /// A supervisor that accepts `/restart` and a worker that reports a digest
    /// which never matches the release: the deploy therefore parks in
    /// `wait_for_binary` for 180s, which is the window a kill can land in.
    fn stalled_supervisor(
        root: &Path,
        supervisor_port: u16,
        server_port: u16,
    ) -> std::process::Child {
        let marker = root.join("stalled-supervisor.ready");
        let stub = root.join("stalled-supervisor.js");
        fs::write(
            &stub,
            r#"
const fs = require("node:fs");
const http = require("node:http");
const [supervisorPort, serverPort, marker] = process.argv.slice(2);
const supervisor = http.createServer((request, response) => {
  request.resume();
  request.on("end", () => {
    response.writeHead(202, { "content-type": "application/json" });
    response.end('{"status":"accepted"}');
  });
});
const server = http.createServer((request, response) => {
  response.writeHead(200, { "content-type": "application/json" });
  response.end(JSON.stringify({ codeFingerprint: { digest: "stale-digest" } }));
});
supervisor.listen(Number(supervisorPort), "127.0.0.1", () => {
  server.listen(Number(serverPort), "127.0.0.1", () => fs.writeFileSync(marker, "ready\n"));
});
"#,
        )
        .unwrap();
        let child = Command::new("node")
            .arg(&stub)
            .arg(supervisor_port.to_string())
            .arg(server_port.to_string())
            .arg(&marker)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        wait_until(
            || marker.is_file(),
            "stalled supervisor stub never became ready",
        );
        child
    }

    fn wait_until(mut condition: impl FnMut() -> bool, message: &str) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            if condition() {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("timed out: {message}");
    }

    fn receipt_state(release: &Path) -> String {
        crate::json::read_object(&release.join(RECEIPT_FILE))
            .str_of("state")
            .to_owned()
    }

    /// The 2026-12-12 incident, replayed: the deploy is SIGKILLed after
    /// `current` was flipped and after the restart was requested, while it is
    /// still waiting for the new digest and the smoke gate. Nothing ever writes
    /// `DEPLOY_EXIT`, so the receipt is the only durable evidence left.
    #[test]
    fn a_deploy_sigkilled_before_verification_leaves_a_live_but_unverified_release() {
        let root = scratch("sigkill");
        let binary = root.join("build/tofu-server");
        make_exec(&binary, "#!/bin/sh\nexit 0\n");
        std::os::unix::fs::symlink(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts"),
            root.join("scripts"),
        )
        .unwrap();
        let (supervisor_port, server_port) = (free_port(), free_port());
        let mut supervisor = stalled_supervisor(&root, supervisor_port, server_port);

        let mut deploy = Command::new("bash")
            .arg(script("release_server.sh"))
            .arg(&binary)
            .args([
                "--release-root".to_owned(),
                root.join("data/releases").to_string_lossy().into_owned(),
                "--project".to_owned(),
                root.to_string_lossy().into_owned(),
                "--source-revision".to_owned(),
                REVISION.to_owned(),
                "--supervisor".to_owned(),
                format!("http://127.0.0.1:{supervisor_port}"),
                "--server".to_owned(),
                format!("http://127.0.0.1:{server_port}"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();

        let current = root.join("data/releases/current");
        wait_until(
            || current.exists(),
            "release_server.sh never flipped data/releases/current",
        );
        let release = fs::canonicalize(&current).unwrap();
        wait_until(
            || receipt_state(&release) == STATE_RESTARTING,
            "release_server.sh never recorded the restart request in the receipt",
        );
        deploy.kill().unwrap();
        deploy.wait().unwrap();
        supervisor.kill().ok();
        supervisor.wait().ok();

        // The release is live: the flip happened and nothing undid it.
        assert_eq!(fs::canonicalize(&current).unwrap(), release);
        assert!(release.join("tofu-server").is_file());

        // ...and it is not verified, and cannot be read as verified.
        let trust = evaluate(&root);
        assert_eq!(
            trust.trust,
            Trust::Unverified,
            "a deploy killed before its smoke gate must not read as verified: {:?}",
            trust.summary()
        );
        assert_eq!(trust.reason, "state-restarting");
        assert_eq!(shell_verdict(&root).1, "state-restarting");
        let projection = trust.status_projection();
        assert_eq!(projection["trusted"], json!(false));
        assert_eq!(projection["smoke"]["ok"], json!(false));
        assert!(projection["summary"]
            .as_str()
            .unwrap_or_default()
            .contains("LIVE BUT UNVERIFIED"));

        // The only thing that turns it into a verified release is the
        // verification step itself.
        bash_ok(&[
            script("deploy_receipt.sh").to_string_lossy().into_owned(),
            "confirm".into(),
            "--release-dir".into(),
            release.to_string_lossy().into_owned(),
            "--live-digest".into(),
            release
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            "--detail".into(),
            "smoke gate passed after the interrupted deploy".into(),
        ]);
        let confirmed = evaluate(&root);
        assert_eq!(
            confirmed.trust,
            Trust::Verified,
            "{:?}",
            confirmed.summary()
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_confirmed_receipt_makes_the_same_slot_verified() {
        let root = scratch("confirmed");
        let published = publish_without_verification(&root);
        assert_eq!(evaluate(&root).trust, Trust::Unverified);

        bash_ok(&[
            script("deploy_receipt.sh").to_string_lossy().into_owned(),
            "confirm".into(),
            "--release-dir".into(),
            published.to_string_lossy().into_owned(),
            "--deploy-detail".into(),
            "smoke_server.sh 12/12".into(),
        ]);

        let trust = evaluate(&root);
        assert_eq!(trust.trust, Trust::Verified, "reason: {}", trust.reason);
        assert!(trust.reason.is_empty());
        assert_eq!(trust.state(), STATE_VERIFIED);
        assert!(trust.warning().is_none());
        let projection = trust.status_projection();
        assert_eq!(projection["trusted"], json!(true));
        assert_eq!(projection["smoke"]["ran"], json!(true));
        assert_eq!(projection["smoke"]["ok"], json!(true));
        assert!(projection["finishedAt"].as_str().unwrap_or_default().len() >= 19);
        assert_eq!(shell_verdict(&root), ("verified".to_owned(), String::new()));
        assert!(trust.summary().contains("VERIFIED"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_receipt_that_names_another_slot_or_a_failed_smoke_is_rejected() {
        let root = scratch("forged");
        let published = publish_without_verification(&root);
        bash_ok(&[
            script("deploy_receipt.sh").to_string_lossy().into_owned(),
            "confirm".into(),
            "--release-dir".into(),
            published.to_string_lossy().into_owned(),
        ]);
        assert_eq!(evaluate(&root).trust, Trust::Verified);

        let receipt_path = published.join(RECEIPT_FILE);
        let original: Json = serde_json::from_slice(&fs::read(&receipt_path).unwrap()).unwrap();

        let mut other_slot = original.clone();
        other_slot["releaseSha256"] = json!("0".repeat(64));
        fs::write(&receipt_path, serde_json::to_vec(&other_slot).unwrap()).unwrap();
        assert_eq!(evaluate(&root).reason, REASON_SLOT_MISMATCH);

        let mut failed_smoke = original.clone();
        failed_smoke["smoke"]["ok"] = json!(false);
        fs::write(&receipt_path, serde_json::to_vec(&failed_smoke).unwrap()).unwrap();
        assert_eq!(evaluate(&root).reason, REASON_SMOKE_FAILED);

        let mut wrong_revision = original.clone();
        wrong_revision["sourceRevision"] = json!("0".repeat(40));
        fs::write(&receipt_path, serde_json::to_vec(&wrong_revision).unwrap()).unwrap();
        assert_eq!(evaluate(&root).reason, REASON_REVISION_MISMATCH);

        // A truncated receipt (a writer that died without an atomic rename)
        // must read as unverified, never as verified.
        fs::write(&receipt_path, b"{\"schema\":\"tofu.deploy-receipt/v1\",").unwrap();
        let truncated = evaluate(&root);
        assert_eq!(truncated.trust, Trust::Unverified);
        assert!(truncated.reason.starts_with(REASON_UNREADABLE));
        assert_eq!(shell_verdict(&root).0, "unverified");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_slot_published_before_receipts_existed_is_not_silently_trusted() {
        let root = scratch("legacy");
        let slot = root.join("data/releases").join("7".repeat(64));
        make_exec(&slot.join("tofu-server"), "#!/bin/sh\nexit 0\n");
        fs::write(
            slot.join(MANIFEST_FILE),
            format!(
                "{{\"sourceRevision\":\"{REVISION}\",\"sha256\":\"{}\"}}",
                "7".repeat(64)
            ),
        )
        .unwrap();
        fs::create_dir_all(root.join("data/releases")).unwrap();
        std::os::unix::fs::symlink(&slot, root.join("data/releases/current")).unwrap();

        let trust = evaluate(&root);
        assert_eq!(trust.trust, Trust::Unverified);
        assert_eq!(trust.reason, REASON_NO_RECEIPT);
        assert_eq!(
            shell_verdict(&root),
            ("unverified".to_owned(), REASON_NO_RECEIPT.to_owned())
        );
        // The manifest alone is not verification: the projection says so.
        assert_eq!(trust.status_projection()["trusted"], json!(false));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_unpublished_project_reports_absent_rather_than_unverified() {
        let root = scratch("absent");
        let trust = evaluate(&root);
        assert_eq!(trust.trust, Trust::Absent);
        assert_eq!(trust.reason, REASON_NO_CURRENT);
        assert_eq!(
            shell_verdict(&root),
            ("absent".to_owned(), REASON_NO_CURRENT.to_owned())
        );
        let _ = fs::remove_dir_all(&root);
    }

    fn sha256_of(path: &Path) -> String {
        let output = Command::new("sha256sum").arg(path).output().unwrap();
        assert!(output.status.success(), "sha256sum {}", path.display());
        String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_owned()
    }

    /// A stand-in manager image that is a real ELF executable: the measurement
    /// reads `/proc/<pid>/exe`, and for a shebang script that is the
    /// interpreter, which would not model a real manager at all.
    fn manager_image(path: &Path, variant: &str) {
        let source = ["/bin/sleep", "/usr/bin/sleep"]
            .iter()
            .map(Path::new)
            .find(|candidate| candidate.is_file())
            .expect("a sleep binary to build a stub manager image from");
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::copy(source, path).unwrap();
        if !variant.is_empty() {
            let mut bytes = fs::read(path).unwrap();
            bytes.extend_from_slice(variant.as_bytes());
            fs::write(path, bytes).unwrap();
        }
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).unwrap();
    }

    /// Run a stub manager image and wait until the kernel reports its image.
    fn spawn_manager(image: &Path) -> std::process::Child {
        let child = Command::new(image)
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut child = child;
        while Instant::now() < deadline {
            if fs::read_link(format!("/proc/{}/exe", child.id())).is_ok() {
                return child;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();
        panic!(
            "stub manager {} never exposed /proc/<pid>/exe",
            image.display()
        );
    }

    /// One recorded measurement of a running stub manager, as the deploy sees
    /// it: the real prover, a real process, no live supervisor.
    fn measure_manager(published: &Path, pid: u32) -> Json {
        let output = bash(&[
            script("manager_activation.sh")
                .to_string_lossy()
                .into_owned(),
            "measure".into(),
            "--published".into(),
            published.to_string_lossy().into_owned(),
            "--pid".into(),
            pid.to_string(),
            "--json".into(),
        ]);
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        serde_json::from_str(stdout.trim()).unwrap_or_else(|error| {
            panic!(
                "manager_activation.sh measure did not print a JSON verdict ({error}): \
                 {stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            )
        })
    }

    /// The live incident class: a deploy publishes a manager and its receipt
    /// says verified, while the process that reads receipts, projects
    /// `releaseVerification` and warns is a different image. The gate is
    /// executable identity, measured against a real running process, and no
    /// live server is involved.
    #[test]
    fn a_published_manager_that_is_not_executing_blocks_verification() {
        let root = scratch("manager-activation");
        let published = publish_without_verification(&root);
        let published_manager = root.join("data/releases/manager-current/tofu-manager");
        manager_image(&published_manager, "");
        let stale_manager = root.join("build/tofu-manager");
        manager_image(&stale_manager, "# previous manager build\n");
        let published_sha = sha256_of(&published_manager);
        let stale_sha = sha256_of(&stale_manager);
        assert_ne!(published_sha, stale_sha, "the two stub images must differ");

        bash_ok(&[
            script("deploy_receipt.sh").to_string_lossy().into_owned(),
            "begin".into(),
            "--release-dir".into(),
            published.to_string_lossy().into_owned(),
            "--manager-sha".into(),
            published_sha.clone(),
            "--revision".into(),
            REVISION.into(),
        ]);
        bash_ok(&[
            script("deploy_receipt.sh").to_string_lossy().into_owned(),
            "stage".into(),
            "--release-dir".into(),
            published.to_string_lossy().into_owned(),
            "--state".into(),
            STATE_PUBLISHED.into(),
        ]);

        // Before the deploy measures anything, a published manager is pending —
        // not an assurance.
        let pending = evaluate(&root);
        assert_eq!(pending.receipt.str_of("managerActivation"), "pending");
        assert_eq!(pending.trust, Trust::Unverified);

        // A process executing the PREVIOUS manager image is what the deploy
        // must catch. Its argv[0] is its own path here; after a `/reload`
        // re-exec it would still name the old slot while the new image runs,
        // which is exactly why the verdict is not taken from argv.
        let mut stale_child = spawn_manager(&stale_manager);
        let verdict = measure_manager(&published_manager, stale_child.id());
        assert_eq!(verdict["active"], json!(false), "{verdict}");
        assert_eq!(verdict["reason"], json!("stale"), "{verdict}");
        assert_eq!(verdict["runningSha256"], json!(stale_sha.clone()));
        assert_eq!(verdict["evidence"], json!("proc-exe"));

        let recorded = bash(&[
            script("deploy_receipt.sh").to_string_lossy().into_owned(),
            "manager".into(),
            "--release-dir".into(),
            published.to_string_lossy().into_owned(),
            "--published-sha".into(),
            published_sha.clone(),
            "--running-sha".into(),
            stale_sha.clone(),
            "--running-pid".into(),
            stale_child.id().to_string(),
            "--evidence".into(),
            "proc-exe".into(),
            "--activation".into(),
            "stale".into(),
        ]);
        assert_eq!(
            recorded.status.code(),
            Some(3),
            "recording a stale manager must report the stale verdict: {}",
            String::from_utf8_lossy(&recorded.stderr)
        );

        // The writer refuses to certify the slot, and both readers agree.
        let refused = bash(&[
            script("deploy_receipt.sh").to_string_lossy().into_owned(),
            "confirm".into(),
            "--release-dir".into(),
            published.to_string_lossy().into_owned(),
        ]);
        assert_eq!(
            refused.status.code(),
            Some(5),
            "confirm must refuse a receipt whose published manager is not executing: {}",
            String::from_utf8_lossy(&refused.stderr)
        );
        let stale_trust = evaluate(&root);
        // The state gate is unaffected: `published` is already unverified. What
        // matters is that the receipt now carries the measurement, so the
        // manager clause says 'stale' instead of implying activation.
        assert_eq!(stale_trust.trust, Trust::Unverified);
        assert_eq!(stale_trust.state(), STATE_PUBLISHED);
        assert_eq!(
            stale_trust.status_projection()["managerActive"],
            json!(false)
        );
        assert_eq!(
            stale_trust.status_projection()["managerRunningSha256"],
            json!(stale_sha.clone())
        );
        assert!(stale_trust.summary().contains("activation 'stale'"));
        assert_eq!(
            shell_verdict(&root),
            ("unverified".to_owned(), format!("state-{STATE_PUBLISHED}"))
        );

        // The incident shape itself: the receipt reached `verified` (a previous
        // deploy confirmed it) while the executing manager is another build.
        // Both readers must refuse the `verified` claim; the old reader trusted
        // the state alone.
        let mut forged: Json =
            serde_json::from_slice(&fs::read(published.join(RECEIPT_FILE)).unwrap()).unwrap();
        forged["state"] = json!(STATE_VERIFIED);
        forged["finishedAt"] = json!("2026-12-12T17:17:49+0800");
        forged["smoke"] = json!({"ran": true, "ok": true, "detail": "smoke_server.sh 12/12"});
        fs::write(
            published.join(RECEIPT_FILE),
            serde_json::to_vec(&forged).unwrap(),
        )
        .unwrap();
        let stale_verified = evaluate(&root);
        assert_eq!(stale_verified.trust, Trust::Unverified);
        assert_eq!(stale_verified.reason, REASON_MANAGER_NOT_ACTIVE);
        assert_eq!(
            shell_verdict(&root),
            (
                "unverified".to_owned(),
                REASON_MANAGER_NOT_ACTIVE.to_owned()
            )
        );
        assert_eq!(
            stale_verified.status_projection()["managerActive"],
            json!(false)
        );
        // The manager surfaces the same verdict an operator reads.
        assert!(stale_verified
            .warning()
            .unwrap_or_default()
            .contains("UNVERIFIED"));
        // ... and a confirmation cannot be added on top of it.
        let refused_again = bash(&[
            script("deploy_receipt.sh").to_string_lossy().into_owned(),
            "confirm".into(),
            "--release-dir".into(),
            published.to_string_lossy().into_owned(),
        ]);
        assert_eq!(refused_again.status.code(), Some(5));

        // Executing the published image is what makes the slot verifiable.
        stale_child.kill().unwrap();
        stale_child.wait().unwrap();
        let mut live_child = spawn_manager(&published_manager);
        let live = measure_manager(&published_manager, live_child.id());
        assert_eq!(live["active"], json!(true), "{live}");
        assert_eq!(live["evidence"], json!("proc-exe"));
        bash_ok(&[
            script("deploy_receipt.sh").to_string_lossy().into_owned(),
            "manager".into(),
            "--release-dir".into(),
            published.to_string_lossy().into_owned(),
            "--published-sha".into(),
            published_sha.clone(),
            "--running-sha".into(),
            published_sha.clone(),
            "--running-pid".into(),
            live_child.id().to_string(),
            "--evidence".into(),
            "proc-exe".into(),
        ]);
        bash_ok(&[
            script("deploy_receipt.sh").to_string_lossy().into_owned(),
            "confirm".into(),
            "--release-dir".into(),
            published.to_string_lossy().into_owned(),
        ]);
        let verified = evaluate(&root);
        assert_eq!(verified.trust, Trust::Verified, "{}", verified.summary());
        assert_eq!(shell_verdict(&root), ("verified".to_owned(), String::new()));
        assert_eq!(verified.status_projection()["managerActive"], json!(true));
        assert!(verified.summary().contains("executing as pid"));
        live_child.kill().unwrap();
        live_child.wait().unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    /// A `v1` receipt that published a manager cannot be verified: that schema
    /// never recorded which image the supervisor was executing.
    #[test]
    fn a_legacy_receipt_that_published_a_manager_is_not_verified() {
        let root = scratch("manager-legacy");
        let slot_name = "8".repeat(64);
        let slot = root.join(RELEASES_RELATIVE).join(&slot_name);
        make_exec(&slot.join("tofu-server"), "#!/bin/sh\nexit 0\n");
        fs::write(
            slot.join(MANIFEST_FILE),
            format!("{{\"sha256\":\"{slot_name}\",\"sourceRevision\":\"{REVISION}\"}}"),
        )
        .unwrap();
        fs::create_dir_all(root.join(RELEASES_RELATIVE)).unwrap();
        std::os::unix::fs::symlink(&slot, root.join("data/releases").join(CURRENT_LINK)).unwrap();
        let receipt = json!({
            "schema": SCHEMA_V1,
            "state": STATE_VERIFIED,
            "releaseSha256": slot_name,
            "serverSha256": slot_name,
            "managerSha256": "9".repeat(64),
            "sourceRevision": REVISION,
            "finishedAt": "2026-12-12T17:17:49+0800",
            "smoke": { "ran": true, "ok": true },
        });
        fs::write(
            slot.join(RECEIPT_FILE),
            serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();

        let trust = evaluate(&root);
        assert_eq!(trust.trust, Trust::Unverified);
        assert_eq!(trust.reason, REASON_MANAGER_UNRECORDED);
        assert_eq!(
            shell_verdict(&root),
            (
                "unverified".to_owned(),
                REASON_MANAGER_UNRECORDED.to_owned()
            )
        );
        assert!(trust.summary().contains("activation 'unrecorded'"));

        // A v1 receipt that published no manager keeps its historical verdict:
        // those deploys only ever published a server.
        let mut no_manager = receipt.clone();
        no_manager["managerSha256"] = json!("");
        fs::write(
            slot.join(RECEIPT_FILE),
            serde_json::to_vec(&no_manager).unwrap(),
        )
        .unwrap();
        assert_eq!(evaluate(&root).trust, Trust::Verified);
        assert_eq!(shell_verdict(&root).0, "verified");
        let _ = fs::remove_dir_all(&root);
    }
}
