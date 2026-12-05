//! Compose the batch job state machine with owned providers and CAS checkpoints.

use crate::repository::{error, Actor, OperationRepository, VersionedOperation};
use crate::service::WriteFailure;
use serde_json::{json, Value};
use tofu_ops_tools::environments::contracts::seal;
use tofu_ops_tools::environments::jobs::{
    job_plan_record, job_reconcile_reference, job_status_transition, job_transition_cancel,
    job_transition_progress_cancel, job_transition_submit, job_validate_catalog, job_verify_record,
    job_view,
};
use tofu_ops_tools::error::{RpcError, RpcResult};

pub trait JobProviders: Send + Sync {
    fn resolve(&self, actor: &Actor, provider: &str) -> RpcResult<&dyn JobProvider>;
}

pub trait JobProvider: Send + Sync {
    fn catalog(&self, actor: &Actor) -> RpcResult<Value>;
    fn validate(&self, actor: &Actor, operation: &str, specification: &Value) -> RpcResult<Value>;
    fn submit(
        &self,
        actor: &Actor,
        operation: &str,
        specification: &Value,
        admission: &Value,
    ) -> Result<Value, WriteFailure>;
    fn cancel(&self, actor: &Actor, operation: &str, reference: &Value)
        -> Result<(), WriteFailure>;
    fn status(&self, actor: &Actor, operation: &str, reference: &Value) -> RpcResult<Value>;
    #[cfg(target_os = "linux")]
    fn open_output(
        &self,
        _actor: &Actor,
        _operation: &str,
        _reference: &Value,
        _name: &str,
    ) -> RpcResult<Box<dyn std::io::Read>> {
        Err(error(
            "output_unavailable",
            "Provider does not deliver owned job outputs",
        ))
    }

    /// Return a reference only after proving it belongs to the exact owner and operation.
    fn reconcile(&self, actor: &Actor, operation: &str, record: &Value)
        -> RpcResult<Option<Value>>;
}

pub struct JobService<'a> {
    repository: &'a dyn OperationRepository,
    providers: &'a dyn JobProviders,
}

impl<'a> JobService<'a> {
    pub fn new(repository: &'a dyn OperationRepository, providers: &'a dyn JobProviders) -> Self {
        Self {
            repository,
            providers,
        }
    }

    pub fn catalog(&self, actor: &Actor, provider_id: &str) -> RpcResult<Value> {
        if provider_id.is_empty() || provider_id.chars().count() > 64 {
            return Err(error(
                "invalid_provider",
                "Bounded provider identifier required",
            ));
        }
        let result = self.providers.resolve(actor, provider_id)?.catalog(actor)?;
        job_validate_catalog(&json!({"provider_id":provider_id,"result":result}))
    }

    pub fn plan(
        &self,
        actor: &Actor,
        provider_id: &str,
        spec: &Value,
        request_id: &str,
    ) -> RpcResult<Value> {
        let prepared = job_plan_record(&json!({
            "mode":"prepare","scope":actor.scope(),"request_id":request_id,
            "provider_id":provider_id,"spec":spec,
        }))?;
        let operation = field(&prepared, "operation_id")?;
        let clean = &prepared["clean_spec"];
        let provider = self.providers.resolve(actor, provider_id)?;
        let built = job_plan_record(&json!({
            "mode":"build","scope":actor.scope(),"project_root":actor.project_root(),
            "provider_id":provider_id,"operation_id":operation,"clean_spec":clean,
            "admission":provider.validate(actor,operation,clean)?,
        }))?;
        let existing = match self.repository.get(actor, operation)? {
            Some(row) => self.verify(actor, operation, &row.value)?,
            None => match self.repository.put(actor, operation, 0, &built["record"]) {
                Ok(row) => return self.view(&row.value),
                Err(problem) if is_conflict(&problem) => self.load(actor, operation)?.value,
                Err(problem) => return Err(problem),
            },
        };
        if existing["plan_hash"] != built["plan_hash"] {
            return Err(error(
                "request_conflict",
                "Request already names another job plan",
            ));
        }
        self.view(&existing)
    }

    pub fn inspect(&self, actor: &Actor, operation: &str) -> RpcResult<Value> {
        self.view(&self.load(actor, operation)?.value)
    }

    pub fn submit(
        &self,
        actor: &Actor,
        operation: &str,
        plan_hash: &str,
        approved_plan: &Value,
        authorize: impl FnOnce(&Actor, &str) -> RpcResult<bool>,
        before_submit: impl Fn() -> RpcResult<bool>,
    ) -> RpcResult<Value> {
        let row = self.load(actor, operation)?;
        let record = row.value;
        check_approval(&record, actor, plan_hash, approved_plan, authorize)?;
        if record["phase"] != "planned" {
            return self.view(&record);
        }
        let plan = &record["plan"];
        let provider = self.providers.resolve(actor, field(plan, "provider")?)?;
        let claimed = job_transition_submit(&json!({
            "mode":"claim","record":record,
            "revalidated_admission":provider.validate(actor,operation,&plan["spec"])?,
        }))?;
        if !before_submit()? {
            return Err(submission_aborted());
        }
        match self
            .repository
            .put(actor, operation, row.version, &claimed["record"])
        {
            Ok(_) => {}
            Err(problem) if is_conflict(&problem) => return self.inspect(actor, operation),
            Err(problem) => return Err(problem),
        }

        // Recheck cancellation after the claim, then check live admission
        // immediately before the provider call.
        let latest = self.load(actor, operation)?;
        if latest.value["phase"] != "submitting" || !latest.value["reference"].is_null() {
            return self.view(&latest.value);
        }
        let guard = if latest.value["cancellation"].is_null() {
            before_submit().and_then(|admitted| {
                if admitted {
                    Ok(())
                } else {
                    Err(submission_aborted())
                }
            })
        } else {
            Err(submission_aborted())
        };
        let mut settlement = json!({"mode":"outcome"});
        match guard {
            Ok(()) => match provider.submit(actor, operation, &plan["spec"], &plan["admission"]) {
                Ok(reference) => settlement["reference"] = reference,
                Err(failure) => {
                    settlement["error"] = json!({
                        "is_env_error":true,"uncertain":failure.uncertain,"code":failure.code,
                    });
                }
            },
            Err(_) => {
                settlement["error"] = json!({
                    "is_env_error":true,"uncertain":false,"code":"submission_aborted",
                });
            }
        }
        let outcome = job_transition_submit(&settlement)?;
        let mut row = self.load(actor, operation)?;
        while (row.value["phase"] == "submitting" || row.value["phase"] == "uncertain")
            && row.value["reference"].is_null()
        {
            let current = row.value.as_object_mut().ok_or_else(invalid_record)?;
            current.extend(outcome.as_object().ok_or_else(invalid_record)?.clone());
            match self
                .repository
                .put(actor, operation, row.version, &row.value)
            {
                Ok(written) => {
                    row = written;
                    break;
                }
                Err(problem) if is_conflict(&problem) => row = self.load(actor, operation)?,
                Err(problem) => return Err(problem),
            }
        }
        guard?;
        self.view(&row.value)
    }

    pub fn cancel(
        &self,
        actor: &Actor,
        operation: &str,
        plan_hash: &str,
        approved_plan: &Value,
        authorize: impl FnOnce(&Actor, &str) -> RpcResult<bool>,
    ) -> RpcResult<Value> {
        let mut row = self.load(actor, operation)?;
        check_approval(&row.value, actor, plan_hash, approved_plan, authorize)?;
        loop {
            let decision =
                job_transition_cancel(&json!({"record":row.value,"plan_hash":plan_hash}))?;
            match field(&decision, "action")? {
                "return" => return self.view(&decision["record"]),
                "progress" => break,
                "put" => {
                    match self
                        .repository
                        .put(actor, operation, row.version, &decision["record"])
                    {
                        Ok(_) => break,
                        Err(problem) if is_conflict(&problem) => {
                            row = self.load(actor, operation)?;
                            if row.value["plan_hash"] != plan_hash {
                                return Err(error(
                                    "approval_required",
                                    "Cancellation plan changed",
                                ));
                            }
                        }
                        Err(problem) => return Err(problem),
                    }
                }
                _ => return Err(invalid_record()),
            }
        }
        self.progress_cancellation(actor, operation)
    }

    /// Advance an existing exact-plan intent. Reconciliation never grants it.
    pub fn progress_cancellation(&self, actor: &Actor, operation: &str) -> RpcResult<Value> {
        let row = self.load(actor, operation)?;
        let decision = job_transition_progress_cancel(&json!({"mode":"claim","record":row.value}))?;
        if decision["action"] == "noop" {
            return self.view(&decision["record"]);
        }
        let record = &decision["record"];
        let provider = self
            .providers
            .resolve(actor, field(&record["plan"], "provider")?)?;
        let claimed = match self.repository.put(actor, operation, row.version, record) {
            Ok(claimed) => claimed,
            Err(problem) if is_conflict(&problem) => return self.inspect(actor, operation),
            Err(problem) => return Err(problem),
        };
        let Err(failure) = provider.cancel(actor, operation, &claimed.value["reference"]) else {
            return self.inspect(actor, operation);
        };
        let settlement = job_transition_progress_cancel(&json!({
            "mode":"settle_error","previous":decision["previous"],"record":claimed.value,
            "rejected":!failure.uncertain,"code":failure.code,
        }))?;
        let row = self.checkpoint(actor, operation, claimed.version, &settlement["record"])?;
        self.view(&row.value)
    }

    pub fn reconcile_reference(&self, actor: &Actor, operation: &str) -> RpcResult<Value> {
        let row = self.reconcile(actor, operation)?;
        self.view(&row.value)
    }

    pub fn status(&self, actor: &Actor, operation: &str) -> RpcResult<Value> {
        let row = self.reconcile(actor, operation)?;
        if !matches!(
            field(&row.value, "phase")?,
            "queued" | "running" | "cancelling" | "cancel_uncertain"
        ) {
            return self.view(&row.value);
        }
        let provider = self
            .providers
            .resolve(actor, field(&row.value["plan"], "provider")?)?;
        let snapshot = provider.status(actor, operation, &row.value["reference"])?;
        let decision = job_status_transition(&json!({"record":row.value,"snapshot":snapshot}))?;
        if decision["changed"] == true && decision["record"] != row.value {
            let row = self.checkpoint(actor, operation, row.version, &decision["record"])?;
            return self.view(&row.value);
        }
        self.view(&row.value)
    }

    #[cfg(target_os = "linux")]
    pub fn collect(&self, actor: &Actor, operation: &str) -> RpcResult<Value> {
        use crate::job_outputs::StagedOutputs;
        use tofu_ops_tools::environments::jobs::{
            job_validate_outputs_receipt, validate_reference_value,
        };

        let mut row = self.load(actor, operation)?;
        if row.value["phase"] != "succeeded" || row.value["exit_code"].as_i64() != Some(0) {
            return Err(error(
                "job_not_succeeded",
                "Collect requires proven successful job exit",
            ));
        }
        let plan = &row.value["plan"];
        let provider = self.providers.resolve(actor, field(plan, "provider")?)?;
        let reference = validate_reference_value(&row.value["reference"])?;
        let specification = &plan["spec"];
        let outputs = specification["outputs"]
            .as_array()
            .ok_or_else(invalid_record)?;
        let maximum = specification["limits"]["result_bytes"]
            .as_u64()
            .ok_or_else(invalid_record)?;
        let staging = StagedOutputs::new(actor.project_root())?;
        let (receipts, total) = staging.collect(outputs, maximum, |name| {
            provider.open_output(actor, operation, &reference, name)
        })?;

        // Only byte-identical deliveries can reuse an already-sealed receipt.
        let plan_hash = row.value["plan_hash"].clone();
        let result = loop {
            if row.value["plan_hash"] != plan_hash
                || row.value["reference"] != reference
                || row.value["phase"] != "succeeded"
                || row.value["exit_code"].as_i64() != Some(0)
            {
                return Err(error(
                    "conflict",
                    "Job changed while collecting its outputs",
                ));
            }
            let finalized = job_validate_outputs_receipt(&json!({
                "mode":"finalize","record":row.value,"receipts":receipts,
                "operation_id":operation,"directory":staging.destination(),
                "total_bytes":total,"durable":self.repository.durable(),
            }))?;
            if row.value == finalized["record"] {
                break finalized["result"].clone();
            }
            match self
                .repository
                .put(actor, operation, row.version, &finalized["record"])
            {
                Ok(_) => break finalized["result"].clone(),
                Err(problem) if is_conflict(&problem) => row = self.load(actor, operation)?,
                Err(problem) => return Err(problem),
            }
        };
        staging.publish()?;
        Ok(result)
    }

    fn reconcile(&self, actor: &Actor, operation: &str) -> RpcResult<VersionedOperation> {
        let row = self.load(actor, operation)?;
        if !matches!(field(&row.value, "phase")?, "submitting" | "uncertain") {
            return Ok(row);
        }
        let provider = self
            .providers
            .resolve(actor, field(&row.value["plan"], "provider")?)?;
        let Some(reference) = provider.reconcile(actor, operation, &row.value)? else {
            return Ok(row);
        };
        let updated = job_reconcile_reference(&json!({"record":row.value,"reference":reference}))?;
        self.checkpoint(actor, operation, row.version, &updated["record"])
    }

    fn load(&self, actor: &Actor, operation: &str) -> RpcResult<VersionedOperation> {
        let mut row = self
            .repository
            .get(actor, operation)?
            .ok_or_else(|| error("not_found", "No job in this owner scope"))?;
        row.value = self.verify(actor, operation, &row.value)?;
        Ok(row)
    }

    fn verify(&self, actor: &Actor, operation: &str, record: &Value) -> RpcResult<Value> {
        let record = job_verify_record(&json!({
            "record":record,"operation_id":operation,"scope":actor.scope(),
            "project_root":actor.project_root(),
        }))?;
        if record["operation_id"] != operation {
            return Err(invalid_record());
        }
        Ok(record)
    }

    fn view(&self, record: &Value) -> RpcResult<Value> {
        job_view(&json!({"record":record,"durable":self.repository.durable()}))
    }

    fn checkpoint(
        &self,
        actor: &Actor,
        operation: &str,
        version: u64,
        record: &Value,
    ) -> RpcResult<VersionedOperation> {
        match self.repository.put(actor, operation, version, record) {
            Err(problem) if is_conflict(&problem) => self.load(actor, operation),
            result => result,
        }
    }
}

fn check_approval(
    record: &Value,
    actor: &Actor,
    plan_hash: &str,
    approved_plan: &Value,
    authorize: impl FnOnce(&Actor, &str) -> RpcResult<bool>,
) -> RpcResult<()> {
    if record["plan_hash"] == plan_hash
        && seal(&json!({"value":approved_plan}))? == plan_hash
        && authorize(actor, plan_hash)?
    {
        return Ok(());
    }
    Err(error(
        "approval_required",
        "Exact job plan authorization required",
    ))
}

fn field<'a>(value: &'a Value, key: &str) -> RpcResult<&'a str> {
    value[key]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(invalid_record)
}

fn invalid_record() -> RpcError {
    error("plan_corrupt", "Job record has no valid checkpoint")
}

fn submission_aborted() -> RpcError {
    error("submission_aborted", "Submission is no longer admitted")
}

fn is_conflict(problem: &RpcError) -> bool {
    problem.code.as_deref() == Some("conflict")
}
