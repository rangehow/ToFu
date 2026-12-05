//! Drive the native environment workflow through its provider and CAS
//! repository ports. External writes follow exact approval and durable claim.

use crate::repository::{error, Actor, OperationRepository, VersionedOperation};
use serde_json::{json, Value};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tofu_ops_tools::environments::contracts::validate_snapshot;
use tofu_ops_tools::environments::service::{
    service_apply_transition, service_plan_record, service_status_transition,
    service_validate_catalog, service_verify_record, service_view,
};
use tofu_ops_tools::error::RpcResult;

pub enum WriteStage<'a> {
    CreateImage,
    StartBuild {
        image: &'a str,
        admission: &'a Value,
    },
    CreateWorkspace {
        image: &'a str,
    },
    ActivateWorkspace {
        workspace: &'a str,
    },
}

pub enum WriteReceipt {
    Image(String),
    BuildStarted,
    Workspace(String),
    Activated(bool),
}

pub struct WriteFailure {
    pub code: &'static str,
    pub uncertain: bool,
}

pub enum ReadStage<'a> {
    Build { image: &'a str },
    Activation { workspace: &'a str },
    Reconcile { record: &'a Value },
}

pub trait EnvironmentProvider: Send + Sync {
    fn operation_timeout(&self) -> Duration;
    fn catalog(&self, actor: &Actor, project: &str, query: &str) -> RpcResult<Value>;
    fn validate(&self, actor: &Actor, specification: &Value) -> RpcResult<Value>;
    fn apply(
        &self,
        actor: &Actor,
        operation: &str,
        specification: &Value,
        stage: WriteStage<'_>,
    ) -> Result<WriteReceipt, WriteFailure>;
    fn observe(
        &self,
        actor: &Actor,
        operation: &str,
        specification: &Value,
        stage: ReadStage<'_>,
    ) -> RpcResult<Value>;
}

pub trait EnvironmentProviders: Send + Sync {
    fn resolve(&self, actor: &Actor, provider: &str) -> RpcResult<&dyn EnvironmentProvider>;
}

pub struct EnvironmentService<'a> {
    repository: &'a dyn OperationRepository,
    providers: &'a dyn EnvironmentProviders,
}

impl<'a> EnvironmentService<'a> {
    pub fn new(
        repository: &'a dyn OperationRepository,
        providers: &'a dyn EnvironmentProviders,
    ) -> Self {
        Self {
            repository,
            providers,
        }
    }

    pub fn catalog(
        &self,
        actor: &Actor,
        provider: &str,
        project: &str,
        query: &str,
    ) -> RpcResult<Value> {
        service_validate_catalog(&json!({"mode":"query","project":project,"query":query}))?;
        let result = self
            .providers
            .resolve(actor, provider)?
            .catalog(actor, project, query)?;
        service_validate_catalog(&json!({"mode":"result","result":result}))
    }

    pub fn plan(
        &self,
        actor: &Actor,
        provider_id: &str,
        spec: &Value,
        request_id: &str,
    ) -> RpcResult<Value> {
        let parsed = service_plan_record(
            &json!({"mode":"validate","provider_id":provider_id,"spec":spec,"request_id":request_id}),
        )?;
        let clean_spec = &parsed["clean_spec"];
        let evidence = self
            .providers
            .resolve(actor, provider_id)?
            .validate(actor, clean_spec)?;
        let built = service_plan_record(&json!({
            "mode":"build","provider_id":provider_id,"clean_spec":clean_spec,"evidence":evidence,
            "project_root":actor.project_root(),"scope":actor.scope(),"request_id":request_id,
        }))?;
        let operation = field(&built, "operation_id")?;
        let existing = match self.repository.get(actor, operation)? {
            Some(row) => Some(row),
            None => match self.repository.put(actor, operation, 0, &built["record"]) {
                Ok(row) => return self.view(&row.value),
                Err(problem) if problem.code.as_deref() == Some("conflict") => {
                    self.repository.get(actor, operation)?
                }
                Err(problem) => return Err(problem),
            },
        };
        let row = existing.ok_or_else(|| error("conflict", "Operation changed concurrently"))?;
        let record = self.verify(actor, operation, &row.value)?;
        if record["plan_hash"] != built["plan_hash"] {
            return Err(error(
                "request_conflict",
                "Request ID already names a different plan",
            ));
        }
        self.view(&record)
    }

    pub fn apply(
        &self,
        actor: &Actor,
        operation: &str,
        plan_hash: &str,
        approved_plan: &Value,
        authorize: impl FnOnce(&Actor, &str) -> RpcResult<bool>,
    ) -> RpcResult<Value> {
        let VersionedOperation {
            version,
            value: record,
        } = self.load(actor, operation)?;
        service_apply_transition(&json!({
            "mode":"check_approval","record":record,"plan_hash":plan_hash,"approved_plan":approved_plan,
        }))?;
        if !authorize(actor, plan_hash)? {
            return Err(error(
                "approval_required",
                "Exact plan authorization is required",
            ));
        }
        let decision = service_apply_transition(&json!({"mode":"plan_stage","record":record}))?;
        if decision["action"] == "noop" {
            return self.view(&record);
        }
        let provider = self
            .providers
            .resolve(actor, field(&record["plan"], "provider")?)?;
        let specification = &record["plan"]["spec"];
        let phase = field(&decision, "phase")?;
        let stage = match phase {
            "planned" => WriteStage::CreateImage,
            "image_created" => WriteStage::StartBuild {
                image: field(&record, "image_id")?,
                admission: &record["plan"]["evidence"],
            },
            "image_ready" => WriteStage::CreateWorkspace {
                image: field(&record, "image_id")?,
            },
            "workspace_created" => WriteStage::ActivateWorkspace {
                workspace: field(&record, "workspace_id")?,
            },
            _ => return Err(error("invalid_operation", "The work has no declared stage")),
        };
        let claim = service_apply_transition(&json!({
            "mode":"prepare_claim","record":record,"revalidated_evidence":provider.validate(actor,specification)?,
            "inflight":decision["inflight"],"now":now(),"operation_timeout":provider.operation_timeout().as_secs_f64(),
        }))?;
        let claimed = self
            .repository
            .put(actor, operation, version, &claim["record"])?;
        let mut settle = json!({
            "mode":"settle","record":claimed.value,"phase":phase,"inflight":decision["inflight"],"done":decision["done"],
        });
        match (
            phase,
            provider.apply(actor, operation, specification, stage),
        ) {
            ("planned", Ok(WriteReceipt::Image(image))) => settle["image_id"] = json!(image),
            ("image_created", Ok(WriteReceipt::BuildStarted)) => {}
            ("image_ready", Ok(WriteReceipt::Workspace(workspace))) => {
                settle["workspace_id"] = json!(workspace)
            }
            ("workspace_created", Ok(WriteReceipt::Activated(ready))) => {
                settle["activated"] = json!(ready)
            }
            (_, Err(problem)) => {
                settle["error"] = json!({
                    "is_env_error":true,"code":problem.code,"uncertain":problem.uncertain,
                })
            }
            (_, Ok(_)) => {
                settle["error"] = json!({
                    "is_env_error":true,"code":"provider_protocol","uncertain":true,
                })
            }
        }
        let updated = service_apply_transition(&settle)?;
        let row = self
            .repository
            .put(actor, operation, claimed.version, &updated["record"])?;
        self.view(&row.value)
    }

    pub fn status(&self, actor: &Actor, operation: &str) -> RpcResult<Value> {
        let VersionedOperation {
            version,
            value: record,
        } = self.load(actor, operation)?;
        let decision =
            service_status_transition(&json!({"mode":"decide","record":record,"now":now()}))?;
        let stage = match decision["action"].as_str() {
            Some("noop") => return self.view(&record),
            Some("reconcile") => ReadStage::Reconcile { record: &record },
            Some("poll") if decision["phase"] == "building" => ReadStage::Build {
                image: field(&record, "image_id")?,
            },
            Some("poll") if decision["phase"] == "activating" => ReadStage::Activation {
                workspace: field(&record, "workspace_id")?,
            },
            _ => {
                return Err(error(
                    "invalid_operation",
                    "The work has no declared observation",
                ))
            }
        };
        let provider = self
            .providers
            .resolve(actor, field(&record["plan"], "provider")?)?;
        let observed = provider.observe(actor, operation, &record["plan"]["spec"], stage)?;
        let payload = if decision["action"] == "reconcile" {
            json!({"mode":"apply_reconcile","record":record,"reconciled":observed})
        } else {
            validate_snapshot(&observed)?;
            json!({"mode":"apply_snapshot","record":record,"state":observed["state"],"connection":observed["connection"]})
        };
        let updated = service_status_transition(&payload)?;
        if updated["changed"] == true {
            let row = self
                .repository
                .put(actor, operation, version, &updated["record"])?;
            return self.view(&row.value);
        }
        self.view(&updated["record"])
    }

    fn load(&self, actor: &Actor, operation: &str) -> RpcResult<VersionedOperation> {
        let row = self
            .repository
            .get(actor, operation)?
            .ok_or_else(|| error("not_found", "No operation in this owner scope"))?;
        let value = self.verify(actor, operation, &row.value)?;
        Ok(VersionedOperation { value, ..row })
    }

    fn verify(&self, actor: &Actor, operation: &str, record: &Value) -> RpcResult<Value> {
        if record["operation_id"] != operation {
            return Err(error("invalid_operation", "Operation identity changed"));
        }
        service_verify_record(
            &json!({"record":record,"project_root":actor.project_root(),"scope":actor.scope()}),
        )
    }

    fn view(&self, record: &Value) -> RpcResult<Value> {
        service_view(&json!({"record":record,"durable":self.repository.durable()}))
    }
}

fn field<'a>(record: &'a Value, name: &str) -> RpcResult<&'a str> {
    record[name]
        .as_str()
        .filter(|text| !text.is_empty())
        .ok_or_else(|| {
            error(
                "invalid_operation",
                &format!("Missing operation field {name}"),
            )
        })
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}
