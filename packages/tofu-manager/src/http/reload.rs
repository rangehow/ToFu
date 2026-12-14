use crate::fingerprint::{self};
use crate::json::Object;
use crate::reload_request::{ReloadRecord, ReloadRequester};
use crate::slog;
use crate::timing::now;
use serde_json::{json, Value};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use super::config::realpath;
use super::quiescence_probe::audit_log;
use super::Server;

pub(super) struct PendingReload {
    pub(super) request: Object,
    /// Who asked for this re-exec, what it will exec and what it replaces.
    /// Journaled before the exec, so the image this reload creates can name it.
    pub(super) record: ReloadRecord,
    pub(super) image: std::fs::File,
}

impl PendingReload {
    pub(super) fn executable(&self) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.image.as_raw_fd()))
    }
}

impl Server {
    pub fn reload_request(&self) -> Option<Object> {
        self.reload_request
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|reload| reload.request.clone())
    }

    pub fn pending_exec(&self) -> Option<(Object, PathBuf)> {
        self.reload_request
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|reload| (reload.request.clone(), reload.executable()))
    }

    /// Who asked for the re-exec this process is about to perform, if any.
    ///
    /// The re-exec's own log line uses this: a line that says
    /// "Re-executing Supervisor for generation X" while leaving out who asked
    /// is the defect this exists to remove.
    pub fn pending_reload_record(&self) -> Option<ReloadRecord> {
        self.reload_request
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|reload| reload.record.clone())
    }

    /// What this manager will and will not re-exec, the last refusal, and the
    /// last LIVE reload with the requester that names it.
    ///
    /// Carried on `/health` (and `/status`) because a refusal that exists only
    /// in a 409 body is invisible to every prover that asks the manager what it
    /// is: the operator sees "the deploy did not change the serving image", not
    /// "the ladder refused a generation that only a debug build had compiled".
    ///
    /// The same rule governs a reload that was ACCEPTED: on 2026-12-13 22:16:03
    /// pid 3683 re-exec'd onto a release image written 25.8s earlier and
    /// `/health` answered `lastRefusal: null`, because that reload was never
    /// this process's refusal and the record of who asked died with the exec.
    /// `lastRequest` (see [`crate::reload_request`]) is read from the journal the
    /// re-exec'd image inherits, so this process can name the reload that
    /// created it.
    pub fn reload_report(&self) -> Value {
        let refusal = self
            .reload_refusal
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let attribution = {
            let journal = self
                .reload_journal
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            crate::reload_request::request_attribution(&journal)
        };
        json!({
            "devHost": self.reload_policy.serving_dev_host,
            "allowDevReload": self.reload_policy.allow_dev_reload,
            "optIn": DEV_RELOAD_OPT_IN_ENV,
            "devCandidateSelectable": self.reload_policy.may_select_dev(),
            "lastRefusal": refusal.as_ref().map(|(refusal, _)| refusal.to_json()),
            "refusedAt": refusal.as_ref().map(|(_, at)| *at),
            // `lastRequest` is `null` only when no reload has ever been recorded
            // here; a reload nobody named is present with `requestedBy: unknown`.
            "lastRequest": attribution.get("lastRequest").cloned().unwrap_or(Value::Null),
            "requesters": attribution.get("requesters").cloned().unwrap_or(Value::Null),
            "journal": attribution.get("journal").cloned().unwrap_or(Value::Null),
        })
    }

    /// The image a reload of THIS process may re-exec, or the named refusal.
    ///
    /// The dev-host gate is the manager's own: [`ReloadPolicy::from_environment`]
    /// reads this process's image (`/proc/self/exe`, measured once) and the
    /// `TOFU_ALLOW_DEV_RELOAD` opt-in. Tests substitute the field, never the
    /// environment, so no decision here depends on which binary is running.
    pub(super) fn reload_selection(&self, expected_fingerprint: Option<&str>) -> ReloadSelection {
        select_reload_candidate(
            &self.config.source_root,
            expected_fingerprint,
            Some(&self.executable),
            self.reload_policy,
        )
    }

    pub(super) fn reload(&self, project: &str, body: &Object, source: &str) -> (u16, Value) {
        let expected = body
            .get("expectedFingerprint")
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| v.to_string())
            })
            .unwrap_or_default();
        let expected = expected.trim().to_owned();
        let disk = match fingerprint::checkout_source_fingerprint(&self.config.source_root) {
            Ok(disk) => disk,
            Err(error) => {
                return (
                    409,
                    json!({"ok":false,"message":format!("Cannot fingerprint native manager source: {error}")}),
                )
            }
        };
        if expected.len() != 64
            || !expected.bytes().all(|byte| byte.is_ascii_hexdigit())
            || disk.as_ref().is_some_and(|disk| disk != &expected)
        {
            return (
                409,
                json!({"ok": false, "message": "Supervisor reload fingerprint does not match native source.",
                       "expectedFingerprint": expected, "diskFingerprint": disk}),
            );
        }
        let candidate_path = match self.reload_selection(Some(&expected)) {
            ReloadSelection::Selected(path) => path,
            // A refusal is a NAMED answer, never a quiet fallback to whatever
            // image happens to sit first on the ladder. This is the one fact
            // that turned a release unit into a dev host on 2026-12-13: the
            // requested generation was only compiled into `target/debug`, the
            // ladder fell through to it, and nothing in the reply said so.
            ReloadSelection::Refused(refusal) => {
                // One refusal is not a refusal: the requested generation is the
                // one THIS process already executes, and the file at our own
                // path still holds the bytes we execute. Nothing can be re-exec'd
                // and nothing needs to be. Asked only AFTER the ladder (so a
                // freshly published candidate that reports the same generation
                // is still adopted above) and keyed on the bytes (so a rebuilt
                // image that only claims the generation is not mistaken for a
                // no-op).
                if refusal.generation == self.source_fingerprint
                    && crate::certification::sha256_file(&self.executable)
                        .ok()
                        .as_deref()
                        == Some(self.binary_sha256.as_str())
                {
                    return (
                        200,
                        json!({"ok": true, "reloading": false,
                               "sourceFingerprint": expected,
                               "binarySha256": self.binary_sha256}),
                    );
                }
                *self
                    .reload_refusal
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some((refusal.clone(), now()));
                audit_log("supervisor_reload_refused", refusal.to_json());
                slog!(Warning, "{}", refusal.reason);
                return (
                    409,
                    json!({
                        "ok": false, "reloading": false,
                        "expectedFingerprint": expected,
                        "message": refusal.reason,
                        "refusal": refusal.to_json(),
                    }),
                );
            }
        };
        let Ok(image) = std::fs::File::open(&candidate_path) else {
            return (
                409,
                json!({"ok": false, "message": "Could not open the installed lifecycle manager executable."}),
            );
        };
        let pinned = PathBuf::from(format!("/proc/self/fd/{}", image.as_raw_fd()));
        let Ok(candidate_sha256) = crate::certification::sha256_file(&pinned) else {
            return (
                409,
                json!({"ok": false, "message": "Could not read the installed lifecycle manager executable."}),
            );
        };
        if expected == self.source_fingerprint && candidate_sha256 == self.binary_sha256 {
            return (
                200,
                json!({"ok": true, "reloading": false, "sourceFingerprint": expected,
                       "binarySha256": candidate_sha256}),
            );
        }
        let candidate_source = std::process::Command::new(&candidate_path)
            .arg("source-fingerprint")
            .output()
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| String::from_utf8(output.stdout).ok());
        if candidate_source.as_deref().map(str::trim) != Some(expected.as_str())
            || crate::certification::sha256_file(&candidate_path)
                .ok()
                .as_deref()
                != Some(candidate_sha256.as_str())
            || crate::certification::sha256_file(&pinned).ok().as_deref()
                != Some(candidate_sha256.as_str())
        {
            return (
                409,
                json!({
                    "ok":false,"message":"The installed manager must be built from the expected native source before reloading.",
                    "expectedFingerprint":expected,
                }),
            );
        }
        let mut pending = self
            .reload_request
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if pending.is_some() {
            return (
                409,
                json!({"ok": false, "reloading": false, "sourceFingerprint": expected, "message": "Supervisor reload is already in progress."}),
            );
        }
        // WHO asked, in a closed set. `source` stays as the caller's own
        // provenance text but never decides attribution: on 2026-12-13 the only
        // attribution a re-exec left behind was a free-text `source`, and after
        // the exec even that was gone. A request that names nothing in the set
        // is recorded as `unknown` — present, not absent.
        let requested_by = ReloadRequester::parse(body.get("requestedBy").and_then(Value::as_str));
        let accepted_at = now();
        let request_id = body
            .get("requestId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| ReloadRecord::mint_request_id(requested_by, accepted_at));
        let candidate_mtime_ms = std::fs::metadata(&candidate_path)
            .ok()
            .and_then(|metadata| metadata.modified().ok())
            .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|since_epoch| since_epoch.as_millis() as i64);
        let record = ReloadRecord {
            request_id: request_id.clone(),
            requested_by,
            candidate: candidate_path.to_string_lossy().into_owned(),
            candidate_sha256: candidate_sha256.clone(),
            candidate_mtime_ms,
            // How old the bytes being promoted were when somebody asked: the
            // measurement that makes "a build promoted bytes 26s after writing
            // them" checkable instead of deniable.
            candidate_age_s: candidate_mtime_ms
                .map(|millis| (accepted_at - (millis as f64) / 1000.0).max(0.0)),
            prev_path: self.executable.to_string_lossy().into_owned(),
            prev_sha256: self.binary_sha256.clone(),
            source: source.to_owned(),
            at: accepted_at,
        };
        // Journal BEFORE the exec: the image this reload creates reads this file
        // at startup, so `/health` can name the reload that created it even
        // though `/reload` re-execs in place and in-memory state cannot survive.
        //
        // Not a gate: a journal write that fails must not make a reload silent,
        // and must not block one either. The record is kept in memory for the
        // window between here and the exec, and the log line below says out loud
        // that the durable half is missing.
        {
            let mut journal = self
                .reload_journal
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Err(error) = journal.record(record.clone()) {
                slog!(
                    Warning,
                    "live reload attribution could not be journaled ({error}); it survives only until this process re-execs"
                );
            }
        }
        let request = json!({"projectPath": realpath(project), "expectedFingerprint": expected,
            "binarySha256": candidate_sha256, "source": source,
            "requestedBy": requested_by.as_str(), "requestId": request_id,
            "requestedAt": accepted_at});
        audit_log("supervisor_reload_requested", record.to_json());
        if requested_by == ReloadRequester::Unknown {
            slog!(
                Warning,
                "live reload requested with no requester in the closed set ({}): requestId={request_id} source={source:?} replaces {} with {}; attribution reads `unknown` because the caller named nothing",
                ReloadRequester::ALL
                    .iter()
                    .map(|requester| requester.as_str())
                    .collect::<Vec<_>>()
                    .join("|"),
                record.prev_path,
                record.candidate
            );
        }
        *pending = Some(PendingReload {
            request: request.as_object().unwrap().clone(),
            record,
            image,
        });
        drop(pending);
        // The accept loop exits after this response flushes; main re-execs.
        self.request_shutdown();
        (
            202,
            json!({"ok": true, "reloading": true, "sourceFingerprint": expected,
                   "binarySha256": candidate_sha256,
                   "requestedBy": requested_by.as_str(), "requestId": request_id}),
        )
    }
}

/// Candidate `tofu-manager` executables on disk for `source_root`, in
/// precedence order: explicit `TOFU_MANAGER_BINARY`, published release
/// `data/releases/manager-current/tofu-manager`, workspace release build
/// `target/release/tofu-manager`, and debug build `target/debug/tofu-manager`.
///
/// This is what EXISTS on the disk, not what may be selected: the debug rung is
/// listed (so a refusal can name it) but [`select_reload_candidate`] is the only
/// function that decides, and it never returns a `target/debug` image to a
/// serving release host.
pub fn manager_reload_candidates(source_root: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let mut push_unique = |path: PathBuf| {
        if crate::server_binary::is_executable_file(&path) && !candidates.contains(&path) {
            candidates.push(path);
        }
    };
    if let Ok(explicit) = std::env::var("TOFU_MANAGER_BINARY") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            push_unique(PathBuf::from(trimmed));
        }
    }
    push_unique(source_root.join("data/releases/manager-current/tofu-manager"));
    push_unique(source_root.join("target/release/tofu-manager"));
    push_unique(source_root.join("target/debug/tofu-manager"));
    candidates
}

/// The explicit opt-in that lets a DEV HOST re-exec a `target/debug` image.
///
/// Unset — the only state a unit file, a deploy script or a shell inherits by
/// accident — refuses every `target/debug` candidate. A serving manager that is
/// not itself a dev host refuses them even with this variable set.
pub const DEV_RELOAD_OPT_IN_ENV: &str = "TOFU_ALLOW_DEV_RELOAD";

/// A rejected candidate's reason, as `/health` carries it.
pub const REFUSED_DEV_WITHOUT_OPT_IN: &str = "debug-build-without-opt-in";
pub const REFUSED_DEV_ON_SERVING_HOST: &str = "debug-build-never-serves-a-release-host";

/// Whether `candidate` is a workspace debug build (`target/debug/…`).
///
/// Decided by the path's STRUCTURE ([`crate::self_image::classify_path`]), so a
/// debug image copied to another name is still a debug image, and a candidate
/// under `target/debug/deps/` counts too.
pub fn is_dev_candidate(candidate: &Path) -> bool {
    crate::self_image::classify_path(&candidate.to_string_lossy())
        == crate::self_image::PATH_CLASS_WORKSPACE_DEBUG
}

/// Who is asking for a reload, and whether the operator opted in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReloadPolicy {
    /// The SERVING process is a dev host: a debug build, or an image mapped out
    /// of `target/debug/`. Measured by the process itself.
    pub serving_dev_host: bool,
    /// `TOFU_ALLOW_DEV_RELOAD` is set to a truthy value.
    pub allow_dev_reload: bool,
}

impl ReloadPolicy {
    /// The policy of the process asking: its own image, and the opt-in variable.
    pub fn from_environment() -> Self {
        Self::new(
            crate::self_image::SelfImage::current(),
            std::env::var(DEV_RELOAD_OPT_IN_ENV).ok().as_deref(),
        )
    }

    /// `opt_in` is the variable's raw value, or `None` when it is not set.
    pub fn new(image: &crate::self_image::SelfImage, opt_in: Option<&str>) -> Self {
        Self {
            serving_dev_host: image.is_debug()
                || image.path_class == crate::self_image::PATH_CLASS_WORKSPACE_DEBUG,
            allow_dev_reload: matches!(
                opt_in
                    .map(|value| value.trim().to_ascii_lowercase())
                    .as_deref(),
                Some("1" | "true" | "yes" | "on")
            ),
        }
    }

    /// A debug image may be re-exec'd only when BOTH hold: this process already
    /// is a dev host, and the operator asked for dev reloads explicitly. Neither
    /// alone is enough, so an unset variable is safe.
    pub fn may_select_dev(&self) -> bool {
        self.serving_dev_host && self.allow_dev_reload
    }
}

/// A candidate that was on disk but not selectable, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RejectedCandidate {
    pub path: String,
    pub why: &'static str,
}

impl RejectedCandidate {
    pub fn to_json(&self) -> Value {
        json!({"path": self.path, "why": self.why})
    }
}

/// The named refusal a reload answers with when no candidate may serve.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReloadRefusal {
    /// The whole sentence, always starting `reload-refused: `. This is the
    /// name a log line, a `/health` reply and a `tofu ctl` error carry.
    pub reason: String,
    /// The source generation whose image was asked for.
    pub generation: String,
    /// Candidates the dev-host gate refused, with the reason each was refused.
    pub rejected: Vec<RejectedCandidate>,
}

impl ReloadRefusal {
    pub fn to_json(&self) -> Value {
        json!({
            "reason": self.reason,
            "generation": self.generation,
            "rejected": self.rejected.iter().map(RejectedCandidate::to_json).collect::<Vec<_>>(),
        })
    }
}

/// The outcome of asking the reload ladder for an image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReloadSelection {
    Selected(PathBuf),
    Refused(ReloadRefusal),
}

impl ReloadSelection {
    pub fn selected(&self) -> Option<&Path> {
        match self {
            ReloadSelection::Selected(path) => Some(path),
            ReloadSelection::Refused(_) => None,
        }
    }

    pub fn refusal(&self) -> Option<&ReloadRefusal> {
        match self {
            ReloadSelection::Selected(_) => None,
            ReloadSelection::Refused(refusal) => Some(refusal),
        }
    }
}

/// Choose the image a reload may re-exec — or refuse by name.
///
/// Two rules, in this order:
///
/// 1. **A `target/debug` candidate is never selectable** unless
///    [`ReloadPolicy::may_select_dev`] says this is a dev host AND the operator
///    opted in. That is the fix for 2026-12-13: the ladder's third rung was a
///    debug build, the requested generation existed only there, and `execve`
///    preserved the pid so the release unit kept looking like a release launch.
/// 2. **No silent fallback.** A requested generation that no selectable
///    candidate reports is refused by name
///    (`reload-refused: no published candidate for generation <id>`), and a
///    generation that only a refused dev candidate reports names that path and
///    the opt-in that would allow it. The old code returned the first candidate
///    on the ladder instead, which is how a wrong image became the serving one
///    with no record of the choice.
pub fn select_reload_candidate(
    source_root: &Path,
    expected_fingerprint: Option<&str>,
    serving_executable: Option<&Path>,
    policy: ReloadPolicy,
) -> ReloadSelection {
    let mut candidates = manager_reload_candidates(source_root);
    if let Some(serving) = serving_executable {
        if !candidates.iter().any(|candidate| candidate == serving) {
            candidates.push(serving.to_path_buf());
        }
    }
    let expected = expected_fingerprint
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let generation = expected.unwrap_or_default().to_owned();

    let mut rejected = Vec::new();
    let mut selectable = Vec::new();
    for candidate in candidates {
        if is_dev_candidate(&candidate) && !policy.may_select_dev() {
            rejected.push(RejectedCandidate {
                path: candidate.to_string_lossy().into_owned(),
                why: if policy.serving_dev_host {
                    REFUSED_DEV_WITHOUT_OPT_IN
                } else {
                    REFUSED_DEV_ON_SERVING_HOST
                },
            });
            continue;
        }
        selectable.push(candidate);
    }
    let refusal = |reason: String| {
        ReloadSelection::Refused(ReloadRefusal {
            reason,
            generation: generation.clone(),
            rejected: rejected.clone(),
        })
    };

    let Some(expected) = expected else {
        return match selectable.into_iter().next() {
            Some(path) => ReloadSelection::Selected(path),
            None => refusal(
                "reload-refused: no selectable manager candidate is installed for this source tree"
                    .to_owned(),
            ),
        };
    };
    if let Some(matched) = selectable
        .iter()
        .find(|candidate| executable_source_fingerprint(candidate).as_deref() == Some(expected))
    {
        return ReloadSelection::Selected(matched.clone());
    }
    // A generation only a REFUSED dev candidate reports is a different fact
    // from a generation nothing on disk was built from, and the two refusals
    // send an operator to different places, so they are named apart.
    let elsewhere = rejected.iter().find(|candidate| {
        executable_source_fingerprint(Path::new(&candidate.path)).as_deref() == Some(expected)
    });
    match elsewhere {
        Some(candidate) if candidate.why == REFUSED_DEV_WITHOUT_OPT_IN => refusal(format!(
            "reload-refused: generation {expected} is built only at {} (debug build); \
             set {DEV_RELOAD_OPT_IN_ENV}=1 to select it on this dev host",
            candidate.path
        )),
        Some(candidate) => refusal(format!(
            "reload-refused: generation {expected} is built only at {} (debug build); \
             a serving manager never re-execs a target/debug image",
            candidate.path
        )),
        None => refusal(format!(
            "reload-refused: no published candidate for generation {expected}"
        )),
    }
}

/// Probe `candidate source-fingerprint` when `candidate` is an executable file.
pub fn executable_source_fingerprint(candidate: &Path) -> Option<String> {
    if !crate::server_binary::is_executable_file(candidate) {
        return None;
    }
    std::process::Command::new(candidate)
        .arg("source-fingerprint")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// Whether the reload ladder may select an image reporting
/// `expected_fingerprint` for `source_root`.
///
/// Asks the same [`select_reload_candidate`] the manager asks, so a client that
/// uses this to skip a doomed reload also skips one the dev-host gate will
/// refuse: a `target/debug` candidate alone does not answer `true` on a host
/// that may not re-exec it.
pub fn has_reload_candidate_matching(source_root: &Path, expected_fingerprint: &str) -> bool {
    select_reload_candidate(
        source_root,
        Some(expected_fingerprint),
        None,
        ReloadPolicy::from_environment(),
    )
    .selected()
    .is_some()
}
