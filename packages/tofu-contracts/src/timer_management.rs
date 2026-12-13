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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct_model_pricing::{DirectModelPriceTerms, DirectModelPriceWitness};

    fn sample_price() -> (DirectModelPriceWitness, DirectModelPriceTerms) {
        let witness = DirectModelPriceWitness {
            revision: 1,
            offering: "off-1".into(),
            deployment: "dep-1".into(),
            model: "gpt-5".into(),
            provider: "openai".into(),
            tenant_label: String::new(),
            output_tokens: 256,
            margin: 1.0,
        };
        let rates = [1.0, 2.0, 0.5, 0.0];
        let context_tokens = 1_000;
        let held_micro =
            crate::direct_model_pricing::hold_micro(rates, context_tokens, 256, 1.0).unwrap();
        let terms = DirectModelPriceTerms {
            rates,
            context_tokens,
            held_micro,
        };
        (witness, terms)
    }

    fn valid_managed_config(owner: u64, conv: &str, tenant: Option<&str>) -> Value {
        json!({
            "chatMode": "chat",
            "schedulerEnabled": true,
            "_turnPrincipalTenantId": tenant.unwrap_or(""),
            "_conversationExecutionIdentity": {
                "version": 1,
                "attended": true,
                "principal": {
                    "kind": "user",
                    "owner_user_id": owner,
                    "subject_id": "sub-1",
                    "tenant_id": tenant,
                }
            },
            "_conversationWorkspace": {
                "version": 1,
                "kind": "managed",
                "ownerUserId": owner,
                "conversationId": conv,
                "path": "/managed/ws"
            },
            "projectPath": "/managed/ws",
            "projectPaths": ["/managed/ws"],
            "readOnlyPaths": []
        })
    }

    #[test]
    fn literal_timer_arguments_creation_and_creator_evidence_enforce_boundaries() {
        let args = LiteralTimerArguments {
            condition_command: "test -f reports/done.txt".into(),
            continuation_message: "Continue processing".into(),
            max_polls: Some(10),
        };
        assert!(args.valid());
        assert!(LiteralTimerArguments {
            condition_command: "true".into(),
            continuation_message: "go".into(),
            max_polls: None,
        }
        .valid());
        assert!(!LiteralTimerArguments {
            condition_command: "test -f ../escape.txt".into(),
            continuation_message: "go".into(),
            max_polls: Some(1),
        }
        .valid());
        assert!(!LiteralTimerArguments {
            condition_command: "echo hi".into(),
            continuation_message: "go".into(),
            max_polls: Some(1),
        }
        .valid());
        assert!(!LiteralTimerArguments {
            condition_command: "true".into(),
            continuation_message: "   ".into(),
            max_polls: Some(1),
        }
        .valid());
        assert!(!LiteralTimerArguments {
            condition_command: "true".into(),
            continuation_message: "go".into(),
            max_polls: Some(-1),
        }
        .valid());

        let creation = LiteralTimerCreation {
            timer_id: "tm-1".into(),
            conversation_id: "conv-1".into(),
            turn_id: "turn-1".into(),
            attempt_id: "att-1".into(),
            worker_claim: json!({"worker_id": "w1"}),
            arguments: args,
        };
        assert!(creation.valid());
        assert_eq!(creation.task_id(), "conversation-attempt:att-1");

        let stored = creation.storage_fields(7, "2026-12-01T00:00:00Z");
        assert_eq!(stored["timer_id"], "tm-1");
        assert_eq!(stored["user_id"], 7);
        assert_eq!(stored["max_polls"], 10);
        assert_eq!(stored["source_task_id"], "conversation-attempt:att-1");

        let cfg = valid_managed_config(7, "conv-1", Some("t-1"));
        let evidence = creation
            .creator_evidence(7, Some("t-1"), &cfg)
            .expect("valid managed config produces creator evidence");
        assert!(matches_timer_creator_evidence(
            stored.as_object().unwrap(),
            &evidence
        ));
        assert!(creation.creator_evidence(8, Some("t-1"), &cfg).is_none());
        assert!(creation.creator_evidence(7, None, &cfg).is_none());

        let mut bad_evidence = evidence.clone();
        bad_evidence["attempt_id"] = json!("wrong-attempt");
        assert!(!matches_timer_creator_evidence(
            stored.as_object().unwrap(),
            &bad_evidence
        ));
    }

    #[test]
    fn conversation_and_creation_permissions_reject_reserved_roles_and_paths() {
        assert!(permits_literal_creation(&json!({"schedulerEnabled": true})));
        assert!(!permits_literal_creation(
            &json!({"schedulerEnabled": false})
        ));
        assert!(!permits_literal_creation(
            &json!({"schedulerEnabled": true, "planMode": true})
        ));
        assert!(!permits_literal_creation(
            &json!({"schedulerEnabled": true, "dagNodeId": "n1"})
        ));
        assert!(!permits_literal_creation(
            &json!({"schedulerEnabled": true, "sessionRole": "worker"})
        ));
        assert!(permits_literal_creation(
            &json!({"schedulerEnabled": true, "sessionRole": "Unspecified"})
        ));
        assert!(!permits_literal_creation(
            &json!({"schedulerEnabled": true, "project_remote": {}})
        ));

        assert!(permits_literal_conversation("conv-1", &json!({})));
        assert!(!permits_literal_conversation("worker-1", &json!({})));
        assert!(!permits_literal_conversation("coordinator-1", &json!({})));
        assert!(!permits_literal_conversation(
            "conv-1",
            &json!({"workerId": "w1"})
        ));

        assert!(permits_timer_creator_evidence(
            "conv-1",
            &json!({"schedulerEnabled": true, "projectPath": "", "projectPaths": [], "readOnlyPaths": []})
        ));
        assert!(!permits_timer_creator_evidence(
            "conv-1",
            &json!({"schedulerEnabled": true, "projectPath": "/some/dir"})
        ));
    }

    #[test]
    fn workspace_file_literal_due_and_evaluation_refusal_semantics() {
        assert_eq!(
            workspace_file_path("test -f a/b_1-2.txt"),
            Some("a/b_1-2.txt")
        );
        assert_eq!(workspace_file_path("test -f /abs/path"), None);
        assert_eq!(workspace_file_path("test -f a/../b"), None);
        assert_eq!(workspace_file_path("test -f a/$HOME"), None);
        assert_eq!(workspace_file_path("test -d a"), None);

        assert_eq!(workspace_file_result(true).0, "ready");
        assert_eq!(workspace_file_result(false).0, "wait");
        assert_eq!(literal_result(true).0, "ready");
        assert_eq!(literal_result(false).0, "wait");

        let timer = json!({
            "id": "tm-1",
            "status": "active",
            "condition_kind": "code",
            "condition_command": "true",
            "condition_regex": null,
            "poll_count": 2,
            "max_polls": 5,
            "poll_interval": 30,
            "created_at": "2026-12-01T00:00:00Z",
            "last_poll_at": "2026-12-01T00:01:00Z",
            "last_poll_decision": "wait",
        });
        assert_eq!(literal_condition(&timer), Some(true));
        assert_eq!(timer_interval_ms(&timer), Some(30_000));
        assert_eq!(evaluation_refusal(&timer, 2), None);
        assert_eq!(evaluation_refusal(&timer, 1), Some("stale_poll"));
        let due_at = literal_due_at(&timer).expect("active literal timer has due_at");
        assert_eq!(
            due_at,
            crate::utc::parse_timestamp_millis("2026-12-01T00:01:30Z").unwrap()
        );
        let proj = recovery_projection(&timer);
        assert_eq!(proj["due_at_ms"], due_at);
        assert_eq!(proj["interval_ms"], 30_000);

        // Exhausted, inactive, ready, and invalid_timer refusals.
        let mut ready = timer.clone();
        ready["last_poll_decision"] = json!("ready");
        assert_eq!(evaluation_refusal(&ready, 2), Some("ready"));
        assert_eq!(literal_due_at(&ready), None);

        let mut exhausted = timer.clone();
        exhausted["max_polls"] = json!(2);
        assert_eq!(evaluation_refusal(&exhausted, 2), Some("exhausted"));

        let mut unlimited = timer.clone();
        unlimited["max_polls"] = json!(0);
        assert_eq!(evaluation_refusal(&unlimited, 2), None);

        let mut inactive = timer.clone();
        inactive["status"] = json!("cancelled");
        assert_eq!(evaluation_refusal(&inactive, 2), Some("inactive"));

        let mut invalid = timer.clone();
        invalid["max_polls"] = json!(-5);
        assert_eq!(evaluation_refusal(&invalid, 2), Some("invalid_timer"));

        let file_timer = json!({
            "condition_kind": "code",
            "condition_command": "test -f out/ready.flag",
            "condition_regex": ""
        });
        assert_eq!(
            workspace_file_condition(&file_timer),
            Some("out/ready.flag")
        );
        assert_eq!(literal_condition(&file_timer), None);

        // Poll ID respects 80-char cap.
        assert_eq!(evaluation_poll_id("tm-1", 4).as_deref(), Some("tm-1.p5"));
        let long_id = "t".repeat(80);
        assert_eq!(evaluation_poll_id(&long_id, 4).as_deref(), Some("p5"));
        assert_eq!(evaluation_poll_id("tm-1", i64::MAX), None);

        // Evaluation job identity roundtrip.
        let jid = evaluation_job_id(7, "tm-1", 3);
        assert_eq!(
            evaluation_job_identity(7, &jid, &json!({"timerId": "tm-1", "pollCount": 3})),
            Some(("tm-1", 3))
        );
        assert_eq!(
            evaluation_job_identity(8, &jid, &json!({"timerId": "tm-1", "pollCount": 3})),
            None
        );
    }

    #[test]
    fn paid_model_transport_wallet_hold_observation_quote_and_recovery_roundtrip() {
        let (witness, terms) = sample_price();
        let req_id = model_check_request_id(7, 2, "tm-9");
        assert_eq!(model_check_request_owner(&req_id), Some(7));
        assert_eq!(
            model_check_request_owner("timer-model-check:0:2:tm-9"),
            None
        );
        assert_eq!(
            model_check_request_owner("timer-model-check:07:2:tm-9"),
            None
        );
        assert_eq!(model_check_request_owner("wrong:7:2:tm-9"), None);

        let payer = ModelCheckPayer {
            wallet: "wallet-u7".into(),
            request_id: req_id.clone(),
            price: Some(witness),
        };
        assert!(payer.matches(7, "tm-9", 2));
        assert!(!payer.matches(7, "tm-9", 3));

        let claim = EvaluationClaim {
            worker_id: "timer-check:w1".into(),
            fencing_token: 5,
        };
        let entries = payer
            .wallet_entries(&claim, &terms, 1_700_000_000)
            .expect("wallet reserve + admission entries");
        let hold = payer
            .transport_hold(&claim, &entries[0], &entries[1])
            .expect("transport_hold validates wallet entries");
        assert_eq!(hold.held_micro, terms.held_micro);
        assert!(hold.gated);
        assert!(hold.terms.is_some());

        // Tampered claim fails transport_hold.
        let bad_claim = EvaluationClaim {
            worker_id: "timer-check:w1".into(),
            fencing_token: 6,
        };
        assert!(payer
            .transport_hold(&bad_claim, &entries[0], &entries[1])
            .is_none());

        let obs = TimerModelObservation {
            text: json!({"ready": true, "reason": "Build green"}).to_string(),
            finish_reason: "stop".into(),
            usage: json!({
                "prompt_tokens": 100,
                "completion_tokens": 20,
                "total_tokens": 120,
                "prompt_tokens_details": {"cached_tokens": 10},
                "completion_tokens_details": {"reasoning_tokens": 5},
            }),
        };
        let observe_req = ModelTransportRequest {
            action: ModelTransportAction::Observe,
            evaluation: EvaluationAdmission {
                poll_count: 2,
                worker_claim: claim.clone(),
                payer: Some(payer.clone()),
            },
            observation: Some(obs.clone()),
        };
        assert!(observe_req.valid(7, "tm-9"));

        let quote = payer
            .observed_quote(&hold, &json!(obs))
            .expect("observed quote within held micro");
        let invoice = payer
            .invoice(7, hold.held_micro, Some(quote.clone()))
            .expect("invoice builds");
        assert_eq!(invoice["cost_micro"], quote["cost_micro"]);
        assert_eq!(invoice["reserved_micro"], hold.held_micro);

        // Over-context observation is refused by observed_quote.
        let over_context = json!({
            "text": "{\"ready\":true,\"reason\":\"ok\"}",
            "finish_reason": "stop",
            "usage": {"prompt_tokens": 99999, "completion_tokens": 10, "total_tokens": 100009}
        });
        assert!(payer.observed_quote(&hold, &over_context).is_none());

        // Paid poll verdict derived cleanly, while invalid JSON text returns None.
        let poll = paid_model_poll(
            &json!(obs),
            "tm-9",
            &observe_req.evaluation,
            "2026-12-01T00:05:00Z".into(),
        )
        .expect("valid paid poll");
        assert_eq!(poll["decision"], "ready");
        assert_eq!(poll["tokens_used"], 120);
        assert_eq!(poll["model"], "gpt-5");

        let bad_verdict = json!({
            "text": "not json verdict",
            "finish_reason": "stop",
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        });
        assert!(paid_model_poll(
            &bad_verdict,
            "tm-9",
            &observe_req.evaluation,
            "2026-12-01T00:05:00Z".into(),
        )
        .is_none());

        // Recovery publication derives matching PublishObservation request from immutable receipt.
        let receipt = observe_req.observation_record(&payer);
        let recovery = PaidTimerRecovery {
            poll_count: 2,
            wallet: "wallet-u7".into(),
        };
        assert!(recovery.valid());
        assert_eq!(
            recovery.observation_key(7, "tm-9"),
            observe_req.observation_key(&payer)
        );
        let publish = recovery
            .publication(7, "tm-9", &receipt)
            .expect("recovery publication builds");
        assert_eq!(publish.action, ModelTransportAction::PublishObservation);
        assert!(publish.observation.is_none());

        let wrong_wallet = PaidTimerRecovery {
            poll_count: 2,
            wallet: "wallet-other".into(),
        };
        assert!(wrong_wallet.publication(7, "tm-9", &receipt).is_none());

        // LLM instruction detection refuses code commands.
        assert_eq!(
            model_check_instruction(&json!({
                "condition_kind": "llm",
                "check_instruction": "Is PR merged?"
            })),
            Some("Is PR merged?")
        );
        assert_eq!(
            model_check_instruction(&json!({
                "condition_kind": "llm",
                "condition_command": "true",
                "check_instruction": "Is PR merged?"
            })),
            None
        );
    }

    #[test]
    fn tool_validation_and_formatting_cover_all_actions_and_errors() {
        assert_eq!(create_specification()["function"]["name"], CREATE_NAME);
        assert_eq!(specification()["function"]["name"], "timer_manage");

        assert_eq!(
            validate_manage_tool(&json!({"action": "list"}))["ok"],
            false
        );
        assert_eq!(
            validate_manage_tool(&json!({"_user_id": 0, "action": "list"}))["ok"],
            false
        );
        assert_eq!(
            validate_manage_tool(&json!({"_user_id": "7", "action": "list"}))["owner_id"],
            7
        );
        assert_eq!(
            validate_manage_tool(&json!({"_user_id": 7, "action": "cancel"}))["error_text"],
            "Error: timer_id is required for this action."
        );
        let unknown =
            validate_manage_tool(&json!({"_user_id": 7, "action": "pause", "timer_id": "t1"}));
        assert_eq!(unknown["ok"], false);
        assert!(unknown["error_text"]
            .as_str()
            .unwrap()
            .contains("Unknown timer_manage action"));

        assert_eq!(
            format_manage_outcome("list", "", &json!([])),
            "No timers found. Use timer_create to create one."
        );
        assert_eq!(
            format_manage_outcome("cancel", "t1", &json!(true)),
            "Timer t1 cancelled."
        );
        assert_eq!(
            format_manage_outcome("cancel", "t1", &json!(false)),
            "Error: Active timer t1 not found."
        );
        assert_eq!(
            format_manage_outcome("status", "t1", &Value::Null),
            "Error: Timer t1 not found."
        );
        let status_out = format_manage_outcome(
            "status",
            "t1",
            &json!({
                "status": "triggered",
                "conv_id": "conv-1234567890",
                "poll_count": 3,
                "max_polls": 10,
                "poll_interval": 30,
                "triggered_at": "2026-12-01T00:05:00Z",
                "execution_task_id": "exec-9",
            }),
        );
        assert!(status_out.contains("Timer t1"));
        assert!(status_out.contains("Triggered: 2026-12-01T00:05:00Z"));
        assert!(status_out.contains("Exec task: exec-9"));

        assert_eq!(
            format_manage_outcome("log", "t1", &json!([])),
            "No poll log entries for timer t1."
        );
        let log_out = format_manage_outcome(
            "log",
            "t1",
            &json!([{"decision": "wait", "poll_time": "12:00", "reason": "pending", "tokens_used": 40}]),
        );
        assert!(log_out.contains("[WAIT] 12:00 -- pending (tokens: 40)"));
    }
}
