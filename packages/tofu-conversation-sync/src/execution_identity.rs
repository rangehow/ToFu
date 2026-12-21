//! Accepted conversation execution identity and capability policy, ported from
//! `packages/tofu-conversation-sync/src`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use serde_json::{json, Map, Value};

pub const MANUAL_DETECT_ACTION: &str = "schedule_manage.run.provider_probe_daily";
pub const ANTIGRAVITY_EXTERNAL_RUNTIME_ACTION: &str = "external_runtime.local_cli.antigravity";
pub const OPENCODE_EXTERNAL_RUNTIME_ACTION: &str = "external_runtime.local_cli.opencode";
pub const CODEX_EXTERNAL_RUNTIME_ACTION: &str = "external_runtime.local_cli.codex";
pub const CLAUDE_EXTERNAL_RUNTIME_ACTION: &str = "external_runtime.local_cli.claude";
pub const COMMAND_CODE_EXTERNAL_RUNTIME_ACTION: &str = "external_runtime.local_cli.command_code";
pub const QWEN_EXTERNAL_RUNTIME_ACTION: &str = "external_runtime.local_cli.qwen";
pub const KIRO_EXTERNAL_RUNTIME_ACTION: &str = "external_runtime.local_cli.kiro";
pub const COPILOT_EXTERNAL_RUNTIME_ACTION: &str = "external_runtime.local_cli.copilot";
pub const GEMINI_EXTERNAL_RUNTIME_ACTION: &str = "external_runtime.local_cli.gemini";

/// Map a canonical external-runtime subscription ID to its capability grant action.
pub fn external_runtime_action_for(subscription: &str) -> Option<&'static str> {
    match subscription {
        "antigravity" => Some(ANTIGRAVITY_EXTERNAL_RUNTIME_ACTION),
        "opencode" => Some(OPENCODE_EXTERNAL_RUNTIME_ACTION),
        "codex" => Some(CODEX_EXTERNAL_RUNTIME_ACTION),
        "claude" => Some(CLAUDE_EXTERNAL_RUNTIME_ACTION),
        "command_code" => Some(COMMAND_CODE_EXTERNAL_RUNTIME_ACTION),
        "qwen" => Some(QWEN_EXTERNAL_RUNTIME_ACTION),
        "kiro" => Some(KIRO_EXTERNAL_RUNTIME_ACTION),
        "copilot" => Some(COPILOT_EXTERNAL_RUNTIME_ACTION),
        "gemini" => Some(GEMINI_EXTERNAL_RUNTIME_ACTION),
        _ => None,
    }
}

/// The `(runtime, subscription)` selection an external-runtime action requires.
pub fn external_runtime_selection_for_action(action: &str) -> Option<(&'static str, &'static str)> {
    match action {
        ANTIGRAVITY_EXTERNAL_RUNTIME_ACTION => Some(("acp", "antigravity")),
        OPENCODE_EXTERNAL_RUNTIME_ACTION => Some(("opencode_acp", "opencode")),
        CODEX_EXTERNAL_RUNTIME_ACTION => Some(("codex_app_server", "codex")),
        CLAUDE_EXTERNAL_RUNTIME_ACTION => Some(("claude_code", "claude")),
        COMMAND_CODE_EXTERNAL_RUNTIME_ACTION => Some(("command_code_acp", "command_code")),
        QWEN_EXTERNAL_RUNTIME_ACTION => Some(("qwen_acp", "qwen")),
        KIRO_EXTERNAL_RUNTIME_ACTION => Some(("kiro_acp", "kiro")),
        COPILOT_EXTERNAL_RUNTIME_ACTION => Some(("copilot_acp", "copilot")),
        GEMINI_EXTERNAL_RUNTIME_ACTION => Some(("gemini_acp", "gemini")),
        _ => None,
    }
}

#[derive(Clone, Debug)]
pub struct IdentityContract {
    pub version: i64,
    pub config_key: String,
    pub worker_execution_config_key: String,
    pub reserved_fields: BTreeSet<String>,
    pub envelope_fields: BTreeSet<String>,
    pub principal_fields: BTreeSet<String>,
    pub supported_kinds: BTreeSet<String>,
    pub execution_scopes: Vec<Value>,
    pub capability_field: String,
    pub capability_grants: BTreeMap<String, String>,
    pub binding_field: String,
    pub binding_fields: Vec<String>,
}

impl IdentityContract {
    pub fn from_value(v: &Value) -> Result<Self, String> {
        let obj = v
            .as_object()
            .ok_or_else(|| "contract must be an object".to_owned())?;
        let str_field = |k: &str| -> Result<String, String> {
            obj.get(k)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| format!("missing string contract field {k}"))
        };
        let str_set = |k: &str| -> Result<BTreeSet<String>, String> {
            let arr = obj
                .get(k)
                .and_then(Value::as_array)
                .ok_or_else(|| format!("missing array contract field {k}"))?;
            let mut set = BTreeSet::new();
            for item in arr {
                let s = item
                    .as_str()
                    .ok_or_else(|| format!("non-string entry in {k}"))?;
                set.insert(s.to_owned());
            }
            Ok(set)
        };
        let version = obj
            .get("version")
            .and_then(Value::as_i64)
            .ok_or_else(|| "missing version".to_owned())?;
        let config_key = str_field("configKey")?;
        let worker_execution_config_key = obj
            .get("workerExecutionConfigKey")
            .and_then(Value::as_str)
            .unwrap_or("_conversationWorkerExecution")
            .to_owned();
        let mut reserved_fields = str_set("reservedConfigFields")?;
        reserved_fields.insert(worker_execution_config_key.clone());
        let envelope_fields = str_set("fields")?;
        let principal_fields = str_set("principalFields")?;
        let supported_kinds = str_set("supportedPrincipalKinds")?;
        let execution_scopes = obj
            .get("executionScopes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let capability_field = str_field("optionalCapabilityField")?;
        let binding_field = str_field("capabilityBindingField")?;
        let binding_fields = obj
            .get("capabilityBindingFields")
            .and_then(Value::as_array)
            .ok_or_else(|| "missing capabilityBindingFields".to_owned())?
            .iter()
            .map(|x| {
                x.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| "non-string binding field".to_owned())
            })
            .collect::<Result<Vec<_>, _>>()?;
        let grants_obj = obj
            .get("capabilityGrants")
            .and_then(Value::as_object)
            .ok_or_else(|| "missing capabilityGrants".to_owned())?;
        let mut capability_grants = BTreeMap::new();
        for (k, val) in grants_obj {
            let scope = val
                .as_str()
                .ok_or_else(|| format!("grant scope for {k} must be string"))?;
            capability_grants.insert(k.clone(), scope.to_owned());
        }
        Ok(Self {
            version,
            config_key,
            worker_execution_config_key,
            reserved_fields,
            envelope_fields,
            principal_fields,
            supported_kinds,
            execution_scopes,
            capability_field,
            capability_grants,
            binding_field,
            binding_fields,
        })
    }

    /// Load and parse the identity & worker lifecycle contracts directly from `repo_root/contracts/`.
    pub fn load_from_repo_root(repo_root: &str) -> Result<(Self, Value), String> {
        let contracts_dir = Path::new(repo_root).join("contracts");
        let id_raw =
            fs::read_to_string(contracts_dir.join("conversation_execution_identity_v1.json"))
                .map_err(|e| format!("failed to read execution identity contract: {e}"))?;
        let wk_raw = fs::read_to_string(contracts_dir.join("worker_job_lifecycle_v1.json"))
            .map_err(|e| format!("failed to read worker lifecycle contract: {e}"))?;
        let mut id_val: Value = serde_json::from_str(&id_raw)
            .map_err(|e| format!("invalid execution identity contract JSON: {e}"))?;
        let wk_val: Value = serde_json::from_str(&wk_raw)
            .map_err(|e| format!("invalid worker lifecycle contract JSON: {e}"))?;
        let worker_key = wk_val
            .get("conversationExecutionWitness")
            .and_then(|w| w.get("configKey"))
            .and_then(Value::as_str)
            .ok_or_else(|| "missing conversationExecutionWitness.configKey".to_owned())?
            .to_owned();
        if let Some(obj) = id_val.as_object_mut() {
            obj.insert(
                "workerExecutionConfigKey".to_owned(),
                Value::String(worker_key.clone()),
            );
        }
        let contract = Self::from_value(&id_val)?;
        let review_source = id_val
            .get("reviewSource")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let meta = json!({
            "configKey": contract.config_key,
            "workerExecutionConfigKey": contract.worker_execution_config_key,
            "reservedConfigFields": contract.reserved_fields.iter().cloned().collect::<Vec<_>>(),
            "reviewSourceConfigKey": review_source.get("configKey").cloned().unwrap_or(Value::Null),
            "reviewSourceSchema": review_source.get("schema").cloned().unwrap_or(Value::Null),
            "bindingField": contract.binding_field,
            "bindingFields": contract.binding_fields,
        });
        Ok((contract, meta))
    }
}

/// Drop reserved execution authority keys without inspecting untrusted values.
pub fn public_execution_fields(
    value: &Map<String, Value>,
    reserved_keys: &BTreeSet<String>,
) -> Map<String, Value> {
    let mut out = Map::with_capacity(value.len());
    for (k, v) in value {
        if !reserved_keys.contains(k) {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

/// Consume an issuance marker atomically with durable Attempt creation.
pub fn bind_accepted_capabilities(
    config: &Value,
    envelope_key: &str,
    binding_field: &str,
    binding_fields: &[String],
    identities: &[Value],
) -> (Value, bool) {
    let Some(cfg_obj) = config.as_object() else {
        return (config.clone(), false);
    };
    let Some(envelope_obj) = cfg_obj.get(envelope_key).and_then(Value::as_object) else {
        return (config.clone(), false);
    };
    let Some(binding_val) = envelope_obj.get(binding_field) else {
        return (config.clone(), false);
    };
    if !binding_val.is_null() {
        return (config.clone(), false);
    }
    let mut bound = Map::new();
    for (field, id_val) in binding_fields.iter().zip(identities.iter()) {
        bound.insert(field.clone(), id_val.clone());
    }
    let mut new_env = envelope_obj.clone();
    new_env.insert(binding_field.to_owned(), Value::Object(bound));
    let mut new_cfg = cfg_obj.clone();
    new_cfg.insert(envelope_key.to_owned(), Value::Object(new_env));
    (Value::Object(new_cfg), true)
}

/// Only issue request-conditioned execution grants when the attempt selects them.
pub fn capability_applicable(action: &str, config: &Map<String, Value>) -> bool {
    if let Some((want_runtime, want_sub)) = external_runtime_selection_for_action(action) {
        let Some(raw) = config.get("externalRuntime").and_then(Value::as_object) else {
            return false;
        };
        let runtime = raw
            .get("runtime")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let sub = raw
            .get("subscription")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        return runtime == want_runtime && sub == want_sub;
    }
    true
}

pub enum CapabilityIssuance<'a> {
    None,
    Applicable,
    Only(&'a str),
}

/// Build the captured execution identity config from validated principal payload.
pub fn capture_execution_identity(
    contract: &IdentityContract,
    config: &Map<String, Value>,
    owner: i64,
    principal_kind: &str,
    subject_id: &str,
    tenant_id: Option<&str>,
    principal_scopes: &[String],
    issuance: CapabilityIssuance<'_>,
) -> Result<Map<String, Value>, String> {
    if !contract.supported_kinds.contains(principal_kind) {
        return Err("Nonhuman conversation execution requires trusted grant admission".to_owned());
    }
    let mut accepted = public_execution_fields(config, &contract.reserved_fields);
    accepted.insert(
        "_turnPrincipalTenantId".to_owned(),
        Value::String(tenant_id.unwrap_or("").to_owned()),
    );
    let frozen_principal = json!({
        "kind": "user",
        "subject_id": subject_id,
        "owner_user_id": owner,
        "tenant_id": tenant_id,
        "scopes": contract.execution_scopes,
    });
    let mut envelope = Map::new();
    envelope.insert("version".to_owned(), Value::from(contract.version));
    envelope.insert("principal".to_owned(), frozen_principal);
    envelope.insert("attended".to_owned(), Value::Bool(true));

    if !matches!(issuance, CapabilityIssuance::None) {
        let has_scope = |needed: &str| -> bool {
            principal_scopes
                .iter()
                .any(|s| s == needed || s == "*" || s == "admin")
        };
        let mut caps: Vec<String> = contract
            .capability_grants
            .iter()
            .filter_map(|(action, scope)| {
                let selected = match issuance {
                    CapabilityIssuance::None => false,
                    CapabilityIssuance::Applicable => true,
                    CapabilityIssuance::Only(allowed) => action == allowed,
                };
                if selected && has_scope(scope) && capability_applicable(action, &accepted) {
                    Some(action.clone())
                } else {
                    None
                }
            })
            .collect();
        caps.sort();
        if !caps.is_empty() {
            envelope.insert(
                contract.capability_field.clone(),
                Value::Array(caps.into_iter().map(Value::String).collect()),
            );
            envelope.insert(contract.binding_field.clone(), Value::Null);
        }
    }
    accepted.insert(contract.config_key.clone(), Value::Object(envelope));
    Ok(accepted)
}

/// Validate a durable accepted execution-identity envelope or legacy user config.
/// Returns the validated principal payload (`kind`, `subject_id`, `owner_user_id`,
/// `tenant_id`, `scopes`) on success, or the exact PermissionError message.
pub fn validate_restore_execution_identity(
    contract: &IdentityContract,
    config: &Map<String, Value>,
    owner: i64,
) -> Result<Value, String> {
    if !config.contains_key(&contract.config_key) {
        let kind_ok = match config.get("_turnPrincipalKind") {
            None => true,
            Some(Value::String(s)) if s == "user" => true,
            _ => false,
        };
        let attended_ok = matches!(config.get("_attended"), None | Some(Value::Bool(true)));
        let unattended_ok = matches!(config.get("_unattended"), None | Some(Value::Bool(false)));
        if !kind_ok
            || !attended_ok
            || !unattended_ok
            || config.contains_key("_principal")
            || config.contains_key("_principalContext")
            || config.contains_key("_conversationExecutionAdmission")
        {
            return Err("Legacy conversation identity cannot admit nonhuman execution".to_owned());
        }
        let tenant = match config.get("_turnPrincipalTenantId") {
            None => "",
            Some(Value::String(s)) => s.as_str(),
            _ => return Err("Invalid legacy conversation tenant identity".to_owned()),
        };
        if tenant.chars().count() > 256 {
            return Err("Invalid legacy conversation tenant identity".to_owned());
        }
        return Ok(json!({
            "kind": "user",
            "subject_id": format!("user:{owner}"),
            "owner_user_id": owner,
            "tenant_id": if tenant.is_empty() { Value::Null } else { Value::String(tenant.to_owned()) },
            "scopes": [],
        }));
    }

    let Some(envelope) = config.get(&contract.config_key).and_then(Value::as_object) else {
        return Err("Invalid accepted conversation execution identity".to_owned());
    };
    let env_keys: BTreeSet<String> = envelope
        .keys()
        .filter(|k| k.as_str() != contract.capability_field && k.as_str() != contract.binding_field)
        .cloned()
        .collect();
    let version_ok = envelope
        .get("version")
        .and_then(Value::as_i64)
        .is_some_and(|v| v == contract.version);
    let attended_ok = envelope.get("attended") == Some(&Value::Bool(true));
    if env_keys != contract.envelope_fields || !version_ok || !attended_ok {
        return Err("Invalid accepted conversation execution identity".to_owned());
    }

    let capabilities: Vec<String> = match envelope.get(&contract.capability_field) {
        None => Vec::new(),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(action) = item.as_str() else {
                    return Err("Invalid accepted conversation capabilities".to_owned());
                };
                if !contract.capability_grants.contains_key(action) {
                    return Err("Invalid accepted conversation capabilities".to_owned());
                }
                out.push(action.to_owned());
            }
            let mut dedup_sorted = out.clone();
            dedup_sorted.sort();
            dedup_sorted.dedup();
            if out != dedup_sorted {
                return Err("Invalid accepted conversation capabilities".to_owned());
            }
            out
        }
        _ => return Err("Invalid accepted conversation capabilities".to_owned()),
    };

    let Some(payload) = envelope.get("principal").and_then(Value::as_object) else {
        return Err("Invalid accepted conversation principal identity".to_owned());
    };
    let payload_keys: BTreeSet<String> = payload.keys().cloned().collect();
    let kind_ok = payload
        .get("kind")
        .and_then(Value::as_str)
        .is_some_and(|k| contract.supported_kinds.contains(k));
    let owner_ok = payload
        .get("owner_user_id")
        .and_then(Value::as_i64)
        .is_some_and(|v| v == owner);
    let subject_ok = payload
        .get("subject_id")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty() && s.chars().count() <= 256);
    let tenant_val = payload.get("tenant_id");
    let tenant_str: Option<&str> = match tenant_val {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() && s.chars().count() <= 256 => {
            Some(s.as_str())
        }
        _ => return Err("Invalid accepted conversation principal identity".to_owned()),
    };
    let scopes_ok = payload
        .get("scopes")
        .and_then(Value::as_array)
        .is_some_and(|s| s == &contract.execution_scopes);
    if payload_keys != contract.principal_fields
        || !kind_ok
        || !owner_ok
        || !subject_ok
        || !scopes_ok
    {
        return Err("Invalid accepted conversation principal identity".to_owned());
    }

    let expected_tenant = tenant_str.unwrap_or("");
    let actual_tenant_matches = match config.get("_turnPrincipalTenantId") {
        None => expected_tenant.is_empty(),
        Some(Value::String(s)) => s == expected_tenant,
        _ => false,
    };
    if !actual_tenant_matches {
        return Err("Accepted conversation tenant identity does not match".to_owned());
    }

    if !capabilities.is_empty() || envelope.contains_key(&contract.binding_field) {
        let Some(binding) = envelope
            .get(&contract.binding_field)
            .and_then(Value::as_object)
        else {
            return Err("Accepted conversation capability binding does not match".to_owned());
        };
        let expected_keys: BTreeSet<String> = contract.binding_fields.iter().cloned().collect();
        let actual_keys: BTreeSet<String> = binding.keys().cloned().collect();
        let all_nonempty = contract.binding_fields.iter().all(|k| {
            binding
                .get(k)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
        });
        if capabilities.is_empty() || actual_keys != expected_keys || !all_nonempty {
            return Err("Accepted conversation capability binding does not match".to_owned());
        }
    }

    Ok(Value::Object(payload.clone()))
}

/// Validate durable detect records (`attempt` and `turn`) before restoring principal.
pub fn validate_durable_detect_records(
    contract: &IdentityContract,
    attempt: &Map<String, Value>,
    turn: &Map<String, Value>,
    conversation_id: &str,
    turn_id: &str,
    attempt_id: &str,
    running_task_id: Option<&str>,
) -> Result<(), String> {
    let expected_identity = [
        ("conversationId", conversation_id),
        ("turnId", turn_id),
        ("attemptId", attempt_id),
    ];
    let id_mismatch = expected_identity
        .iter()
        .any(|(k, v)| attempt.get(*k).and_then(Value::as_str) != Some(*v));
    let current_ok = turn.get("currentAttemptId").and_then(Value::as_str) == Some(attempt_id);
    let status = attempt.get("status").and_then(Value::as_str).unwrap_or("");
    let status_ok = matches!(status, "pending" | "running");
    let running_ok = match running_task_id {
        None => true,
        Some(tid) => {
            status == "running" && attempt.get("taskId").and_then(Value::as_str) == Some(tid)
        }
    };
    if id_mismatch || !current_ok || !status_ok || !running_ok {
        return Err("Detect attempt is not the current accepted execution".to_owned());
    }
    let config = attempt
        .get("config")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let envelope = config.get(&contract.config_key).and_then(Value::as_object);
    let mut identity_map = Map::new();
    for (k, v) in expected_identity {
        identity_map.insert(k.to_owned(), Value::String(v.to_owned()));
    }
    let has_cap = envelope
        .and_then(|e| e.get(&contract.capability_field))
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|x| x.as_str() == Some(MANUAL_DETECT_ACTION)));
    let binding_ok = envelope
        .and_then(|e| e.get(&contract.binding_field))
        .is_some_and(|b| b == &Value::Object(identity_map));
    if config.contains_key("_projectDispatchAdmission")
        || envelope.is_none()
        || !binding_ok
        || !has_cap
    {
        return Err("Detect capability was not issued for this attempt".to_owned());
    }
    Ok(())
}

/// Validate worker job and claim state for a live detect worker.
pub fn validate_detect_worker_job(
    contract: &IdentityContract,
    attempt: &Map<String, Value>,
    job: Option<&Map<String, Value>>,
    principal_tenant_id: &str,
) -> Result<Value, String> {
    let err = || "Detect worker is cancelled or does not own the accepted Attempt".to_owned();
    let attempt_id = attempt
        .get("attemptId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let task_id = attempt.get("taskId").and_then(Value::as_str).unwrap_or("");
    let expected_task_id = format!("conversation-attempt:{attempt_id}");
    let Some(job) = job else {
        return Err(err());
    };
    let payload = job.get("payload").and_then(Value::as_object);
    let claim = attempt
        .get("config")
        .and_then(Value::as_object)
        .and_then(|c| c.get(&contract.worker_execution_config_key))
        .and_then(Value::as_object)
        .and_then(|w| w.get("claim"))
        .cloned();
    let claim_owner = job.get("claimOwner").and_then(Value::as_str).unwrap_or("");
    let fencing_token = job.get("fencingToken").cloned().unwrap_or(Value::Null);
    let fencing_truthy = match &fencing_token {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_i64().map(|i| i != 0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        _ => true,
    };
    let cancel_truthy = match job.get("cancelRequestedAtMs") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Number(n)) => n.as_i64().map(|i| i != 0).unwrap_or(true),
        _ => true,
    };
    let expected_claim = json!({
        "worker_id": claim_owner,
        "fencing_token": fencing_token,
    });
    let payload_ok = payload.is_some_and(|p| {
        p.get("contract").and_then(Value::as_str) == Some("tofu.conversation-attempt-job/v1")
            && contract
                .binding_fields
                .iter()
                .all(|f| p.get(f) == attempt.get(f))
    });
    if task_id != expected_task_id
        || job.get("taskKind").and_then(Value::as_str) != Some("conversation-attempt")
        || job.get("status").and_then(Value::as_str) != Some("running")
        || cancel_truthy
        || claim_owner.is_empty()
        || !fencing_truthy
        || claim.as_ref() != Some(&expected_claim)
        || job.get("tenantId").and_then(Value::as_str) != Some(principal_tenant_id)
        || !payload_ok
    {
        return Err(err());
    }
    Ok(expected_claim)
}

pub fn validate_detect_claim_state(state: Option<&Map<String, Value>>) -> Result<(), String> {
    let ok = state.is_some_and(|s| {
        s.get("ok") == Some(&Value::Bool(true))
            && s.get("cancelRequestedAtMs").and_then(Value::as_i64) == Some(0)
    });
    if !ok {
        return Err("Detect worker claim is stale or cancelled".to_owned());
    }
    Ok(())
}

/// Check whether `config` carries a manual detect capability binding matching
/// `(conversation_id, config["_turnId"], config["_attemptId"])`.
pub fn extract_manual_detect_binding(
    contract: &IdentityContract,
    config: &Map<String, Value>,
    conversation_id: &str,
) -> Result<Option<(String, String, String)>, String> {
    if config.contains_key("_projectDispatchAdmission") {
        return Ok(None);
    }
    let Some(envelope) = config.get(&contract.config_key).and_then(Value::as_object) else {
        return Ok(None);
    };
    let has_cap = envelope
        .get(&contract.capability_field)
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|x| x.as_str() == Some(MANUAL_DETECT_ACTION)));
    if !has_cap {
        return Ok(None);
    }
    let Some(binding) = envelope
        .get(&contract.binding_field)
        .and_then(Value::as_object)
    else {
        return Err("Detect capability belongs to another conversation Turn or Attempt".to_owned());
    };
    let b_conv = binding.get("conversationId").and_then(Value::as_str);
    let b_turn = binding.get("turnId").and_then(Value::as_str);
    let b_att = binding.get("attemptId").and_then(Value::as_str);
    if b_conv != Some(conversation_id)
        || b_turn != config.get("_turnId").and_then(Value::as_str)
        || b_att != config.get("_attemptId").and_then(Value::as_str)
    {
        return Err("Detect capability belongs to another conversation Turn or Attempt".to_owned());
    }
    Ok(Some((
        conversation_id.to_owned(),
        b_turn.unwrap_or("").to_owned(),
        b_att.unwrap_or("").to_owned(),
    )))
}

/// Check whether `config` carries a valid bound Antigravity local CLI grant matching `principal`.
pub fn has_external_runtime_antigravity_admission(
    contract: &IdentityContract,
    config: &Map<String, Value>,
    owner: i64,
    expected_principal: &Value,
    conversation_id: &str,
) -> bool {
    has_external_runtime_admission(
        contract,
        config,
        owner,
        expected_principal,
        conversation_id,
        ANTIGRAVITY_EXTERNAL_RUNTIME_ACTION,
    )
}

/// Check whether `config` carries a valid bound grant for `action` matching `principal`.
pub fn has_external_runtime_admission(
    contract: &IdentityContract,
    config: &Map<String, Value>,
    owner: i64,
    expected_principal: &Value,
    conversation_id: &str,
    action: &str,
) -> bool {
    if config.contains_key("_projectDispatchAdmission") {
        return false;
    }
    let Some(envelope) = config.get(&contract.config_key).and_then(Value::as_object) else {
        return false;
    };
    let has_cap = envelope
        .get(&contract.capability_field)
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|x| x.as_str() == Some(action)));
    if !has_cap {
        return false;
    }
    let Some(binding) = envelope
        .get(&contract.binding_field)
        .and_then(Value::as_object)
    else {
        return false;
    };
    let expected_keys: BTreeSet<String> = contract.binding_fields.iter().cloned().collect();
    let actual_keys: BTreeSet<String> = binding.keys().cloned().collect();
    if actual_keys != expected_keys {
        return false;
    }
    let turn_id = config.get("_turnId").and_then(Value::as_str).unwrap_or("");
    let attempt_id = config
        .get("_attemptId")
        .and_then(Value::as_str)
        .unwrap_or("");
    if conversation_id.is_empty() || turn_id.is_empty() || attempt_id.is_empty() {
        return false;
    }
    if binding.get("conversationId").and_then(Value::as_str) != Some(conversation_id)
        || binding.get("turnId").and_then(Value::as_str) != Some(turn_id)
        || binding.get("attemptId").and_then(Value::as_str) != Some(attempt_id)
    {
        return false;
    }
    match validate_restore_execution_identity(contract, config, owner) {
        Ok(restored) => &restored == expected_principal,
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_contract() -> IdentityContract {
        IdentityContract::from_value(&json!({
            "version": 1,
            "configKey": "_conversationExecutionIdentity",
            "workerExecutionConfigKey": "_conversationWorkerExecution",
            "fields": ["version", "principal", "attended"],
            "principalFields": ["kind", "subject_id", "owner_user_id", "tenant_id", "scopes"],
            "supportedPrincipalKinds": ["user"],
            "executionScopes": [],
            "optionalCapabilityField": "capabilities",
            "capabilityBindingField": "capabilityBinding",
            "capabilityBindingFields": ["conversationId", "turnId", "attemptId"],
            "capabilityGrants": {
                "external_runtime.local_cli.antigravity": "admin",
                "external_runtime.local_cli.opencode": "admin",
                "schedule_manage.run.provider_probe_daily": "agents:scheduler"
            },
            "reservedConfigFields": ["_conversationExecutionIdentity", "_turnOwnerUserId", "_turnPrincipalTenantId"]
        }))
        .unwrap()
    }

    #[test]
    fn capture_bind_and_restore_round_trip() {
        let contract = test_contract();
        let cfg = json!({"model": "m", "_turnOwnerUserId": 999})
            .as_object()
            .unwrap()
            .clone();
        let captured = capture_execution_identity(
            &contract,
            &cfg,
            7,
            "user",
            "user:7",
            Some("t1"),
            &["agents:scheduler".to_owned()],
            CapabilityIssuance::Applicable,
        )
        .unwrap();
        assert!(!captured.contains_key("_turnOwnerUserId"));
        let (bound, changed) = bind_accepted_capabilities(
            &Value::Object(captured),
            &contract.config_key,
            &contract.binding_field,
            &contract.binding_fields,
            &[json!("c1"), json!("t1"), json!("a1")],
        );
        assert!(changed);
        let restored =
            validate_restore_execution_identity(&contract, bound.as_object().unwrap(), 7).unwrap();
        assert_eq!(restored["owner_user_id"], 7);
        assert_eq!(restored["tenant_id"], "t1");
    }

    #[test]
    fn opencode_selection_issues_only_opencode_grant_and_admits() {
        let contract = test_contract();
        let cfg = json!({
            "model": "opencode/big-pickle",
            "externalRuntime": {"runtime": "opencode_acp", "subscription": "opencode"}
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(capability_applicable(
            OPENCODE_EXTERNAL_RUNTIME_ACTION,
            &cfg
        ));
        assert!(!capability_applicable(
            ANTIGRAVITY_EXTERNAL_RUNTIME_ACTION,
            &cfg
        ));
        let captured = capture_execution_identity(
            &contract,
            &cfg,
            1,
            "user",
            "user:1",
            None,
            &["admin".to_owned()],
            CapabilityIssuance::Only(OPENCODE_EXTERNAL_RUNTIME_ACTION),
        )
        .unwrap();
        let (bound, changed) = bind_accepted_capabilities(
            &Value::Object(captured),
            &contract.config_key,
            &contract.binding_field,
            &contract.binding_fields,
            &[json!("c1"), json!("t1"), json!("a1")],
        );
        assert!(changed);
        let bound_obj = bound.as_object().unwrap().clone();
        let mut with_ids = bound_obj.clone();
        with_ids.insert("_turnId".into(), json!("t1"));
        with_ids.insert("_attemptId".into(), json!("a1"));
        let principal = validate_restore_execution_identity(&contract, &with_ids, 1).unwrap();
        assert!(has_external_runtime_admission(
            &contract,
            &with_ids,
            1,
            &principal,
            "c1",
            OPENCODE_EXTERNAL_RUNTIME_ACTION,
        ));
        assert!(!has_external_runtime_admission(
            &contract,
            &with_ids,
            1,
            &principal,
            "c1",
            ANTIGRAVITY_EXTERNAL_RUNTIME_ACTION,
        ));
        // Wrong selection never issues the grant.
        let other = json!({
            "model": "x",
            "externalRuntime": {"runtime": "acp", "subscription": "antigravity"}
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(!capability_applicable(
            OPENCODE_EXTERNAL_RUNTIME_ACTION,
            &other
        ));
    }

    #[test]
    fn all_registered_external_cli_actions_bind_and_verify_roundtrip() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        let (contract, _) = IdentityContract::load_from_repo_root(root.to_str().unwrap()).unwrap();
        let pairs = [
            ("acp", "antigravity"),
            ("opencode_acp", "opencode"),
            ("codex_app_server", "codex"),
            ("claude_code", "claude"),
            ("command_code_acp", "command_code"),
            ("qwen_acp", "qwen"),
            ("kiro_acp", "kiro"),
            ("copilot_acp", "copilot"),
            ("gemini_acp", "gemini"),
        ];
        for (driver, sub) in pairs {
            let action = external_runtime_action_for(sub).expect("action");
            assert_eq!(
                external_runtime_selection_for_action(action),
                Some((driver, sub))
            );
            assert_eq!(
                contract.capability_grants.get(action).map(String::as_str),
                Some("admin"),
                "contract must grant {action}"
            );
            let cfg = json!({
                "model": "test-model",
                "externalRuntime": {"runtime": driver, "subscription": sub}
            })
            .as_object()
            .unwrap()
            .clone();
            assert!(capability_applicable(action, &cfg));
            let captured = capture_execution_identity(
                &contract,
                &cfg,
                1,
                "user",
                "user:1",
                None,
                &["admin".to_owned()],
                CapabilityIssuance::Only(action),
            )
            .unwrap();
            let (bound, changed) = bind_accepted_capabilities(
                &Value::Object(captured),
                &contract.config_key,
                &contract.binding_field,
                &contract.binding_fields,
                &[json!("c1"), json!("t1"), json!("a1")],
            );
            assert!(changed);
            let mut with_ids = bound.as_object().unwrap().clone();
            with_ids.insert("_turnId".into(), json!("t1"));
            with_ids.insert("_attemptId".into(), json!("a1"));
            let principal = validate_restore_execution_identity(&contract, &with_ids, 1).unwrap();
            assert!(has_external_runtime_admission(
                &contract, &with_ids, 1, &principal, "c1", action,
            ));
        }
        assert_eq!(external_runtime_action_for("unknown"), None);
    }

    #[test]
    fn loads_contracts_directly_from_repo_root() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap();
        let (contract, meta) =
            IdentityContract::load_from_repo_root(root.to_str().unwrap()).unwrap();
        assert_eq!(meta["configKey"], contract.config_key);
        assert_eq!(
            meta["workerExecutionConfigKey"],
            contract.worker_execution_config_key
        );
        assert!(contract
            .reserved_fields
            .contains(&contract.worker_execution_config_key));
        assert!(meta["reviewSourceConfigKey"].is_string());
    }
}
