//! Unified JSON-RPC dispatcher for `tofu-memory-cli` (single-shot and persistent `jsonl`).
//!
//! Manages stateful in-process handles for retained `TokenCorpusIndex`,
//! streaming `ScoreAccumulator` passes (keeping Python peak memory < 1 MB),
//! and `MemoryMetadataCache` instances.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::cache::{MemoryFileFingerprint, MemoryMetadataCache};
use crate::consolidate;
use crate::contracts::{self, ContractError, MEMORY_SEARCH_BODY_MAX_CHARS};
use crate::frontmatter;
use crate::owner_memory;
use crate::prefetch;
use crate::profile::{self, ProfileError};
use crate::redact;
use crate::resident::{self, ResidentEntry, ResidentListingStore};
use crate::schemas;
use crate::score::{self, ScoreAccumulator, TokenCorpusIndex};
use crate::search::{self, MemoryFields};
use crate::storage::{self, CrudPrepError};
use crate::tokenize;
use crate::triggers::{self, TriggerParseError};
use crate::verification;
use crate::working_facts;

#[derive(Debug, Clone)]
pub struct RpcError {
    pub kind: &'static str,
    pub message: String,
    pub field: Option<String>,
}

impl RpcError {
    pub fn bad_request(err: ContractError) -> Self {
        Self {
            kind: "bad_request",
            message: err.message,
            field: err.field,
        }
    }

    pub fn value(message: impl Into<String>) -> Self {
        Self {
            kind: "value_error",
            message: message.into(),
            field: None,
        }
    }

    pub fn type_err(message: impl Into<String>) -> Self {
        Self {
            kind: "type_error",
            message: message.into(),
            field: None,
        }
    }

    pub fn context_validation(message: impl Into<String>) -> Self {
        Self {
            kind: "context_validation",
            message: message.into(),
            field: None,
        }
    }

    pub fn context_conflict(message: impl Into<String>) -> Self {
        Self {
            kind: "context_conflict",
            message: message.into(),
            field: None,
        }
    }

    pub fn permission(message: impl Into<String>) -> Self {
        Self {
            kind: "permission_error",
            message: message.into(),
            field: None,
        }
    }

    pub fn fact_conflict(message: impl Into<String>) -> Self {
        Self {
            kind: "fact_conflict",
            message: message.into(),
            field: None,
        }
    }

    pub fn fact_not_found(message: impl Into<String>) -> Self {
        Self {
            kind: "fact_not_found",
            message: message.into(),
            field: None,
        }
    }

    pub fn fact_unavailable(message: impl Into<String>) -> Self {
        Self {
            kind: "fact_unavailable",
            message: message.into(),
            field: None,
        }
    }

    pub fn fact_input(message: impl Into<String>) -> Self {
        Self {
            kind: "fact_input",
            message: message.into(),
            field: None,
        }
    }

    pub fn runtime(message: impl Into<String>) -> Self {
        Self {
            kind: "runtime_error",
            message: message.into(),
            field: None,
        }
    }

    pub fn to_response_json(&self, id: Option<&Value>) -> Value {
        let mut obj = Map::new();
        obj.insert("ok".into(), Value::Bool(false));
        obj.insert("error_kind".into(), Value::String(self.kind.to_string()));
        obj.insert("error".into(), Value::String(self.message.clone()));
        if let Some(f) = &self.field {
            obj.insert("field".into(), Value::String(f.clone()));
        }
        if let Some(id_val) = id {
            obj.insert("id".into(), id_val.clone());
        }
        Value::Object(obj)
    }
}

impl From<ContractError> for RpcError {
    fn from(e: ContractError) -> Self {
        Self::bad_request(e)
    }
}

impl From<CrudPrepError> for RpcError {
    fn from(e: CrudPrepError) -> Self {
        match e {
            CrudPrepError::BadRequest(c) => Self::bad_request(c),
            CrudPrepError::Value(m) => Self::value(m),
        }
    }
}

impl From<ProfileError> for RpcError {
    fn from(e: ProfileError) -> Self {
        match e {
            ProfileError::Validation(m) => Self::context_validation(m),
            ProfileError::Conflict(m) => Self::context_conflict(m),
        }
    }
}

impl From<TriggerParseError> for RpcError {
    fn from(e: TriggerParseError) -> Self {
        match e {
            TriggerParseError::Value(m) => Self::value(m),
            TriggerParseError::Contract(c) => Self::bad_request(c),
        }
    }
}

#[derive(Default)]
pub struct RpcEngine {
    next_handle: u64,
    corpora: HashMap<u64, TokenCorpusIndex>,
    streams: HashMap<u64, ScoreAccumulator>,
    caches: HashMap<u64, MemoryMetadataCache>,
    residents: HashMap<u64, ResidentListingStore>,
}

impl RpcEngine {
    pub fn new() -> Self {
        Self::default()
    }

    fn alloc_handle(&mut self) -> u64 {
        self.next_handle += 1;
        self.next_handle
    }

    pub fn dispatch(&mut self, op: &str, payload: &Value) -> Result<Value, RpcError> {
        let obj = payload.as_object();
        let empty = Map::new();
        let args = obj.unwrap_or(&empty);
        let action = args.get("action").and_then(Value::as_str).unwrap_or("");

        match op {
            "ping" => Ok(json!({"status": "ok", "version": env!("CARGO_PKG_VERSION")})),
            "tokenize" => self.op_tokenize(action, args),
            "bm25" => self.op_bm25(action, args),
            "contracts" => self.op_contracts(action, args),
            "redact" => self.op_redact(action, args),
            "frontmatter" => self.op_frontmatter(action, args),
            "triggers" => self.op_triggers(action, args),
            "schemas" => self.op_schemas(action),
            "storage" => self.op_storage(action, args),
            "resident" => self.op_resident(action, args),
            "cache" => self.op_cache(action, args),
            "prefetch" => self.op_prefetch(action, args),
            "owner" => self.op_owner(action, args),
            "profile" => self.op_profile(action, args),
            "consolidate" => self.op_consolidate(action, args),
            "working-facts" => self.op_working_facts(action, args),
            "verification" => self.op_verification(action, args),
            other => Err(RpcError::runtime(format!("unknown operation: {other}"))),
        }
    }

    fn op_tokenize(&self, action: &str, args: &Map<String, Value>) -> Result<Value, RpcError> {
        match action {
            "" | "tokenize" => {
                let text = req_str(args, "text")?;
                Ok(json!(tokenize::tokenize(text)))
            }
            "cjk_tokens" => {
                let text = req_str(args, "text")?;
                Ok(json!(tokenize::cjk_tokens(text)))
            }
            "memory_document_text" => {
                let mem = req_obj(args, "memory")?;
                let include_body = opt_bool(args, "include_body", false);
                let max_chars = args
                    .get("body_max_chars")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize);
                let text = search::memory_document_text_json(mem, include_body, max_chars)
                    .map_err(RpcError::type_err)?;
                Ok(Value::String(text))
            }
            "build_memory_doc" => {
                let mem = req_obj(args, "memory")?;
                let include_body = opt_bool(args, "include_body", false);
                let max_chars = args
                    .get("body_max_chars")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize);
                let text = search::memory_document_text_json(mem, include_body, max_chars)
                    .map_err(RpcError::type_err)?;
                Ok(json!(tokenize::tokenize(&text)))
            }
            other => Err(RpcError::runtime(format!(
                "unknown tokenize action: {other}"
            ))),
        }
    }

    fn op_bm25(&mut self, action: &str, args: &Map<String, Value>) -> Result<Value, RpcError> {
        let k1 = args.get("k1").and_then(Value::as_f64).unwrap_or(1.5);
        let b = args.get("b").and_then(Value::as_f64).unwrap_or(0.75);

        match action {
            "score_token_documents" => {
                let query = req_str(args, "query")?;
                let q_tokens = tokenize::tokenize(query);
                let docs = args
                    .get("token_documents")
                    .and_then(Value::as_array)
                    .ok_or_else(|| RpcError::type_err("token_documents must be a list"))?;
                let parsed: Vec<Vec<String>> = docs
                    .iter()
                    .map(extract_str_vec)
                    .collect::<Result<Vec<_>, _>>()?;
                let scores = score::score_token_documents(&q_tokens, parsed.into_iter(), k1, b);
                Ok(json!(scores))
            }
            "score_items" => {
                let query = req_str(args, "query")?;
                let items = extract_str_vec(args.get("items").unwrap_or(&Value::Null))?;
                if query.is_empty() || items.is_empty() {
                    return Ok(json!([]));
                }
                let q_tokens = tokenize::tokenize(query);
                let mut scores: Vec<(usize, f64)> =
                    score::score_texts_for_query_tokens(&q_tokens, items.into_iter(), k1, b)
                        .into_iter()
                        .filter(|(_, sc)| *sc > 0.0)
                        .collect();
                score::sort_ranked(&mut scores);
                Ok(json!(scores))
            }
            "filter_relevant_memories" => {
                let query = req_str(args, "query")?;
                let q_tokens = tokenize::tokenize(query);
                if q_tokens.is_empty() {
                    return Ok(Value::Null);
                }
                let memories = args
                    .get("memories")
                    .and_then(Value::as_array)
                    .ok_or_else(|| RpcError::type_err("memories must be a list"))?;
                let top_k = args.get("top_k").and_then(Value::as_i64).unwrap_or(30);
                let mut acc = ScoreAccumulator::from_query_tokens(&q_tokens);
                for mem in memories {
                    let obj = mem
                        .as_object()
                        .ok_or_else(|| RpcError::type_err("memory must be an object"))?;
                    let fields = MemoryFields::from_json(obj, false).map_err(RpcError::type_err)?;
                    acc.push(&tokenize::tokenize(&fields.document_text(false, 0)));
                }
                Ok(json!(score::ranked_indices(acc.score(k1, b), top_k)))
            }
            "score_memories" => {
                let query = req_str(args, "query")?;
                let q_tokens = tokenize::tokenize(query);
                if q_tokens.is_empty() {
                    return Ok(Value::Null);
                }
                let memories = args
                    .get("memories")
                    .and_then(Value::as_array)
                    .ok_or_else(|| RpcError::type_err("memories must be a list"))?;
                let include_body = opt_bool(args, "include_body", true);
                let body_max_chars = args
                    .get("body_max_chars")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize)
                    .unwrap_or(MEMORY_SEARCH_BODY_MAX_CHARS);
                let mut acc = ScoreAccumulator::from_query_tokens(&q_tokens);
                for mem in memories {
                    let obj = mem
                        .as_object()
                        .ok_or_else(|| RpcError::type_err("memory must be an object"))?;
                    let fields =
                        MemoryFields::from_json(obj, include_body).map_err(RpcError::type_err)?;
                    acc.push(&tokenize::tokenize(
                        &fields.document_text(include_body, body_max_chars),
                    ));
                }
                let mut scores = acc.score(k1, b);
                score::sort_ranked(&mut scores);
                Ok(json!(scores))
            }
            "format_memory_matches" => {
                let relevant = extract_obj_vec(args.get("relevant"))?;
                let top_k = args.get("top_k").and_then(Value::as_u64).unwrap_or(30) as usize;
                Ok(Value::String(search::format_memory_matches(
                    &relevant, top_k,
                )))
            }
            // Streaming accumulator handles (keeps Python heap O(1) per doc)
            "stream_begin" => {
                let query = req_str(args, "query")?;
                let acc = ScoreAccumulator::new(query);
                let empty_query = acc.is_empty_query();
                let handle = self.alloc_handle();
                self.streams.insert(handle, acc);
                Ok(json!({"handle": handle, "empty_query": empty_query}))
            }
            "stream_push_tokens" => {
                let handle = req_u64(args, "handle")?;
                let batch = args
                    .get("batch")
                    .and_then(Value::as_array)
                    .ok_or_else(|| RpcError::type_err("batch must be a list"))?;
                let acc = self
                    .streams
                    .get_mut(&handle)
                    .ok_or_else(|| RpcError::runtime("invalid stream handle"))?;
                for doc in batch {
                    let toks = extract_str_vec(doc)?;
                    acc.push(&toks);
                }
                Ok(Value::Null)
            }
            "stream_push_memories" => {
                let handle = req_u64(args, "handle")?;
                let batch = args
                    .get("batch")
                    .and_then(Value::as_array)
                    .ok_or_else(|| RpcError::type_err("batch must be a list"))?;
                let include_body = opt_bool(args, "include_body", true);
                let body_max_chars = args
                    .get("body_max_chars")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize)
                    .unwrap_or(MEMORY_SEARCH_BODY_MAX_CHARS);
                let acc = self
                    .streams
                    .get_mut(&handle)
                    .ok_or_else(|| RpcError::runtime("invalid stream handle"))?;
                for mem in batch {
                    let obj = mem
                        .as_object()
                        .ok_or_else(|| RpcError::type_err("memory must be an object"))?;
                    let fields =
                        MemoryFields::from_json(obj, include_body).map_err(RpcError::type_err)?;
                    acc.push(&tokenize::tokenize(
                        &fields.document_text(include_body, body_max_chars),
                    ));
                }
                Ok(Value::Null)
            }
            "stream_finish" => {
                let handle = req_u64(args, "handle")?;
                let sort = opt_bool(args, "sort", false);
                let acc = self
                    .streams
                    .remove(&handle)
                    .ok_or_else(|| RpcError::runtime("invalid stream handle"))?;
                if acc.is_empty_query() {
                    return Ok(json!([]));
                }
                let mut scores = acc.score(k1, b);
                if sort {
                    score::sort_ranked(&mut scores);
                }
                Ok(json!(scores))
            }
            "stream_drop" => {
                if let Some(h) = args.get("handle").and_then(Value::as_u64) {
                    self.streams.remove(&h);
                }
                Ok(Value::Null)
            }
            // Retained TokenCorpusIndex handles
            "corpus_create" => {
                let mut idx = TokenCorpusIndex::new();
                if let Some(docs) = args.get("token_documents").and_then(Value::as_array) {
                    for doc in docs {
                        let toks = extract_str_vec(doc)?;
                        idx.push(&toks);
                    }
                }
                let handle = self.alloc_handle();
                self.corpora.insert(handle, idx);
                Ok(json!({"handle": handle}))
            }
            "corpus_push" => {
                let handle = req_u64(args, "handle")?;
                let batch = args
                    .get("batch")
                    .and_then(Value::as_array)
                    .ok_or_else(|| RpcError::type_err("batch must be a list"))?;
                let idx = self
                    .corpora
                    .get_mut(&handle)
                    .ok_or_else(|| RpcError::runtime("invalid corpus handle"))?;
                for doc in batch {
                    let toks = extract_str_vec(doc)?;
                    idx.push(&toks);
                }
                Ok(Value::Null)
            }
            "corpus_score" => {
                let handle = req_u64(args, "handle")?;
                let query = req_str(args, "query")?;
                let idx = self
                    .corpora
                    .get(&handle)
                    .ok_or_else(|| RpcError::runtime("invalid corpus handle"))?;
                Ok(json!(idx.score(query, k1, b)))
            }
            "corpus_drop" => {
                if let Some(h) = args.get("handle").and_then(Value::as_u64) {
                    self.corpora.remove(&h);
                }
                Ok(Value::Null)
            }
            other => Err(RpcError::runtime(format!("unknown bm25 action: {other}"))),
        }
    }

    fn op_contracts(&self, action: &str, args: &Map<String, Value>) -> Result<Value, RpcError> {
        match action {
            "memory_trust_class" => {
                let status = args.get("status").and_then(Value::as_str);
                let sc = args.get("source_class").and_then(Value::as_str);
                let edited = args.get("edited_source_class").and_then(Value::as_str);
                let verified = args.get("verified_by").and_then(Value::as_str);
                Ok(Value::String(
                    contracts::memory_trust_class(status, sc, edited, verified).to_string(),
                ))
            }
            "context_item_source_class" => {
                let item = req_obj(args, "item")?;
                Ok(Value::String(contracts::context_item_source_class(item)))
            }
            "context_item_trust_class" => {
                let item = req_obj(args, "item")?;
                Ok(Value::String(
                    contracts::context_item_trust_class(item).to_string(),
                ))
            }
            "lesson_trust_class" => {
                let mem = req_obj(args, "memory")?;
                Ok(Value::String(
                    contracts::lesson_trust_class(mem).to_string(),
                ))
            }
            "normalize_memory_verdict" => {
                let v = args.get("value").unwrap_or(&Value::Null);
                Ok(Value::Object(contracts::normalize_memory_verdict(v)?))
            }
            "normalize_memory_tags" => {
                let tags = args.get("tags").unwrap_or(&Value::Null);
                let allow_none = opt_bool(args, "allow_none", false);
                let field = args.get("field").and_then(Value::as_str).unwrap_or("tags");
                let res = contracts::normalize_memory_tags(tags, allow_none, field)?;
                Ok(match res {
                    None => Value::Null,
                    Some(v) => json!(v),
                })
            }
            "normalize_memory_payload" => {
                let allow_tags_none = opt_bool(args, "allow_tags_none", false);
                let p = contracts::normalize_memory_payload(
                    args.get("name").unwrap_or(&Value::Null),
                    args.get("description").unwrap_or(&Value::Null),
                    args.get("body").unwrap_or(&Value::Null),
                    args.get("tags").unwrap_or(&Value::Null),
                    args.get("scope").unwrap_or(&Value::Null),
                    allow_tags_none,
                )?;
                Ok(json!([p.name, p.description, p.body, p.tags, p.scope]))
            }
            "normalize_memory_trigger" => {
                let trigger = args.get("trigger").unwrap_or(&Value::Null);
                Ok(Value::String(contracts::normalize_memory_trigger(trigger)?))
            }
            "normalize_memory_updates" => {
                let updates = args.get("updates").unwrap_or(&Value::Null);
                Ok(Value::Object(contracts::normalize_memory_updates(updates)?))
            }
            "normalize_superseded_by" => {
                let val = args.get("value").unwrap_or(&Value::Null);
                let field = args
                    .get("field")
                    .and_then(Value::as_str)
                    .unwrap_or("superseded_by");
                Ok(Value::Object(contracts::normalize_superseded_by(
                    val, field,
                )?))
            }
            "normalize_memory_lifecycle" => {
                let updates = req_obj(args, "updates")?;
                Ok(Value::Object(contracts::normalize_memory_lifecycle(
                    updates,
                )?))
            }
            "validate_memory_id" => {
                let val = args.get("memory_id").unwrap_or(&Value::Null);
                let field = args
                    .get("field")
                    .and_then(Value::as_str)
                    .unwrap_or("memory_id");
                Ok(Value::String(contracts::validate_memory_id(val, field)?))
            }
            "normalize_merge_memory_ids" => {
                let ids = args.get("memory_ids").unwrap_or(&Value::Null);
                Ok(json!(contracts::normalize_merge_memory_ids(ids)?))
            }
            "normalize_memory_search" => {
                let (q, k) = contracts::normalize_memory_search(
                    args.get("query").unwrap_or(&Value::Null),
                    args.get("top_k").unwrap_or(&Value::Null),
                )?;
                Ok(json!([q, k]))
            }
            "truncate_utf8" => {
                let val = req_str(args, "value")?;
                let max_bytes = args.get("max_bytes").and_then(Value::as_u64).unwrap_or(0) as usize;
                Ok(Value::String(contracts::truncate_utf8(val, max_bytes)))
            }
            other => Err(RpcError::runtime(format!(
                "unknown contracts action: {other}"
            ))),
        }
    }

    fn op_redact(&self, action: &str, args: &Map<String, Value>) -> Result<Value, RpcError> {
        match action {
            "secret_shape_findings" => {
                let text = req_str(args, "text")?;
                Ok(json!(redact::secret_shape_findings(text)))
            }
            "secret_findings" => {
                let fields = req_obj(args, "fields")?;
                Ok(json!(redact::secret_findings(fields)))
            }
            "refusal_message" => {
                let findings = extract_str_vec(args.get("findings").unwrap_or(&Value::Null))?;
                Ok(Value::String(redact::refusal_message(&findings)))
            }
            "refuse_secret_shapes" => {
                let fields = req_obj(args, "fields")?;
                storage::refuse_fields_secrets(fields)?;
                Ok(Value::Null)
            }
            "redact_secret_shapes" => {
                let text = req_str(args, "text")?;
                Ok(Value::String(redact::redact_secret_shapes(text)))
            }
            other => Err(RpcError::runtime(format!("unknown redact action: {other}"))),
        }
    }

    fn op_frontmatter(&self, action: &str, args: &Map<String, Value>) -> Result<Value, RpcError> {
        match action {
            "parse" => {
                let text = req_str(args, "text")?;
                let (meta, body) = frontmatter::parse_frontmatter(text);
                Ok(json!({"meta": Value::Object(meta), "body": body}))
            }
            "build" => {
                let meta = req_obj(args, "meta")?;
                Ok(Value::String(frontmatter::build_frontmatter(meta)))
            }
            "coerce_str_list" => {
                let res = frontmatter::coerce_str_list(args.get("val"));
                Ok(json!(res))
            }
            "extract_package_metadata" => {
                let meta = args.get("meta").and_then(Value::as_object);
                let empty = Map::new();
                Ok(Value::Object(frontmatter::extract_package_metadata(
                    meta.unwrap_or(&empty),
                )))
            }
            "json_object_line" => {
                let val = req_obj(args, "value")?;
                Ok(Value::String(frontmatter::json_object_line(val)))
            }
            "parse_openai_yaml_policy" => {
                let text = req_str(args, "text")?;
                Ok(match frontmatter::parse_openai_yaml_policy(text) {
                    Some(b) => Value::Bool(b),
                    None => Value::Null,
                })
            }
            other => Err(RpcError::runtime(format!(
                "unknown frontmatter action: {other}"
            ))),
        }
    }

    fn op_triggers(&self, action: &str, args: &Map<String, Value>) -> Result<Value, RpcError> {
        match action {
            "system_prompt" => Ok(Value::String(triggers::trigger_backfill_system())),
            "backfill_input" => {
                let md = req_str(args, "lesson_markdown")?;
                Ok(Value::String(triggers::trigger_backfill_input(md)))
            }
            "parse_trigger" => {
                let text = req_str(args, "text")?;
                Ok(Value::String(triggers::parse_trigger(text)?))
            }
            "has_trigger_line" => {
                let md = req_str(args, "lesson_markdown")?;
                Ok(Value::Bool(triggers::has_trigger_line(md)))
            }
            "with_trigger_line" => {
                let md = req_str(args, "lesson_markdown")?;
                let trig = req_str(args, "trigger")?;
                Ok(Value::String(triggers::with_trigger_line(md, trig)?))
            }
            other => Err(RpcError::runtime(format!(
                "unknown triggers action: {other}"
            ))),
        }
    }

    fn op_schemas(&self, action: &str) -> Result<Value, RpcError> {
        match action {
            "" | "all" => Ok(json!({
                "create_memory": schemas::create_memory_tool(),
                "update_memory": schemas::update_memory_tool(),
                "delete_memory": schemas::delete_memory_tool(),
                "merge_memories": schemas::merge_memory_tool(),
                "search_memories": schemas::search_memories_tool(),
                "tool_names": schemas::memory_tool_names(),
                "instructions": schemas::MEMORY_ACCUMULATION_INSTRUCTIONS,
                "instructions_compact": schemas::MEMORY_ACCUMULATION_INSTRUCTIONS_COMPACT,
                "context_hint": schemas::MEMORY_CONTEXT_HINT,
            })),
            "tools" => Ok(Value::Array(schemas::all_memory_tools())),
            "instructions" => Ok(json!({
                "full": schemas::MEMORY_ACCUMULATION_INSTRUCTIONS,
                "compact": schemas::MEMORY_ACCUMULATION_INSTRUCTIONS_COMPACT,
                "context_hint": schemas::MEMORY_CONTEXT_HINT,
            })),
            other => Err(RpcError::runtime(format!(
                "unknown schemas action: {other}"
            ))),
        }
    }

    fn op_storage(&self, action: &str, args: &Map<String, Value>) -> Result<Value, RpcError> {
        match action {
            "lifecycle_from_meta" => {
                let meta = req_obj(args, "meta")?;
                Ok(Value::Object(storage::lifecycle_from_meta(meta)))
            }
            "is_active_lesson" => {
                let empty = Map::new();
                let mem = args
                    .get("memory")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty);
                Ok(Value::Bool(storage::is_active_lesson(mem)))
            }
            "is_eligible_memory" => {
                let mem = req_obj(args, "memory")?;
                let include_packages = opt_bool(args, "include_packages", false);
                Ok(Value::Bool(storage::is_eligible_memory(
                    mem,
                    include_packages,
                )))
            }
            "is_applicable_lesson" => {
                let mem = req_obj(args, "memory")?;
                Ok(Value::Bool(storage::is_applicable_lesson(mem)))
            }
            "validate_record_view" => {
                let rv = req_str(args, "record_view")?;
                let include_body = opt_bool(args, "include_body", true);
                storage::validate_memory_record_view(rv, include_body).map_err(RpcError::value)?;
                Ok(Value::Null)
            }
            "project_record" => {
                let mem = req_obj(args, "memory")?;
                let rv = req_str(args, "record_view")?;
                Ok(Value::Object(storage::project_memory_record(mem, rv)))
            }
            "assemble_record" => {
                let meta = req_obj(args, "meta")?;
                let body = args.get("body").and_then(Value::as_str).unwrap_or("");
                let filepath = req_str(args, "filepath")?;
                let scope = args
                    .get("scope")
                    .and_then(Value::as_str)
                    .unwrap_or("global");
                let package_dir = args
                    .get("package_dir")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let override_id = args
                    .get("memory_id_override")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let catalog_id = args.get("catalog_id").and_then(Value::as_str).unwrap_or("");
                let origin = args.get("origin").and_then(Value::as_object);
                let sidecar = args.get("sidecar_allow_implicit").and_then(Value::as_bool);
                let mem = storage::assemble_memory_record(
                    meta,
                    body,
                    filepath,
                    scope,
                    package_dir,
                    override_id,
                    catalog_id,
                    origin,
                    sidecar,
                );
                Ok(Value::Object(mem))
            }
            "assemble_and_check" => {
                let cached_meta = args
                    .get("cache_handle")
                    .and_then(Value::as_u64)
                    .and_then(|h| self.caches.get(&h))
                    .and_then(|c| {
                        args.get("cache_identity")
                            .and_then(Value::as_str)
                            .and_then(|id| c.peek_metadata(id))
                    });
                let meta = match cached_meta {
                    Some(m) => m,
                    None => req_obj(args, "meta")?,
                };
                let body = args.get("body").and_then(Value::as_str).unwrap_or("");
                let filepath = req_str(args, "filepath")?;
                let scope = args
                    .get("scope")
                    .and_then(Value::as_str)
                    .unwrap_or("global");
                let package_dir = args
                    .get("package_dir")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let override_id = args
                    .get("memory_id_override")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let (catalog_id_owned, origin_owned, sidecar) =
                    if opt_bool(args, "read_sidecars", false) {
                        if let Some(pkg) = package_dir {
                            let need_impl = !meta
                                .get("allow_implicit_invocation")
                                .map(Value::is_boolean)
                                .unwrap_or(false);
                            storage::read_package_sidecars_native(Path::new(pkg), need_impl)
                        } else {
                            (String::new(), None, None)
                        }
                    } else {
                        (
                            args.get("catalog_id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            args.get("origin").and_then(Value::as_object).cloned(),
                            args.get("sidecar_allow_implicit").and_then(Value::as_bool),
                        )
                    };
                let path_env = args.get("path_env").and_then(Value::as_str).unwrap_or("");
                let env_present: HashSet<String> = args
                    .get("env_present")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let platform = args
                    .get("platform")
                    .and_then(Value::as_str)
                    .unwrap_or(storage::current_python_platform());
                let record_view = args
                    .get("record_view")
                    .and_then(Value::as_str)
                    .unwrap_or("complete");
                let mut mem = storage::assemble_memory_record(
                    meta,
                    body,
                    filepath,
                    scope,
                    package_dir,
                    override_id,
                    &catalog_id_owned,
                    origin_owned.as_ref(),
                    sidecar,
                );
                let (eligible, reasons) =
                    storage::check_memory_eligible(&mem, path_env, &env_present, platform);
                mem.insert("eligible".into(), Value::Bool(eligible));
                mem.insert(
                    "ineligible_reasons".into(),
                    Value::Array(reasons.into_iter().map(Value::String).collect()),
                );
                let requirement_free = storage::record_is_requirement_free(&mem);
                let projected = storage::project_memory_record(&mem, record_view);
                if opt_bool(args, "with_requirement_free", false) {
                    Ok(json!({
                        "record": Value::Object(projected),
                        "requirement_free": requirement_free,
                    }))
                } else {
                    Ok(Value::Object(projected))
                }
            }
            "check_eligible" => {
                let mem = req_obj(args, "memory")?;
                let path_env = args.get("path_env").and_then(Value::as_str).unwrap_or("");
                let env_present: HashSet<String> = args
                    .get("env_present")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let platform = args
                    .get("platform")
                    .and_then(Value::as_str)
                    .unwrap_or(storage::current_python_platform());
                let (eligible, reasons) =
                    storage::check_memory_eligible(mem, path_env, &env_present, platform);
                Ok(json!([eligible, reasons]))
            }
            "serialize_markdown" => {
                let mem = req_obj(args, "memory")?;
                let now = args.get("now").and_then(Value::as_str);
                let (content, stamp) = storage::serialize_memory_markdown(mem, now);
                Ok(json!({"content": content, "updated": stamp}))
            }
            "make_memory_id" => {
                let name = req_str(args, "name")?;
                Ok(Value::String(storage::make_memory_id(name)))
            }
            "collision_memory_id" => {
                let base = req_str(args, "base_memory_id")?;
                let counter = args.get("counter").and_then(Value::as_u64).unwrap_or(1) as usize;
                Ok(Value::String(storage::collision_memory_id(base, counter)))
            }
            "choose_free_memory_id" => {
                let base = req_str(args, "base_memory_id")?;
                let entries: HashSet<String> =
                    extract_str_vec(args.get("entries").unwrap_or(&Value::Array(Vec::new())))?
                        .into_iter()
                        .collect();
                Ok(Value::String(storage::choose_free_memory_id(
                    base, &entries,
                )))
            }
            "mutation_lock_shard" => {
                let path = req_str(args, "canonical_path")?;
                Ok(json!(storage::mutation_lock_shard(path)))
            }
            "write_provenance" => {
                let prov =
                    storage::write_provenance(args.get("provenance")).map_err(RpcError::value)?;
                Ok(Value::Object(prov))
            }
            "edited_provenance" => {
                let target = req_obj(args, "target")?;
                let edit = req_obj(args, "edit")?;
                Ok(Value::Object(storage::edited_provenance(target, edit)))
            }
            "recurrence_key" => {
                let edit = req_obj(args, "edit")?;
                Ok(Value::String(storage::recurrence_key(edit)))
            }
            "validated_body_char_limit" => {
                let limit = storage::validated_body_char_limit(
                    args.get("body_char_limit").unwrap_or(&Value::Null),
                )?;
                Ok(json!(limit))
            }
            "prepare_create" => {
                let (record, short_warn, auto_desc) = storage::prepare_memory_create(
                    args.get("name").unwrap_or(&Value::Null),
                    args.get("description")
                        .unwrap_or(&Value::String(String::new())),
                    args.get("body").unwrap_or(&Value::String(String::new())),
                    args.get("tags").unwrap_or(&Value::Null),
                    args.get("scope").unwrap_or(&Value::String("global".into())),
                    args.get("provenance"),
                    args.get("trigger").unwrap_or(&Value::String(String::new())),
                )?;
                Ok(json!({
                    "record": Value::Object(record),
                    "short_desc_warning": short_warn,
                    "auto_desc": auto_desc,
                }))
            }
            "apply_update" => {
                let target = req_obj(args, "target")?;
                let updates = req_obj(args, "updates")?;
                let edit = req_obj(args, "edit")?;
                Ok(Value::Object(storage::apply_memory_update(
                    target, updates, edit,
                )))
            }
            "validate_supersede" => {
                let (id, updates, edit) = storage::validate_supersede_inputs(
                    args.get("memory_id").unwrap_or(&Value::Null),
                    args.get("updates").unwrap_or(&Value::Null),
                    args.get("provenance"),
                )?;
                Ok(json!({
                    "memory_id": id,
                    "updates": Value::Object(updates),
                    "edit": Value::Object(edit),
                }))
            }
            "build_supersede_successor" => {
                let old = req_obj(args, "old")?;
                let memory_id = req_str(args, "memory_id")?;
                let updates = req_obj(args, "updates")?;
                let edit = req_obj(args, "edit")?;
                let recurrence = opt_bool(args, "recurrence", false);
                let succ =
                    storage::build_supersede_successor(old, memory_id, updates, edit, recurrence)?;
                Ok(Value::Object(succ))
            }
            "validate_merge" => {
                let (ids, payload) = storage::validate_merge_inputs(
                    args.get("memory_ids").unwrap_or(&Value::Null),
                    args.get("name").unwrap_or(&Value::Null),
                    args.get("description").unwrap_or(&Value::Null),
                    args.get("body").unwrap_or(&Value::Null),
                    args.get("tags").unwrap_or(&Value::Null),
                    args.get("scope").unwrap_or(&Value::Null),
                )?;
                Ok(json!({
                    "memory_ids": ids,
                    "name": payload.name,
                    "description": payload.description,
                    "body": payload.body,
                    "tags": payload.tags,
                    "scope": payload.scope,
                }))
            }
            "union_merge_tags" => {
                let sources = extract_obj_vec(args.get("sources"))?;
                Ok(json!(storage::union_merge_tags(&sources)?))
            }
            "validate_verification_stamp" => {
                let v = req_obj(args, "verification")?;
                let stamp = storage::validate_verification_stamp(v).map_err(RpcError::value)?;
                Ok(Value::Object(stamp))
            }
            "iter_roots" => {
                let project_path = args.get("project_path").and_then(Value::as_str);
                let extra = extract_str_vec(args.get("extra_paths").unwrap_or(&json!([])))?;
                Ok(json!(storage::iter_roots(project_path, &extra)))
            }
            "iter_store_dirs" => {
                let skills_dir = req_str(args, "server_global_skills_dir")?;
                let mem_dir = req_str(args, "server_global_memory_dir")?;
                let project_path = args.get("project_path").and_then(Value::as_str);
                let extra = extract_str_vec(args.get("extra_paths").unwrap_or(&json!([])))?;
                Ok(json!(storage::iter_memory_store_dirs(
                    skills_dir,
                    mem_dir,
                    project_path,
                    &extra
                )))
            }
            "snapshot_identity_hex" => {
                let directory = req_str(args, "directory")?;
                let scope = req_str(args, "scope")?;
                Ok(Value::String(storage::snapshot_identity_hex(
                    directory, scope,
                )))
            }
            "parse_persisted_snapshot" => {
                let raw = req_str(args, "raw_json")?;
                let directory = req_str(args, "directory")?;
                let scope = req_str(args, "scope")?;
                Ok(
                    match storage::parse_persisted_snapshot(raw, directory, scope) {
                        None => Value::Null,
                        Some((entries, walked_at)) => {
                            let rows: Vec<Value> = entries
                                .into_iter()
                                .map(|(name, rec)| json!([name, Value::Object(rec)]))
                                .collect();
                            json!({"entries": rows, "walked_at": walked_at})
                        }
                    },
                )
            }
            "serialize_persisted_snapshot" => {
                let directory = req_str(args, "directory")?;
                let scope = req_str(args, "scope")?;
                let walked_at = args.get("walked_at").and_then(Value::as_f64).unwrap_or(0.0);
                let raw_entries = args
                    .get("entries")
                    .and_then(Value::as_array)
                    .ok_or_else(|| RpcError::type_err("entries must be a list"))?;
                let mut entries = Vec::with_capacity(raw_entries.len());
                for row in raw_entries {
                    let pair = row
                        .as_array()
                        .filter(|a| a.len() == 2)
                        .ok_or_else(|| RpcError::type_err("entry must be [name, record]"))?;
                    let name = pair[0]
                        .as_str()
                        .ok_or_else(|| RpcError::type_err("entry name must be str"))?;
                    let rec = pair[1]
                        .as_object()
                        .ok_or_else(|| RpcError::type_err("entry record must be object"))?;
                    entries.push((name.to_string(), rec.clone()));
                }
                Ok(Value::String(storage::serialize_persisted_snapshot(
                    directory, scope, &entries, walked_at,
                )))
            }
            "merge_listing_snapshots" => {
                let dirs = args
                    .get("directories")
                    .and_then(Value::as_array)
                    .ok_or_else(|| RpcError::type_err("directories must be a list"))?;
                let mut parsed = Vec::with_capacity(dirs.len());
                for d in dirs {
                    parsed.push(extract_obj_vec(Some(d))?);
                }
                let merged = storage::merge_listing_snapshots(&parsed);
                Ok(Value::Array(
                    merged.into_iter().map(Value::Object).collect(),
                ))
            }
            "scan_dir_native" => {
                let dirpath = req_str(args, "dirpath")?;
                let scope = args
                    .get("scope")
                    .and_then(Value::as_str)
                    .unwrap_or("global");
                let include_body = opt_bool(args, "include_body", true);
                let record_view = args
                    .get("record_view")
                    .and_then(Value::as_str)
                    .unwrap_or("complete");
                let rows = storage::scan_memory_dir_native(
                    Path::new(dirpath),
                    scope,
                    include_body,
                    record_view,
                );
                Ok(Value::Array(rows.into_iter().map(Value::Object).collect()))
            }
            "required_env_keys" => {
                let cached_meta = args
                    .get("cache_handle")
                    .and_then(Value::as_u64)
                    .and_then(|h| self.caches.get(&h))
                    .and_then(|c| {
                        args.get("cache_identity")
                            .and_then(Value::as_str)
                            .and_then(|id| c.peek_metadata(id))
                    });
                let meta = match cached_meta {
                    Some(m) => m,
                    None => req_obj(args, "meta")?,
                };
                Ok(json!(storage::required_env_keys(meta)))
            }
            "guard_not_package" => {
                let target = args.get("target").and_then(Value::as_object);
                let memory_id = req_str(args, "memory_id")?;
                let op = req_str(args, "op")?;
                storage::guard_not_package(target, memory_id, op)?;
                Ok(Value::Null)
            }
            "mutation_lock_path" => {
                let filepath = req_str(args, "filepath")?;
                let package_dir = args
                    .get("package_dir")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                Ok(Value::String(storage::mutation_lock_path(
                    filepath,
                    package_dir,
                )))
            }
            "mutation_lock_paths" => {
                let raw = args
                    .get("record_paths")
                    .and_then(Value::as_array)
                    .ok_or_else(|| RpcError::type_err("record_paths must be a list"))?;
                let mut pairs = Vec::with_capacity(raw.len());
                for item in raw {
                    let pair = item
                        .as_array()
                        .filter(|a| a.len() == 2)
                        .ok_or_else(|| RpcError::type_err("record path item must be [fp, pkg]"))?;
                    let fp = pair[0].as_str().unwrap_or("").to_string();
                    let pkg = pair[1].as_str().unwrap_or("").to_string();
                    pairs.push((fp, pkg));
                }
                Ok(json!(storage::mutation_lock_paths(&pairs)))
            }
            "prepare_update" => {
                let (id, updates, edit) = storage::prepare_update_inputs(
                    args.get("memory_id").unwrap_or(&Value::Null),
                    args.get("updates").unwrap_or(&Value::Null),
                    args.get("provenance"),
                )?;
                Ok(json!({
                    "memory_id": id,
                    "updates": Value::Object(updates),
                    "edit": Value::Object(edit),
                }))
            }
            "prepare_load_eligible" => {
                let (ids, limit) = storage::prepare_load_eligible_inputs(
                    args.get("memory_ids").unwrap_or(&Value::Null),
                    args.get("body_char_limit").unwrap_or(&Value::Null),
                )?;
                Ok(json!({"ids": ids, "body_char_limit": limit}))
            }
            "prepare_iter_eligible" => {
                let limit = storage::prepare_iter_eligible_inputs(
                    args.get("body_char_limit").unwrap_or(&Value::Null),
                    args.get("scope").unwrap_or(&Value::Null),
                )?;
                Ok(json!(limit))
            }
            "prepare_toggle" => {
                let (id, flag) = storage::prepare_toggle_inputs(
                    args.get("memory_id").unwrap_or(&Value::Null),
                    args.get("enabled").unwrap_or(&Value::Null),
                )?;
                Ok(json!({"memory_id": id, "enabled": flag}))
            }
            "prepare_verify" => {
                let (id, stamp) = storage::prepare_verify_inputs(
                    args.get("memory_id").unwrap_or(&Value::Null),
                    args.get("verification").unwrap_or(&Value::Null),
                )?;
                Ok(json!({"memory_id": id, "stamp": Value::Object(stamp)}))
            }
            "apply_verify" => {
                let target = req_obj(args, "target")?;
                let stamp = req_obj(args, "stamp")?;
                Ok(match storage::apply_verify_mutation(target, stamp) {
                    Some(obj) => Value::Object(obj),
                    None => Value::Null,
                })
            }
            "apply_toggle" => {
                let target = req_obj(args, "target")?;
                let enabled = args.get("enabled").and_then(Value::as_bool);
                Ok(Value::Object(storage::apply_toggle_mutation(
                    target, enabled,
                )))
            }
            "apply_supersede_old" => {
                let old = req_obj(args, "old")?;
                let successor_id = req_str(args, "successor_id")?;
                let edit = req_obj(args, "edit")?;
                Ok(Value::Object(storage::apply_supersede_old(
                    old,
                    successor_id,
                    edit,
                )))
            }
            "filter_records" => {
                let memories = extract_obj_vec(args.get("memories"))?;
                let mode = req_str(args, "mode")?;
                let scope = args.get("scope").and_then(Value::as_str);
                let include_packages = opt_bool(args, "include_packages", false);
                Ok(storage::filter_memory_records(
                    &memories,
                    mode,
                    scope,
                    include_packages,
                ))
            }
            "resolve_storage_dir" => {
                let scope = req_str(args, "scope")?;
                let kind = args
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("memory");
                let server_dir = req_str(args, "server_dir")?;
                let project_path = args.get("project_path").and_then(Value::as_str);
                let resolved =
                    storage::resolve_storage_dir(scope, kind, server_dir, project_path)
                        .map_err(RpcError::value)?;
                Ok(Value::String(resolved))
            }
            "migrate_project_flat_memories" => {
                let root = req_str(args, "root")?;
                let logs = storage::migrate_project_flat_memories(Path::new(root));
                Ok(Value::Array(logs.into_iter().map(Value::Object).collect()))
            }
            "migrate_server_store_packages" => {
                let mem_dir = req_str(args, "mem_dir")?;
                let skills_dir = req_str(args, "skills_dir")?;
                let logs = storage::migrate_server_store_packages(
                    Path::new(mem_dir),
                    Path::new(skills_dir),
                );
                Ok(Value::Array(logs.into_iter().map(Value::Object).collect()))
            }
            "load_persisted_snapshot_file" => {
                let data_dir = req_str(args, "data_dir")?;
                let directory = req_str(args, "directory")?;
                let scope = req_str(args, "scope")?;
                Ok(
                    match storage::load_persisted_snapshot_file(data_dir, directory, scope) {
                        None => Value::Null,
                        Some((entries, walked_at)) => {
                            let rows: Vec<Value> = entries
                                .into_iter()
                                .map(|(name, rec)| json!([name, Value::Object(rec)]))
                                .collect();
                            json!({"entries": rows, "walked_at": walked_at})
                        }
                    },
                )
            }
            "persist_snapshot_file" => {
                let data_dir = req_str(args, "data_dir")?;
                let directory = req_str(args, "directory")?;
                let scope = req_str(args, "scope")?;
                let walked_at = args.get("walked_at").and_then(Value::as_f64).unwrap_or(0.0);
                let raw_entries = args
                    .get("entries")
                    .and_then(Value::as_array)
                    .ok_or_else(|| RpcError::type_err("entries must be a list"))?;
                let mut entries = Vec::with_capacity(raw_entries.len());
                for row in raw_entries {
                    let pair = row
                        .as_array()
                        .filter(|a| a.len() == 2)
                        .ok_or_else(|| RpcError::type_err("entry must be [name, record]"))?;
                    let name = pair[0]
                        .as_str()
                        .ok_or_else(|| RpcError::type_err("entry name must be str"))?;
                    let rec = pair[1]
                        .as_object()
                        .ok_or_else(|| RpcError::type_err("entry record must be object"))?;
                    entries.push((name.to_string(), rec.clone()));
                }
                storage::persist_snapshot_file(data_dir, directory, scope, &entries, walked_at)
                    .map_err(RpcError::runtime)?;
                Ok(Value::Bool(true))
            }
            other => Err(RpcError::runtime(format!(
                "unknown storage action: {other}"
            ))),
        }
    }

    fn op_resident(&mut self, action: &str, args: &Map<String, Value>) -> Result<Value, RpcError> {
        let parse_entries = |val: Option<&Value>| -> Result<Vec<ResidentEntry>, RpcError> {
            let arr = val
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::type_err("entries must be a list"))?;
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                out.push(ResidentEntry::from_json(item).map_err(RpcError::type_err)?);
            }
            Ok(out)
        };

        match action {
            "create" => {
                let handle = self.alloc_handle();
                self.residents.insert(handle, ResidentListingStore::new());
                Ok(json!({"handle": handle}))
            }
            "drop" => {
                let handle = req_u64(args, "handle")?;
                self.residents.remove(&handle);
                Ok(Value::Bool(true))
            }
            "begin_snapshot" => {
                let handle = req_u64(args, "handle")?;
                let path = req_str(args, "path")?.to_string();
                let scope = req_str(args, "scope")?.to_string();
                let store = self
                    .residents
                    .get_mut(&handle)
                    .ok_or_else(|| RpcError::runtime("unknown resident handle"))?;
                Ok(store.begin_snapshot(path, scope))
            }
            "finish_load" => {
                let handle = req_u64(args, "handle")?;
                let path = req_str(args, "path")?.to_string();
                let scope = req_str(args, "scope")?.to_string();
                let source = req_str(args, "source")?;
                let persisted = match args.get("persisted_records") {
                    Some(Value::Array(_)) => Some(extract_obj_vec(args.get("persisted_records"))?),
                    _ => None,
                };
                let store = self
                    .residents
                    .get_mut(&handle)
                    .ok_or_else(|| RpcError::runtime("unknown resident handle"))?;
                Ok(store.finish_load(path, scope, source, persisted))
            }
            "abort_load" => {
                let handle = req_u64(args, "handle")?;
                let path = req_str(args, "path")?.to_string();
                let scope = req_str(args, "scope")?.to_string();
                let store = self
                    .residents
                    .get_mut(&handle)
                    .ok_or_else(|| RpcError::runtime("unknown resident handle"))?;
                store.abort_load(path, scope);
                Ok(Value::Null)
            }
            "eligible_merge" => {
                let handle = req_u64(args, "handle")?;
                let raw_keys = args
                    .get("keys")
                    .and_then(Value::as_array)
                    .ok_or_else(|| RpcError::type_err("keys must be a list"))?;
                let mut keys = Vec::with_capacity(raw_keys.len());
                for k in raw_keys {
                    let pair = k
                        .as_array()
                        .filter(|a| a.len() == 2)
                        .ok_or_else(|| RpcError::type_err("key must be [path, scope]"))?;
                    keys.push((
                        pair[0].as_str().unwrap_or("").to_string(),
                        pair[1].as_str().unwrap_or("").to_string(),
                    ));
                }
                let generations: Vec<u64> = args
                    .get("generations")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_u64).collect())
                    .unwrap_or_default();
                let walked_ats: Vec<f64> = args
                    .get("walked_ats")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_f64).collect())
                    .unwrap_or_default();
                let sources = extract_str_vec(args.get("sources").unwrap_or(&json!([])))?;
                let now_secs = args.get("now_secs").and_then(Value::as_f64).unwrap_or(0.0);
                let want_details = opt_bool(args, "want_details", false);
                let store = self
                    .residents
                    .get_mut(&handle)
                    .ok_or_else(|| RpcError::runtime("unknown resident handle"))?;
                Ok(store.eligible_merge(
                    keys,
                    generations,
                    walked_ats,
                    sources,
                    now_secs,
                    want_details,
                ))
            }
            "begin_note_write" => {
                let handle = req_u64(args, "handle")?;
                let path = req_str(args, "path")?.to_string();
                let scope = req_str(args, "scope")?.to_string();
                let name = req_str(args, "name")?.to_string();
                let store = self
                    .residents
                    .get_mut(&handle)
                    .ok_or_else(|| RpcError::runtime("unknown resident handle"))?;
                Ok(Value::Bool(store.begin_note_write(path, scope, name)))
            }
            "apply_note_write" => {
                let handle = req_u64(args, "handle")?;
                let path = req_str(args, "path")?.to_string();
                let scope = req_str(args, "scope")?.to_string();
                let name = req_str(args, "name")?;
                let read_failed = opt_bool(args, "read_failed", false);
                let entry = match args.get("entry") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(ResidentEntry::from_json(v).map_err(RpcError::type_err)?),
                };
                let store = self
                    .residents
                    .get_mut(&handle)
                    .ok_or_else(|| RpcError::runtime("unknown resident handle"))?;
                Ok(Value::Bool(
                    store.apply_note_write(path, scope, name, entry, read_failed),
                ))
            }
            "get_entries" => {
                let handle = req_u64(args, "handle")?;
                let path = req_str(args, "path")?;
                let scope = req_str(args, "scope")?;
                let store = self
                    .residents
                    .get(&handle)
                    .ok_or_else(|| RpcError::runtime("unknown resident handle"))?;
                Ok(store.get_entries(path, scope))
            }
            "publish_step" => {
                let handle = req_u64(args, "handle")?;
                let path = req_str(args, "path")?.to_string();
                let scope = req_str(args, "scope")?.to_string();
                let entries = parse_entries(args.get("entries"))?;
                let walked_at = args.get("walked_at").and_then(Value::as_f64).unwrap_or(0.0);
                let store = self
                    .residents
                    .get_mut(&handle)
                    .ok_or_else(|| RpcError::runtime("unknown resident handle"))?;
                Ok(store.publish_step(path, scope, entries, walked_at))
            }
            "requeue_written" => {
                let handle = req_u64(args, "handle")?;
                let path = req_str(args, "path")?.to_string();
                let scope = req_str(args, "scope")?.to_string();
                let names = extract_str_vec(args.get("names").unwrap_or(&json!([])))?;
                let store = self
                    .residents
                    .get_mut(&handle)
                    .ok_or_else(|| RpcError::runtime("unknown resident handle"))?;
                store.requeue_written(path, scope, names);
                Ok(Value::Null)
            }
            "merge_written_entries" => {
                let entries = parse_entries(args.get("entries"))?;
                let replaced: HashSet<String> =
                    extract_str_vec(args.get("replaced_names").unwrap_or(&json!([])))?
                        .into_iter()
                        .collect();
                let replacements = parse_entries(args.get("replacements"))?;
                let merged = resident::merge_written_entries(entries, &replaced, replacements);
                Ok(Value::Array(
                    merged.into_iter().map(|e| e.to_json()).collect(),
                ))
            }
            "continue_refresh" => {
                let handle = req_u64(args, "handle")?;
                let path = req_str(args, "path")?.to_string();
                let scope = req_str(args, "scope")?.to_string();
                let force_stop = opt_bool(args, "force_stop", false);
                let store = self
                    .residents
                    .get_mut(&handle)
                    .ok_or_else(|| RpcError::runtime("unknown resident handle"))?;
                Ok(Value::Bool(store.continue_refresh(path, scope, force_stop)))
            }
            "store_if_changed" => {
                let handle = req_u64(args, "handle")?;
                let path = req_str(args, "path")?.to_string();
                let scope = req_str(args, "scope")?.to_string();
                let data_dir = req_str(args, "data_dir")?;
                let walked_at = args.get("walked_at").and_then(Value::as_f64).unwrap_or(0.0);
                let store = self
                    .residents
                    .get_mut(&handle)
                    .ok_or_else(|| RpcError::runtime("unknown resident handle"))?;
                Ok(store.store_if_changed(path, scope, data_dir, walked_at))
            }
            other => Err(RpcError::runtime(format!(
                "unknown resident action: {other}"
            ))),
        }
    }

    fn op_cache(&mut self, action: &str, args: &Map<String, Value>) -> Result<Value, RpcError> {
        match action {
            "create" => {
                let max_entries = args
                    .get("max_entries")
                    .and_then(Value::as_u64)
                    .unwrap_or(64) as usize;
                let max_bytes = args
                    .get("max_bytes")
                    .and_then(Value::as_u64)
                    .unwrap_or(1024 * 1024) as usize;
                let settle_ns = opt_i64_saturating(args.get("fingerprint_settle_ns"))
                    .unwrap_or(crate::cache::MEMORY_METADATA_FINGERPRINT_SETTLE_NS);
                let handle = self.alloc_handle();
                self.caches.insert(
                    handle,
                    MemoryMetadataCache::new(max_entries, max_bytes, settle_ns),
                );
                Ok(json!({"handle": handle}))
            }
            "lookup" => {
                let handle = req_u64(args, "handle")?;
                let identity = req_str(args, "identity")?;
                let fp = extract_fingerprint(args.get("fingerprint"))?;
                let now_ns = opt_i64_saturating(args.get("now_ns")).unwrap_or(0);
                let omit_metadata = opt_bool(args, "omit_metadata", false);
                let cache = self
                    .caches
                    .get_mut(&handle)
                    .ok_or_else(|| RpcError::runtime("invalid cache handle"))?;
                Ok(match cache.lookup(identity, fp, now_ns) {
                    Some(meta) => {
                        if omit_metadata {
                            json!({"hit": true})
                        } else {
                            json!({"hit": true, "metadata": Value::Object(meta)})
                        }
                    }
                    None => json!({"hit": false, "metadata": {}}),
                })
            }
            "store" => {
                let handle = req_u64(args, "handle")?;
                let identity = req_str(args, "identity")?;
                let fp = extract_fingerprint(args.get("fingerprint"))?;
                let meta = req_obj(args, "metadata")?.clone();
                let read_started_ns = opt_i64_saturating(args.get("read_started_ns"));
                let cache = self
                    .caches
                    .get_mut(&handle)
                    .ok_or_else(|| RpcError::runtime("invalid cache handle"))?;
                let (stored, evicted) =
                    cache.store_with_evictions(identity, fp, meta, read_started_ns);
                Ok(json!({"stored": stored, "evicted": evicted}))
            }
            "record_unfreezable" => {
                let handle = req_u64(args, "handle")?;
                if let Some(cache) = self.caches.get_mut(&handle) {
                    cache.record_unfreezable();
                }
                Ok(Value::Null)
            }
            "clear" => {
                let handle = req_u64(args, "handle")?;
                if let Some(cache) = self.caches.get_mut(&handle) {
                    cache.clear();
                }
                Ok(Value::Null)
            }
            "snapshot" => {
                let handle = req_u64(args, "handle")?;
                let cache = self
                    .caches
                    .get(&handle)
                    .ok_or_else(|| RpcError::runtime("invalid cache handle"))?;
                Ok(cache.snapshot())
            }
            "drop" => {
                if let Some(h) = args.get("handle").and_then(Value::as_u64) {
                    self.caches.remove(&h);
                }
                Ok(Value::Null)
            }
            other => Err(RpcError::runtime(format!("unknown cache action: {other}"))),
        }
    }

    fn op_prefetch(&self, action: &str, args: &Map<String, Value>) -> Result<Value, RpcError> {
        match action {
            "msg_plain_text" => {
                let msg = req_obj(args, "msg")?;
                Ok(Value::String(prefetch::msg_plain_text(msg)))
            }
            "build_recent_turns_text" => {
                let raw_entries = args
                    .get("entries")
                    .and_then(Value::as_array)
                    .ok_or_else(|| RpcError::type_err("entries must be a list"))?;
                let mut entries = Vec::with_capacity(raw_entries.len());
                for item in raw_entries {
                    let pair = item
                        .as_array()
                        .filter(|a| a.len() == 2)
                        .ok_or_else(|| RpcError::type_err("entry must be [role, text]"))?;
                    entries.push((
                        pair[0].as_str().unwrap_or("").to_string(),
                        pair[1].as_str().unwrap_or("").to_string(),
                    ));
                }
                let k = args
                    .get("k")
                    .and_then(Value::as_u64)
                    .unwrap_or(prefetch::PREFETCH_RECENT_TURNS_K as u64)
                    as usize;
                let exclude_last_user = opt_bool(args, "exclude_last_user", false);
                let max_chars =
                    args.get("max_chars")
                        .and_then(Value::as_u64)
                        .unwrap_or(prefetch::MAX_QUERY_CHARS as u64) as usize;
                Ok(Value::String(prefetch::build_recent_turns_text(
                    &entries,
                    k,
                    exclude_last_user,
                    max_chars,
                )))
            }
            "metadata_text" => {
                let mem = req_obj(args, "memory")?;
                Ok(Value::String(prefetch::metadata_text(mem)))
            }
            "tool_identifiers" => {
                let mem = req_obj(args, "memory")?;
                Ok(json!(prefetch::tool_identifiers(mem)))
            }
            "todo_identifiers" => {
                let todos = args
                    .get("todos")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                Ok(json!(prefetch::extract_todo_identifiers(todos)))
            }
            "confidence" => {
                let query = req_str(args, "query")?;
                let mem = req_obj(args, "memory")?;
                let (keep, reason, overlap) = prefetch::confidence(query, mem);
                Ok(json!([keep, reason, overlap]))
            }
            "trust_line" => {
                let mem = req_obj(args, "memory")?;
                Ok(Value::String(prefetch::trust_line(mem)))
            }
            "render_block" => {
                let selected = extract_obj_vec(args.get("selected_memories"))?;
                let openers: HashSet<String> =
                    extract_str_vec(args.get("openers").unwrap_or(&Value::Array(Vec::new())))?
                        .into_iter()
                        .collect();
                let max_bytes = args
                    .get("max_bytes")
                    .and_then(Value::as_u64)
                    .unwrap_or(prefetch::PREFETCH_MAX_BYTES as u64)
                    as usize;
                let max_tokens = args
                    .get("max_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(prefetch::PREFETCH_MAX_TOKENS as u64)
                    as usize;
                Ok(Value::String(prefetch::render_relevant_memories_block(
                    &selected, &openers, max_bytes, max_tokens,
                )))
            }
            other => Err(RpcError::runtime(format!(
                "unknown prefetch action: {other}"
            ))),
        }
    }

    fn op_owner(&self, action: &str, args: &Map<String, Value>) -> Result<Value, RpcError> {
        match action {
            "trust_legend" => Ok(Value::String(owner_memory::TRUST_LEGEND.to_string())),
            "context_record" => {
                let item = req_obj(args, "item")?;
                let score = args.get("score").and_then(Value::as_f64).unwrap_or(0.0);
                Ok(Value::Object(owner_memory::context_record(item, score)))
            }
            "lesson_record" => {
                let mem = req_obj(args, "memory")?;
                let score = args.get("score").and_then(Value::as_f64).unwrap_or(0.0);
                let body = opt_bool(args, "body", false);
                Ok(Value::Object(owner_memory::lesson_record(mem, score, body)))
            }
            "context_text" => {
                let item = req_obj(args, "item")?;
                Ok(Value::String(owner_memory::context_text(item)))
            }
            "event_text" => {
                let item = req_obj(args, "item")?;
                Ok(Value::String(owner_memory::event_text(item)))
            }
            "summary" => {
                let rec = req_obj(args, "record")?;
                Ok(Value::String(owner_memory::record_summary(rec)))
            }
            "rank_owner_context" => {
                let query = args.get("query").and_then(Value::as_str).unwrap_or("");
                let doc = args.get("document").and_then(Value::as_object);
                let identity = opt_bool(args, "identity", true);
                let reason = args
                    .get("context_reason")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                Ok(owner_memory::rank_owner_context(
                    query, doc, identity, reason,
                ))
            }
            "turns_using" => {
                let rec = req_obj(args, "record")?;
                let turns = extract_obj_vec(args.get("turns"))?;
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(30) as usize;
                let legacy_text = args
                    .get("legacy_text")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                Ok(owner_memory::turns_using(rec, &turns, limit, legacy_text))
            }
            "build_chains" => {
                let rec = req_obj(args, "record")?;
                let resolved_obj = req_obj(args, "resolved_by_id")?;
                let mut resolved_map = HashMap::with_capacity(resolved_obj.len());
                for (k, v) in resolved_obj {
                    if let Some(m) = v.as_object() {
                        resolved_map.insert(k.clone(), m.clone());
                    }
                }
                let inactive = extract_obj_vec(args.get("inactive_context_items"))?;
                let identity = opt_bool(args, "identity", true);
                let (chain, supersedes) =
                    owner_memory::build_explanation_chains(rec, &resolved_map, &inactive, identity);
                Ok(json!({"chain": chain, "supersedes": supersedes}))
            }
            "format_owner_search" => {
                let result = req_obj(args, "result")?;
                Ok(Value::String(owner_memory::format_owner_search(result)))
            }
            "format_explanation" => {
                let result = args.get("result").and_then(Value::as_object);
                let item_id = req_str(args, "item_id")?;
                Ok(Value::String(owner_memory::format_explanation(
                    result, item_id,
                )))
            }
            other => Err(RpcError::runtime(format!("unknown owner action: {other}"))),
        }
    }

    fn op_profile(&self, action: &str, args: &Map<String, Value>) -> Result<Value, RpcError> {
        match action {
            "constants" => {
                let bound: Vec<Value> = profile::DELEGATION_BOUND
                    .iter()
                    .map(|(q, l, a)| json!([q, l, a]))
                    .collect();
                Ok(json!({
                    "usage_rule": profile::USAGE_RULE,
                    "directives_heading": profile::DIRECTIVES_HEADING,
                    "identity_heading": profile::IDENTITY_HEADING,
                    "delegation_heading": profile::DELEGATION_HEADING,
                    "delegation_bound": bound,
                }))
            }
            "sanitize_scope" => {
                let scope = args.get("scope").and_then(Value::as_str).unwrap_or("");
                Ok(Value::String(profile::sanitize_scope(scope)))
            }
            "is_active_context_item" => {
                let empty = Map::new();
                let item = args
                    .get("item")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty);
                Ok(Value::Bool(profile::is_active_context_item(item)))
            }
            "normalize_item" => {
                let raw = args.get("raw").unwrap_or(&Value::Null);
                let source_default = args
                    .get("source_default")
                    .and_then(Value::as_str)
                    .unwrap_or("manual");
                let now = args.get("now").and_then(Value::as_str);
                let keep_lifecycle = opt_bool(args, "keep_lifecycle", false);
                let res =
                    profile::normalize_context_item(raw, source_default, now, keep_lifecycle)?;
                Ok(res.map(Value::Object).unwrap_or(Value::Null))
            }
            "with_server_lifecycle" => {
                let item = req_obj(args, "item")?.clone();
                let stored = args.get("stored").and_then(Value::as_object);
                Ok(Value::Object(profile::with_server_lifecycle(item, stored)))
            }
            "context_markdown" => {
                let items = extract_obj_vec(args.get("items"))?;
                Ok(Value::String(profile::context_markdown(&items)))
            }
            "context_char_count" => {
                let items = extract_obj_vec(args.get("items"))?;
                Ok(json!(profile::context_char_count(&items)))
            }
            "legacy_markdown" => {
                let items = extract_obj_vec(args.get("items"))?;
                Ok(Value::String(profile::legacy_markdown(&items)))
            }
            "legacy_items" => {
                let body = args.get("body").and_then(Value::as_str).unwrap_or("");
                let items = profile::legacy_items(body);
                Ok(Value::Array(items.into_iter().map(Value::Object).collect()))
            }
            "legacy_items_to_context" => {
                let arr = args
                    .get("items")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let items = profile::legacy_items_to_context(arr);
                Ok(Value::Array(items.into_iter().map(Value::Object).collect()))
            }
            "valid_doc" => {
                let data = args.get("data").unwrap_or(&Value::Null);
                Ok(profile::valid_doc(data)
                    .map(Value::Object)
                    .unwrap_or(Value::Null))
            }
            "entries_fingerprint" => {
                let doc = req_obj(args, "doc")?;
                Ok(Value::String(profile::entries_fingerprint(doc)))
            }
            "prepare_save" => {
                let items = args.get("items").unwrap_or(&Value::Null);
                let current_doc = req_obj(args, "current_doc")?;
                let source_default = args
                    .get("source_default")
                    .and_then(Value::as_str)
                    .unwrap_or("manual");
                Ok(profile::prepare_save_context_items(
                    items,
                    current_doc,
                    source_default,
                )?)
            }
            "build_inherited_doc" => {
                let source_doc = req_obj(args, "source_doc")?;
                let source_file = req_str(args, "source_file")?;
                let source_sha256 = req_str(args, "source_sha256")?;
                let audit_id = args.get("audit_id").and_then(Value::as_str).unwrap_or("");
                let empty = Map::new();
                let verdicts = args
                    .get("verdicts")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty);
                Ok(profile::build_inherited_doc(
                    source_doc,
                    source_file,
                    source_sha256,
                    audit_id,
                    verdicts,
                )
                .map(Value::Object)
                .unwrap_or(Value::Null))
            }
            "prepare_undo" => {
                let change_id = req_str(args, "change_id")?;
                let changes = args
                    .get("changes")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let doc = req_obj(args, "doc")?;
                Ok(profile::prepare_undo_context_change(
                    change_id, changes, doc,
                )?)
            }
            "extract_deleted" => {
                let changes = args
                    .get("changes")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                Ok(Value::Array(profile::extract_deleted_context_items(
                    changes,
                )))
            }
            "parse_items" => {
                let body = args.get("body").and_then(Value::as_str).unwrap_or("");
                Ok(Value::Array(profile::parse_items(body)))
            }
            "serialize_items" => {
                let items = args
                    .get("items")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                Ok(Value::String(profile::serialize_items(items)))
            }
            "apply_reinforcement_text" => {
                let body = args.get("body").and_then(Value::as_str).unwrap_or("");
                let old_text = args.get("old_text").and_then(Value::as_str).unwrap_or("");
                let new_text = args.get("new_text").and_then(Value::as_str).unwrap_or("");
                Ok(profile::apply_reinforcement_text(body, old_text, new_text))
            }
            "apply_new_preference_text" => {
                let body = args.get("body").and_then(Value::as_str).unwrap_or("");
                let text = args.get("text").and_then(Value::as_str).unwrap_or("");
                let header = args
                    .get("header")
                    .and_then(Value::as_str)
                    .unwrap_or(profile::DEFAULT_HEADER);
                Ok(profile::apply_new_preference_text(body, text, header))
            }
            "pending_stage" => {
                let pending = args
                    .get("pending")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let proposal = req_obj(args, "proposal")?;
                Ok(profile::pending_stage_mutate(pending, proposal))
            }
            "pending_claim" => {
                let pending = args
                    .get("pending")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let pending_id = req_str(args, "pending_id")?;
                let claim = req_str(args, "claim")?;
                let now_secs = args.get("now_secs").and_then(Value::as_f64).unwrap_or(0.0);
                let lease_secs = args
                    .get("lease_secs")
                    .and_then(Value::as_f64)
                    .unwrap_or(profile::CLAIM_LEASE_SECONDS);
                Ok(profile::pending_claim_mutate(
                    pending, pending_id, claim, now_secs, lease_secs,
                ))
            }
            "pending_release" => {
                let pending = args
                    .get("pending")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let pending_id = req_str(args, "pending_id")?;
                let claim = req_str(args, "claim")?;
                Ok(profile::pending_release_mutate(pending, pending_id, claim)
                    .map(Value::Array)
                    .unwrap_or(Value::Null))
            }
            "pending_finalize" => {
                let pending = args
                    .get("pending")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let pending_id = req_str(args, "pending_id")?;
                let claim = req_str(args, "claim")?;
                Ok(profile::pending_finalize_mutate(pending, pending_id, claim)
                    .map(Value::Array)
                    .unwrap_or(Value::Null))
            }
            "profile_items" => {
                let items = extract_obj_vec(args.get("items"))?;
                let identity = opt_bool(args, "identity", true);
                let res = profile::profile_items(&items, identity);
                Ok(Value::Array(res.into_iter().map(Value::Object).collect()))
            }
            "profile_body" => {
                let items = extract_obj_vec(args.get("items"))?;
                Ok(Value::String(profile::profile_body(&items)))
            }
            "render_profile_block" => {
                let body = args.get("body").and_then(Value::as_str).unwrap_or("");
                Ok(profile::render_profile_block(body)
                    .map(Value::String)
                    .unwrap_or(Value::Null))
            }
            "event_entries" => {
                let items = extract_obj_vec(args.get("context_items"))?;
                Ok(json!(profile::event_entries(&items)))
            }
            "context_items_for_body" => {
                let body = args.get("body").and_then(Value::as_str).unwrap_or("");
                Ok(json!(profile::context_items_for_body(body)))
            }
            "profile_summary_for_event" => {
                let body = args.get("body").and_then(Value::as_str).unwrap_or("");
                let max_items = args.get("max_items").and_then(Value::as_u64).unwrap_or(8) as usize;
                Ok(json!(profile::profile_summary_for_event(body, max_items)))
            }
            other => Err(RpcError::runtime(format!(
                "unknown profile action: {other}"
            ))),
        }
    }

    fn op_consolidate(&self, action: &str, args: &Map<String, Value>) -> Result<Value, RpcError> {
        match action {
            "system_prompt" => Ok(Value::String(consolidate::SYSTEM_PROMPT.to_string())),
            "recent_user_texts" => {
                let messages = args
                    .get("messages")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let cap = args
                    .get("cap")
                    .and_then(Value::as_u64)
                    .unwrap_or(consolidate::MAX_SURFACE_CHARS as u64)
                    as usize;
                let limit = args
                    .get("user_message_limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(4) as usize;
                Ok(json!(consolidate::recent_user_texts(messages, cap, limit)))
            }
            "recent_surface" => {
                let messages = args
                    .get("messages")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let cap = args
                    .get("cap")
                    .and_then(Value::as_u64)
                    .unwrap_or(consolidate::MAX_SURFACE_CHARS as u64)
                    as usize;
                let limit = args
                    .get("user_message_limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(4) as usize;
                Ok(Value::String(consolidate::recent_surface(
                    messages, cap, limit,
                )))
            }
            "parse_actions" => {
                let content = args.get("content").and_then(Value::as_str).unwrap_or("");
                Ok(Value::Array(consolidate::parse_actions(content)))
            }
            "comparison_text" => {
                let val = args.get("value").and_then(Value::as_str).unwrap_or("");
                Ok(Value::String(consolidate::comparison_text(val)))
            }
            "surface_is_worth_reviewing" => {
                let surface = args.get("surface").and_then(Value::as_str).unwrap_or("");
                Ok(Value::Bool(consolidate::surface_is_worth_reviewing(
                    surface,
                )))
            }
            "clean_context_field" => Ok(Value::String(consolidate::clean_context_field(
                args.get("value"),
            ))),
            "grounded_evidence" => {
                let action_obj = req_obj(args, "action_obj")?;
                let surface = args.get("surface").and_then(Value::as_str).unwrap_or("");
                Ok(Value::String(consolidate::grounded_evidence(
                    action_obj, surface,
                )))
            }
            "evidence_has_durable_signal" => {
                let evidence = args.get("evidence").and_then(Value::as_str).unwrap_or("");
                let user_texts = extract_str_vec(args.get("user_texts").unwrap_or(&json!([])))?;
                Ok(Value::Bool(consolidate::evidence_has_durable_signal(
                    evidence,
                    &user_texts,
                )))
            }
            "item_signature" => {
                let item = req_obj(args, "item")?;
                Ok(json!(consolidate::item_signature(item)))
            }
            "field_is_supported" => {
                let field = args.get("field").and_then(Value::as_str).unwrap_or("");
                let evidence = args.get("evidence").and_then(Value::as_str).unwrap_or("");
                Ok(Value::Bool(consolidate::field_is_supported(
                    field, evidence,
                )))
            }
            "validated_actions" => {
                let actions = args
                    .get("actions")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let surface = args.get("surface").and_then(Value::as_str).unwrap_or("");
                let existing = extract_obj_vec(args.get("existing"))?;
                let user_texts = extract_str_vec(args.get("user_texts").unwrap_or(&json!([])))?;
                let (accepted, rejected) =
                    consolidate::validated_actions(actions, surface, &existing, &user_texts);
                Ok(json!({
                    "accepted": accepted.into_iter().map(Value::Object).collect::<Vec<_>>(),
                    "rejected": Value::Object(rejected),
                }))
            }
            other => Err(RpcError::runtime(format!(
                "unknown consolidate action: {other}"
            ))),
        }
    }

    fn op_working_facts(&self, action: &str, args: &Map<String, Value>) -> Result<Value, RpcError> {
        match action {
            "digest" => {
                let val = args.get("value").unwrap_or(&Value::Null);
                Ok(Value::String(working_facts::canonical_digest(val)))
            }
            "record_payload" => {
                let owner = args.get("owner").unwrap_or(&Value::Null);
                let tenant = args.get("tenant").unwrap_or(&Value::Null);
                let conv = args
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                Ok(working_facts::record_payload(owner, tenant, conv))
            }
            "assert_acyclic" => {
                let facts = req_obj(args, "facts")?;
                working_facts::assert_acyclic(facts).map_err(RpcError::value)?;
                Ok(Value::Null)
            }
            "derive_fact_status" => {
                let active = opt_bool(args, "active", true);
                let kind = args.get("kind").and_then(Value::as_str).unwrap_or("");
                let states = extract_str_vec(args.get("source_states").unwrap_or(&json!([])))?;
                Ok(Value::String(
                    working_facts::derive_fact_status(active, kind, &states).to_string(),
                ))
            }
            "assess_dependency" => {
                let fact = args.get("fact").and_then(Value::as_object);
                let first = args
                    .get("first_revision")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let last = args
                    .get("last_revision")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let (status, reasons) = working_facts::assess_dependency(fact, first, last);
                Ok(json!([status, reasons]))
            }
            "prune_seals" => {
                let mut doc = req_obj(args, "document")?.clone();
                let source_kind = req_str(args, "source_kind")?;
                let seal_field = req_str(args, "seal_field")?;
                working_facts::prune_seals(&mut doc, source_kind, seal_field);
                Ok(Value::Object(doc))
            }
            "validate_consumer_references" => {
                let facts = args.get("facts").unwrap_or(&Value::Null);
                let max_facts =
                    args.get("max_facts").and_then(Value::as_u64).unwrap_or(100) as usize;
                let refs = working_facts::validate_consumer_references(facts, max_facts)
                    .map_err(RpcError::value)?;
                Ok(Value::Object(refs))
            }
            "prepare_consumer_state" => {
                let doc = args.get("document").and_then(Value::as_object);
                let version = args.get("version").and_then(Value::as_i64).unwrap_or(0);
                let task_id = req_str(args, "task_id")?;
                let turn_id = args.get("turn_id").and_then(Value::as_str).unwrap_or("");
                let attempt_id = args.get("attempt_id").and_then(Value::as_str).unwrap_or("");
                let refs = req_obj(args, "references")?;
                let max_facts =
                    args.get("max_facts").and_then(Value::as_u64).unwrap_or(100) as usize;
                let now_ms = args.get("now_ms").and_then(Value::as_i64).unwrap_or(0);
                working_facts::prepare_consumer_state(
                    doc, version, task_id, turn_id, attempt_id, refs, max_facts, now_ms,
                )
                .map_err(|(kind, msg)| {
                    if kind == "conflict" {
                        RpcError::context_conflict(msg)
                    } else {
                        RpcError::value(msg)
                    }
                })
            }
            "confirm_consumer_state" => {
                let doc = args.get("document").and_then(Value::as_object);
                let version = args.get("version").and_then(Value::as_i64).unwrap_or(0);
                let refs = req_obj(args, "references")?;
                let now_ms = args.get("now_ms").and_then(Value::as_i64).unwrap_or(0);
                working_facts::confirm_consumer_state(doc, version, refs, now_ms)
                    .map_err(RpcError::context_conflict)
            }
            "project_consumer_dependencies" => {
                let doc = req_obj(args, "document")?;
                let curr_obj = req_obj(args, "current_facts")?;
                let mut current = HashMap::with_capacity(curr_obj.len());
                for (k, v) in curr_obj {
                    if let Some(m) = v.as_object() {
                        current.insert(k.clone(), m.clone());
                    }
                }
                Ok(working_facts::project_consumer_dependencies(doc, &current))
            }
            other => Err(RpcError::runtime(format!(
                "unknown working-facts action: {other}"
            ))),
        }
    }

    fn op_verification(&self, action: &str, args: &Map<String, Value>) -> Result<Value, RpcError> {
        match action {
            "prepare_verdict_entry" => {
                let lesson = args.get("lesson").and_then(Value::as_object);
                let project_path = args.get("project_path").and_then(Value::as_str);
                let extra = extract_str_vec(args.get("extra_paths").unwrap_or(&json!([])))?;
                let conv = args
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let turn = args.get("turn_id").and_then(Value::as_str).unwrap_or("");
                let entry = verification::prepare_verdict_entry(
                    args.get("memory_id").unwrap_or(&Value::Null),
                    args.get("verdict").unwrap_or(&Value::Null),
                    lesson,
                    project_path,
                    &extra,
                    conv,
                    turn,
                )?;
                Ok(Value::Object(entry))
            }
            "add_verdict_to_ledger" => {
                let ledger = args.get("ledger").and_then(Value::as_object);
                let turn_id = req_str(args, "turn_id")?;
                let entry = req_obj(args, "entry")?;
                Ok(Value::Object(verification::add_verdict_to_ledger(
                    ledger, turn_id, entry,
                )))
            }
            "build_accepted_verification" => {
                let conv = req_str(args, "conversation_id")?;
                let turn = req_str(args, "turn_id")?;
                let ev = req_str(args, "evidence")?;
                let acc = req_obj(args, "accepted_by")?;
                Ok(Value::Object(verification::build_accepted_verification(
                    conv, turn, ev, acc,
                )))
            }
            other => Err(RpcError::runtime(format!(
                "unknown verification action: {other}"
            ))),
        }
    }
}

fn req_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, RpcError> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::type_err(format!("{key} must be a string")))
}

fn req_u64(args: &Map<String, Value>, key: &str) -> Result<u64, RpcError> {
    args.get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| RpcError::type_err(format!("{key} must be an unsigned integer")))
}

fn req_obj<'a>(
    args: &'a Map<String, Value>,
    key: &str,
) -> Result<&'a Map<String, Value>, RpcError> {
    args.get(key)
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::type_err(format!("{key} must be an object")))
}

fn opt_bool(args: &Map<String, Value>, key: &str, default: bool) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn extract_str_vec(val: &Value) -> Result<Vec<String>, RpcError> {
    let arr = val
        .as_array()
        .ok_or_else(|| RpcError::type_err("expected array of strings"))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| RpcError::type_err("expected string element"))?;
        out.push(s.to_string());
    }
    Ok(out)
}

fn extract_obj_vec(val: Option<&Value>) -> Result<Vec<Map<String, Value>>, RpcError> {
    let Some(Value::Array(arr)) = val else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(obj) = item.as_object() {
            out.push(obj.clone());
        }
    }
    Ok(out)
}

fn opt_i64_saturating(val: Option<&Value>) -> Option<i64> {
    let v = val?;
    if let Some(i) = v.as_i64() {
        Some(i)
    } else if let Some(u) = v.as_u64() {
        Some(u.min(i64::MAX as u64) as i64)
    } else if let Some(f) = v.as_f64() {
        if !f.is_finite() {
            None
        } else if f >= i64::MAX as f64 {
            Some(i64::MAX)
        } else if f <= i64::MIN as f64 {
            Some(i64::MIN)
        } else {
            Some(f as i64)
        }
    } else {
        None
    }
}

fn extract_fingerprint(val: Option<&Value>) -> Result<MemoryFileFingerprint, RpcError> {
    let arr = val
        .and_then(Value::as_array)
        .filter(|a| a.len() == 5)
        .ok_or_else(|| RpcError::type_err("fingerprint must be a 5-int array"))?;
    let mut fp = [0i64; 5];
    for (i, item) in arr.iter().enumerate() {
        fp[i] = opt_i64_saturating(Some(item))
            .ok_or_else(|| RpcError::type_err("fingerprint elements must be integers"))?;
    }
    Ok(fp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_and_corpus_handles_roundtrip() {
        let mut engine = RpcEngine::new();
        let begin = engine
            .dispatch(
                "bm25",
                &json!({"action": "stream_begin", "query": "memory lock"}),
            )
            .unwrap();
        let handle = begin["handle"].as_u64().unwrap();
        engine
            .dispatch(
                "bm25",
                &json!({
                    "action": "stream_push_tokens",
                    "handle": handle,
                    "batch": [["memory", "lock"], ["unrelated"]],
                }),
            )
            .unwrap();
        let scores = engine
            .dispatch(
                "bm25",
                &json!({"action": "stream_finish", "handle": handle}),
            )
            .unwrap();
        assert_eq!(scores.as_array().unwrap().len(), 2);
        assert!(scores[0][1].as_f64().unwrap() > 0.0);
        assert_eq!(scores[1][1].as_f64().unwrap(), 0.0);
    }
}
