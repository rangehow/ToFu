//! Cluster 6: `openapi`, `log_clean`, `site_doctor`, `site_packs`, `site_knowledge`.

#![forbid(unsafe_code)]

use serde_json::Value;

use crate::error::TailResult;

#[derive(Default)]
pub struct State {}

pub const OP_NAMES: &[&str] = &[
    // openapi (19 ops)
    "openapi.swagger_html",
    "openapi.redoc_html",
    "openapi.build_meta",
    "openapi.flask_to_openapi_path",
    "openapi.path_parameters",
    "openapi.skip_rule",
    "openapi.auto_tags",
    "openapi.default_description",
    "openapi.default_responses",
    "openapi.media_responses",
    "openapi.components",
    "openapi.inline_schema_definition",
    "openapi.schema_definition",
    "openapi.rebase_inline_schema_refs",
    "openapi.project_v4_responses",
    "openapi.native_contract_components",
    "openapi.native_contract_path",
    "openapi.native_contract_operation",
    "openapi.build_spec",
    // log_clean (13 ops)
    "log_clean.pattern_specs",
    "log_clean.shorten_paths",
    "log_clean.is_tqdm_line",
    "log_clean.extract_tqdm_pct",
    "log_clean.extract_device_ids",
    "log_clean.format_device_range",
    "log_clean.describe_numbered_variants",
    "log_clean.fingerprint",
    "log_clean.deduplicate_worker_blocks",
    "log_clean.collapse_progress_bars",
    "log_clean.collapse_similar_lines",
    "log_clean.collapse_blank_lines",
    "log_clean.detect_log_noise",
    // site_doctor (10 ops)
    "site_doctor.catalog",
    "site_doctor.build_prompt",
    "site_doctor.validate_scope_binding",
    "site_doctor.should_observe_drift",
    "site_doctor.shape_errors",
    "site_doctor.session_step",
    "site_doctor.trigger_config",
    "site_doctor.trigger_admit",
    "site_doctor.preflight",
    "site_doctor.settle_run",
    // site_packs (13 ops)
    "site_packs.template_params",
    "site_packs.render_template",
    "site_packs.render_value",
    "site_packs.walk_steps",
    "site_packs.prepare_steps",
    "site_packs.operation_input_schema",
    "site_packs.parameter_value",
    "site_packs.parse_manifest",
    "site_packs.operation_capabilities",
    "site_packs.truncate_fields",
    "site_packs.plan_step",
    "site_packs.merge_pack_layers",
    "site_packs.pack_auth_catalog",
    // site_knowledge (7 ops)
    "site_knowledge.contract",
    "site_knowledge.validate_scope",
    "site_knowledge.build_payload",
    "site_knowledge.decode_row",
    "site_knowledge.prepare_commit",
    "site_knowledge.verify_commit_result",
    "site_knowledge.extract_legacy_candidate",
];

pub fn dispatch(_state: &mut State, op: &str, payload: &Value) -> Option<TailResult<Value>> {
    if let Some(rest) = op.strip_prefix("openapi.") {
        return openapi::dispatch(rest, payload);
    }
    if let Some(rest) = op.strip_prefix("log_clean.") {
        return log_clean::dispatch(rest, payload);
    }
    if let Some(rest) = op.strip_prefix("site_doctor.") {
        return site_doctor::dispatch(rest, payload);
    }
    if let Some(rest) = op.strip_prefix("site_packs.") {
        return site_packs::dispatch(rest, payload);
    }
    if let Some(rest) = op.strip_prefix("site_knowledge.") {
        return site_knowledge::dispatch(rest, payload);
    }
    None
}

// ============================================================================
// 1. lib/openapi/*
// ============================================================================
mod openapi {
    use std::collections::HashSet;
    use std::sync::OnceLock;

    use regex::Regex;
    use serde_json::{json, Map, Value};

    use crate::error::{TailError, TailResult};
    use crate::pycompat::{
        get_bool, get_str, opt_arr, opt_obj, opt_str, py_json_dumps, py_repr, py_truthy,
    };

    const CONVERSATION_SYNC_V3: &str = "tofu.conversation-sync/v3";

    fn flask_var_re() -> &'static Regex {
        static RE: OnceLock<Regex> = OnceLock::new();
        RE.get_or_init(|| Regex::new(r"<(?:[^:>]+:)?([^>]+)>").expect("valid flask var regex"))
    }

    fn brace_var_re() -> &'static Regex {
        static RE: OnceLock<Regex> = OnceLock::new();
        RE.get_or_init(|| Regex::new(r"\{[^}]+\}").expect("valid brace var regex"))
    }

    fn skip_patterns() -> &'static [Regex] {
        static PATS: OnceLock<Vec<Regex>> = OnceLock::new();
        PATS.get_or_init(|| {
            [
                r"^/static(/|$)",
                r"^/$",
                r"^/(trading\.html|index\.html|favicon\.ico)$",
                r"^/api/openapi\.",
                r"^/api/docs(/|$)",
                r"^/api/redoc(/|$)",
            ]
            .into_iter()
            .map(|p| Regex::new(p).expect("valid skip regex"))
            .collect()
        })
    }

    pub fn dispatch(op: &str, payload: &Value) -> Option<TailResult<Value>> {
        match op {
            "swagger_html" => Some(Ok(Value::String(swagger_html(
                opt_str(payload, "spec_url").unwrap_or("/api/openapi.json"),
            )))),
            "redoc_html" => Some(Ok(Value::String(redoc_html(
                opt_str(payload, "spec_url").unwrap_or("/api/openapi.json"),
            )))),
            "build_meta" => Some(build_meta(payload)),
            "flask_to_openapi_path" => Some(Ok(Value::String(flask_to_openapi_path(get_str(
                payload, "rule",
            ))))),
            "path_parameters" => Some(Ok(Value::Array(path_parameters(get_str(payload, "rule"))))),
            "skip_rule" => Some(Ok(Value::Bool(skip_rule(get_str(payload, "path"))))),
            "auto_tags" => Some(Ok(json!(auto_tags(get_str(payload, "path"))))),
            "default_description" => Some(Ok(Value::String(default_description().to_owned()))),
            "default_responses" => Some(Ok(default_responses())),
            "media_responses" => Some(media_responses(payload)),
            "components" => Some(components_op(payload)),
            "inline_schema_definition" => Some(inline_schema_definition_op(payload)),
            "schema_definition" => Some(schema_definition_op(payload)),
            "rebase_inline_schema_refs" => Some(rebase_inline_schema_refs_op(payload)),
            "project_v4_responses" => Some(project_v4_responses_op(payload)),
            "native_contract_components" => Some(native_contract_components_op(payload)),
            "native_contract_path" => Some(native_contract_path_op(payload)),
            "native_contract_operation" => Some(native_contract_operation_op(payload)),
            "build_spec" => Some(build_spec_op(payload)),
            _ => None,
        }
    }

    fn swagger_html(spec_url: &str) -> String {
        let encoded = py_json_dumps(&Value::String(spec_url.to_owned()), false, true, false);
        format!(
            "<!doctype html>\n\
<html lang=\"en\">\n\
<head>\n\
  <meta charset=\"utf-8\">\n\
  <title>Tofu API · Swagger UI</title>\n\
  <link rel=\"stylesheet\" href=\"https://cdn.jsdelivr.net/npm/swagger-ui-dist@5/swagger-ui.css\">\n\
  <style>\n\
    body {{ margin: 0; background: #1e1e1e; }}\n\
    .topbar {{ display: none; }}\n\
  </style>\n\
</head>\n\
<body>\n\
  <div id=\"swagger-ui\"></div>\n\
  <script src=\"https://cdn.jsdelivr.net/npm/swagger-ui-dist@5/swagger-ui-bundle.js\"></script>\n\
  <script>\n\
    window.ui = SwaggerUIBundle({{\n\
      url: {encoded},\n\
      dom_id: '#swagger-ui',\n\
      deepLinking: true,\n\
      persistAuthorization: true,\n\
      displayRequestDuration: true,\n\
      filter: true,\n\
      tryItOutEnabled: true,\n\
      defaultModelsExpandDepth: 1,\n\
    }});\n\
  </script>\n\
</body>\n\
</html>"
        )
    }

    fn redoc_html(spec_url: &str) -> String {
        let encoded = py_json_dumps(&Value::String(spec_url.to_owned()), false, true, false);
        format!(
            "<!doctype html>\n\
<html lang=\"en\">\n\
<head>\n\
  <meta charset=\"utf-8\">\n\
  <title>Tofu API · ReDoc</title>\n\
  <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
  <style>body {{margin: 0;}}</style>\n\
</head>\n\
<body>\n\
  <redoc spec-url={encoded}></redoc>\n\
  <script src=\"https://cdn.jsdelivr.net/npm/redoc@2/bundles/redoc.standalone.js\"></script>\n\
</body>\n\
</html>"
        )
    }

    fn build_meta(payload: &Value) -> TailResult<Value> {
        if let Some(ext_val) = payload.get("extensions") {
            if !ext_val.is_null() {
                let ext = ext_val
                    .as_object()
                    .ok_or_else(|| TailError::value("OpenAPI extension keys must start with x-"))?;
                if ext.keys().any(|k| !k.starts_with("x-")) {
                    return Err(TailError::value(
                        "OpenAPI extension keys must start with x-",
                    ));
                }
            }
        }
        let rb = payload.get("request_body").cloned().unwrap_or(Value::Null);
        match &rb {
            Value::Null | Value::Bool(false) | Value::Object(_) => {}
            _ => {
                return Err(TailError::type_err(
                    "OpenAPI request_body must be a dict, False or None",
                ));
            }
        }
        let tags: Value = match payload.get("tags") {
            Some(Value::Array(arr)) => Value::Array(arr.clone()),
            _ => Value::Array(Vec::new()),
        };
        let parameters: Value = match payload.get("parameters") {
            Some(Value::Array(arr)) => Value::Array(arr.clone()),
            _ => Value::Array(Vec::new()),
        };
        let responses = payload.get("responses").cloned().unwrap_or(Value::Null);
        let mut meta = Map::new();
        meta.insert(
            "summary".into(),
            Value::String(get_str(payload, "summary").to_owned()),
        );
        meta.insert(
            "description".into(),
            Value::String(get_str(payload, "description").to_owned()),
        );
        meta.insert("tags".into(), tags);
        meta.insert(
            "scope".into(),
            Value::String(get_str(payload, "scope").to_owned()),
        );
        meta.insert("request_body".into(), rb);
        meta.insert("responses".into(), responses);
        meta.insert("parameters".into(), parameters);
        meta.insert(
            "deprecated".into(),
            Value::Bool(payload.get("deprecated").is_some_and(py_truthy)),
        );
        meta.insert(
            "public".into(),
            Value::Bool(payload.get("public").is_some_and(py_truthy)),
        );
        if let Some(ext) = opt_obj(payload, "extensions") {
            if !ext.is_empty() {
                meta.insert("extensions".into(), Value::Object(ext.clone()));
            }
        }
        Ok(Value::Object(meta))
    }

    pub fn flask_to_openapi_path(rule: &str) -> String {
        flask_var_re().replace_all(rule, "{$1}").into_owned()
    }

    pub fn path_parameters(rule: &str) -> Vec<Value> {
        flask_var_re()
            .captures_iter(rule)
            .map(|cap| {
                let name = cap.get(1).map_or("", |m| m.as_str());
                json!({
                    "name": name,
                    "in": "path",
                    "required": true,
                    "schema": {"type": "string"},
                })
            })
            .collect()
    }

    pub fn skip_rule(path: &str) -> bool {
        skip_patterns().iter().any(|re| re.is_match(path))
    }

    pub fn auto_tags(path: &str) -> Vec<String> {
        let (major, normalized) = if let Some(rest) = path.strip_prefix("/api/v4/") {
            ("v4", format!("/api/v1/{rest}"))
        } else {
            ("v1", path.to_owned())
        };
        let p = normalized.as_str();
        if p.starts_with("/api/v1/chat") {
            return vec!["chat".into()];
        }
        if p.starts_with("/api/v1/tasks") {
            return vec!["tasks".into()];
        }
        if p.starts_with("/api/v1/conversations") {
            return vec!["conversations".into()];
        }
        if p.starts_with("/api/v1/capabilities") {
            return vec!["capabilities".into()];
        }
        if p.starts_with("/api/v1/agents") {
            return vec!["agents".into()];
        }
        if p.starts_with("/api/v1/keys") {
            return vec!["keys".into()];
        }
        if p.starts_with("/api/v1/webhooks") {
            return vec!["webhooks".into()];
        }
        if p == "/v1/chat/completions" || p.starts_with("/v1/chat") {
            return vec!["compat:openai".into()];
        }
        if p.starts_with("/v1/messages") {
            return vec!["compat:anthropic".into()];
        }
        if p.starts_with("/v1/") {
            return vec!["compat:openai".into()];
        }
        if p.starts_with("/api/v1") {
            return vec![major.into()];
        }
        vec!["legacy".into()]
    }

    fn default_description() -> &'static str {
        "Tofu is a self-hosted AI assistant. This OpenAPI spec covers \
three surfaces:\n\n\
* `/api/v4/*` — Tofu-native API. Stable, versioned, fully \
expressive (tool streams, plan/critic verdicts, swarm, paper, \
translate, scheduler, memory, MCP, trading).\n\
* `/v1/chat/completions`, `/v1/models`, `/v1/embeddings` — \
OpenAI-compatible adapter. Use any OpenAI SDK by pointing \
`base_url` at this server.\n\
* `/v1/messages` — Anthropic Messages API adapter. Use the \
Anthropic SDK by pointing `base_url` at this server.\n\n\
Auth: `Authorization: Bearer tofu_live_…` for headless callers; \
the browser UI uses the same key through an HttpOnly cookie. See \
[`docs/contracts/HEADLESS_API.md`](/docs/contracts/HEADLESS_API.md) for the full guide."
    }

    fn default_responses() -> Value {
        json!({
            "200": {
                "description": "OK",
                "content": {
                    "application/json": {
                        "schema": {
                            "type": "object",
                            "properties": {"ok": {"type": "boolean"}}
                        }
                    }
                }
            },
            "400": {
                "description": "Bad Request",
                "content": {
                    "application/json": {
                        "schema": {"$ref": "#/components/schemas/ErrorEnvelope"}
                    }
                }
            },
            "401": {
                "description": "Unauthorized",
                "content": {
                    "application/json": {
                        "schema": {"$ref": "#/components/schemas/ErrorEnvelope"}
                    }
                }
            },
            "403": {
                "description": "Forbidden",
                "content": {
                    "application/json": {
                        "schema": {"$ref": "#/components/schemas/ErrorEnvelope"}
                    }
                }
            },
            "404": {
                "description": "Not Found",
                "content": {
                    "application/json": {
                        "schema": {"$ref": "#/components/schemas/ErrorEnvelope"}
                    }
                }
            },
            "429": {
                "description": "Too Many Requests",
                "headers": {
                    "Retry-After": {"schema": {"type": "integer"}},
                    "X-RateLimit-Remaining-Requests": {"schema": {"type": "integer"}}
                },
                "content": {
                    "application/json": {
                        "schema": {"$ref": "#/components/schemas/ErrorEnvelope"}
                    }
                }
            },
            "500": {
                "description": "Internal Server Error",
                "content": {
                    "application/json": {
                        "schema": {"$ref": "#/components/schemas/ErrorEnvelope"}
                    }
                }
            }
        })
    }

    fn media_responses(payload: &Value) -> TailResult<Value> {
        let media_types = opt_arr(payload, "media_types").unwrap_or(&[]);
        if media_types.is_empty() {
            return Err(TailError::value(
                "At least one success media type is required",
            ));
        }
        let conditional = get_bool(payload, "conditional", false);
        let mut content = Map::new();
        for mt_val in media_types {
            let media_type = mt_val
                .as_str()
                .ok_or_else(|| TailError::type_err("media type must be a string"))?;
            let schema = if media_type == "application/json" || media_type == "*/*" {
                json!({})
            } else if media_type.starts_with("text/") {
                json!({"type": "string"})
            } else {
                json!({"type": "string", "format": "binary"})
            };
            content.insert(media_type.to_owned(), json!({"schema": schema}));
        }
        let mut responses = match default_responses() {
            Value::Object(m) => m,
            _ => unreachable!(),
        };
        responses.insert(
            "200".into(),
            json!({"description": "OK", "content": Value::Object(content.clone())}),
        );
        if conditional {
            responses.insert(
                "206".into(),
                json!({"description": "Partial content", "content": Value::Object(content)}),
            );
            responses.insert("304".into(), json!({"description": "Not modified"}));
            responses.insert(
                "416".into(),
                json!({
                    "description": "Range not satisfiable",
                    "content": {
                        "application/json": {
                            "schema": {"$ref": "#/components/schemas/ErrorEnvelope"}
                        }
                    }
                }),
            );
        }
        Ok(Value::Object(responses))
    }

    fn build_components(
        typed_error_envelope: Value,
        tofu_config: Value,
        generated_components: Option<&Map<String, Value>>,
    ) -> Value {
        let mut result = json!({
            "securitySchemes": {
                "bearerAuth": {
                    "type": "http",
                    "scheme": "bearer",
                    "bearerFormat": "tofu_live_<32hex> | tofu_admin_<32hex>",
                    "description": "API key bearer token. Issued via `POST /api/v4/keys` (admin scope) or the Settings UI."
                }
            },
            "schemas": {
                "TypedErrorEnvelope": typed_error_envelope,
                "ErrorEnvelope": {
                    "type": "object",
                    "properties": {
                        "ok": {"type": "boolean", "enum": [false]},
                        "error": {
                            "anyOf": [
                                {"type": "string"},
                                {"$ref": "#/components/schemas/TypedErrorEnvelope"},
                                {
                                    "type": "object",
                                    "additionalProperties": true,
                                    "description": "Legacy structured error. New endpoints should emit TypedErrorEnvelope."
                                }
                            ]
                        },
                        "request_id": {"type": "string"}
                    },
                    "required": ["ok", "error"]
                },
                "ChatMessage": {
                    "type": "object",
                    "required": ["role", "content"],
                    "properties": {
                        "role": {"type": "string", "enum": ["system", "user", "assistant", "tool"]},
                        "content": {
                            "oneOf": [
                                {"type": "string"},
                                {"type": "array", "items": {"type": "object"}},
                                {"type": "null"}
                            ]
                        },
                        "name": {"type": "string"},
                        "tool_calls": {"type": "array", "items": {"type": "object"}},
                        "tool_call_id": {"type": "string"}
                    }
                },
                "ChatCompletionBaseRequest": {
                    "type": "object",
                    "required": ["messages"],
                    "properties": {
                        "messages": {"type": "array", "items": {"$ref": "#/components/schemas/ChatMessage"}},
                        "tools": {"type": "array", "items": {"type": "object"}},
                        "tool_choice": {"oneOf": [{"type": "string"}, {"type": "object"}]},
                        "temperature": {"type": "number"},
                        "max_tokens": {"type": "integer", "minimum": 1},
                        "top_p": {"type": "number"},
                        "stream": {"type": "boolean"},
                        "stop": {"oneOf": [{"type": "string"}, {"type": "array", "items": {"type": "string"}}]},
                        "seed": {"type": "integer"},
                        "response_format": {"type": "object"},
                        "user": {"type": "string"},
                        "config": {"$ref": "#/components/schemas/TofuConfig"},
                        "conversation_id": {"type": "string"},
                        "idempotency_key": {"type": "string"}
                    }
                },
                "NativeModelSelection": {
                    "oneOf": [
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["creator_id", "model_id"],
                            "properties": {
                                "creator_id": {"type": "string", "minLength": 1},
                                "model_id": {"type": "string", "minLength": 1}
                            }
                        },
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["provider_id", "offering_id"],
                            "properties": {
                                "provider_id": {"type": "string", "minLength": 1},
                                "offering_id": {"type": "string", "minLength": 1}
                            }
                        }
                    ]
                },
                "ChatCompletionRequest": {
                    "allOf": [
                        {"$ref": "#/components/schemas/ChatCompletionBaseRequest"},
                        {
                            "type": "object",
                            "required": ["model"],
                            "properties": {"model": {"type": "string"}}
                        }
                    ]
                },
                "NativeChatCompletionRequest": {
                    "allOf": [
                        {"$ref": "#/components/schemas/ChatCompletionBaseRequest"},
                        {
                            "type": "object",
                            "required": ["model"],
                            "properties": {
                                "model": {"$ref": "#/components/schemas/NativeModelSelection"},
                                "routing": {"type": "object"}
                            }
                        }
                    ]
                },
                "ChatCompletionResponse": {
                    "type": "object",
                    "properties": {
                        "id": {"type": "string"},
                        "object": {"type": "string", "enum": ["chat.completion"]},
                        "created": {"type": "integer"},
                        "model": {"type": "string"},
                        "provider_id": {
                            "type": "string",
                            "maxLength": 160,
                            "description": "Final dispatch provider identity; empty when unknown. Earlier attempts may use other routes."
                        },
                        "choices": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "index": {"type": "integer"},
                                    "message": {"$ref": "#/components/schemas/ChatMessage"},
                                    "finish_reason": {"type": "string"}
                                }
                            }
                        },
                        "usage": {
                            "type": "object",
                            "properties": {
                                "prompt_tokens": {"type": "integer"},
                                "completion_tokens": {"type": "integer"},
                                "total_tokens": {"type": "integer"}
                            }
                        },
                        "task_id": {
                            "type": "string",
                            "description": "Tofu-specific. Useful for follow-up polling/abort."
                        }
                    }
                },
                "TofuConfig": tofu_config,
                "TaskState": {
                    "type": "object",
                    "properties": {
                        "id": {"type": "string"},
                        "kind": {"type": "string"},
                        "readSource": {
                            "type": "string",
                            "enum": ["live", "durable"],
                            "description": "Authority used for this state read; durable is a committed owner-scoped row."
                        },
                        "streamState": {
                            "type": "string",
                            "description": "Native provider stream termination evidence, retained in committed task results."
                        },
                        "status": {
                            "type": "string",
                            "enum": ["pending", "running", "done", "error", "aborted", "interrupted"]
                        },
                        "created_at": {"type": "number"},
                        "finished_at": {"type": "number", "nullable": true},
                        "event_replay": {
                            "type": "object",
                            "description": "Retained event-window summary. Fetch event bodies from the cursor replay endpoint.",
                            "properties": {
                                "retained_count": {"type": "integer"},
                                "base_cursor": {"type": "integer"},
                                "next_cursor": {"type": "integer"}
                            }
                        },
                        "result": {},
                        "result_available": {
                            "type": "boolean",
                            "description": "Cold research-action records report whether the original result payload was retained."
                        },
                        "result_digest": {
                            "type": "string",
                            "nullable": true,
                            "pattern": "^[0-9a-f]{64}$"
                        },
                        "error": {
                            "oneOf": [
                                {"$ref": "#/components/schemas/TypedErrorEnvelope"},
                                {"type": "null"}
                            ]
                        },
                        "meta": {"type": "object", "additionalProperties": true}
                    }
                },
                "ApiKey": {
                    "type": "object",
                    "properties": {
                        "id": {"type": "string"},
                        "name": {"type": "string"},
                        "prefix": {"type": "string"},
                        "scopes": {"type": "array", "items": {"type": "string"}},
                        "rate_limit_rpm": {"type": "integer"},
                        "rate_limit_tpd": {"type": "integer"},
                        "created_at": {"type": "number"},
                        "last_used_at": {"type": "number", "nullable": true},
                        "expires_at": {"type": "number", "nullable": true},
                        "disabled": {"type": "boolean"}
                    }
                }
            }
        });
        if let (Some(gen), Some(res_obj)) = (generated_components, result.as_object_mut()) {
            for (kind, values) in gen {
                if let Some(val_obj) = values.as_object() {
                    let entry = res_obj
                        .entry(kind.clone())
                        .or_insert_with(|| Value::Object(Map::new()));
                    if let Some(target) = entry.as_object_mut() {
                        for (k, v) in val_obj {
                            target.insert(k.clone(), v.clone());
                        }
                    }
                }
            }
        }
        result
    }

    fn components_op(payload: &Value) -> TailResult<Value> {
        let typed = payload
            .get("typed_error_envelope")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let tofu_config = payload
            .get("tofu_config")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let gen = opt_obj(payload, "generated_components");
        Ok(build_components(typed, tofu_config, gen))
    }

    fn unescape_pointer(token: &str) -> String {
        token.replace("~1", "/").replace("~0", "~")
    }

    fn escape_pointer(value: &str) -> String {
        value.replace('~', "~0").replace('/', "~1")
    }

    fn inline_schema_definition(authority: &Value, name: &str) -> TailResult<Value> {
        fn inline(value: &Value, authority: &Value, active: &HashSet<String>) -> TailResult<Value> {
            match value {
                Value::Object(map) => {
                    if let Some(ref_val) = map.get("$ref") {
                        let Some(reference) = ref_val.as_str() else {
                            return Err(TailError::value(format!(
                                "Schema reference must stay local: {}",
                                py_repr(ref_val)
                            )));
                        };
                        if !reference.starts_with("#/$defs/") {
                            return Err(TailError::value(format!(
                                "Schema reference must stay local: {}",
                                py_repr(ref_val)
                            )));
                        }
                        if active.contains(reference) {
                            return Err(TailError::value(format!(
                                "Recursive schema reference cannot be inlined: {reference}"
                            )));
                        }
                        let mut target = authority;
                        for raw_key in reference[2..].split('/') {
                            let key = unescape_pointer(raw_key);
                            target = target
                                .as_object()
                                .and_then(|obj| obj.get(&key))
                                .ok_or_else(|| TailError::key(key))?;
                        }
                        let mut next_active = active.clone();
                        next_active.insert(reference.to_owned());
                        return inline(target, authority, &next_active);
                    }
                    let mut out = Map::with_capacity(map.len());
                    for (k, child) in map {
                        out.insert(k.clone(), inline(child, authority, active)?);
                    }
                    Ok(Value::Object(out))
                }
                Value::Array(items) => {
                    let mut out = Vec::with_capacity(items.len());
                    for child in items {
                        out.push(inline(child, authority, active)?);
                    }
                    Ok(Value::Array(out))
                }
                other => Ok(other.clone()),
            }
        }

        let defs = authority
            .as_object()
            .and_then(|obj| obj.get("$defs"))
            .and_then(Value::as_object)
            .ok_or_else(|| TailError::key("$defs"))?;
        let root = defs
            .get(name)
            .ok_or_else(|| TailError::key(name.to_owned()))?;
        inline(root, authority, &HashSet::new())
    }

    fn inline_schema_definition_op(payload: &Value) -> TailResult<Value> {
        let authority = payload
            .get("authority")
            .ok_or_else(|| TailError::value("missing authority"))?;
        let name = opt_str(payload, "name").ok_or_else(|| TailError::value("missing name"))?;
        inline_schema_definition(authority, name)
    }

    fn schema_definition(authority: &Value, name: &str) -> TailResult<Value> {
        fn collect(
            value: &Value,
            definitions: &Map<String, Value>,
            retained: &mut Map<String, Value>,
        ) -> TailResult<()> {
            match value {
                Value::Object(map) => {
                    if let Some(reference) = map.get("$ref").and_then(Value::as_str) {
                        if let Some(rest) = reference.strip_prefix("#/$defs/") {
                            let raw_target = rest.split('/').next().unwrap_or("");
                            let target = unescape_pointer(raw_target);
                            if !retained.contains_key(&target) {
                                let def = definitions
                                    .get(&target)
                                    .ok_or_else(|| TailError::key(target.clone()))?
                                    .clone();
                                retained.insert(target.clone(), def.clone());
                                collect(&def, definitions, retained)?;
                            }
                        }
                    }
                    for child in map.values() {
                        collect(child, definitions, retained)?;
                    }
                }
                Value::Array(items) => {
                    for child in items {
                        collect(child, definitions, retained)?;
                    }
                }
                _ => {}
            }
            Ok(())
        }

        let empty = Map::new();
        let definitions = authority
            .as_object()
            .and_then(|obj| obj.get("$defs"))
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let mut result = definitions
            .get(name)
            .ok_or_else(|| TailError::key(name.to_owned()))?
            .clone();
        let mut retained = Map::new();
        collect(&result, definitions, &mut retained)?;
        if !retained.is_empty() {
            if let Some(obj) = result.as_object_mut() {
                obj.insert("$defs".into(), Value::Object(retained));
            }
        }
        Ok(result)
    }

    fn schema_definition_op(payload: &Value) -> TailResult<Value> {
        let authority = payload
            .get("authority")
            .ok_or_else(|| TailError::value("missing authority"))?;
        let name = opt_str(payload, "name").ok_or_else(|| TailError::value("missing name"))?;
        schema_definition(authority, name)
    }

    fn rebase_inline_schema_refs(operation: &Value, path: &str, method: &str) -> Value {
        fn rebase(value: &Value, root: &str) -> Value {
            match value {
                Value::Object(map) => {
                    if map.contains_key("$id") {
                        return Value::Object(map.clone());
                    }
                    let mut out = Map::with_capacity(map.len());
                    for (k, child) in map {
                        let replaced = if k == "$ref" {
                            if let Some(s) = child.as_str() {
                                if let Some(rest) = s.strip_prefix("#/$defs/") {
                                    Value::String(format!("{root}/$defs/{rest}"))
                                } else {
                                    rebase(child, root)
                                }
                            } else {
                                rebase(child, root)
                            }
                        } else {
                            rebase(child, root)
                        };
                        out.insert(k.clone(), replaced);
                    }
                    Value::Object(out)
                }
                Value::Array(items) => {
                    Value::Array(items.iter().map(|c| rebase(c, root)).collect())
                }
                other => other.clone(),
            }
        }

        fn visit(value: &Value, location: &str) -> Value {
            match value {
                Value::Object(map) => {
                    if map.contains_key("$defs") {
                        return rebase(value, location);
                    }
                    let mut out = Map::with_capacity(map.len());
                    for (k, child) in map {
                        let next = format!("{location}/{}", escape_pointer(k));
                        out.insert(k.clone(), visit(child, &next));
                    }
                    Value::Object(out)
                }
                Value::Array(items) => Value::Array(
                    items
                        .iter()
                        .enumerate()
                        .map(|(idx, child)| visit(child, &format!("{location}/{idx}")))
                        .collect(),
                ),
                other => other.clone(),
            }
        }

        let start = format!("#/paths/{}/{method}", escape_pointer(path));
        visit(operation, &start)
    }

    fn rebase_inline_schema_refs_op(payload: &Value) -> TailResult<Value> {
        let operation = payload
            .get("operation")
            .ok_or_else(|| TailError::value("missing operation"))?;
        let path = get_str(payload, "path");
        let method = get_str(payload, "method");
        Ok(rebase_inline_schema_refs(operation, path, method))
    }

    fn success_envelope(data: &Value, request_id: &str, server_time_ms: i64) -> Value {
        let body = match data {
            Value::Object(m) => {
                let mut copy = m.clone();
                if copy.get("ok") == Some(&Value::Bool(true)) {
                    copy.shift_remove("ok");
                }
                Value::Object(copy)
            }
            other => other.clone(),
        };
        json!({
            "data": body,
            "meta": {
                "requestId": request_id,
                "serverTimeMs": server_time_ms,
            }
        })
    }

    fn domain_schema(schema: &Value, components: &Value) -> Value {
        if schema.is_boolean() {
            return schema.clone();
        }
        let Some(orig_map) = schema.as_object() else {
            return schema.clone();
        };
        let mut result = Value::Object(orig_map.clone());
        let prefix = "#/components/schemas/";
        if let Some(reference) = orig_map.get("$ref").and_then(Value::as_str) {
            if let Some(schema_name) = reference.strip_prefix(prefix) {
                if let Some(target) = components
                    .get("schemas")
                    .and_then(Value::as_object)
                    .and_then(|s| s.get(schema_name))
                {
                    let mut siblings = Map::new();
                    for (k, v) in orig_map {
                        if k != "$ref" {
                            siblings.insert(k.clone(), v.clone());
                        }
                    }
                    result = if siblings.is_empty() {
                        target.clone()
                    } else {
                        json!({"allOf": [target.clone(), Value::Object(siblings)]})
                    };
                }
            }
        }
        if let Some(res_obj) = result.as_object_mut() {
            for key in ["oneOf", "anyOf", "allOf"] {
                if let Some(Value::Array(items)) = res_obj.get(key) {
                    let projected: Vec<Value> = items
                        .iter()
                        .map(|child| domain_schema(child, components))
                        .collect();
                    res_obj.insert(key.into(), Value::Array(projected));
                }
            }
            let ok_action = res_obj
                .get("properties")
                .and_then(Value::as_object)
                .and_then(|props| props.get("ok"))
                .and_then(Value::as_object)
                .map(|flag| {
                    let enums = flag.get("enum").and_then(Value::as_array);
                    let true_only = flag.get("const") == Some(&Value::Bool(true))
                        || enums.is_some_and(|e| e.len() == 1 && e[0] == Value::Bool(true));
                    let can_be_false = flag.get("const") == Some(&Value::Bool(false))
                        || enums.is_some_and(|e| e.iter().any(|v| v == &Value::Bool(false)));
                    let boolean = flag.get("type") == Some(&Value::String("boolean".into()));
                    let false_only = flag.get("const") == Some(&Value::Bool(false))
                        || enums.is_some_and(|e| e.len() == 1 && e[0] == Value::Bool(false));
                    (boolean, true_only, can_be_false, false_only)
                });
            if let Some((boolean, true_only, can_be_false, false_only)) = ok_action {
                if !boolean && !true_only && !can_be_false {
                    return result;
                }
                if let Some(props) = res_obj.get_mut("properties").and_then(Value::as_object_mut) {
                    if can_be_false || (boolean && !true_only) {
                        props.insert("ok".into(), json!({"type": "boolean", "const": false}));
                    } else {
                        props.shift_remove("ok");
                    }
                }
                if !false_only {
                    if let Some(req) = res_obj.get("required").and_then(Value::as_array) {
                        if req.iter().any(|v| v.as_str() == Some("ok")) {
                            let filtered: Vec<Value> = req
                                .iter()
                                .filter(|v| v.as_str() != Some("ok"))
                                .cloned()
                                .collect();
                            res_obj.insert("required".into(), Value::Array(filtered));
                        }
                    }
                }
            }
        }
        result
    }

    fn parse_status_code(status: &str) -> Option<i64> {
        if !status.is_empty() && status.chars().all(|c| c.is_ascii_digit()) {
            status.parse::<i64>().ok()
        } else {
            None
        }
    }

    fn project_v4_responses(
        responses: &Value,
        components: &Value,
        success_envelope_flag: bool,
        template: &Value,
    ) -> Value {
        let mut result = responses.clone();
        let Some(resp_map) = result.as_object_mut() else {
            return result;
        };
        for (status, response) in resp_map.iter_mut() {
            let Some(response_obj) = response.as_object_mut() else {
                continue;
            };
            let code = parse_status_code(status);
            if status == "default" || code.is_some_and(|c| c >= 400) {
                let has_json = response_obj
                    .get("content")
                    .and_then(Value::as_object)
                    .is_some_and(|c| c.contains_key("application/json"));
                if has_json {
                    let old_content = response_obj
                        .get("content")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    let mut new_content = Map::new();
                    for (kind, media) in old_content {
                        if kind != "application/json" {
                            new_content.insert(kind, media);
                        }
                    }
                    new_content.insert(
                        "application/problem+json".into(),
                        json!({"schema": {"$ref": "#/components/schemas/Problem"}}),
                    );
                    response_obj.insert("content".into(), Value::Object(new_content));
                }
            } else if success_envelope_flag
                && code.is_some_and(|c| (200..300).contains(&c) && c != 204 && c != 205)
            {
                if let Some(media) = response_obj
                    .get_mut("content")
                    .and_then(Value::as_object_mut)
                    .and_then(|c| c.get_mut("application/json"))
                    .and_then(Value::as_object_mut)
                {
                    let mut schema = template.clone();
                    let existing_schema = media.get("schema").cloned().unwrap_or_else(|| json!({}));
                    let projected_data = domain_schema(&existing_schema, components);
                    if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut)
                    {
                        props.insert("data".into(), projected_data);
                    }
                    media.insert("schema".into(), schema);
                    if let Some(ex) = media.get("example").cloned() {
                        media.insert("example".into(), success_envelope(&ex, "example", 0));
                    }
                    if let Some(examples) = media.get_mut("examples").and_then(Value::as_object_mut)
                    {
                        for ex_item in examples.values_mut() {
                            if let Some(ex_obj) = ex_item.as_object_mut() {
                                if let Some(val) = ex_obj.get("value").cloned() {
                                    ex_obj.insert(
                                        "value".into(),
                                        success_envelope(&val, "example", 0),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        result
    }

    fn project_v4_responses_op(payload: &Value) -> TailResult<Value> {
        let responses = payload
            .get("responses")
            .ok_or_else(|| TailError::value("missing responses"))?;
        let components = payload
            .get("components")
            .ok_or_else(|| TailError::value("missing components"))?;
        let success_envelope_flag = get_bool(payload, "success_envelope", false);
        let template = payload
            .get("template")
            .ok_or_else(|| TailError::value("missing template"))?;
        Ok(project_v4_responses(
            responses,
            components,
            success_envelope_flag,
            template,
        ))
    }

    fn namespace_conversation_sync(value: &Value) -> Value {
        match value {
            Value::Object(map) => {
                let mut out = Map::with_capacity(map.len());
                for (key, child) in map {
                    if key == "$ref" {
                        if let Some(s) = child.as_str() {
                            let mut rewritten = s.to_owned();
                            for kind in ["schemas", "parameters"] {
                                let prefix = format!("#/components/{kind}/");
                                if let Some(rest) = rewritten.strip_prefix(&prefix) {
                                    rewritten = format!("{prefix}ConversationSyncV3_{rest}");
                                    break;
                                }
                            }
                            out.insert(key.clone(), Value::String(rewritten));
                            continue;
                        }
                    }
                    out.insert(key.clone(), namespace_conversation_sync(child));
                }
                Value::Object(out)
            }
            Value::Array(items) => {
                Value::Array(items.iter().map(namespace_conversation_sync).collect())
            }
            other => other.clone(),
        }
    }

    fn native_contract_components(
        contract_id: &str,
        schemas: Option<&Map<String, Value>>,
        parameters: Option<&Map<String, Value>>,
    ) -> Value {
        if contract_id != CONVERSATION_SYNC_V3 {
            return json!({});
        }
        let mut out_schemas = Map::new();
        if let Some(s) = schemas {
            for (name, schema) in s {
                out_schemas.insert(
                    format!("ConversationSyncV3_{name}"),
                    namespace_conversation_sync(schema),
                );
            }
        }
        let mut out_params = Map::new();
        if let Some(p) = parameters {
            for (name, param) in p {
                out_params.insert(
                    format!("ConversationSyncV3_{name}"),
                    namespace_conversation_sync(param),
                );
            }
        }
        json!({
            "schemas": Value::Object(out_schemas),
            "parameters": Value::Object(out_params),
        })
    }

    fn native_contract_components_op(payload: &Value) -> TailResult<Value> {
        let contract_id = get_str(payload, "contract_id");
        Ok(native_contract_components(
            contract_id,
            opt_obj(payload, "schemas"),
            opt_obj(payload, "parameters"),
        ))
    }

    fn native_contract_path(
        contract_id: &str,
        path: &str,
        candidates: &[String],
    ) -> TailResult<String> {
        if contract_id != CONVERSATION_SYNC_V3 {
            return Ok(path.to_owned());
        }
        let shape = brace_var_re().replace_all(path, "{}");
        let matches: Vec<&String> = candidates
            .iter()
            .filter(|cand| brace_var_re().replace_all(cand.as_str(), "{}") == shape)
            .collect();
        if matches.len() != 1 {
            return Err(TailError::value(format!(
                "Native route has no unique generated contract path: {path}"
            )));
        }
        Ok(matches[0].clone())
    }

    fn native_contract_path_op(payload: &Value) -> TailResult<Value> {
        let contract_id = get_str(payload, "contract_id");
        let path = get_str(payload, "path");
        let candidates: Vec<String> = opt_arr(payload, "candidates")
            .unwrap_or(&[])
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        Ok(Value::String(native_contract_path(
            contract_id,
            path,
            &candidates,
        )?))
    }

    fn native_contract_operation_op(payload: &Value) -> TailResult<Value> {
        let contract_id = get_str(payload, "contract_id");
        if contract_id != CONVERSATION_SYNC_V3 {
            return Ok(Value::Null);
        }
        match payload.get("operation") {
            Some(v) if !v.is_null() => Ok(namespace_conversation_sync(v)),
            _ => Ok(Value::Null),
        }
    }

    fn build_spec_op(payload: &Value) -> TailResult<Value> {
        let title = opt_str(payload, "title").unwrap_or("Tofu API");
        let version = match opt_str(payload, "version") {
            Some(v) if !v.is_empty() => v,
            _ => "4.0.0",
        };
        let description = match opt_str(payload, "description") {
            Some(d) if !d.is_empty() => d.to_owned(),
            _ => default_description().to_owned(),
        };
        let typed_error_envelope = payload
            .get("typed_error_envelope")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let tofu_config = payload
            .get("tofu_config")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let generated_doc = opt_obj(payload, "generated_document");
        let gen_components = generated_doc
            .and_then(|d| d.get("components"))
            .and_then(Value::as_object);
        let api_success_template = gen_components
            .and_then(|c| c.get("schemas"))
            .and_then(Value::as_object)
            .and_then(|s| s.get("ApiSuccessResponse"))
            .cloned()
            .unwrap_or_else(|| json!({}));

        let mut components = build_components(typed_error_envelope, tofu_config, gen_components);

        let conv_sync = opt_obj(payload, "conversation_sync_contract");
        let cs_schemas = conv_sync
            .and_then(|c| c.get("schemas"))
            .and_then(Value::as_object);
        let cs_parameters = conv_sync
            .and_then(|c| c.get("parameters"))
            .and_then(Value::as_object);
        let cs_paths_obj = conv_sync
            .and_then(|c| c.get("paths"))
            .and_then(Value::as_object);
        let cs_path_candidates: Vec<String> = cs_paths_obj
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();

        let mut native_contracts: HashSet<String> = HashSet::new();
        let mut paths = Map::new();

        for route in opt_arr(payload, "routes").unwrap_or(&[]) {
            let rule_str = get_str(route, "rule");
            let endpoint = get_str(route, "endpoint");
            let mut path = flask_to_openapi_path(rule_str);
            if skip_rule(&path) {
                continue;
            }
            let meta = opt_obj(route, "meta");
            let native_contract_id = opt_str(route, "native_contract_id");
            if let Some(cid) = native_contract_id {
                path = native_contract_path(cid, &path, &cs_path_candidates)?;
            }
            let path_params = path_parameters(rule_str);
            let mut methods: Vec<String> = opt_arr(route, "methods")
                .unwrap_or(&[])
                .iter()
                .filter_map(|v| v.as_str())
                .filter(|m| *m != "HEAD" && *m != "OPTIONS")
                .map(str::to_owned)
                .collect();
            methods.sort();
            methods.dedup();
            if methods.is_empty() {
                continue;
            }
            let required_scopes = opt_arr(route, "required_scopes");
            let raw_success = get_bool(route, "raw_success", false);
            let v4_envelope = get_bool(route, "v4_envelope", false);
            let websocket = get_bool(route, "websocket", false);

            let path_item = paths
                .entry(path.clone())
                .or_insert_with(|| Value::Object(Map::new()));
            let Some(path_item_map) = path_item.as_object_mut() else {
                continue;
            };

            for method in methods {
                let method_lower = method.to_lowercase();
                let op_id = format!("{}_{}", endpoint.replace('.', "_"), method_lower);
                let tags = match meta.and_then(|m| m.get("tags")) {
                    Some(v) if py_truthy(v) => v.clone(),
                    _ => json!(auto_tags(&path)),
                };
                let summary = match meta.and_then(|m| m.get("summary")).and_then(Value::as_str) {
                    Some(s) if !s.is_empty() => s.to_owned(),
                    _ => endpoint.to_owned(),
                };
                let op_desc = meta
                    .and_then(|m| m.get("description"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let mut params = path_params.clone();
                if let Some(extra_params) = meta
                    .and_then(|m| m.get("parameters"))
                    .and_then(Value::as_array)
                {
                    params.extend(extra_params.iter().cloned());
                }
                let responses = match meta.and_then(|m| m.get("responses")) {
                    Some(v) if py_truthy(v) => v.clone(),
                    _ => default_responses(),
                };

                let mut op = Map::new();
                op.insert("operationId".into(), Value::String(op_id));
                op.insert("tags".into(), tags);
                op.insert("summary".into(), Value::String(summary));
                op.insert("description".into(), Value::String(op_desc));
                op.insert("parameters".into(), Value::Array(params));
                op.insert("responses".into(), responses);

                if meta
                    .and_then(|m| m.get("deprecated"))
                    .is_some_and(py_truthy)
                {
                    op.insert("deprecated".into(), Value::Bool(true));
                }
                if let Some(exts) = meta
                    .and_then(|m| m.get("extensions"))
                    .and_then(Value::as_object)
                {
                    for (k, v) in exts {
                        op.insert(k.clone(), v.clone());
                    }
                }
                let rb = meta.and_then(|m| m.get("request_body"));
                if rb == Some(&Value::Bool(false)) {
                    // Explicit bodyless write.
                } else if let Some(rb_val) = rb.filter(|v| py_truthy(v)) {
                    op.insert("requestBody".into(), rb_val.clone());
                } else if matches!(method.as_str(), "POST" | "PUT" | "PATCH") {
                    op.insert(
                        "requestBody".into(),
                        json!({
                            "required": false,
                            "content": {
                                "application/json": {
                                    "schema": {
                                        "type": "object",
                                        "additionalProperties": true
                                    }
                                }
                            }
                        }),
                    );
                }

                let security = if let Some(scopes) = required_scopes.filter(|s| !s.is_empty()) {
                    json!([{"bearerAuth": Value::Array(scopes.to_vec())}])
                } else if !meta.and_then(|m| m.get("public")).is_some_and(py_truthy) {
                    let scope = meta
                        .and_then(|m| m.get("scope"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !scope.is_empty() {
                        json!([{"bearerAuth": [scope]}])
                    } else {
                        json!([{"bearerAuth": []}])
                    }
                } else {
                    json!([])
                };
                op.insert("security".into(), security);

                if let Some(cid) = native_contract_id {
                    if !native_contracts.contains(cid) {
                        let nc_comps = native_contract_components(cid, cs_schemas, cs_parameters);
                        if let (Some(nc_obj), Some(comp_obj)) =
                            (nc_comps.as_object(), components.as_object_mut())
                        {
                            for (kind, values) in nc_obj {
                                if let Some(val_obj) = values.as_object() {
                                    let entry = comp_obj
                                        .entry(kind.clone())
                                        .or_insert_with(|| Value::Object(Map::new()));
                                    if let Some(target) = entry.as_object_mut() {
                                        for (k, v) in val_obj {
                                            target.insert(k.clone(), v.clone());
                                        }
                                    }
                                }
                            }
                        }
                        native_contracts.insert(cid.to_owned());
                    }
                    if cid == CONVERSATION_SYNC_V3 {
                        if let Some(generated_op) = cs_paths_obj
                            .and_then(|p| p.get(&path))
                            .and_then(Value::as_object)
                            .and_then(|item| item.get(&method_lower))
                        {
                            let saved_security = op.get("security").cloned().unwrap_or(json!([]));
                            let namespaced = namespace_conversation_sync(generated_op);
                            if let Value::Object(mut gen_map) = namespaced {
                                gen_map
                                    .entry("security".to_owned())
                                    .or_insert(saved_security);
                                op = gen_map;
                            }
                        }
                    }
                    op.insert(
                        "x-tofu-http-response-contract".into(),
                        Value::String(cid.to_owned()),
                    );
                } else if path.starts_with("/api/v4/") {
                    let enveloped = v4_envelope && !raw_success;
                    if raw_success {
                        op.insert("x-tofu-raw-success-response".into(), Value::Bool(true));
                    }
                    let current_resp = op.get("responses").cloned().unwrap_or_else(|| json!({}));
                    let projected = project_v4_responses(
                        &current_resp,
                        &components,
                        enveloped,
                        &api_success_template,
                    );
                    op.insert("responses".into(), projected);
                    if enveloped {
                        op.insert(
                            "x-tofu-http-response-contract".into(),
                            Value::String("tofu.api/v4".into()),
                        );
                    }
                }

                if websocket {
                    op.insert("x-tofu-transport".into(), Value::String("websocket".into()));
                    let mut ws_resps = Map::new();
                    ws_resps.insert("101".into(), json!({"description": "WebSocket upgrade"}));
                    if let Some(existing) = op.get("responses").and_then(Value::as_object) {
                        for (status, resp) in existing {
                            if parse_status_code(status).is_some_and(|c| c >= 400) {
                                ws_resps.insert(status.clone(), resp.clone());
                            }
                        }
                    }
                    op.insert("responses".into(), Value::Object(ws_resps));
                }

                let rebased = rebase_inline_schema_refs(&Value::Object(op), &path, &method_lower);
                path_item_map.insert(method_lower, rebased);
            }
        }

        if let Some(gen_paths) = generated_doc
            .and_then(|d| d.get("paths"))
            .and_then(Value::as_object)
        {
            for (path, item) in gen_paths {
                if let (Some(target_item), Some(src_item)) = (
                    paths.get_mut(path).and_then(Value::as_object_mut),
                    item.as_object(),
                ) {
                    for (method, operation) in src_item {
                        if target_item.contains_key(method) {
                            target_item.insert(method.clone(), operation.clone());
                        }
                    }
                }
            }
        }

        Ok(json!({
            "openapi": "3.1.0",
            "info": {
                "title": title,
                "version": version,
                "description": description,
            },
            "servers": [{"url": "/", "description": "Same-origin"}],
            "security": [{"bearerAuth": []}],
            "paths": Value::Object(paths),
            "components": components,
            "tags": [
                {"name": "chat", "description": "Chat completions (native + OpenAI/Anthropic compat)"},
                {"name": "tasks", "description": "Long-running task lifecycle"},
                {"name": "conversations", "description": "Conversation CRUD + branches"},
                {"name": "capabilities", "description": "Self-describing model/tool registry"},
                {"name": "agents", "description": "Higher-level agents (paper/translate/swarm/etc.)"},
                {"name": "keys", "description": "API key administration"},
                {"name": "webhooks", "description": "Outbound event delivery"},
                {"name": "compat:openai", "description": "OpenAI-compatible adapter"},
                {"name": "compat:anthropic", "description": "Anthropic-compatible adapter"},
            ],
        }))
    }
}

// ============================================================================
// 2. lib/log_clean/*
// ============================================================================
mod log_clean {
    use std::collections::{BTreeSet, HashMap, HashSet};
    use std::sync::OnceLock;

    use regex::{Captures, Regex};
    use serde_json::{json, Value};

    use crate::error::TailResult;
    use crate::pycompat::{get_str, opt_arr, py_round_i64, py_strip};

    const LOG_PREFIX_SPECS: &[(&str, &str)] = &[
        (
            r"^\([\w_]+ pid=\d+\)\s+(?:ERROR|WARNING|INFO|DEBUG)\s+\d{2}-\d{2}\s+\d{2}:\d{2}:\d{2}\s+\[[^\]]+\]\s*",
            "Worker日志前缀",
        ),
        (r"^\([\w_]+ pid=\d+\) ?", "Worker前缀"),
        (
            r"^(?:ERROR|WARNING|INFO|DEBUG)\s+\d{4}-\d{2}-\d{2}\s+\d{2}:\d{2}:\d{2}[.,]\d+\s+[\w.]+\s*",
            "Python日志前缀",
        ),
        (
            r"^\[\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}[.,]?\d*\]\s*(?:ERROR|WARNING|INFO|DEBUG|CRITICAL)?\s*",
            "时间戳前缀",
        ),
        (
            r"^\d{4}-\d{2}-\d{2}\s+\d{2}:\d{2}:\d{2}[.,]\d+\s+-\s+[\w.]+\s+-\s+\w+\s+-\s*",
            "日志前缀",
        ),
        (
            r"^[IWEF]\d{4}\s+\d{2}:\d{2}:\d{2}\.\d+\s+\S+\]\s*",
            "Go日志前缀",
        ),
        (r"^\[Task\s+[0-9a-f]+\]\s*", "Task ID前缀"),
        (
            r"^\d{1,3}(?:\.\d{1,3}){3}\s+-\s+\S+\s+\[.*?\]\s*",
            "HTTP日志前缀",
        ),
        (
            r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z?\s+",
            "ISO时间戳前缀",
        ),
        (
            r"^[A-Z][a-z]{2}\s+\d{1,2}\s+\d{2}:\d{2}:\d{2}\s+\S+\s+\S+(?:\[\d+\])?:\s*",
            "syslog前缀",
        ),
    ];

    const NOISE_LINE_SPECS: &[(&str, &str)] = &[(
        r#"^\d{1,3}(?:\.\d{1,3}){3}\s+-\s+\S+\s+\[.*?\]\s+"[A-Z]+\s+\S+\s+HTTP/[\d.]+"\s+[23]\d{2}\s+[\d-]+\s*$"#,
        "HTTP成功请求",
    )];

    const POINTER_LINE_SPEC: &str = r"^\s*[\^~]+\s*$";
    const LONG_PATH_SPEC: &str = r"(?:/[\w._-]+){4,}/([\w._-]+/[\w._-]+(?:\.[\w]+)?)";
    const TQDM_BAR_SPEC: &str = r"(\d+)%\|[^|]*\|\s*[\d.]+[kKMGT]?\s*/\s*[\d.]+[kKMGT]?";
    const TQDM_RATE_TAIL_SPEC: &str = r"/(?:s|it)\]\s*$";
    const HEX_ADDR_SPEC: &str = r"0x[0-9a-fA-F]+";
    const UUID_SPEC: &str = r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}";
    const IP_SPEC: &str = r"\d{1,3}(?:\.\d{1,3}){3}(?::\d+)?";
    const DEVICE_ID_SPEC: &str = r"\b(?:cuda|gpu|device|worker|rank)\s*[:_]?\s*\d+";
    const LONG_DIGIT_SPEC: &str = r"\b\d{6,}\b";
    const WORKER_TAG_SPEC: &str = r"^\([\w_]+ pid=\d+\)";

    const DEVICE_ID_PATTERN_SPECS: &[(&str, bool)] = &[
        (r"\bcuda:(\d+)", false),
        (r"\bWorker\s*(\d+)", true),
        (r"\bGPU\s*[:_]?\s*(\d+)", true),
        (r"\brank\s*[:_]?\s*(\d+)", true),
        (r"\bdevice\s*[:_]?\s*(\d+)", true),
    ];

    struct CompiledPatterns {
        log_prefixes: Vec<(Regex, &'static str)>,
        noise_lines: Vec<(Regex, &'static str)>,
        pointer_line: Regex,
        long_path: Regex,
        tqdm_bar: Regex,
        tqdm_rate_tail: Regex,
        hex_addr: Regex,
        uuid: Regex,
        ip: Regex,
        device_id: Regex,
        long_digit: Regex,
        device_id_patterns: Vec<Regex>,
        worker_tag: Regex,
    }

    fn patterns() -> &'static CompiledPatterns {
        static PATS: OnceLock<CompiledPatterns> = OnceLock::new();
        PATS.get_or_init(|| CompiledPatterns {
            log_prefixes: LOG_PREFIX_SPECS
                .iter()
                .map(|(pat, label)| (Regex::new(pat).expect("prefix regex"), *label))
                .collect(),
            noise_lines: NOISE_LINE_SPECS
                .iter()
                .map(|(pat, label)| (Regex::new(pat).expect("noise regex"), *label))
                .collect(),
            pointer_line: Regex::new(POINTER_LINE_SPEC).expect("pointer regex"),
            long_path: Regex::new(LONG_PATH_SPEC).expect("long_path regex"),
            tqdm_bar: Regex::new(TQDM_BAR_SPEC).expect("tqdm_bar regex"),
            tqdm_rate_tail: Regex::new(TQDM_RATE_TAIL_SPEC).expect("tqdm_rate_tail regex"),
            hex_addr: Regex::new(HEX_ADDR_SPEC).expect("hex_addr regex"),
            uuid: Regex::new(&format!("(?i){UUID_SPEC}")).expect("uuid regex"),
            ip: Regex::new(IP_SPEC).expect("ip regex"),
            device_id: Regex::new(&format!("(?i){DEVICE_ID_SPEC}")).expect("device_id regex"),
            long_digit: Regex::new(LONG_DIGIT_SPEC).expect("long_digit regex"),
            device_id_patterns: DEVICE_ID_PATTERN_SPECS
                .iter()
                .map(|(pat, icase)| {
                    if *icase {
                        Regex::new(&format!("(?i){pat}")).expect("device pattern")
                    } else {
                        Regex::new(pat).expect("device pattern")
                    }
                })
                .collect(),
            worker_tag: Regex::new(WORKER_TAG_SPEC).expect("worker_tag regex"),
        })
    }

    pub fn dispatch(op: &str, payload: &Value) -> Option<TailResult<Value>> {
        match op {
            "pattern_specs" => Some(Ok(pattern_specs())),
            "shorten_paths" => Some(Ok(Value::String(shorten_paths(get_str(payload, "line"))))),
            "is_tqdm_line" => Some(Ok(Value::Bool(is_tqdm_line(get_str(payload, "line"))))),
            "extract_tqdm_pct" => Some(Ok(json!(extract_tqdm_pct(get_str(payload, "line"))))),
            "extract_device_ids" => {
                let lines = lines_from_payload(payload);
                Some(Ok(json!(extract_device_ids(&lines))))
            }
            "format_device_range" => {
                let ids: Vec<i64> = opt_arr(payload, "ids")
                    .unwrap_or(&[])
                    .iter()
                    .filter_map(Value::as_i64)
                    .collect();
                Some(Ok(Value::String(format_device_range(&ids))))
            }
            "describe_numbered_variants" => {
                let ids: Vec<i64> = opt_arr(payload, "ids")
                    .unwrap_or(&[])
                    .iter()
                    .filter_map(Value::as_i64)
                    .collect();
                Some(Ok(Value::String(describe_numbered_variants(&ids))))
            }
            "fingerprint" => Some(Ok(Value::String(fingerprint(get_str(payload, "line"))))),
            "deduplicate_worker_blocks" => {
                let lines = lines_from_payload(payload);
                let (out, deduped, count) = deduplicate_worker_blocks(&lines);
                Some(Ok(json!({
                    "lines": out,
                    "deduped": deduped,
                    "worker_count": count,
                })))
            }
            "collapse_progress_bars" => {
                let lines = lines_from_payload(payload);
                let (out, collapsed) = collapse_progress_bars(&lines);
                Some(Ok(json!({"lines": out, "collapsed": collapsed})))
            }
            "collapse_similar_lines" => {
                let lines = lines_from_payload(payload);
                let (out, collapsed) = collapse_similar_lines(&lines);
                Some(Ok(json!({"lines": out, "collapsed": collapsed})))
            }
            "collapse_blank_lines" => {
                let lines = lines_from_payload(payload);
                Some(Ok(json!(collapse_blank_lines(&lines))))
            }
            "detect_log_noise" => Some(Ok(detect_log_noise_val(payload.get("text")))),
            _ => None,
        }
    }

    fn lines_from_payload(payload: &Value) -> Vec<String> {
        opt_arr(payload, "lines")
            .unwrap_or(&[])
            .iter()
            .map(|v| v.as_str().unwrap_or("").to_owned())
            .collect()
    }

    fn pattern_specs() -> Value {
        json!({
            "log_prefix_patterns": LOG_PREFIX_SPECS
                .iter()
                .map(|(pat, label)| json!([pat, label]))
                .collect::<Vec<_>>(),
            "noise_line_patterns": NOISE_LINE_SPECS
                .iter()
                .map(|(pat, label)| json!([pat, label]))
                .collect::<Vec<_>>(),
            "pointer_line": POINTER_LINE_SPEC,
            "long_path": LONG_PATH_SPEC,
            "tqdm_bar": TQDM_BAR_SPEC,
            "tqdm_rate_tail": TQDM_RATE_TAIL_SPEC,
            "hex_addr": HEX_ADDR_SPEC,
            "uuid": [UUID_SPEC, true],
            "ip": IP_SPEC,
            "device_id": [DEVICE_ID_SPEC, true],
            "long_digit": LONG_DIGIT_SPEC,
            "device_id_patterns": DEVICE_ID_PATTERN_SPECS
                .iter()
                .map(|(pat, icase)| json!([pat, icase]))
                .collect::<Vec<_>>(),
            "worker_tag": WORKER_TAG_SPEC,
        })
    }

    pub fn shorten_paths(line: &str) -> String {
        patterns()
            .long_path
            .replace_all(line, |caps: &Captures<'_>| {
                let full = caps.get(0).map_or("", |m| m.as_str());
                let tail = caps.get(1).map_or("", |m| m.as_str());
                if full.chars().count() < 50 {
                    full.to_owned()
                } else {
                    format!(".../{tail}")
                }
            })
            .into_owned()
    }

    pub fn is_tqdm_line(line: &str) -> bool {
        let p = patterns();
        p.tqdm_bar.is_match(line) && p.tqdm_rate_tail.is_match(line)
    }

    pub fn extract_tqdm_pct(line: &str) -> i64 {
        patterns()
            .tqdm_bar
            .captures(line)
            .and_then(|c| c.get(1))
            .and_then(|m| m.as_str().parse::<i64>().ok())
            .unwrap_or(-1)
    }

    pub fn extract_device_ids(lines: &[String]) -> Vec<i64> {
        let mut ids: BTreeSet<i64> = BTreeSet::new();
        let pats = &patterns().device_id_patterns;
        for line in lines {
            for pat in pats {
                for caps in pat.captures_iter(line) {
                    if let Some(m) = caps.get(1) {
                        if let Ok(val) = m.as_str().parse::<i64>() {
                            ids.insert(val);
                        }
                    }
                }
            }
        }
        ids.into_iter().collect()
    }

    pub fn format_device_range(ids: &[i64]) -> String {
        if ids.is_empty() {
            return String::new();
        }
        if ids.len() == 1 {
            return ids[0].to_string();
        }
        let mut ranges: Vec<String> = Vec::new();
        let mut start = ids[0];
        let mut end = ids[0];
        for &x in &ids[1..] {
            if x == end + 1 {
                end = x;
            } else {
                ranges.push(if start == end {
                    start.to_string()
                } else {
                    format!("{start}-{end}")
                });
                start = x;
                end = x;
            }
        }
        ranges.push(if start == end {
            start.to_string()
        } else {
            format!("{start}-{end}")
        });
        ranges.join(", ")
    }

    pub fn describe_numbered_variants(ids: &[i64]) -> String {
        if ids.len() < 2 {
            return String::new();
        }
        format!(
            "×{} numbered variants: {}",
            ids.len(),
            format_device_range(ids)
        )
    }

    pub fn fingerprint(line: &str) -> String {
        let p = patterns();
        let s = p.hex_addr.replace_all(line, "⊕");
        let s = p.uuid.replace_all(&s, "⊕");
        let s = p.ip.replace_all(&s, "⊛");
        let s = p.device_id.replace_all(&s, "⊗");
        let s = p.long_digit.replace_all(&s, "⊘");
        py_strip(&s).to_owned()
    }

    struct WorkerBlock {
        worker: String,
        lines: Vec<String>,
    }

    fn block_content(block: &WorkerBlock) -> String {
        let prefixes = &patterns().log_prefixes;
        let mut out = Vec::with_capacity(block.lines.len());
        for line in &block.lines {
            let mut stripped = line.as_str();
            for (prefix_re, _) in prefixes {
                if let Some(m) = prefix_re.find(line) {
                    stripped = &line[m.end()..];
                    break;
                }
            }
            out.push(stripped);
        }
        py_strip(&out.join("\n")).to_owned()
    }

    pub fn deduplicate_worker_blocks(lines: &[String]) -> (Vec<String>, usize, usize) {
        let worker_re = &patterns().worker_tag;
        let mut worker_ids: HashSet<String> = HashSet::new();
        for l in lines {
            if let Some(m) = worker_re.find(l) {
                worker_ids.insert(m.as_str().to_owned());
            }
        }
        if worker_ids.len() < 2 {
            return (lines.to_vec(), 0, worker_ids.len());
        }

        let mut blocks: Vec<WorkerBlock> = Vec::new();
        let mut cur: Option<WorkerBlock> = None;
        for l in lines {
            let wid = worker_re.find(l).map(|m| m.as_str().to_owned());
            let start_new = match (&wid, &cur) {
                (Some(w), None) => Some(w.clone()),
                (Some(w), Some(c)) if c.worker != *w => Some(w.clone()),
                _ => None,
            };
            if let Some(w) = start_new {
                if let Some(prev) = cur.take() {
                    blocks.push(prev);
                }
                cur = Some(WorkerBlock {
                    worker: w,
                    lines: vec![l.clone()],
                });
            } else {
                let entry = cur.get_or_insert_with(|| WorkerBlock {
                    worker: wid.unwrap_or_else(|| "__none__".into()),
                    lines: Vec::new(),
                });
                entry.lines.push(l.clone());
            }
        }
        if let Some(last) = cur {
            blocks.push(last);
        }

        let mut content_map: HashMap<String, Vec<String>> = HashMap::new();
        for b in &blocks {
            if b.worker == "__none__" {
                continue;
            }
            let c = block_content(b);
            content_map.entry(c).or_default().push(b.worker.clone());
        }

        let total_deduped: usize = content_map
            .values()
            .filter(|w| w.len() > 1)
            .map(|w| w.len() - 1)
            .sum();
        if total_deduped == 0 {
            return (lines.to_vec(), 0, worker_ids.len());
        }

        let mut used: HashSet<String> = HashSet::new();
        let mut result: Vec<String> = Vec::new();
        for b in &blocks {
            if b.worker == "__none__" {
                result.extend(b.lines.iter().cloned());
                continue;
            }
            let c = block_content(b);
            let Some(workers) = content_map.get(&c) else {
                result.extend(b.lines.iter().cloned());
                continue;
            };
            if !used.insert(c) {
                continue;
            }
            let first_worker = &workers[0];
            for l in &b.lines {
                match worker_re.find(l) {
                    None => result.push(l.clone()),
                    Some(m) if m.as_str() == first_worker => result.push(l.clone()),
                    _ => {}
                }
            }
        }
        (result, total_deduped, worker_ids.len())
    }

    struct TqdmEntry<'a> {
        line: &'a str,
        pct: i64,
        idx: usize,
    }

    pub fn collapse_progress_bars(lines: &[String]) -> (Vec<String>, usize) {
        let mut result: Vec<String> = Vec::new();
        let mut collapsed = 0usize;
        let mut i = 0usize;
        let n = lines.len();
        while i < n {
            if !is_tqdm_line(&lines[i]) {
                result.push(lines[i].clone());
                i += 1;
                continue;
            }
            let mut group: Vec<TqdmEntry<'_>> = Vec::new();
            let mut j = i;
            while j < n {
                if is_tqdm_line(&lines[j]) {
                    group.push(TqdmEntry {
                        line: &lines[j],
                        pct: extract_tqdm_pct(&lines[j]),
                        idx: j,
                    });
                    j += 1;
                } else if py_strip(&lines[j]).is_empty() && j + 1 < n && is_tqdm_line(&lines[j + 1])
                {
                    j += 1;
                } else {
                    break;
                }
            }
            if group.len() < 4 {
                result.extend(lines[i..j].iter().cloned());
                i = j;
                continue;
            }

            let min_pct = group.iter().map(|g| g.pct).min().unwrap_or(0);
            let max_pct = group.iter().map(|g| g.pct).max().unwrap_or(0);
            let mid_pct = py_round_i64((min_pct + max_pct) as f64 / 2.0);

            let closest_to = |target: i64| -> usize {
                let mut best_pos = 0usize;
                let mut best_dist = (group[0].pct - target).abs();
                for (pos, g) in group.iter().enumerate() {
                    let d = (g.pct - target).abs();
                    if d < best_dist || (d == best_dist && g.idx > group[best_pos].idx) {
                        best_pos = pos;
                        best_dist = d;
                    }
                }
                best_pos
            };

            let start_pos = closest_to(min_pct);
            let mid_pos = closest_to(mid_pct);
            let end_pos = closest_to(max_pct);

            let mut picks: Vec<usize> = vec![start_pos];
            if group[mid_pos].idx != group[start_pos].idx
                && group[mid_pos].idx != group[end_pos].idx
            {
                picks.push(mid_pos);
            }
            if group[end_pos].idx != group[start_pos].idx {
                picks.push(end_pos);
            }
            picks.sort_by_key(|&pos| group[pos].idx);

            let group_lines: Vec<String> = group.iter().map(|g| g.line.to_owned()).collect();
            let dev_ids = extract_device_ids(&group_lines);
            let dropped = group.len() - picks.len();
            result.push(group[picks[0]].line.to_owned());
            let variants = describe_numbered_variants(&dev_ids);
            let summary = if variants.is_empty() {
                format!("  … ({dropped} more progress updates) …")
            } else {
                format!("  … ({dropped} more progress updates, {variants}) …")
            };
            result.push(summary);
            for &pos in &picks[1..] {
                result.push(group[pos].line.to_owned());
            }
            collapsed += dropped;
            i = j;
        }
        (result, collapsed)
    }

    pub fn collapse_similar_lines(lines: &[String]) -> (Vec<String>, usize) {
        let mut pass_a: Vec<String> = Vec::new();
        let mut i = 0usize;
        let mut collapsed = 0usize;
        let n = lines.len();
        while i < n {
            let fp = fingerprint(&lines[i]);
            let mut j = i + 1;
            while j < n && fingerprint(&lines[j]) == fp {
                j += 1;
            }
            let run_len = j - i;
            if run_len >= 5 && !fp.is_empty() {
                pass_a.push(lines[i].clone());
                let dev_ids = extract_device_ids(&lines[i..j]);
                let dropped_a = run_len - 1;
                let variants_a = describe_numbered_variants(&dev_ids);
                let summary_a = if variants_a.is_empty() {
                    format!("  … ({dropped_a} more similar) …")
                } else {
                    format!("  … ({dropped_a} more similar, {variants_a}) …")
                };
                pass_a.push(summary_a);
                collapsed += dropped_a;
            } else {
                pass_a.extend(lines[i..j].iter().cloned());
            }
            i = j;
        }

        let mut fp_count: HashMap<String, usize> = HashMap::new();
        let mut fp_all_lines: HashMap<String, Vec<String>> = HashMap::new();
        for l in &pass_a {
            let fp = fingerprint(l);
            if !fp.is_empty() {
                *fp_count.entry(fp.clone()).or_insert(0) += 1;
                fp_all_lines.entry(fp).or_default().push(l.clone());
            }
        }

        let mut seen: HashMap<String, usize> = HashMap::new();
        let mut pass_b: Vec<String> = Vec::new();
        let mut pass_b_dropped = 0usize;
        for l in &pass_a {
            let fp = fingerprint(l);
            if fp.is_empty() {
                pass_b.push(l.clone());
                continue;
            }
            let total = fp_count.get(&fp).copied().unwrap_or(0);
            if total < 5 {
                pass_b.push(l.clone());
                continue;
            }
            let kept = seen.get(&fp).copied().unwrap_or(0);
            seen.insert(fp.clone(), kept + 1);
            if kept == 0 {
                pass_b.push(l.clone());
                let all_lines = fp_all_lines.get(&fp).map(Vec::as_slice).unwrap_or(&[]);
                let dev_ids = extract_device_ids(all_lines);
                let dropped_b = total - 1;
                let variants_b = describe_numbered_variants(&dev_ids);
                let summary_b = if variants_b.is_empty() {
                    format!("  … ({dropped_b} more similar) …")
                } else {
                    format!("  … ({dropped_b} more similar, {variants_b}) …")
                };
                pass_b.push(summary_b);
                pass_b_dropped += dropped_b;
            }
        }
        collapsed += pass_b_dropped;
        (pass_b, collapsed)
    }

    pub fn collapse_blank_lines(lines: &[String]) -> Vec<String> {
        let mut result: Vec<String> = Vec::new();
        let mut prev_blank = false;
        for l in lines {
            let blank = py_strip(l).is_empty();
            if blank && prev_blank {
                continue;
            }
            result.push(l.clone());
            prev_blank = blank;
        }
        result
    }

    pub fn detect_log_noise_val(text_val: Option<&Value>) -> Value {
        let Some(text) = text_val.and_then(Value::as_str) else {
            return Value::Null;
        };
        if text.is_empty() {
            return Value::Null;
        }
        let lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
        if lines.len() < 5 {
            return Value::Null;
        }

        let p = patterns();
        let mut ops: Vec<Value> = Vec::new();
        let mut working = lines.clone();

        let mut prefix_lines_stripped = 0usize;
        let mut paths_shortened_count = 0usize;
        let mut prefix_label = String::new();

        // Pre-pass: dedup worker tracebacks BEFORE prefix strip.
        let (deduped_working, workers_deduplicated, worker_count) =
            deduplicate_worker_blocks(&working);
        working = deduped_working;
        if workers_deduplicated > 0 {
            ops.push(json!({
                "name": "dedup",
                "desc": format!("合并{workers_deduplicated}个Worker的重复堆栈（{worker_count}个Worker）"),
            }));
        }

        // Pass 0.5: drop entire noise lines.
        let before = working.len();
        let mut filtered: Vec<String> = Vec::with_capacity(working.len());
        for l in &working {
            if py_strip(l).is_empty() {
                filtered.push(l.clone());
                continue;
            }
            let skip = p.noise_lines.iter().any(|(pat, _)| pat.is_match(l));
            if !skip {
                filtered.push(l.clone());
            }
        }
        working = filtered;
        let noise_lines_removed = before - working.len();
        if noise_lines_removed > 0 {
            ops.push(json!({
                "name": "noise",
                "desc": format!("移除{noise_lines_removed}行HTTP成功请求日志"),
            }));
        }

        // Pass 1: detect & strip per-line prefixes.
        let total_non_empty = working.iter().filter(|l| !py_strip(l).is_empty()).count();
        let mut applied_labels: Vec<String> = Vec::new();
        for (prefix_re, label) in &p.log_prefixes {
            let cnt = working
                .iter()
                .filter(|l| !py_strip(l).is_empty() && prefix_re.is_match(l))
                .count();
            if cnt >= 3 && (cnt as f64) / (total_non_empty.max(1) as f64) >= 0.15 {
                prefix_lines_stripped += cnt;
                working = working
                    .iter()
                    .map(|l| match prefix_re.find(l) {
                        Some(m) => l[m.end()..].to_owned(),
                        None => l.clone(),
                    })
                    .collect();
                applied_labels.push(format!("{cnt}行{label}"));
            }
        }
        if !applied_labels.is_empty() {
            prefix_label = applied_labels.join("、");
            ops.push(json!({
                "name": "prefix",
                "desc": format!("去除{prefix_label}"),
            }));
        }

        // Pass 2: pointer (^^^) lines.
        let before = working.len();
        working.retain(|l| !p.pointer_line.is_match(l));
        let pointer_lines_removed = before - working.len();
        if pointer_lines_removed > 0 {
            ops.push(json!({
                "name": "pointer",
                "desc": format!("移除{pointer_lines_removed}行指向箭头(^^^)"),
            }));
        }

        // Pass 3: shorten paths.
        let mut total_path_chars_shaved: isize = 0;
        let mut new_working: Vec<String> = Vec::with_capacity(working.len());
        for l in &working {
            let shortened = shorten_paths(l);
            total_path_chars_shaved +=
                l.chars().count() as isize - shortened.chars().count() as isize;
            new_working.push(shortened);
        }
        if total_path_chars_shaved > 50 {
            paths_shortened_count = new_working
                .iter()
                .enumerate()
                .filter(|(idx, l)| *idx < lines.len() && **l != lines[*idx])
                .count();
            working = new_working;
            ops.push(json!({
                "name": "paths",
                "desc": format!("缩短长路径，节省{total_path_chars_shaved}字符"),
            }));
        }

        // Pass 3.3: collapse tqdm bars.
        let (pb_working, progress_bars_collapsed) = collapse_progress_bars(&working);
        working = pb_working;
        if progress_bars_collapsed > 0 {
            ops.push(json!({
                "name": "progress",
                "desc": format!("压缩{progress_bars_collapsed}行进度条（保留首/中/末）"),
            }));
        }

        // Pass 3.5: similar lines.
        let (sim_working, similar_lines_collapsed) = collapse_similar_lines(&working);
        working = sim_working;
        if similar_lines_collapsed > 0 {
            ops.push(json!({
                "name": "similar",
                "desc": format!("合并{similar_lines_collapsed}行重复/近似日志"),
            }));
        }

        // Pass 4: blank lines.
        let before = working.len();
        working = collapse_blank_lines(&working);
        let blank_lines_removed = before - working.len();
        if blank_lines_removed > 2 {
            ops.push(json!({
                "name": "blanks",
                "desc": format!("合并{blank_lines_removed}个连续空行"),
            }));
        }

        if ops.is_empty() {
            return Value::Null;
        }

        let cleaned_text = working.join("\n");
        let text_chars = text.chars().count() as isize;
        let cleaned_chars = cleaned_text.chars().count() as isize;
        let saved_chars = text_chars - cleaned_chars;
        if saved_chars <= 0 {
            return Value::Null;
        }
        let saved_pct = py_round_i64((saved_chars as f64) / (text_chars as f64) * 100.0);
        if saved_pct < 8 || saved_chars < 80 {
            return Value::Null;
        }

        let mut prefix_example = String::new();
        if prefix_lines_stripped > 0 {
            'outer: for l in &lines {
                for (prefix_re, _) in &p.log_prefixes {
                    if let Some(m) = prefix_re.find(l) {
                        prefix_example = py_strip(m.as_str()).to_owned();
                        break 'outer;
                    }
                }
            }
        }

        json!({
            "originalText": text,
            "cleanedText": cleaned_text,
            "ops": ops,
            "prefixExample": prefix_example,
            "prefixLabel": prefix_label,
            "prefixLinesStripped": prefix_lines_stripped,
            "noiseLinesRemoved": noise_lines_removed,
            "pointerLinesRemoved": pointer_lines_removed,
            "pathsShortenedCount": paths_shortened_count,
            "similarLinesCollapsed": similar_lines_collapsed,
            "progressBarsCollapsed": progress_bars_collapsed,
            "workersDeduplicated": workers_deduplicated,
            "workerCount": worker_count,
            "totalLines": total_non_empty,
            "savedChars": saved_chars,
            "savedPct": saved_pct,
        })
    }
}

// ============================================================================
// 3. lib/site_doctor/*
// ============================================================================
mod site_doctor {
    use serde_json::{json, Value};
    use url::Url;

    use crate::error::{TailError, TailResult};
    use crate::pycompat::{
        as_i64_loose, chars_prefix, get_bool, get_str, opt_arr, opt_f64, opt_i64, opt_obj, opt_str,
        py_repr, py_str, py_str_repr, py_strip, py_truthy,
    };

    const XHS_SAMPLE_JS: &str = r#"
(() => {
  const q = (s) => document.querySelectorAll(s).length;
  const text = (document.body && document.body.innerText || '');
  const anchors = Array.from(document.querySelectorAll(
    'a[href*="/explore/"], a[href*="/search_result/"]'))
    .slice(0, 3).map(a => (a.outerHTML || '').slice(0, 600));
  const authWall = /安全验证|滑动验证|登录后查看|请登录|captcha|verify/i
    .test(text.slice(0, 3000)) || /login/i.test(location.href);
  return {
    url: location.href, title: document.title || '', auth_wall: authWall,
    counts: {
      note_item: q('section.note-item'),
      explore_anchors: q('a[href*="/explore/"]'),
      search_result_anchors: q('a[href*="/search_result/"]'),
      sections: q('section'), inputs: q('input'),
    },
    anchor_samples: anchors,
    text_head: text.slice(0, 400),
  };
})()
"#;

    const XHS_CARD_CONTRACT: &str =
        "a list of {title, snippet, url} — one per note card; url must \
be an absolute http(s) link to the note (contains /explore/ or \
/search_result/), title the note caption text";

    const DEFAULT_MAX_EXTRACTOR_CHARS: usize = 6000;

    pub fn dispatch(op: &str, payload: &Value) -> Option<TailResult<Value>> {
        match op {
            "catalog" => Some(Ok(catalog())),
            "build_prompt" => Some(build_prompt_op(payload)),
            "validate_scope_binding" => Some(validate_scope_binding(payload)),
            "should_observe_drift" => Some(Ok(Value::Bool(should_observe_drift(payload)))),
            "shape_errors" => Some(Ok(Value::String(shape_errors_op(payload)))),
            "session_step" => Some(session_step(payload)),
            "trigger_config" => Some(Ok(trigger_config(payload))),
            "trigger_admit" => Some(Ok(trigger_admit(payload))),
            "preflight" => Some(preflight(payload)),
            "settle_run" => Some(Ok(settle_run(payload))),
            _ => None,
        }
    }

    fn site_briefs() -> Value {
        json!({
            "xiaohongshu.com": {
                "sample_js": XHS_SAMPLE_JS,
                "card_contract": XHS_CARD_CONTRACT,
            }
        })
    }

    fn doctor_tools() -> Value {
        json!([
            {
                "type": "function",
                "function": {
                    "name": "inspect_search_page",
                    "description": "Open the failing search page in a background tab of the user's real browser and return a DOM structural sample: element counts for candidate selectors, the outerHTML of the first note anchors, page title, and whether the page is an AUTH WALL (login/captcha). Always call this FIRST.",
                    "parameters": {"type": "object", "properties": {}}
                }
            },
            {
                "type": "function",
                "function": {
                    "name": "try_extractor",
                    "description": "Verify a candidate extractor against the LIVE page: opens it in a background tab, runs your list-form extractor JS in-page, and returns how many shape-valid cards it produced plus a sample. Only an extractor that passes here may be pinned.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "wait_selector": {"type": "string", "description": "CSS selector to await before extracting."},
                            "extractor_js": {"type": "string", "description": "JS expression returning a LIST of card dicts."},
                            "scrolls": {"type": "integer", "description": "Bottom-scrolls before extracting (lazy feeds)."}
                        },
                        "required": ["wait_selector", "extractor_js"]
                    }
                }
            },
            {
                "type": "function",
                "function": {
                    "name": "pin_knowledge",
                    "description": "Pin the VERIFIED selectors as the site's new extraction knowledge (engines pick it up on their next search). Only accepts the exact (wait_selector, extractor_js) pair that the immediately-preceding try_extractor proved — anything else is rejected.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "wait_selector": {"type": "string"},
                            "extractor_js": {"type": "string"},
                            "notes": {"type": "string", "description": "One line: what changed in the DOM and why these selectors fix it."}
                        },
                        "required": ["wait_selector", "extractor_js"]
                    }
                }
            },
            {
                "type": "function",
                "function": {
                    "name": "give_up",
                    "description": "Declare this re-con unsuccessful (e.g. auth wall, or two failed verifications). Records the reason and ends the run — the built-in selectors keep serving.",
                    "parameters": {
                        "type": "object",
                        "properties": {"reason": {"type": "string"}},
                        "required": ["reason"]
                    }
                }
            }
        ])
    }

    fn catalog() -> Value {
        json!({
            "site_briefs": site_briefs(),
            "doctor_tools": doctor_tools(),
        })
    }

    fn build_prompt_op(payload: &Value) -> TailResult<Value> {
        let site = get_str(payload, "site");
        let briefs = site_briefs();
        let brief = briefs
            .get(site)
            .ok_or_else(|| TailError::key(site.to_owned()))?;
        let card_contract = brief
            .get("card_contract")
            .and_then(Value::as_str)
            .unwrap_or("");
        let url = get_str(payload, "url");
        let evidence = opt_obj(payload, "evidence");
        let builtin = get_str(payload, "builtin");

        let anchors = evidence
            .and_then(|e| e.get("anchors"))
            .map(py_str)
            .unwrap_or_else(|| "?".to_owned());
        let page_title_val = evidence
            .and_then(|e| e.get("page_title"))
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        let page_title_repr = py_repr(&page_title_val);

        let mut prompt = format!(
            "You are the site doctor for {site}. Its search extraction BROKE: \
the page rendered {anchors} note anchors but \
the configured selectors extracted ZERO cards — the site DOM \
drifted. Re-pin the extraction knowledge.\n\n\
Failing page: {url}\n\
Page title at failure: {page_title_repr}\n\n\
## Card contract\n\
Your extractor must return {card_contract}.\n\n\
## Required workflow\n\
1. Call inspect_search_page FIRST. If it reports auth_wall=true, \
the repair ends immediately with auth-wall; re-pinning cannot fix \
a login wall.\n\
2. Study the anchor samples, write a list-form extractor JS and a \
wait_selector, then call try_extractor to verify them against the \
LIVE page. Iterate at most twice.\n\
3. Only after a try_extractor passes, call pin_knowledge with the \
EXACT same wait_selector + extractor_js. It rejects anything else.\n\
4. If two verifications fail, call give_up with what you learned.\n\n\
Keep the extractor robust: tolerate missing optional fields, \
de-duplicate by URL, cap output at 30 cards.\n"
        );
        if !builtin.is_empty() {
            prompt.push_str(&format!(
                "\n## Current built-in selectors (the ones that drifted — repair \
these, do not start from zero)\n{builtin}\n"
            ));
        }
        Ok(Value::String(prompt))
    }

    fn url_matches_site(url: &str, site: &str) -> bool {
        let host = Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_lowercase))
            .unwrap_or_default();
        !host.is_empty() && (host == site || host.ends_with(&format!(".{site}")))
    }

    fn validate_scope_binding(payload: &Value) -> TailResult<Value> {
        let owner = get_str(payload, "owner");
        let binding_user_id = get_str(payload, "binding_user_id");
        let client_id = get_str(payload, "client_id");
        if owner != binding_user_id || client_id.is_empty() {
            return Err(TailError::value(
                "Site knowledge requires the exact task browser",
            ));
        }
        Ok(json!({"ok": true}))
    }

    fn should_observe_drift(payload: &Value) -> bool {
        let site = get_str(payload, "site");
        let url = get_str(payload, "url");
        let briefs = site_briefs();
        if briefs.get(site).is_none() {
            return false;
        }
        if !url_matches_site(url, site) {
            return false;
        }
        if let Some(ev) = opt_obj(payload, "evidence") {
            if ev.get("transport").and_then(Value::as_str) == Some("native") {
                return false;
            }
        }
        true
    }

    fn json_py_type_name(val: &Value) -> &'static str {
        match val {
            Value::Null => "NoneType",
            Value::Bool(_) => "bool",
            Value::Number(n) => {
                if n.is_i64() || n.is_u64() {
                    "int"
                } else {
                    "float"
                }
            }
            Value::String(_) => "str",
            Value::Array(_) => "list",
            Value::Object(_) => "dict",
        }
    }

    pub fn shape_errors(items: &Value, items_type_override: Option<&str>) -> String {
        let Some(arr) = items.as_array() else {
            let tname = items_type_override.unwrap_or_else(|| json_py_type_name(items));
            return format!("extractor returned {tname}, not a list");
        };
        if arr.is_empty() {
            return "extractor produced 0 cards".to_owned();
        }
        for (index, item) in arr.iter().enumerate() {
            let Some(obj) = item.as_object() else {
                let tname = json_py_type_name(item);
                return format!("card #{index} is {tname}, not an object");
            };
            let title_ok = obj
                .get("title")
                .and_then(Value::as_str)
                .is_some_and(|t| py_strip(t).chars().count() >= 2);
            if !title_ok {
                return format!("card #{index} has no usable title");
            }
            let url_ok = obj
                .get("url")
                .and_then(Value::as_str)
                .and_then(|u| Url::parse(u).ok())
                .is_some_and(|parsed| {
                    matches!(parsed.scheme(), "http" | "https")
                        && parsed.host_str().is_some_and(|h| !h.is_empty())
                });
            if !url_ok {
                return format!("card #{index} has no absolute http url");
            }
        }
        String::new()
    }

    fn shape_errors_op(payload: &Value) -> String {
        let items = payload.get("items").unwrap_or(&Value::Null);
        let override_type = opt_str(payload, "items_type");
        shape_errors(items, override_type)
    }

    fn str_or_empty(val: Option<&Value>) -> String {
        match val {
            Some(v) if py_truthy(v) => py_str(v),
            _ => String::new(),
        }
    }

    fn session_step(payload: &Value) -> TailResult<Value> {
        let phase = get_str(payload, "phase");
        let mut state = payload.get("state").cloned().unwrap_or_else(
            || json!({"verified": null, "pinned": false, "gave_up": false, "detail": ""}),
        );
        let state_obj = state
            .as_object_mut()
            .ok_or_else(|| TailError::value("state must be an object"))?;

        match phase {
            "begin" => {
                let pinned = state_obj
                    .get("pinned")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let gave_up = state_obj
                    .get("gave_up")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if pinned || gave_up {
                    return Ok(json!({
                        "action": "return",
                        "state": state,
                        "result": {"skipped": true, "reason": "site repair already finished"},
                    }));
                }
                let function = payload
                    .get("tool_call")
                    .and_then(|tc| tc.get("function"))
                    .and_then(Value::as_object);
                let name = function
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if name == "try_extractor" || name == "inspect_search_page" {
                    state_obj.insert("verified".into(), Value::Null);
                }
                let raw_args = function.and_then(|f| f.get("arguments"));
                let parsed_args: Value = match raw_args {
                    None | Some(Value::Null) => json!({}),
                    Some(Value::String(s)) if s.is_empty() => json!({}),
                    Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
                        Ok(v) => v,
                        Err(err) => {
                            return Ok(json!({
                                "action": "return",
                                "state": state,
                                "result": format!("Invalid JSON arguments: {err}"),
                            }));
                        }
                    },
                    Some(other) => {
                        return Ok(json!({
                            "action": "return",
                            "state": state,
                            "result": format!(
                                "Invalid JSON arguments: the JSON object must be str, bytes or bytearray, not {}",
                                json_py_type_name(other)
                            ),
                        }));
                    }
                };
                let Some(args) = parsed_args.as_object() else {
                    return Ok(json!({
                        "action": "return",
                        "state": state,
                        "result": "Invalid JSON arguments: expected an object",
                    }));
                };

                match name {
                    "inspect_search_page" => Ok(json!({
                        "action": "inspect",
                        "state": state,
                    })),
                    "try_extractor" => {
                        let wait_selector = str_or_empty(args.get("wait_selector"));
                        let extractor_js = str_or_empty(args.get("extractor_js"));
                        let scrolls = args
                            .get("scrolls")
                            .filter(|v| py_truthy(v))
                            .and_then(as_i64_loose)
                            .unwrap_or(0);
                        let max_chars = opt_i64(payload, "max_extractor_chars")
                            .and_then(|v| usize::try_from(v).ok())
                            .unwrap_or(DEFAULT_MAX_EXTRACTOR_CHARS);
                        if py_strip(&extractor_js).is_empty()
                            || extractor_js.chars().count() > max_chars
                        {
                            return Ok(json!({
                                "action": "return",
                                "state": state,
                                "result": format!("Rejected: extractor_js empty or over {max_chars} chars."),
                            }));
                        }
                        Ok(json!({
                            "action": "scrape_try",
                            "state": state,
                            "wait_selector": wait_selector,
                            "extractor_js": extractor_js,
                            "scrolls": scrolls,
                        }))
                    }
                    "pin_knowledge" => {
                        let wait_selector = str_or_empty(args.get("wait_selector"));
                        let extractor_js = str_or_empty(args.get("extractor_js"));
                        let verified = state_obj.get("verified").and_then(Value::as_object);
                        let matched = verified.is_some_and(|v| {
                            v.get("wait_selector").and_then(Value::as_str)
                                == Some(wait_selector.as_str())
                                && v.get("extractor_js").and_then(Value::as_str)
                                    == Some(extractor_js.as_str())
                        });
                        if !matched {
                            return Ok(json!({
                                "action": "return",
                                "state": state,
                                "result": "Rejected: pin_knowledge only accepts the EXACT (wait_selector, extractor_js) pair that the immediately-preceding try_extractor proved. Verify first.",
                            }));
                        }
                        let v_obj = verified.expect("checked matched");
                        let scrolls = v_obj.get("scrolls").and_then(Value::as_i64).unwrap_or(0);
                        let count = v_obj.get("count").and_then(Value::as_i64).unwrap_or(0);
                        let evidence = opt_obj(payload, "evidence");
                        let anchors = evidence
                            .and_then(|e| e.get("anchors"))
                            .cloned()
                            .unwrap_or(Value::Null);
                        let page_title = evidence
                            .and_then(|e| e.get("page_title"))
                            .cloned()
                            .unwrap_or(Value::Null);
                        let notes = str_or_empty(args.get("notes"));
                        Ok(json!({
                            "action": "pin",
                            "state": state,
                            "verified_count": count,
                            "pin_kwargs": {
                                "extractor_js": extractor_js,
                                "wait_selector": wait_selector,
                                "scrolls": scrolls,
                                "verified_by": "site-doctor",
                                "evidence": {
                                    "anchors": anchors,
                                    "page_title": page_title,
                                    "verified_count": count,
                                },
                                "notes": notes,
                            }
                        }))
                    }
                    "give_up" => {
                        let reason = chars_prefix(&str_or_empty(args.get("reason")), 200);
                        state_obj.insert("verified".into(), Value::Null);
                        state_obj.insert("gave_up".into(), Value::Bool(true));
                        state_obj.insert("detail".into(), Value::String(reason.clone()));
                        Ok(json!({
                            "action": "give_up",
                            "state": state,
                            "reason": reason,
                            "result": "Recorded. The built-in selectors keep serving.",
                        }))
                    }
                    _ => Ok(json!({
                        "action": "return",
                        "state": state,
                        "result": format!("Unknown tool {}", py_str_repr(name)),
                    })),
                }
            }
            "inspect_result" => {
                let sample = payload.get("sample").cloned().unwrap_or(Value::Null);
                if sample.is_null() {
                    return Ok(json!({
                        "action": "return",
                        "state": state,
                        "result": "Inspection failed — the browser path is unavailable right now. Call give_up (\"browser-unavailable\") if this persists.",
                    }));
                }
                if sample
                    .as_object()
                    .and_then(|s| s.get("auth_wall"))
                    .is_some_and(py_truthy)
                {
                    state_obj.insert("verified".into(), Value::Null);
                    state_obj.insert("gave_up".into(), Value::Bool(true));
                    state_obj.insert("detail".into(), Value::String("auth-wall".into()));
                    return Ok(json!({
                        "action": "give_up",
                        "state": state,
                        "reason": "auth-wall",
                        "result": sample,
                    }));
                }
                Ok(json!({
                    "action": "return",
                    "state": state,
                    "result": sample,
                }))
            }
            "try_result" => {
                let raw = payload.get("raw").unwrap_or(&Value::Null);
                if raw.is_null() && opt_bool_present(payload, "raw_is_none").unwrap_or(true) {
                    return Ok(json!({
                        "action": "return",
                        "state": state,
                        "result": {
                            "ok": false,
                            "reason": "browser path unavailable — verification impossible",
                        },
                    }));
                }
                let raw_type = opt_str(payload, "raw_type");
                let err = shape_errors(raw, raw_type);
                if !err.is_empty() {
                    let raw_head = opt_str(payload, "raw_str")
                        .map(|s| chars_prefix(s, 300))
                        .unwrap_or_else(|| chars_prefix(&py_str(raw), 300));
                    return Ok(json!({
                        "action": "return",
                        "state": state,
                        "result": {
                            "ok": false,
                            "reason": err,
                            "raw_head": raw_head,
                        },
                    }));
                }
                let items = raw.as_array().expect("shape_errors validated array");
                let wait_selector = get_str(payload, "wait_selector");
                let extractor_js = get_str(payload, "extractor_js");
                let scrolls = opt_i64(payload, "scrolls").unwrap_or(0);
                let count = items.len();
                let sample: Vec<Value> = items.iter().take(3).cloned().collect();
                state_obj.insert(
                    "verified".into(),
                    json!({
                        "wait_selector": wait_selector,
                        "extractor_js": extractor_js,
                        "scrolls": scrolls,
                        "count": count,
                    }),
                );
                Ok(json!({
                    "action": "return",
                    "state": state,
                    "result": {
                        "ok": true,
                        "count": count,
                        "sample": sample,
                        "next": "call pin_knowledge with THESE EXACT wait_selector + extractor_js to persist",
                    },
                }))
            }
            "pin_committed" => {
                state_obj.insert("pinned".into(), Value::Bool(true));
                state_obj.insert("verified".into(), Value::Null);
                let version = payload.get("version").cloned().unwrap_or(Value::Null);
                Ok(json!({
                    "action": "return",
                    "state": state,
                    "result": {
                        "pinned": true,
                        "version": version,
                        "note": "engines use this on their next search",
                    },
                }))
            }
            other => Err(TailError::value(format!(
                "unknown session_step phase: {other}"
            ))),
        }
    }

    fn opt_bool_present(payload: &Value, key: &str) -> Option<bool> {
        payload.get(key).and_then(Value::as_bool)
    }

    fn trigger_config(payload: &Value) -> Value {
        let enabled_raw = opt_str(payload, "enabled_raw").unwrap_or("1");
        let norm = py_strip(enabled_raw).to_lowercase();
        let enabled = !matches!(norm.as_str(), "0" | "false" | "no" | "off");
        let cooldown_raw = opt_str(payload, "cooldown_raw").unwrap_or("10800");
        let cooldown_s = py_strip(cooldown_raw).parse::<i64>().unwrap_or(10800);
        json!({
            "enabled": enabled,
            "cooldown_s": cooldown_s,
        })
    }

    fn trigger_admit(payload: &Value) -> Value {
        let now = opt_f64(payload, "now").unwrap_or(0.0);
        let cooldown_s = opt_f64(payload, "cooldown_s").unwrap_or(10800.0);
        let key = payload.get("key").cloned().unwrap_or(Value::Null);
        let in_flight = opt_arr(payload, "in_flight").unwrap_or(&[]);
        let last_attempt = opt_arr(payload, "last_attempt").unwrap_or(&[]);

        let mut expired_keys: Vec<Value> = Vec::new();
        let mut key_active_in_last = false;
        for entry in last_attempt {
            let Some(pair) = entry.as_array() else {
                continue;
            };
            if pair.len() != 2 {
                continue;
            }
            let stamp = pair[1].as_f64().unwrap_or(0.0);
            if now - stamp >= cooldown_s {
                expired_keys.push(pair[0].clone());
            } else if pair[0] == key {
                key_active_in_last = true;
            }
        }
        let key_in_flight = in_flight.contains(&key);
        let admitted = !key_in_flight && !key_active_in_last;
        json!({
            "admitted": admitted,
            "expired_keys": expired_keys,
        })
    }

    fn preflight(payload: &Value) -> TailResult<Value> {
        let site = get_str(payload, "site");
        let url = get_str(payload, "url");
        let has_execution = get_bool(payload, "has_execution", false);
        let briefs = site_briefs();
        let Some(brief) = briefs.get(site) else {
            return Ok(json!({
                "ok": false,
                "result": {
                    "pinned": false,
                    "rounds": 0,
                    "tokens": 0,
                    "detail": format!("no recon brief for {site}"),
                }
            }));
        };
        if !has_execution {
            return Ok(json!({
                "ok": false,
                "result": {
                    "pinned": false,
                    "rounds": 0,
                    "tokens": 0,
                    "detail": "site repair requires an admitted search execution",
                }
            }));
        }
        if !url_matches_site(url, site) {
            return Err(TailError::value("Repair URL is outside the supported site"));
        }
        Ok(json!({
            "ok": true,
            "sample_js": brief.get("sample_js").cloned().unwrap_or(Value::String(String::new())),
        }))
    }

    fn settle_run(payload: &Value) -> Value {
        let pinned = get_bool(payload, "pinned", false);
        let gave_up = get_bool(payload, "gave_up", false);
        let repair_detail = get_str(payload, "repair_detail");
        let budget_exhausted = get_bool(payload, "budget_exhausted", false);
        let aborted = get_bool(payload, "aborted", false);
        let rounds = opt_i64(payload, "rounds").unwrap_or(0);
        let tokens = opt_i64(payload, "tokens").unwrap_or(0);
        let detail = if pinned {
            "re-pinned".to_owned()
        } else if gave_up {
            format!("gave up: {repair_detail}")
        } else if budget_exhausted {
            "token budget exhausted before a verified pin".to_owned()
        } else if aborted {
            "search owner cancelled before a verified pin".to_owned()
        } else {
            "loop ended without a pin".to_owned()
        };
        json!({
            "pinned": pinned,
            "rounds": rounds,
            "tokens": tokens,
            "detail": detail,
        })
    }
}

// ============================================================================
// 4. lib/site_packs/*
// ============================================================================
mod site_packs {
    use std::collections::{BTreeMap, BTreeSet, HashSet};
    use std::sync::OnceLock;

    use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
    use regex::{Captures, Regex};
    use serde_json::{json, Map, Value};

    use crate::error::{TailError, TailResult};
    use crate::pycompat::{
        as_i64_loose, chars_prefix, get_str, opt_arr, opt_i64, opt_obj, opt_str, py_json_dumps,
        py_str, py_str_repr, py_truthy,
    };

    const MAX_INLINE_SCHEMA_CHARS: usize = 8192;
    const MAX_PACK_FILE_BYTES: u64 = 262_144;

    /// Python `urllib.parse.quote(s)` default (`safe='/'`): unreserved RFC 3986 chars + `/`.
    const PY_QUOTE_SET: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'~')
        .remove(b'/');

    fn param_re() -> &'static Regex {
        static RE: OnceLock<Regex> = OnceLock::new();
        RE.get_or_init(|| {
            Regex::new(r"\{([a-zA-Z_][a-zA-Z0-9_]*)(\|raw|\|floor:(\d+))?\}")
                .expect("valid template param regex")
        })
    }

    fn pack_id_re() -> &'static Regex {
        static RE: OnceLock<Regex> = OnceLock::new();
        RE.get_or_init(|| Regex::new(r"^[a-z0-9][a-z0-9_-]{0,63}$").expect("valid pack id regex"))
    }

    fn op_name_re() -> &'static Regex {
        static RE: OnceLock<Regex> = OnceLock::new();
        RE.get_or_init(|| Regex::new(r"^[a-z0-9][a-z0-9-]{0,63}$").expect("valid op name regex"))
    }

    pub fn dispatch(op: &str, payload: &Value) -> Option<TailResult<Value>> {
        match op {
            "template_params" => Some(Ok(json!(template_params(get_str(payload, "template"))))),
            "render_template" => {
                let template = get_str(payload, "template");
                let empty = Map::new();
                let params = opt_obj(payload, "params").unwrap_or(&empty);
                Some(Ok(Value::String(render_template(template, params))))
            }
            "render_value" => {
                let template = get_str(payload, "template");
                let empty = Map::new();
                let params = opt_obj(payload, "params").unwrap_or(&empty);
                Some(Ok(Value::String(render_value(template, params))))
            }
            "walk_steps" => {
                let steps = opt_arr(payload, "steps").unwrap_or(&[]);
                Some(Ok(Value::Array(walk_steps(steps))))
            }
            "prepare_steps" => {
                let steps = opt_arr(payload, "steps").unwrap_or(&[]);
                Some(Ok(Value::Array(prepare_steps(steps))))
            }
            "operation_input_schema" => {
                let authored = payload
                    .get("authored")
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object"}));
                let steps = opt_arr(payload, "steps").unwrap_or(&[]);
                Some(Ok(operation_input_schema(&authored, steps)))
            }
            "parameter_value" => Some(parameter_value_op(payload)),
            "parse_manifest" => Some(parse_manifest_op(payload)),
            "operation_capabilities" => Some(Ok(json!(operation_capabilities_op(payload)))),
            "truncate_fields" => Some(Ok(truncate_fields_op(payload))),
            "plan_step" => Some(plan_step_op(payload)),
            "merge_pack_layers" => Some(Ok(merge_pack_layers_op(payload))),
            "pack_auth_catalog" => Some(Ok(pack_auth_catalog_op(payload))),
            _ => None,
        }
    }

    // ── Templates ───────────────────────────────────────────────────

    pub fn template_params(template: &str) -> Vec<String> {
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for caps in param_re().captures_iter(template) {
            if let Some(m) = caps.get(1) {
                seen.insert(m.as_str().to_owned());
            }
        }
        seen.into_iter().collect()
    }

    pub fn render_template(template: &str, params: &Map<String, Value>) -> String {
        param_re()
            .replace_all(template, |caps: &Captures<'_>| {
                let name = caps.get(1).map_or("", |m| m.as_str());
                let modifier = caps.get(2).map(|m| m.as_str());
                let floor_str = caps.get(3).map(|m| m.as_str());
                let value = params.get(name);
                if let Some(fstr) = floor_str {
                    let floor_val = fstr.parse::<i64>().unwrap_or(0);
                    let parsed = value.and_then(as_i64_loose);
                    return match parsed {
                        Some(v) => floor_val.max(v).to_string(),
                        None => floor_val.to_string(),
                    };
                }
                let text = match value {
                    Some(v) if py_truthy(v) => py_str(v),
                    _ => String::new(),
                };
                if modifier.is_some() {
                    text
                } else {
                    utf8_percent_encode(&text, PY_QUOTE_SET).to_string()
                }
            })
            .into_owned()
    }

    pub fn render_value(template: &str, params: &Map<String, Value>) -> String {
        param_re()
            .replace_all(template, |caps: &Captures<'_>| {
                let name = caps.get(1).map_or("", |m| m.as_str());
                match params.get(name) {
                    Some(v) if py_truthy(v) => py_str(v),
                    _ => String::new(),
                }
            })
            .into_owned()
    }

    // ── Inputs & step preparation ───────────────────────────────────

    pub fn walk_steps(steps: &[Value]) -> Vec<Value> {
        let mut out = Vec::new();
        fn rec(steps: &[Value], out: &mut Vec<Value>) {
            for step in steps {
                out.push(step.clone());
                if step.get("do").and_then(Value::as_str) == Some("try") {
                    if let Some(sub) = step.get("steps").and_then(Value::as_array) {
                        rec(sub, out);
                    }
                }
            }
        }
        rec(steps, &mut out);
        out
    }

    fn apply_step_defaults(step: &mut Value) {
        let Some(obj) = step.as_object_mut() else {
            return;
        };
        let kind = obj
            .get("do")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        match kind.as_str() {
            "research" => {
                obj.entry("max_chars".to_owned())
                    .or_insert_with(|| json!(80000));
                obj.entry("max_scrolls".to_owned())
                    .or_insert_with(|| json!(4));
                obj.entry("max_pages".to_owned())
                    .or_insert_with(|| json!(1));
                obj.entry("pagination".to_owned())
                    .or_insert_with(|| json!("auto"));
            }
            "wait" => {
                obj.entry("condition".to_owned())
                    .or_insert_with(|| json!("visible"));
                obj.entry("timeout".to_owned()).or_insert_with(|| json!(10));
                obj.entry("optional".to_owned())
                    .or_insert_with(|| json!(false));
            }
            "paginate" => {
                obj.entry("amount".to_owned())
                    .or_insert_with(|| json!(1200));
                obj.entry("max_times".to_owned())
                    .or_insert_with(|| json!(1));
            }
            "normalize" => {
                obj.entry("limit_max".to_owned())
                    .or_insert_with(|| json!(100));
                obj.entry("max_chars_default".to_owned())
                    .or_insert_with(|| json!(60000));
                obj.entry("data_field".to_owned())
                    .or_insert_with(|| json!("data"));
                obj.entry("coverage_scope".to_owned())
                    .or_insert_with(|| json!("requested_attributes"));
                obj.entry("max_output_bytes".to_owned())
                    .or_insert_with(|| json!(60000));
            }
            "try" => {
                if let Some(Value::Array(subs)) = obj.get_mut("steps") {
                    for sub in subs.iter_mut() {
                        apply_step_defaults(sub);
                    }
                }
            }
            _ => {}
        }
    }

    pub fn prepare_steps(steps: &[Value]) -> Vec<Value> {
        let mut prepared = steps.to_vec();
        for step in &mut prepared {
            apply_step_defaults(step);
        }
        prepared
    }

    struct ParamRule {
        field: &'static str,
        param_name: Option<String>,
        minimum: Option<i64>,
        maximum: Option<i64>,
        default: i64,
    }

    fn parameter_rules(step: &Value) -> Vec<ParamRule> {
        let Some(obj) = step.as_object() else {
            return Vec::new();
        };
        let kind = obj.get("do").and_then(Value::as_str).unwrap_or("");
        match kind {
            "research" => vec![
                ParamRule {
                    field: "max_pages",
                    param_name: obj
                        .get("max_pages_from_param")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    minimum: Some(1),
                    maximum: Some(8),
                    default: obj.get("max_pages").and_then(Value::as_i64).unwrap_or(1),
                },
                ParamRule {
                    field: "max_chars",
                    param_name: obj
                        .get("max_chars_from_param")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    minimum: Some(1000),
                    maximum: Some(200_000),
                    default: obj
                        .get("max_chars")
                        .and_then(Value::as_i64)
                        .unwrap_or(80000),
                },
            ],
            "paginate" => {
                let max_times = obj.get("max_times").and_then(Value::as_i64).unwrap_or(1);
                vec![ParamRule {
                    field: "pages",
                    param_name: obj
                        .get("times_from_param")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    minimum: Some(1),
                    maximum: Some(max_times + 1),
                    default: 1,
                }]
            }
            "normalize" => match obj.get("kind").and_then(Value::as_str) {
                Some("search_records") => {
                    let limit_max = obj.get("limit_max").and_then(Value::as_i64).unwrap_or(100);
                    vec![ParamRule {
                        field: "limit",
                        param_name: obj
                            .get("limit_from_param")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned),
                        minimum: Some(1),
                        maximum: Some(limit_max),
                        default: 20_i64.min(limit_max),
                    }]
                }
                Some("detail") => {
                    let max_chars_default = obj
                        .get("max_chars_default")
                        .and_then(Value::as_i64)
                        .unwrap_or(60000);
                    let param_name = obj
                        .get("max_chars_from_param")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("max_chars")
                        .to_owned();
                    vec![ParamRule {
                        field: "max_chars",
                        param_name: Some(param_name),
                        minimum: Some(1000),
                        maximum: Some(200_000),
                        default: max_chars_default,
                    }]
                }
                _ => Vec::new(),
            },
            _ => Vec::new(),
        }
    }

    pub fn operation_input_schema(authored: &Value, steps: &[Value]) -> Value {
        let mut schema = authored.clone();
        let mut constraints: Map<String, Value> = Map::new();
        for step in walk_steps(steps) {
            for rule in parameter_rules(&step) {
                let Some(name) = rule.param_name else {
                    continue;
                };
                let entry = constraints
                    .entry(name)
                    .or_insert_with(|| json!({"type": "integer"}));
                if let Some(bound) = entry.as_object_mut() {
                    if let Some(min_v) = rule.minimum {
                        let merged = bound
                            .get("minimum")
                            .and_then(Value::as_i64)
                            .map_or(min_v, |cur| cur.max(min_v));
                        bound.insert("minimum".into(), json!(merged));
                    }
                    if let Some(max_v) = rule.maximum {
                        let merged = bound
                            .get("maximum")
                            .and_then(Value::as_i64)
                            .map_or(max_v, |cur| cur.min(max_v));
                        bound.insert("maximum".into(), json!(merged));
                    }
                }
            }
        }
        if !constraints.is_empty() {
            if let Some(obj) = schema.as_object_mut() {
                let all_of = obj
                    .entry("allOf".to_owned())
                    .or_insert_with(|| Value::Array(Vec::new()));
                if let Some(arr) = all_of.as_array_mut() {
                    arr.push(json!({"properties": Value::Object(constraints)}));
                }
            }
        }
        schema
    }

    fn parameter_value(step: &Value, params: &Map<String, Value>, field: &str) -> TailResult<i64> {
        let rule = parameter_rules(step)
            .into_iter()
            .find(|r| r.field == field)
            .ok_or_else(|| TailError::key(field.to_owned()))?;
        let raw_val = match rule.param_name {
            None => return Ok(rule.default),
            Some(ref name) => match params.get(name) {
                Some(v) => v,
                None => return Ok(rule.default),
            },
        };
        as_i64_loose(raw_val)
            .ok_or_else(|| TailError::value(format!("invalid integer parameter for '{field}'")))
    }

    fn parameter_value_op(payload: &Value) -> TailResult<Value> {
        let step = payload
            .get("step")
            .ok_or_else(|| TailError::value("missing step"))?;
        let empty = Map::new();
        let params = opt_obj(payload, "params").unwrap_or(&empty);
        let field = get_str(payload, "field");
        Ok(json!(parameter_value(step, params, field)?))
    }

    // ── Manifest validation (contracts/site_pack_v1.schema.json + semantics) ──

    fn manifest_err(msg: impl Into<String>) -> TailError {
        TailError::new("ManifestError", msg)
    }

    fn json_int(val: &Value) -> Option<i64> {
        match val {
            Value::Number(n) => n.as_i64().or_else(|| {
                n.as_f64()
                    .filter(|f| {
                        f.is_finite()
                            && f.fract() == 0.0
                            && *f >= i64::MIN as f64
                            && *f <= i64::MAX as f64
                    })
                    .map(|f| f as i64)
            }),
            _ => None,
        }
    }

    fn json_num(val: &Value) -> Option<f64> {
        match val {
            Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
            _ => None,
        }
    }

    fn check_allowed_keys(
        obj: &Map<String, Value>,
        allowed: &[&str],
        source: &str,
    ) -> TailResult<()> {
        for key in obj.keys() {
            if !allowed.contains(&key.as_str()) {
                return Err(manifest_err(format!(
                    "{source}: Additional properties are not allowed ({} was unexpected)",
                    py_str_repr(key)
                )));
            }
        }
        Ok(())
    }

    fn check_required_keys(
        obj: &Map<String, Value>,
        required: &[&str],
        source: &str,
    ) -> TailResult<()> {
        for key in required {
            if !obj.contains_key(*key) {
                return Err(manifest_err(format!(
                    "{source}: '{}' is a required property",
                    key
                )));
            }
        }
        Ok(())
    }

    fn check_str_bounds(
        val: &Value,
        min_len: usize,
        max_len: Option<usize>,
        source: &str,
        field: &str,
    ) -> TailResult<()> {
        let Some(s) = val.as_str() else {
            return Err(manifest_err(format!(
                "{source}: {field} is not of type 'string'"
            )));
        };
        let len = s.chars().count();
        if len < min_len {
            return Err(manifest_err(format!("{source}: {field} is too short")));
        }
        if let Some(mx) = max_len {
            if len > mx {
                return Err(manifest_err(format!("{source}: {field} is too long")));
            }
        }
        Ok(())
    }

    fn check_int_bounds(
        val: &Value,
        min_v: i64,
        max_v: Option<i64>,
        source: &str,
        field: &str,
    ) -> TailResult<i64> {
        let Some(n) = json_int(val) else {
            return Err(manifest_err(format!(
                "{source}: {field} is not of type 'integer'"
            )));
        };
        if n < min_v {
            return Err(manifest_err(format!(
                "{source}: {field} is less than the minimum of {min_v}"
            )));
        }
        if let Some(mx) = max_v {
            if n > mx {
                return Err(manifest_err(format!(
                    "{source}: {field} is greater than the maximum of {mx}"
                )));
            }
        }
        Ok(n)
    }

    fn check_enum_str(val: &Value, allowed: &[&str], source: &str, field: &str) -> TailResult<()> {
        let Some(s) = val.as_str() else {
            return Err(manifest_err(format!("{source}: {field} is not valid")));
        };
        if !allowed.contains(&s) {
            return Err(manifest_err(format!(
                "{source}: {s:?} is not one of {allowed:?}"
            )));
        }
        Ok(())
    }

    fn validate_step(step: &Value, source: &str) -> TailResult<()> {
        let Some(obj) = step.as_object() else {
            return Err(manifest_err(format!(
                "{source}: step is not of type 'object'"
            )));
        };
        let Some(do_kind) = obj.get("do").and_then(Value::as_str) else {
            return Err(manifest_err(format!("{source}: step missing 'do'")));
        };
        match do_kind {
            "navigate" => {
                check_allowed_keys(obj, &["do", "url"], source)?;
                check_required_keys(obj, &["do", "url"], source)?;
                check_str_bounds(&obj["url"], 1, Some(2048), source, "url")?;
            }
            "ensure_auth" => {
                check_allowed_keys(obj, &["do"], source)?;
            }
            "fill" => {
                check_allowed_keys(obj, &["do", "value", "selector"], source)?;
                check_required_keys(obj, &["do", "value"], source)?;
                check_str_bounds(&obj["value"], 0, Some(4096), source, "value")?;
                if let Some(sel) = obj.get("selector") {
                    check_str_bounds(sel, 1, Some(512), source, "selector")?;
                }
            }
            "press" => {
                check_allowed_keys(obj, &["do", "keys", "selector"], source)?;
                check_required_keys(obj, &["do", "keys"], source)?;
                check_str_bounds(&obj["keys"], 1, Some(64), source, "keys")?;
                if let Some(sel) = obj.get("selector") {
                    check_str_bounds(sel, 0, Some(512), source, "selector")?;
                }
            }
            "click" => {
                check_allowed_keys(obj, &["do", "selector"], source)?;
                check_required_keys(obj, &["do", "selector"], source)?;
                check_str_bounds(&obj["selector"], 1, Some(512), source, "selector")?;
            }
            "wait" => {
                check_allowed_keys(
                    obj,
                    &["do", "selector", "condition", "timeout", "optional"],
                    source,
                )?;
                check_required_keys(obj, &["do", "selector"], source)?;
                check_str_bounds(&obj["selector"], 1, Some(512), source, "selector")?;
                if let Some(cond) = obj.get("condition") {
                    check_enum_str(cond, &["visible"], source, "condition")?;
                }
                if let Some(timeout) = obj.get("timeout") {
                    check_int_bounds(timeout, 1, Some(60), source, "timeout")?;
                }
                if let Some(opt) = obj.get("optional") {
                    if !opt.is_boolean() {
                        return Err(manifest_err(format!(
                            "{source}: optional is not of type 'boolean'"
                        )));
                    }
                }
            }
            "paginate" => {
                check_allowed_keys(
                    obj,
                    &["do", "mode", "amount", "times_from_param", "max_times"],
                    source,
                )?;
                check_required_keys(obj, &["do", "mode"], source)?;
                check_enum_str(&obj["mode"], &["scroll"], source, "mode")?;
                if let Some(amount) = obj.get("amount") {
                    check_int_bounds(amount, 100, Some(5000), source, "amount")?;
                }
                if let Some(tfp) = obj.get("times_from_param") {
                    check_str_bounds(tfp, 1, None, source, "times_from_param")?;
                }
                if let Some(mt) = obj.get("max_times") {
                    check_int_bounds(mt, 1, Some(8), source, "max_times")?;
                }
            }
            "research" => {
                check_allowed_keys(
                    obj,
                    &[
                        "do",
                        "url",
                        "max_chars",
                        "max_chars_from_param",
                        "max_scrolls",
                        "max_pages",
                        "max_pages_from_param",
                        "pagination",
                    ],
                    source,
                )?;
                check_required_keys(obj, &["do", "url"], source)?;
                check_str_bounds(&obj["url"], 1, Some(4096), source, "url")?;
                if let Some(v) = obj.get("max_chars") {
                    check_int_bounds(v, 1000, Some(200_000), source, "max_chars")?;
                }
                if let Some(v) = obj.get("max_chars_from_param") {
                    check_str_bounds(v, 1, None, source, "max_chars_from_param")?;
                }
                if let Some(v) = obj.get("max_scrolls") {
                    check_int_bounds(v, 0, Some(8), source, "max_scrolls")?;
                }
                if let Some(v) = obj.get("max_pages") {
                    check_int_bounds(v, 1, Some(8), source, "max_pages")?;
                }
                if let Some(v) = obj.get("max_pages_from_param") {
                    check_str_bounds(v, 1, None, source, "max_pages_from_param")?;
                }
                if let Some(v) = obj.get("pagination") {
                    check_enum_str(v, &["auto", "none"], source, "pagination")?;
                }
            }
            "extract" => {
                check_allowed_keys(obj, &["do", "js", "args_from_params", "into"], source)?;
                check_required_keys(obj, &["do", "js", "into"], source)?;
                check_str_bounds(&obj["js"], 1, Some(8192), source, "js")?;
                check_enum_str(
                    &obj["into"],
                    &["candidates", "fields", "payload"],
                    source,
                    "into",
                )?;
                if let Some(afp) = obj.get("args_from_params") {
                    let Some(arr) = afp.as_array() else {
                        return Err(manifest_err(format!(
                            "{source}: args_from_params is not of type 'array'"
                        )));
                    };
                    if arr.len() > 8 {
                        return Err(manifest_err(format!(
                            "{source}: args_from_params exceeds maxItems 8"
                        )));
                    }
                    for item in arr {
                        check_str_bounds(item, 1, Some(64), source, "args_from_params item")?;
                    }
                }
            }
            "normalize" => {
                check_allowed_keys(
                    obj,
                    &[
                        "do",
                        "kind",
                        "query_from_param",
                        "limit_from_param",
                        "limit_max",
                        "source_name",
                        "max_chars_from_param",
                        "max_chars_default",
                        "data_field",
                        "coverage_scope",
                        "max_output_bytes",
                        "fields",
                    ],
                    source,
                )?;
                check_required_keys(obj, &["do", "kind"], source)?;
                check_enum_str(
                    &obj["kind"],
                    &["search_records", "detail", "json_payload"],
                    source,
                    "kind",
                )?;
                if let Some(v) = obj.get("query_from_param") {
                    check_str_bounds(v, 1, None, source, "query_from_param")?;
                }
                if let Some(v) = obj.get("limit_from_param") {
                    check_str_bounds(v, 1, None, source, "limit_from_param")?;
                }
                if let Some(v) = obj.get("limit_max") {
                    check_int_bounds(v, 1, Some(100), source, "limit_max")?;
                }
                if let Some(v) = obj.get("source_name") {
                    check_str_bounds(v, 0, Some(128), source, "source_name")?;
                }
                if let Some(v) = obj.get("max_chars_from_param") {
                    check_str_bounds(v, 1, None, source, "max_chars_from_param")?;
                }
                if let Some(v) = obj.get("max_chars_default") {
                    check_int_bounds(v, 1000, Some(200_000), source, "max_chars_default")?;
                }
                if let Some(v) = obj.get("data_field") {
                    check_str_bounds(v, 0, Some(64), source, "data_field")?;
                }
                if let Some(v) = obj.get("coverage_scope") {
                    check_str_bounds(v, 0, Some(128), source, "coverage_scope")?;
                }
                if let Some(v) = obj.get("max_output_bytes") {
                    check_int_bounds(v, 1024, Some(262_144), source, "max_output_bytes")?;
                }
                if let Some(fields_val) = obj.get("fields") {
                    let Some(fields_obj) = fields_val.as_object() else {
                        return Err(manifest_err(format!(
                            "{source}: fields is not of type 'object'"
                        )));
                    };
                    if fields_obj.len() > 16 {
                        return Err(manifest_err(format!(
                            "{source}: fields exceeds maxProperties 16"
                        )));
                    }
                    for (fname, frule) in fields_obj {
                        if let Some(n) = json_int(frule) {
                            if !(1..=4096).contains(&n) {
                                return Err(manifest_err(format!(
                                    "{source}: field {fname:?} limit out of bounds"
                                )));
                            }
                        } else if let Some(rule_obj) = frule.as_object() {
                            check_allowed_keys(
                                rule_obj,
                                &["type", "max_items", "max_length"],
                                source,
                            )?;
                            check_required_keys(rule_obj, &["type"], source)?;
                            check_enum_str(&rule_obj["type"], &["list"], source, "field.type")?;
                            if let Some(mi) = rule_obj.get("max_items") {
                                check_int_bounds(mi, 1, Some(100), source, "max_items")?;
                            }
                            if let Some(ml) = rule_obj.get("max_length") {
                                check_int_bounds(ml, 1, Some(4096), source, "max_length")?;
                            }
                        } else {
                            return Err(manifest_err(format!(
                                "{source}: field {fname:?} rule is not valid"
                            )));
                        }
                    }
                }
            }
            "try" => {
                check_allowed_keys(obj, &["do", "steps"], source)?;
                check_required_keys(obj, &["do", "steps"], source)?;
                let Some(subs) = obj["steps"].as_array() else {
                    return Err(manifest_err(format!("{source}: try.steps must be array")));
                };
                if subs.is_empty() || subs.len() > 16 {
                    return Err(manifest_err(format!(
                        "{source}: try.steps count out of range (1..=16)"
                    )));
                }
                for sub in subs {
                    validate_step(sub, source)?;
                }
            }
            other => {
                return Err(manifest_err(format!(
                    "{source}: unknown step type {other:?}"
                )));
            }
        }
        Ok(())
    }

    fn check_draft202012_schema(schema: &Value) -> Result<(), String> {
        const VALID_TYPES: &[&str] = &[
            "array", "boolean", "integer", "null", "number", "object", "string",
        ];
        if schema.is_boolean() {
            return Ok(());
        }
        let Some(obj) = schema.as_object() else {
            return Err("schema must be an object or boolean".into());
        };
        if let Some(t) = obj.get("type") {
            if let Some(s) = t.as_str() {
                if !VALID_TYPES.contains(&s) {
                    return Err(format!("{s:?} is not a valid JSON Schema type"));
                }
            } else if let Some(arr) = t.as_array() {
                if arr.is_empty() {
                    return Err("type array must be non-empty".into());
                }
                let mut seen = HashSet::new();
                for item in arr {
                    let Some(s) = item.as_str() else {
                        return Err("type array elements must be strings".into());
                    };
                    if !VALID_TYPES.contains(&s) {
                        return Err(format!("{s:?} is not a valid JSON Schema type"));
                    }
                    if !seen.insert(s) {
                        return Err(format!("duplicate type {s:?}"));
                    }
                }
            } else {
                return Err("'type' must be a string or array of strings".into());
            }
        }
        for key in ["minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum"] {
            if let Some(v) = obj.get(key) {
                if json_num(v).is_none() {
                    return Err(format!("{v} is not of type 'number' for {key:?}"));
                }
            }
        }
        if let Some(v) = obj.get("multipleOf") {
            match json_num(v) {
                Some(n) if n > 0.0 => {}
                _ => return Err("'multipleOf' must be a positive number".into()),
            }
        }
        for key in [
            "minLength",
            "maxLength",
            "minItems",
            "maxItems",
            "minProperties",
            "maxProperties",
            "minContains",
            "maxContains",
        ] {
            if let Some(v) = obj.get(key) {
                match json_int(v) {
                    Some(n) if n >= 0 => {}
                    _ => return Err(format!("{key:?} must be a non-negative integer")),
                }
            }
        }
        for key in ["uniqueItems", "deprecated", "readOnly", "writeOnly"] {
            if let Some(v) = obj.get(key) {
                if !v.is_boolean() {
                    return Err(format!("{key:?} must be a boolean"));
                }
            }
        }
        for key in ["title", "description", "$id", "$ref", "$schema", "format"] {
            if let Some(v) = obj.get(key) {
                if !v.is_string() {
                    return Err(format!("{key:?} must be a string"));
                }
            }
        }
        if let Some(v) = obj.get("pattern") {
            let Some(p) = v.as_str() else {
                return Err("'pattern' must be a string".into());
            };
            if Regex::new(p).is_err() {
                return Err(format!("invalid regex pattern {p:?}"));
            }
        }
        if let Some(v) = obj.get("enum") {
            if !v.is_array() {
                return Err("'enum' must be an array".into());
            }
        }
        if let Some(v) = obj.get("required") {
            let Some(arr) = v.as_array() else {
                return Err("'required' must be an array".into());
            };
            let mut seen = HashSet::new();
            for item in arr {
                let Some(s) = item.as_str() else {
                    return Err("'required' entries must be strings".into());
                };
                if !seen.insert(s) {
                    return Err(format!("duplicate required property {s:?}"));
                }
            }
        }
        if let Some(v) = obj.get("dependentRequired") {
            let Some(map) = v.as_object() else {
                return Err("'dependentRequired' must be an object".into());
            };
            for arr_v in map.values() {
                let Some(arr) = arr_v.as_array() else {
                    return Err("'dependentRequired' values must be arrays of strings".into());
                };
                if !arr.iter().all(Value::is_string) {
                    return Err("'dependentRequired' values must be arrays of strings".into());
                }
            }
        }
        for map_key in [
            "properties",
            "patternProperties",
            "$defs",
            "dependentSchemas",
        ] {
            if let Some(v) = obj.get(map_key) {
                let Some(map) = v.as_object() else {
                    return Err(format!("{map_key:?} must be an object"));
                };
                for sub in map.values() {
                    check_draft202012_schema(sub)?;
                }
            }
        }
        for single_key in [
            "additionalProperties",
            "items",
            "contains",
            "not",
            "if",
            "then",
            "else",
            "propertyNames",
            "unevaluatedProperties",
            "unevaluatedItems",
        ] {
            if let Some(sub) = obj.get(single_key) {
                check_draft202012_schema(sub)?;
            }
        }
        for list_key in ["allOf", "anyOf", "oneOf", "prefixItems"] {
            if let Some(v) = obj.get(list_key) {
                let Some(arr) = v.as_array() else {
                    return Err(format!("{list_key:?} must be an array"));
                };
                if arr.is_empty() {
                    return Err(format!("{list_key:?} must be non-empty"));
                }
                for sub in arr {
                    check_draft202012_schema(sub)?;
                }
            }
        }
        Ok(())
    }

    fn validate_manifest_schema(raw: &Map<String, Value>, source: &str) -> TailResult<()> {
        check_allowed_keys(
            raw,
            &[
                "pack",
                "id",
                "name",
                "version",
                "routing_hint",
                "domains",
                "aliases",
                "auth",
                "operations",
            ],
            source,
        )?;
        check_required_keys(
            raw,
            &["pack", "id", "name", "domains", "operations"],
            source,
        )?;
        if raw["pack"].as_str() != Some("tofu.site-pack/v1") {
            return Err(manifest_err(format!(
                "{source}: 'tofu.site-pack/v1' was expected for 'pack'"
            )));
        }
        let id = raw["id"]
            .as_str()
            .ok_or_else(|| manifest_err(format!("{source}: id is not of type 'string'")))?;
        if !pack_id_re().is_match(id) {
            return Err(manifest_err(format!(
                "{source}: {id:?} does not match pack id pattern"
            )));
        }
        check_str_bounds(&raw["name"], 1, Some(128), source, "name")?;
        if let Some(v) = raw.get("version") {
            check_int_bounds(v, 1, None, source, "version")?;
        }
        if let Some(v) = raw.get("routing_hint") {
            check_str_bounds(v, 0, Some(200), source, "routing_hint")?;
        }
        let domains = raw["domains"]
            .as_array()
            .ok_or_else(|| manifest_err(format!("{source}: domains must be an array")))?;
        if domains.is_empty() || domains.len() > 16 {
            return Err(manifest_err(format!(
                "{source}: domains length out of bounds (1..=16)"
            )));
        }
        for d in domains {
            check_str_bounds(d, 1, Some(253), source, "domain")?;
        }
        if let Some(aliases_val) = raw.get("aliases") {
            let aliases = aliases_val
                .as_array()
                .ok_or_else(|| manifest_err(format!("{source}: aliases must be an array")))?;
            if aliases.len() > 16 {
                return Err(manifest_err(format!(
                    "{source}: aliases exceeds maxItems 16"
                )));
            }
            for a in aliases {
                check_str_bounds(a, 1, Some(64), source, "alias")?;
            }
        }
        if let Some(auth_val) = raw.get("auth") {
            let auth = auth_val
                .as_object()
                .ok_or_else(|| manifest_err(format!("{source}: auth must be an object")))?;
            check_allowed_keys(
                auth,
                &[
                    "login_url",
                    "label",
                    "aliases",
                    "access_strategy",
                    "domain",
                    "project",
                    "risk_notice",
                    "risk_note_key",
                    "fields",
                ],
                source,
            )?;
            check_required_keys(auth, &["login_url"], source)?;
            check_str_bounds(&auth["login_url"], 1, Some(2048), source, "auth.login_url")?;
            if let Some(v) = auth.get("label") {
                check_str_bounds(v, 0, Some(128), source, "auth.label")?;
            }
            if let Some(v) = auth.get("aliases") {
                let arr = v
                    .as_array()
                    .ok_or_else(|| manifest_err(format!("{source}: auth.aliases must be array")))?;
                if arr.len() > 16 {
                    return Err(manifest_err(format!(
                        "{source}: auth.aliases exceeds maxItems 16"
                    )));
                }
                for item in arr {
                    check_str_bounds(item, 1, Some(253), source, "auth.aliases item")?;
                }
            }
            if let Some(v) = auth.get("access_strategy") {
                check_enum_str(
                    v,
                    &["browser_first", "cookies_replay", "public"],
                    source,
                    "auth.access_strategy",
                )?;
            }
            if let Some(v) = auth.get("domain") {
                check_str_bounds(v, 1, Some(253), source, "auth.domain")?;
            }
            if let Some(v) = auth.get("project") {
                if !v.is_boolean() {
                    return Err(manifest_err(format!(
                        "{source}: auth.project is not of type 'boolean'"
                    )));
                }
            }
            if let Some(v) = auth.get("risk_notice") {
                check_str_bounds(v, 0, Some(512), source, "auth.risk_notice")?;
            }
            if let Some(v) = auth.get("risk_note_key") {
                check_str_bounds(v, 0, Some(128), source, "auth.risk_note_key")?;
            }
            if let Some(v) = auth.get("fields") {
                let arr = v
                    .as_array()
                    .ok_or_else(|| manifest_err(format!("{source}: auth.fields must be array")))?;
                if arr.len() > 64 {
                    return Err(manifest_err(format!(
                        "{source}: auth.fields exceeds maxItems 64"
                    )));
                }
                for item in arr {
                    let fobj = item.as_object().ok_or_else(|| {
                        manifest_err(format!("{source}: auth.fields item must be object"))
                    })?;
                    check_allowed_keys(fobj, &["name", "importance"], source)?;
                    check_required_keys(fobj, &["name", "importance"], source)?;
                    check_str_bounds(&fobj["name"], 1, Some(128), source, "auth.fields.name")?;
                    check_enum_str(
                        &fobj["importance"],
                        &["required", "recommended", "optional"],
                        source,
                        "auth.fields.importance",
                    )?;
                }
            }
        }
        let ops = raw["operations"]
            .as_array()
            .ok_or_else(|| manifest_err(format!("{source}: operations must be an array")))?;
        if ops.is_empty() || ops.len() > 16 {
            return Err(manifest_err(format!(
                "{source}: operations length out of bounds (1..=16)"
            )));
        }
        for op_val in ops {
            let op = op_val
                .as_object()
                .ok_or_else(|| manifest_err(format!("{source}: operation must be an object")))?;
            check_allowed_keys(
                op,
                &[
                    "name",
                    "description",
                    "access",
                    "input_schema",
                    "output_schema",
                    "session",
                    "window_mode",
                    "timeout",
                    "min_interval_s",
                    "cooldown_s",
                    "steps",
                ],
                source,
            )?;
            check_required_keys(op, &["name", "description", "steps"], source)?;
            let name = op["name"]
                .as_str()
                .ok_or_else(|| manifest_err(format!("{source}: operation name must be string")))?;
            if !op_name_re().is_match(name) {
                return Err(manifest_err(format!(
                    "{source}: operation name {name:?} does not match pattern"
                )));
            }
            check_str_bounds(&op["description"], 1, Some(512), source, "description")?;
            if let Some(v) = op.get("access") {
                check_enum_str(v, &["read", "write"], source, "access")?;
            }
            if let Some(v) = op.get("input_schema") {
                let s_obj = v.as_object().ok_or_else(|| {
                    manifest_err(format!("{source}: input_schema must be an object"))
                })?;
                if let Some(t) = s_obj.get("type") {
                    if t.as_str() != Some("object") {
                        return Err(manifest_err(format!(
                            "{source}: input_schema.type must be 'object'"
                        )));
                    }
                }
            }
            if let Some(v) = op.get("output_schema") {
                let s_obj = v.as_object().ok_or_else(|| {
                    manifest_err(format!("{source}: output_schema must be an object"))
                })?;
                if !s_obj.is_empty() {
                    let Some(t) = s_obj.get("type").and_then(Value::as_str) else {
                        return Err(manifest_err(format!(
                            "{source}: output_schema requires valid root type"
                        )));
                    };
                    if !matches!(
                        t,
                        "object" | "array" | "string" | "number" | "integer" | "boolean"
                    ) {
                        return Err(manifest_err(format!(
                            "{source}: output_schema.type {t:?} is not allowed"
                        )));
                    }
                }
            }
            if let Some(v) = op.get("session") {
                check_enum_str(v, &["ephemeral", "persistent"], source, "session")?;
            }
            if let Some(v) = op.get("window_mode") {
                check_enum_str(
                    v,
                    &["background", "active", "current"],
                    source,
                    "window_mode",
                )?;
            }
            if let Some(v) = op.get("timeout") {
                check_int_bounds(v, 1, Some(300), source, "timeout")?;
            }
            if let Some(v) = op.get("min_interval_s") {
                check_int_bounds(v, 0, Some(60), source, "min_interval_s")?;
            }
            if let Some(v) = op.get("cooldown_s") {
                check_int_bounds(v, 0, Some(600), source, "cooldown_s")?;
            }
            let steps = op["steps"]
                .as_array()
                .ok_or_else(|| manifest_err(format!("{source}: steps must be an array")))?;
            if steps.is_empty() || steps.len() > 32 {
                return Err(manifest_err(format!(
                    "{source}: steps length out of bounds (1..=32)"
                )));
            }
            for step in steps {
                validate_step(step, source)?;
            }
        }
        Ok(())
    }

    fn check_semantics(raw: &Map<String, Value>, source: &str) -> TailResult<()> {
        let auth = raw.get("auth").and_then(Value::as_object);
        let has_auth_login = auth.and_then(|a| a.get("login_url")).is_some_and(py_truthy);
        let mut seen_ops: HashSet<String> = HashSet::new();
        for op_val in raw
            .get("operations")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[])
        {
            let Some(op) = op_val.as_object() else {
                continue;
            };
            let name = op.get("name").and_then(Value::as_str).unwrap_or("");
            if !seen_ops.insert(name.to_owned()) {
                return Err(manifest_err(format!(
                    "{source}: duplicate operation {}",
                    py_str_repr(name)
                )));
            }
            let where_str = format!("{source}: operation {}", py_str_repr(name));
            for key in ["input_schema", "output_schema"] {
                let schema = match op.get(key) {
                    Some(v) if py_truthy(v) => v.clone(),
                    _ => json!({"type": "object"}),
                };
                if py_json_dumps(&schema, false, true, false).chars().count()
                    > MAX_INLINE_SCHEMA_CHARS
                {
                    return Err(manifest_err(format!(
                        "{where_str}: {key} exceeds the inline schema budget"
                    )));
                }
                if let Err(err) = check_draft202012_schema(&schema) {
                    return Err(manifest_err(format!("{where_str}: invalid {key}: {err}")));
                }
            }
            let params: HashSet<String> = op
                .get("input_schema")
                .and_then(Value::as_object)
                .and_then(|s| s.get("properties"))
                .and_then(Value::as_object)
                .map(|p| p.keys().cloned().collect())
                .unwrap_or_default();
            let access = op
                .get("access")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("read");
            let steps = walk_steps(
                op.get("steps")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
            );
            let kinds: HashSet<String> = steps
                .iter()
                .filter_map(|s| s.get("do").and_then(Value::as_str).map(str::to_owned))
                .collect();
            let extracted_slots: HashSet<String> = steps
                .iter()
                .filter(|s| s.get("do").and_then(Value::as_str) == Some("extract"))
                .filter_map(|s| s.get("into").and_then(Value::as_str).map(str::to_owned))
                .collect();

            if kinds.contains("ensure_auth") && !has_auth_login {
                return Err(manifest_err(format!(
                    "{where_str}: ensure_auth requires the pack auth section"
                )));
            }
            if kinds.contains("click") && access != "write" {
                return Err(manifest_err(format!(
                    "{where_str}: click is a mutation and requires access=\"write\""
                )));
            }
            for step in &steps {
                let do_kind = step.get("do").and_then(Value::as_str).unwrap_or("");
                let mut referenced: BTreeSet<String> = BTreeSet::new();
                if matches!(do_kind, "navigate" | "research") {
                    for p in template_params(step.get("url").and_then(Value::as_str).unwrap_or(""))
                    {
                        referenced.insert(p);
                    }
                } else if do_kind == "fill" {
                    for p in
                        template_params(step.get("value").and_then(Value::as_str).unwrap_or(""))
                    {
                        referenced.insert(p);
                    }
                } else if do_kind == "extract" {
                    if let Some(afp) = step.get("args_from_params").and_then(Value::as_array) {
                        for p in afp.iter().filter_map(Value::as_str) {
                            referenced.insert(p.to_owned());
                        }
                    }
                }
                for key in [
                    "times_from_param",
                    "query_from_param",
                    "limit_from_param",
                    "max_chars_from_param",
                    "max_pages_from_param",
                ] {
                    if let Some(p) = step
                        .get(key)
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        referenced.insert(p.to_owned());
                    }
                }
                let unknown: Vec<String> = referenced
                    .into_iter()
                    .filter(|p| !params.contains(p))
                    .collect();
                if !unknown.is_empty() {
                    return Err(manifest_err(format!(
                        "{where_str}: step {do_kind} references params not in input_schema: {}",
                        unknown.join(", ")
                    )));
                }
            }
            for step in &steps {
                if step.get("do").and_then(Value::as_str) != Some("normalize") {
                    continue;
                }
                let kind = step.get("kind").and_then(Value::as_str).unwrap_or("");
                if kind == "search_records" {
                    for key in ["query_from_param", "limit_from_param", "source_name"] {
                        if !step.get(key).is_some_and(py_truthy) {
                            return Err(manifest_err(format!(
                                "{where_str}: search_records normalize requires {key}"
                            )));
                        }
                    }
                }
                if kind == "detail"
                    && step.as_object().is_some_and(|o| o.contains_key("fields"))
                    && !extracted_slots.contains("fields")
                {
                    return Err(manifest_err(format!(
                        "{where_str}: detail fields require an extract into \"fields\" step"
                    )));
                }
                if kind == "json_payload"
                    && !extracted_slots.contains("payload")
                    && !kinds.contains("research")
                {
                    return Err(manifest_err(format!(
                        "{where_str}: json_payload normalize requires an extract into \"payload\" or a research step"
                    )));
                }
            }
        }
        Ok(())
    }

    fn str_field(obj: &Map<String, Value>, key: &str) -> String {
        match obj.get(key) {
            Some(v) if py_truthy(v) => py_str(v),
            _ => String::new(),
        }
    }

    fn parse_manifest(raw: &Value, source: &str) -> TailResult<Value> {
        let Some(obj) = raw.as_object() else {
            return Err(manifest_err(format!(
                "{source}: pack file must be a JSON object"
            )));
        };
        validate_manifest_schema(obj, source)?;
        check_semantics(obj, source)?;

        let auth_val = match obj.get("auth").and_then(Value::as_object) {
            Some(a) if !a.is_empty() => json!({
                "login_url": a["login_url"].as_str().unwrap_or(""),
                "label": str_field(a, "label"),
                "aliases": a.get("aliases").cloned().unwrap_or_else(|| json!([])),
                "access_strategy": a
                    .get("access_strategy")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("browser_first"),
                "risk_notice": str_field(a, "risk_notice"),
                "risk_note_key": str_field(a, "risk_note_key"),
                "fields": a.get("fields").cloned().unwrap_or_else(|| json!([])),
                "domain": str_field(a, "domain"),
                "project": a.get("project").is_none_or(py_truthy),
            }),
            _ => Value::Null,
        };

        let mut operations = Vec::new();
        for op_val in obj["operations"].as_array().expect("validated array") {
            let op = op_val.as_object().expect("validated object");
            let steps = prepare_steps(op["steps"].as_array().expect("validated steps"));
            let authored_input = match op.get("input_schema") {
                Some(v) if py_truthy(v) => v.clone(),
                _ => json!({"type": "object"}),
            };
            let input_schema = operation_input_schema(&authored_input, &steps);
            let output_schema = match op.get("output_schema") {
                Some(v) if py_truthy(v) => v.clone(),
                _ => json!({"type": "object"}),
            };
            let access = op
                .get("access")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("read");
            let session = op
                .get("session")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("ephemeral");
            let window_mode = op
                .get("window_mode")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("background");
            let timeout = op
                .get("timeout")
                .filter(|v| py_truthy(v))
                .and_then(as_i64_loose)
                .unwrap_or(30);
            let min_interval_s = op
                .get("min_interval_s")
                .filter(|v| py_truthy(v))
                .and_then(as_i64_loose)
                .unwrap_or(0);
            let cooldown_s = op
                .get("cooldown_s")
                .filter(|v| py_truthy(v))
                .and_then(as_i64_loose)
                .unwrap_or(0);

            operations.push(json!({
                "name": op["name"],
                "description": op["description"],
                "access": access,
                "input_schema": input_schema,
                "output_schema": output_schema,
                "session": session,
                "window_mode": window_mode,
                "timeout": timeout,
                "min_interval_s": min_interval_s,
                "cooldown_s": cooldown_s,
                "steps": Value::Array(steps),
            }));
        }

        let version = obj
            .get("version")
            .filter(|v| py_truthy(v))
            .and_then(as_i64_loose)
            .unwrap_or(1);

        Ok(json!({
            "id": obj["id"],
            "name": obj["name"],
            "version": version,
            "routing_hint": str_field(obj, "routing_hint"),
            "domains": obj["domains"],
            "aliases": obj.get("aliases").cloned().unwrap_or_else(|| json!([])),
            "auth": auth_val,
            "operations": operations,
            "source_path": source,
        }))
    }

    fn parse_manifest_op(payload: &Value) -> TailResult<Value> {
        let raw = payload.get("raw").unwrap_or(&Value::Null);
        let source = get_str(payload, "source");
        parse_manifest(raw, source)
    }

    // ── Interpreter helpers ─────────────────────────────────────────

    fn operation_capabilities_op(payload: &Value) -> Vec<String> {
        let raw_steps = opt_arr(payload, "steps").unwrap_or(&[]);
        let steps = walk_steps(raw_steps);
        let research_caps: Vec<String> = opt_arr(payload, "research_capabilities")
            .unwrap_or(&[])
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        let supplied = steps
            .iter()
            .any(|s| s.get("do").and_then(Value::as_str) == Some("research"));
        let mut caps: Vec<String> = Vec::new();
        let mut push_cap = |cap: &str| {
            if !caps.iter().any(|c| c == cap) {
                caps.push(cap.to_owned());
            }
        };
        for step in &steps {
            let do_kind = step.get("do").and_then(Value::as_str).unwrap_or("");
            match do_kind {
                "navigate" => push_cap("tabs"),
                "fill" => push_cap("fill"),
                "press" => push_cap("press"),
                "click" => push_cap("click"),
                "wait" => push_cap("wait"),
                "paginate" => push_cap("scroll"),
                "research" => {
                    for cap in &research_caps {
                        push_cap(cap);
                    }
                }
                "extract" => push_cap("execute"),
                "normalize"
                    if !supplied
                        && step.get("kind").and_then(Value::as_str) != Some("json_payload") =>
                {
                    push_cap("read");
                    push_cap("snapshot");
                }
                _ => {}
            }
        }
        caps
    }

    fn truncate_fields(declared: &Map<String, Value>, raw: &Value) -> Value {
        let empty = Map::new();
        let raw_obj = raw.as_object().unwrap_or(&empty);
        let mut out = Map::new();
        for (name, rule) in declared {
            if let Some(max_len) = json_int(rule).and_then(|n| usize::try_from(n).ok()) {
                let text = match raw_obj.get(name) {
                    Some(v) if py_truthy(v) => py_str(v),
                    _ => String::new(),
                };
                out.insert(name.clone(), Value::String(chars_prefix(&text, max_len)));
            } else {
                let rule_obj = rule.as_object();
                let max_length = rule_obj
                    .and_then(|r| r.get("max_length"))
                    .filter(|v| py_truthy(v))
                    .and_then(as_i64_loose)
                    .and_then(|n| usize::try_from(n).ok())
                    .unwrap_or(4096);
                let max_items = rule_obj
                    .and_then(|r| r.get("max_items"))
                    .filter(|v| py_truthy(v))
                    .and_then(as_i64_loose)
                    .and_then(|n| usize::try_from(n).ok())
                    .unwrap_or(100);
                let items = raw_obj
                    .get(name)
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let truncated: Vec<Value> = items
                    .iter()
                    .take(max_items)
                    .map(|v| Value::String(chars_prefix(&py_str(v), max_length)))
                    .collect();
                out.insert(name.clone(), Value::Array(truncated));
            }
        }
        Value::Object(out)
    }

    fn truncate_fields_op(payload: &Value) -> Value {
        let empty = Map::new();
        let declared = opt_obj(payload, "declared").unwrap_or(&empty);
        let raw = payload.get("raw").unwrap_or(&Value::Null);
        truncate_fields(declared, raw)
    }

    fn plan_step_op(payload: &Value) -> TailResult<Value> {
        let step = payload
            .get("step")
            .ok_or_else(|| TailError::value("missing step"))?;
        let step_obj = step
            .as_object()
            .ok_or_else(|| TailError::value("step must be an object"))?;
        let empty = Map::new();
        let params = opt_obj(payload, "params").unwrap_or(&empty);
        let slots = opt_obj(payload, "slots").unwrap_or(&empty);
        let access = opt_str(payload, "access").unwrap_or("read");
        let mutation_read = access == "read";
        let do_kind = step_obj.get("do").and_then(Value::as_str).unwrap_or("");

        match do_kind {
            "navigate" => {
                let url = render_template(
                    step_obj.get("url").and_then(Value::as_str).unwrap_or(""),
                    params,
                );
                Ok(json!({"action": "navigate", "url": url}))
            }
            "ensure_auth" => Ok(json!({"action": "ensure_auth"})),
            "fill" => {
                let value = render_value(
                    step_obj.get("value").and_then(Value::as_str).unwrap_or(""),
                    params,
                );
                let selector = step_obj
                    .get("selector")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                Ok(json!({
                    "action": "fill",
                    "value": value,
                    "selector": selector,
                    "trusted_read": mutation_read,
                }))
            }
            "press" => {
                let keys = step_obj.get("keys").and_then(Value::as_str).unwrap_or("");
                let selector = step_obj
                    .get("selector")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                Ok(json!({
                    "action": "press",
                    "keys": keys,
                    "selector": selector,
                    "trusted_read": mutation_read,
                }))
            }
            "click" => {
                let selector = step_obj
                    .get("selector")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                Ok(json!({
                    "action": "click",
                    "selector": selector,
                    "trusted_read": false,
                }))
            }
            "try" => Ok(json!({
                "action": "try",
                "steps": step_obj.get("steps").cloned().unwrap_or_else(|| json!([])),
            })),
            "wait" => Ok(json!({
                "action": "wait",
                "selector": step_obj.get("selector").cloned().unwrap_or_else(|| json!("")),
                "condition": step_obj.get("condition").cloned().unwrap_or_else(|| json!("visible")),
                "timeout": step_obj.get("timeout").cloned().unwrap_or_else(|| json!(10)),
                "optional": step_obj.get("optional").is_some_and(py_truthy),
            })),
            "paginate" => {
                let pages = parameter_value(step, params, "pages")?;
                let scroll_count = (pages - 1).max(0);
                let amount = step_obj
                    .get("amount")
                    .and_then(Value::as_i64)
                    .unwrap_or(1200);
                Ok(json!({
                    "action": "paginate",
                    "scroll_count": scroll_count,
                    "amount": amount,
                }))
            }
            "research" => {
                let url = render_template(
                    step_obj.get("url").and_then(Value::as_str).unwrap_or(""),
                    params,
                );
                let max_pages = parameter_value(step, params, "max_pages")?;
                let max_chars = parameter_value(step, params, "max_chars")?;
                Ok(json!({
                    "action": "research",
                    "url": url,
                    "max_pages": max_pages,
                    "max_chars": max_chars,
                    "max_scrolls": step_obj.get("max_scrolls").cloned().unwrap_or_else(|| json!(4)),
                    "pagination": step_obj.get("pagination").cloned().unwrap_or_else(|| json!("auto")),
                }))
            }
            "extract" => {
                let mut args_map = Map::new();
                if let Some(names) = step_obj.get("args_from_params").and_then(Value::as_array) {
                    for name_val in names {
                        if let Some(name) = name_val.as_str() {
                            if let Some(v) = params.get(name) {
                                args_map.insert(name.to_owned(), v.clone());
                            }
                        }
                    }
                }
                let args_val = if args_map.is_empty() {
                    Value::Null
                } else {
                    Value::Object(args_map)
                };
                Ok(json!({
                    "action": "extract",
                    "js": step_obj.get("js").cloned().unwrap_or_else(|| json!("")),
                    "args": args_val,
                    "into": step_obj.get("into").cloned().unwrap_or_else(|| json!("")),
                }))
            }
            "normalize" => {
                let kind = step_obj.get("kind").and_then(Value::as_str).unwrap_or("");
                if kind == "search_records" {
                    let q_param = step_obj
                        .get("query_from_param")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let query_raw = match params.get(q_param) {
                        Some(v) if py_truthy(v) => py_str(v),
                        _ => String::new(),
                    };
                    let query = crate::pycompat::py_strip(&query_raw).to_owned();
                    let limit = parameter_value(step, params, "limit")?;
                    let candidates = slots
                        .get("candidates")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let slot_payload = slots.get("payload").cloned().unwrap_or(Value::Null);
                    Ok(json!({
                        "action": "normalize_search_records",
                        "query": query,
                        "limit": limit,
                        "source_name": step_obj.get("source_name").cloned().unwrap_or_else(|| json!("")),
                        "candidates": candidates,
                        "payload": slot_payload,
                    }))
                } else if kind == "json_payload" {
                    Ok(json!({
                        "action": "normalize_json_payload",
                        "data_field": step_obj.get("data_field").cloned().unwrap_or_else(|| json!("data")),
                        "coverage_scope": step_obj.get("coverage_scope").cloned().unwrap_or_else(|| json!("requested_attributes")),
                        "max_output_bytes": step_obj.get("max_output_bytes").cloned().unwrap_or_else(|| json!(60000)),
                    }))
                } else {
                    let max_chars = parameter_value(step, params, "max_chars")?;
                    let has_payload = slots.get("payload").is_some_and(|v| !v.is_null());
                    if has_payload {
                        Ok(json!({
                            "action": "normalize_detail_payload",
                            "max_chars": max_chars,
                        }))
                    } else {
                        let declared = step_obj
                            .get("fields")
                            .and_then(Value::as_object)
                            .unwrap_or(&empty);
                        let raw_fields = slots.get("fields").unwrap_or(&Value::Null);
                        let fields = truncate_fields(declared, raw_fields);
                        let mut detail_params = params.clone();
                        detail_params.insert("max_chars".into(), json!(max_chars));
                        Ok(json!({
                            "action": "normalize_detail",
                            "params": Value::Object(detail_params),
                            "fields": fields,
                        }))
                    }
                }
            }
            other => Err(TailError::value(format!(
                "unknown step {}",
                py_str_repr(other)
            ))),
        }
    }

    // ── Loader layer merge & auth catalog ───────────────────────────

    fn merge_pack_layers_op(payload: &Value) -> Value {
        let max_packs = opt_i64(payload, "max_packs")
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(64);
        let entries = opt_arr(payload, "entries").unwrap_or(&[]);
        let mut packs: Map<String, Value> = Map::new();
        let mut warnings: Vec<String> = Vec::new();
        let mut debugs: Vec<String> = Vec::new();

        for entry in entries {
            let source = get_str(entry, "source");
            let filename = get_str(entry, "filename");
            let size = entry.get("size").and_then(Value::as_u64).unwrap_or(0);
            if size > MAX_PACK_FILE_BYTES {
                warnings.push(format!("[SitePacks] skipping oversized pack {filename}"));
                continue;
            }
            let Some(raw_text) = opt_str(entry, "raw_text") else {
                warnings.push(format!(
                    "[SitePacks] skipping unreadable pack {filename}: missing text"
                ));
                continue;
            };
            let raw_val = match serde_json::from_str::<Value>(raw_text) {
                Ok(v) => v,
                Err(err) => {
                    warnings.push(format!(
                        "[SitePacks] skipping unreadable pack {filename}: {err}"
                    ));
                    continue;
                }
            };
            match parse_manifest(&raw_val, source) {
                Ok(manifest) => {
                    let id = manifest
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    if packs.contains_key(&id) {
                        debugs.push(format!("[SitePacks] pack {id} overridden by {filename}"));
                    }
                    packs.insert(id, manifest);
                }
                Err(err) => {
                    warnings.push(format!(
                        "[SitePacks] skipping invalid pack {filename}: {}",
                        err.message
                    ));
                }
            }
        }

        if packs.len() > max_packs {
            warnings.push(format!(
                "[SitePacks] pack count {} exceeds {max_packs}; truncating",
                packs.len()
            ));
            let sorted: BTreeMap<String, Value> = packs.into_iter().collect();
            let mut trimmed = Map::new();
            for (k, v) in sorted.into_iter().take(max_packs) {
                trimmed.insert(k, v);
            }
            packs = trimmed;
        }

        json!({
            "packs": Value::Object(packs),
            "warnings": warnings,
            "debugs": debugs,
        })
    }

    fn pack_auth_catalog_op(payload: &Value) -> Value {
        let mut by_domain: Map<String, Value> = Map::new();
        for pack in opt_arr(payload, "packs").unwrap_or(&[]) {
            let Some(auth) = pack.get("auth").and_then(Value::as_object) else {
                continue;
            };
            if !auth.get("project").is_none_or(py_truthy) {
                continue;
            }
            let first_domain = pack
                .get("domains")
                .and_then(Value::as_array)
                .and_then(|d| d.first())
                .and_then(Value::as_str)
                .unwrap_or("");
            let domain = auth
                .get("domain")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(first_domain);
            let pack_name = pack.get("name").and_then(Value::as_str).unwrap_or("");
            let label = auth
                .get("label")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(pack_name);
            by_domain.insert(
                domain.to_owned(),
                json!({
                    "domain": domain,
                    "label": label,
                    "aliases": auth.get("aliases").cloned().unwrap_or_else(|| json!([])),
                    "access_strategy": auth.get("access_strategy").cloned().unwrap_or_else(|| json!("browser_first")),
                    "login_url": auth.get("login_url").cloned().unwrap_or_else(|| json!("")),
                    "risk_note_key": auth.get("risk_note_key").cloned().unwrap_or_else(|| json!("")),
                    "fields": auth.get("fields").cloned().unwrap_or_else(|| json!([])),
                }),
            );
        }
        Value::Array(by_domain.into_values().collect())
    }
}

// ============================================================================
// 5. lib/site_knowledge/*
// ============================================================================
mod site_knowledge {
    use serde_json::{json, Map, Value};
    use sha2::{Digest, Sha256};

    use crate::error::{TailError, TailResult};
    use crate::pycompat::{
        get_str, opt_obj, opt_str, py_json_dumps, py_str, py_strip, py_truthy, strict_int,
    };

    const NAMESPACE: &str = "site_knowledge.v1";

    pub fn dispatch(op: &str, payload: &Value) -> Option<TailResult<Value>> {
        match op {
            "contract" => Some(Ok(contract_schema())),
            "validate_scope" => Some(validate_scope_op(payload)),
            "build_payload" => Some(build_payload_op(payload)),
            "decode_row" => Some(decode_row_op(payload)),
            "prepare_commit" => Some(prepare_commit_op(payload)),
            "verify_commit_result" => Some(verify_commit_result_op(payload)),
            "extract_legacy_candidate" => Some(extract_legacy_candidate_op(payload)),
            _ => None,
        }
    }

    fn contract_schema() -> Value {
        json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$id": "https://tofu.local/contracts/site_knowledge_v1.schema.json",
            "title": "Owned learned site extraction rule",
            "description": "A verified rule belongs to one owner, tenant, browser and profile. The record CAS version fences publication; a null entry retires the rule without erasing that fence. Identity is not browser or model authorization.",
            "x-storage": {"namespace": NAMESPACE},
            "type": "object",
            "additionalProperties": false,
            "required": ["schema_version", "scope", "domain", "operation", "entry"],
            "properties": {
                "schema_version": {"const": 1},
                "scope": {"$ref": "#/$defs/scope"},
                "domain": {"type": "string", "minLength": 1},
                "operation": {"type": "string", "minLength": 1},
                "entry": {"oneOf": [{"type": "null"}, {"$ref": "#/$defs/entry"}]}
            },
            "$defs": {
                "scope": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["owner_user_id", "tenant_id", "client_id", "profile"],
                    "properties": {
                        "owner_user_id": {"type": "integer", "minimum": 1},
                        "tenant_id": {"type": ["string", "null"]},
                        "client_id": {"type": "string", "minLength": 1},
                        "profile": {"type": "string"}
                    }
                },
                "entry": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["extractor_js", "wait_selector", "scrolls", "verified_at", "verified_by", "evidence", "notes", "access"],
                    "properties": {
                        "extractor_js": {"type": "string", "pattern": "\\S", "maxLength": 6000},
                        "wait_selector": {"type": "string"},
                        "scrolls": {"type": "integer", "minimum": 0},
                        "verified_at": {"type": "number", "minimum": 0},
                        "verified_by": {"type": "string", "minLength": 1},
                        "evidence": {"type": "object"},
                        "notes": {"type": "string"},
                        "access": {"const": "read"}
                    }
                }
            }
        })
    }

    fn canonical_encode(value: &Value) -> String {
        py_json_dumps(value, true, false, true)
    }

    fn sha256_hex(s: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(s.as_bytes());
        hex::encode(hasher.finalize())
    }

    fn json_int_nonbool(val: &Value) -> Option<i64> {
        match val {
            Value::Number(n) => n.as_i64().or_else(|| {
                n.as_f64()
                    .filter(|f| {
                        f.is_finite()
                            && f.fract() == 0.0
                            && *f >= i64::MIN as f64
                            && *f <= i64::MAX as f64
                    })
                    .map(|f| f as i64)
            }),
            _ => None,
        }
    }

    fn json_num_nonbool(val: &Value) -> Option<f64> {
        match val {
            Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
            _ => None,
        }
    }

    fn validate_entry_schema(entry: &Value) -> Result<(), String> {
        let Some(obj) = entry.as_object() else {
            return Err("entry is not of type 'object'".into());
        };
        const REQUIRED: &[&str] = &[
            "extractor_js",
            "wait_selector",
            "scrolls",
            "verified_at",
            "verified_by",
            "evidence",
            "notes",
            "access",
        ];
        for key in obj.keys() {
            if !REQUIRED.contains(&key.as_str()) {
                return Err(format!("Additional properties are not allowed ({key:?})"));
            }
        }
        for key in REQUIRED {
            if !obj.contains_key(*key) {
                return Err(format!("'{key}' is a required property"));
            }
        }
        let Some(js) = obj["extractor_js"].as_str() else {
            return Err("extractor_js is not of type 'string'".into());
        };
        if !js.chars().any(|c| !c.is_whitespace()) {
            return Err("extractor_js does not match '\\S'".into());
        }
        if js.chars().count() > 6000 {
            return Err("extractor_js is too long (maxLength 6000)".into());
        }
        if !obj["wait_selector"].is_string() {
            return Err("wait_selector is not of type 'string'".into());
        }
        match json_int_nonbool(&obj["scrolls"]) {
            Some(n) if n >= 0 => {}
            _ => return Err("scrolls must be a non-negative integer".into()),
        }
        match json_num_nonbool(&obj["verified_at"]) {
            Some(n) if n >= 0.0 => {}
            _ => return Err("verified_at must be a non-negative number".into()),
        }
        let Some(vb) = obj["verified_by"].as_str() else {
            return Err("verified_by is not of type 'string'".into());
        };
        if vb.is_empty() {
            return Err("verified_by should be non-empty".into());
        }
        if !obj["evidence"].is_object() {
            return Err("evidence is not of type 'object'".into());
        }
        if !obj["notes"].is_string() {
            return Err("notes is not of type 'string'".into());
        }
        if obj["access"].as_str() != Some("read") {
            return Err("'read' was expected for access".into());
        }
        Ok(())
    }

    fn validate_document_schema(doc: &Value) -> Result<(), String> {
        let Some(obj) = doc.as_object() else {
            return Err("document is not of type 'object'".into());
        };
        const REQUIRED: &[&str] = &["schema_version", "scope", "domain", "operation", "entry"];
        for key in obj.keys() {
            if !REQUIRED.contains(&key.as_str()) {
                return Err(format!("Additional properties are not allowed ({key:?})"));
            }
        }
        for key in REQUIRED {
            if !obj.contains_key(*key) {
                return Err(format!("'{key}' is a required property"));
            }
        }
        if json_int_nonbool(&obj["schema_version"]) != Some(1) {
            return Err("1 was expected for schema_version".into());
        }
        let Some(scope) = obj["scope"].as_object() else {
            return Err("scope is not of type 'object'".into());
        };
        const SCOPE_KEYS: &[&str] = &["owner_user_id", "tenant_id", "client_id", "profile"];
        for key in scope.keys() {
            if !SCOPE_KEYS.contains(&key.as_str()) {
                return Err(format!(
                    "Additional properties are not allowed in scope ({key:?})"
                ));
            }
        }
        for key in SCOPE_KEYS {
            if !scope.contains_key(*key) {
                return Err(format!("'{key}' is a required property in scope"));
            }
        }
        match json_int_nonbool(&scope["owner_user_id"]) {
            Some(n) if n >= 1 => {}
            _ => return Err("owner_user_id must be integer >= 1".into()),
        }
        if !(scope["tenant_id"].is_string() || scope["tenant_id"].is_null()) {
            return Err("tenant_id must be string or null".into());
        }
        let Some(cid) = scope["client_id"].as_str() else {
            return Err("client_id must be a string".into());
        };
        if cid.is_empty() {
            return Err("client_id should be non-empty".into());
        }
        if !scope["profile"].is_string() {
            return Err("profile must be a string".into());
        }
        if !obj["domain"].as_str().is_some_and(|s| !s.is_empty()) {
            return Err("domain must be a non-empty string".into());
        }
        if !obj["operation"].as_str().is_some_and(|s| !s.is_empty()) {
            return Err("operation must be a non-empty string".into());
        }
        if !obj["entry"].is_null() {
            validate_entry_schema(&obj["entry"])?;
        }
        Ok(())
    }

    fn validate_scope_op(payload: &Value) -> TailResult<Value> {
        let owner_user_id = payload.get("owner_user_id").cloned().unwrap_or(Value::Null);
        let tenant_id = payload.get("tenant_id").cloned().unwrap_or(Value::Null);
        let Some(client_id) = opt_str(payload, "client_id") else {
            return Err(TailError::value(
                "Site knowledge requires a captured browser client",
            ));
        };
        if py_strip(client_id).is_empty() || client_id != py_strip(client_id) {
            return Err(TailError::value(
                "Site knowledge requires a captured browser client",
            ));
        }
        let Some(profile) = opt_str(payload, "profile") else {
            return Err(TailError::value(
                "Site knowledge requires a captured browser profile",
            ));
        };
        let scope = json!({
            "owner_user_id": owner_user_id,
            "tenant_id": tenant_id,
            "client_id": client_id,
            "profile": profile,
        });
        Ok(json!({"scope_json": canonical_encode(&scope)}))
    }

    fn build_identity(scope_json: &str, domain: &Value, operation: &Value) -> TailResult<Value> {
        let Some(dom) = domain.as_str() else {
            return Err(TailError::value(
                "Site knowledge requires canonical domain and operation identity",
            ));
        };
        let Some(op) = operation.as_str() else {
            return Err(TailError::value(
                "Site knowledge requires canonical domain and operation identity",
            ));
        };
        if dom.is_empty()
            || dom != py_strip(dom).to_lowercase()
            || op.is_empty()
            || op != py_strip(op)
        {
            return Err(TailError::value(
                "Site knowledge requires canonical domain and operation identity",
            ));
        }
        let scope: Value = serde_json::from_str(scope_json)
            .map_err(|e| TailError::value(format!("invalid scope_json: {e}")))?;
        Ok(json!({
            "schema_version": 1,
            "scope": scope,
            "domain": dom,
            "operation": op,
        }))
    }

    fn build_storage_payload(identity: &Value, owner_id: &Value) -> Value {
        json!({
            "namespace": NAMESPACE,
            "key": sha256_hex(&canonical_encode(identity)),
            "user_id": owner_id,
        })
    }

    fn build_payload_op(payload: &Value) -> TailResult<Value> {
        let scope_json = get_str(payload, "scope_json");
        let domain = payload.get("domain").unwrap_or(&Value::Null);
        let operation = payload.get("operation").unwrap_or(&Value::Null);
        let owner_id = payload.get("owner_id").unwrap_or(&Value::Null);
        let identity = build_identity(scope_json, domain, operation)?;
        let storage_payload = build_storage_payload(&identity, owner_id);
        Ok(json!({
            "identity": identity,
            "payload": storage_payload,
        }))
    }

    fn decode_row_op(payload: &Value) -> TailResult<Value> {
        let row = payload.get("row").unwrap_or(&Value::Null);
        let identity = payload
            .get("identity")
            .ok_or_else(|| TailError::value("missing identity"))?;
        if row.is_null() {
            return Ok(json!({"version": 0, "entry_json": "null"}));
        }
        let Some(row_obj) = row.as_object() else {
            return Err(TailError::value("Invalid site knowledge revision"));
        };
        let Some(version) = row_obj.get("version").and_then(strict_int) else {
            return Err(TailError::value("Invalid site knowledge revision"));
        };
        if version < 1 {
            return Err(TailError::value("Invalid site knowledge revision"));
        }
        let Some(value) = row_obj.get("value") else {
            return Err(TailError::value("Invalid site knowledge identity"));
        };
        let Some(val_obj) = value.as_object() else {
            return Err(TailError::value("Invalid site knowledge identity"));
        };
        let Some(id_obj) = identity.as_object() else {
            return Err(TailError::value("Invalid site knowledge identity"));
        };
        let mut projected = Map::new();
        for key in id_obj.keys() {
            projected.insert(
                key.clone(),
                val_obj.get(key).cloned().unwrap_or(Value::Null),
            );
        }
        if canonical_encode(&Value::Object(projected)) != canonical_encode(identity) {
            return Err(TailError::value("Invalid site knowledge identity"));
        }
        if let Err(err) = validate_document_schema(value) {
            return Err(TailError::value(format!(
                "Invalid site knowledge record: {err}"
            )));
        }
        let entry = val_obj.get("entry").unwrap_or(&Value::Null);
        Ok(json!({
            "version": version,
            "entry_json": canonical_encode(entry),
        }))
    }

    fn prepare_commit_op(payload: &Value) -> TailResult<Value> {
        let scope_json = get_str(payload, "scope_json");
        let owner_id = payload.get("owner_id").unwrap_or(&Value::Null);
        let domain = payload.get("domain").unwrap_or(&Value::Null);
        let operation = payload.get("operation").unwrap_or(&Value::Null);
        let require_entry = payload
            .get("require_entry")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let entry = payload.get("entry").cloned().unwrap_or(Value::Null);

        if require_entry {
            let valid = entry
                .as_object()
                .and_then(|e| e.get("extractor_js"))
                .filter(|v| py_truthy(v))
                .is_some_and(|v| !py_strip(&py_str(v)).is_empty());
            if !valid {
                return Err(TailError::value(
                    "A verified nonempty extractor is required",
                ));
            }
        }

        let Some(expected_version) = payload.get("expected_version").and_then(strict_int) else {
            return Err(TailError::value(
                "A nonnegative expected site knowledge revision is required",
            ));
        };
        if expected_version < 0 {
            return Err(TailError::value(
                "A nonnegative expected site knowledge revision is required",
            ));
        }

        let identity = build_identity(scope_json, domain, operation)?;
        let mut doc_map = identity.as_object().cloned().unwrap_or_default();
        doc_map.insert("entry".into(), entry);
        let document = Value::Object(doc_map);
        if let Err(err) = validate_document_schema(&document) {
            return Err(TailError::value(format!(
                "Invalid site knowledge record: {err}"
            )));
        }

        let entry_json = canonical_encode(document.get("entry").unwrap_or(&Value::Null));
        let storage_payload = build_storage_payload(&identity, owner_id);
        let digest_input = json!([storage_payload, expected_version, document]);
        let command_id = format!(
            "site-knowledge:{}",
            sha256_hex(&canonical_encode(&digest_input))
        );

        Ok(json!({
            "payload": storage_payload,
            "value": document,
            "expected_version": expected_version,
            "command_id": command_id,
            "entry_json": entry_json,
        }))
    }

    fn verify_commit_result_op(payload: &Value) -> TailResult<Value> {
        let expected_version = payload
            .get("expected_version")
            .and_then(strict_int)
            .ok_or_else(|| TailError::value("invalid expected_version"))?;
        let version = payload
            .get("result")
            .and_then(Value::as_object)
            .and_then(|r| r.get("version"))
            .and_then(strict_int);
        if version != Some(expected_version + 1) {
            return Err(TailError::value(
                "Site knowledge publication revision was not acknowledged",
            ));
        }
        Ok(json!({"version": expected_version + 1}))
    }

    fn extract_legacy_candidate_op(payload: &Value) -> TailResult<Value> {
        let domain = get_str(payload, "domain");
        let operation = opt_str(payload, "operation").unwrap_or("search");
        let verified_by = get_str(payload, "verified_by");
        let legacy = opt_obj(payload, "legacy");
        let site = legacy
            .and_then(|l| l.get(domain))
            .and_then(Value::as_object);
        let entry = site.and_then(|s| {
            if let Some(ops) = s.get("operations").and_then(Value::as_object) {
                ops.get(operation).and_then(Value::as_object)
            } else if operation == "search" {
                Some(s)
            } else {
                None
            }
        });
        let Some(entry_obj) = entry else {
            return Err(TailError::value("No legacy candidate for this operation"));
        };
        let has_js = entry_obj
            .get("extractor_js")
            .filter(|v| py_truthy(v))
            .is_some_and(|v| !py_strip(&py_str(v)).is_empty());
        if !has_js {
            return Err(TailError::value("No legacy candidate for this operation"));
        }
        let wait_selector = entry_obj
            .get("wait_selector")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        let extractor_js = entry_obj
            .get("extractor_js")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        let scrolls = entry_obj
            .get("scrolls")
            .cloned()
            .unwrap_or_else(|| json!(0));
        let candidate = json!({
            "wait_selector": wait_selector,
            "extractor_js": extractor_js,
            "scrolls": scrolls,
        });
        let validation_probe = json!({
            "wait_selector": candidate["wait_selector"],
            "extractor_js": candidate["extractor_js"],
            "scrolls": candidate["scrolls"],
            "access": "read",
            "verified_at": 0,
            "verified_by": verified_by,
            "evidence": {},
            "notes": "",
        });
        if let Err(err) = validate_entry_schema(&validation_probe) {
            return Err(TailError::new("ValidationError", err));
        }
        let notes = match entry_obj.get("notes") {
            Some(v) if py_truthy(v) => py_str(v),
            _ => String::new(),
        };
        Ok(json!({
            "candidate": candidate,
            "notes": notes,
        }))
    }
}

// ============================================================================
// Unit Tests
// ============================================================================
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashSet;

    #[test]
    fn op_names_bijection_and_prefixes() {
        let mut state = State::default();
        let mut seen = HashSet::new();
        for &op in OP_NAMES {
            assert!(seen.insert(op), "duplicate op in OP_NAMES: {op}");
            assert!(
                op.starts_with("openapi.")
                    || op.starts_with("log_clean.")
                    || op.starts_with("site_doctor.")
                    || op.starts_with("site_packs.")
                    || op.starts_with("site_knowledge."),
                "invalid prefix for op: {op}"
            );
            assert!(
                dispatch(&mut state, op, &json!({})).is_some(),
                "OP_NAMES entry not dispatched: {op}"
            );
        }
        assert!(dispatch(&mut state, "openapi.__unknown__", &json!({})).is_none());
        assert!(dispatch(&mut state, "other.op", &json!({})).is_none());
    }

    #[test]
    fn openapi_paths_docs_meta_and_wire() {
        let mut st = State::default();
        assert_eq!(
            dispatch(
                &mut st,
                "openapi.flask_to_openapi_path",
                &json!({"rule": "/api/x/<int:n>/<name>"})
            )
            .unwrap()
            .unwrap(),
            json!("/api/x/{n}/{name}")
        );
        let params = dispatch(
            &mut st,
            "openapi.path_parameters",
            &json!({"rule": "/api/v4/tasks/<task_id>"}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(params.as_array().unwrap().len(), 1);
        assert_eq!(params[0]["name"], "task_id");

        assert_eq!(
            dispatch(
                &mut st,
                "openapi.skip_rule",
                &json!({"path": "/static/a.js"})
            )
            .unwrap()
            .unwrap(),
            json!(true)
        );
        assert_eq!(
            dispatch(
                &mut st,
                "openapi.auto_tags",
                &json!({"path": "/api/v4/tasks/1"})
            )
            .unwrap()
            .unwrap(),
            json!(["tasks"])
        );

        let sw = dispatch(
            &mut st,
            "openapi.swagger_html",
            &json!({"spec_url": "/s.json"}),
        )
        .unwrap()
        .unwrap();
        assert!(sw.as_str().unwrap().contains("SwaggerUIBundle"));
        assert!(sw.as_str().unwrap().contains("\"/s.json\""));

        let bad_ext = dispatch(
            &mut st,
            "openapi.build_meta",
            &json!({"extensions": {"bad": 1}}),
        )
        .unwrap();
        assert!(bad_ext.is_err());

        let bad_rb = dispatch(
            &mut st,
            "openapi.build_meta",
            &json!({"request_body": true}),
        )
        .unwrap();
        assert_eq!(bad_rb.unwrap_err().error_type, "TypeError");

        // Inline schema + recursion refusal
        let authority = json!({
            "$defs": {
                "query": {"type": "object", "properties": {"id": {"$ref": "#/$defs/id"}}},
                "id": {"type": "string", "minLength": 1},
                "Node": {"type": "object", "properties": {"next": {"$ref": "#/$defs/Node"}}}
            }
        });
        let inlined = dispatch(
            &mut st,
            "openapi.inline_schema_definition",
            &json!({"authority": authority, "name": "query"}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(inlined["properties"]["id"]["type"], "string");
        let rec_err = dispatch(
            &mut st,
            "openapi.inline_schema_definition",
            &json!({"authority": authority, "name": "Node"}),
        )
        .unwrap();
        assert!(rec_err.unwrap_err().message.contains("Recursive"));

        // Schema definition + rebase
        let node = dispatch(
            &mut st,
            "openapi.schema_definition",
            &json!({"authority": authority, "name": "Node"}),
        )
        .unwrap()
        .unwrap();
        assert!(node["$defs"]["Node"].is_object());
        let rebased = dispatch(
            &mut st,
            "openapi.rebase_inline_schema_refs",
            &json!({
                "operation": {"requestBody": {"content": {"application/json": {"schema": node}}}},
                "path": "/api/v4/example/{id}",
                "method": "post",
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            rebased["requestBody"]["content"]["application/json"]["schema"]["properties"]["next"]
                ["$ref"],
            "#/paths/~1api~1v4~1example~1{id}/post/requestBody/content/application~1json/schema/$defs/Node"
        );
    }

    #[test]
    fn log_clean_pipeline_and_honesty() {
        let mut st = State::default();
        let ids = dispatch(
            &mut st,
            "log_clean.extract_device_ids",
            &json!({"lines": ["cuda:3 a", "Worker 1 b", "GPU: 0 c", "rank:2 d"]}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(ids, json!([0, 1, 2, 3]));
        let rng = dispatch(
            &mut st,
            "log_clean.format_device_range",
            &json!({"ids": [0, 1, 3, 4, 7]}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(rng, json!("0-1, 3-4, 7"));

        let workers: Vec<String> = (0..8)
            .map(|i| {
                format!("[INFO] DataLoader worker {i} started, prefetch_factor=2, pin_memory=True")
            })
            .collect();
        let res = dispatch(
            &mut st,
            "log_clean.detect_log_noise",
            &json!({"text": workers.join("\n")}),
        )
        .unwrap()
        .unwrap();
        let cleaned = res["cleanedText"].as_str().unwrap();
        assert!(cleaned.contains("numbered variants: 0-7"));
        assert!(!cleaned.to_lowercase().contains("device"));
    }

    #[test]
    fn site_doctor_shape_and_session() {
        let mut st = State::default();
        let ok = dispatch(
            &mut st,
            "site_doctor.shape_errors",
            &json!({"items": [{"title": "Note 1", "url": "https://www.xiaohongshu.com/explore/1"}]}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(ok, json!(""));

        let bad = dispatch(
            &mut st,
            "site_doctor.shape_errors",
            &json!({"items": [{"title": "ok", "url": "/relative"}]}),
        )
        .unwrap()
        .unwrap();
        assert!(bad.as_str().unwrap().contains("http url"));

        let step = dispatch(
            &mut st,
            "site_doctor.session_step",
            &json!({
                "phase": "begin",
                "state": {"verified": {"wait_selector": "a", "extractor_js": "b", "scrolls": 0, "count": 1}, "pinned": false, "gave_up": false, "detail": ""},
                "tool_call": {"function": {"name": "try_extractor", "arguments": "{bad"}},
            }),
        )
        .unwrap()
        .unwrap();
        assert!(step["state"]["verified"].is_null());
        assert!(step["result"].as_str().unwrap().contains("Invalid JSON"));
    }

    #[test]
    fn site_packs_templates_and_manifest() {
        let mut st = State::default();
        let url = dispatch(
            &mut st,
            "site_packs.render_template",
            &json!({"template": "https://x/?q={query}&p={pages|floor:2}", "params": {"query": "a b&c", "pages": 1}}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(url, json!("https://x/?q=a%20b%26c&p=2"));

        let doc = json!({
            "pack": "tofu.site-pack/v1",
            "id": "demo-site",
            "name": "Demo",
            "domains": ["example.com"],
            "operations": [{
                "name": "search",
                "description": "demo search",
                "input_schema": {"type": "object", "properties": {"query": {"type": "string"}, "limit": {"type": "integer"}}},
                "steps": [
                    {"do": "navigate", "url": "https://example.com/?q={query}"},
                    {"do": "normalize", "kind": "search_records", "query_from_param": "query", "limit_from_param": "limit", "limit_max": 30, "source_name": "Demo"}
                ]
            }]
        });
        let parsed = dispatch(
            &mut st,
            "site_packs.parse_manifest",
            &json!({"raw": doc, "source": "demo.json"}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(parsed["id"], "demo-site");
        assert_eq!(
            parsed["operations"][0]["input_schema"]["allOf"][0]["properties"]["limit"]["maximum"],
            30
        );
    }

    #[test]
    fn site_knowledge_commit_and_decode() {
        let mut st = State::default();
        let scope_res = dispatch(
            &mut st,
            "site_knowledge.validate_scope",
            &json!({"owner_user_id": 1, "tenant_id": "t1", "client_id": "c1", "profile": "p1"}),
        )
        .unwrap()
        .unwrap();
        let scope_json = scope_res["scope_json"].as_str().unwrap();

        let commit = dispatch(
            &mut st,
            "site_knowledge.prepare_commit",
            &json!({
                "scope_json": scope_json,
                "owner_id": 1,
                "domain": "xiaohongshu.com",
                "operation": "search",
                "expected_version": 0,
                "require_entry": true,
                "entry": {
                    "extractor_js": "() => []",
                    "wait_selector": ".note",
                    "scrolls": 2,
                    "verified_at": 100.0,
                    "verified_by": "test",
                    "evidence": {"verified_count": 1},
                    "notes": "ok",
                    "access": "read"
                }
            }),
        )
        .unwrap()
        .unwrap();
        assert!(commit["command_id"]
            .as_str()
            .unwrap()
            .starts_with("site-knowledge:"));

        let decoded = dispatch(
            &mut st,
            "site_knowledge.decode_row",
            &json!({
                "row": {"version": 1, "value": commit["value"]},
                "identity": {
                    "schema_version": 1,
                    "scope": {"owner_user_id": 1, "tenant_id": "t1", "client_id": "c1", "profile": "p1"},
                    "domain": "xiaohongshu.com",
                    "operation": "search"
                }
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(decoded["version"], 1);

        // Bool version fails closed
        let bad_ver = dispatch(
            &mut st,
            "site_knowledge.decode_row",
            &json!({
                "row": {"version": true, "value": commit["value"]},
                "identity": {"schema_version": 1}
            }),
        )
        .unwrap();
        assert!(bad_ver.unwrap_err().message.contains("revision"));

        // Verify commit result ack
        assert_eq!(
            dispatch(
                &mut st,
                "site_knowledge.verify_commit_result",
                &json!({"result": {"version": 2}, "expected_version": 1})
            )
            .unwrap()
            .unwrap()["version"],
            2
        );
        assert!(dispatch(
            &mut st,
            "site_knowledge.verify_commit_result",
            &json!({"result": {"version": true}, "expected_version": 0})
        )
        .unwrap()
        .is_err());

        // Legacy candidate extraction
        let leg = dispatch(
            &mut st,
            "site_knowledge.extract_legacy_candidate",
            &json!({
                "legacy": {"xiaohongshu.com": {"extractor_js": "() => []", "scrolls": 2, "notes": "old"}},
                "domain": "xiaohongshu.com",
                "operation": "search",
                "verified_by": "owner"
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(leg["candidate"]["scrolls"], 2);
        assert_eq!(leg["notes"], "old");
    }

    #[test]
    fn openapi_media_v4_projection_and_build_spec() {
        let mut st = State::default();
        assert!(dispatch(
            &mut st,
            "openapi.media_responses",
            &json!({"media_types": []})
        )
        .unwrap()
        .is_err());
        let media = dispatch(
            &mut st,
            "openapi.media_responses",
            &json!({"media_types": ["application/json", "image/png"], "conditional": true}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            media["200"]["content"]["application/json"]["schema"],
            json!({})
        );
        assert_eq!(
            media["200"]["content"]["image/png"]["schema"]["format"],
            "binary"
        );
        assert!(media.get("206").is_some());
        assert!(media.get("304").is_some());
        assert!(media.get("416").is_some());

        let template = json!({
            "type": "object",
            "required": ["data", "meta"],
            "properties": {"data": {}, "meta": {"type": "object"}}
        });
        let projected = dispatch(
            &mut st,
            "openapi.project_v4_responses",
            &json!({
                "responses": {
                    "200": {
                        "description": "OK",
                        "content": {
                            "application/json": {
                                "schema": {
                                    "type": "object",
                                    "properties": {"ok": {"const": true}, "x": {"type": "integer"}},
                                    "required": ["ok", "x"]
                                },
                                "example": {"ok": true, "x": 1}
                            }
                        }
                    },
                    "400": {"description": "Bad", "content": {"application/json": {"schema": {}}}}
                },
                "components": {"schemas": {}},
                "success_envelope": true,
                "template": template
            }),
        )
        .unwrap()
        .unwrap();
        let data_schema =
            &projected["200"]["content"]["application/json"]["schema"]["properties"]["data"];
        assert!(data_schema["properties"].get("ok").is_none());
        assert_eq!(data_schema["required"], json!(["x"]));
        assert_eq!(
            projected["200"]["content"]["application/json"]["example"]["data"],
            json!({"x": 1})
        );
        assert!(projected["400"]["content"]
            .get("application/problem+json")
            .is_some());

        let spec = dispatch(
            &mut st,
            "openapi.build_spec",
            &json!({
                "title": "Test",
                "version": "4.0.0",
                "routes": [
                    {"rule": "/static/x.js", "endpoint": "static", "methods": ["GET"]},
                    {"rule": "/api/v4/demo/<id>", "endpoint": "demo.get", "methods": ["GET", "HEAD"], "v4_envelope": true}
                ],
                "generated_document": {"components": {"schemas": {"ApiSuccessResponse": template}}, "paths": {}}
            }),
        )
        .unwrap()
        .unwrap();
        assert!(spec["paths"].get("/static/x.js").is_none());
        assert!(spec["paths"]["/api/v4/demo/{id}"].get("get").is_some());
        assert_eq!(
            spec["paths"]["/api/v4/demo/{id}"]["get"]["x-tofu-http-response-contract"],
            "tofu.api/v4"
        );
    }

    #[test]
    fn log_clean_dedup_progress_and_blanks() {
        let mut st = State::default();
        let dedup = dispatch(
            &mut st,
            "log_clean.deduplicate_worker_blocks",
            &json!({
                "lines": [
                    "(Worker_A pid=1) Traceback:",
                    "(Worker_A pid=1) RuntimeError: boom",
                    "(Worker_B pid=2) Traceback:",
                    "(Worker_B pid=2) RuntimeError: boom"
                ]
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(dedup["deduped"], 1);
        assert_eq!(dedup["worker_count"], 2);
        assert_eq!(dedup["lines"].as_array().unwrap().len(), 2);

        let bars: Vec<String> = (0..=100)
            .step_by(5)
            .map(|p| format!("{p}%|### | {p}/100 [00:00<00:01, 5.0it/s]"))
            .collect();
        let pb = dispatch(
            &mut st,
            "log_clean.collapse_progress_bars",
            &json!({"lines": bars}),
        )
        .unwrap()
        .unwrap();
        assert!(pb["collapsed"].as_u64().unwrap() > 10);

        let blanks = dispatch(
            &mut st,
            "log_clean.collapse_blank_lines",
            &json!({"lines": ["a", "", "  ", "", "b"]}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(blanks, json!(["a", "", "b"]));
    }

    #[test]
    fn site_doctor_trigger_preflight_and_settle() {
        let mut st = State::default();
        let cfg = dispatch(
            &mut st,
            "site_doctor.trigger_config",
            &json!({"enabled_raw": "off", "cooldown_raw": "bad"}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(cfg["enabled"], false);
        assert_eq!(cfg["cooldown_s"], 10800);

        let adm = dispatch(
            &mut st,
            "site_doctor.trigger_admit",
            &json!({
                "now": 200.0,
                "cooldown_s": 100,
                "key": [1, "t", "c", "p", "xiaohongshu.com"],
                "last_attempt": [[[1, "t", "c", "p", "xiaohongshu.com"], 50.0]],
                "in_flight": []
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(adm["admitted"], true);
        assert_eq!(adm["expired_keys"].as_array().unwrap().len(), 1);

        let pre_err = dispatch(
            &mut st,
            "site_doctor.preflight",
            &json!({"site": "xiaohongshu.com", "url": "https://evil.test/", "has_execution": true}),
        )
        .unwrap();
        assert!(pre_err.is_err());

        let settled = dispatch(
            &mut st,
            "site_doctor.settle_run",
            &json!({"pinned": false, "gave_up": true, "repair_detail": "auth-wall", "rounds": 1, "tokens": 50}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(settled["detail"], "gave up: auth-wall");
    }

    #[test]
    fn site_packs_planner_merge_and_auth_catalog() {
        let mut st = State::default();
        let plan = dispatch(
            &mut st,
            "site_packs.plan_step",
            &json!({
                "step": {"do": "paginate", "mode": "scroll", "times_from_param": "pages", "max_times": 4, "amount": 1200},
                "params": {"pages": 3},
                "slots": {},
                "access": "read"
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(plan["action"], "paginate");
        assert_eq!(plan["scroll_count"], 2);

        let pack_a = json!({
            "pack": "tofu.site-pack/v1",
            "id": "demo",
            "name": "Demo",
            "version": 1,
            "domains": ["demo.test"],
            "auth": {"login_url": "https://demo.test/login"},
            "operations": [{
                "name": "search",
                "description": "s",
                "steps": [{"do": "navigate", "url": "https://demo.test/"}]
            }]
        });
        let pack_b = json!({
            "pack": "tofu.site-pack/v1",
            "id": "demo",
            "name": "Demo V2",
            "version": 2,
            "domains": ["demo.test"],
            "auth": {"login_url": "https://demo.test/login", "label": "Demo2"},
            "operations": [{
                "name": "search",
                "description": "s",
                "steps": [{"do": "navigate", "url": "https://demo.test/"}]
            }]
        });
        let merged = dispatch(
            &mut st,
            "site_packs.merge_pack_layers",
            &json!({
                "entries": [
                    {"source": "a.json", "filename": "a.json", "size": 100, "raw_text": pack_a.to_string()},
                    {"source": "bad.json", "filename": "bad.json", "size": 10, "raw_text": "{broken"},
                    {"source": "b.json", "filename": "b.json", "size": 100, "raw_text": pack_b.to_string()}
                ],
                "max_packs": 64
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(merged["packs"]["demo"]["version"], 2);
        assert_eq!(merged["warnings"].as_array().unwrap().len(), 1);
        assert_eq!(merged["debugs"].as_array().unwrap().len(), 1);

        let catalog = dispatch(
            &mut st,
            "site_packs.pack_auth_catalog",
            &json!({"packs": [merged["packs"]["demo"]]}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(catalog[0]["domain"], "demo.test");
        assert_eq!(catalog[0]["label"], "Demo2");
    }
}
