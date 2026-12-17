//! Deliver the frozen task-start event through the owner-scoped subscription index.
use super::*;

pub(in crate::engine::serve) fn execute(
    ctx: &ServeContext,
    job: &Value,
    id: &str,
    claim: &WorkerClaim,
) {
    let (cancel, _shutdown_guard) = ctx.linked_shutdown_cancel();
    let _lease = HeartbeatGuard::start(
        Arc::clone(&ctx.client),
        id.to_owned(),
        claim.clone(),
        cancel.clone(),
    );
    if let Err(error) = deliver(ctx, job, id, claim, &cancel) {
        eprintln!("tofu-engine serve: automation event {id}: {error}");
    }
}

fn deliver(
    ctx: &ServeContext,
    job: &Value,
    id: &str,
    claim: &WorkerClaim,
    cancel: &CancelToken,
) -> Result<(), String> {
    let owner = ctx.owner_user_id;
    if job["userId"] != owner {
        return Err("Automation event escaped its storage owner".into());
    }
    let tenant = job["tenantId"]
        .as_str()
        .ok_or("Automation event tenant is missing")?;
    let mut payload = job["payload"].clone();
    let prefixes: Vec<String> = serde_json::from_value(
        validate_event_job_op(&json!({
            "owner":owner,"tenant":tenant,"job_id":id,"payload":payload,
            "expected_principal":payload["principal"],
        }))
        .map_err(|error| error.message)?,
    )
    .map_err(|error| error.to_string())?;
    let prefix = repo_prefix_op(&json!({"owner_id":owner,"tenant":tenant}))
        .map_err(|error| error.message)?;
    let delivery = TriggerProducer {
        ctx,
        claim,
        id,
        tenant,
        prefix: prefix
            .as_str()
            .ok_or("Invalid automation owner key")?
            .to_owned(),
    };
    if payload.get("delivery").is_none() {
        payload["delivery"] = json!({"index":0,"afterKey":"","processed":0});
    }
    let batch_rows = storage_schema()["x-event"]["batchRows"]
        .as_u64()
        .and_then(|rows| usize::try_from(rows).ok())
        .filter(|rows| *rows > 0)
        .expect("event settlement contract batch bound");
    while !ctx.shutdown.load(Ordering::SeqCst)
        && cancel.reason().as_deref() != Some("worker_lease_lost")
    {
        let fenced = verify_worker_claim_state(&ctx.client, id, claim, now_unix_ms())
            .map_err(|error| error.message)?;
        if fenced["ok"] != true {
            return Err("Automation event lost its producer lease".into());
        }
        if worker_cancellation_requested(job)
            || fenced["cancelSequence"]
                .as_u64()
                .is_some_and(|sequence| sequence > 0)
        {
            return delivery
                .settle(&payload, "cancelled", Value::Null)
                .map(|_| ());
        }
        let cursor = &payload["delivery"];
        let index = cursor["index"]
            .as_u64()
            .ok_or("Automation subscription index is missing")? as usize;
        let Some(prefix) = prefixes.get(index) else {
            return delivery
                .settle(&payload, "succeeded", Value::Null)
                .map(|_| ());
        };
        let mut after = cursor["afterKey"]
            .as_str()
            .ok_or("Automation subscription position is missing")?;
        let processed = cursor["processed"]
            .as_u64()
            .ok_or("Automation event count is missing")?;
        let query = json!({
            "user_id":owner,"namespace":namespace("subscription"),"prefix":prefix,"automation_tenant":tenant,
            "after_key":after,"limit":batch_rows,
        });
        let page = ctx
            .client
            .query("record.list", query.as_object(), None, None)
            .map_err(|error| error.message)?;
        let entries = page
            .as_array()
            .filter(|rows| rows.len() <= batch_rows)
            .ok_or("Invalid automation subscription page")?;
        for row in entries {
            after = row["key"]
                .as_str()
                .filter(|key| *key > after && key.starts_with(prefix))
                .ok_or("Invalid automation subscription position")?;
            delivery.admit(&row["value"], &payload["event"])?;
        }
        let count = processed
            .checked_add(entries.len() as u64)
            .ok_or("Automation event count exceeded its bound")?;
        let next = if entries.len() == batch_rows {
            json!({"index":index,"afterKey":after,"processed":count})
        } else {
            json!({"index":index+1,"afterKey":"","processed":count})
        };
        payload = delivery.settle(&payload, "advance", next)?;
    }
    Ok(())
}

impl TriggerProducer<'_> {
    fn admit(&self, pointer: &Value, event: &Value) -> Result<(), String> {
        let owner = self.ctx.owner_user_id;
        let id = pointer["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or("Automation definition identity is missing")?;
        if pointer["ownerId"] != owner
            || pointer["tenantId"].as_str().unwrap_or_default() != self.tenant
        {
            return Err("Automation subscription escaped its owner partition".into());
        }
        let key = format!("{}{id}", self.prefix);
        let query = json!({"user_id":owner,"namespace":namespace("definition"),"key":key,"automation_tenant":self.tenant});
        let row = self
            .ctx
            .client
            .query("record.get", query.as_object(), None, None)
            .map_err(|error| error.message)?;
        let definition = &row["value"];
        if row.is_null()
            || row["version"] != pointer["definitionRevision"]
            || definition["compiled"]["digest"] != pointer["definitionDigest"]
            || definition["deleted"] == true
            || definition["definition"]["enabled"] != true
        {
            return Ok(());
        }
        let published_at = definition["updatedAt"]
            .as_f64()
            .ok_or("Automation publication time is missing")?;
        let occurred_at = event["occurredAt"]
            .as_f64()
            .ok_or("Automation event clock is missing")?;
        if published_at > occurred_at {
            return Ok(());
        }
        if definition["id"] != id
            || definition["ownerId"] != owner
            || definition["tenantId"].as_str().unwrap_or_default() != self.tenant
        {
            return Err("Automation definition escaped its subscription".into());
        }
        if event["automationChain"]
            .as_array()
            .is_some_and(|chain| chain.iter().any(|entry| entry == id))
        {
            return Ok(());
        }
        self.admit_occurrence(&key, &row, event)
    }

    fn settle(&self, payload: &Value, mode: &str, next: Value) -> Result<Value, String> {
        let request = json!({
            "user_id":self.ctx.owner_user_id,"tenant_id":self.tenant,"job_id":self.id,
            "worker_id":self.claim.worker_id,"fencing_token":self.claim.fencing_token,
            "expected_payload":payload,"next_delivery":next,"mode":mode,"error_kind":"",
            "now_ms":now_unix_ms(),
        });
        let result = self
            .ctx
            .client
            .command("automation.event.settle", request.as_object(), None, None)
            .map_err(|error| error.message)?;
        if result["ok"] != true {
            return Err("Automation event settlement lost its producer lease".into());
        }
        if mode == "advance" && result["payload"]["delivery"] != next {
            return Err("Automation event progress receipt differs".into());
        }
        Ok(result["payload"].clone())
    }
}
