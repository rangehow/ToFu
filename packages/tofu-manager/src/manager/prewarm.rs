//! Background runtime-generation prewarm.
//!
//! A source checkout can move by commits while the old worker keeps serving.
//! The restart path builds the committed server/engine/sql-authority and
//! certifies the storage generation before it can shut the old worker down;
//! on a large workspace that is minutes of `cargo`/engine work. This worker
//! runs the same committed preparation in the background, once per revision.
//! It deliberately does not publish the frontend graph: the serving UI must
//! keep matching the serving API until the actual restart. The restart path
//! still owns the frontend preflight, resident services, drain and swap.

use super::LifecycleManager;
use crate::json::ObjectExt;
use crate::preparation::Parts;
use crate::timing::now;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

const PREWARM_THREAD: &str = "tofu-runtime-prewarm";

fn source_head(root: &Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let revision = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!revision.is_empty()).then_some(revision)
}

fn prewarm_record(status: &str, revision: &str, started_at: f64) -> serde_json::Value {
    json!({
        "status": status,
        "revision": revision,
        "startedAt": started_at,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PrewarmDecision {
    Schedule,
    NotRunning,
    AlreadyServing,
    AlreadyAttempted,
}

fn prewarm_decision(
    desired: &str,
    serving_revision: &str,
    prior_revision: &str,
    prior_status: &str,
    revision: &str,
) -> PrewarmDecision {
    if desired != "running" {
        return PrewarmDecision::NotRunning;
    }
    if serving_revision == revision {
        return PrewarmDecision::AlreadyServing;
    }
    if prior_revision == revision
        && matches!(prior_status, "building" | "ready" | "error" | "superseded")
    {
        return PrewarmDecision::AlreadyAttempted;
    }
    PrewarmDecision::Schedule
}

impl LifecycleManager {
    /// Schedule one prewarm for the current committed revision. Cheap to call
    /// on every reconcile tick: an already attempted revision, the serving
    /// revision, a stopped worker and an in-flight restart all skip.
    pub(super) fn prewarm_if_needed(self: &Arc<Self>) {
        if self.closed.load(Ordering::SeqCst) || self.prewarm_active.swap(true, Ordering::AcqRel) {
            return;
        }
        let Some(revision) = source_head(&self.source_root) else {
            self.prewarm_active.store(false, Ordering::Release);
            return;
        };
        {
            let s = self.lock();
            let serving = s
                .state
                .obj_of("workerRuntime")
                .str_of("sourceRevision")
                .to_owned();
            let prior = s.state.obj_of("prewarm");
            let decision = prewarm_decision(
                &s.state.str_of("desired"),
                &serving,
                &prior.str_of("revision"),
                &prior.str_of("status"),
                &revision,
            );
            if decision != PrewarmDecision::Schedule {
                self.prewarm_active.store(false, Ordering::Release);
                return;
            }
        }
        // A restart owns the same target directory. Never schedule a second
        // builder behind it; the next reconcile tick retries after the lock
        // is released.
        if self.restart_preparation.try_lock().is_err() {
            self.prewarm_active.store(false, Ordering::Release);
            return;
        }
        let started_at = now();
        self.prewarm_cancel.store(false, Ordering::Release);
        {
            let mut s = self.lock();
            s.state.insert(
                "prewarm".into(),
                prewarm_record("building", &revision, started_at),
            );
            self.save_logged(&mut s);
        }
        crate::mlog!(
            Info,
            "prewarming runtime generation from {revision} while the current worker serves"
        );
        let manager = Arc::clone(self);
        let thread_revision = revision.clone();
        let panic_revision = revision.clone();
        let spawned = std::thread::Builder::new()
            .name(PREWARM_THREAD.into())
            .spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    manager.run_prewarm(thread_revision);
                }));
                if outcome.is_err() {
                    manager.finish_prewarm(
                        &panic_revision,
                        "error",
                        None,
                        "runtime prewarm panicked",
                    );
                }
                manager.prewarm_active.store(false, Ordering::Release);
            });
        if let Err(error) = spawned {
            let mut s = self.lock();
            s.state.insert(
                "prewarm".into(),
                json!({
                    "status": "error",
                    "revision": revision,
                    "startedAt": started_at,
                    "finishedAt": now(),
                    "error": format!("could not start the prewarm thread: {error}"),
                }),
            );
            self.save_logged(&mut s);
            self.prewarm_active.store(false, Ordering::Release);
        }
    }

    fn run_prewarm(&self, revision: String) {
        let _guard = self
            .restart_preparation
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.closed.load(Ordering::SeqCst) {
            self.finish_prewarm(&revision, "superseded", None, "manager closed");
            return;
        }
        {
            let s = self.lock();
            let serving = s
                .state
                .obj_of("workerRuntime")
                .str_of("sourceRevision")
                .to_owned();
            if serving == revision {
                self.finish_prewarm(&revision, "superseded", None, "revision is already serving");
                return;
            }
        }
        match source_head(&self.source_root) {
            Some(head) if head == revision => {}
            Some(head) => {
                self.finish_prewarm(
                    &revision,
                    "superseded",
                    None,
                    &format!("checkout moved to {head} during prewarm"),
                );
                return;
            }
            None => {
                self.finish_prewarm(&revision, "error", None, "cannot read the committed HEAD");
                return;
            }
        }
        let began = Instant::now();
        let result = (|| -> Result<String, String> {
            let (server_env, port) = {
                let s = self.lock();
                (Self::server_env(&s), self.port(&s))
            };
            let composition = self.composition(&server_env, port)?;
            let runtime = crate::runtime_binaries::prepare_with_cancel(
                &self.project,
                &self.source_root,
                &composition.environment,
                Some(&self.prewarm_cancel),
            )?;
            let mut environment = runtime.apply(&composition.environment);
            let short: String = revision.chars().take(12).collect();
            let operation = format!("manager runtime prewarm {short} before restart");
            let engine = crate::preparation::run_frontend_preflight_with_cancel(
                &self.project,
                &self.source_root,
                &mut environment,
                &operation,
                Parts::StorageEngine,
                None,
                Some(&self.prewarm_cancel),
            );
            if !engine.ready {
                return Err(format!("storage engine preflight failed: {}", engine.error));
            }
            Ok(runtime.generation)
        })();
        let seconds = (began.elapsed().as_secs_f64() * 10.0).round() / 10.0;
        match result {
            Ok(generation) => {
                self.finish_prewarm(&revision, "ready", Some((generation.as_str(), seconds)), "");
                crate::mlog!(
                    Info,
                    "runtime prewarm ready from {revision} in {seconds:.1}s (generation {generation})"
                );
            }
            Err(error) => {
                let cancelled = self.prewarm_cancel.load(Ordering::Acquire);
                self.finish_prewarm(
                    &revision,
                    if cancelled { "superseded" } else { "error" },
                    None,
                    &if cancelled {
                        "cancelled because a restart needs the generation".to_owned()
                    } else {
                        error.clone()
                    },
                );
                crate::mlog!(
                    Warning,
                    "runtime prewarm from {revision} failed after {seconds:.1}s: {error}"
                );
            }
        }
    }

    fn finish_prewarm(
        &self,
        revision: &str,
        status: &str,
        generation: Option<(&str, f64)>,
        error: &str,
    ) {
        let mut s = self.lock();
        let started_at = s.state.obj_of("prewarm").f64_of("startedAt");
        let mut record = prewarm_record(status, revision, started_at);
        if let Value::Object(object) = &mut record {
            object.insert("finishedAt".into(), json!(now()));
            if let Some((generation, seconds)) = generation {
                object.insert("generation".into(), json!(generation));
                object.insert("durationS".into(), json!(seconds));
            }
            if !error.is_empty() {
                object.insert(
                    "error".into(),
                    json!(error.chars().take(1000).collect::<String>()),
                );
            }
        }
        s.state.insert("prewarm".into(), record);
        self.save_logged(&mut s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prewarm_only_schedules_a_running_worker_on_an_unattempted_revision() {
        assert_eq!(
            prewarm_decision("running", "old", "", "", "new"),
            PrewarmDecision::Schedule
        );
        assert_eq!(
            prewarm_decision("stopped", "old", "", "", "new"),
            PrewarmDecision::NotRunning
        );
        assert_eq!(
            prewarm_decision("running", "new", "", "", "new"),
            PrewarmDecision::AlreadyServing
        );
        for status in ["building", "ready", "error", "superseded"] {
            assert_eq!(
                prewarm_decision("running", "old", "new", status, "new"),
                PrewarmDecision::AlreadyAttempted,
                "{status}"
            );
        }
        assert_eq!(
            prewarm_decision("running", "old", "older", "ready", "new"),
            PrewarmDecision::Schedule
        );
    }

    #[test]
    fn source_head_observes_the_committed_checkout_revision() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let Some(head) = source_head(&root) else {
            // Packaged builds have no checkout; the live manager path is
            // covered by the integration fixtures.
            return;
        };
        assert_eq!(head.len(), 40);
        assert!(head.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }
}
