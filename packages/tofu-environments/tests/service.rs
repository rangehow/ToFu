//! Exercise the actual Rust provider SDK, including the external-write race.

use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Barrier, OnceLock};
use std::time::Duration;
use tofu_environments::repository::{
    Actor, MemoryRepository, OperationRepository, VersionedOperation,
};
use tofu_environments::service::{
    EnvironmentProvider, EnvironmentProviders, EnvironmentService, ReadStage, WriteFailure,
    WriteReceipt, WriteStage,
};
use tofu_ops_tools::error::{RpcError, RpcResult};

#[derive(Default)]
struct Provider {
    writes: AtomicUsize,
    lose_write_reply: AtomicBool,
    changed: AtomicBool,
    barrier: OnceLock<Barrier>,
}

impl EnvironmentProviders for Provider {
    fn resolve(&self, _: &Actor, name: &str) -> RpcResult<&dyn EnvironmentProvider> {
        if name != "fixture" {
            return Err(RpcError::value_error("Unknown fixture provider"));
        }
        Ok(self)
    }
}

impl EnvironmentProvider for Provider {
    fn operation_timeout(&self) -> Duration {
        Duration::from_secs(20)
    }

    fn catalog(&self, _: &Actor, project: &str, query: &str) -> RpcResult<Value> {
        Ok(json!({"project":project,"query":query,"items":[]}))
    }

    fn validate(&self, _: &Actor, _: &Value) -> RpcResult<Value> {
        if let Some(barrier) = self.barrier.get() {
            barrier.wait();
        }
        Ok(json!({"revision":if self.changed.load(Ordering::SeqCst) {2} else {1}}))
    }

    fn apply(
        &self,
        _: &Actor,
        _: &str,
        _: &Value,
        stage: WriteStage<'_>,
    ) -> Result<WriteReceipt, WriteFailure> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        if self.lose_write_reply.swap(false, Ordering::SeqCst) {
            return Err(WriteFailure {
                code: "external_outcome_unknown",
                uncertain: true,
            });
        }
        Ok(match stage {
            WriteStage::CreateImage => WriteReceipt::Image("image-1".into()),
            WriteStage::StartBuild { image, admission } => {
                assert_eq!(image, "image-1");
                assert_eq!(admission, &json!({"revision":1}));
                WriteReceipt::BuildStarted
            }
            WriteStage::CreateWorkspace { image } => {
                assert_eq!(image, "image-1");
                WriteReceipt::Workspace("workspace-1".into())
            }
            WriteStage::ActivateWorkspace { workspace } => {
                assert_eq!(workspace, "workspace-1");
                WriteReceipt::Activated(true)
            }
        })
    }

    fn observe(&self, _: &Actor, _: &str, _: &Value, stage: ReadStage<'_>) -> RpcResult<Value> {
        Ok(match stage {
            ReadStage::Build { image } => {
                assert_eq!(image, "image-1");
                json!({"state":"ready"})
            }
            ReadStage::Activation { workspace } => {
                assert_eq!(workspace, "workspace-1");
                json!({"state":"ready","connection":{"workspace":"workspace-1"}})
            }
            ReadStage::Reconcile { record } => {
                assert_eq!(record["uncertain_phase"], "creating_image");
                json!({"phase":"image_created","image_id":"image-1"})
            }
        })
    }
}

fn spec() -> Value {
    json!({
        "profile":"project_development","project":"fixture",
        "image":{"name":"fixture","base":"alpine:fixture","instructions":"RUN true"},
        "workspace":{"name":"dev","cpu":1,"memory_gib":1},
    })
}

fn apply(service: &EnvironmentService<'_>, actor: &Actor, plan: &Value) -> RpcResult<Value> {
    service.apply(
        actor,
        plan["operation_id"].as_str().unwrap(),
        plan["plan_hash"].as_str().unwrap(),
        &plan["plan"],
        |bound, seal| Ok(bound.scope() == actor.scope() && seal == plan["plan_hash"]),
    )
}

#[test]
fn exact_approved_environment_advances_one_owned_stage_at_a_time() {
    let root = tempfile::tempdir().unwrap();
    let actor = Actor::new(7, "tenant".into(), root.path()).unwrap();
    let store = MemoryRepository::default();
    let provider = Provider::default();
    let service = EnvironmentService::new(&store, &provider);
    let plan = service.plan(&actor, "fixture", &spec(), "one").unwrap();
    let op = plan["operation_id"].as_str().unwrap();
    assert_eq!(plan["durable"], false);
    assert_eq!(
        service.plan(&actor, "fixture", &spec(), "one").unwrap(),
        plan
    );
    assert_eq!(
        service
            .catalog(&actor, "fixture", "fixture", "query")
            .unwrap()["query"],
        "query"
    );

    for other in [
        Actor::new(8, "tenant".into(), root.path()).unwrap(),
        Actor::new(7, "other".into(), root.path()).unwrap(),
    ] {
        assert_eq!(
            service.status(&other, op).unwrap_err().code.as_deref(),
            Some("not_found")
        );
    }
    let other_root = tempfile::tempdir().unwrap();
    let other = Actor::new(7, "tenant".into(), other_root.path()).unwrap();
    assert_eq!(
        service.status(&other, op).unwrap_err().code.as_deref(),
        Some("scope_changed")
    );
    let never = |_| -> bool { panic!("Approval should not run for a changed plan") };
    assert!(service
        .apply(
            &actor,
            op,
            plan["plan_hash"].as_str().unwrap(),
            &json!({"changed":true}),
            |_, _| Ok(never(()))
        )
        .is_err());
    assert_eq!(provider.writes.load(Ordering::SeqCst), 0);
    provider.changed.store(true, Ordering::SeqCst);
    assert_eq!(
        apply(&service, &actor, &plan).unwrap_err().code.as_deref(),
        Some("provider_changed")
    );
    assert_eq!(provider.writes.load(Ordering::SeqCst), 0);
    provider.changed.store(false, Ordering::SeqCst);
    assert_eq!(
        apply(&service, &actor, &plan).unwrap()["phase"],
        "image_created"
    );
    assert_eq!(apply(&service, &actor, &plan).unwrap()["phase"], "building");
    assert_eq!(service.status(&actor, op).unwrap()["phase"], "image_ready");
    assert_eq!(
        apply(&service, &actor, &plan).unwrap()["phase"],
        "workspace_created"
    );
    assert_eq!(
        apply(&service, &actor, &plan).unwrap()["phase"],
        "activating"
    );
    let ready = service.status(&actor, op).unwrap();
    assert_eq!(ready["phase"], "ready");
    assert_eq!(ready["connection"]["workspace"], "workspace-1");
    assert_eq!(provider.writes.load(Ordering::SeqCst), 4);
}

#[test]
fn concurrent_apply_and_lost_reply_never_repeat_the_provider_write() {
    let root = tempfile::tempdir().unwrap();
    let actor = Actor::new(7, "tenant".into(), root.path()).unwrap();
    let store = MemoryRepository::default();
    let provider = Provider::default();
    let service = EnvironmentService::new(&store, &provider);
    let plan = service
        .plan(&actor, "fixture", &spec(), "concurrent")
        .unwrap();
    provider.lose_write_reply.store(true, Ordering::SeqCst);
    provider.barrier.set(Barrier::new(2)).unwrap();
    let results = std::thread::scope(|scope| {
        let first = scope.spawn(|| apply(&service, &actor, &plan));
        let second = scope.spawn(|| apply(&service, &actor, &plan));
        [first.join().unwrap(), second.join().unwrap()]
    });
    assert!(results
        .iter()
        .any(|result| result.as_ref().is_ok_and(|row| row["phase"] == "uncertain")));
    assert!(results.iter().any(|result| result
        .as_ref()
        .is_err_and(|problem| problem.code.as_deref() == Some("conflict"))));
    assert_eq!(
        apply(&service, &actor, &plan).unwrap()["phase"],
        "uncertain"
    );
    let restarted = EnvironmentService::new(&store, &provider);
    let reconciled = restarted
        .status(&actor, plan["operation_id"].as_str().unwrap())
        .unwrap();
    assert_eq!(reconciled["phase"], "image_created");
    assert_eq!(provider.writes.load(Ordering::SeqCst), 1);
}

struct LoseSettlement(MemoryRepository);

impl OperationRepository for LoseSettlement {
    fn durable(&self) -> bool {
        false
    }
    fn get(&self, actor: &Actor, operation: &str) -> RpcResult<Option<VersionedOperation>> {
        self.0.get(actor, operation)
    }
    fn put(
        &self,
        actor: &Actor,
        operation: &str,
        version: u64,
        value: &Value,
    ) -> RpcResult<VersionedOperation> {
        if value["phase"] == "image_created" {
            return Err(RpcError::runtime_error("Injected checkpoint loss"));
        }
        self.0.put(actor, operation, version, value)
    }
}

#[test]
fn settlement_failure_keeps_the_cas_claim_until_readback() {
    let root = tempfile::tempdir().unwrap();
    let actor = Actor::new(7, "tenant".into(), root.path()).unwrap();
    let store = LoseSettlement(MemoryRepository::default());
    let provider = Provider::default();
    let service = EnvironmentService::new(&store, &provider);
    let plan = service
        .plan(&actor, "fixture", &spec(), "lost-checkpoint")
        .unwrap();
    let operation = plan["operation_id"].as_str().unwrap();
    assert!(apply(&service, &actor, &plan).is_err());
    assert_eq!(
        apply(&service, &actor, &plan).unwrap()["phase"],
        "creating_image"
    );
    assert_eq!(
        service.status(&actor, operation).unwrap()["phase"],
        "creating_image"
    );
    let VersionedOperation { version, mut value } = store.get(&actor, operation).unwrap().unwrap();
    value["claim_until"] = json!(0);
    value["uncertain_phase"] = json!("creating_image");
    store.0.put(&actor, operation, version, &value).unwrap();
    let recovered = EnvironmentService::new(&store.0, &provider)
        .status(&actor, operation)
        .unwrap();
    assert_eq!(recovered["phase"], "image_created");
    assert_eq!(provider.writes.load(Ordering::SeqCst), 1);
}
