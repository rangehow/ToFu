//! Existing review record identities and the scoped SQL transport contract.
use serde_json::{json, Map, Value};

mod requirements;
pub use requirements::{project_criteria, read_requirements, RequirementReadError};

pub const ARTIFACT: &str = "artifact_review_v1";
pub const TURN: &str = "turn_review_v1";
pub const SCOPE: &str = "acceptance_review_scope";

pub enum Target<'a> {
    Artifact(&'a str),
    Turn {
        conversation: &'a str,
        turn: &'a str,
    },
}

pub fn owns(payload: &Map<String, Value>) -> bool {
    matches!(
        payload.get("namespace").and_then(Value::as_str),
        Some(ARTIFACT | TURN)
    ) || payload.contains_key(SCOPE)
}

pub fn key(
    owner: u64,
    tenant: Option<&str>,
    kind: &str,
    target: &Value,
    digest: impl FnOnce(&[u8]) -> String,
) -> String {
    let bytes = serde_json::to_vec(&json!([owner, tenant, kind, target]))
        .expect("review key components are serializable");
    digest(&bytes)
}

pub fn sqlite_scope<'a>(
    owner: u64,
    operation: &str,
    payload: &'a Map<String, Value>,
    digest: impl FnOnce(&[u8]) -> String,
) -> Option<(&'static str, Target<'a>)> {
    let scope = payload.get(SCOPE)?.as_object()?;
    if owner == 0
        || payload.get("user_id")?.as_u64()? != owner
        || payload.get("tenant_id").is_some_and(|tenant| tenant != "")
        || scope.len() != 3
        || !scope.get("tenant")?.is_null()
    {
        return None;
    }
    let kind = scope.get("kind")?.as_str()?;
    if !matches!(kind, "requirements" | "decisions") {
        return None;
    }
    let target = scope.get("target")?;
    let valid_id = |id: &str| !id.is_empty() && id.chars().count() <= 128;
    let identity = match payload.get("namespace")?.as_str()? {
        ARTIFACT => {
            let artifact = target.as_str().filter(|id| valid_id(id))?;
            Target::Artifact(artifact)
        }
        TURN => {
            let [conversation, turn] = target.as_array()?.as_slice() else {
                return None;
            };
            Target::Turn {
                conversation: conversation.as_str().filter(|id| valid_id(id))?,
                turn: turn.as_str().filter(|id| valid_id(id))?,
            }
        }
        _ => return None,
    };
    if payload.get("key")?.as_str()? != key(owner, None, kind, target, digest) {
        return None;
    }
    match operation {
        "record.get" => Some(("query", identity)),
        "record.put" => {
            let doc = payload.get("value")?.as_object()?;
            if doc.get("owner")?.as_u64()? != owner
                || !doc.get("tenant")?.is_null()
                || payload.get("expected_version")?.as_u64().is_none()
            {
                return None;
            }
            Some(("command", identity))
        }
        _ => None,
    }
}
