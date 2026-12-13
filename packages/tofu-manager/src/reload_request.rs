//! Who asked this process to re-exec, in a closed set, and where that answer
//! outlives the process it describes.
//!
//! The measured defect (2026-12-13 22:16:03): pid 3683 re-exec'd from a debug
//! image onto a release image written 25.8s earlier, and `/health` answered
//! `reload.lastRefusal: null` — the process could not say a reload had happened
//! at all, let alone who asked for it. The record existed only as one
//! `[audit] supervisor_reload_requested` line on stderr, in an object whose only
//! attribution field was the free-text `source`, and it died with the process:
//! `/reload` re-execs in place, so the new image starts with empty in-memory
//! state and nothing about the reload that created it.
//!
//! This module is the durable half of the fix. [`ReloadRequester`] is the closed
//! set — a requester is never prose, and a request that names nothing is
//! recorded as [`ReloadRequester::Unknown`], never left out. [`ReloadRecord`] is
//! what one reload records about itself, and [`ReloadJournal`] is the file it is
//! written to *before* the exec, so the re-exec'd image (and a receipt, and a
//! later prover) can read who promoted which bytes over which.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::json::{self, Object, ObjectExt};

/// The manager-owned journal of live reloads, under `<source_root>/data/`.
pub const RELOAD_JOURNAL_FILE: &str = "manager-reload-journal.json";
/// The journal's own format tag, so a reader can tell a foreign file from an old
/// one instead of guessing.
pub const RELOAD_JOURNAL_FORMAT: &str = "tofu-manager-reload-journal-v1";
/// How many reloads the journal keeps. Bounded because it is written on the
/// reload path: a reload must not grow a file without a ceiling.
pub const RELOAD_JOURNAL_HISTORY: usize = 16;

/// The closed set of requesters for a manager re-exec.
///
/// | value | producer |
/// |---|---|
/// | `api` | an explicit HTTP client: `tofu ctl reload`, `scripts/manager_activation.sh` |
/// | `ctl_ensure` | `ensure_manager_ready` (`packages/tofu-cli/src/ctl.rs`) — the implicit convergence an incidental `tofu` command performs when the serving generation is behind the checkout's |
/// | `supervisor_watch` | reserved: no producer exists. There is no file watcher and no watch loop in the manager (the accept loop polls the listener and the ownership sentinel only), so nothing notices `target/release/tofu-manager` changing by itself |
/// | `drain` | reserved: a drain-triggered restart restarts the WORKER under `POST /restart`; it never re-execs the manager |
/// | `unknown` | the request named nothing in this set — absent, empty, or prose |
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReloadRequester {
    Api,
    CtlEnsure,
    SupervisorWatch,
    Drain,
    Unknown,
}

impl ReloadRequester {
    /// Every value, in the order `/health` publishes them.
    pub const ALL: [ReloadRequester; 5] = [
        ReloadRequester::Api,
        ReloadRequester::CtlEnsure,
        ReloadRequester::SupervisorWatch,
        ReloadRequester::Drain,
        ReloadRequester::Unknown,
    ];

    /// The wire value. Always one of [`Self::ALL`], never free prose.
    pub const fn as_str(self) -> &'static str {
        match self {
            ReloadRequester::Api => "api",
            ReloadRequester::CtlEnsure => "ctl_ensure",
            ReloadRequester::SupervisorWatch => "supervisor_watch",
            ReloadRequester::Drain => "drain",
            ReloadRequester::Unknown => "unknown",
        }
    }

    /// Read a requester off the wire: an exact member of the closed set, or
    /// [`ReloadRequester::Unknown`].
    ///
    /// Deliberately NOT a fuzzy match and deliberately not an error: an
    /// unattributed request is still a request, so it is accepted and recorded
    /// as `unknown` — a later prover must be able to see that a reload happened
    /// and that nobody named it, rather than see nothing at all.
    pub fn parse(raw: Option<&str>) -> Self {
        let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
            return ReloadRequester::Unknown;
        };
        Self::ALL
            .into_iter()
            .find(|candidate| candidate.as_str() == raw)
            .unwrap_or(ReloadRequester::Unknown)
    }

    /// Whether `raw` names nothing inside the closed set, so a caller can say so
    /// out loud instead of silently recording `unknown`.
    pub fn is_unattributed(raw: Option<&str>) -> bool {
        Self::parse(raw) == ReloadRequester::Unknown
    }
}

/// What one live reload records about itself.
#[derive(Clone, Debug, PartialEq)]
pub struct ReloadRecord {
    /// The caller's id for this request, or one this process minted.
    pub request_id: String,
    pub requested_by: ReloadRequester,
    /// The image this process will `execve`: the resolved candidate path.
    pub candidate: String,
    pub candidate_sha256: String,
    /// The candidate's own mtime, and how old those bytes were when the reload
    /// was accepted. This is the field that makes "a build promoted bytes 26s
    /// after writing them" visible instead of deniable.
    pub candidate_mtime_ms: Option<i64>,
    pub candidate_age_s: Option<f64>,
    /// The image this process was executing (the "prev image" the health
    /// report could never name).
    pub prev_path: String,
    pub prev_sha256: String,
    /// The caller's own free-text provenance, kept for continuity with the
    /// pre-existing audit line. Never used to decide `requestedBy`.
    pub source: String,
    /// When the reload was accepted (epoch seconds).
    pub at: f64,
}

impl ReloadRecord {
    /// A request id for a caller that did not bring one, so the record is never
    /// anonymous.
    pub fn mint_request_id(requested_by: ReloadRequester, at: f64) -> String {
        format!(
            "{}-{}-{:.0}",
            requested_by.as_str(),
            std::process::id(),
            (at * 1000.0).max(0.0)
        )
    }

    /// The fields `/health` carries, in the assignment's names.
    pub fn to_json(&self) -> Value {
        json!({
            "requestId": self.request_id,
            "requestedBy": self.requested_by.as_str(),
            "candidate": self.candidate,
            "candidateSha256": self.candidate_sha256,
            "candidateMtimeMs": self.candidate_mtime_ms,
            "candidateAgeS": self.candidate_age_s,
            "prevPath": self.prev_path,
            "prevSha": self.prev_sha256,
            "source": self.source,
            "at": self.at,
        })
    }

    /// Read one record back. A record that cannot name a requester reads as
    /// [`ReloadRequester::Unknown`] rather than vanishing.
    pub fn from_json(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        if object.is_empty() {
            return None;
        }
        let at = object.get("at").and_then(Value::as_f64).unwrap_or_default();
        let requested_by =
            ReloadRequester::parse(object.get("requestedBy").and_then(Value::as_str));
        let request_id = object
            .get("requestId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| Self::mint_request_id(requested_by, at));
        Some(Self {
            request_id,
            requested_by,
            candidate: object.str_of("candidate").to_owned(),
            candidate_sha256: object.str_of("candidateSha256").to_owned(),
            candidate_mtime_ms: object.get("candidateMtimeMs").and_then(Value::as_i64),
            candidate_age_s: object.get("candidateAgeS").and_then(Value::as_f64),
            prev_path: object.str_of("prevPath").to_owned(),
            prev_sha256: object.str_of("prevSha").to_owned(),
            source: object.str_of("source").to_owned(),
            at,
        })
    }
}

/// The manager-owned, private journal of live reloads.
///
/// Written atomically (0600) before `request_shutdown()` and therefore before
/// the `execve`, so it is the one place a reload's attribution survives the
/// reload. Read at startup, so the image that a reload created can answer
/// `/health` `reload.lastRequest` with what created it.
pub struct ReloadJournal {
    path: PathBuf,
    last: Option<ReloadRecord>,
    history: Vec<ReloadRecord>,
}

impl ReloadJournal {
    /// `<source_root>/data/manager-reload-journal.json`.
    pub fn path_for(source_root: &Path) -> PathBuf {
        source_root.join("data").join(RELOAD_JOURNAL_FILE)
    }

    /// Load what the previous image (or this one) recorded. A missing, empty or
    /// unreadable journal is simply an empty journal: it is evidence, never
    /// state a decision depends on.
    pub fn load(source_root: &Path) -> Self {
        let path = Self::path_for(source_root);
        let stored = json::read_object(&path);
        let last = stored.get("last").and_then(ReloadRecord::from_json);
        let history: Vec<ReloadRecord> = stored
            .get("history")
            .and_then(Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(ReloadRecord::from_json)
                    .take(RELOAD_JOURNAL_HISTORY)
                    .collect()
            })
            .unwrap_or_default();
        let history = if history.is_empty() {
            last.iter().cloned().collect()
        } else {
            history
        };
        Self {
            path,
            last,
            history,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The last reload recorded here, from this process or from the image it
    /// replaced.
    pub fn last(&self) -> Option<&ReloadRecord> {
        self.last.as_ref()
    }

    /// The bounded history, newest first.
    pub fn history(&self) -> &[ReloadRecord] {
        &self.history
    }

    /// Record one reload and persist it BEFORE this process re-execs.
    ///
    /// The in-memory record is always kept: a filesystem that refuses the write
    /// must not make the reload silent, because `/health` can still be read
    /// between here and the `execve`. The error is returned so the caller can
    /// say so on the log line instead of claiming a durable record it does not
    /// have.
    pub fn record(&mut self, record: ReloadRecord) -> Result<(), String> {
        self.history.insert(0, record.clone());
        self.history.truncate(RELOAD_JOURNAL_HISTORY);
        self.last = Some(record);
        self.persist()
    }

    fn persist(&self) -> Result<(), String> {
        let stored = json!({
            "format": RELOAD_JOURNAL_FORMAT,
            "last": self.last.as_ref().map(ReloadRecord::to_json),
            "history": self.history.iter().map(ReloadRecord::to_json).collect::<Vec<_>>(),
        });
        json::write_private_atomic(&self.path, &stored)
            .map_err(|error| format!("cannot write {}: {error}", self.path.display()))
    }
}

/// The `reload` block's request attribution: what `/health` and `/status` carry.
///
/// `lastRequest` is `null` only when this image has never seen a reload at all
/// (no journal, no request). A reload whose requester named nothing is present
/// with `requestedBy: "unknown"` — never absent.
pub fn request_attribution(journal: &ReloadJournal) -> Value {
    json!({
        "lastRequest": journal.last().map(ReloadRecord::to_json),
        // The closed set, published so a prover validates against it instead of
        // hard-coding prose that a future caller could drift into.
        "requesters": ReloadRequester::ALL.iter().map(|r| r.as_str()).collect::<Vec<_>>(),
        "journal": journal.path().to_string_lossy(),
    })
}

/// Read the journal a receipt or a prover wants, without owning a manager.
pub fn recorded(source_root: &Path) -> Object {
    json::read_object(&ReloadJournal::path_for(source_root))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_requester_outside_the_closed_set_is_unknown_never_prose() {
        assert_eq!(
            ReloadRequester::parse(Some("ctl_ensure")),
            ReloadRequester::CtlEnsure
        );
        assert_eq!(
            ReloadRequester::parse(Some(" ctl_ensure ")),
            ReloadRequester::CtlEnsure
        );
        assert_eq!(ReloadRequester::parse(Some("api")), ReloadRequester::Api);
        for prose in [
            None,
            Some(""),
            Some("   "),
            Some("deploy-script-7"),
            Some("tofu-ctl"),
        ] {
            assert_eq!(
                ReloadRequester::parse(prose),
                ReloadRequester::Unknown,
                "{prose:?} must not become a requester of its own"
            );
        }
        assert_eq!(
            ReloadRequester::ALL.map(ReloadRequester::as_str),
            ["api", "ctl_ensure", "supervisor_watch", "drain", "unknown"]
        );
    }

    #[test]
    fn the_journal_round_trips_and_keeps_the_history_bounded() {
        let root = std::env::temp_dir().join(format!(
            "tofu-manager-reload-journal-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut journal = ReloadJournal::load(&root);
        assert!(journal.last().is_none());
        let make = |index: usize| ReloadRecord {
            request_id: format!("req-{index}"),
            requested_by: ReloadRequester::CtlEnsure,
            candidate: format!("/candidate-{index}"),
            candidate_sha256: format!("{:064x}", index),
            candidate_mtime_ms: Some(1_797_171_337_497),
            candidate_age_s: Some(25.8),
            prev_path: "/prev".to_owned(),
            prev_sha256: "77887130".to_owned(),
            source: "tofu-ctl".to_owned(),
            at: 1_797_171_363.33,
        };
        for index in 0..(RELOAD_JOURNAL_HISTORY + 3) {
            journal.record(make(index)).unwrap();
        }
        assert_eq!(journal.history().len(), RELOAD_JOURNAL_HISTORY);
        assert_eq!(
            journal.last().unwrap().request_id,
            format!("req-{}", RELOAD_JOURNAL_HISTORY + 2)
        );

        // A later image reads the same facts from disk.
        let reopened = ReloadJournal::load(&root);
        let last = reopened.last().expect("a written journal must load");
        assert_eq!(last.request_id, journal.last().unwrap().request_id);
        assert_eq!(last.requested_by, ReloadRequester::CtlEnsure);
        assert_eq!(last.prev_sha256, "77887130");
        assert_eq!(
            last.candidate_sha256,
            journal.last().unwrap().candidate_sha256
        );
        assert_eq!(reopened.history().len(), RELOAD_JOURNAL_HISTORY);
        // The receipt's reader: the same facts, read by a process that owns no
        // manager (audit evidence, not a decision).
        let for_receipt = recorded(&root);
        assert_eq!(for_receipt.str_of("format"), RELOAD_JOURNAL_FORMAT);
        assert_eq!(
            ReloadRecord::from_json(&Value::Object(for_receipt.obj_of("last")))
                .map(|record| record.requested_by),
            Some(ReloadRequester::CtlEnsure)
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(reopened.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "the journal is private");
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
