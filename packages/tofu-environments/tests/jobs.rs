//! Batch admission, claim, reconciliation, cancellation and terminal evidence.

use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Barrier, OnceLock};
use tofu_environments::jobs::{JobProvider, JobProviders, JobService};
use tofu_environments::repository::{Actor, MemoryRepository};
use tofu_environments::service::WriteFailure;
use tofu_ops_tools::error::{RpcError, RpcResult};

#[derive(Default)]
struct Provider {
    validates: OnceLock<Barrier>,
    submits: AtomicUsize,
    cancels: AtomicUsize,
    reconciled: AtomicBool,
    known_exit: AtomicBool,
    terminal_cancel: AtomicBool,
    #[cfg(target_os = "linux")]
    output: std::sync::Mutex<Vec<u8>>,
}

impl JobProvider for Provider {
    fn catalog(&self, _: &Actor) -> RpcResult<Value> {
        Ok(json!({}))
    }

    fn validate(&self, _: &Actor, _: &str, _: &Value) -> RpcResult<Value> {
        if let Some(barrier) = self.validates.get() {
            barrier.wait();
        }
        Ok(json!({"contract":"fixture-v1"}))
    }

    fn submit(&self, _: &Actor, _: &str, _: &Value, _: &Value) -> Result<Value, WriteFailure> {
        self.submits.fetch_add(1, Ordering::SeqCst);
        Err(WriteFailure {
            code: "lost_submit_receipt",
            uncertain: true,
        })
    }

    fn cancel(&self, _: &Actor, _: &str, reference: &Value) -> Result<(), WriteFailure> {
        assert_eq!(reference["id"], "owned");
        self.cancels.fetch_add(1, Ordering::SeqCst);
        Err(WriteFailure {
            code: "lost_cancel_receipt",
            uncertain: true,
        })
    }

    fn status(&self, _: &Actor, _: &str, reference: &Value) -> RpcResult<Value> {
        assert_eq!(reference["id"], "owned");
        if self.terminal_cancel.load(Ordering::SeqCst) {
            return Ok(json!({"state":"cancelled","exit_code":null}));
        }
        let exit = self.known_exit.load(Ordering::SeqCst).then_some(0);
        Ok(json!({"state":"succeeded","exit_code":exit}))
    }

    #[cfg(target_os = "linux")]
    fn open_output(
        &self,
        _: &Actor,
        _: &str,
        reference: &Value,
        name: &str,
    ) -> RpcResult<Box<dyn std::io::Read>> {
        assert_eq!(reference["id"], "owned");
        assert_eq!(name, "nested/output.json");
        Ok(Box::new(std::io::Cursor::new(
            self.output.lock().unwrap().clone(),
        )))
    }

    fn reconcile(&self, _: &Actor, operation: &str, record: &Value) -> RpcResult<Option<Value>> {
        assert_eq!(record["operation_id"], operation);
        Ok(self
            .reconciled
            .load(Ordering::SeqCst)
            .then(|| json!({"kind":"fixture","id":"owned"})))
    }
}

impl JobProviders for Provider {
    fn resolve(&self, _: &Actor, provider: &str) -> RpcResult<&dyn JobProvider> {
        if provider != "fixture" {
            return Err(RpcError::value_error("unknown provider"));
        }
        Ok(self)
    }
}

fn specification() -> Value {
    json!({
        "version":1, "project":"owned", "command":["true"],
        "source":{"sha256":"a".repeat(64),"uri":"artifact:source"},
        "resources":{"cpu":1,"memory_gib":1,"gpu_count":0},
        "limits":{"runtime_seconds":60,"gpu_seconds":0,"result_bytes":1024},
        "outputs":["output.json"],"provider_options":{},
    })
}

fn approve(_: &Actor, _: &str) -> RpcResult<bool> {
    Ok(true)
}

#[test]
fn a_lost_submit_can_only_recover_by_owned_readback() {
    let root = tempfile::tempdir().unwrap();
    let actor = Actor::new(7, "3".into(), root.path()).unwrap();
    let other_tenant = Actor::new(7, "4".into(), root.path()).unwrap();
    let repository = MemoryRepository::default();
    let provider = Provider::default();
    let service = JobService::new(&repository, &provider);
    let planned = service
        .plan(&actor, "fixture", &specification(), "lost-reply")
        .unwrap();
    let id = planned["operation_id"].as_str().unwrap();
    let hash = planned["plan_hash"].as_str().unwrap();
    let plan = &planned["plan"];
    assert_eq!(
        service
            .inspect(&other_tenant, id)
            .unwrap_err()
            .code
            .as_deref(),
        Some("not_found")
    );
    let mut forged = plan.clone();
    forged["spec"]["command"] = json!(["different"]);
    let denied = service
        .submit(
            &actor,
            id,
            hash,
            &forged,
            |_, _| panic!("checked the wrong preview"),
            || Ok(true),
        )
        .unwrap_err();
    assert_eq!(denied.code.as_deref(), Some("approval_required"));

    provider.validates.set(Barrier::new(2)).unwrap();
    std::thread::scope(|threads| {
        let submit = || service.submit(&actor, id, hash, plan, approve, || Ok(true));
        let first = threads.spawn(submit);
        submit().unwrap();
        first.join().unwrap().unwrap();
    });
    assert_eq!(provider.submits.load(Ordering::SeqCst), 1);
    assert_eq!(service.status(&actor, id).unwrap()["phase"], "uncertain");
    provider.reconciled.store(true, Ordering::SeqCst);
    assert_eq!(
        service.reconcile_reference(&actor, id).unwrap()["phase"],
        "queued"
    );
    assert_eq!(
        service.status(&actor, id).unwrap_err().code.as_deref(),
        Some("provider_protocol")
    );
    assert_eq!(service.inspect(&actor, id).unwrap()["phase"], "queued");
    provider.known_exit.store(true, Ordering::SeqCst);
    assert_eq!(service.status(&actor, id).unwrap()["phase"], "succeeded");
    assert_eq!(
        service
            .submit(&actor, id, hash, plan, approve, || Ok(true))
            .unwrap()["phase"],
        "succeeded"
    );
    assert_eq!(provider.submits.load(Ordering::SeqCst), 1);
}

#[test]
fn cancel_intent_survives_an_unknown_submit_and_advances_only_once() {
    let root = tempfile::tempdir().unwrap();
    let actor = Actor::new(7, String::new(), root.path()).unwrap();
    let repository = MemoryRepository::default();
    let provider = Provider::default();
    let service = JobService::new(&repository, &provider);
    let planned = service
        .plan(&actor, "fixture", &specification(), "cancel-later")
        .unwrap();
    let id = planned["operation_id"].as_str().unwrap();
    let hash = planned["plan_hash"].as_str().unwrap();
    let plan = &planned["plan"];
    service
        .submit(&actor, id, hash, plan, approve, || Ok(true))
        .unwrap();
    let requested = service.cancel(&actor, id, hash, plan, approve).unwrap();
    assert_eq!(requested["cancellation"]["state"], "requested");
    assert_eq!(provider.cancels.load(Ordering::SeqCst), 0);
    provider.reconciled.store(true, Ordering::SeqCst);
    let record = service.reconcile_reference(&actor, id).unwrap();
    assert_eq!(record["cancellation"]["state"], "requested");
    assert_eq!(provider.cancels.load(Ordering::SeqCst), 0);

    let outcome = service.progress_cancellation(&actor, id).unwrap();
    assert_eq!(outcome["phase"], "cancel_uncertain");
    assert_eq!(
        service.progress_cancellation(&actor, id).unwrap()["phase"],
        "cancel_uncertain"
    );
    assert_eq!(provider.cancels.load(Ordering::SeqCst), 1);
    provider.terminal_cancel.store(true, Ordering::SeqCst);
    assert_eq!(service.status(&actor, id).unwrap()["phase"], "cancelled");
}

#[test]
fn revoked_post_claim_admission_never_reaches_the_provider() {
    let root = tempfile::tempdir().unwrap();
    let actor = Actor::new(7, String::new(), root.path()).unwrap();
    let repository = MemoryRepository::default();
    let provider = Provider::default();
    let service = JobService::new(&repository, &provider);
    let planned = service
        .plan(&actor, "fixture", &specification(), "revocation")
        .unwrap();
    let id = planned["operation_id"].as_str().unwrap();
    let hash = planned["plan_hash"].as_str().unwrap();
    let calls = AtomicUsize::new(0);
    let failure = service
        .submit(&actor, id, hash, &planned["plan"], approve, || {
            Ok(calls.fetch_add(1, Ordering::SeqCst) == 0)
        })
        .unwrap_err();
    assert_eq!(failure.code.as_deref(), Some("submission_aborted"));
    assert_eq!(service.inspect(&actor, id).unwrap()["phase"], "failed");
    assert_eq!(provider.submits.load(Ordering::SeqCst), 0);
}

#[cfg(target_os = "linux")]
#[test]
fn collection_publishes_only_complete_sealed_results_under_the_owned_project() {
    let root = tempfile::tempdir().unwrap();
    let actor = Actor::new(7, String::new(), root.path()).unwrap();
    let repository = MemoryRepository::default();
    let provider = Provider::default();
    let service = JobService::new(&repository, &provider);
    let mut specification = specification();
    specification["outputs"] = json!(["nested/output.json"]);
    let planned = service
        .plan(&actor, "fixture", &specification, "collect")
        .unwrap();
    let id = planned["operation_id"].as_str().unwrap();
    let hash = planned["plan_hash"].as_str().unwrap();
    assert_eq!(
        service.collect(&actor, id).unwrap_err().code.as_deref(),
        Some("job_not_succeeded")
    );
    service
        .submit(&actor, id, hash, &planned["plan"], approve, || Ok(true))
        .unwrap();
    provider.reconciled.store(true, Ordering::SeqCst);
    provider.known_exit.store(true, Ordering::SeqCst);
    assert_eq!(service.status(&actor, id).unwrap()["phase"], "succeeded");

    *provider.output.lock().unwrap() = vec![b'a'; 1025];
    assert_eq!(
        service.collect(&actor, id).unwrap_err().code.as_deref(),
        Some("result_limit")
    );
    assert!(service.inspect(&actor, id).unwrap()["outputs"].is_null());
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);

    *provider.output.lock().unwrap() = b"approved".to_vec();
    let first = service.collect(&actor, id).unwrap();
    assert_eq!(
        first["outputs"][0],
        json!({
            "name":"nested/output.json","bytes":8,
            "sha256":format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(b"approved")),
        })
    );
    let dir = std::path::Path::new(first["directory"].as_str().unwrap());
    assert_eq!(dir.parent(), Some(actor.project_root()));
    assert_eq!(
        std::fs::read(dir.join("nested/output.json")).unwrap(),
        b"approved"
    );

    let repeated = service.collect(&actor, id).unwrap();
    assert_eq!(repeated["outputs"], first["outputs"]);
    *provider.output.lock().unwrap() = b"tampered".to_vec();
    assert_eq!(
        service.collect(&actor, id).unwrap_err().code.as_deref(),
        Some("output_changed")
    );
    assert_eq!(
        std::fs::read(dir.join("nested/output.json")).unwrap(),
        b"approved"
    );
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 2);
}
