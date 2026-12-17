//! Artifact preparation before any serving process is replaced.
//!
//! The manager imports no application graph: the frontend gate and the
//! storage-engine preparation (including the engine certification gate's
//! decision) run in `tofu ctl prepare-frontend` children; deadlines are
//! composed by the native restart budget. The engine decision
//! reaches the manager as a `TOFU_ENGINE_DECISION <json>` line on stdout
//! for success or stderr for refusal.

use crate::child::{self, Spec};
use crate::envpolicy::{read_dotenv, Env};
use crate::json::{Object, ObjectExt};
use crate::resource_policy::{configured_storage_connection, deployment_storage_backend};
use crate::restart_preparation;
use crate::timing::now;
use serde_json::Value;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

pub const DECISION_PREFIX: &str = "TOFU_ENGINE_DECISION ";
/// Value of TOFU_MANAGED_BY for the CLI child that receives the launch environment.
pub const MANAGED_PREFLIGHT_OWNER: &str = "supervisor-preflight";
const NATIVE_CHILD_SECONDS: f64 = 600.0 + 600.0 + 30.0;
pub const STORAGE_ENGINE_PREFLIGHT_SECONDS: f64 = NATIVE_CHILD_SECONDS + 60.0;
pub const FRONTEND_PREFLIGHT_SECONDS: f64 = 60.0 + 600.0 + 60.0;
pub const ARTIFACT_PREPARATION_SECONDS: f64 =
    STORAGE_ENGINE_PREFLIGHT_SECONDS + FRONTEND_PREFLIGHT_SECONDS;
pub(crate) const PREFLIGHT_TERMINATION_GRACE: f64 = 40.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Parts {
    All,
    Frontend,
    StorageEngine,
}

impl Parts {
    pub fn name(self) -> &'static str {
        match self {
            Parts::All => "all",
            Parts::Frontend => "frontend",
            Parts::StorageEngine => "storage-engine",
        }
    }

    fn timeout(self) -> f64 {
        match self {
            Parts::All => ARTIFACT_PREPARATION_SECONDS,
            Parts::Frontend => FRONTEND_PREFLIGHT_SECONDS,
            Parts::StorageEngine => STORAGE_ENGINE_PREFLIGHT_SECONDS,
        }
    }
}

/// `native_engine.parse_engine_decision`: the last decision line in `text`.
pub fn parse_engine_decision(text: &str) -> Option<Object> {
    let mut found = None;
    for line in text.lines() {
        let Some(rest) = line.strip_prefix(DECISION_PREFIX) else {
            continue;
        };
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(rest) {
            if map.get("decision").map(Value::is_string).unwrap_or(false) {
                found = Some(map);
            }
        }
    }
    found
}

pub struct Preflight {
    pub ready: bool,
    pub error: String,
    pub engine_decision: Object,
    previous_engine_sha256: Option<String>,
}

impl Preflight {
    pub(crate) fn verify_storage_plan(&self, plan: &Value) -> Result<(), String> {
        if plan["backend"] == "sqlite" {
            return Ok(());
        }
        // Older CLIs reported a digest on deployment only. A "current" or
        // "kept" decision from those CLIs can only approve unchanged bytes.
        let decision = self.engine_decision.str_of("decision");
        if !self.ready
            || !matches!(
                decision,
                "current" | "kept" | "deployed-certified" | "deployed-uncertified"
            )
        {
            return Err("Storage preflight did not approve an engine".into());
        }
        let expected = match self.engine_decision.get("deployedBinarySha256") {
            Some(digest) => digest.as_str(),
            None if matches!(decision, "current" | "kept") => {
                self.previous_engine_sha256.as_deref()
            }
            None => None,
        }
        .filter(|sha| crate::certification::is_sha256(sha))
        .ok_or("Storage preflight did not establish an engine SHA-256")?;
        if plan["binarySha256"] != expected {
            return Err(format!(
                "Storage engine changed during preflight (expected {expected}, prepared {})",
                plan["binarySha256"]
            ));
        }
        Ok(())
    }
}

/// `run_frontend_preflight`. A successful native preparation may have
/// replaced the project's managed engine pin; the launch environment adopts
/// it when it still carried the old project value.
pub fn run_frontend_preflight(
    project: &Path,
    source_root: &Path,
    environment: &mut Env,
    operation: &str,
    parts: Parts,
    engine_override: Option<&Value>,
) -> Preflight {
    run_frontend_preflight_with_cancel(
        project,
        source_root,
        environment,
        operation,
        parts,
        engine_override,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn run_frontend_preflight_with_cancel(
    project: &Path,
    source_root: &Path,
    environment: &mut Env,
    operation: &str,
    parts: Parts,
    engine_override: Option<&Value>,
    cancel: Option<&AtomicBool>,
) -> Preflight {
    let parts = if parts != Parts::Frontend && configured_storage_connection(environment).is_some()
    {
        let deployment = if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            Err(
                "Worker artifact preparation was cancelled because a restart needs the generation."
                    .into(),
            )
        } else {
            deployment_storage_backend(project, environment)
        };
        if deployment.is_err() || parts == Parts::StorageEngine {
            return Preflight {
                ready: deployment.is_ok(),
                error: deployment.err().unwrap_or_default(),
                engine_decision: Object::new(),
                previous_engine_sha256: None,
            };
        }
        Parts::Frontend
    } else {
        parts
    };
    let Some(tofu) = crate::server_binary::discover_tofu(project, source_root, environment) else {
        return Preflight {
            ready: false,
            error: "tofu CLI is missing; build it with `cargo build --release -p tofu-cli`".into(),
            engine_decision: Object::new(),
            previous_engine_sha256: None,
        };
    };
    let mut child_environment = environment.clone();
    child_environment.insert("TOFU_MANAGED_BY".into(), MANAGED_PREFLIGHT_OWNER.into());
    // Older CLIs also read .env. An absent connection in the launch snapshot
    // must remain absent even with one of those preparation binaries.
    child_environment
        .entry("TOFU_STORAGE_CONNECTION_FILE".into())
        .or_default();
    child_environment.insert(
        "TOFU_PROJECT_PATH".into(),
        std::fs::canonicalize(project)
            .unwrap_or(project.to_path_buf())
            .to_string_lossy()
            .into_owned(),
    );
    let project_before =
        (parts != Parts::Frontend).then(|| read_dotenv(&project.join(".env")).unwrap_or_default());
    let label = if parts == Parts::StorageEngine {
        "storage engine preflight"
    } else {
        "frontend preflight"
    };
    crate::mlog!(Info, "{label} starting (operation={operation})");
    let started = now();
    let operation_text: String = if operation.is_empty() {
        "manager worker spawn".into()
    } else {
        operation.chars().take(120).collect()
    };
    let mut argv = vec![
        tofu.to_string_lossy().into_owned(),
        "ctl".into(),
        "prepare-frontend".into(),
        "--operation".into(),
        operation_text,
        "--parts".into(),
        parts.name().into(),
    ];
    if let Some(engine_override) = engine_override {
        argv.push("--uncertified-engine-override".into());
        argv.push(crate::json::python_compact_sorted(engine_override));
    }
    let previous_engine_sha256 = if parts != Parts::Frontend
        && deployment_storage_backend(project, environment).as_deref() == Ok("tofudb")
    {
        let binary = crate::native_engine::managed_engine_destination(project, environment);
        crate::fingerprint::cached_binary_sha256(project, &binary).ok()
    } else {
        None
    };
    let result = child::run(Spec {
        argv,
        cwd: project,
        environment: &child_environment,
        timeout: parts.timeout(),
        progress: Some("Preparing worker artifacts"),
        termination_grace: PREFLIGHT_TERMINATION_GRACE,
        failure_subject: "Worker artifact preparation",
        stdin: None,
        cancel,
    });
    let output = match result {
        Ok(output) => output,
        Err(error) => {
            let decision = parse_engine_decision(&error).unwrap_or_default();
            crate::mlog!(
                Error,
                "{label} failed after {:.1}s (operation={operation}): {error}",
                now() - started
            );
            let error = if error.is_empty() {
                "Worker artifact preparation cancelled".into()
            } else {
                error
            };
            return Preflight {
                ready: false,
                error,
                engine_decision: decision,
                previous_engine_sha256,
            };
        }
    };
    let decision = parse_engine_decision(&output.stdout)
        .or_else(|| parse_engine_decision(&output.stderr))
        .unwrap_or_default();
    restart_preparation::log_phases(&output.stderr);
    if let Some(project_before) = project_before.filter(|_| {
        matches!(
            decision.str_of("decision"),
            "deployed-certified" | "deployed-uncertified"
        )
    }) {
        let project_after = read_dotenv(&project.join(".env")).unwrap_or_default();
        adopt_prepared_engine_settings(environment, &project_before, &project_after);
    }
    crate::mlog!(
        Info,
        "{label} passed in {:.1}s (operation={operation})",
        now() - started
    );
    Preflight {
        ready: true,
        error: String::new(),
        engine_decision: decision,
        previous_engine_sha256,
    }
}

/// Adopt deployment settings updated by preflight when they came from the project.
pub fn adopt_prepared_engine_settings(
    environment: &mut Env,
    project_before: &Env,
    project_after: &Env,
) {
    for key in ["TOFUDB_BIN", "TOFUDB_EXPECTED_SHA256"] {
        if let Some(value) = project_after.get(key).filter(|value| !value.is_empty()) {
            let current = environment.get(key);
            if current.is_none() || current == project_before.get(key) {
                environment.insert(key.to_owned(), value.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_preflight_requires_an_affirmative_decision_even_with_the_right_digest() {
        let sha = "a".repeat(64);
        let plan = serde_json::json!({"binarySha256": sha});
        for decision in ["refused", "unknown", ""] {
            let preflight = super::Preflight {
                ready: true,
                error: String::new(),
                engine_decision: serde_json::from_value(serde_json::json!({
                    "decision": decision, "deployedBinarySha256": sha,
                }))
                .unwrap(),
                previous_engine_sha256: None,
            };
            assert!(preflight.verify_storage_plan(&plan).is_err());
        }
    }

    #[test]
    fn the_last_decision_line_wins_and_noise_is_ignored() {
        let text = "progress\nTOFU_ENGINE_DECISION {\"decision\":\"kept\",\"message\":\"a\"}\nTOFU_ENGINE_DECISION not-json\nTOFU_ENGINE_DECISION {\"decision\":\"refused\",\"message\":\"b\"}\n  TOFU_ENGINE_DECISION {\"decision\":\"indented\"}";
        let decision = parse_engine_decision(text).unwrap();
        assert_eq!(decision["decision"], "refused");
        assert_eq!(decision["message"], "b");
        assert!(parse_engine_decision("Worker artifact preparation failed (exit 1): TOFU_ENGINE_DECISION {\"decision\":\"x\"}").is_none());
    }

    #[test]
    fn parts_timeouts_compose_additively_and_names_match_cli_contract() {
        assert_eq!(Parts::All.name(), "all");
        assert_eq!(Parts::Frontend.name(), "frontend");
        assert_eq!(Parts::StorageEngine.name(), "storage-engine");
        assert_eq!(
            Parts::All.timeout(),
            Parts::Frontend.timeout() + Parts::StorageEngine.timeout()
        );
        assert!(Parts::StorageEngine.timeout() > Parts::Frontend.timeout());
        assert!(Parts::Frontend.timeout() > PREFLIGHT_TERMINATION_GRACE);
    }

    #[test]
    fn preflight_refuses_cleanly_when_tofu_cli_is_missing() {
        let dir = std::env::temp_dir().join(format!(
            "tofu-prep-missing-cli-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).expect("clean prior dir");
        }
        std::fs::create_dir_all(&dir).expect("create dir");

        let mut env = Env::new();
        env.insert(
            "TOFU_CLI_BINARY".into(),
            dir.join("nonexistent-tofu").to_string_lossy().into_owned(),
        );
        env.insert("PATH".into(), String::new());
        let outcome =
            run_frontend_preflight(&dir, &dir, &mut env, "restart", Parts::Frontend, None);
        assert!(!outcome.ready);
        assert!(
            outcome.error.contains("tofu CLI is missing"),
            "unexpected error: {}",
            outcome.error
        );
        assert!(outcome.engine_decision.is_empty());

        std::fs::remove_dir_all(&dir).expect("remove dir");
    }

    #[cfg(unix)]
    #[test]
    fn external_storage_skips_the_local_engine_and_keeps_frontend_preflight() {
        let dir = std::env::temp_dir().join(format!(
            "tofu-external-preflight-{}-{:?}",
            std::process::id(),
            std::thread::current().id(),
        ));
        std::fs::create_dir(&dir).unwrap();
        let fake_tofu = dir.join("fake-tofu");
        let recorded_call = dir.join("recorded-call");
        crate::write_executable(
            &fake_tofu,
            "#!/bin/sh\nprintf '%s\n' \"$6\" >> recorded-call\n[ \"$6\" = frontend ]\n",
        );
        let mut env = Env::from([
            ("TOFU_DATA_LAYOUT".into(), "intree".into()),
            (
                "TOFU_CLI_BINARY".into(),
                fake_tofu.to_string_lossy().into_owned(),
            ),
            (
                "TOFU_STORAGE_CONNECTION_FILE".into(),
                " external-connection.json ".into(),
            ),
        ]);

        let storage =
            run_frontend_preflight(&dir, &dir, &mut env, "start", Parts::StorageEngine, None);
        assert!(storage.ready, "{}", storage.error);
        assert!(storage.engine_decision.is_empty());
        assert!(!recorded_call.exists());
        assert!(storage
            .verify_storage_plan(&serde_json::json!({"binarySha256": "a".repeat(64)}))
            .is_err());

        let all = run_frontend_preflight(&dir, &dir, &mut env, "start", Parts::All, None);
        assert!(all.ready, "{}", all.error);
        assert!(all.engine_decision.is_empty());
        assert_eq!(
            std::fs::read_to_string(&recorded_call).unwrap(),
            "frontend\n"
        );

        env.insert("TOFU_DEPLOYMENT_MODE".into(), "invalid".into());
        let invalid = run_frontend_preflight(&dir, &dir, &mut env, "start", Parts::All, None);
        assert!(!invalid.ready);
        assert!(invalid.error.contains("TOFU_DEPLOYMENT_MODE"));
        env.remove("TOFU_DEPLOYMENT_MODE");

        let cancelled = run_frontend_preflight_with_cancel(
            &dir,
            &dir,
            &mut env,
            "start",
            Parts::StorageEngine,
            None,
            Some(&AtomicBool::new(true)),
        );
        assert!(!cancelled.ready);
        assert!(cancelled.error.contains("was cancelled"));

        env.insert("TOFU_STORAGE_CONNECTION_FILE".into(), " ".into());
        let local =
            run_frontend_preflight(&dir, &dir, &mut env, "start", Parts::StorageEngine, None);
        assert!(!local.ready);
        assert_eq!(
            std::fs::read_to_string(&recorded_call).unwrap(),
            "frontend\nstorage-engine\n"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn preflight_passes_parts_operation_override_and_adopts_dotenv_pins() {
        let dir = std::env::temp_dir().join(format!(
            "tofu-prep-adopt-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).expect("clean prior dir");
        }
        std::fs::create_dir_all(&dir).expect("create dir");
        let canonical = std::fs::canonicalize(&dir).expect("canonicalize");

        // Pre-existing .env pin for TOFUDB_BIN; operator overrides TOFUDB_EXPECTED_SHA256.
        std::fs::write(
            dir.join(".env"),
            "TOFUDB_BIN=/old/tofu-db\nTOFUDB_EXPECTED_SHA256=old-pin\n",
        )
        .expect("write initial .env");

        let record_file = dir.join("recorded-call.txt");
        let fake_tofu = dir.join("fake-tofu");
        let script = format!(
            "#!/bin/sh\n\
             printf 'PROJECT=%s\\n' \"$TOFU_PROJECT_PATH\" > '{rec}'\n\
             for arg in \"$@\"; do printf 'ARG=%s\\n' \"$arg\" >> '{rec}'; done\n\
             printf 'TOFUDB_BIN=/new/tofu-db\\nTOFUDB_EXPECTED_SHA256=new-pin\\n' > '{dotenv}'\n\
             printf 'TOFU_ENGINE_PROGRESS {{\"phase\":\"checking\"}}\\n' >&2\n\
             printf 'TOFU_ENGINE_DECISION {{\"decision\":\"deployed-certified\",\"message\":\"certified\"}}\\n' >&2\n\
             set -u\n\
             printf 'OWNER=%s\\nCONNECTION=%s\\n' \"$TOFU_MANAGED_BY\" \"$TOFU_STORAGE_CONNECTION_FILE\" >> '{rec}'\n\
             exit 0\n",
            rec = record_file.display(),
            dotenv = dir.join(".env").display(),
        );
        crate::write_executable(&fake_tofu, &script);

        let mut env = Env::new();
        env.insert(
            "TOFU_CLI_BINARY".into(),
            fake_tofu.to_string_lossy().into_owned(),
        );
        // Matches prior .env -> should be updated to /new/tofu-db.
        env.insert("TOFUDB_BIN".into(), "/old/tofu-db".into());
        // Differs from prior .env -> explicit operator pin must be preserved.
        env.insert("TOFUDB_EXPECTED_SHA256".into(), "operator-override".into());

        let long_op = "x".repeat(150);
        let override_val = serde_json::json!({"reason": "bench", "sha256": "abc"});
        let outcome = run_frontend_preflight(
            &dir,
            &dir,
            &mut env,
            &long_op,
            Parts::StorageEngine,
            Some(&override_val),
        );
        assert!(outcome.ready, "preflight failed: {}", outcome.error);
        assert_eq!(outcome.error, "");
        assert_eq!(outcome.engine_decision["decision"], "deployed-certified");
        assert_eq!(outcome.engine_decision["message"], "certified");
        assert_eq!(
            env.get("TOFUDB_BIN").map(String::as_str),
            Some("/new/tofu-db"),
            "env matching prior .env must adopt the newly prepared pin"
        );
        assert_eq!(
            env.get("TOFUDB_EXPECTED_SHA256").map(String::as_str),
            Some("operator-override"),
            "explicit env differing from prior .env must not be clobbered"
        );

        let recorded = std::fs::read_to_string(&record_file).expect("read recorded call");
        let lines: Vec<&str> = recorded.lines().collect();
        assert_eq!(lines[0], format!("PROJECT={}", canonical.display()));
        assert_eq!(lines[1], "ARG=ctl");
        assert_eq!(lines[2], "ARG=prepare-frontend");
        assert_eq!(lines[3], "ARG=--operation");
        assert_eq!(lines[4], format!("ARG={}", "x".repeat(120)));
        assert_eq!(lines[5], "ARG=--parts");
        assert_eq!(lines[6], "ARG=storage-engine");
        assert_eq!(lines[7], "ARG=--uncertified-engine-override");
        assert_eq!(lines[8], "ARG={\"reason\": \"bench\", \"sha256\": \"abc\"}");
        assert_eq!(lines[9], format!("OWNER={MANAGED_PREFLIGHT_OWNER}"));
        assert_eq!(lines[10], "CONNECTION=");

        // Empty operation defaults to "manager worker spawn" and adopts missing env key.
        env.remove("TOFUDB_BIN");
        let second = run_frontend_preflight(&dir, &dir, &mut env, "", Parts::All, None);
        assert!(second.ready, "second preflight failed: {}", second.error);
        assert_eq!(
            env.get("TOFUDB_BIN").map(String::as_str),
            Some("/new/tofu-db")
        );
        let recorded2 = std::fs::read_to_string(&record_file).expect("read second call");
        assert!(
            recorded2.contains("ARG=manager worker spawn\nARG=--parts\nARG=all"),
            "{recorded2}"
        );

        std::fs::remove_dir_all(&dir).expect("remove dir");
    }

    #[cfg(unix)]
    #[test]
    fn preflight_surfaces_failure_decision_and_honors_cancellation() {
        let dir = std::env::temp_dir().join(format!(
            "tofu-prep-fail-cancel-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).expect("clean prior dir");
        }
        std::fs::create_dir_all(&dir).expect("create dir");

        let failing_tofu = dir.join("failing-tofu");
        crate::write_executable(
            &failing_tofu,
            "#!/bin/sh\nprintf 'engine certification failed\\nTOFU_ENGINE_DECISION {\"decision\":\"refused\",\"message\":\"digest mismatch\"}\\n' >&2\nexit 1\n",
        );

        let mut env = Env::new();
        env.insert(
            "TOFU_CLI_BINARY".into(),
            failing_tofu.to_string_lossy().into_owned(),
        );
        let failed =
            run_frontend_preflight(&dir, &dir, &mut env, "restart", Parts::StorageEngine, None);
        assert!(!failed.ready);
        assert!(
            failed.error.contains("Worker artifact preparation"),
            "unexpected failure message: {}",
            failed.error
        );
        assert_eq!(failed.engine_decision["decision"], "refused");
        assert_eq!(failed.engine_decision["message"], "digest mismatch");

        // Pre-cancelled token aborts without waiting for a blocking child.
        let sleeping_tofu = dir.join("sleeping-tofu");
        crate::write_executable(&sleeping_tofu, "#!/bin/sh\nexec sleep 60\n");
        env.insert(
            "TOFU_CLI_BINARY".into(),
            sleeping_tofu.to_string_lossy().into_owned(),
        );
        let cancel = AtomicBool::new(true);
        let cancelled = run_frontend_preflight_with_cancel(
            &dir,
            &dir,
            &mut env,
            "prewarm",
            Parts::Frontend,
            None,
            Some(&cancel),
        );
        assert!(!cancelled.ready);
        assert!(
            cancelled.error.to_lowercase().contains("cancel"),
            "expected cancellation message, got: {}",
            cancelled.error
        );

        std::fs::remove_dir_all(&dir).expect("remove dir");
    }
}
