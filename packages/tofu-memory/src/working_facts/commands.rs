//! Validate and apply an agent proposal to one owned working-facts snapshot.
//! Callers acquire live evidence and commit the resulting document through CAS.

use super::{project_graph, sources::valid_quoted_source};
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
        if let Err(error) = super::assert_acyclic_allowing_historical_missing(facts) {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_digest() -> String {
        "a".repeat(64)
    }

    fn file_source(quote: &str) -> Value {
        json!({
            "kind": "file",
            "id": "src-1",
            "path": "src/lib.rs",
            "version": valid_digest(),
            "quote": quote,
        })
    }

    fn criterion_source(quote: &str) -> Value {
        json!({
            "kind": "criterion",
            "id": "art-1",
            "criterionId": "crit-1",
            "version": valid_digest(),
            "quote": quote,
        })
    }

    #[test]
    fn parse_validates_schema_fields_bounds_and_source_shapes() {
        let valid_cmd = json!({
            "action": "record",
            "revision": 0,
            "kind": "observation",
            "text": "exact line",
            "sources": [file_source("exact line")],
        });
        let parsed = RecordProposal::parse(valid_cmd.as_object().unwrap()).unwrap();
        assert_eq!(parsed.revision, 0);
        assert_eq!(parsed.next_revision, 1);
        assert_eq!(parsed.sources.len(), 1);

        // Fact source accepts both positive integer revision and non-empty string legacy version.
        let legacy_fact_src = json!({
            "revision": 3,
            "kind": "derived",
            "text": "derived claim",
            "sources": [{"kind": "fact", "id": "f1", "version": "legacy-v1"}],
        });
        let parsed_legacy = RecordProposal::parse(legacy_fact_src.as_object().unwrap()).unwrap();
        assert_eq!(parsed_legacy.next_revision, 4);

        // Unexpected property refused.
        assert_eq!(
            RecordProposal::parse(
                json!({
                    "revision": 0,
                    "kind": "observation",
                    "text": "x",
                    "sources": [file_source("x")],
                    "extra": 1
                })
                .as_object()
                .unwrap()
            )
            .err(),
            Some("Invalid WorkingFactRecord: unexpected property")
        );

        // Wrong action refused.
        assert_eq!(
            RecordProposal::parse(
                json!({
                    "action": "delete",
                    "revision": 0,
                    "kind": "observation",
                    "text": "x",
                    "sources": [file_source("x")]
                })
                .as_object()
                .unwrap()
            )
            .err(),
            Some("Invalid WorkingFactRecord: action must be record")
        );

        // Negative revision and i64::MAX overflow refused.
        assert_eq!(
            RecordProposal::parse(
                json!({
                    "revision": -1,
                    "kind": "observation",
                    "text": "x",
                    "sources": [file_source("x")]
                })
                .as_object()
                .unwrap()
            )
            .err(),
            Some("Invalid WorkingFactCommand: revision must be a non-negative integer")
        );
        assert_eq!(
            RecordProposal::parse(
                json!({
                    "revision": i64::MAX,
                    "kind": "observation",
                    "text": "x",
                    "sources": [file_source("x")]
                })
                .as_object()
                .unwrap()
            )
            .err(),
            Some("Working facts revision is exhausted")
        );

        // Invalid kind, blank text, empty sources, and malformed fact/quoted sources refused.
        assert_eq!(
            RecordProposal::parse(
                json!({
                    "revision": 0,
                    "kind": "owner_assertion",
                    "text": "x",
                    "sources": [file_source("x")]
                })
                .as_object()
                .unwrap()
            )
            .err(),
            Some("Invalid WorkingFactRecord: kind must be observation or derived")
        );
        assert_eq!(
            RecordProposal::parse(
                json!({
                    "revision": 0,
                    "kind": "observation",
                    "text": "   \t ",
                    "sources": [file_source("x")]
                })
                .as_object()
                .unwrap()
            )
            .err(),
            Some("Working fact text must not be blank")
        );
        assert_eq!(
            RecordProposal::parse(
                json!({
                    "revision": 0,
                    "kind": "observation",
                    "text": "x",
                    "sources": []
                })
                .as_object()
                .unwrap()
            )
            .err(),
            Some("Invalid WorkingFactRecord: sources must have 1..=8 items")
        );
        assert_eq!(
            RecordProposal::parse(
                json!({
                    "revision": 0,
                    "kind": "derived",
                    "text": "x",
                    "sources": [{"kind": "fact", "id": "f1", "version": 0}]
                })
                .as_object()
                .unwrap()
            )
            .err(),
            Some("Invalid WorkingFactSource")
        );
        assert_eq!(
            RecordProposal::parse(
                json!({
                    "revision": 0,
                    "kind": "observation",
                    "text": "x",
                    "sources": [{"kind": "file", "id": "s1", "path": "a.rs", "version": "short", "quote": "x"}]
                })
                .as_object()
                .unwrap()
            )
            .err(),
            Some("Invalid quoted working fact source")
        );
    }

    #[test]
    fn apply_enforces_observation_quote_rules_ownership_conflicts_and_cycle_rollback() {
        let mut facts = Map::new();
        let author = ProposalAuthor {
            subject: "agent-1",
            task: "task-1",
            now_ms: 1000,
        };

        // 1. Exact observation creation succeeds.
        let obs_cmd = json!({
            "revision": 0,
            "kind": "observation",
            "text": "exact line",
            "sources": [file_source("exact line")],
        });
        let obs = RecordProposal::parse(obs_cmd.as_object().unwrap()).unwrap();
        let f1_id = obs
            .apply(
                &mut facts,
                author,
                || Ok("fact-1".into()),
                |_| ("observed", ""),
                |_| true,
            )
            .unwrap();
        assert_eq!(f1_id, "fact-1");
        assert_eq!(facts["fact-1"]["revision"], 1);
        assert_eq!(facts["fact-1"]["createdAt"], 1000);
        assert_eq!(facts["fact-1"]["actor"], "agent");

        // 2. Paraphrased observation (text != quote) is rejected; derived succeeds.
        let para_obs_cmd = json!({
            "revision": 1,
            "kind": "observation",
            "text": "paraphrased summary",
            "sources": [file_source("exact line")],
        });
        let para_obs = RecordProposal::parse(para_obs_cmd.as_object().unwrap()).unwrap();
        let para_err = para_obs
            .apply(
                &mut facts,
                ProposalAuthor {
                    subject: "agent-1",
                    task: "task-1",
                    now_ms: 1100,
                },
                || Ok("fact-bad".into()),
                |_| ("observed", ""),
                |_| true,
            )
            .unwrap_err();
        assert!(matches!(
            para_err,
            ProposalError::Invalid(ref msg) if msg.contains("must quote exactly one current source")
        ));

        // 3. Missing quote produces kind-specific error message.
        let crit_cmd = json!({
            "revision": 1,
            "kind": "observation",
            "text": "crit text",
            "sources": [criterion_source("crit text")],
        });
        let crit = RecordProposal::parse(crit_cmd.as_object().unwrap()).unwrap();
        assert_eq!(
            crit.apply(
                &mut facts,
                ProposalAuthor {
                    subject: "agent-1",
                    task: "task-1",
                    now_ms: 1100
                },
                || Ok("fact-crit".into()),
                |_| ("observed", ""),
                |_| false,
            ),
            Err(ProposalError::Invalid(
                "A criterion source must quote its exact current text".into()
            ))
        );

        // 4. Non-observed external source or mismatched fact dependency version returns Conflict.
        assert_eq!(
            crit.apply(
                &mut facts,
                ProposalAuthor {
                    subject: "agent-1",
                    task: "task-1",
                    now_ms: 1100
                },
                || Ok("fact-crit".into()),
                |_| ("stale", "source_changed"),
                |_| true,
            ),
            Err(ProposalError::Conflict)
        );
        let stale_dep_cmd = json!({
            "revision": 1,
            "kind": "derived",
            "text": "depends on wrong rev",
            "sources": [{"kind": "fact", "id": "fact-1", "version": 99}],
        });
        let stale_dep = RecordProposal::parse(stale_dep_cmd.as_object().unwrap()).unwrap();
        assert_eq!(
            stale_dep.apply(
                &mut facts,
                ProposalAuthor {
                    subject: "agent-1",
                    task: "task-1",
                    now_ms: 1100
                },
                || Ok("fact-2".into()),
                |_| ("observed", ""),
                |_| true,
            ),
            Err(ProposalError::Conflict)
        );

        // 5. Derived fact depending on fact-1 rev 1 succeeds, then updating fact-1 to depend on
        //    fact-2 introduces a cycle and rolls back fact-1 cleanly to revision 1!
        let dep_cmd = json!({
            "revision": 1,
            "kind": "derived",
            "text": "derived from fact-1",
            "sources": [{"kind": "fact", "id": "fact-1", "version": 1}],
        });
        let dep = RecordProposal::parse(dep_cmd.as_object().unwrap()).unwrap();
        let f2_id = dep
            .apply(
                &mut facts,
                ProposalAuthor {
                    subject: "agent-1",
                    task: "task-1",
                    now_ms: 1200,
                },
                || Ok("fact-2".into()),
                |_| ("observed", ""),
                |_| true,
            )
            .unwrap();
        assert_eq!(f2_id, "fact-2");

        let cycle_update_cmd = json!({
            "revision": 2,
            "id": "fact-1",
            "kind": "derived",
            "text": "cyclic back-reference",
            "sources": [{"kind": "fact", "id": "fact-2", "version": 1}],
        });
        let cycle_update = RecordProposal::parse(cycle_update_cmd.as_object().unwrap()).unwrap();
        assert_eq!(
            cycle_update.apply(
                &mut facts,
                ProposalAuthor {
                    subject: "agent-1",
                    task: "task-1",
                    now_ms: 1300
                },
                || unreachable!("update reuses id"),
                |_| ("observed", ""),
                |_| true,
            ),
            Err(ProposalError::Invalid(
                "Working fact dependencies must be acyclic".into()
            ))
        );
        // Rollback invariant: fact-1 kept revision 1 and original text!
        assert_eq!(facts["fact-1"]["revision"], 1);
        assert_eq!(facts["fact-1"]["text"], "exact line");

        // 6. Updating a missing id returns Missing; updating an owner fact returns Forbidden.
        let missing_cmd = json!({
            "revision": 2,
            "id": "no-such-fact",
            "kind": "derived",
            "text": "update",
            "sources": [file_source("exact line")],
        });
        let missing = RecordProposal::parse(missing_cmd.as_object().unwrap()).unwrap();
        assert_eq!(
            missing.apply(
                &mut facts,
                ProposalAuthor {
                    subject: "agent-1",
                    task: "task-1",
                    now_ms: 1400
                },
                || unreachable!(),
                |_| ("observed", ""),
                |_| true,
            ),
            Err(ProposalError::Missing)
        );

        facts.insert(
            "owner-1".into(),
            json!({
                "id": "owner-1",
                "revision": 1,
                "text": "Owner rule",
                "kind": "owner_assertion",
                "sources": [],
                "active": true,
                "actor": "owner",
            }),
        );
        let forbidden_cmd = json!({
            "revision": 2,
            "id": "owner-1",
            "kind": "derived",
            "text": "agent overwrite",
            "sources": [file_source("exact line")],
        });
        let forbidden = RecordProposal::parse(forbidden_cmd.as_object().unwrap()).unwrap();
        assert_eq!(
            forbidden.apply(
                &mut facts,
                ProposalAuthor {
                    subject: "agent-1",
                    task: "task-1",
                    now_ms: 1400
                },
                || unreachable!(),
                |_| ("observed", ""),
                |_| true,
            ),
            Err(ProposalError::Forbidden)
        );

        // 7. Allocation failure propagates as AllocationFailed.
        assert_eq!(
            obs.apply(
                &mut facts,
                ProposalAuthor {
                    subject: "agent-1",
                    task: "task-1",
                    now_ms: 1500
                },
                || Err("id pool exhausted".into()),
                |_| ("observed", ""),
                |_| true,
            ),
            Err(ProposalError::AllocationFailed("id pool exhausted".into()))
        );
    }
}
