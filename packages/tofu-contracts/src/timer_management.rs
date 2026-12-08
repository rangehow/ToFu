//! Shared typed arguments and public tool output for owner-scoped timer controls.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

pub const EVALUATION_JOB_KIND: &str = "timer-poll";
pub const EVALUATION_JOB_PREFIX: &str = "timer-poll:";
pub const EVALUATION_WORKER_LEASE_MS: u64 = 60_000;
pub const EVALUATION_CANCEL_REASON: &str = "Timer cancelled";
pub const CREATE_NAME: &str = "timer_create";
pub const CREATOR_EVIDENCE_NAMESPACE: &str = "timer.creator-evidence.v1";
pub const MODEL_CHECK_REQUEST_PREFIX: &str = "timer-model-check:";
pub const MODEL_TRANSPORT_NAMESPACE: &str = "timer.model-transport.v1";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LiteralTimerArguments {
    pub condition_command: String,
    pub continuation_message: String,
    pub max_polls: Option<i64>,
}

impl LiteralTimerArguments {
    pub fn valid(&self) -> bool {
        (matches!(self.condition_command.as_str(), "true" | "false")
            || (cfg!(unix) && workspace_file_path(&self.condition_command).is_some()))
            && !self.continuation_message.trim().is_empty()
            && self.continuation_message.chars().count() <= 20_000
            && self.max_polls.is_none_or(|count| count >= 0)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LiteralTimerCreation {
    pub timer_id: String,
    pub conversation_id: String,
    pub turn_id: String,
    pub attempt_id: String,
    pub worker_claim: Value,
    pub arguments: LiteralTimerArguments,
}

impl LiteralTimerCreation {
    pub fn valid(&self) -> bool {
        self.arguments.valid()
            && !self.timer_id.is_empty()
            && self.timer_id.chars().count() <= 128
            && [&self.conversation_id, &self.turn_id, &self.attempt_id]
                .iter()
                .all(|id| !id.is_empty() && id.chars().count() <= 256)
    }

    pub fn task_id(&self) -> String {
        format!("conversation-attempt:{}", self.attempt_id)
    }

    pub fn storage_fields(&self, owner: u64, now: &str) -> Value {
        json!({
            "timer_id":self.timer_id, "user_id":owner, "conv_id":self.conversation_id,
            "source_task_id":self.task_id(), "condition_kind":"code",
            "condition_command":self.arguments.condition_command,
            "continuation_message":self.arguments.continuation_message,
            "max_polls":self.arguments.max_polls.unwrap_or(120),
            "created_at":now, "updated_at":now, "origin":"background",
        })
    }

    /// Reference the immutable, accepted Attempt. The resident must still
    /// verify its full identity and managed workspace before admitting work.
    pub fn creator_evidence(
        &self,
        owner: u64,
        tenant: Option<&str>,
        config: &Value,
    ) -> Option<Value> {
        let identity = &config["_conversationExecutionIdentity"];
        let principal = &identity["principal"];
        let binding = &config["_conversationWorkspace"];
        let path = binding["path"].as_str().filter(|path| !path.is_empty())?;
        (config["chatMode"] == "chat"
            && identity["version"] == 1
            && identity["attended"] == true
            && principal["kind"] == "user"
            && principal["owner_user_id"] == owner
            && principal["subject_id"]
                .as_str()
                .is_some_and(|subject| !subject.is_empty())
            && principal["tenant_id"] == json!(tenant)
            && config["_turnPrincipalTenantId"] == tenant.unwrap_or("")
            && binding["version"] == 1
            && binding["kind"] == "managed"
            && binding["ownerUserId"] == owner
            && binding["conversationId"] == self.conversation_id
            && config["projectPath"] == path
            && config["projectPaths"] == json!([path])
            && config["readOnlyPaths"]
                .as_array()
                .is_some_and(Vec::is_empty))
        .then(|| {
            json!({
                "version":1,"owner_user_id":owner,"conversation_id":self.conversation_id,
                "turn_id":self.turn_id,"attempt_id":self.attempt_id,
            })
        })
    }
}

pub fn permits_timer_creator_evidence(conversation: &str, settings: &Value) -> bool {
    settings["schedulerEnabled"] == true
        && permits_literal_conversation(conversation, settings)
        && ["projectPath", "projectPaths", "readOnlyPaths"]
            .iter()
            .all(|key| {
                settings[*key].is_null()
                    || settings[*key] == ""
                    || settings[*key].as_array().is_some_and(Vec::is_empty)
            })
}

pub fn matches_timer_creator_evidence(timer: &Map<String, Value>, evidence: &Value) -> bool {
    evidence["version"] == 1
        && timer.get("user_id") == evidence.get("owner_user_id")
        && timer.get("conv_id") == evidence.get("conversation_id")
        && evidence["turn_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
        && evidence["attempt_id"].as_str().is_some_and(|attempt| {
            !attempt.is_empty()
                && timer.get("source_task_id").and_then(Value::as_str)
                    == Some(format!("conversation-attempt:{attempt}").as_str())
        })
}

pub fn permits_literal_creation(config: &Value) -> bool {
    config["schedulerEnabled"] == true
        && config["plan_mode"] != true
        && config["planMode"] != true
        && ["dagNodeId", "dag_node_id"]
            .iter()
            .all(|key| config[*key].as_str().is_none_or(|id| id.trim().is_empty()))
        && config
            .get("sessionRole")
            .or_else(|| config.get("session_role"))
            .and_then(Value::as_str)
            .is_none_or(|role| role.trim().is_empty() || role.eq_ignore_ascii_case("unspecified"))
        && config["_projectDispatchAdmission"].is_null()
        && config["project_remote"].is_null()
}

pub fn permits_literal_conversation(conversation: &str, settings: &Value) -> bool {
    settings.is_object()
        && !conversation.starts_with("worker-")
        && !conversation.starts_with("coordinator-")
        && [
            "projectRole",
            "conversationRole",
            "workerBinding",
            "workerId",
            "coordinatorId",
            "project_remote",
        ]
        .iter()
        .all(|key| settings[*key].is_null())
}

pub fn create_specification() -> Value {
    json!({
        "type":"function",
        "function":{
            "name":CREATE_NAME,
            "description":"Save a readiness timer for this conversation. The server checks true and false on the saved interval. For a managed workspace, the user can use Check with a regular-file predicate.",
            "parameters":{
                "type":"object",
                "properties":{
                    "condition_command":{"type":"string","description":"Use exact true, false, or test -f RELATIVE_PATH in a managed workspace. The file test takes one plain relative path with no shell expansions."},
                    "continuation_message":{"type":"string"},
                    "max_polls":{"type":"integer","minimum":0,"default":120},
                },
                "required":["condition_command","continuation_message"],
                "additionalProperties":false,
            },
        },
    })
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiteralCheck {
    pub poll_count: i64,
    pub now: String,
    pub worker_id: String,
    #[serde(default)]
    pub due: bool,
}

impl LiteralCheck {
    pub fn valid(&self) -> bool {
        (0..i64::MAX).contains(&self.poll_count)
            && !self.now.is_empty()
            && self.now.chars().count() <= 64
            && self.worker_id.starts_with("timer-check:")
            && self.worker_id.len() <= 256
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceFileCheck {
    pub check: LiteralCheck,
    pub condition_command: String,
    pub creator_evidence: Value,
    pub ready: bool,
}

impl WorkspaceFileCheck {
    pub fn valid(&self) -> bool {
        self.check.valid()
            && !self.check.due
            && workspace_file_path(&self.condition_command).is_some()
            && self.creator_evidence["version"] == 1
    }
}

pub fn workspace_file_path(command: &str) -> Option<&str> {
    let path = command.strip_prefix("test -f ")?;
    path.split('/')
        .all(|component| {
            !component.is_empty()
                && !matches!(component, "." | "..")
                && component.chars().all(|character| {
                    character.is_alphanumeric() || matches!(character, '_' | '-' | '.')
                })
        })
        .then_some(path)
}

pub fn workspace_file_condition(timer: &Value) -> Option<&str> {
    if timer["condition_kind"] != "code"
        || !(timer["condition_regex"].is_null() || timer["condition_regex"] == "")
    {
        return None;
    }
    workspace_file_path(timer["condition_command"].as_str()?)
}

pub fn workspace_file_result(ready: bool) -> (&'static str, &'static str) {
    if ready {
        ("ready", "Regular file exists in the managed workspace")
    } else {
        ("wait", "Regular file is absent from the managed workspace")
    }
}

pub fn literal_condition(timer: &Value) -> Option<bool> {
    if timer["condition_kind"] != "code"
        || !(timer["condition_regex"].is_null() || timer["condition_regex"] == "")
    {
        return None;
    }
    match timer["condition_command"].as_str() {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    }
}

pub fn literal_result(ready: bool) -> (&'static str, &'static str) {
    if ready {
        ("ready", "Predicate exited with status 0")
    } else {
        ("wait", "Predicate exited with status 1")
    }
}

pub fn literal_due_at(timer: &Value) -> Option<u64> {
    let count = timer["poll_count"].as_i64()?;
    if count < 0 || evaluation_refusal(timer, count).is_some() {
        return None;
    }
    literal_condition(timer)?;
    let interval = timer_interval_ms(timer)?;
    let anchor = timer["last_poll_at"]
        .as_str()
        .filter(|value| !value.is_empty())
        .or_else(|| timer["created_at"].as_str())?;
    crate::utc::parse_timestamp_millis(anchor)?.checked_add(interval)
}

pub fn timer_interval_ms(timer: &Value) -> Option<u64> {
    timer["poll_interval"]
        .as_u64()
        .filter(|value| *value >= 10)?
        .checked_mul(1000)
}

pub fn recovery_projection(timer: &Value) -> Value {
    json!({
        "id":timer["id"], "created_at":timer["created_at"],
        "last_poll_decision":timer["last_poll_decision"],
        "due_at_ms":literal_due_at(timer), "interval_ms":timer_interval_ms(timer),
    })
}

/// The live Worker must own this exact timer and committed poll frontier.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationAdmission {
    pub poll_count: i64,
    pub worker_claim: EvaluationClaim,
    #[serde(default)]
    pub payer: Option<ModelCheckPayer>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaidTimerCheck {
    pub poll_count: i64,
    pub worker_id: String,
    pub payer: ModelCheckPayer,
    pub instruction: String,
}

impl PaidTimerCheck {
    pub fn valid(&self, owner: u64, timer: &str) -> bool {
        (0..i64::MAX).contains(&self.poll_count)
            && self.worker_id.starts_with("timer-check:")
            && self.worker_id.len() <= 256
            && !self.instruction.trim().is_empty()
            && self.payer.matches(owner, timer, self.poll_count)
            && self.payer.price.as_ref().is_some_and(|price| price.valid())
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaidTimerRecovery {
    pub poll_count: i64,
    pub wallet: String,
}

impl PaidTimerRecovery {
    pub fn valid(&self) -> bool {
        (0..i64::MAX).contains(&self.poll_count)
            && !self.wallet.is_empty()
            && self.wallet.trim() == self.wallet
            && self.wallet.chars().count() <= 200
    }

    pub fn observation_key(&self, owner: u64, timer: &str) -> String {
        format!(
            "observation:{}",
            model_check_request_id(owner, self.poll_count, timer)
        )
    }

    /// Derive the original Worker and price from the immutable observation.
    /// The HTTP caller contributes only its authenticated wallet and frontier.
    pub fn publication(
        &self,
        owner: u64,
        timer: &str,
        receipt: &Value,
    ) -> Option<ModelTransportRequest> {
        let payer: ModelCheckPayer = serde_json::from_value(receipt["payer"].clone()).ok()?;
        if payer.wallet != self.wallet {
            return None;
        }
        let request = ModelTransportRequest {
            action: ModelTransportAction::PublishObservation,
            evaluation: EvaluationAdmission {
                poll_count: self.poll_count,
                worker_claim: EvaluationClaim {
                    worker_id: receipt["transport"]["worker_id"].as_str()?.to_owned(),
                    fencing_token: receipt["transport"]["fencing_token"].as_u64()?,
                },
                payer: Some(payer.clone()),
            },
            observation: None,
        };
        (request.valid(owner, timer) && request.observation_matches(&payer, receipt))
            .then_some(request)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelCheckPayer {
    pub wallet: String,
    pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price: Option<crate::direct_model_pricing::DirectModelPriceWitness>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ModelTransportAction {
    Begin,
    CancelUnstarted,
    Observe,
    RecoverObservation,
    SettleObservation,
    PublishObservation,
}

/// Complete stop response and the original Chat usage counters. Incomplete
/// exchanges never gain a receipt which could later authorize a charge.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TimerModelObservation {
    pub text: String,
    pub finish_reason: String,
    pub usage: Value,
}

impl TimerModelObservation {
    fn valid(&self) -> bool {
        fn counter(value: &Value) -> Option<i64> {
            value.as_i64().filter(|n| *n >= 0)
        }
        fn details(value: &Value, field: &str, maximum: i64) -> bool {
            value.as_object().is_some_and(|values| {
                values.len() == 1 && counter(&value[field]).is_some_and(|count| count <= maximum)
            })
        }
        let Some(usage) = self.usage.as_object() else {
            return false;
        };
        let Some(input) = counter(&self.usage["prompt_tokens"]) else {
            return false;
        };
        let Some(output) = counter(&self.usage["completion_tokens"]) else {
            return false;
        };
        let Some(total) = input.checked_add(output) else {
            return false;
        };
        self.finish_reason == "stop"
            && self.text.len() <= 5000
            && usage.iter().all(|(key, value)| match key.as_str() {
                "prompt_tokens" | "completion_tokens" => true,
                "total_tokens" => counter(value) == Some(total),
                "prompt_tokens_details" => details(value, "cached_tokens", input),
                "completion_tokens_details" => details(value, "reasoning_tokens", output),
                _ => false,
            })
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelTransportRequest {
    pub action: ModelTransportAction,
    pub evaluation: EvaluationAdmission,
    #[serde(default)]
    pub observation: Option<TimerModelObservation>,
}

pub struct ModelTransportHold {
    pub held_micro: i64,
    pub gated: bool,
    pub terms: Option<crate::direct_model_pricing::DirectModelPriceTerms>,
}

impl ModelTransportRequest {
    pub fn valid(&self, owner: u64, timer: &str) -> bool {
        self.evaluation.valid()
            && self.evaluation.payer.as_ref().is_some_and(|payer| {
                payer.price.is_some() && payer.matches(owner, timer, self.evaluation.poll_count)
            })
            && match self.action {
                ModelTransportAction::Observe => self
                    .observation
                    .as_ref()
                    .is_some_and(TimerModelObservation::valid),
                _ => self.observation.is_none(),
            }
    }

    pub fn record(&self, payer: &ModelCheckPayer, phase: &str) -> Value {
        let claim = &self.evaluation.worker_claim;
        json!({
            "version":1,"request_id":payer.request_id,"poll_count":self.evaluation.poll_count,
            "worker_id":claim.worker_id,"fencing_token":claim.fencing_token,"phase":phase,
        })
    }

    pub fn observation_key(&self, payer: &ModelCheckPayer) -> String {
        format!("observation:{}", payer.request_id)
    }

    pub fn observation_record(&self, payer: &ModelCheckPayer) -> Value {
        json!({
            "transport":self.record(payer, "entered"),"payer":payer,"observation":self.observation,
        })
    }

    pub fn observation_matches(&self, payer: &ModelCheckPayer, receipt: &Value) -> bool {
        receipt["transport"] == self.record(payer, "entered") && receipt["payer"] == json!(payer)
    }
}

impl ModelCheckPayer {
    pub fn matches(&self, owner: u64, timer: &str, poll_count: i64) -> bool {
        !self.wallet.is_empty()
            && self.wallet.trim() == self.wallet
            && self.wallet.chars().count() <= 256
            && self.request_id == model_check_request_id(owner, poll_count, timer)
    }

    pub fn wallet_entries(
        &self,
        claim: &EvaluationClaim,
        terms: &crate::direct_model_pricing::DirectModelPriceTerms,
        at_seconds: u64,
    ) -> Option<[Value; 2]> {
        let price = self.price.as_ref()?;
        let held = terms.held_micro;
        if held <= 0 || self.wallet.chars().count() > 200 {
            return None;
        }
        let entry = |kind: &str, amount, note: &str, suffix: &str| {
            json!({
                "user_id":self.wallet,"kind":kind,"amount_micro":amount,
                "ref_type":"reserve","ref_id":self.request_id,
                "ledger_id":format!("{}:{suffix}", self.request_id),
                "note":note,"allow_negative":amount == 0,"occurred_at":at_seconds,
            })
        };
        let claim = format!("{}:{}", claim.worker_id, claim.fencing_token);
        let mut admission: Value =
            serde_json::from_str(&crate::direct_model_pricing::single_request_note(
                &price.model,
                &price.provider,
                &claim,
            ))
            .ok()?;
        admission["timer_transport_gate"] = json!(1);
        admission["timer_price"] = json!({"witness":price,"terms":terms});
        Some([
            entry("reserve", -held, "Direct request wallet hold", "hold"),
            entry("request_admission", 0, &admission.to_string(), "admit"),
        ])
    }

    pub fn transport_hold(
        &self,
        claim: &EvaluationClaim,
        reserve: &Value,
        admission: &Value,
    ) -> Option<ModelTransportHold> {
        let price = self.price.as_ref()?;
        let amount = reserve["amount_micro"]
            .as_i64()?
            .checked_neg()
            .filter(|amount| *amount > 0)?;
        let note: Value = serde_json::from_str(admission["note"].as_str()?).ok()?;
        if reserve["kind"] != "reserve"
            || admission["kind"] != "request_admission"
            || admission["amount_micro"] != 0
            || note["format"] != crate::direct_model_pricing::SINGLE_REQUEST_FORMAT
            || note["model"] != price.model
            || note["provider"] != price.provider
            || note["claim"] != format!("{}:{}", claim.worker_id, claim.fencing_token)
        {
            return None;
        }
        if ![reserve, admission].into_iter().all(|row| {
            row["user_id"] == self.wallet
                && row["ref_type"] == "reserve"
                && row["ref_id"] == self.request_id
        }) {
            return None;
        }
        let terms = if let Some(snapshot) = note.get("timer_price") {
            let terms: crate::direct_model_pricing::DirectModelPriceTerms =
                serde_json::from_value(snapshot["terms"].clone()).ok()?;
            if snapshot["witness"] != json!(price)
                || terms.held_micro != amount
                || crate::direct_model_pricing::hold_micro(
                    terms.rates,
                    terms.context_tokens,
                    price.output_tokens,
                    price.margin,
                ) != Some(amount)
            {
                return None;
            }
            Some(terms)
        } else {
            None
        };
        Some(ModelTransportHold {
            held_micro: amount,
            gated: note["timer_transport_gate"] == 1,
            terms,
        })
    }

    pub fn invoice(&self, owner: u64, held: i64, quote: Option<Value>) -> Option<Value> {
        let cost = match &quote {
            Some(quote) => quote["cost_micro"].as_i64()?,
            None => 0,
        };
        Some(json!({
            "version":1,"wallet_user_id":self.wallet,"owner_user_id":owner,
            "request_id":self.request_id,"reserved_micro":held,"prepared_attempt_count":1,
            "quotes":quote.into_iter().collect::<Vec<_>>(),"cost_micro":cost,
        }))
    }

    pub fn observed_quote(&self, hold: &ModelTransportHold, observation: &Value) -> Option<Value> {
        let price = self.price.as_ref()?;
        let terms = hold.terms.as_ref().filter(|_| hold.gated)?;
        let observation: TimerModelObservation =
            serde_json::from_value(observation.clone()).ok()?;
        if !observation.valid() {
            return None;
        }
        let input = observation.usage["prompt_tokens"].as_i64()?;
        let output = observation.usage["completion_tokens"].as_i64()?;
        if input as u64 > terms.context_tokens || output as u64 > price.output_tokens {
            return None;
        }
        let cache = observation.usage["prompt_tokens_details"]["cached_tokens"]
            .as_i64()
            .unwrap_or(0);
        let quote = crate::direct_model_pricing::direct_request_quote(
            terms.rates,
            &price.model,
            &price.provider,
            price.margin,
            [input - cache, output, cache, 0],
            observation.usage,
        )?;
        (quote["cost_micro"].as_i64()? <= hold.held_micro).then_some(quote)
    }
}

pub fn model_check_request_id(owner: u64, poll_count: i64, timer: &str) -> String {
    format!("{MODEL_CHECK_REQUEST_PREFIX}{owner}:{poll_count}:{timer}")
}

/// Derive the poll only from the exact paid observation. A malformed
/// readiness statement can incur a bill but does not advance the timer.
pub fn paid_model_poll(
    observation: &Value,
    timer: &str,
    admission: &EvaluationAdmission,
    now: String,
) -> Option<Value> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Verdict {
        ready: bool,
        reason: String,
    }
    let observation: TimerModelObservation = serde_json::from_value(observation.clone()).ok()?;
    if !observation.valid() {
        return None;
    }
    let verdict: Verdict = serde_json::from_str(&observation.text).ok()?;
    if verdict.reason.chars().count() > 500 {
        return None;
    }
    let model = &admission.payer.as_ref()?.price.as_ref()?.model;
    let tokens = observation.usage["prompt_tokens"]
        .as_i64()?
        .checked_add(observation.usage["completion_tokens"].as_i64()?)?;
    Some(json!({
        "timer_id":timer,"poll_id":evaluation_poll_id(timer, admission.poll_count)?,"poll_time":now,
        "decision":if verdict.ready { "ready" } else { "wait" },"reason":verdict.reason,
        "model":model,"tier":"llm","tokens_used":tokens,
    }))
}

pub fn model_check_request_owner(request: &str) -> Option<u64> {
    let mut fields = request
        .strip_prefix(MODEL_CHECK_REQUEST_PREFIX)?
        .splitn(3, ':');
    let raw_owner = fields.next()?;
    let owner: u64 = raw_owner.parse().ok()?;
    let raw_count = fields.next()?;
    let count: i64 = raw_count.parse().ok()?;
    let timer = fields.next()?;
    (owner > 0
        && owner.to_string() == raw_owner
        && count >= 0
        && count.to_string() == raw_count
        && !timer.is_empty()
        && timer.chars().count() <= 128)
        .then_some(owner)
}

pub fn model_check_instruction(timer: &Value) -> Option<&str> {
    if timer["condition_kind"] != "llm"
        || ["condition_command", "condition_regex", "check_command"]
            .iter()
            .any(|key| !timer[*key].is_null() && timer[*key] != "")
    {
        return None;
    }
    timer["check_instruction"]
        .as_str()
        .filter(|text| !text.trim().is_empty())
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationClaim {
    pub worker_id: String,
    pub fencing_token: u64,
}

impl EvaluationAdmission {
    pub fn valid(&self) -> bool {
        (0..i64::MAX).contains(&self.poll_count)
            && !self.worker_claim.worker_id.is_empty()
            && self.worker_claim.worker_id.chars().count() <= 256
            && (1..=i64::MAX as u64).contains(&self.worker_claim.fencing_token)
            && self
                .payer
                .as_ref()
                .and_then(|payer| payer.price.as_ref())
                .is_none_or(|price| price.valid())
    }
}

pub fn evaluation_job_id(owner: u64, timer: &str, committed_polls: i64) -> String {
    format!("{EVALUATION_JOB_PREFIX}{owner}:{committed_polls}:{timer}")
}

pub fn evaluation_job_identity<'a>(
    owner: u64,
    task: &str,
    payload: &'a Value,
) -> Option<(&'a str, i64)> {
    let timer = payload["timerId"].as_str().filter(|id| !id.is_empty())?;
    let count = payload["pollCount"].as_i64().filter(|count| *count >= 0)?;
    (evaluation_job_id(owner, timer, count) == task).then_some((timer, count))
}

/// Legacy poll IDs include the timer ID when it fits. The ledger already
/// keys its deduplication by timer, so long IDs can use only the ordinal.
pub fn evaluation_poll_id(timer: &str, committed_polls: i64) -> Option<String> {
    let next_poll = committed_polls.checked_add(1)?;
    let suffix = format!("p{next_poll}");
    let full = format!("{timer}.{suffix}");
    Some(if full.chars().count() <= 80 {
        full
    } else {
        suffix
    })
}

/// A ready verdict retains its existing obligation even at the limit.
pub fn evaluation_refusal(timer: &Value, committed_polls: i64) -> Option<&'static str> {
    if timer["status"] != "active" {
        Some("inactive")
    } else if timer["last_poll_decision"] == "ready" {
        Some("ready")
    } else if timer["poll_count"].as_i64() != Some(committed_polls) {
        Some("stale_poll")
    } else {
        match timer["max_polls"].as_i64() {
            Some(0) => None,
            Some(max) if max > committed_polls => None,
            Some(max) if max > 0 => Some("exhausted"),
            _ => Some("invalid_timer"),
        }
    }
}

fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(u) = n.as_u64() {
                u != 0
            } else if let Some(f) = n.as_f64() {
                f != 0.0
            } else {
                false
            }
        }
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

pub fn str_or(val: Option<&Value>, default: &str) -> String {
    match val {
        None | Some(Value::Null) => default.to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Bool(false)) => "False".to_owned(),
        Some(other) => other.to_string(),
    }
}

pub fn format_timer_list(timers: &[Value]) -> String {
    if timers.is_empty() {
        return "No timers found. Use timer_create to create one.".to_owned();
    }
    let mut lines = vec![
        format!("Timer Watchers ({}):", timers.len()),
        "-".repeat(50),
    ];
    for timer in timers {
        let last_decision = match timer.get("last_poll_decision") {
            Some(v) => str_or(Some(v), "-"),
            None => "-".to_owned(),
        };
        let last_reason = truncate_chars(
            &match timer.get("last_poll_reason") {
                Some(v) => str_or(Some(v), ""),
                None => String::new(),
            },
            60,
        );
        lines.push(format!(
            "[{}] [{}]",
            str_or(timer.get("status"), ""),
            str_or(timer.get("id"), ""),
        ));
        lines.push(format!(
            "    Conv: {}...",
            truncate_chars(&str_or(timer.get("conv_id"), ""), 12)
        ));
        lines.push(format!(
            "    Polls: {} / {}",
            str_or(timer.get("poll_count"), "0"),
            str_or(timer.get("max_polls"), "0"),
        ));
        lines.push(format!(
            "    Interval: {}s",
            str_or(timer.get("poll_interval"), "60")
        ));
        lines.push(format!("    Last poll: {last_decision} ({last_reason})"));
        lines.push(format!(
            "    Check: {}",
            truncate_chars(&str_or(timer.get("check_instruction"), ""), 100)
        ));
        lines.push(format!(
            "    Created: {}",
            str_or(timer.get("created_at"), "")
        ));
        lines.push(String::new());
    }
    lines.join("\n")
}

pub fn format_timer_status(timer_id: &str, timer: &Value) -> String {
    let last_poll_at = match timer.get("last_poll_at") {
        Some(v) => str_or(Some(v), "never"),
        None => "never".to_owned(),
    };
    let last_decision = match timer.get("last_poll_decision") {
        Some(v) => str_or(Some(v), "-"),
        None => "-".to_owned(),
    };
    let last_reason = truncate_chars(
        &match timer.get("last_poll_reason") {
            Some(v) => str_or(Some(v), ""),
            None => String::new(),
        },
        100,
    );
    let check_cmd = {
        let raw = match timer.get("check_command") {
            Some(v) => str_or(Some(v), "(none)"),
            None => "(none)".to_owned(),
        };
        let capped = truncate_chars(&raw, 100);
        if capped.is_empty() {
            "(none)".to_owned()
        } else {
            capped
        }
    };
    let mut result = format!(
        "Timer {timer_id}\n  Status: {}\n  Conv: {}\n  Polls: {} / {}\n  Interval: {}s\n  Last poll: {last_poll_at} ({last_decision})\n  Reason: {last_reason}\n  Check: {}\n  Command: {check_cmd}\n  Continuation: {}\n  Created: {}",
        str_or(timer.get("status"), ""),
        truncate_chars(&str_or(timer.get("conv_id"), ""), 12),
        str_or(timer.get("poll_count"), "0"),
        str_or(timer.get("max_polls"), "0"),
        str_or(timer.get("poll_interval"), "60"),
        truncate_chars(&str_or(timer.get("check_instruction"), ""), 200),
        truncate_chars(&str_or(timer.get("continuation_message"), ""), 200),
        str_or(timer.get("created_at"), ""),
    );
    if let Some(triggered) = timer.get("triggered_at") {
        if json_truthy(triggered) {
            result.push_str(&format!("\n  Triggered: {}", str_or(Some(triggered), "")));
        }
    }
    if let Some(exec_task) = timer.get("execution_task_id") {
        if json_truthy(exec_task) {
            result.push_str(&format!("\n  Exec task: {}", str_or(Some(exec_task), "")));
        }
    }
    result
}

pub fn format_timer_log(timer_id: &str, entries: &[Value]) -> String {
    if entries.is_empty() {
        return format!("No poll log entries for timer {timer_id}.");
    }
    let mut lines = vec![format!("Poll Log for {timer_id} (newest first):")];
    for entry in entries {
        let decision = str_or(entry.get("decision"), "").to_uppercase();
        let poll_time = str_or(entry.get("poll_time"), "");
        let reason = truncate_chars(&str_or(entry.get("reason"), ""), 80);
        let tokens = str_or(entry.get("tokens_used"), "0");
        lines.push(format!(
            "  [{decision}] {poll_time} -- {reason} (tokens: {tokens})"
        ));
    }
    lines.join("\n")
}

/// Validate `timer_manage` arguments (`_user_id`, `action`, `timer_id`, `limit`).
pub fn validate_manage_tool(fn_args: &Value) -> Value {
    let owner_id = match fn_args.get("_user_id") {
        Some(Value::Number(n)) => n.as_i64().filter(|&v| v >= 1),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok().filter(|&v| v >= 1),
        _ => None,
    };
    let Some(uid) = owner_id else {
        return json!({"ok": false, "error_text": "Error: Timer tools require an authenticated owner"});
    };
    let action = str_or(fn_args.get("action"), "");
    let timer_id = str_or(fn_args.get("timer_id"), "");
    if action != "list" && timer_id.is_empty() {
        return json!({"ok": false, "error_text": "Error: timer_id is required for this action."});
    }
    if !matches!(action.as_str(), "list" | "cancel" | "status" | "log") {
        return json!({
            "ok": false,
            "error_text": format!("Error: Unknown timer_manage action: {action}. Use cancel/status/list/log."),
        });
    }
    let limit = fn_args.get("limit").and_then(Value::as_i64).unwrap_or(20);
    json!({
        "ok": true,
        "owner_id": uid,
        "action": action,
        "timer_id": timer_id,
        "limit": limit,
    })
}

/// Format `timer_manage` outcome for `list`, `cancel`, `status`, `log`.
pub fn format_manage_outcome(action: &str, timer_id: &str, data: &Value) -> String {
    match action {
        "list" => format_timer_list(data.as_array().map(Vec::as_slice).unwrap_or(&[])),
        "cancel" => {
            if json_truthy(data) {
                format!("Timer {timer_id} cancelled.")
            } else {
                format!("Error: Active timer {timer_id} not found.")
            }
        }
        "status" => {
            if data.is_null() || !data.is_object() {
                format!("Error: Timer {timer_id} not found.")
            } else {
                format_timer_status(timer_id, data)
            }
        }
        "log" => format_timer_log(timer_id, data.as_array().map(Vec::as_slice).unwrap_or(&[])),
        _ => format!("Error: Unknown timer_manage action: {action}. Use cancel/status/list/log."),
    }
}

pub fn specification() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "timer_manage",
            "description": concat!(
                "Manage Timer Watchers — cancel, check status, list active timers, ",
                "or view the poll log."
            ),
            "parameters": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["cancel", "status", "list", "log"],
                        "description": concat!(
                            "'cancel' — cancel an active timer\n",
                            "'status' — get details of a specific timer\n",
                            "'list' — list all timers\n",
                            "'log' — view poll log for a timer"
                        )
                    },
                    "timer_id": {
                        "type": "string",
                        "description": "Timer ID (required for cancel/status/log)"
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Max log entries to return (default 20)",
                        "default": 20
                    }
                },
                "required": ["action"]
            }
        }
    })
}
