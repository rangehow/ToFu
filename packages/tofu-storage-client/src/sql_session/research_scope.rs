use serde_json::{Map, Value};

use crate::session::WireResponse;

use super::connector::SqlSession;
use super::refusal;

pub(super) fn paper_build_task_kind(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
) -> Option<&'static str> {
    if payload.get("user_id").and_then(Value::as_u64) != Some(owner)
        || payload.get("tenant_id").is_some_and(|tenant| tenant != "")
    {
        return None;
    }
    let prefix = format!("{owner}:");
    let task_id = payload.get("key")?.as_str()?.strip_prefix(&prefix)?;
    if task_id.is_empty() {
        return None;
    }
    match operation {
        "record.get" => Some("query"),
        "record.put" => {
            let value = payload.get("value")?;
            (value["task_id"].as_str() == Some(task_id)
                && value["owner_user_id"].as_u64() == Some(owner)
                && payload
                    .get("expected_version")
                    .and_then(Value::as_u64)
                    .is_some())
            .then_some("command")
        }
        _ => None,
    }
}

pub(super) fn front_task_record_kind(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
) -> Option<&'static str> {
    if payload
        .get("user_id")
        .is_some_and(|id| id.as_u64() != Some(owner))
        || payload.get("tenant_id").is_some_and(|tenant| tenant != "")
    {
        return None;
    }
    let is_usage_ns = payload.get("namespace").and_then(Value::as_str)
        == Some(crate::contract::TRANSLATION_USAGE_RECORD_NAMESPACE);
    let prefix = if is_usage_ns {
        format!("u{owner}:")
    } else {
        format!("{owner}:")
    };
    match operation {
        "record.get" => {
            let key = payload.get("key")?.as_str()?;
            key.strip_prefix(&prefix)
                .is_some_and(|suffix| !suffix.is_empty())
                .then_some("query")
        }
        "record.list" => {
            let list_prefix = payload.get("prefix")?.as_str()?;
            let cursors_scoped = ["after_key", "before_key"].into_iter().all(|cursor| {
                payload.get(cursor).is_none_or(|value| {
                    value
                        .as_str()
                        .is_some_and(|key| key.is_empty() || key.starts_with(&prefix))
                })
            });
            (list_prefix.starts_with(&prefix) && cursors_scoped).then_some("query")
        }
        "record.put" => {
            let key = payload.get("key")?.as_str()?;
            let suffix = key.strip_prefix(&prefix)?;
            (!suffix.is_empty() && payload.get("value").is_some()).then_some("command")
        }
        "record.delete" => {
            let key = payload.get("key")?.as_str()?;
            key.strip_prefix(&prefix)
                .is_some_and(|suffix| !suffix.is_empty())
                .then_some("command")
        }
        _ => None,
    }
}

pub(super) fn research_task_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 160
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

pub(super) fn research_index_suffix(suffix: &str) -> bool {
    suffix.split_once(':').is_some_and(|(timestamp, id)| {
        timestamp.len() == 13
            && timestamp.bytes().all(|byte| byte.is_ascii_digit())
            && research_task_id(id)
    })
}

pub(super) fn research_index_list(owner: u64, payload: &Map<String, Value>) -> bool {
    let prefix = format!("{owner}:");
    payload.get("prefix").and_then(Value::as_str) == Some(prefix.as_str())
        && payload.get("tenant_id").is_none_or(|tenant| tenant == "")
        && ["after_key", "before_key"].into_iter().all(|cursor| {
            payload.get(cursor).is_none_or(|value| {
                value.as_str().is_some_and(|key| {
                    key.is_empty() || key.strip_prefix(&prefix).is_some_and(research_index_suffix)
                })
            })
        })
}

pub(super) fn exact_lower_hex(value: Option<&str>, length: usize) -> bool {
    value.is_some_and(|value| {
        value.len() == length
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

pub(super) fn research_archive_key(suffix: &str, run_scoped: bool) -> bool {
    let mut parts = suffix.split(':');
    exact_lower_hex(parts.next(), 32)
        && matches!(parts.next(), Some("en" | "zh"))
        && (!run_scoped || exact_lower_hex(parts.next(), 64))
        && exact_lower_hex(parts.next(), 64)
        && parts.next().is_none()
}

pub(super) fn research_keyed_record(owner: u64, payload: &Map<String, Value>) -> bool {
    let Some(key) = payload.get("key").and_then(Value::as_str) else {
        return false;
    };
    let Some(suffix) = key.strip_prefix(&format!("{owner}:")) else {
        return false;
    };
    let publication = crate::contract::research_publication();
    match payload.get("namespace") {
        Some(namespace) if namespace == &publication["runs"] => research_task_id(suffix),
        Some(namespace) if namespace == &publication["index"] => research_index_suffix(suffix),
        Some(namespace) if namespace == &publication["budgets"] => {
            suffix.len() == 64
                && suffix
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        }
        Some(namespace)
            if matches!(
                namespace.as_str(),
                Some(
                    "research.observations.v1"
                        | "research.receipt_pages.v1"
                        | "research.receipt_progress.v1"
                        | "research.pending_source_nodes.v1"
                        | "research.pending_job_nodes.v1"
                )
            ) =>
        {
            payload.get("tenant_id").is_none_or(|tenant| tenant == "")
                && research_archive_key(suffix, namespace != "research.observations.v1")
        }
        _ => false,
    }
}

pub(super) fn research_action_resume_record(owner: u64, payload: &Map<String, Value>) -> bool {
    let Some(key) = payload.get("key").and_then(Value::as_str) else {
        return false;
    };
    let Some((task, detail)) = key
        .strip_prefix(&format!("{owner}:"))
        .and_then(|suffix| suffix.split_once(':'))
    else {
        return false;
    };
    if !exact_lower_hex(Some(task), 64)
        || payload.get("tenant_id").is_some_and(|tenant| tenant != "")
    {
        return false;
    }
    match payload.get("namespace").and_then(Value::as_str) {
        Some(
            "research.action_terminal.v1"
            | "research.action_observation_bindings.v1"
            | "research.action_observation_basis.v1",
        ) => detail.is_empty(),
        Some(
            "research.model_call_intents.v1"
            | "research.model_call_usage.v1"
            | "research.model_responses.v1",
        ) => detail == "1",
        Some("research.request_contexts.v1" | "research.request_context_parts.v1") => {
            exact_lower_hex(Some(detail), 64)
        }
        _ => false,
    }
}

pub(super) struct ResearchDiscoveryScope {
    pub(super) research_index: bool,
    pub(super) discovery_publication: bool,
    pub(super) discovery_review: bool,
    pub(super) cached_discovery: bool,
    pub(super) survey_map: bool,
    pub(super) discovery_ideate: bool,
    pub(super) discovery_seeds: bool,
}

impl SqlSession {
    pub(super) fn evaluate_paper_build_task(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Option<&'static str>, WireResponse> {
        let paper_build_task = if matches!(
            operation,
            "record.get" | "record.put" | "record.list" | "record.delete"
        ) && payload.get("namespace").and_then(Value::as_str)
            == Some(crate::contract::PAPER_BUILD_TASK_NAMESPACE)
        {
            let Some(kind) = paper_build_task_kind(self.owner, operation, payload) else {
                return Err(refusal(
                    "database_forbidden",
                    "Paper build task escaped the configured owner or record operation",
                ));
            };
            Some(kind)
        } else {
            None
        };
        Ok(paper_build_task)
    }

    pub(super) fn evaluate_front_task_record(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Option<&'static str>, WireResponse> {
        let is_front_task_ns = matches!(
            payload.get("namespace").and_then(Value::as_str),
            Some(
                crate::contract::PAPER_PIPELINE_TASK_NAMESPACE
                    | crate::contract::TRANSLATE_TASK_NAMESPACE
                    | crate::contract::TRANSLATION_USAGE_RECORD_NAMESPACE
                    | crate::contract::DAILY_REPORT_JOB_NAMESPACE
                    | crate::contract::PAPER_VLM_TASK_NAMESPACE
                    | crate::contract::PAPER_SUBMISSION_CAMPAIGN_NAMESPACE
            )
        );
        if matches!(
            operation,
            "record.get" | "record.put" | "record.list" | "record.delete"
        ) && is_front_task_ns
        {
            let Some(kind) = front_task_record_kind(self.owner, operation, payload) else {
                return Err(refusal(
                    "database_forbidden",
                    "Front task record escaped the configured owner or record operation",
                ));
            };
            Ok(Some(kind))
        } else {
            Ok(None)
        }
    }

    pub(super) fn validate_research_direction_and_workspace(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<(), WireResponse> {
        if matches!(
            operation,
            "research.artifacts.get" | "research.directions.list"
        ) {
            let scope_matches = payload.get("user_id").and_then(Value::as_u64) == Some(self.owner)
                && payload.get("tenant_id").is_none_or(|tenant| tenant == "");
            let request_matches = if operation == "research.artifacts.get" {
                exact_lower_hex(payload.get("paper_hash").and_then(Value::as_str), 32)
                    && payload
                        .get("lang")
                        .and_then(Value::as_str)
                        .is_some_and(|lang| {
                            !lang.trim().is_empty()
                                && lang.chars().count() <= 32
                                && !lang.contains(':')
                        })
            } else {
                payload.get("limit").is_none_or(|limit| {
                    limit
                        .as_u64()
                        .is_some_and(|value| (1..=1000).contains(&value))
                })
            };
            if !scope_matches || !request_matches {
                return Err(refusal(
                    "database_forbidden",
                    "Research direction read escaped the configured scope",
                ));
            }
        }
        if matches!(
            operation,
            "research.workspace.get" | "research.workspace.put"
        ) && (payload.get("user_id").and_then(Value::as_u64) != Some(self.owner)
            || payload.get("tenant_id").is_some_and(|tenant| tenant != "")
            || !exact_lower_hex(payload.get("paper_hash").and_then(Value::as_str), 32)
            || !matches!(
                payload.get("lang").and_then(Value::as_str),
                Some("en" | "zh")
            ))
        {
            return Err(refusal(
                "database_forbidden",
                "Research workspace request escaped the configured scope",
            ));
        }
        if operation == "research.workspace.put" {
            let settlement = match payload.get("expected_revision").and_then(Value::as_str) {
                Some("research-analysis-resume/v1") => Some((
                    "analysis_expected_revision",
                    "analysis_settlement",
                    "analyze",
                )),
                Some("research-manuscript-resume/v1") => Some((
                    "manuscript_expected_revision",
                    "manuscript_settlement",
                    "manuscript",
                )),
                _ => None,
            };
            let revision_field = settlement.map_or("expected_revision", |(field, _, _)| field);
            let revision = payload.get(revision_field).and_then(Value::as_u64);
            let updated_at = payload.get("updated_at").and_then(Value::as_u64);
            let ordinary_workspace = payload.get("workspace").is_some_and(|workspace| {
                workspace.is_object()
                    && workspace["revision"].as_u64()
                        == revision.and_then(|value| value.checked_add(1))
                    && workspace["updated_at"].as_u64() == updated_at
                    && workspace.get("lang") == payload.get("lang")
            });
            let exact_payload = if let Some((_, field, action)) = settlement {
                payload.len() == 8
                    && payload.get(field).is_some_and(|settlement| {
                        settlement["terminal"]["action"] == action
                            && settlement["terminal"]["user_id"].as_u64() == Some(self.owner)
                            && settlement["terminal"]["status"] == "done"
                            && payload.get("workspace")
                                == settlement["terminal"]["result"].get("workspace")
                            && (action != "analyze" || settlement["evidence"].is_object())
                    })
            } else {
                payload.len() == 6
            };
            if !exact_payload || revision.is_none() || updated_at.is_none() || !ordinary_workspace {
                return Err(refusal(
                    "database_forbidden",
                    "Research workspace commit is outside the ordinary owner CAS transport",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn evaluate_research_discovery(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<ResearchDiscoveryScope, WireResponse> {
        let research_index = operation == "record.list"
            && payload.get("namespace") == Some(&crate::contract::research_publication()["index"]);
        if research_index && !research_index_list(self.owner, payload) {
            return Err(refusal(
                "database_forbidden",
                "Research index request escaped the configured owner",
            ));
        }
        let publication_contract = crate::contract::research_publication();
        let publication_pair = payload.get("publication_pair");
        let discovery_publication = operation == "record.put"
            && payload.get("namespace") == Some(&publication_contract["runs"])
            && match payload.get("expected_version") {
                Some(protocol) if protocol == &publication_contract["acknowledged_protocol"] => {
                    publication_pair.is_none()
                }
                Some(protocol)
                    if protocol == &publication_contract["legacy_protocol"]
                        || protocol == &publication_contract["protocol"] =>
                {
                    publication_pair.is_some_and(Value::is_array)
                }
                _ => false,
            }
            && payload.get("user_id").and_then(Value::as_u64) == Some(self.owner)
            && payload
                .get("research_resume_record_version")
                .is_some_and(Value::is_u64)
            && payload
                .get("research_resume_index_version")
                .is_some_and(Value::is_u64)
            && research_keyed_record(self.owner, payload);
        let discovery_review = operation == "record.put"
            && payload.get("namespace") == Some(&crate::contract::research_publication()["runs"])
            && payload.get("expected_version").and_then(Value::as_str)
                == crate::contract::research_budget()["x-tofu-review-dispatch"].as_str()
            && payload.get("research_review").is_some_and(Value::is_object)
            && research_keyed_record(self.owner, payload);
        let cached_discovery_protocol =
            &crate::contract::research_budget()["x-tofu-cached-discovery"];
        let cached_discovery = operation == "record.put"
            && self.worker_owner_scope
            && payload.get("namespace") == Some(&crate::contract::research_publication()["runs"])
            && ((payload.get("expected_version") == Some(&cached_discovery_protocol["birth"])
                && payload.get("research_birth").is_some_and(Value::is_object))
                || (payload.get("expected_version")
                    == Some(&cached_discovery_protocol["harvest"])
                    && payload.get("worker_claim").is_some_and(Value::is_object)))
            && payload.get("tenant_id").is_none_or(|value| value == "")
            && research_keyed_record(self.owner, payload);
        let survey_map = operation == "record.put"
            && self.worker_owner_scope
            && payload.get("namespace") == Some(&crate::contract::research_publication()["runs"])
            && payload.get("expected_version")
                == Some(&crate::contract::research_budget()["x-tofu-survey-map"])
            && payload
                .get("research_survey_map")
                .is_some_and(Value::is_object)
            && payload.get("worker_claim").is_some_and(Value::is_object)
            && payload.get("tenant_id").is_none_or(|value| value == "")
            && research_keyed_record(self.owner, payload);
        let discovery_ideate = operation == "record.put"
            && self.worker_owner_scope
            && payload.get("namespace") == Some(&crate::contract::research_publication()["runs"])
            && payload.get("expected_version")
                == Some(&crate::contract::research_budget()["x-tofu-ideate-dispatch"])
            && payload.get("research_ideate").is_some_and(Value::is_object)
            && payload.get("worker_claim").is_some_and(Value::is_object)
            && payload.get("tenant_id").is_none_or(|value| value == "")
            && research_keyed_record(self.owner, payload);
        let discovery_seeds = operation == "record.put"
            && self.worker_owner_scope
            && payload.get("namespace") == Some(&crate::contract::research_publication()["runs"])
            && payload.get("expected_version") == Some(&cached_discovery_protocol["seeds"])
            && payload
                .get("research_discovery_seeds")
                .is_some_and(Value::is_object)
            && payload.get("worker_claim").is_some_and(Value::is_object)
            && payload.get("tenant_id").is_none_or(|value| value == "")
            && research_keyed_record(self.owner, payload);
        Ok(ResearchDiscoveryScope {
            research_index,
            discovery_publication,
            discovery_review,
            cached_discovery,
            survey_map,
            discovery_ideate,
            discovery_seeds,
        })
    }

    pub(super) fn evaluate_research_protocol_draft(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<bool, WireResponse> {
        let draft_record = matches!(operation, "record.get" | "record.put")
            && payload.get("namespace").and_then(Value::as_str)
                == Some(tofu_contracts::research_protocol_draft::NAMESPACE);
        if draft_record
            && (!payload
                .get("key")
                .and_then(Value::as_str)
                .is_some_and(|key| {
                    tofu_contracts::research_protocol_draft::owned_key(self.owner, key)
                })
                || (operation == "record.put"
                    && payload
                        .get("value")
                        .and_then(|value| value["owner"].as_u64())
                        != Some(self.owner)))
        {
            return Err(refusal(
                "database_forbidden",
                "Research protocol draft escaped the configured owner",
            ));
        }
        Ok(draft_record)
    }
}
