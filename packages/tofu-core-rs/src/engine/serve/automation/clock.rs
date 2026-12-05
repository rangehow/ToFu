//! Resolve the next calendar slot under the published clock's durable producer lease.

use super::*;
use tofu_scheduler::calendar::{parse_calendar, parse_zone};

pub(in crate::engine::serve) fn execute(
    ctx: &ServeContext,
    job: &Value,
    id: &str,
    claim: &WorkerClaim,
) {
    if let Err(error) = tick(ctx, job, id, claim) {
        eprintln!("tofu-engine serve: automation clock {id}: {error}");
    }
}

fn tick(ctx: &ServeContext, job: &Value, id: &str, claim: &WorkerClaim) -> Result<(), String> {
    let owner = ctx.owner_user_id;
    let tenant = job["tenantId"]
        .as_str()
        .ok_or("Automation clock tenant is missing")?;
    let prefix = repo_prefix_op(&json!({"owner_id":owner,"tenant":tenant}))
        .map_err(|error| error.message)?;
    let prefix = prefix
        .as_str()
        .ok_or("Invalid automation clock owner key")?;
    let payload = &job["payload"];
    let definition = payload["definitionId"]
        .as_str()
        .ok_or("Automation clock has no definition identity")?;
    let revision = payload["definitionRevision"]
        .as_u64()
        .ok_or("Automation clock has no definition revision")?;
    let key = format!("{prefix}{definition}");
    let canonical = format!(
        "automation-clock:{:x}",
        Sha256::digest(format!("{key}:{revision}").as_bytes()),
    );
    if job["userId"] != owner
        || payload["contract"] != "tofu.automation-clock/v1"
        || payload["definitionKey"] != key
        || id != canonical
    {
        return Err("Automation clock escaped its published authority".into());
    }
    let query = json!({"user_id":owner,"namespace":namespace("definition"),"key":key,"automation_tenant":tenant});
    let row = ctx
        .client
        .query("record.get", query.as_object(), None, None)
        .map_err(|error| error.message)?;
    let document = &row["value"];
    if row.is_null()
        || row["version"] != revision
        || document["definition"]["enabled"] != true
        || document["deleted"] == true
        || worker_cancellation_requested(job)
    {
        finish_worker_job(&ctx.client, id, claim, "cancelled", json!({}));
        return Ok(());
    }
    if document["id"] != definition
        || document["ownerId"] != owner
        || document["tenantId"].as_str().unwrap_or_default() != tenant
        || document["triggerState"]["clockJobId"] != id
        || document["compiled"]["digest"] != payload["definitionDigest"]
        || document["grant"]["principal"] != payload["principal"]
    {
        return Err("Automation clock definition differs from its receipt".into());
    }
    let trigger = &document["definition"]["trigger"];
    if trigger["kind"] != "schedule" {
        return Err("Automation clock has no schedule".into());
    }
    let schedule = parse_calendar(trigger["schedule"].as_str().ok_or("Missing schedule")?)?;
    let zone = parse_zone(trigger["timezone"].as_str().ok_or("Missing timezone")?)?;
    let catch_up = trigger["catchUp"]
        .as_str()
        .ok_or("Missing catch-up policy")?;
    let now = now_unix_ms();
    let published_due = payload["firstDueMs"]
        .as_u64()
        .filter(|due| *due > 0)
        .ok_or("Automation clock has no first slot")?;
    let availability = job["availableAtMs"]
        .as_u64()
        .ok_or("Missing clock availability")?;
    let cursor = job["replayCursor"].as_u64().ok_or("Missing clock cursor")?;
    let after = published_due
        .max(availability)
        .saturating_sub(1)
        .max(cursor);
    if after > now {
        return Err("Automation clock lease precedes its scheduled availability".into());
    }
    let now_ms = i64::try_from(now).map_err(|_| "Invalid clock time")?;
    let after_ms = i64::try_from(after).map_err(|_| "Invalid clock cursor")?;
    let mut next_cursor = cursor;
    if let Some(slot) = schedule.due_slot_ms(zone, after_ms, now_ms, catch_up)? {
        let mut event = json!({
            "id":format!("slot:{slot}"),"kind":"schedule","occurredAt":slot as f64/1000.0,
            "origin":"automation","automationChain":[],"evidence":{"scheduledAt":slot as f64/1000.0},
        });
        if let Some(project) = document["definition"]["projectId"].as_str() {
            event["projectId"] = json!(project);
        }
        let producer = TriggerProducer {
            ctx,
            claim,
            id,
            tenant,
            prefix: prefix.to_owned(),
        };
        producer.admit_occurrence(&key, &row, &event)?;
        next_cursor = u64::try_from(slot).map_err(|_| "Invalid clock slot")?;
    }
    let Some(next) = schedule.next_after_ms(zone, now_ms)? else {
        finish_worker_job(&ctx.client, id, claim, "succeeded", json!({}));
        return Ok(());
    };
    let defer = json!({
        "task_id":id,"worker_id":claim.worker_id,"fencing_token":claim.fencing_token,
        "now_ms":now,"available_at_ms":next,"automation_clock":true,"replay_cursor":next_cursor,
        "observed_cancel_sequence":job["cancelSequence"],"observed_wake_sequence":job["wakeSequence"],
    });
    let receipt = ctx
        .client
        .command("worker_job.defer", defer.as_object(), None, None)
        .map_err(|error| error.message)?;
    if receipt["ok"] != true {
        return Err("Automation clock lost its producer lease".into());
    }
    Ok(())
}
