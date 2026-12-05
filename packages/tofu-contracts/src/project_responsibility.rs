//! Finite responsibility terms and the automation definition they authorize.
//! Storage authorities supply scoped records and commit each mutation.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::OnceLock;

pub fn schema() -> &'static Value {
    static SCHEMA: OnceLock<Value> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../contracts/project_responsibility_v1.schema.json"
        ))
        .expect("project responsibility schema")
    })
}

pub struct Allowance {
    pub deadline: f64,
    pub max_runs: u64,
    pub total_tokens: u64,
    pub per_run_tokens: u64,
    pub per_run_seconds: u64,
}

impl Allowance {
    pub fn from_request(request: &Value) -> Option<Self> {
        let allowance = &request["allowance"];
        let budget = &request["assignment"]["budget"];
        let bounded = |value: &Value, schema: &Value| {
            let max = schema["maximum"].as_u64().expect("responsibility maximum");
            value.as_u64().filter(|value| (1..=max).contains(value))
        };
        let fields = &schema()["$defs"]["allowance"]["properties"];
        let create = &schema()["$defs"]["create"]["properties"];
        let token_schema =
            &create["assignment"]["allOf"][1]["properties"]["budget"]["properties"]["maxTokens"];
        let terms = Self {
            deadline: allowance["deadline"]
                .as_f64()
                .filter(|value| value.is_finite() && *value > 0.0)?,
            max_runs: bounded(&allowance["maxRuns"], &fields["maxRuns"])?,
            total_tokens: bounded(&allowance["maxTotalTokens"], &fields["maxTotalTokens"])?,
            per_run_tokens: bounded(&budget["maxTokens"], token_schema)?,
            per_run_seconds: bounded(&request["perRunSeconds"], &create["perRunSeconds"])?,
        };
        (budget["deadline"].as_f64() == Some(terms.deadline)
            && terms.per_run_tokens <= terms.total_tokens)
            .then_some(terms)
    }
}

/// The exact frozen rule for a responsibility. The project owns its action.
pub fn definition(view: &Value, project: &str) -> Value {
    let request = &view["request"];
    json!({
        "schemaVersion": 1,
        "id": view["automationId"],
        "name": request["name"],
        "enabled": true,
        "trigger": request["trigger"],
        "steps": [{
            "id": "responsibility",
            "action": "project.responsibility.run",
            "after": [],
            "arguments": {"projectPath": project, "responsibilityId": view["responsibilityId"]},
        }],
        "policy": {
            "maxRuntimeSeconds": request["perRunSeconds"],
            "maxModelTokens": request["assignment"]["budget"]["maxTokens"],
            "overlap": "serialize",
            "permissionMode": "auto",
            "maxStepAttempts": 1,
        },
    })
}

/// A companion mutation within the definition publication transaction.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Publication {
    pub project_path: String,
    pub expected_version: u64,
    pub binding_revision: u64,
    pub command_id: String,
    pub principal: Value,
    pub request: Value,
}

impl Publication {
    pub fn binding_matches(&self, binding: &Value, owner: u64) -> bool {
        let value = &binding["value"];
        binding["version"] == self.binding_revision
            && value.get("revision").is_none_or(|revision| revision == self.binding_revision)
            && value["user_id"] == owner
            && value["projectPath"] == self.project_path
            && value["conversationId"] == self.request["assignment"]["coordinatorId"]
            && value.get("availability").is_none_or(|availability| availability == "available")
    }

    pub fn created_at(&self, current: Option<&Value>, row: &Value) -> Option<f64> {
        current
            .and_then(|stored| stored["value"]["responsibilities"].as_array())
            .and_then(|rows| rows.iter().find(|prior| {
                prior["view"]["responsibilityId"] == row["view"]["responsibilityId"]
            }))
            .unwrap_or(row)["createdAt"]
            .as_f64()
            .filter(|created| created.is_finite() && *created > 0.0)
    }

    /// Create the row from the trusted publication scope and clock. The digest
    /// implementation comes from the selected storage authority.
    pub fn row(
        &self,
        owner: u64,
        tenant: &str,
        approved_by: &str,
        now_ms: u64,
        digest: impl FnOnce(&[u8]) -> String,
    ) -> Option<Value> {
        let tenant = (!tenant.is_empty()).then_some(tenant);
        let assignment = &self.request["assignment"];
        let allowance = Allowance::from_request(&self.request)?;
        let created_at = now_ms as f64 / 1000.0;
        let text = |value: &str, limit| {
            !value.trim().is_empty() && !value.contains('\0') && value.chars().count() <= limit
        };
        let id_text = |value: &Value| value.as_str().is_some_and(|id| text(id, 256));
        if owner == 0
            || !text(&self.project_path, 4096)
            || !text(&self.command_id, 256)
            || !self.project_path.starts_with('/')
            || (self.project_path != "/" && self.project_path[1..].split('/').any(|part| matches!(part, "" | "." | "..")))
            || self.binding_revision == 0
            || self.principal["kind"] != "user"
            || self.principal["owner_user_id"] != owner
            || self.principal["tenant_id"] != json!(tenant)
            || self.principal["subject_id"] != approved_by
            || self.expected_version > 9_007_199_254_740_991
            || now_ms == 0
            || allowance.deadline <= created_at
            || self.request["projectPath"] != self.project_path
            || assignment["projectPath"] != self.project_path
            || !id_text(&assignment["coordinatorId"])
            || !id_text(&assignment["recipientId"])
            || !id_text(&assignment["model"])
            || !assignment["brief"].as_str().is_some_and(|brief| text(brief, 65_536))
            || assignment["coordinatorId"] == assignment["recipientId"]
            || assignment["authorizationSource"]["conversationId"] != assignment["coordinatorId"]
            || !assignment["authorizationSource"].as_object().is_some_and(|source| source.len() == 3)
            || !id_text(&assignment["authorizationSource"]["turnId"])
            || !assignment["authorizationSource"]["projectionRevision"].as_u64().is_some_and(|revision| revision > 0)
            || assignment["budget"]["maxModelRequests"] != 1
            || !assignment["profile"].is_object()
            || !crate::project_dispatch::tool_free_consultation_profile(&assignment["profile"])
            || ["dependencies", "attachments", "acceptance"].iter().any(|field| {
                assignment.get(field).is_some_and(|value| !value.as_array().is_some_and(Vec::is_empty))
            })
            || ["delegation", "delegationInputHash", "coordinatorWake", "reworkOf"].iter().any(|field| assignment.get(field).is_some())
        {
            return None;
        }
        let identity = json!([owner, tenant, self.project_path, self.command_id]);
        let id = format!("pr_{}", digest(identity.to_string().as_bytes()));
        Some(json!({
            "view": {"responsibilityId":id,"revision":2,"owner":owner,"tenant":tenant,
                "projectPath":self.project_path,"request":self.request,"state":"active",
                "automationId":id,"runsReserved":0,"tokensReserved":0,"occurrences":[]},
            "principal":self.principal,"commandId":self.command_id,"createdAt":created_at,
            "bindingRevision":self.binding_revision,
        }))
    }

    /// Append a new active row or recover its earlier publishing intent.
    /// An exact replay returns no replacement document.
    pub fn append(
        &self,
        current: Option<&Value>,
        row: Value,
        owner: u64,
    ) -> Result<Option<Value>, &'static str> {
        let mut record = match current {
            Some(stored) => stored["value"].clone(),
            None => json!({"owner":owner,"projectPath":self.project_path,"responsibilities":[]}),
        };
        if record["owner"] != owner || record["projectPath"] != self.project_path {
            return Err("Responsibility record binding changed");
        }
        let rows = record["responsibilities"].as_array_mut()
            .ok_or("Responsibility record is malformed")?;
        let id = &row["view"]["responsibilityId"];
        let existing = rows.iter().position(|prior| &prior["view"]["responsibilityId"] == id);
        if let Some(index) = existing {
            let prior = &rows[index];
            if prior["commandId"] != row["commandId"]
                || prior["principal"] != row["principal"]
                || prior["view"]["request"] != row["view"]["request"]
                || prior["view"]["tenant"] != row["view"]["tenant"]
            {
                return Err("Responsibility publication evidence changed");
            }
            if prior["view"]["state"] != "publishing" {
                return Ok(None);
            }
        }
        let version = current.map_or(Some(0), |stored| stored["version"].as_u64());
        if version != Some(self.expected_version) {
            return Err("Responsibility version changed");
        }
        let limits = &schema()["limits"];
        let (max_rows, max_bytes) = (
            limits["responsibilitiesPerProject"].as_u64().expect("responsibility count limit"),
            limits["maxRecordBytes"].as_u64().expect("responsibility bytes limit"),
        );
        if let Some(index) = existing {
            let prior = &mut rows[index];
            if prior["bindingRevision"] != row["bindingRevision"]
                || prior["view"]["revision"] != 1
                || prior["view"]["occurrences"] != json!([])
            {
                return Err("Responsibility publishing intent changed");
            }
            prior["view"] = row["view"].clone();
        } else {
            if rows.len() as u64 >= max_rows {
                return Err("Responsibility capacity reached");
            }
            rows.push(row);
        }
        if serde_json::to_vec(&record).map_err(|_| "Invalid responsibility record")?.len() as u64 > max_bytes {
            return Err("Responsibility record exceeds its byte bound");
        }
        Ok(Some(record))
    }
}
