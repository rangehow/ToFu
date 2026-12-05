//! Resident adapter for the owned working-facts aggregate and task-local sources.
//! The shared Rust contract builds the scoped storage requests and CAS receipts.

use super::working_fact_tool_sources::Quote;
use super::{storage_tools::StorageToolContext, working_fact_files::TaskSources};
use crate::engine::{cancel::CancelToken, types::ToolRun};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io,
    path::Path,
    sync::OnceLock,
    time::{Duration, Instant},
};
use tofu_contracts::working_facts_records::{RecordError, ScopedRecord, WORKER_ADMISSION};
use tofu_memory::working_facts::{
    canonical_digest,
    commands::{ProposalAuthor, ProposalError, RecordProposal},
    project_graph, prune_seals,
    sources::{acquisition_duration, source_key, version_digest, Target},
};
use tofu_resource_fabric::migration::{FileAccess, FileQuoteMatch, ScopedFilesystem};

const UNAVAILABLE: (&str, &str) = ("unavailable", "source_unavailable");
const CHANGED: (&str, &str) = ("stale", "source_version_changed");
const OBSERVED: (&str, &str) = ("observed", "");
const HISTORICAL: (&str, &str) = ("observed", "historical_tool_observation");

pub(super) fn tool_schemas() -> impl Iterator<Item = (String, Value)> {
    static SCHEMAS: OnceLock<[(String, Value); 3]> = OnceLock::new();
    SCHEMAS
        .get_or_init(|| {
            let project: Value =
                serde_json::from_str(tofu_tools::tool_catalog_data::PROJECT_CATALOG_JSON)
                    .expect("native project tool schemas");
            [
                (
                    "read_files".into(),
                    project["READ_FILES_TOOL"]["function"]["parameters"].clone(),
                ),
                (
                    "read_working_facts".into(),
                    json!({"type":"object","properties":{
                        "include_tool_sources":{"type":"boolean"},
                        "tool_sources_cursor":{"type":"string","maxLength":128}
                    },"additionalProperties":false}),
                ),
                (
                    "record_working_fact".into(),
                    tofu_memory::working_facts::record_tool_schema(),
                ),
            ]
        })
        .iter()
        .cloned()
}

pub(crate) fn project_specifications(tools: &mut Vec<Value>) {
    for (name, parameters) in tool_schemas() {
        tools.retain(|tool| tool["function"]["name"] != name);
        let description = match name.as_str() {
            "read_files" => "Read file text in the conversation workspace. Set bind_sources to capture a version for an exact working-fact quote.",
            "read_working_facts" => "Read conversation working facts and the current state of their source bindings.",
            "record_working_fact" => "Record an exact observation or a derived working fact using the current aggregate revision and verified sources.",
            _ => unreachable!("known working-fact tool schema"),
        };
        tools.push(json!({
            "type":"function",
            "function":{"name":name,"description":description,"parameters":parameters},
        }));
    }
}

struct Acquisition<'a, 'storage> {
    ctx: &'a StorageToolContext<'storage>,
    task: &'a TaskSources,
    cancel: &'a CancelToken,
    deadline: Instant,
}

#[derive(Default)]
struct Evidence {
    sources: BTreeMap<String, Binding>,
    seals: Map<String, Value>,
    tool_seals: Map<String, Value>,
}

struct Binding {
    state: (&'static str, &'static str),
    quote: bool,
}

impl Evidence {
    fn state(&self, source: &Value) -> (&'static str, &'static str) {
        self.sources
            .get(&canonical_digest(source))
            .map_or(UNAVAILABLE, |binding| binding.state)
    }

    fn has_quote(&self, source: &Value) -> bool {
        self.sources
            .get(&canonical_digest(source))
            .is_some_and(|binding| binding.quote)
    }
}

pub(super) fn execute(
    ctx: &StorageToolContext<'_>,
    task: &TaskSources,
    name: &str,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    match execute_owned(ctx, task, name, args, cancel) {
        Ok(data) => ToolRun::Finished {
            output: data.to_string(),
            is_error: false,
        },
        Err((code, message)) => ToolRun::Finished {
            output: json!({"code":code,"message":message}).to_string(),
            is_error: true,
        },
    }
}

type Fault = (&'static str, String);

fn fault(code: &'static str, message: impl Into<String>) -> Fault {
    (code, message.into())
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(super) fn owned_view(
    ctx: &StorageToolContext<'_>,
    task: &TaskSources,
    cancel: &CancelToken,
) -> Option<Value> {
    ctx.verify_owner().ok()?;
    execute_owned(ctx, task, "read_working_facts", &json!({}), cancel).ok()
}

fn execute_owned(
    ctx: &StorageToolContext<'_>,
    task: &TaskSources,
    name: &str,
    args: &Value,
    cancel: &CancelToken,
) -> Result<Value, Fault> {
    let args = args
        .as_object()
        .ok_or_else(|| fault("invalid_proposal", "Expected an object"))?;
    let proposal = if name == "record_working_fact" {
        Some(RecordProposal::parse(args).map_err(|message| fault("invalid_proposal", message))?)
    } else {
        if args
            .keys()
            .any(|key| !matches!(key.as_str(), "include_tool_sources" | "tool_sources_cursor"))
            || args
                .get("include_tool_sources")
                .is_some_and(|flag| !flag.is_boolean())
            || args.get("tool_sources_cursor").is_some_and(|cursor| {
                !cursor
                    .as_str()
                    .is_some_and(|cursor| cursor.chars().count() <= 128)
            })
        {
            return Err(fault("invalid_request", "Invalid working-facts query"));
        }
        None
    };
    if ctx.conversation_id.is_empty() || !task.is_live(ctx.client, ctx.task_id, cancel) {
        return Err(fault(
            "task_scope_unavailable",
            "The owned conversation task is no longer active",
        ));
    }
    let acquisition = Acquisition {
        ctx,
        task,
        cancel,
        deadline: Instant::now() + acquisition_duration(),
    };
    let scope = ScopedRecord::new(
        ctx.owner_user_id,
        task.tenant.as_deref(),
        ctx.conversation_id,
        digest,
    );
    let get = scope.request();
    let row = ctx
        .client
        .query_with_wait(
            "record.get",
            Some(&get),
            Some(acquisition.remaining()),
            None,
            false,
        )
        .map_err(|_| {
            fault(
                "working_facts_unavailable",
                "Working facts could not be read",
            )
        })?;
    let (mut document, revision) = scope.into_document(row).map_err(record_error)?;
    if proposal
        .as_ref()
        .is_some_and(|proposal| proposal.revision != revision)
    {
        return Err(fault(
            "revision_conflict",
            "Working facts changed; reload before editing",
        ));
    }
    let mut facts = document
        .remove("facts")
        .and_then(|facts| match facts {
            Value::Object(facts) => Some(facts),
            _ => None,
        })
        .unwrap_or_default();
    let mut evidence = acquisition.load(
        &document,
        &facts,
        proposal.as_ref().map_or(&[], |proposal| proposal.sources),
    )?;
    let Some(proposal) = proposal else {
        let projected =
            project_graph(&facts, |source| evidence.state(source)).ok_or_else(|| {
                fault(
                    "working_facts_unavailable",
                    "Working facts graph is invalid",
                )
            })?;
        let mut view = view(ctx.conversation_id, revision, projected);
        if args.get("include_tool_sources") == Some(&Value::Bool(true))
            || args.contains_key("tool_sources_cursor")
        {
            let cursor = args
                .get("tool_sources_cursor")
                .and_then(Value::as_str)
                .unwrap_or("");
            let (sources, next) = task
                .tools
                .page(cursor)
                .map_err(|message| fault("tool_source_cursor_expired", message))?;
            view["toolSources"] = json!(sources);
            view["toolSourcesNextCursor"] = next.into();
        }
        return Ok(view);
    };

    let author = ProposalAuthor {
        subject: ctx.task_id,
        task: ctx.task_id,
        now_ms: crate::engine::serve::now_unix_ms() as i64,
    };
    let fact_id = proposal
        .apply(
            &mut facts,
            author,
            || {
                let identity = canonical_digest(&json!([ctx.task_id, ctx.call_id, revision]));
                Ok(format!("wf_{}", &identity[..32]))
            },
            |source| evidence.state(source),
            |source| evidence.has_quote(source),
        )
        .map_err(proposal_error)?;
    let projected = project_graph(&facts, |source| evidence.state(source)).ok_or_else(|| {
        fault(
            "working_facts_unavailable",
            "Working facts graph is invalid",
        )
    })?;
    let selection = projected
        .into_iter()
        .filter(|fact| fact["id"] == fact_id)
        .collect();
    for (field, witnesses) in [
        ("_fileSources", &mut evidence.seals),
        ("_toolSources", &mut evidence.tool_seals),
    ] {
        if !witnesses.is_empty() {
            let seals = document
                .entry(field)
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .ok_or_else(|| {
                    fault(
                        "working_facts_unavailable",
                        "Working fact source seals are invalid",
                    )
                })?;
            seals.append(witnesses);
        }
    }
    document.insert("facts".into(), Value::Object(facts));
    prune_seals(&mut document, "file", "_fileSources");
    prune_seals(&mut document, "tool_result", "_toolSources");

    acquisition.check()?;
    if !task.is_live(ctx.client, ctx.task_id, cancel) {
        return Err(fault(
            "task_scope_unavailable",
            "The issuing task is no longer active",
        ));
    }
    let mut write = scope
        .prepare_write(document, revision, digest)
        .map_err(record_error)?;
    write
        .request
        .insert(WORKER_ADMISSION.into(), task.admission());
    match ctx.client.command(
        "record.put",
        Some(&write.request),
        Some(&write.command_id),
        Some(acquisition.remaining()),
    ) {
        Ok(receipt) if write.matches_receipt(&receipt) => {}
        Err(error) if error.code == "database_forbidden" => {
            return Err(fault(
                "fact_publication_refused",
                "The authority refused exact working-fact publication",
            ));
        }
        Err(error) if error.code == "database_conflict" => {
            return Err(fault(
                "revision_conflict",
                "Working facts changed; reload before editing",
            ));
        }
        Err(error)
            if matches!(
                error.code.as_str(),
                "database_timeout" | "database_busy" | "database_unavailable"
            ) && ctx
                .client
                .query_with_wait(
                    "record.get",
                    Some(&get),
                    Some(acquisition.remaining()),
                    None,
                    false,
                )
                .is_ok_and(|row| write.matches_readback(&row)) => {}
        _ => {
            return Err(fault(
                "write_unconfirmed",
                "Working facts write is unconfirmed; read the revision before proposing again",
            ))
        }
    }
    Ok(view(ctx.conversation_id, proposal.next_revision, selection))
}

fn record_error(error: RecordError) -> Fault {
    match error {
        RecordError::ScopeMismatch => fault(
            "task_scope_unavailable",
            "Working facts belong to another conversation",
        ),
        RecordError::InvalidRecord => fault(
            "working_facts_unavailable",
            "Working facts record is invalid",
        ),
        RecordError::Full => fault(
            "working_facts_full",
            "Working facts capacity reached; existing evidence was preserved",
        ),
        RecordError::RevisionExhausted => {
            fault("working_facts_full", "Working facts revision is exhausted")
        }
    }
}

fn proposal_error(error: ProposalError) -> Fault {
    match error {
        ProposalError::Invalid(message) => fault("invalid_proposal", message),
        ProposalError::Missing => fault("fact_not_found", "Use an existing fact ID or omit ID"),
        ProposalError::Conflict => fault(
            "source_changed",
            "A source changed or is unavailable; acquire its current version",
        ),
        ProposalError::Forbidden => fault(
            "owner_fact_protected",
            "An agent cannot overwrite an owner decision",
        ),
        ProposalError::InvalidSnapshot | ProposalError::AllocationFailed(_) => fault(
            "working_facts_unavailable",
            "Working facts proposal could not be prepared",
        ),
    }
}

fn view(conversation: &str, revision: i64, facts: Vec<Value>) -> Value {
    json!({
        "schemaVersion":1,
        "conversationId":conversation,
        "revision":revision,
        "facts":facts,
        "semantics":"source_binding_and_owner_assessment_not_automatic_truth",
    })
}

impl Acquisition<'_, '_> {
    fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    fn check_io(&self) -> io::Result<()> {
        if self.cancel.is_cancelled() {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        if Instant::now() >= self.deadline {
            return Err(io::Error::from(io::ErrorKind::TimedOut));
        }
        Ok(())
    }

    fn check(&self) -> Result<(), Fault> {
        self.check_io().map_err(|_| {
            fault(
                "working_facts_unavailable",
                "Working-fact source acquisition expired",
            )
        })
    }

    fn load(
        &self,
        document: &Map<String, Value>,
        facts: &Map<String, Value>,
        proposed: &[Value],
    ) -> Result<Evidence, Fault> {
        let mut selection = BTreeMap::new();
        for source in facts
            .values()
            .filter(|fact| fact["active"] == true)
            .filter_map(|fact| fact["sources"].as_array())
            .flatten()
        {
            selection.insert(canonical_digest(source), (source, false));
        }
        for source in proposed {
            selection.insert(canonical_digest(source), (source, true));
        }
        let mut result = Evidence::default();
        let mut artifacts = BTreeMap::new();
        let mut criteria = BTreeMap::new();
        // Content is acquired once per artifact and only for a new proposal quote.
        for (source, admit_quote) in selection.values().copied() {
            match source_key(source) {
                Some((Target::Artifact, id)) => {
                    artifacts
                        .entry(id)
                        .and_modify(|include| *include |= admit_quote)
                        .or_insert(admit_quote);
                }
                Some(key @ (Target::ArtifactCriterion | Target::TurnCriterion, _))
                    if !criteria.contains_key(&key) =>
                {
                    criteria.insert(key, self.criteria(key.0, key.1)?);
                }
                _ => {}
            }
        }
        let artifacts = artifacts
            .into_iter()
            .map(|(id, include)| {
                self.check()?;
                self.artifact(id, include).map(|row| (id, row))
            })
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        for (key, (source, proposed)) in selection {
            self.check()?;
            let binding = match source["kind"].as_str() {
                Some("file") => {
                    let seal = document.get("_fileSources").and_then(|map| map.get(&key));
                    if let Some(seal) = seal {
                        Binding {
                            state: self.file_state(source, seal)?,
                            quote: true,
                        }
                    } else if proposed {
                        self.new_file(source, &key, &mut result.seals)?
                    } else {
                        Binding {
                            state: UNAVAILABLE,
                            quote: false,
                        }
                    }
                }
                Some("tool_result") => {
                    let sealed = document
                        .get("_toolSources")
                        .and_then(|map| map.get(&key))
                        .is_some_and(|seal| {
                            ["taskId", "resultId"]
                                .iter()
                                .all(|key| seal[*key].as_str().is_some_and(|id| !id.is_empty()))
                        });
                    if sealed {
                        Binding {
                            state: HISTORICAL,
                            quote: true,
                        }
                    } else if proposed {
                        self.new_tool(source, &key, &mut result.tool_seals)?
                    } else {
                        Binding {
                            state: UNAVAILABLE,
                            quote: false,
                        }
                    }
                }
                Some("criterion") => {
                    match source_key(source)
                        .and_then(|key| criteria.get(&key))
                        .and_then(Option::as_ref)
                    {
                        Some(rows) => {
                            match source["criterionId"].as_str().and_then(|id| rows.get(id)) {
                                Some(criterion) => Binding {
                                    state: if criterion["digest"] == source["version"] {
                                        OBSERVED
                                    } else {
                                        CHANGED
                                    },
                                    quote: proposed && criterion["text"] == source["quote"],
                                },
                                None => Binding {
                                    state: ("stale", "criterion_removed"),
                                    quote: false,
                                },
                            }
                        }
                        None => Binding {
                            state: UNAVAILABLE,
                            quote: false,
                        },
                    }
                }
                Some("artifact") => {
                    let artifact = source["id"]
                        .as_str()
                        .and_then(|id| artifacts.get(id))
                        .and_then(Option::as_ref);
                    let state = match artifact {
                        Some(row) if row["content_sha256"] == source["version"] => OBSERVED,
                        Some(_) => CHANGED,
                        None => UNAVAILABLE,
                    };
                    let quote = proposed
                        && artifact
                            .and_then(|row| row["content"].as_str())
                            .is_some_and(|content| {
                                source["quote"]
                                    .as_str()
                                    .is_some_and(|quote| content.contains(quote))
                            });
                    Binding { state, quote }
                }
                _ => Binding {
                    state: UNAVAILABLE,
                    quote: false,
                },
            };
            result.sources.insert(key, binding);
        }
        self.check()?;
        Ok(result)
    }

    fn criteria(&self, target: Target, id: &str) -> Result<Option<BTreeMap<String, Value>>, Fault> {
        use tofu_contracts::acceptance_records::{self as review, RequirementReadError};
        let conversation = self.ctx.conversation_id;
        let target = match target {
            Target::TurnCriterion => review::Target::Turn {
                conversation,
                turn: id,
            },
            Target::ArtifactCriterion => review::Target::Artifact(id),
            Target::Artifact => return Ok(None),
        };
        let view = review::read_requirements(
            self.ctx.owner_user_id,
            self.task.tenant.as_deref(),
            conversation,
            target,
            |operation, payload| {
                self.check()?;
                match self.ctx.client.query_with_wait(
                    operation,
                    Some(&payload),
                    Some(self.remaining()),
                    None,
                    false,
                ) {
                    Ok(row) => Ok(row),
                    Err(error)
                        if matches!(
                            error.code.as_str(),
                            "database_not_found" | "database_forbidden"
                        ) =>
                    {
                        Err(fault(
                            "source_unavailable",
                            "The requirement source is unavailable",
                        ))
                    }
                    Err(_) => Err(fault(
                        "working_facts_unavailable",
                        "A requirement source could not be acquired",
                    )),
                }
            },
            digest,
        );
        match view {
            Ok(mut view) => {
                let rows = view["criteria"]
                    .take()
                    .as_array_mut()
                    .map(std::mem::take)
                    .unwrap_or_default();
                Ok(Some(
                    rows.into_iter()
                        .filter_map(|row| Some((row["id"].as_str()?.to_owned(), row)))
                        .collect(),
                ))
            }
            Err(
                RequirementReadError::Unavailable
                | RequirementReadError::Storage(("source_unavailable", _)),
            ) => Ok(None),
            Err(RequirementReadError::Storage(error)) => Err(error),
        }
    }

    fn artifact(&self, id: &str, include_content: bool) -> Result<Option<Value>, Fault> {
        let payload = json!({
            "user_id":self.ctx.owner_user_id,
            "artifact_id":id,
            "include_content":include_content,
        });
        let mut row = match self.ctx.client.query_with_wait(
            "artifact.get",
            payload.as_object(),
            Some(self.remaining()),
            None,
            false,
        ) {
            Ok(row) => row,
            Err(error)
                if matches!(
                    error.code.as_str(),
                    "database_not_found" | "database_forbidden"
                ) =>
            {
                return Ok(None)
            }
            Err(_) => {
                return Err(fault(
                    "working_facts_unavailable",
                    "An artifact source could not be acquired",
                ))
            }
        };
        if row["id"] != id || row["conv_id"] != self.ctx.conversation_id {
            return Ok(None);
        }
        let Some(version) = version_digest(&row["content_sha256"]) else {
            return Ok(None);
        };
        if include_content
            && !row["content"]
                .as_str()
                .is_some_and(|text| digest(text.as_bytes()) == version)
        {
            row["content"] = Value::Null;
        }
        Ok(Some(row))
    }

    fn new_file(
        &self,
        source: &Value,
        key: &str,
        seals: &mut Map<String, Value>,
    ) -> Result<Binding, Fault> {
        let Some(witness) = self.task.files.resolve(source) else {
            return Ok(Binding {
                state: UNAVAILABLE,
                quote: false,
            });
        };
        match witness.verify(source, self.cancel, self.deadline) {
            Ok(FileQuoteMatch::Exact) => {
                seals.insert(key.to_owned(), witness.seal());
                Ok(Binding {
                    state: OBSERVED,
                    quote: true,
                })
            }
            Ok(FileQuoteMatch::VersionChanged) => Ok(Binding {
                state: CHANGED,
                quote: false,
            }),
            Ok(FileQuoteMatch::QuoteMissing) => Ok(Binding {
                state: OBSERVED,
                quote: false,
            }),
            Err(_) => {
                self.check()?;
                Ok(Binding {
                    state: UNAVAILABLE,
                    quote: false,
                })
            }
        }
    }

    fn new_tool(
        &self,
        source: &Value,
        key: &str,
        seals: &mut Map<String, Value>,
    ) -> Result<Binding, Fault> {
        let quote = self
            .task
            .tools
            .verify(
                self.ctx.client,
                self.ctx.owner_user_id,
                self.ctx.task_id,
                source,
                self.remaining(),
            )
            .map_err(|_| {
                fault(
                    "working_facts_unavailable",
                    "A historical tool source could not be acquired",
                )
            })?;
        match quote {
            Quote::Exact(seal) => {
                seals.insert(key.to_owned(), seal);
                Ok(Binding {
                    state: HISTORICAL,
                    quote: true,
                })
            }
            Quote::Missing => Ok(Binding {
                state: HISTORICAL,
                quote: false,
            }),
            Quote::Unavailable => Ok(Binding {
                state: UNAVAILABLE,
                quote: false,
            }),
        }
    }

    fn file_state(
        &self,
        source: &Value,
        seal: &Value,
    ) -> Result<(&'static str, &'static str), Fault> {
        let (Some(root), Some(sealed_path), Some(identity)) = (
            seal["root"].as_str(),
            seal["path"].as_str(),
            seal["rootIdentity"].as_array(),
        ) else {
            return Ok(UNAVAILABLE);
        };
        let root = Path::new(root);
        let path = Path::new(sealed_path);
        let [Some(device), Some(inode)] = [
            identity.first().and_then(Value::as_u64),
            identity.get(1).and_then(Value::as_u64),
        ] else {
            return Ok(UNAVAILABLE);
        };
        if source["path"] != sealed_path
            || !root.is_absolute()
            || identity.len() != 2
            || ["taskId", "callId"]
                .iter()
                .any(|key| seal[*key].as_str().is_none_or(str::is_empty))
        {
            return Ok(UNAVAILABLE);
        }
        let path = if path.is_absolute() {
            match path.strip_prefix(root) {
                Ok(path) => path,
                Err(_) => return Ok(UNAVAILABLE),
            }
        } else {
            path
        };
        let Some(relative) = path.to_str() else {
            return Ok(UNAVAILABLE);
        };
        let authorize = |access: FileAccess<'_>| match access {
            FileAccess::Read(path) if path == relative => self.check_io(),
            _ => Err(io::Error::from(io::ErrorKind::PermissionDenied)),
        };
        let version = ScopedFilesystem::open(root, &authorize)
            .and_then(|file| file.digest_file(relative, [device, inode], || self.check_io()));
        match version {
            Ok(version) if source["version"] == version => Ok(OBSERVED),
            Ok(_) => Ok(CHANGED),
            Err(_) => {
                self.check()?;
                Ok(UNAVAILABLE)
            }
        }
    }
}
