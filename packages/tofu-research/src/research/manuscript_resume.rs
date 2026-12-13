//! Verify retained Research action journals and apply an acknowledged, no-tool
//! manuscript response. The execution owner checks process death and journals
//! without later calls, then commits the workspace and terminal record together.

use serde_json::{json, Value};

use crate::error::ResearchError;
use crate::json_util::{canonical_digest, decode_strict_json, sha256_hex, StrictJsonOptions};

use super::program::readiness;
use super::records_action::{
    apply_action_result_core, binding_applies, normalize_workspace, research_direction_hash,
};

const JOURNAL_PART_CHARS: usize = 30_000;

pub struct RetainedMaterial<'a> {
    pub manifest: &'a Value,
    pub parts: &'a [Value],
}

pub struct ManuscriptJournal<'a> {
    pub admission: &'a Value,
    pub basis: &'a Value,
    pub intent: &'a Value,
    pub usage: &'a Value,
    pub request: RetainedMaterial<'a>,
    pub response: RetainedMaterial<'a>,
}

#[derive(Debug)]
pub enum ManuscriptResumeError {
    Unsupported,
    InvalidJournal,
    WorkspaceChanged,
    InvalidManuscript(ResearchError),
}

fn valid_hash(value: &Value, length: usize) -> bool {
    value.as_str().is_some_and(|s| {
        s.len() == length
            && s.bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    })
}

fn bound_row<'a>(row: &'a Value, binding: &Value) -> Result<&'a Value, ManuscriptResumeError> {
    let value = &row["value"];
    if row["version"] == 1 && value["schema_version"] == 1 && value["binding"] == *binding {
        Ok(value)
    } else {
        Err(ManuscriptResumeError::InvalidJournal)
    }
}

fn read_material(
    retained: &RetainedMaterial<'_>,
    binding: &Value,
    prefix: &str,
    digest: &Value,
) -> Result<Value, ManuscriptResumeError> {
    use ManuscriptResumeError::InvalidJournal;
    let header = bound_row(retained.manifest, binding)?;
    let digest_key = format!("{prefix}_digest");
    let chars_key = format!("{prefix}_chars");
    let chars = header[chars_key]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| *n > 0)
        .ok_or(InvalidJournal)?;
    let hashes = header["parts"].as_array().ok_or(InvalidJournal)?;
    if &header[digest_key] != digest
        || !valid_hash(digest, 64)
        || hashes.len() != retained.parts.len()
        || hashes.len() != chars.div_ceil(JOURNAL_PART_CHARS)
    {
        return Err(InvalidJournal);
    }
    let mut original = String::new();
    let mut remaining = chars;
    for (row, hash) in retained.parts.iter().zip(hashes) {
        let part = bound_row(row, binding)?;
        let content = part["content"].as_str().ok_or(InvalidJournal)?;
        let length = content.chars().count();
        if &part["content_digest"] != hash
            || !valid_hash(hash, 64)
            || hash != &sha256_hex(content.as_bytes())
            || length != remaining.min(JOURNAL_PART_CHARS)
        {
            return Err(InvalidJournal);
        }
        original.push_str(content);
        remaining -= length;
    }
    if remaining != 0 || digest != &sha256_hex(original.as_bytes()) {
        return Err(InvalidJournal);
    }
    let material = decode_strict_json(
        &original,
        StrictJsonOptions {
            reject_nonfinite: true,
            ..Default::default()
        },
    )
    .map_err(|_| InvalidJournal)?;
    if digest != &canonical_digest(&material) {
        return Err(InvalidJournal);
    }
    Ok(material)
}

// The legacy stream compatibility reason defaults to "stop" when a finish
// event is missing. Phase messages came from native terminal output, which
// separately reports incomplete generation. The writer kept passive reasoning
// before the phase messages without a replay marker for this sequence.
fn confirmed_final_answer(message: &Value) -> Option<&str> {
    let text = message["content"].as_str()?;
    let (final_answer, leading) = message["_responses_items"].as_array()?.split_last()?;
    if leading.iter().any(|item| item["type"] != "reasoning")
        || final_answer["type"] != "message"
        || final_answer["role"] != "assistant"
        || final_answer["phase"] != "final_answer"
        || final_answer
            .get("status")
            .is_some_and(|status| status != "completed")
        || (!final_answer["agent"].is_null() && final_answer["agent"]["agent_name"] != "/root")
    {
        return None;
    }
    let content = final_answer["content"].as_array()?;
    if content.is_empty() {
        return None;
    }
    let mut remaining = text;
    for part in content {
        if part["type"] != "output_text" {
            return None;
        }
        remaining = remaining.strip_prefix(part["text"].as_str()?)?;
    }
    remaining.is_empty().then_some(text)
}

pub(super) struct VerifiedFirstAnswer<'a> {
    pub(super) payload: Value,
    pub(super) usage: &'a Value,
    direction: String,
    lang: &'a str,
    revision: i64,
}

pub(super) fn verify_first_answer<'a>(
    journal: &'a ManuscriptJournal<'a>,
    action: &str,
    owner_id: u64,
    task_id: &str,
    workspace: &Value,
) -> Result<VerifiedFirstAnswer<'a>, ManuscriptResumeError> {
    use ManuscriptResumeError::{InvalidJournal, InvalidManuscript, Unsupported, WorkspaceChanged};
    let binding = &journal.admission["value"]["binding"];
    bound_row(journal.admission, binding)?;
    let lang = binding["lang"]
        .as_str()
        .filter(|s| matches!(*s, "en" | "zh"))
        .ok_or(InvalidJournal)?;
    let revision = binding["revision"]
        .as_i64()
        .filter(|n| *n >= 0)
        .ok_or(InvalidJournal)?;
    if owner_id == 0
        || binding["user_id"] != owner_id
        || binding["task_id"] != task_id
        || task_id.is_empty()
        || task_id.len() > 160
        || !task_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        || !valid_hash(&binding["direction_hash"], 32)
        || !valid_hash(&binding["basis_digest"], 64)
    {
        return Err(InvalidJournal);
    }
    let basis = &bound_row(journal.basis, binding)?["basis"];
    if binding["basis_digest"] != canonical_digest(basis) {
        return Err(InvalidJournal);
    }
    let intent = bound_row(journal.intent, binding)?;
    let usage = bound_row(journal.usage, binding)?;
    let response = bound_row(journal.response.manifest, binding)?;
    if intent["ordinal"] != 1
        || intent["round_index"] != 0
        || intent["request_snapshot_version"] != 1
        || intent["response_snapshot_version"] != 1
        || usage["usage_mapping_received"] != true
    {
        return Err(Unsupported);
    }
    if !valid_hash(&intent["admission_id"], 32)
        || usage["admission_id"] != intent["admission_id"]
        || response["admission_id"] != intent["admission_id"]
        || usage["ordinal"] != 1
        || response["ordinal"] != 1
        || usage["response_digest"] != response["response_digest"]
        || intent["requested_model"].as_str().is_none_or(str::is_empty)
    {
        return Err(InvalidJournal);
    }

    let request_header = bound_row(journal.request.manifest, binding)?;
    let request = read_material(
        &journal.request,
        binding,
        "request",
        &intent["request_digest"],
    )?;
    let definition = &request["action_definition"];
    if definition["action"] != action || definition["confirm_external_writes"] != false {
        return Err(Unsupported);
    }
    let direction = definition["direction"].as_str().ok_or(InvalidJournal)?;
    if request["messages"].as_array().is_none_or(Vec::is_empty)
        || request["tools"].as_array().is_none()
        || !intent["max_output"].is_u64()
        || request["max_output"] != intent["max_output"]
        || *definition != request_header["action_definition"]
        || research_direction_hash(&definition["direction"]) != binding["direction_hash"]
        || definition["lang"] != lang
        || definition["expected_revision"] != revision
        || definition["tool_epoch_hash"]
            .as_str()
            .is_none_or(str::is_empty)
    {
        return Err(InvalidJournal);
    }
    let policy = &definition["logical_budget"];
    let snapshot = &usage["usage_snapshot"];
    let before = &intent["usage_before"];
    let tokens = snapshot["agent_tokens"].as_u64().ok_or(InvalidJournal)?;
    let token_limit = policy["token_budget"].as_u64().ok_or(InvalidJournal)?;
    let dispatch_limit = policy["dispatch_budget"].as_u64().ok_or(InvalidJournal)?;
    if before["agent_dispatches"] != 1
        || before["calls"] != 0
        || snapshot["agent_dispatches"] != 1
        || snapshot["calls"] != 1
        || before["unmetered_calls"] != 0
        || snapshot["unmetered_calls"] != 0
        || before["budget_ignored"] == true
        || snapshot["budget_ignored"] == true
        || snapshot["agent_token_budget"] != token_limit
        || before["agent_token_budget"] != token_limit
        || snapshot["agent_dispatch_budget"] != dispatch_limit
        || before["agent_dispatch_budget"] != dispatch_limit
        || (token_limit > 0 && tokens > token_limit)
        || snapshot["total_tokens"]
            .as_u64()
            .is_none_or(|total| total < tokens)
        || snapshot["version"].as_str().is_none_or(str::is_empty)
    {
        return Err(InvalidJournal);
    }

    let response = read_material(
        &journal.response,
        binding,
        "response",
        &usage["response_digest"],
    )?;
    let message = &response["message"];
    if response["finish"] != "stop"
        || message["role"] != "assistant"
        || !(message["tool_calls"].is_null()
            || message["tool_calls"].as_array().is_some_and(Vec::is_empty))
    {
        return Err(Unsupported);
    }
    let text = confirmed_final_answer(message).ok_or(Unsupported)?;
    let proposal = decode_strict_json(
        text,
        StrictJsonOptions {
            reject_nonfinite: true,
            ..Default::default()
        },
    )
    .map_err(InvalidManuscript)?;
    if !proposal.is_object() {
        return Err(Unsupported);
    }

    if let Some(bindings) = workspace
        .get("capability_bindings")
        .filter(|value| !value.is_null())
    {
        let bindings = bindings.as_array().ok_or(InvalidJournal)?;
        for binding in bindings {
            let capability = binding["capability"].as_str().ok_or(InvalidJournal)?;
            let enabled = binding["enabled"].as_bool().ok_or(InvalidJournal)?;
            if enabled && binding_applies(action, capability) {
                return Err(Unsupported);
            }
        }
    }
    let mut current_basis =
        json!({"hypothesis":workspace["hypothesis"],"protocol":workspace["protocol"]});
    if workspace["selected_idea_source_task_id"]
        .as_str()
        .is_some_and(|s| !s.is_empty())
    {
        current_basis["selected_idea_id"] = workspace["selected_idea_id"].clone();
        current_basis["selected_idea_source_task_id"] =
            workspace["selected_idea_source_task_id"].clone();
    }
    if workspace["revision"] != revision || *basis != current_basis {
        return Err(WorkspaceChanged);
    }
    Ok(VerifiedFirstAnswer {
        payload: proposal,
        usage: snapshot,
        direction: direction.into(),
        lang,
        revision,
    })
}

/// Return the updated workspace and the original accounted result for a
/// first-call manuscript whose provider returned a final JSON object.
pub fn prepare_manuscript_settlement(
    journal: &ManuscriptJournal<'_>,
    owner_id: u64,
    task_id: &str,
    workspace: &Value,
    now: i64,
) -> Result<Value, ManuscriptResumeError> {
    let response = verify_first_answer(journal, "manuscript", owner_id, task_id, workspace)?;
    if !(response.payload["manuscript"].is_object()
        || response.payload["source_updates"].is_array())
    {
        return Err(ManuscriptResumeError::Unsupported);
    }
    prepare_verified_update(
        "manuscript",
        workspace,
        &response.payload,
        &response,
        task_id,
        now,
    )
}

pub(super) fn prepare_verified_update(
    action: &str,
    workspace: &Value,
    proposal: &Value,
    response: &VerifiedFirstAnswer<'_>,
    task_id: &str,
    now: i64,
) -> Result<Value, ManuscriptResumeError> {
    use ManuscriptResumeError::{InvalidJournal, InvalidManuscript};
    let updated = apply_action_result_core(
        action,
        workspace,
        proposal,
        &[],
        task_id,
        &[],
        now,
        false,
        None,
        None,
        None,
        "",
    )
    .map_err(InvalidManuscript)?;
    let next = response.revision.checked_add(1).ok_or(InvalidJournal)?;
    let mut saved = normalize_workspace(&response.direction, response.lang, &updated, next)
        .map_err(InvalidManuscript)?;
    saved["updated_at"] = json!(now);
    let readiness = readiness(&saved).map_err(InvalidManuscript)?;
    Ok(json!({
        "action":action, "summary": proposal["summary"].as_str().unwrap_or_default(),
        "workspace": saved, "readiness": readiness, "tool_receipts": [],
        "binding_problems": [], "usage_snapshot": response.usage,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_util::canonical_json_sorted;

    fn row(binding: &Value, fields: Value) -> Value {
        let mut value = fields.as_object().unwrap().clone();
        value.insert("schema_version".into(), json!(1));
        value.insert("binding".into(), binding.clone());
        json!({"version":1, "value":value})
    }

    fn material(binding: &Value, kind: &str, body: &Value) -> (Value, Vec<Value>) {
        let content = canonical_json_sorted(body);
        let digest = canonical_digest(body);
        let mut manifest = json!({"parts":[digest]});
        manifest[format!("{kind}_digest")] = json!(digest);
        manifest[format!("{kind}_chars")] = json!(content.chars().count());
        (
            row(binding, manifest),
            vec![row(
                binding,
                json!({"content_digest":digest, "content":content}),
            )],
        )
    }

    #[test]
    fn retained_reasoning_does_not_authorize_effects_or_ambiguous_answers() {
        let reasoning = json!({"type":"reasoning","id":"rs_fixture","summary":[]});
        let answer = json!({"type":"message","role":"assistant","phase":"final_answer",
                           "content":[{"type":"output_text","text":"draft"}]});
        let check = |items: Vec<Value>| {
            let message = json!({"role":"assistant","content":"draft","_responses_items":items});
            confirmed_final_answer(&message).is_some()
        };
        assert!(check(vec![answer.clone()]));
        assert!(check(vec![reasoning.clone(), answer.clone()]));
        let mut split = answer.clone();
        split["content"] = json!([
            {"type":"output_text","text":"dra"},
            {"type":"output_text","text":"ft"}
        ]);
        split["status"] = json!("completed");
        split["agent"] = json!({"agent_name":"/root"});
        assert!(check(vec![reasoning.clone(), split.clone()]));
        let mut unresolved = split.clone();
        unresolved["status"] = json!("in_progress");
        assert!(!check(vec![unresolved]));
        let mut foreign = split.clone();
        foreign["agent"] = json!({"agent_name":"/worker"});
        assert!(!check(vec![foreign]));
        split["content"][1]["type"] = json!("refusal");
        assert!(!check(vec![split]));
        assert!(!check(vec![reasoning.clone()]));
        assert!(!check(vec![answer.clone(), reasoning.clone()]));
        assert!(!check(vec![answer.clone(), answer.clone()]));
        for kind in [
            "function_call",
            "custom_tool_call",
            "web_search_call",
            "program_output",
            "compaction",
            "tofu_replay_order",
        ] {
            assert!(!check(vec![json!({"type":kind}), answer.clone()]));
        }
        let mut mismatched = answer;
        mismatched["content"][0]["text"] = json!("different draft");
        assert!(!check(vec![reasoning, mismatched]));
    }

    #[test]
    fn restores_accounted_manuscript_and_rejects_tampered_or_inapplicable_evidence() {
        let workspace = normalize_workspace("Evidence", "en", &json!({}), 7).unwrap();
        let basis = json!({"hypothesis":workspace["hypothesis"],"protocol":workspace["protocol"]});
        let binding = json!({
            "user_id": 11, "task_id":"task", "direction_hash":research_direction_hash(&json!("Evidence")),
            "lang":"en", "revision":7, "basis_digest":canonical_digest(&basis)
        });
        let admission = row(&binding, json!({}));
        let basis_row = row(&binding, json!({"basis":basis}));
        let definition = json!({
            "action":"manuscript","confirm_external_writes":false,"direction":"Evidence","lang":"en",
            "expected_revision":7,"tool_epoch_hash":"epoch",
            "logical_budget":{"token_budget":1000,"dispatch_budget":2}, "model_override":"test"
        });
        let request = json!({"action_definition":definition, "max_output":100,
                             "messages":[{"role":"user","content":"Write"}], "tools":[]});
        let (mut request_header, request_parts) = material(&binding, "request", &request);
        request_header["value"]["action_definition"] = definition;
        let content =
            json!({"summary":"A recovered draft","manuscript":{"title":"Draft"}}).to_string();
        let response = json!({"finish":"stop","message":{"role":"assistant","content":content,
        "_responses_items":[
            {"type":"reasoning","id":"rs_fixture","encrypted_content":"opaque","summary":[]},
            {"type":"message","role":"assistant","phase":"final_answer",
             "content":[{"type":"output_text","text":&content[..1]},
                        {"type":"output_text","text":&content[1..]}]}
        ]}});
        assert!(confirmed_final_answer(&json!({"role":"assistant","content":content})).is_none());
        let (mut response_header, mut response_parts) = material(&binding, "response", &response);
        let call_id = "0123456789abcdef0123456789abcdef";
        response_header["value"]["admission_id"] = json!(call_id);
        response_header["value"]["ordinal"] = json!(1);
        let mut snapshot = json!({"version":"v1","calls":0,"agent_dispatches":1,"agent_tokens":0,"total_tokens":0,
            "agent_token_budget":1000,"agent_dispatch_budget":2,"unmetered_calls":0});
        let intent = row(
            &binding,
            json!({"ordinal":1,"round_index":0,"admission_id":call_id,
            "requested_model":"test","request_digest":canonical_digest(&request),"max_output":100,
            "request_snapshot_version":1,"response_snapshot_version":1,"usage_before":snapshot}),
        );
        snapshot["calls"] = json!(1);
        snapshot["agent_tokens"] = json!(47);
        snapshot["total_tokens"] = json!(47);
        let usage = row(
            &binding,
            json!({
                "ordinal":1,"admission_id":call_id,"usage_mapping_received":true,
                "response_digest":canonical_digest(&response),"usage_snapshot":snapshot
            }),
        );
        let verify = |owner, workspace: &Value, response_parts: &[Value]| {
            prepare_manuscript_settlement(
                &ManuscriptJournal {
                    admission: &admission,
                    basis: &basis_row,
                    intent: &intent,
                    usage: &usage,
                    request: RetainedMaterial {
                        manifest: &request_header,
                        parts: &request_parts,
                    },
                    response: RetainedMaterial {
                        manifest: &response_header,
                        parts: response_parts,
                    },
                },
                owner,
                "task",
                workspace,
                42,
            )
        };
        let proposed = verify(11, &workspace, &response_parts).unwrap();
        assert_eq!(proposed["workspace"]["revision"], 8);
        assert_eq!(proposed["workspace"]["stage"], "writing");
        assert_eq!(proposed["workspace"]["manuscript"]["title"], "Draft");
        assert_eq!(proposed["usage_snapshot"]["agent_tokens"], 47);
        assert_eq!(proposed["tool_receipts"], json!([]));
        assert!(!proposed.to_string().contains("rs_fixture"));

        let mut with_other_tools = workspace.clone();
        with_other_tools["capability_bindings"] = json!([{
            "capability":"compute.submit","provider":"retained","tool":"mcp__retained__submit",
            "schema_hash":"schema","enabled":true,"argument_defaults":{},"notes":"",
        }]);
        let recovered = verify(11, &with_other_tools, &response_parts).unwrap();
        assert_eq!(
            recovered["workspace"]["capability_bindings"],
            with_other_tools["capability_bindings"]
        );
        with_other_tools["capability_bindings"][0]["capability"] = json!("literature.search");
        assert!(matches!(
            verify(11, &with_other_tools, &response_parts),
            Err(ManuscriptResumeError::Unsupported)
        ));
        with_other_tools["capability_bindings"][0]["enabled"] = json!(false);
        let disabled_recovered = verify(11, &with_other_tools, &response_parts)
            .expect("disabled literature binding does not block manuscript recovery");
        assert_eq!(disabled_recovered["workspace"]["revision"], 8);

        assert!(matches!(
            verify(12, &workspace, &response_parts),
            Err(ManuscriptResumeError::InvalidJournal)
        ));
        let mut stale = workspace.clone();
        stale["revision"] = json!(9);
        assert!(matches!(
            verify(11, &stale, &response_parts),
            Err(ManuscriptResumeError::WorkspaceChanged)
        ));
        response_parts[0]["value"]["content"] = json!("tampered");
        assert!(matches!(
            verify(11, &workspace, &response_parts),
            Err(ManuscriptResumeError::InvalidJournal)
        ));
    }
}
