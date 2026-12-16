//! Backend-owned role axes, role/control FieldSpecs, node defaults,
//! runtime parameter resolution, field validation/canonicalization,
//! built-in definitions, and composer prompt/catalogue policy.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

use crate::io_plane::coerce_list;

pub use tofu_contracts::orchestration_subflow::{MAX_SUBFLOW_DEPTH, SCHEMA_ID};
pub const NODE_TYPE_ORDER: &[&str] = &["role", "subflow", "control"];
pub const MAX_NAME_LEN: usize = 120;
pub const MAX_NODES: usize = 200;

pub const MAX_OBJECTIVE_LEN: usize = 4000;
pub const MAX_LIST_ITEMS: usize = 20;
pub const MAX_LIST_ITEM_LEN: usize = 500;
pub const MAX_ARTIFACT_PATH_LEN: usize = 512;

pub use tofu_contracts::orchestration_passive_loop::DEFAULT_MAX_ITERATIONS;
pub const DEFAULT_EXECUTOR_MAX_ITERATIONS: i64 = 12;
pub const MAX_EXECUTOR_MAX_ITERATIONS: i64 = 64;
pub const DEFAULT_GOAL_MAX_ITERATIONS: i64 = 40;
pub const DEFAULT_HUMAN_APPROVAL_TIMEOUT: i64 = 300;

pub const MAX_COMPOSE_REQUIREMENT_LENGTH: usize = 4000;
pub const MAX_COMPOSE_HISTORY_ITEMS: usize = 8;
pub const MAX_COMPOSE_HISTORY_CONTENT_LENGTH: usize = 4000;
pub const MAX_RUN_INPUT_LENGTH: usize = 8000;
pub const MAX_HUMAN_GATE_REQUEST_ID_LENGTH: usize = 256;
pub const MAX_HUMAN_GATE_RESPONSE_LENGTH: usize = 8000;

pub const FIELD_VALUE_FORMAT: &str = "tofu.orchestration.field-value/v1";

pub const FIELD_UNKNOWN: &str = "field.unknown";
pub const FIELD_TYPE_LIST: &str = "field.type.list";
pub const FIELD_MAX_ITEMS: &str = "field.max_items";
pub const FIELD_MAX_ITEM_LENGTH: &str = "field.max_item_length";
pub const FIELD_TYPE_BOOLEAN: &str = "field.type.boolean";
pub const FIELD_TYPE_INTEGER: &str = "field.type.integer";
pub const FIELD_MINIMUM: &str = "field.minimum";
pub const FIELD_MAXIMUM: &str = "field.maximum";
pub const FIELD_RUNTIME_MAX: &str = "field.runtime_max";
pub const FIELD_CHOICE: &str = "field.choice";
pub const FIELD_TYPE_STRING: &str = "field.type.string";
pub const FIELD_MAX_LENGTH: &str = "field.max_length";
pub const FIELD_CONTRACT_UNSUPPORTED: &str = "field.contract.unsupported";

pub const KNOWN_ROLES: &[&str] = &[
    "analyst",
    "browser",
    "coder",
    "critic",
    "general",
    "planner",
    "researcher",
    "reviewer",
    "router",
    "synthesizer",
    "virtual_user",
    "worker",
    "writer",
];

pub const VERIFIER_ROLES: &[&str] = &["critic", "reviewer", "virtual_user"];

pub const VALID_TIERS: &[&str] = &["light", "standard", "heavy"];
pub const VALID_ISOLATION: &[&str] = &["fresh-context", "shared-context"];
pub const VALID_EMITS: &[&str] = &["assistant", "user"];
pub const VALID_SCOPES: &[&str] = &["isolated", "inline"];
pub const VALID_PARAM_KINDS: &[&str] = &["bool", "int", "list", "select", "text", "textarea"];

pub const DEFAULT_ROLE_TIER: &str = "standard";
pub const DEFAULT_ROLE_ISOLATION: &str = "fresh-context";

pub const ROLE_INFRA_KEYS: &[&str] = &["tier", "isolation", "emits", "name", "io"];
pub const ROLE_EXECUTION_KEYS: &[&str] = &["model_override", "tools"];
pub const CONTROL_INFRA_KEYS: &[&str] = &["io"];

pub const CONTROL_KIND_ORDER: &[(&str, bool)] = &[
    ("start", true),
    ("stop", true),
    ("loop", false),
    ("parallel", false),
    ("fanout", false),
    ("barrier", false),
    ("branch", false),
    ("artifact", false),
    ("human", false),
];

pub const GOAL_POLICY_DIRECTIVE: &str =
    "Pursue the stated objective for durable long-term benefit. Diagnose and \
fix root causes, require concrete verification evidence, and do not \
substitute a temporary patch when a robust maintainable solution is \
within the delegated scope. Never shrink, narrow, or redefine the \
objective to fit what is easy to finish now: work is aligned only when \
it makes the full requested end state more true, and a smaller, safer, \
or easier-to-verify substitute that preserves a different end state is \
misaligned. Completion means the complete original scope is true and \
verified, not the largest subset that fits the moment.";

// ── Python-compatible repr and RFC 6901 JSON Pointer helpers ────────────

pub fn py_str_repr(s: &str) -> String {
    let use_double = s.contains('\'') && !s.contains('"');
    let quote = if use_double { '"' } else { '\'' };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || (c as u32) == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

pub fn py_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => py_str_repr(s),
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(py_repr).collect();
            format!("[{}]", inner.join(", "))
        }
        Value::Object(map) => {
            let inner: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{}: {}", py_str_repr(k), py_repr(v)))
                .collect();
            format!("{{{}}}", inner.join(", "))
        }
    }
}

pub fn py_str_list_repr<S: AsRef<str>>(items: &[S]) -> String {
    let inner: Vec<String> = items.iter().map(|s| py_str_repr(s.as_ref())).collect();
    format!("[{}]", inner.join(", "))
}

pub fn json_pointer_token(value: &str) -> String {
    value.replace('~', "~0").replace('/', "~1")
}

pub fn json_pointer_path(prefix: &str, tokens: &[&str]) -> String {
    let mut path = prefix.trim_end_matches('/').to_string();
    for token in tokens {
        path.push('/');
        path.push_str(&json_pointer_token(token));
    }
    path
}

pub fn join_json_pointer(prefix: &str, child: &str) -> String {
    let left = prefix.trim_end_matches('/');
    if child.is_empty() {
        return left.to_string();
    }
    if child.starts_with('/') {
        format!("{left}{child}")
    } else {
        format!("{left}/{child}")
    }
}

// ── Diagnostic item structure ───────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub severity: String,
    pub code: String,
    pub path: String,
    pub message: String,
}

impl Diagnostic {
    pub fn error(code: &str, path: String, message: String) -> Self {
        Self {
            severity: "error".to_string(),
            code: code.to_string(),
            path,
            message,
        }
    }

    pub fn warning(code: &str, path: String, message: String) -> Self {
        Self {
            severity: "warning".to_string(),
            code: code.to_string(),
            path,
            message,
        }
    }

    pub fn to_value(&self) -> Value {
        json!({
            "severity": self.severity,
            "code": self.code,
            "path": self.path,
            "message": self.message,
        })
    }
}

// ── Role axes ───────────────────────────────────────────────────────────

pub fn is_known_role(role: &str) -> bool {
    KNOWN_ROLES.contains(&role)
}

pub fn is_verifier_role(role: &str) -> bool {
    VERIFIER_ROLES.contains(&role)
}

pub fn execution_option_order() -> Value {
    json!({
        "tiers": VALID_TIERS,
        "isolation": VALID_ISOLATION,
        "emits": VALID_EMITS,
        "scopes": VALID_SCOPES,
    })
}

fn node_params(node: &Value) -> Option<&Map<String, Value>> {
    node.as_object()
        .and_then(|obj| obj.get("params"))
        .and_then(Value::as_object)
}

pub fn resolve_emits(node: &Value) -> String {
    if let Some(explicit) = node_params(node)
        .and_then(|p| p.get("emits"))
        .and_then(Value::as_str)
    {
        if VALID_EMITS.contains(&explicit) {
            return explicit.to_string();
        }
    }
    let role = node
        .as_object()
        .and_then(|obj| obj.get("role"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if is_verifier_role(role) {
        "user".to_string()
    } else {
        "assistant".to_string()
    }
}

pub fn resolve_tier(node: &Value) -> String {
    if let Some(tier) = node_params(node)
        .and_then(|p| p.get("tier"))
        .and_then(Value::as_str)
    {
        if VALID_TIERS.contains(&tier) {
            return tier.to_string();
        }
    }
    DEFAULT_ROLE_TIER.to_string()
}

pub fn resolve_isolation(node: &Value) -> String {
    if let Some(iso) = node_params(node)
        .and_then(|p| p.get("isolation"))
        .and_then(Value::as_str)
    {
        if VALID_ISOLATION.contains(&iso) {
            return iso.to_string();
        }
    }
    DEFAULT_ROLE_ISOLATION.to_string()
}

pub fn resolve_scope(node: &Value) -> String {
    tofu_contracts::orchestration_subflow::subflow_scope(node).to_owned()
}

// ── FieldSpec builders & schemas ────────────────────────────────────────

pub fn field_spec(key: &str, kind: &str, label: &str, metadata: &Map<String, Value>) -> Value {
    let mut spec = Map::new();
    spec.insert("key".into(), json!(key));
    spec.insert("kind".into(), json!(kind));
    spec.insert("label".into(), json!(label));
    for (k, v) in metadata {
        if !v.is_null() {
            spec.insert(k.clone(), v.clone());
        }
    }
    Value::Object(spec)
}

fn role_f(
    key: &str,
    kind: &str,
    label: &str,
    heading: Option<&str>,
    options: Option<Value>,
    placeholder: Option<&str>,
    extra: Vec<(&str, Value)>,
) -> Value {
    let mut meta = Map::new();
    if let Some(h) = heading {
        meta.insert("heading".into(), json!(h));
    }
    if let Some(o) = options {
        meta.insert("options".into(), o);
    }
    if let Some(p) = placeholder {
        meta.insert("placeholder".into(), json!(p));
    }
    for (k, v) in extra {
        meta.insert(k.into(), v);
    }
    if matches!(kind, "text" | "textarea") && !meta.contains_key("maxLength") {
        meta.insert("maxLength".into(), json!(MAX_OBJECTIVE_LEN));
    } else if kind == "list" {
        if !meta.contains_key("maxItems") {
            meta.insert("maxItems".into(), json!(MAX_LIST_ITEMS));
        }
        if !meta.contains_key("maxItemLength") {
            meta.insert("maxItemLength".into(), json!(MAX_LIST_ITEM_LEN));
        }
    }
    field_spec(key, kind, label, &meta)
}

fn objective_field(label: &str, placeholder: Option<&str>) -> Value {
    role_f(
        "objective",
        "textarea",
        label,
        Some("Task"),
        None,
        placeholder,
        vec![],
    )
}

pub fn role_execution_fields() -> Vec<Value> {
    vec![
        role_f(
            "model_override",
            "text",
            "orch.field.modelOverride",
            None,
            None,
            None,
            vec![("maxLength", json!(256))],
        ),
        role_f(
            "tools",
            "list",
            "orch.field.allowedTools",
            None,
            None,
            None,
            vec![
                ("maxItems", json!(128)),
                ("maxItemLength", json!(256)),
                ("strictList", json!(true)),
                ("preserveEmpty", json!(true)),
            ],
        ),
    ]
}

fn generic_role_base_schema() -> Vec<Value> {
    vec![
        objective_field("orch.field.task", Some("orch.ph.task")),
        role_f(
            "expected_outcome",
            "textarea",
            "orch.field.expectedOutcome",
            Some("Expected Outcome"),
            None,
            Some("orch.ph.expectedOutcome"),
            vec![],
        ),
    ]
}

pub fn role_param_schema_map() -> Map<String, Value> {
    let verifier_fields = || -> Value {
        json!([
            objective_field("orch.field.reviewCriteria", Some("orch.ph.reviewCriteria")),
            role_f(
                "must_check",
                "list",
                "orch.field.mustCheck",
                Some("Must Check"),
                None,
                Some("orch.ph.mustCheck"),
                vec![],
            ),
            role_f(
                "verdict_format",
                "select",
                "orch.field.verdictFormat",
                Some("Verdict Format"),
                Some(json!([
                    {"value": "stop_continue", "label": "orch.opt.stopContinue"},
                    {"value": "pass_fail", "label": "orch.opt.passFail"},
                ])),
                None,
                vec![],
            ),
            role_f(
                "adversarial",
                "bool",
                "orch.field.adversarial",
                Some("Adversarial Verification"),
                None,
                None,
                vec![],
            ),
        ])
    };
    let mut map = Map::new();
    map.insert("critic".into(), verifier_fields());
    map.insert("reviewer".into(), verifier_fields());
    map.insert(
        "researcher".into(),
        json!([
            objective_field(
                "orch.field.researchQuestions",
                Some("orch.ph.researchQuestions")
            ),
            role_f(
                "sources",
                "list",
                "orch.field.sources",
                Some("Sources"),
                None,
                Some("orch.ph.sources"),
                vec![]
            ),
            role_f(
                "expected_outcome",
                "textarea",
                "orch.field.expectedOutcome",
                Some("Expected Outcome"),
                None,
                Some("orch.ph.expectedOutcome"),
                vec![]
            ),
        ]),
    );
    map.insert(
        "worker".into(),
        json!([
            objective_field("orch.field.taskWorker", Some("orch.ph.taskWorker")),
            role_f(
                "must_do",
                "list",
                "orch.field.mustDo",
                Some("Must Do"),
                None,
                Some("orch.ph.mustDo"),
                vec![]
            ),
            role_f(
                "must_not_do",
                "list",
                "orch.field.mustNotDo",
                Some("Must Not Do"),
                None,
                Some("orch.ph.mustNotDo"),
                vec![]
            ),
            role_f(
                "expected_outcome",
                "textarea",
                "orch.field.expectedOutcome",
                Some("Expected Outcome"),
                None,
                Some("orch.ph.expectedOutcome"),
                vec![]
            ),
        ]),
    );
    map.insert(
        "planner".into(),
        json!([
            objective_field("orch.field.planningBrief", Some("orch.ph.planningBrief")),
            role_f(
                "deliverables",
                "list",
                "orch.field.deliverables",
                Some("Deliverables"),
                None,
                Some("orch.ph.deliverables"),
                vec![]
            ),
            role_f(
                "acceptance_criteria",
                "list",
                "orch.field.acceptance",
                Some("Acceptance Criteria"),
                None,
                Some("orch.ph.acceptance"),
                vec![]
            ),
        ]),
    );
    map.insert(
        "coder".into(),
        json!([
            objective_field("orch.field.taskCoder", Some("orch.ph.taskCoder")),
            role_f(
                "scope_paths",
                "list",
                "orch.field.scopePaths",
                Some("Files / Paths"),
                None,
                Some("orch.ph.scopePaths"),
                vec![]
            ),
            role_f(
                "constraints",
                "list",
                "orch.field.constraints",
                Some("Constraints"),
                None,
                Some("orch.ph.constraints"),
                vec![]
            ),
            role_f(
                "verify_cmd",
                "text",
                "orch.field.verifyCmd",
                Some("Verify Command"),
                None,
                Some("orch.ph.verifyCmd"),
                vec![]
            ),
        ]),
    );
    map.insert(
        "analyst".into(),
        json!([
            objective_field(
                "orch.field.analysisQuestion",
                Some("orch.ph.analysisQuestion")
            ),
            role_f(
                "data_sources",
                "list",
                "orch.field.dataSources",
                Some("Data Sources"),
                None,
                Some("orch.ph.dataSources"),
                vec![]
            ),
            role_f(
                "metrics",
                "list",
                "orch.field.metrics",
                Some("Metrics"),
                None,
                Some("orch.ph.metrics"),
                vec![]
            ),
            role_f(
                "expected_outcome",
                "textarea",
                "orch.field.expectedOutcome",
                Some("Expected Outcome"),
                None,
                Some("orch.ph.expectedOutcome"),
                vec![]
            ),
        ]),
    );
    map.insert(
        "writer".into(),
        json!([
            objective_field("orch.field.writeTask", Some("orch.ph.writeTask")),
            role_f(
                "audience",
                "text",
                "orch.field.audience",
                Some("Audience"),
                None,
                Some("orch.ph.audience"),
                vec![]
            ),
            role_f(
                "tone",
                "select",
                "orch.field.tone",
                Some("Tone"),
                Some(json!([
                    {"value": "neutral", "label": "orch.opt.toneNeutral"},
                    {"value": "formal", "label": "orch.opt.toneFormal"},
                    {"value": "casual", "label": "orch.opt.toneCasual"},
                    {"value": "technical", "label": "orch.opt.toneTechnical"},
                    {"value": "persuasive", "label": "orch.opt.tonePersuasive"},
                ])),
                None,
                vec![],
            ),
            role_f(
                "must_cover",
                "list",
                "orch.field.mustCover",
                Some("Must Cover"),
                None,
                Some("orch.ph.mustCover"),
                vec![]
            ),
        ]),
    );
    map.insert(
        "browser".into(),
        json!([
            objective_field("orch.field.browseTask", Some("orch.ph.browseTask")),
            role_f(
                "start_url",
                "text",
                "orch.field.startUrl",
                Some("Start URL"),
                None,
                Some("orch.ph.startUrl"),
                vec![]
            ),
            role_f(
                "steps",
                "list",
                "orch.field.steps",
                Some("Steps"),
                None,
                Some("orch.ph.steps"),
                vec![]
            ),
            role_f(
                "extract",
                "textarea",
                "orch.field.extract",
                Some("Extract"),
                None,
                Some("orch.ph.extract"),
                vec![]
            ),
        ]),
    );
    map.insert(
        "synthesizer".into(),
        json!([
            objective_field("orch.field.synthTask", Some("orch.ph.synthTask")),
            role_f(
                "inputs_desc",
                "textarea",
                "orch.field.inputsDesc",
                Some("Inputs"),
                None,
                Some("orch.ph.inputsDesc"),
                vec![]
            ),
            role_f(
                "conflict_policy",
                "select",
                "orch.field.conflictPolicy",
                Some("Conflict Policy"),
                Some(json!([
                    {"value": "reconcile", "label": "orch.opt.reconcile"},
                    {"value": "majority", "label": "orch.opt.majority"},
                    {"value": "flag", "label": "orch.opt.flag"},
                ])),
                None,
                vec![],
            ),
            role_f(
                "output_shape",
                "textarea",
                "orch.field.outputShape",
                Some("Output Shape"),
                None,
                Some("orch.ph.outputShape"),
                vec![]
            ),
        ]),
    );
    map.insert(
        "router".into(),
        json!([
            objective_field("orch.field.routeBasis", Some("orch.ph.routeBasis")),
            role_f(
                "categories",
                "list",
                "orch.field.categories",
                Some("Categories"),
                None,
                Some("orch.ph.categories"),
                vec![]
            ),
            role_f(
                "default_route",
                "text",
                "orch.field.defaultRoute",
                Some("Default Route"),
                None,
                Some("orch.ph.defaultRoute"),
                vec![]
            ),
        ]),
    );
    map.insert(
        "virtual_user".into(),
        json!([
            objective_field("orch.field.persona", Some("orch.ph.persona")),
            role_f(
                "done_signal",
                "text",
                "orch.field.doneSignal",
                Some("Done Signal"),
                None,
                Some("orch.ph.doneSignal"),
                vec![]
            ),
        ]),
    );
    map
}

pub fn role_param_schema(role: &str) -> Vec<Value> {
    let map = role_param_schema_map();
    let mut base = match map.get(role).and_then(Value::as_array) {
        Some(items) => items.clone(),
        None => generic_role_base_schema(),
    };
    base.extend(role_execution_fields());
    base
}

fn control_field(key: &str, kind: &str, label: &str, extra: Vec<(&str, Value)>) -> Value {
    let mut meta = Map::new();
    for (k, v) in extra {
        meta.insert(k.into(), v);
    }
    if matches!(kind, "text" | "textarea") && !meta.contains_key("maxLength") {
        meta.insert("maxLength".into(), json!(MAX_OBJECTIVE_LEN));
    }
    field_spec(key, kind, label, &meta)
}

pub fn control_kinds_map() -> Map<String, Value> {
    let mut map = Map::new();
    for &(kind, single) in CONTROL_KIND_ORDER {
        map.insert(kind.into(), json!({ "single": single }));
    }
    map
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ControlKind {
    Start,
    Stop,
    Loop,
    Parallel,
    Fanout,
    Barrier,
    Branch,
    Artifact,
    Human,
}

impl ControlKind {
    const ALL: [Self; 9] = [
        Self::Start,
        Self::Stop,
        Self::Loop,
        Self::Parallel,
        Self::Fanout,
        Self::Barrier,
        Self::Branch,
        Self::Artifact,
        Self::Human,
    ];

    fn parse(kind: &str) -> Option<Self> {
        match kind {
            "start" => Some(Self::Start),
            "stop" => Some(Self::Stop),
            "loop" => Some(Self::Loop),
            "parallel" => Some(Self::Parallel),
            "fanout" => Some(Self::Fanout),
            "barrier" => Some(Self::Barrier),
            "branch" => Some(Self::Branch),
            "artifact" => Some(Self::Artifact),
            "human" => Some(Self::Human),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Loop => "loop",
            Self::Parallel => "parallel",
            Self::Fanout => "fanout",
            Self::Barrier => "barrier",
            Self::Branch => "branch",
            Self::Artifact => "artifact",
            Self::Human => "human",
        }
    }

    fn default_params_map(self) -> Map<String, Value> {
        let mut m = Map::new();
        match self {
            Self::Start => {
                m.insert("seed".into(), json!(""));
            }
            Self::Stop | Self::Parallel | Self::Barrier => {}
            Self::Loop => {
                m.insert("max_iterations".into(), json!(DEFAULT_MAX_ITERATIONS));
                m.insert("stop_condition".into(), json!("verdict:STOP"));
                m.insert("verifier".into(), json!("critic"));
            }
            Self::Fanout => {
                m.insert("objective".into(), json!(""));
                m.insert("specs_json".into(), json!(""));
            }
            Self::Branch => {
                m.insert("classifier".into(), json!("router"));
            }
            Self::Artifact => {
                m.insert("path".into(), json!(""));
                m.insert("description".into(), json!(""));
                m.insert("format".into(), json!("file"));
            }
            Self::Human => {
                m.insert("mode".into(), json!("approve"));
                m.insert("prompt".into(), json!(""));
                m.insert("timeout_sec".into(), json!(DEFAULT_HUMAN_APPROVAL_TIMEOUT));
            }
        }
        m
    }
}

pub fn control_node_defaults_map() -> Map<String, Value> {
    let mut map = Map::new();
    for kind in ControlKind::ALL {
        map.insert(
            kind.as_str().into(),
            Value::Object(kind.default_params_map()),
        );
    }
    map
}

pub fn control_param_schema_map() -> Map<String, Value> {
    let mut map = Map::new();
    map.insert(
        "start".into(),
        json!([control_field(
            "seed",
            "textarea",
            "orch.fld.startInput",
            vec![("placeholder", json!("orch.fld.startInputPh"))],
        )]),
    );
    map.insert("stop".into(), json!([]));
    map.insert(
        "loop".into(),
        json!([
            control_field(
                "max_iterations",
                "int",
                "orch.fld.maxIter",
                vec![
                    ("min", json!(1)),
                    ("runtimeMax", json!(MAX_EXECUTOR_MAX_ITERATIONS)),
                ],
            ),
            control_field(
                "stop_condition",
                "select",
                "orch.fld.stopWhen",
                vec![(
                    "options",
                    json!([
                        {"value": "verdict:STOP", "label": "orch.stop.verdict"},
                        {"value": "no_new_findings", "label": "orch.stop.noNew", "disabled": true},
                        {"value": "max_only", "label": "orch.stop.maxOnly", "disabled": true},
                    ]),
                )],
            ),
            control_field(
                "verifier",
                "select",
                "orch.fld.verifier",
                vec![(
                    "options",
                    json!([
                        {"value": "critic", "label": "orch.verifier.critic"},
                        {"value": "reviewer", "label": "orch.verifier.reviewer"},
                        {"value": "virtual_user", "label": "orch.verifier.virtualUser"},
                        {"value": "none", "label": "orch.verifier.none"},
                    ]),
                )],
            ),
        ]),
    );
    map.insert("parallel".into(), json!([]));
    map.insert(
        "fanout".into(),
        json!([
            control_field("objective", "textarea", "orch.fld.fanoutObjective", vec![]),
            control_field(
                "specs_json",
                "textarea",
                "orch.fld.fanoutSpecs",
                vec![("maxLength", json!(65536))],
            ),
        ]),
    );
    map.insert("barrier".into(), json!([]));
    map.insert(
        "branch".into(),
        json!([control_field(
            "classifier",
            "select",
            "orch.fld.classifier",
            vec![
                ("allowUnknown", json!(true)),
                (
                    "options",
                    json!([
                        {"value": "router", "label": "orch.classifier.router"},
                        {"value": "analyst", "label": "orch.classifier.analyst"},
                        {"value": "general", "label": "orch.classifier.general"},
                    ]),
                ),
            ],
        )]),
    );
    map.insert(
        "artifact".into(),
        json!([
            control_field(
                "path",
                "text",
                "orch.fld.filePath",
                vec![
                    ("placeholder", json!("orch.fld.filePathPh")),
                    ("maxLength", json!(MAX_ARTIFACT_PATH_LEN)),
                ],
            ),
            control_field(
                "format",
                "select",
                "orch.fld.artifactKind",
                vec![
                    ("severity", json!("warning")),
                    (
                        "options",
                        json!([
                            {"value": "file", "label": "orch.afmt.file"},
                            {"value": "report", "label": "orch.afmt.report"},
                            {"value": "dataset", "label": "orch.afmt.dataset"},
                            {"value": "code", "label": "orch.afmt.code"},
                            {"value": "image", "label": "orch.afmt.image"},
                        ]),
                    ),
                ],
            ),
            control_field(
                "description",
                "textarea",
                "orch.fld.description",
                vec![("placeholder", json!("orch.fld.artifactDescPh"))],
            ),
        ]),
    );
    map.insert(
        "human".into(),
        json!([
            control_field(
                "mode",
                "select",
                "orch.fld.humanMode",
                vec![
                    ("errorName", json!("human mode")),
                    (
                        "options",
                        json!([
                            {"value": "approve", "label": "orch.hmode.approve"},
                            {"value": "input", "label": "orch.hmode.input"},
                            {"value": "notify", "label": "orch.hmode.notify"},
                        ]),
                    ),
                ],
            ),
            control_field(
                "prompt",
                "textarea",
                "orch.fld.prompt",
                vec![("placeholder", json!("orch.fld.promptPh"))],
            ),
            control_field(
                "timeout_sec",
                "int",
                "orch.fld.approveTimeout",
                vec![
                    ("min", json!(1)),
                    ("visibleWhen", json!({"key": "mode", "equals": "approve"})),
                ],
            ),
        ]),
    );
    map
}

pub fn control_param_schema(kind: &str) -> Vec<Value> {
    control_param_schema_map()
        .get(kind)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

pub fn resolve_control_param(node: &Value, key: &str, kind_override: &str) -> Value {
    if let Some(params) = node_params(node) {
        if let Some(val) = params.get(key) {
            if !val.is_null() && val.as_str() != Some("") {
                return val.clone();
            }
        }
    }
    let control_kind = if !kind_override.is_empty() {
        kind_override
    } else {
        node.as_object()
            .and_then(|o| o.get("kind"))
            .and_then(Value::as_str)
            .unwrap_or("")
    };
    control_node_defaults_map()
        .get(control_kind)
        .and_then(Value::as_object)
        .and_then(|defaults| defaults.get(key))
        .cloned()
        .unwrap_or(Value::Null)
}

fn control_param_owner(key: &str) -> Option<String> {
    let defaults = control_node_defaults_map();
    let mut owners: Vec<&str> = Vec::new();
    for (kind, def_val) in &defaults {
        if def_val.as_object().is_some_and(|obj| obj.contains_key(key)) {
            owners.push(kind.as_str());
        }
    }
    if owners.len() == 1 {
        Some(owners[0].to_string())
    } else {
        None
    }
}

pub fn resolve_node_runtime_param(node: &Value, key: &str) -> Value {
    let empty_obj = json!({});
    let node_ref = if node.is_object() { node } else { &empty_obj };
    let node_type = node_ref.get("type").and_then(Value::as_str).unwrap_or("");
    let has_role = node_ref
        .get("role")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    let has_kind = node_ref
        .get("kind")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    let is_compact_role = node_type.is_empty() && has_role && !has_kind;

    if node_type == "role" || is_compact_role {
        match key {
            "emits" => return json!(resolve_emits(node_ref)),
            "isolation" => return json!(resolve_isolation(node_ref)),
            "tier" => return json!(resolve_tier(node_ref)),
            _ => {}
        }
    }
    if node_type == "subflow" {
        match key {
            "emits" => return json!(resolve_emits(node_ref)),
            "scope" => return json!(resolve_scope(node_ref)),
            _ => {}
        }
    }
    let control_kind = if has_kind {
        node_ref
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    } else if node_type.is_empty() {
        control_param_owner(key).unwrap_or_default()
    } else {
        String::new()
    };
    if node_type == "control" || (node_type.is_empty() && !control_kind.is_empty()) {
        return resolve_control_param(node_ref, key, &control_kind);
    }
    if let Some(params) = node_params(node_ref) {
        if let Some(v) = params.get(key) {
            return v.clone();
        }
    }
    Value::Null
}

pub fn node_runtime_defaults() -> Value {
    let role = json!({"type": "role", "role": "general"});
    let subflow = json!({"type": "subflow", "role": "general"});
    let control = |kind: &str, key: &str| {
        resolve_node_runtime_param(&json!({"type": "control", "kind": kind}), key)
    };
    json!({
        "role": {
            "tier": resolve_node_runtime_param(&role, "tier"),
            "isolation": resolve_node_runtime_param(&role, "isolation"),
        },
        "controls": {
            "loop": {
                "max_iterations": control("loop", "max_iterations"),
                "stop_condition": control("loop", "stop_condition"),
            },
            "human": {
                "mode": control("human", "mode"),
                "timeout_sec": control("human", "timeout_sec"),
            },
        },
        "subflow": {
            "scope": resolve_node_runtime_param(&subflow, "scope"),
        },
    })
}

// ── Node authoring params (_defaults) ────────────────────────────────

pub(crate) fn role_authoring_params(overrides: &Map<String, Value>) -> Value {
    let mut ov = overrides.clone();
    let tier_val = ov.shift_remove("tier");
    let tier = match tier_val {
        Some(Value::String(s)) if !s.is_empty() => s,
        Some(Value::Null) | None => DEFAULT_ROLE_TIER.to_string(),
        Some(Value::String(_)) => DEFAULT_ROLE_TIER.to_string(),
        Some(other) => {
            let mut m = Map::new();
            m.insert("objective".into(), json!(""));
            m.insert("tier".into(), other);
            m.insert("isolation".into(), json!(DEFAULT_ROLE_ISOLATION));
            for (k, v) in ov {
                m.insert(k, v);
            }
            return Value::Object(m);
        }
    };
    let mut m = Map::new();
    m.insert("objective".into(), json!(""));
    m.insert("tier".into(), json!(tier));
    m.insert("isolation".into(), json!(DEFAULT_ROLE_ISOLATION));
    for (k, v) in ov {
        m.insert(k, v);
    }
    Value::Object(m)
}

pub(crate) fn control_authoring_params(kind: ControlKind, overrides: &Map<String, Value>) -> Value {
    let mut m = kind.default_params_map();
    for (k, v) in overrides {
        m.insert(k.clone(), v.clone());
    }
    Value::Object(m)
}

pub(crate) fn subflow_authoring_params(overrides: &Map<String, Value>) -> Value {
    let mut m = Map::new();
    m.insert("scope".into(), json!("isolated"));
    for (k, v) in overrides {
        m.insert(k.clone(), v.clone());
    }
    Value::Object(m)
}

pub fn node_authoring_params(
    node_type: &str,
    kind: &str,
    overrides: &Map<String, Value>,
) -> Result<Value, String> {
    match node_type.trim() {
        "role" => Ok(role_authoring_params(overrides)),
        "control" => {
            let Some(control_kind) = ControlKind::parse(kind) else {
                return Err(format!(
                    "unknown orchestration control kind: {}",
                    py_str_repr(kind)
                ));
            };
            Ok(control_authoring_params(control_kind, overrides))
        }
        "subflow" => Ok(subflow_authoring_params(overrides)),
        _ => Err(format!(
            "unknown orchestration node type: {}",
            py_str_repr(node_type)
        )),
    }
}

pub fn all_control_node_params() -> Value {
    let empty = Map::new();
    let mut out = Map::new();
    for kind in ControlKind::ALL {
        out.insert(kind.as_str().into(), control_authoring_params(kind, &empty));
    }
    Value::Object(out)
}

// ── FieldSpec OpenAPI schema & issue codes ──────────────────────────────

pub fn field_client_failure_codes() -> Value {
    json!({
        "unsupportedContract": FIELD_CONTRACT_UNSUPPORTED,
        "invalidNumber": FIELD_TYPE_INTEGER,
        "invalidBoolean": FIELD_TYPE_BOOLEAN,
        "maxLength": FIELD_MAX_LENGTH,
        "maxItems": FIELD_MAX_ITEMS,
        "maxItemLength": FIELD_MAX_ITEM_LENGTH,
    })
}

pub fn field_spec_schema() -> Value {
    json!({
        "type": "object",
        "required": ["key", "kind", "label"],
        "additionalProperties": true,
        "properties": {
            "key": {"type": "string"},
            "kind": {"type": "string", "enum": VALID_PARAM_KINDS},
            "label": {"type": "string"},
            "heading": {"type": "string"},
            "placeholder": {"type": "string"},
            "options": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["value", "label"],
                    "additionalProperties": true,
                    "properties": {
                        "value": {"type": "string"},
                        "label": {"type": "string"},
                        "disabled": {"type": "boolean"},
                    },
                },
            },
            "min": {"type": "integer"},
            "max": {"type": "integer"},
            "runtimeMax": {"type": "integer", "minimum": 1},
            "maxLength": {"type": "integer", "minimum": 1},
            "maxItems": {"type": "integer", "minimum": 1},
            "maxItemLength": {"type": "integer", "minimum": 1},
            "allowUnknown": {"type": "boolean"},
            "severity": {"type": "string", "enum": ["error", "warning"]},
            "errorName": {"type": "string"},
            "visibleWhen": {
                "type": "object",
                "required": ["key", "equals"],
                "additionalProperties": true,
                "properties": {
                    "key": {"type": "string"},
                    "equals": {},
                },
            },
        },
    })
}

pub fn field_spec_list_schema() -> Value {
    json!({
        "type": "array",
        "items": field_spec_schema(),
    })
}

pub fn field_spec_registry_schema(registry_names: &[String]) -> Value {
    let mut props = Map::new();
    for name in registry_names {
        props.insert(name.clone(), field_spec_list_schema());
    }
    json!({
        "type": "object",
        "required": registry_names,
        "additionalProperties": false,
        "properties": props,
    })
}

// ── FieldSpec validation (field_spec_validation) ─────────────────────

pub fn validate_field_specs(
    schema: &[Value],
    where_label: &str,
    params: &Map<String, Value>,
    owner_kind: &str,
    owner_name: &str,
    infra_keys: &[&str],
    max_text_length: usize,
    max_list_items: Option<usize>,
    max_list_item_length: Option<usize>,
    path_prefix: &str,
    errors: &mut Vec<Diagnostic>,
    warnings: &mut Vec<Diagnostic>,
) {
    let mut by_key: BTreeMap<&str, &Map<String, Value>> = BTreeMap::new();
    for spec in schema {
        if let Some(obj) = spec.as_object() {
            if let Some(key) = obj.get("key").and_then(Value::as_str) {
                by_key.insert(key, obj);
            }
        }
    }

    for (key, value) in params {
        let field_path = json_pointer_path(path_prefix, &[key.as_str()]);
        let Some(spec) = by_key.get(key.as_str()).copied() else {
            if !infra_keys.contains(&key.as_str()) {
                warnings.push(Diagnostic::warning(
                    FIELD_UNKNOWN,
                    field_path,
                    format!(
                        "{where_label} unknown param {} for {owner_kind} {} (ignored by the engine)",
                        py_str_repr(key),
                        py_str_repr(owner_name)
                    ),
                ));
            }
            continue;
        };
        if value.is_null() {
            continue;
        }
        let error_name = spec
            .get("errorName")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("param {}", py_str_repr(key)));
        let is_warning = spec.get("severity").and_then(Value::as_str) == Some("warning");
        let push_issue = |code: &str,
                          path: String,
                          msg: String,
                          errs: &mut Vec<Diagnostic>,
                          warns: &mut Vec<Diagnostic>| {
            if is_warning {
                warns.push(Diagnostic::warning(code, path, msg));
            } else {
                errs.push(Diagnostic::error(code, path, msg));
            }
        };
        let field_kind = spec.get("kind").and_then(Value::as_str).unwrap_or("text");
        match field_kind {
            "list" => {
                if spec.get("strictList").and_then(Value::as_bool) == Some(true) {
                    let strict_ok = match value.as_array() {
                        Some(arr) => arr
                            .iter()
                            .all(|item| item.as_str().is_some_and(|s| !s.trim().is_empty())),
                        None => false,
                    };
                    if !strict_ok {
                        push_issue(
                            FIELD_TYPE_LIST,
                            field_path,
                            format!(
                                "{where_label} {error_name} must be a list of nonempty strings"
                            ),
                            errors,
                            warnings,
                        );
                        continue;
                    }
                }
                if !value.is_array() && !value.is_string() {
                    push_issue(
                        FIELD_TYPE_LIST,
                        field_path,
                        format!("{where_label} {error_name} must be a list"),
                        errors,
                        warnings,
                    );
                    continue;
                }
                let items = coerce_list(value);
                let item_cap = spec
                    .get("maxItems")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize)
                    .or(max_list_items);
                if let Some(cap) = item_cap {
                    if items.len() > cap {
                        push_issue(
                            FIELD_MAX_ITEMS,
                            field_path.clone(),
                            format!("{where_label} {error_name} exceeds {cap} items"),
                            errors,
                            warnings,
                        );
                    }
                }
                let item_len = spec
                    .get("maxItemLength")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize)
                    .or(max_list_item_length);
                if let Some(limit) = item_len {
                    for item in &items {
                        if item.chars().count() > limit {
                            push_issue(
                                FIELD_MAX_ITEM_LENGTH,
                                field_path.clone(),
                                format!("{where_label} {error_name} item exceeds {limit} chars"),
                                errors,
                                warnings,
                            );
                            break;
                        }
                    }
                }
            }
            "bool" => {
                if !value.is_boolean() {
                    push_issue(
                        FIELD_TYPE_BOOLEAN,
                        field_path,
                        format!("{where_label} {error_name} must be a boolean"),
                        errors,
                        warnings,
                    );
                }
            }
            "int" => {
                let int_val = value.as_i64();
                let valid_integer = int_val.is_some();
                if let Some(n) = int_val {
                    if let Some(min_v) = spec.get("min").and_then(Value::as_i64) {
                        if n < min_v {
                            push_issue(
                                FIELD_MINIMUM,
                                field_path.clone(),
                                format!("{where_label} {error_name} must be >= {min_v}"),
                                errors,
                                warnings,
                            );
                        } else if let Some(max_v) = spec.get("max").and_then(Value::as_i64) {
                            if n > max_v {
                                push_issue(
                                    FIELD_MAXIMUM,
                                    field_path.clone(),
                                    format!("{where_label} {error_name} must be <= {max_v}"),
                                    errors,
                                    warnings,
                                );
                            }
                        }
                    } else if let Some(max_v) = spec.get("max").and_then(Value::as_i64) {
                        if n > max_v {
                            push_issue(
                                FIELD_MAXIMUM,
                                field_path.clone(),
                                format!("{where_label} {error_name} must be <= {max_v}"),
                                errors,
                                warnings,
                            );
                        }
                    }
                    if valid_integer {
                        if let Some(rt_max) = spec.get("runtimeMax").and_then(Value::as_i64) {
                            if n > rt_max {
                                warnings.push(Diagnostic::warning(
                                    FIELD_RUNTIME_MAX,
                                    field_path,
                                    format!(
                                        "{where_label} {error_name} exceeds the default runtime ceiling {rt_max} and will be capped"
                                    ),
                                ));
                            }
                        }
                    }
                } else {
                    push_issue(
                        FIELD_TYPE_INTEGER,
                        field_path,
                        format!("{where_label} {error_name} must be an integer"),
                        errors,
                        warnings,
                    );
                }
            }
            "select" => {
                let mut choices: BTreeSet<String> = BTreeSet::new();
                if let Some(opts) = spec.get("options").and_then(Value::as_array) {
                    for opt in opts {
                        if let Some(v) = opt.get("value").and_then(Value::as_str) {
                            choices.insert(v.to_string());
                        }
                    }
                }
                let allow_unknown = spec.get("allowUnknown").and_then(Value::as_bool) == Some(true);
                let ok = match value.as_str() {
                    Some(s) => choices.contains(s) || allow_unknown,
                    None => false,
                };
                if !ok {
                    let sorted_choices: Vec<&String> = choices.iter().collect();
                    push_issue(
                        FIELD_CHOICE,
                        field_path,
                        format!(
                            "{where_label} {error_name} must be one of {}",
                            py_str_list_repr(&sorted_choices)
                        ),
                        errors,
                        warnings,
                    );
                }
            }
            _ => {
                // text / textarea
                if let Some(s) = value.as_str() {
                    let limit = spec
                        .get("maxLength")
                        .and_then(Value::as_u64)
                        .map(|v| v as usize)
                        .unwrap_or(max_text_length);
                    if s.chars().count() > limit {
                        push_issue(
                            FIELD_MAX_LENGTH,
                            field_path,
                            format!("{where_label} {error_name} exceeds {limit} chars"),
                            errors,
                            warnings,
                        );
                    }
                } else {
                    push_issue(
                        FIELD_TYPE_STRING,
                        field_path,
                        format!("{where_label} {error_name} must be a string"),
                        errors,
                        warnings,
                    );
                }
            }
        }
    }
}

pub fn validate_role_params(
    role: &str,
    where_label: &str,
    params: &Map<String, Value>,
    path: &str,
    errors: &mut Vec<Diagnostic>,
    warnings: &mut Vec<Diagnostic>,
) {
    let schema = role_param_schema(role);
    let prefix = if path.is_empty() {
        String::new()
    } else {
        format!("{path}/params")
    };
    validate_field_specs(
        &schema,
        where_label,
        params,
        "role",
        role,
        ROLE_INFRA_KEYS,
        MAX_OBJECTIVE_LEN,
        Some(MAX_LIST_ITEMS),
        Some(MAX_LIST_ITEM_LEN),
        &prefix,
        errors,
        warnings,
    );
}

pub fn validate_control_params(
    kind: &str,
    where_label: &str,
    params: &Map<String, Value>,
    path: &str,
    errors: &mut Vec<Diagnostic>,
    warnings: &mut Vec<Diagnostic>,
) {
    let schema = control_param_schema(kind);
    let prefix = if path.is_empty() {
        String::new()
    } else {
        format!("{path}/params")
    };
    validate_field_specs(
        &schema,
        where_label,
        params,
        "control",
        kind,
        CONTROL_INFRA_KEYS,
        MAX_OBJECTIVE_LEN,
        None,
        None,
        &prefix,
        errors,
        warnings,
    );
}

// ── Field value canonicalization (field_values) ──────────────────────

pub fn field_value_contract() -> Value {
    json!({
        "format": FIELD_VALUE_FORMAT,
        "optionalEmpty": "omit",
        "failureCodes": field_client_failure_codes(),
        "kinds": {
            "text": {"wire": "string"},
            "textarea": {"wire": "string"},
            "select": {"wire": "declared option"},
            "list": {
                "wire": "array<string>",
                "editor": "newline",
                "trimItems": true,
                "dropEmptyItems": true,
            },
            "int": {"wire": "integer", "finite": true},
            "bool": {"wire": "boolean"},
        },
    })
}

pub fn canonicalize_field_params(schema: &[Value], params: &Value) -> Value {
    let Some(params_obj) = params.as_object() else {
        return json!({});
    };
    let mut result = params_obj.clone();
    for spec in schema {
        let Some(spec_obj) = spec.as_object() else {
            continue;
        };
        let Some(key) = spec_obj.get("key").and_then(Value::as_str) else {
            continue;
        };
        if key.is_empty() || !params_obj.contains_key(key) {
            continue;
        }
        let raw_val = &params_obj[key];
        if spec_obj.get("preserveEmpty").and_then(Value::as_bool) == Some(true)
            && raw_val.as_array().is_some_and(Vec::is_empty)
        {
            result.insert(key.to_string(), json!([]));
            continue;
        }
        let kind = spec_obj
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("text");
        if raw_val.is_null() || raw_val.as_str() == Some("") {
            result.shift_remove(key);
        } else if kind == "list" {
            let items = coerce_list(raw_val);
            if items.is_empty() {
                result.shift_remove(key);
            } else {
                result.insert(key.to_string(), json!(items));
            }
        } else {
            result.insert(key.to_string(), raw_val.clone());
        }
    }
    Value::Object(result)
}

pub fn canonicalize_definition_field_values(definition: &Value) -> Value {
    let Some(def_obj) = definition.as_object() else {
        return json!({});
    };
    let mut snapshot = def_obj.clone();
    let Some(nodes_val) = snapshot.get_mut("nodes") else {
        return Value::Object(snapshot);
    };
    let Some(nodes) = nodes_val.as_array_mut() else {
        return Value::Object(snapshot);
    };
    for node in nodes.iter_mut() {
        let Some(node_obj) = node.as_object_mut() else {
            continue;
        };
        let Some(params_val) = node_obj.get("params") else {
            continue;
        };
        if !params_val.is_object() {
            continue;
        }
        let node_type = node_obj
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut new_params = if node_type == "role" {
            let role = node_obj.get("role").and_then(Value::as_str).unwrap_or("");
            canonicalize_field_params(&role_param_schema(role), params_val)
        } else if node_type == "control" {
            let kind = node_obj.get("kind").and_then(Value::as_str).unwrap_or("");
            canonicalize_field_params(&control_param_schema(kind), params_val)
        } else {
            params_val.clone()
        };
        if node_type == "subflow" {
            if let Some(p_obj) = new_params.as_object_mut() {
                if let Some(child) = p_obj.get("definition") {
                    if child.is_object() {
                        let canonical_child = canonicalize_definition_field_values(child);
                        p_obj.insert("definition".into(), canonical_child);
                    }
                }
            }
        }
        node_obj.insert("params".into(), new_params);
    }
    Value::Object(snapshot)
}

// ── Builtin definitions (_builtin_definitions) ───────────────────────

pub fn build_blank_definition(name: &str) -> Value {
    json!({
        "schema": SCHEMA_ID,
        "name": name,
        "nodes": [],
        "edges": [],
    })
}

fn role_params_with_tier(tier: &str, overrides: Map<String, Value>) -> Value {
    let mut ov = overrides;
    let resolved_tier = if tier.is_empty() {
        DEFAULT_ROLE_TIER
    } else {
        tier
    };
    ov.insert("tier".into(), json!(resolved_tier));
    role_authoring_params(&ov)
}

pub fn build_autopilot_definition(
    name: &str,
    max_iterations: i64,
    worker: &str,
    worker_tier: &str,
    vu_tier: &str,
) -> Value {
    let mut loop_ov = Map::new();
    loop_ov.insert("max_iterations".into(), json!(max_iterations));
    loop_ov.insert("verifier".into(), json!("virtual_user"));
    let loop_params = control_authoring_params(ControlKind::Loop, &loop_ov);

    let mut worker_ov = Map::new();
    worker_ov.insert("isolation".into(), json!("shared-context"));
    worker_ov.insert("emits".into(), json!("assistant"));
    worker_ov.insert(
        "io".into(),
        json!({
            "inputs": [
                {"name": "original_request", "type": "text", "from": "start"},
                {"name": "previous_work", "type": "text", "from": "worker"},
                {"name": "latest_review", "type": "text", "from": "vu"},
            ]
        }),
    );
    worker_ov.insert(
        "objective".into(),
        json!(format!(
            "Continue the human task using the conversation context \
and address the latest review. Investigate before changing \
state; read-only work is appropriate for explanation or \
diagnosis requests. Preserve verified findings, decisions, \
artifact locations and remaining work. {GOAL_POLICY_DIRECTIVE}"
        )),
    );

    let mut vu_ov = Map::new();
    vu_ov.insert("emits".into(), json!("user"));
    vu_ov.insert(
        "io".into(),
        json!({
            "inputs": [
                {"name": "original_request", "type": "text", "from": "start"},
                {"name": "latest_work", "type": "text", "from": "worker"},
            ]
        }),
    );
    vu_ov.insert(
        "objective".into(),
        json!(format!(
            "Stand in for the human and drive the task to \
completion per your virtual-user role. Emit [VERDICT: STOP] \
(or [VU: TASK_DONE]) only when the objective is genuinely \
met. {GOAL_POLICY_DIRECTIVE}"
        )),
    );

    let mut defn = json!({
        "schema": SCHEMA_ID,
        "name": name,
        "nodes": [
            {"id": "start", "type": "control", "kind": "start"},
            {"id": "loop", "type": "control", "kind": "loop", "params": loop_params},
            {"id": "worker", "type": "role", "role": worker, "params": role_params_with_tier(worker_tier, worker_ov)},
            {"id": "vu", "type": "role", "role": "virtual_user", "params": role_params_with_tier(vu_tier, vu_ov)},
            {"id": "stop", "type": "control", "kind": "stop"},
        ],
        "edges": [
            {"from": "start", "to": "loop"},
            {"from": "loop", "to": "worker"},
            {"from": "worker", "to": "vu"},
            {"from": "vu", "to": "loop"},
            {"from": "loop", "to": "stop"},
        ],
    });
    crate::graph::layout_definition_in_place(&mut defn, 230, 150, 40, 30);
    defn
}

pub fn build_fanout_definition(name: &str, researcher_tier: &str, synth_tier: &str) -> Value {
    let empty = Map::new();
    let start_p = control_authoring_params(ControlKind::Start, &empty);
    let parallel_p = control_authoring_params(ControlKind::Parallel, &empty);
    let barrier_p = control_authoring_params(ControlKind::Barrier, &empty);
    let stop_p = control_authoring_params(ControlKind::Stop, &empty);

    let mut synth_ov = Map::new();
    synth_ov.insert(
        "objective".into(),
        json!("Merge all findings into one cited report."),
    );

    let mut nodes = vec![
        json!({"id": "start", "type": "control", "kind": "start", "params": start_p}),
        json!({"id": "fanout", "type": "control", "kind": "parallel", "params": parallel_p}),
    ];
    for idx in 1..=3 {
        nodes.push(json!({
            "id": format!("researcher_{idx}"),
            "type": "role",
            "role": "researcher",
            "params": role_params_with_tier(researcher_tier, Map::new()),
        }));
    }
    nodes.push(json!({"id": "join", "type": "control", "kind": "barrier", "params": barrier_p}));
    nodes.push(json!({
        "id": "synthesizer",
        "type": "role",
        "role": "synthesizer",
        "params": role_params_with_tier(synth_tier, synth_ov),
    }));
    nodes.push(json!({"id": "stop", "type": "control", "kind": "stop", "params": stop_p}));

    let mut edges = vec![json!({"from": "start", "to": "fanout"})];
    for idx in 1..=3 {
        edges.push(json!({"from": "fanout", "to": format!("researcher_{idx}")}));
    }
    for idx in 1..=3 {
        edges.push(json!({"from": format!("researcher_{idx}"), "to": "join"}));
    }
    edges.push(json!({"from": "join", "to": "synthesizer"}));
    edges.push(json!({"from": "synthesizer", "to": "stop"}));

    let mut defn = json!({
        "schema": SCHEMA_ID,
        "name": name,
        "nodes": nodes,
        "edges": edges,
    });
    crate::graph::layout_definition_in_place(&mut defn, 230, 150, 40, 30);
    defn
}

pub fn build_adversarial_definition(
    name: &str,
    coder_tier: &str,
    reviewer_tier: &str,
    synth_tier: &str,
) -> Value {
    let empty = Map::new();
    let start_p = control_authoring_params(ControlKind::Start, &empty);
    let stop_p = control_authoring_params(ControlKind::Stop, &empty);

    let mut prod_ov = Map::new();
    prod_ov.insert("objective".into(), json!("Produce the change or finding."));
    let mut rev_ov = Map::new();
    rev_ov.insert(
        "objective".into(),
        json!("Try to refute the finding against a rubric."),
    );
    let mut synth_ov = Map::new();
    synth_ov.insert(
        "objective".into(),
        json!("Keep only findings the reviewer could not knock down."),
    );

    let mut defn = json!({
        "schema": SCHEMA_ID,
        "name": name,
        "nodes": [
            {"id": "start", "type": "control", "kind": "start", "params": start_p},
            {"id": "producer", "type": "role", "role": "coder", "params": role_params_with_tier(coder_tier, prod_ov)},
            {"id": "reviewer", "type": "role", "role": "reviewer", "params": role_params_with_tier(reviewer_tier, rev_ov)},
            {"id": "synthesizer", "type": "role", "role": "synthesizer", "params": role_params_with_tier(synth_tier, synth_ov)},
            {"id": "stop", "type": "control", "kind": "stop", "params": stop_p},
        ],
        "edges": [
            {"from": "start", "to": "producer"},
            {"from": "producer", "to": "reviewer"},
            {"from": "reviewer", "to": "synthesizer"},
            {"from": "synthesizer", "to": "stop"},
        ],
    });
    crate::graph::layout_definition_in_place(&mut defn, 230, 150, 40, 30);
    defn
}

// ── Composer prompt & catalogue (composer_prompt) ────────────────────

fn role_help(role: &str) -> &'static str {
    match role {
        "planner" => "Rewrites the request into a structured brief + checklist.",
        "worker" => "Executes the plan with full tools. Use shared-context to make it persist across loop iterations.",
        "critic" => "Reviews the worker output against the checklist; emits a verdict (STOP / CONTINUE).",
        "reviewer" => "Fresh independent second-opinion read; outputs a punch list.",
        "researcher" => "Gathers + verifies info from web sources.",
        "coder" => "Reads / writes / edits code across files.",
        "analyst" => "Quantitative analysis of on-disk data.",
        "writer" => "Long-form prose from raw inputs.",
        "browser" => "Interacts with live browser tabs.",
        "synthesizer" => "Merges many agent outputs into one converged result.",
        "router" => "Classifies each item and routes it down a branch.",
        "general" => "Versatile fallback when no specialist fits.",
        "virtual_user" => "Stands in for the human (autopilot): auto-replies to keep a task going until done. Speaks as the USER side; emits [VU: TASK_DONE] when finished.",
        _ => "",
    }
}

fn control_help(kind: &str) -> &'static str {
    match kind {
        "start" => "Entry point. Exactly one. The user request flows in here.",
        "stop" => "Terminal. Exactly one. The converged result returns to chat.",
        "loop" => "Repeat the wrapped step until a stop condition.",
        "parallel" => {
            "Fan out downstream agents concurrently. Outgoing edges define the fan-out width."
        }
        "barrier" => "Wait for all parallel branches, then continue.",
        "branch" => "Route the flow down one path. Outgoing edges define the available routes.",
        "artifact" => "Declare an expected intermediate deliverable for the run log.",
        "human" => "Ask for approval/input or notify the user during a run.",
        _ => "",
    }
}

fn field_signature(spec: &Value) -> String {
    let key = spec.get("key").and_then(Value::as_str).unwrap_or("");
    let kind = spec.get("kind").and_then(Value::as_str).unwrap_or("");
    if kind == "select" {
        let values: Vec<String> = spec
            .get("options")
            .and_then(Value::as_array)
            .map(|opts| {
                opts.iter()
                    .filter(|opt| opt.get("disabled").and_then(Value::as_bool) != Some(true))
                    .filter_map(|opt| opt.get("value").and_then(Value::as_str))
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let qualifier = if spec.get("allowUnknown").and_then(Value::as_bool) == Some(true) {
            "suggested "
        } else {
            ""
        };
        return format!("{key} ({qualifier}{})", values.join("|"));
    }
    if kind == "int" {
        let mut bounds = String::new();
        if let Some(min_v) = spec.get("min").and_then(Value::as_i64) {
            bounds.push_str(&format!(">={min_v}"));
        }
        let upper = spec
            .get("max")
            .and_then(Value::as_i64)
            .or_else(|| spec.get("runtimeMax").and_then(Value::as_i64));
        if let Some(u) = upper {
            bounds.push_str(&format!("<={u}"));
        }
        if bounds.is_empty() {
            return format!("{key} (int)");
        }
        return format!("{key} (int {bounds})");
    }
    format!("{key} ({kind})")
}

fn schema_signature(schema: &[Value]) -> String {
    if schema.is_empty() {
        return "none".to_string();
    }
    schema
        .iter()
        .map(field_signature)
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn composer_catalogue() -> (String, String) {
    let roles = KNOWN_ROLES
        .iter()
        .map(|role| {
            let sig = schema_signature(&role_param_schema(role));
            format!("  - {role}: {} Task params: {sig}.", role_help(role))
        })
        .collect::<Vec<_>>()
        .join("\n");

    let ctrl_schemas = control_param_schema_map();
    let controls = CONTROL_KIND_ORDER
        .iter()
        .map(|&(kind, single)| {
            let schema = ctrl_schemas
                .get(kind)
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let sig = schema_signature(schema);
            let suffix = if single { " (at most one)" } else { "" };
            format!("  - {kind}: {} Params: {sig}.{suffix}", control_help(kind))
        })
        .collect::<Vec<_>>()
        .join("\n");

    (roles, controls)
}

pub fn normalize_compose_history(history: &Value) -> Vec<Value> {
    let Some(arr) = history.as_array() else {
        return Vec::new();
    };
    let start = arr.len().saturating_sub(MAX_COMPOSE_HISTORY_ITEMS);
    let mut normalized = Vec::new();
    for turn in &arr[start..] {
        let Some(obj) = turn.as_object() else {
            continue;
        };
        let role = obj.get("role").and_then(Value::as_str).unwrap_or("");
        if role != "user" && role != "assistant" {
            continue;
        }
        let Some(content_raw) = obj.get("content").and_then(Value::as_str) else {
            continue;
        };
        let trimmed = content_raw.trim();
        if !trimmed.is_empty() {
            let truncated: String = trimmed
                .chars()
                .take(MAX_COMPOSE_HISTORY_CONTENT_LENGTH)
                .collect();
            normalized.push(json!({"role": role, "content": truncated}));
        }
    }
    normalized
}

pub fn build_composer_messages(
    requirement: &str,
    current: Option<&Value>,
    history: &Value,
) -> Vec<Value> {
    let (roles, controls) = composer_catalogue();
    let system = format!(
        "You are the Tofu Orchestration Composer. You design agent
orchestration graphs — iterative verifier loops, fan-out/synthesize flows,
adversarial verification, etc. — from a user's natural-language request.

You return STRICT JSON only: no prose, no markdown fences, no commentary
outside the JSON object.

A graph is a set of NODES wired by directed EDGES.

Node types:
  * \"role\"    — an agent. fields: id, type:\"role\", role:<role>, name?,
                params:{{objective?, tier?(light|standard|heavy),
                isolation?(fresh-context|shared-context),
                emits?(user|assistant)}}
  * \"subflow\" — a \"big role\" composed of small roles: ONE node that runs a
                whole nested graph. fields: id, type:\"subflow\", role:<label>,
                name?, params:{{definition:<a full nested graph>, emits?}}.
                Use it to encapsulate a reusable multi-step unit and design
                its internal context organisation independently.
  * \"control\" — structure. fields: id, type:\"control\", kind:<kind>,
                name?, params:{{...kind-specific}}

The MESSAGE axis (params.emits) is ORTHOGONAL to role: it sets which side
of the chat a turn lands on. Omit it to use the per-role default
(critic/reviewer/virtual_user → \"user\"; everything else → \"assistant\").
Set it explicitly only to override that default.

Available agent roles:
{roles}

Available control kinds:
{controls}

CRITICAL design rules:
  * Exactly one \"start\" and one \"stop\" node. The flow goes start → … → stop.
  * A \"loop\" expressing iterate-until-done should wrap a worker (+ a
    verifier critic) with the verifier edge looping back to the loop node.
  * A stateful worker that must remember across loop iterations MUST set
    params.isolation = \"shared-context\". One-shot parallel agents use
    \"fresh-context\".
  * Use a \"synthesizer\" after a \"barrier\" to merge fan-out results.
  * Parallel width and branch routes come ONLY from outgoing edges. Never
    write shadow counts/concurrency params for them.
  * AUTOPILOT pattern: a loop wrapping worker → virtual_user, where the
    virtual_user (emits \"user\") auto-replies to keep a task going and
    ends the loop with [VU: TASK_DONE]. The loop's verifier is
    \"virtual_user\".
  * Node ids must be unique short strings (e.g. \"planner1\", \"loop1\").
  * Do NOT invent roles/kinds outside the lists above.

Return JSON with EXACTLY this shape:
{{
  \"reply\": \"one or two sentences describing what you built/changed\",
  \"definition\": {{
    \"schema\": \"{SCHEMA_ID}\",
    \"name\": \"<short flow name>\",
    \"nodes\": [ ... ],
    \"edges\": [ {{\"from\": \"<id>\", \"to\": \"<id>\"}} ]
  }}
}}
"
    );
    let mut messages = vec![json!({"role": "system", "content": system})];
    messages.extend(normalize_compose_history(history));

    let current_obj = current.and_then(Value::as_object).filter(|obj| {
        let has_nodes = obj
            .get("nodes")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        let has_edges = obj
            .get("edges")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        has_nodes || has_edges
    });
    let user = if let Some(obj) = current_obj {
        let slim = json!({
            "name": obj.get("name").cloned().unwrap_or(Value::Null),
            "nodes": obj.get("nodes").cloned().unwrap_or(Value::Null),
            "edges": obj.get("edges").cloned().unwrap_or(Value::Null),
        });
        let raw_json = serde_json::to_string(&slim).unwrap_or_default();
        let serialized: String = raw_json.chars().take(8000).collect();
        format!("Current graph:\n{serialized}\n\nModify it per this request:\n{requirement}")
    } else {
        format!("Create a new orchestration graph for this request:\n{requirement}")
    };
    messages.push(json!({"role": "user", "content": user}));
    messages
}

pub fn bootstrap_tables() -> Value {
    json!({
        "role_param_schema": Value::Object(role_param_schema_map()),
        "role_execution_fields": role_execution_fields(),
        "generic_role_schema": generic_role_base_schema(),
        "control_kinds": Value::Object(control_kinds_map()),
        "control_node_defaults": Value::Object(control_node_defaults_map()),
        "control_param_schema": Value::Object(control_param_schema_map()),
        "execution_option_order": execution_option_order(),
        "known_roles": KNOWN_ROLES,
        "verifier_roles": VERIFIER_ROLES,
        "valid_param_kinds": VALID_PARAM_KINDS,
    })
}
