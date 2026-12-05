//! Validate and apply an agent proposal to one owned working-facts snapshot.
//! Callers acquire live evidence and commit the resulting document through CAS.

use super::{assert_acyclic, project_graph, sources::valid_quoted_source};
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

struct Limits {
    facts: usize,
    sources: usize,
    text_chars: usize,
    id_chars: usize,
}

fn limits() -> &'static Limits {
    static LIMITS: OnceLock<Limits> = OnceLock::new();
    LIMITS.get_or_init(|| {
        let schema = super::schema();
        let fields = &schema["$defs"]["WorkingFactRecord"]["properties"];
        let max = |limit: &Value| limit.as_u64().expect("working facts field limit") as usize;
        Limits {
            facts: max(&schema["x-limits"]["maxFacts"]),
            sources: max(&fields["sources"]["maxItems"]),
            text_chars: max(&fields["text"]["maxLength"]),
            id_chars: max(&fields["id"]["maxLength"]),
        }
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum ProposalError {
    Invalid(String),
    Missing,
    Conflict,
    Forbidden,
    InvalidSnapshot,
    AllocationFailed(String),
}

pub struct ProposalAuthor<'a> {
    pub subject: &'a str,
    pub task: &'a str,
    pub now_ms: i64,
}

pub struct RecordProposal<'a> {
    pub revision: i64,
    pub next_revision: i64,
    pub sources: &'a [Value],
    id: Option<&'a str>,
    kind: &'a str,
    text: &'a str,
}

impl<'a> RecordProposal<'a> {
    pub fn parse(command: &'a Map<String, Value>) -> Result<Self, &'static str> {
        if command.keys().any(|field| {
            !matches!(
                field.as_str(),
                "action" | "revision" | "id" | "text" | "kind" | "sources"
            )
        }) {
            return Err("Invalid WorkingFactRecord: unexpected property");
        }
        if command
            .get("action")
            .is_some_and(|action| action != "record")
        {
            return Err("Invalid WorkingFactRecord: action must be record");
        }
        let revision = command
            .get("revision")
            .and_then(Value::as_i64)
            .filter(|value| *value >= 0)
            .ok_or("Invalid WorkingFactCommand: revision must be a non-negative integer")?;
        let next_revision = revision
            .checked_add(1)
            .ok_or("Working facts revision is exhausted")?;
        let id = command
            .get("id")
            .map(|id| {
                bounded_text(id, limits().id_chars)
                    .ok_or("Invalid WorkingFactRecord: id must be a non-empty string of at most 128 characters")
            })
            .transpose()?;
        let kind = command
            .get("kind")
            .and_then(Value::as_str)
            .filter(|kind| matches!(*kind, "observation" | "derived"))
            .ok_or("Invalid WorkingFactRecord: kind must be observation or derived")?;
        let text = command
            .get("text")
            .and_then(|value| bounded_text(value, limits().text_chars))
            .ok_or("Invalid WorkingFactRecord: text length must be 1..=2000")?;
        if text.trim().is_empty() {
            return Err("Working fact text must not be blank");
        }
        let sources = command
            .get("sources")
            .and_then(Value::as_array)
            .filter(|sources| !sources.is_empty() && sources.len() <= limits().sources)
            .ok_or("Invalid WorkingFactRecord: sources must have 1..=8 items")?;
        for source in sources {
            if source["kind"] == "fact" {
                let valid_version = match &source["version"] {
                    Value::Number(version) => version.as_i64().is_some_and(|value| value >= 1),
                    // Preserve the match behavior for retained pre-cutover references.
                    Value::String(version) => !version.trim().is_empty(),
                    _ => false,
                };
                if source.as_object().is_none_or(|fields| fields.len() != 3)
                    || bounded_text(&source["id"], limits().id_chars).is_none()
                    || !valid_version
                {
                    return Err("Invalid WorkingFactSource");
                }
            } else if !valid_quoted_source(source) {
                return Err("Invalid quoted working fact source");
            }
        }
        Ok(Self {
            revision,
            next_revision,
            sources,
            id,
            kind,
            text,
        })
    }

    /// Apply only after validating the proposal and its quote against the same
    /// acquired source view used to project retained fact dependencies.
    pub fn apply(
        &self,
        facts: &mut Map<String, Value>,
        author: ProposalAuthor<'_>,
        allocate_fact_id: impl FnOnce() -> Result<String, String>,
        state: impl Fn(&Value) -> (&'static str, &'static str),
        has_quote: impl Fn(&Value) -> bool,
    ) -> Result<String, ProposalError> {
        let previous = match self.id {
            Some(id) => Some(
                facts
                    .get(id)
                    .and_then(Value::as_object)
                    .ok_or(ProposalError::Missing)?,
            ),
            None => None,
        };
        if previous.is_some_and(|fact| fact.get("actor").and_then(Value::as_str) == Some("owner")) {
            return Err(ProposalError::Forbidden);
        }
        if previous.is_none() && facts.len() >= limits().facts {
            return Err(ProposalError::Invalid(
                "Working facts capacity reached; existing facts were preserved".into(),
            ));
        }
        let projected = project_graph(facts, &state).ok_or(ProposalError::InvalidSnapshot)?;
        let mut exact_observation = self.sources.len() == 1;
        for source in self.sources {
            let (status, quote) = if source["kind"] == "fact" {
                let id = source["id"].as_str().ok_or(ProposalError::Conflict)?;
                let stored = facts.get(id).ok_or(ProposalError::Conflict)?;
                if stored["id"] != id || stored["revision"] != source["version"] {
                    return Err(ProposalError::Conflict);
                }
                let current = projected
                    .iter()
                    .find(|fact| fact["id"] == id)
                    .ok_or(ProposalError::InvalidSnapshot)?;
                (
                    current["status"]
                        .as_str()
                        .ok_or(ProposalError::InvalidSnapshot)?,
                    current["text"]
                        .as_str()
                        .ok_or(ProposalError::InvalidSnapshot)?,
                )
            } else {
                let (status, _) = state(source);
                if status != "observed" {
                    return Err(ProposalError::Conflict);
                }
                if !has_quote(source) {
                    return Err(ProposalError::Invalid(
                        match source["kind"].as_str() {
                            Some("criterion") => {
                                "A criterion source must quote its exact current text"
                            }
                            Some("file") => "File quote was not found in the exact source version",
                            Some("tool_result") => {
                                "Tool quote was not found in the exact source version"
                            }
                            _ => "Artifact quote was not found in the exact source version",
                        }
                        .into(),
                    ));
                }
                (
                    status,
                    source["quote"]
                        .as_str()
                        .ok_or(ProposalError::InvalidSnapshot)?,
                )
            };
            if matches!(status, "stale" | "unavailable" | "withdrawn") {
                return Err(ProposalError::Conflict);
            }
            exact_observation &=
                matches!(status, "observed" | "owner_asserted") && quote == self.text;
        }
        if self.kind == "observation" && !exact_observation {
            return Err(ProposalError::Invalid(
                "An observation must quote exactly one current source, with text equal to that quote; use derived for a paraphrase or inference".into(),
            ));
        }

        let revision = previous
            .and_then(|fact| fact.get("revision"))
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .checked_add(1)
            .ok_or(ProposalError::InvalidSnapshot)?;
        let created_at = previous
            .and_then(|fact| fact.get("createdAt"))
            .and_then(Value::as_i64)
            .unwrap_or(author.now_ms);
        let id = match self.id {
            Some(id) => id.to_owned(),
            None => allocate_fact_id().map_err(ProposalError::AllocationFailed)?,
        };
        let previous = facts.insert(
            id.clone(),
            json!({
                "id": id,
                "revision": revision,
                "text": self.text,
                "kind": self.kind,
                "sources": self.sources,
                "active": true,
                "actor": "agent",
                "subject": author.subject,
                "producerTaskId": author.task,
                "note": "",
                "createdAt": created_at,
                "updatedAt": author.now_ms,
            }),
        );
        if let Err(error) = assert_acyclic(facts) {
            match previous {
                Some(previous) => {
                    facts.insert(id, previous);
                }
                None => {
                    facts.remove(&id);
                }
            }
            return Err(ProposalError::Invalid(error));
        }
        Ok(id)
    }
}

fn bounded_text(value: &Value, maximum: usize) -> Option<&str> {
    value
        .as_str()
        .filter(|text| !text.is_empty() && text.chars().count() <= maximum)
}
