//! Resolve requirement generations without opening review decisions or artifact bodies.
use super::{key, Target, ARTIFACT, SCOPE, TURN};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::{collections::HashSet, sync::OnceLock};

#[derive(Debug)]
pub enum RequirementReadError<E> {
    Unavailable,
    Storage(E),
}

pub fn project_criteria(
    requirements: &Map<String, Value>,
    revision: i64,
    hash: impl Fn(&[u8]) -> String,
) -> Value {
    let criteria = requirements
        .get("criteria")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let generation = requirements
        .get("objectiveGeneration")
        .unwrap_or(&Value::Null);
    let mut constraints: Vec<_> = criteria
        .iter()
        .filter(|item| item["kind"] == "constraint")
        .collect();
    constraints.sort_by(|a, b| {
        a["id"]
            .as_str()
            .unwrap_or("")
            .cmp(b["id"].as_str().unwrap_or(""))
    });
    let scope = json!([generation, constraints]);
    let projected: Vec<_> = criteria
        .iter()
        .map(|item| {
            let binding = if item["kind"] == "requirement" {
                &scope
            } else {
                generation
            };
            let mut version = json!([item, binding]);
            version.sort_all_objects();
            let digest = hash(&serde_json::to_vec(&version).expect("requirement evidence is JSON"));
            json!({"id":item["id"],"text":item["text"],"kind":item["kind"],"digest":digest})
        })
        .collect();
    json!({
        "requirementsRevision": revision,
        "objective": requirements.get("objective").and_then(Value::as_str).unwrap_or(""),
        "criteria": projected,
    })
}

pub fn read_requirements<E>(
    owner: u64,
    tenant: Option<&str>,
    conversation: &str,
    target: Target<'_>,
    mut query: impl FnMut(&'static str, Map<String, Value>) -> Result<Value, E>,
    hash: impl Fn(&[u8]) -> String,
) -> Result<Value, RequirementReadError<E>> {
    use RequirementReadError::{Storage, Unavailable};

    let mut query = |operation, payload: Value| {
        query(
            operation,
            payload.as_object().expect("review request object").clone(),
        )
        .map_err(Storage)
    };
    let (namespace, record_target) = match target {
        Target::Artifact(id) => {
            let mut parent = id.to_owned();
            let mut seen = HashSet::new();
            loop {
                if !seen.insert(parent.clone()) {
                    return Err(Unavailable);
                }
                let row = query(
                    "artifact.get",
                    json!({
                        "user_id":owner,"artifact_id":parent,"include_content":false,
                    }),
                )?;
                if row["id"] != parent
                    || row["conv_id"] != conversation
                    || row["source"] == "response_asset"
                {
                    return Err(Unavailable);
                }
                let Some(next) = row["parent_id"].as_str().filter(|id| !id.is_empty()) else {
                    break (ARTIFACT, Value::String(parent));
                };
                parent = next.to_owned();
            }
        }
        Target::Turn {
            conversation: turn_conversation,
            turn,
        } => {
            if turn_conversation != conversation {
                return Err(Unavailable);
            }
            let record_turn = original_turn(owner, tenant, conversation, turn, &mut query)?;
            (TURN, json!([conversation, record_turn]))
        }
    };
    let lookup = json!({
        "user_id": owner,
        "namespace": namespace,
        "key": key(owner, tenant, "requirements", &record_target, &hash),
        (SCOPE): {"kind":"requirements","target":record_target,"tenant":tenant},
    });
    let record = query("record.get", lookup)?;
    if record.is_null() {
        return Ok(project_criteria(&Map::new(), 0, hash));
    }
    let requirements = record["value"].as_object().ok_or(Unavailable)?;
    if requirements.get("owner").and_then(Value::as_u64) != Some(owner)
        || requirements.get("tenant").and_then(Value::as_str) != tenant
    {
        return Err(Unavailable);
    }
    let revision = record["version"].as_i64().ok_or(Unavailable)?;
    Ok(project_criteria(requirements, revision, hash))
}

fn original_turn<E>(
    owner: u64,
    tenant: Option<&str>,
    conversation: &str,
    turn: &str,
    query: &mut impl FnMut(&'static str, Value) -> Result<Value, RequirementReadError<E>>,
) -> Result<String, RequirementReadError<E>> {
    use RequirementReadError::Unavailable;
    let get_turn = |id| json!({"user_id":owner,"conversation_id":conversation,"turn_id":id});
    let get_attempt = |id| json!({"user_id":owner,"attempt_id":id,"include_execution_config":true});
    let target = query("turn.get", get_turn(turn))?;
    if !is_owned_turn(&target, conversation, turn) {
        return Err(Unavailable);
    }
    let Some(attempt_id) = target["currentAttemptId"]
        .as_str()
        .filter(|id| !id.is_empty())
    else {
        return Ok(turn.to_owned());
    };
    let attempt = query("turn.attempt.get", get_attempt(attempt_id))?;
    if !is_owned_attempt(&attempt, attempt_id, conversation, turn) {
        return Err(Unavailable);
    }
    let contract = review_source_contract();
    let config_key = contract["configKey"]
        .as_str()
        .expect("review source config key");
    let Some(value) = attempt["config"].get(config_key) else {
        return Ok(turn.to_owned());
    };
    let source: ReviewSource = serde_json::from_value(value.clone()).map_err(|_| Unavailable)?;
    let tenant = tenant.unwrap_or_default();
    if !source.valid(&contract["schema"])
        || source.owner != owner
        || source.tenant != tenant
        || source.conversation != conversation
        || source.turn == turn
        || !attempt_tenant_matches(&attempt, tenant)
    {
        return Err(Unavailable);
    }
    let original = query("turn.get", get_turn(&source.turn))?;
    if !is_owned_turn(&original, conversation, &source.turn)
        || original["currentAttemptId"] != source.attempt
    {
        return Err(Unavailable);
    }
    let original_attempt = query("turn.attempt.get", get_attempt(&source.attempt))?;
    if !is_owned_attempt(
        &original_attempt,
        &source.attempt,
        conversation,
        &source.turn,
    ) || !attempt_tenant_matches(&original_attempt, tenant)
        || original_attempt["taskId"] != source.task
        || original_attempt["config"].get(config_key).is_some()
    {
        return Err(Unavailable);
    }
    Ok(source.turn)
}

fn is_owned_turn(row: &Value, conversation: &str, turn: &str) -> bool {
    row["turnId"] == turn
        && row["conversationId"] == conversation
        && row["actor"] == "assistant"
        && row["laneId"] == "main"
}

fn is_owned_attempt(row: &Value, attempt: &str, conversation: &str, turn: &str) -> bool {
    row["attemptId"] == attempt && row["conversationId"] == conversation && row["turnId"] == turn
}

fn attempt_tenant_matches(row: &Value, tenant: &str) -> bool {
    match row["config"].get("_turnPrincipalTenantId") {
        Some(Value::String(actual)) => actual == tenant,
        None => tenant.is_empty(),
        _ => false,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewSource {
    version: u64,
    owner: u64,
    tenant: String,
    conversation: String,
    turn: String,
    attempt: String,
    task: String,
}

impl ReviewSource {
    fn valid(&self, schema: &Value) -> bool {
        let properties = &schema["properties"];
        if properties["version"]["const"].as_u64() != Some(self.version) {
            return false;
        }
        [
            ("tenant", &self.tenant),
            ("conversation", &self.conversation),
            ("turn", &self.turn),
            ("attempt", &self.attempt),
            ("task", &self.task),
        ]
        .into_iter()
        .all(|(field, value)| {
            let length = value.chars().count() as u64;
            let property = &properties[field];
            let minimum = property["minLength"].as_u64().unwrap_or_default();
            let maximum = property["maxLength"]
                .as_u64()
                .expect("review source field bound");
            (minimum..=maximum).contains(&length)
        })
    }
}

fn review_source_contract() -> &'static Value {
    static CONTRACT: OnceLock<Value> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        let mut identity: Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../contracts/conversation_execution_identity_v1.json"
        )))
        .expect("conversation execution identity contract");
        identity["reviewSource"].take()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding(bytes: &[u8]) -> String {
        String::from_utf8(bytes.to_vec()).expect("test JSON")
    }

    #[test]
    fn continued_turn_reads_original_requirements_only_while_the_attempt_is_current() {
        let source = json!({
            "version":1,"owner":7,"tenant":"","conversation":"conv",
            "turn":"original","attempt":"original-attempt","task":"original-task",
        });
        let requirements = json!({
            "owner":7,"tenant":null,"objectiveGeneration":"one",
            "criteria":[{"id":"readable","kind":"requirement","text":"Readable result"}],
        });
        let read = |current_origin: &str| {
            read_requirements(
                7,
                None,
                "conv",
                Target::Turn {
                    conversation: "conv",
                    turn: "continued",
                },
                |operation, payload| -> Result<Value, ()> {
                    assert_eq!(payload["user_id"], 7);
                    let row = match operation {
                        "turn.get" if payload["turn_id"] == "continued" => json!({
                            "turnId":"continued","conversationId":"conv","actor":"assistant",
                            "laneId":"main","currentAttemptId":"continued-attempt",
                        }),
                        "turn.attempt.get" if payload["attempt_id"] == "continued-attempt" => {
                            json!({
                                "attemptId":"continued-attempt","conversationId":"conv","turnId":"continued",
                                "config":{"_turnPrincipalTenantId":"","_turnReviewSource":source},
                            })
                        }
                        "turn.get" if payload["turn_id"] == "original" => json!({
                            "turnId":"original","conversationId":"conv","actor":"assistant","laneId":"main",
                            "currentAttemptId":current_origin,
                        }),
                        "turn.attempt.get" if payload["attempt_id"] == "original-attempt" => {
                            json!({
                                "turnId":"original","conversationId":"conv","attemptId":"original-attempt",
                                "taskId":"original-task","config":{},
                            })
                        }
                        "record.get" => {
                            assert_eq!(payload["namespace"], TURN);
                            assert_eq!(payload[SCOPE]["target"], json!(["conv", "original"]));
                            assert_eq!(payload[SCOPE]["kind"], "requirements");
                            json!({"version":2,"value":requirements})
                        }
                        _ => panic!("unexpected read {operation}"),
                    };
                    Ok(row)
                },
                binding,
            )
        };
        let view = read("original-attempt").unwrap();
        assert_eq!(view["requirementsRevision"], 2);
        assert_eq!(view["criteria"][0]["text"], "Readable result");
        assert!(matches!(
            read("replacement-attempt"),
            Err(RequirementReadError::Unavailable)
        ));
    }

    #[test]
    fn artifact_criterion_does_not_read_a_foreign_lineage_parent() {
        let mut reads = Vec::new();
        let result = read_requirements(
            7,
            None,
            "conv",
            Target::Artifact("child"),
            |operation, payload| {
                assert_eq!(operation, "artifact.get");
                assert_eq!(payload["include_content"], false);
                reads.push(operation);
                Ok::<_, ()>(if payload["artifact_id"] == "child" {
                    json!({"id":"child","conv_id":"conv","parent_id":"foreign"})
                } else {
                    json!({"id":"foreign","conv_id":"other","parent_id":""})
                })
            },
            binding,
        );
        assert!(matches!(result, Err(RequirementReadError::Unavailable)));
        assert_eq!(reads.len(), 2);
    }
}
