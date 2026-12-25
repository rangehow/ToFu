use crate::fingerprint::{self};
use crate::json::Object;
use crate::reload_request::{ReloadRecord, ReloadRequester};
use crate::slog;
use crate::timing::now;
use serde_json::{json, Value};
#[cfg(target_os = "linux")]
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
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) image: std::fs::File,
    #[cfg(not(target_os = "linux"))]
    pub(super) path: PathBuf,
}

impl PendingReload {
    pub(super) fn executable(&self) -> PathBuf {
        #[cfg(target_os = "linux")]
        {
            PathBuf::from(format!("/proc/self/fd/{}", self.image.as_raw_fd()))
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.path.clone()
        }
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
                //
                // `is_absence()` is the load-bearing part: this quiet answer may
                // rest ONLY on a ladder that probed every candidate and found
                // none reporting the generation. A candidate whose probe could
                // not run leaves the generation UNKNOWN, and an unknown answered
                // as `reloading: false` is how a failed measurement became
                // "there is nothing to do" (2 of ~8 full-suite runs, 2026-12-14).
                if refusal.is_absence()
                    && refusal.generation == self.source_fingerprint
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
        let Ok(candidate_sha256) = crate::certification::sha256_descriptor(&image) else {
            return (
                409,
                json!({"ok": false, "message": "Could not read the installed lifecycle manager executable."}),
            );
        };
        let candidate_is_published =
            crate::self_image::classify_path(&candidate_path.to_string_lossy())
                == crate::self_image::PATH_CLASS_PUBLISHED;
        let running_is_published =
            crate::self_image::classify_path(&self.executable.to_string_lossy())
                == crate::self_image::PATH_CLASS_PUBLISHED;
        let must_adopt_published = candidate_is_published
            && (!running_is_published
                || crate::self_image::SelfIdentity::live().condition()
                    != crate::self_image::IDENTITY_RUNNING);
        if expected == self.source_fingerprint
            && candidate_sha256 == self.binary_sha256
            && !must_adopt_published
        {
            return (
                200,
                json!({"ok": true, "reloading": false, "sourceFingerprint": expected,
                       "binarySha256": candidate_sha256}),
            );
        }
        // The selected image must ANSWER with the requested generation, and its
        // bytes must not have moved under us. A probe that could not run is a
        // refusal that NAMES the failure — never "it is built from another
        // source", which is a claim about bytes nobody read.
        match probe_source_fingerprint(&candidate_path) {
            CandidateProbe::Reported(reported) if reported == expected => {}
            CandidateProbe::Reported(reported) => {
                return (
                    409,
                    json!({
                        "ok":false,"reloading":false,
                        "message":"The installed manager must be built from the expected native source before reloading.",
                        "expectedFingerprint":expected,
                        "candidateFingerprint":reported,
                    }),
                )
            }
            CandidateProbe::NoExecutable => {
                return (
                    409,
                    json!({
                        "ok":false,"reloading":false,
                        "message":format!(
                            "Could not probe the selected manager image {}: there is no executable file at that path.",
                            candidate_path.display()
                        ),
                        "expectedFingerprint":expected,
                    }),
                )
            }
            CandidateProbe::Unprobed(detail) => {
                return (
                    409,
                    json!({
                        "ok":false,"reloading":false,
                        "message":format!(
                            "Could not read the source generation of the selected manager image {}: {detail}",
                            candidate_path.display()
                        ),
                        "expectedFingerprint":expected,
                    }),
                )
            }
        }
        if crate::certification::sha256_file(&candidate_path)
            .ok()
            .as_deref()
            != Some(candidate_sha256.as_str())
            || crate::certification::sha256_descriptor(&image)
                .ok()
                .as_deref()
                != Some(candidate_sha256.as_str())
        {
            return (
                409,
                json!({
                    "ok":false,"reloading":false,
                    "message":"The installed manager executable changed before it could be re-exec'd.",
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
        let mut request = Object::new();
        request.insert("projectPath".into(), json!(realpath(project)));
        request.insert("expectedFingerprint".into(), json!(expected));
        request.insert("binarySha256".into(), json!(candidate_sha256));
        request.insert("source".into(), json!(source));
        request.insert("requestedBy".into(), json!(requested_by.as_str()));
        request.insert("requestId".into(), json!(request_id));
        request.insert("requestedAt".into(), json!(accepted_at));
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
            request,
            record,
            image,
            #[cfg(not(target_os = "linux"))]
            path: candidate_path,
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
    let bin = crate::win32::exe_name("tofu-manager");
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
    push_unique(source_root.join("data/releases/manager-current").join(&bin));
    push_unique(source_root.join("target/release").join(&bin));
    push_unique(source_root.join("target/debug").join(&bin));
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

/// A candidate whose `source-fingerprint` probe could not be completed.
///
/// Its generation is UNKNOWN: not absent, and not a different generation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnprobedCandidate {
    pub path: String,
    /// What the attempt did instead of answering: the `exec` error, the exit
    /// status, or an answer that is not a generation.
    pub detail: String,
}

impl UnprobedCandidate {
    pub fn to_json(&self) -> Value {
        json!({"path": self.path, "detail": self.detail})
    }
}

/// The clause a refusal appends when some rung could not be measured, so the
/// sentence never claims more than the ladder established.
fn unprobed_clause(unprobed: &[UnprobedCandidate]) -> String {
    if unprobed.is_empty() {
        return String::new();
    }
    format!("; could not probe {}", unprobed_names(unprobed))
}

/// Each unprobed candidate with what went wrong instead of an answer.
fn unprobed_names(unprobed: &[UnprobedCandidate]) -> String {
    unprobed
        .iter()
        .map(|candidate| format!("{} ({})", candidate.path, candidate.detail))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Which fact a [`ReloadRefusal`] states.
///
/// Only [`ReloadRefusalKind::NoCandidate`] is an ABSENCE, and it is claimed only
/// when every candidate on the ladder was actually probed and none reported the
/// requested generation. The other two say something else, and neither may be
/// collapsed into "there is nothing to do": [`ReloadRefusal::is_absence`] is the
/// one predicate a caller may rest a quiet answer on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReloadRefusalKind {
    /// Every candidate answered, and none reports the generation.
    NoCandidate,
    /// A `target/debug` candidate reports the generation; the gate refuses to
    /// re-exec it. The generation's location is KNOWN.
    DevCandidateOnly,
    /// At least one candidate could not be probed, so the ladder cannot say
    /// whether the generation is published here. This is an unknown.
    Unprobed,
}

impl ReloadRefusalKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NoCandidate => "no-candidate",
            Self::DevCandidateOnly => "dev-candidate-only",
            Self::Unprobed => "unprobed",
        }
    }
}

/// The named refusal a reload answers with when no candidate may serve.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReloadRefusal {
    /// Which fact this is. Only [`ReloadRefusalKind::NoCandidate`] is absence.
    pub kind: ReloadRefusalKind,
    /// The whole sentence, always starting `reload-refused: `. This is the
    /// name a log line, a `/health` reply and a `tofu ctl` error carry.
    pub reason: String,
    /// The source generation whose image was asked for.
    pub generation: String,
    /// Candidates the dev-host gate refused, with the reason each was refused.
    pub rejected: Vec<RejectedCandidate>,
    /// Candidates the ladder could not probe. Non-empty is the evidence that
    /// this refusal is NOT an absence.
    pub unprobed: Vec<UnprobedCandidate>,
}

impl ReloadRefusal {
    /// Whether this refusal positively established that nothing on the ladder
    /// holds the generation.
    ///
    /// Only this may license a quiet answer (the `200` `reloading: false`
    /// no-op). A dev-only refusal names where the generation IS, and an
    /// unprobed one says the ladder could not tell — reading either as "there
    /// is no candidate" is the same lie one layer below the requester verdict.
    pub fn is_absence(&self) -> bool {
        self.kind == ReloadRefusalKind::NoCandidate
    }

    pub fn to_json(&self) -> Value {
        json!({
            "kind": self.kind.as_str(),
            "reason": self.reason,
            "generation": self.generation,
            "rejected": self.rejected.iter().map(RejectedCandidate::to_json).collect::<Vec<_>>(),
            "unprobed": self.unprobed.iter().map(UnprobedCandidate::to_json).collect::<Vec<_>>(),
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
///
/// Every candidate is PROBED — the only verb a candidate manager answers is
/// `source-fingerprint`, which means executing it — and each probe lands in one
/// of THREE states ([`CandidateProbe`]): it answered with the generation, it
/// answered with another one (or there is no executable file there), or it
/// could not be probed at all. The last one is an unknown ([`ReloadRefusalKind::
/// Unprobed`]): it never contributes to an absence, so an `exec` that failed
/// under load cannot be reported as "nothing on disk was built from this".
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

    // Which rungs this host MAY exec is decided before anything is probed. A
    // refused candidate is still probed: the generation it reports is the fact
    // a dev-only refusal names.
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
    let refusal = |kind: ReloadRefusalKind, reason: String, unprobed: Vec<UnprobedCandidate>| {
        ReloadSelection::Refused(ReloadRefusal {
            kind,
            reason,
            generation: generation.clone(),
            rejected: rejected.clone(),
            unprobed,
        })
    };

    let Some(expected) = expected else {
        return match selectable.into_iter().next() {
            Some(path) => ReloadSelection::Selected(path),
            None => refusal(
                ReloadRefusalKind::NoCandidate,
                "reload-refused: no selectable manager candidate is installed for this source tree"
                    .to_owned(),
                Vec::new(),
            ),
        };
    };

    // State (c) is accumulated, never inferred: a candidate the ladder could not
    // measure is kept as evidence, so a refusal can name it instead of counting
    // it as a rung that "reported nothing".
    let mut unprobed: Vec<UnprobedCandidate> = Vec::new();
    let record =
        |candidate: &Path, probe: CandidateProbe, unprobed: &mut Vec<UnprobedCandidate>| {
            if let CandidateProbe::Unprobed(detail) = probe {
                unprobed.push(UnprobedCandidate {
                    path: candidate.to_string_lossy().into_owned(),
                    detail,
                });
            }
        };

    // State (a): a selectable candidate that ANSWERED with the generation. A
    // positive answer wins even when another rung could not be probed — we do
    // have an image built from the requested source.
    for candidate in &selectable {
        let probe = probe_source_fingerprint(candidate);
        if probe.reported() == Some(expected) {
            return ReloadSelection::Selected(candidate.clone());
        }
        record(candidate, probe, &mut unprobed);
    }
    // The same three states for the rungs the dev-host gate refused: a refused
    // candidate can still PROVE where the generation lives, or leave it unknown.
    let mut dev_reports = None;
    for candidate in &rejected {
        let probe = probe_source_fingerprint(Path::new(&candidate.path));
        if probe.reported() == Some(expected) && dev_reports.is_none() {
            dev_reports = Some(candidate.clone());
            continue;
        }
        record(Path::new(&candidate.path), probe, &mut unprobed);
    }
    // A generation the ladder DID locate on a refused dev candidate is refused
    // with the place named — the operator's next move is the opt-in, not a
    // search. It is not an absence either: something does report it.
    if let Some(candidate) = dev_reports {
        let clause = unprobed_clause(&unprobed);
        let reason = match candidate.why {
            REFUSED_DEV_WITHOUT_OPT_IN => format!(
                "reload-refused: generation {expected} is built at {} (debug build); \
                 set {DEV_RELOAD_OPT_IN_ENV}=1 to select it on this dev host{clause}",
                candidate.path
            ),
            _ => format!(
                "reload-refused: generation {expected} is built at {} (debug build); \
                 a serving manager never re-execs a target/debug image{clause}",
                candidate.path
            ),
        };
        return refusal(ReloadRefusalKind::DevCandidateOnly, reason, unprobed);
    }
    // State (c) decides the verdict: the ladder could not measure at least one
    // rung, so it cannot claim that nothing here is built from the generation.
    if !unprobed.is_empty() {
        let reason = format!(
            "reload-refused: could not probe {} for generation {expected}, \
             so whether it is published here is unknown",
            unprobed_names(&unprobed)
        );
        return refusal(ReloadRefusalKind::Unprobed, reason, unprobed);
    }
    // State (b) for every rung: an absence, and the only kind that is one.
    refusal(
        ReloadRefusalKind::NoCandidate,
        format!("reload-refused: no published candidate for generation {expected}"),
        unprobed,
    )
}

/// What ONE `source-fingerprint` probe established about one candidate.
///
/// The three states exist because the probe EXECUTES the candidate, and an
/// execution can fail: `execve` may be refused (a shebang whose interpreter is
/// gone, a lost permission, a fork that the kernel refused under load), the
/// candidate may exit non-zero, or it may print something that is not a
/// generation. All of those are [`CandidateProbe::Unprobed`] — the generation is
/// UNKNOWN. Only [`CandidateProbe::Reported`] of another generation and
/// [`CandidateProbe::NoExecutable`] may count towards an absence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CandidateProbe {
    /// The candidate ran and reported this generation.
    Reported(String),
    /// There is no executable file at this rung. A definite fact from `stat`:
    /// there is nothing here to probe and nothing here built from anything.
    NoExecutable,
    /// The probe was attempted and could not produce an answer.
    Unprobed(String),
}

impl CandidateProbe {
    /// The generation, when the probe actually produced one. `None` here is
    /// "no answer", which is why it is never an absence: callers must match
    /// [`CandidateProbe::Unprobed`] themselves to keep the failure's detail.
    pub fn reported(&self) -> Option<&str> {
        match self {
            Self::Reported(reported) => Some(reported),
            Self::NoExecutable | Self::Unprobed(_) => None,
        }
    }
}

/// Ask `candidate` for its compiled-in generation (`source-fingerprint`).
///
/// The answer is three-valued on purpose. This function used to return
/// `Option<String>`, which has only two: everything that prevented a
/// measurement was reported as [`CandidateProbe::NoExecutable`]-shaped `None`,
/// which the ladder then read as "this candidate reports no generation" and
/// [`Server::reload`] collapsed into `200` `"reloading": false`. A failed
/// measurement is not an absence; see [`CandidateProbe`].
fn probe_source_fingerprint_with_timeout(candidate: &Path, timeout: f64) -> CandidateProbe {
    if !crate::server_binary::is_executable_file(candidate) {
        return CandidateProbe::NoExecutable;
    }
    let output = match crate::child::run_captured(crate::child::CaptureSpec {
        program: candidate.as_os_str(),
        args: vec![std::ffi::OsString::from("source-fingerprint")],
        cwd: None,
        env_clear: false,
        envs: Vec::new(),
        timeout,
        stdin: None,
        cancel: None,
    }) {
        Ok(output) => output,
        Err(
            crate::child::CaptureError::Spawn(error) | crate::child::CaptureError::Setup(error),
        ) => {
            return CandidateProbe::Unprobed(format!("executing it failed: {error}"));
        }
        Err(error) => return CandidateProbe::Unprobed(format!("`source-fingerprint` {error}")),
    };
    if !output.status.success() {
        return CandidateProbe::Unprobed(format!(
            "`source-fingerprint` did not succeed ({})",
            output.status
        ));
    }
    match String::from_utf8(output.stdout) {
        Ok(text) if !text.trim().is_empty() => CandidateProbe::Reported(text.trim().to_owned()),
        Ok(_) => CandidateProbe::Unprobed("`source-fingerprint` printed no generation".to_owned()),
        Err(error) => CandidateProbe::Unprobed(format!(
            "`source-fingerprint` printed bytes that are not a generation: {error}"
        )),
    }
}

pub fn probe_source_fingerprint(candidate: &Path) -> CandidateProbe {
    probe_source_fingerprint_with_timeout(candidate, crate::native_engine::SMOKE_TIMEOUT_SECS)
}

/// Whether the reload ladder may select an image reporting
/// `expected_fingerprint` for `source_root`.
///
/// Asks the same [`select_reload_candidate`] the manager asks, so a client that
/// uses this to skip a doomed reload also skips one the dev-host gate will
/// refuse: a `target/debug` candidate alone does not answer `true` on a host
/// that may not re-exec it.
///
/// A candidate whose probe could not run also answers `false`: this is a
/// precheck that decides whether to attempt a reload, never an assertion that no
/// candidate exists. The manager's own refusal is the authority on that (it
/// carries `kind` and the `unprobed[]` evidence).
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        crate::write_executable(&path, body);
        path
    }

    fn temp_dir(label: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "tofu-manager-reload-{label}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn probe_source_fingerprint_times_out_and_separates_stderr() {
        let dir = temp_dir("probe");
        let noisy = write_script(
            &dir,
            "noisy-manager",
            "#!/bin/sh\necho 'warning: stderr noise' >&2\necho 'abc123def'\n",
        );
        assert_eq!(
            probe_source_fingerprint_with_timeout(&noisy, 5.0),
            CandidateProbe::Reported("abc123def".to_owned())
        );

        let hanging = write_script(&dir, "hanging-manager", "#!/bin/sh\nsleep 60 &\nwait\n");
        let started = std::time::Instant::now();
        match probe_source_fingerprint_with_timeout(&hanging, 0.25) {
            CandidateProbe::Unprobed(detail) => {
                assert!(detail.contains("timed out"), "{detail}");
            }
            other => panic!("expected Unprobed on timeout, got {other:?}"),
        }
        assert!(started.elapsed().as_secs_f64() < 5.0);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
