#![forbid(unsafe_code)]
//! Pure-Rust domain engine for `scripts/audit_tests.py`.

use crate::error::{RpcError, RpcResult};
use crate::scripts::check_architecture::py_repr;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::UNIX_EPOCH;

const ASSERT_CALL_NAMES: &[&str] = &[
    "assertEqual",
    "assertNotEqual",
    "assertTrue",
    "assertFalse",
    "assertIs",
    "assertIsNot",
    "assertIsNone",
    "assertIsNotNone",
    "assertIn",
    "assertNotIn",
    "assertRaises",
    "assertRaisesRegex",
    "assertAlmostEqual",
    "assertGreater",
    "assertGreaterEqual",
    "assertLess",
    "assertLessEqual",
    "assertCountEqual",
    "assertListEqual",
    "assertDictEqual",
    "assertSetEqual",
    "assertRegex",
    "assertNotRegex",
    "assertIsInstance",
    "fail",
    "failUnless",
    "assert_called",
    "assert_called_once",
    "assert_called_with",
    "assert_called_once_with",
    "assert_any_call",
    "assert_has_calls",
    "assert_not_called",
    "assert_awaited",
    "assert_awaited_once",
    "raises",
    "warns",
    "approx",
    "check_output",
    "assert_frame_equal",
    "validate",
    "validate_pair",
    "validate_observation",
];

const SKIP_NAMES: &[&str] = &["skip", "skipif", "xfail", "skipTest", "skipUnless"];

const TEMPORARY_TREE_SOURCES: &[&str] = &["tmp_path", "tmpdir", "tmp_path_factory", "tempfile"];

const SHIPPED_DIRS: &[&str] = &[
    "lib/",
    "routes/",
    "frontend/src/",
    "static/",
    "scripts/",
    "bootstrap_pkg/",
    "desktop/",
    "deploy/",
    "browser_extension/",
    "server.py",
    "bootstrap.py",
    "export.py",
    "restart_15000.sh",
    "install.sh",
    "vite.config.mjs",
    "index.html",
    "package.json",
    "docker-compose.yml",
    "Dockerfile",
];

const HIGH_RISK_PREFIXES: &[&str] = &[
    "lib/storage/",
    "lib/storage_authority_sql/",
    "lib/tasks_pkg/",
    "lib/agent_core/",
    "lib/agent_loop",
    "lib/agent_verdict/",
    "lib/llm/",
    "lib/llm_dispatch/",
    "lib/billing/",
    "lib/production/",
    "lib/conversations/",
    "routes/api_v1/",
];

const BLOCKING: &[&str] = &["A0", "A1", "A2", "A", "B", "C", "D", "E", "F", "G"];
const REPORT_ORDER: &[&str] = &["A0", "A1", "A2", "A", "B", "C", "D", "E", "F", "G"];

fn cat_label(cat: &str) -> &'static str {
    match cat {
        "A0" => "unparseable file",
        "A1" => "SKIP-ONLY test (structurally cannot fail)",
        "A2" => "subject call laundered by bare except: pass",
        "A" => "test with NO assertion (incl. helper closure)",
        "B" => "vacuous assertion (green by construction)",
        "C" => "assertions swallowed by try/except",
        "D" => "unconditional skip/xfail",
        "E" => "DRIFTED source anchor (guard may be dead)",
        "F" => "reference to a missing repo path",
        "G" => "implementation-face (reads shipped source text)",
        _ => "",
    }
}

fn assert_helper_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(_?(expect|must|check|verify|require|ensure|assert)\w*)$")
            .expect("valid assert helper regex")
    })
}

fn path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^(lib|routes|static|scripts|tests|tofu|docs|desktop|clients)/[\w./\-]+\.(py|js|css|md|json|html|txt|toml|sh|d\.ts)$",
        )
        .expect("valid path regex")
    })
}

fn neuter_var_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(neuter|poison|patched|mutat|broken|stripped)")
            .expect("valid neuter var regex")
    })
}

fn module_mentions_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b((?:lib|routes)(?:\.\w+)+)").expect("valid module regex"))
}

fn path_mentions_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b((?:lib|routes)/[\w/]+\.py)").expect("valid path regex"))
}

fn migrated_source_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"/\* ===== migrated source: (.+?) ===== \*/").expect("valid migrated regex")
    })
}

fn assert_call_names_set() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| ASSERT_CALL_NAMES.iter().copied().collect())
}

// ── AST Arena ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
enum ConstVal {
    Str(String),
    Bool(bool),
    Int(i64),
    Float(f64),
    NoneVal,
    Other,
}

#[derive(Debug, Clone)]
struct AstNode {
    kind: String,
    py_id: u64,
    lineno: i64,
    end_lineno: i64,
    children: Vec<usize>,
    body: Vec<usize>,
    orelse: Vec<usize>,
    finalbody: Vec<usize>,
    handlers: Vec<usize>,
    cases: Vec<usize>,
    items: Vec<usize>,
    decorator_list: Vec<usize>,
    targets: Vec<usize>,
    target: Option<usize>,
    value: Option<usize>,
    func: Option<usize>,
    args: Vec<usize>,
    args_node: Option<usize>,
    keywords: Vec<usize>,
    test: Option<usize>,
    left: Option<usize>,
    right: Option<usize>,
    operand: Option<usize>,
    values: Vec<usize>,
    comparators: Vec<usize>,
    elts: Vec<usize>,
    context_expr: Option<usize>,
    optional_vars: Option<usize>,
    exc_type: Option<usize>,
    names: Vec<usize>,
    name: Option<String>,
    asname: Option<String>,
    id: Option<String>,
    store: bool,
    attr: Option<String>,
    arg: Option<String>,
    module: Option<String>,
    level: i64,
    op: Option<String>,
    ops: Vec<String>,
    unparsed: Option<String>,
    const_val: Option<ConstVal>,
}

#[derive(Debug, Clone)]
struct AstArena {
    nodes: Vec<AstNode>,
}

impl AstArena {
    fn from_value(root: &Value) -> RpcResult<(Self, usize)> {
        let mut arena = Self { nodes: Vec::new() };
        let idx = arena.ingest(root)?;
        Ok((arena, idx))
    }

    fn ingest(&mut self, val: &Value) -> RpcResult<usize> {
        let obj = val
            .as_object()
            .ok_or_else(|| RpcError::type_error("AST node must be an object"))?;
        let kind = obj
            .get("t")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::value_error("AST node missing 't'"))?
            .to_string();
        let py_id = obj.get("i").and_then(Value::as_u64).unwrap_or(0);
        let lineno = obj.get("l").and_then(Value::as_i64).unwrap_or(0);
        let end_lineno = obj.get("e").and_then(Value::as_i64).unwrap_or(lineno);
        let unparsed = obj.get("u").and_then(Value::as_str).map(ToOwned::to_owned);
        let id = obj.get("id").and_then(Value::as_str).map(ToOwned::to_owned);
        let store = obj.get("st").and_then(Value::as_bool).unwrap_or(false);
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let asname = obj
            .get("asname")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let attr = obj
            .get("attr")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let arg = obj
            .get("arg")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let module = obj
            .get("module")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let level = obj.get("level").and_then(Value::as_i64).unwrap_or(0);
        let op = obj.get("op").and_then(Value::as_str).map(ToOwned::to_owned);
        let ops = obj
            .get("ops")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();

        let const_val = if kind == "Constant" {
            let vt = obj.get("vt").and_then(Value::as_str).unwrap_or("o");
            Some(match vt {
                "s" => ConstVal::Str(
                    obj.get("v")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                ),
                "b" => ConstVal::Bool(obj.get("v").and_then(Value::as_bool).unwrap_or(false)),
                "i" => {
                    if let Some(n) = obj.get("v").and_then(Value::as_i64) {
                        ConstVal::Int(n)
                    } else {
                        ConstVal::Other
                    }
                }
                "f" => {
                    let f = obj
                        .get("v")
                        .and_then(Value::as_str)
                        .and_then(|s| s.parse::<f64>().ok())
                        .or_else(|| obj.get("v").and_then(Value::as_f64))
                        .unwrap_or(f64::NAN);
                    ConstVal::Float(f)
                }
                "n" => ConstVal::NoneVal,
                _ => ConstVal::Other,
            })
        } else {
            None
        };

        let idx = self.nodes.len();
        self.nodes.push(AstNode {
            kind: kind.clone(),
            py_id,
            lineno,
            end_lineno,
            children: Vec::new(),
            body: Vec::new(),
            orelse: Vec::new(),
            finalbody: Vec::new(),
            handlers: Vec::new(),
            cases: Vec::new(),
            items: Vec::new(),
            decorator_list: Vec::new(),
            targets: Vec::new(),
            target: None,
            value: None,
            func: None,
            args: Vec::new(),
            args_node: None,
            keywords: Vec::new(),
            test: None,
            left: None,
            right: None,
            operand: None,
            values: Vec::new(),
            comparators: Vec::new(),
            elts: Vec::new(),
            context_expr: None,
            optional_vars: None,
            exc_type: None,
            names: Vec::new(),
            name,
            asname,
            id,
            store,
            attr,
            arg,
            module,
            level,
            op,
            ops,
            unparsed,
            const_val,
        });

        let mut children: Vec<usize> = Vec::new();
        let mut body: Vec<usize> = Vec::new();
        let mut orelse: Vec<usize> = Vec::new();
        let mut finalbody: Vec<usize> = Vec::new();
        let mut handlers: Vec<usize> = Vec::new();
        let mut cases: Vec<usize> = Vec::new();
        let mut items: Vec<usize> = Vec::new();
        let mut decorator_list: Vec<usize> = Vec::new();
        let mut targets: Vec<usize> = Vec::new();
        let mut target: Option<usize> = None;
        let mut value_node: Option<usize> = None;
        let mut func: Option<usize> = None;
        let mut args: Vec<usize> = Vec::new();
        let mut args_node: Option<usize> = None;
        let mut keywords: Vec<usize> = Vec::new();
        let mut test: Option<usize> = None;
        let mut left: Option<usize> = None;
        let mut right: Option<usize> = None;
        let mut operand: Option<usize> = None;
        let mut values: Vec<usize> = Vec::new();
        let mut comparators: Vec<usize> = Vec::new();
        let mut elts: Vec<usize> = Vec::new();
        let mut context_expr: Option<usize> = None;
        let mut optional_vars: Option<usize> = None;
        let mut exc_type: Option<usize> = None;
        let mut names: Vec<usize> = Vec::new();

        for (field, field_val) in obj {
            if matches!(
                field.as_str(),
                "t" | "i" | "l" | "e" | "u" | "vt" | "v" | "id" | "st" | "op" | "ops"
            ) {
                continue;
            }
            if let Some(child_obj) = field_val.as_object() {
                if child_obj.contains_key("t") {
                    let cidx = self.ingest(field_val)?;
                    children.push(cidx);
                    match field.as_str() {
                        "target" => target = Some(cidx),
                        "value" => value_node = Some(cidx),
                        "func" => func = Some(cidx),
                        "args" => args_node = Some(cidx),
                        "test" => test = Some(cidx),
                        "left" => left = Some(cidx),
                        "right" => right = Some(cidx),
                        "operand" => operand = Some(cidx),
                        "context_expr" => context_expr = Some(cidx),
                        "optional_vars" => optional_vars = Some(cidx),
                        "type" => exc_type = Some(cidx),
                        _ => {}
                    }
                }
            } else if let Some(arr) = field_val.as_array() {
                let mut list_indices: Vec<usize> = Vec::new();
                for elem in arr {
                    if elem.as_object().is_some_and(|o| o.contains_key("t")) {
                        let cidx = self.ingest(elem)?;
                        children.push(cidx);
                        list_indices.push(cidx);
                    }
                }
                match field.as_str() {
                    "body" => body = list_indices,
                    "orelse" => orelse = list_indices,
                    "finalbody" => finalbody = list_indices,
                    "handlers" => handlers = list_indices,
                    "cases" => cases = list_indices,
                    "items" => items = list_indices,
                    "decorator_list" => decorator_list = list_indices,
                    "targets" => targets = list_indices,
                    "args" => args = list_indices,
                    "keywords" => keywords = list_indices,
                    "values" => values = list_indices,
                    "comparators" => comparators = list_indices,
                    "elts" => elts = list_indices,
                    "names" => names = list_indices,
                    _ => {}
                }
            }
        }

        let node = &mut self.nodes[idx];
        node.children = children;
        node.body = body;
        node.orelse = orelse;
        node.finalbody = finalbody;
        node.handlers = handlers;
        node.cases = cases;
        node.items = items;
        node.decorator_list = decorator_list;
        node.targets = targets;
        node.target = target;
        node.value = value_node;
        node.func = func;
        node.args = args;
        node.args_node = args_node;
        node.keywords = keywords;
        node.test = test;
        node.left = left;
        node.right = right;
        node.operand = operand;
        node.values = values;
        node.comparators = comparators;
        node.elts = elts;
        node.context_expr = context_expr;
        node.optional_vars = optional_vars;
        node.exc_type = exc_type;
        node.names = names;

        Ok(idx)
    }

    fn node(&self, idx: usize) -> &AstNode {
        &self.nodes[idx]
    }

    /// Breadth-first traversal matching Python's `ast.walk(node)`.
    fn walk(&self, start: usize) -> Vec<usize> {
        let mut out = Vec::new();
        let mut todo = VecDeque::new();
        todo.push_back(start);
        while let Some(idx) = todo.pop_front() {
            out.push(idx);
            for &c in &self.nodes[idx].children {
                todo.push_back(c);
            }
        }
        out
    }

    /// Breadth-first traversal of a list of roots matching `ast.walk(ast.Module(body=...))`.
    fn walk_list(&self, roots: &[usize]) -> Vec<usize> {
        let mut out = Vec::new();
        let mut todo: VecDeque<usize> = roots.iter().copied().collect();
        while let Some(idx) = todo.pop_front() {
            out.push(idx);
            for &c in &self.nodes[idx].children {
                todo.push_back(c);
            }
        }
        out
    }

    /// Matching Python `_own_body_nodes(scope)`: BFS stopping before descending into
    /// nested `FunctionDef`/`AsyncFunctionDef`/`Lambda` (still yielding them).
    fn own_body_nodes(&self, scope: usize) -> Vec<usize> {
        let mut out = Vec::new();
        let mut pending = VecDeque::new();
        pending.push_back(scope);
        while let Some(idx) = pending.pop_front() {
            out.push(idx);
            if idx != scope && is_def_or_lambda(&self.nodes[idx].kind) {
                continue;
            }
            for &c in &self.nodes[idx].children {
                pending.push_back(c);
            }
        }
        out
    }

    /// Matching Python `_scope_statements(scope)`: pre-order DFS over statement lists only.
    fn scope_statements(&self, scope: usize) -> Vec<usize> {
        let mut out = Vec::new();
        let mut stack: Vec<usize> = self.nodes[scope].body.iter().rev().copied().collect();
        while let Some(idx) = stack.pop() {
            out.push(idx);
            let n = &self.nodes[idx];
            if matches!(
                n.kind.as_str(),
                "FunctionDef" | "AsyncFunctionDef" | "ClassDef"
            ) {
                continue;
            }
            let mut nested: Vec<usize> = Vec::new();
            match n.kind.as_str() {
                "If" | "For" | "AsyncFor" | "While" => {
                    nested.extend(&n.body);
                    nested.extend(&n.orelse);
                }
                "With" | "AsyncWith" => {
                    nested.extend(&n.body);
                }
                "Try" | "TryStar" => {
                    nested.extend(&n.body);
                    for &h in &n.handlers {
                        nested.extend(&self.nodes[h].body);
                    }
                    nested.extend(&n.orelse);
                    nested.extend(&n.finalbody);
                }
                "Match" => {
                    for &c in &n.cases {
                        nested.extend(&self.nodes[c].body);
                    }
                }
                _ => {}
            }
            for &item in nested.iter().rev() {
                stack.push(item);
            }
        }
        out
    }

    fn call_name(&self, idx: usize) -> &str {
        let n = &self.nodes[idx];
        let target = if n.kind == "Call" {
            match n.func {
                Some(f) => &self.nodes[f],
                None => return "",
            }
        } else {
            n
        };
        if target.kind == "Attribute" {
            target.attr.as_deref().unwrap_or("")
        } else if target.kind == "Name" {
            target.id.as_deref().unwrap_or("")
        } else {
            ""
        }
    }

    fn qualified_name(&self, idx: usize) -> String {
        let n = &self.nodes[idx];
        if n.kind == "Name" {
            return n.id.clone().unwrap_or_default();
        }
        if n.kind == "Attribute" {
            if let Some(val_idx) = n.value {
                let parent = self.qualified_name(val_idx);
                if !parent.is_empty() {
                    if let Some(attr) = &n.attr {
                        return format!("{parent}.{attr}");
                    }
                }
            }
        }
        String::new()
    }
}

fn is_func_def(kind: &str) -> bool {
    kind == "FunctionDef" || kind == "AsyncFunctionDef"
}

fn is_def_or_lambda(kind: &str) -> bool {
    kind == "FunctionDef" || kind == "AsyncFunctionDef" || kind == "Lambda"
}

fn is_test_func_node(node: &AstNode) -> bool {
    is_func_def(&node.kind) && node.name.as_deref().is_some_and(|n| n.starts_with("test_"))
}

fn const_is_truthy_one_or_true(cv: &ConstVal) -> bool {
    match cv {
        ConstVal::Bool(true) => true,
        ConstVal::Int(1) => true,
        ConstVal::Float(f) => *f == 1.0,
        _ => false,
    }
}

// ── Shared Helper & Neighbor Module Stores ────────────────────────────────

#[derive(Debug)]
struct SharedHelpersStore {
    entries: HashMap<String, (AstArena, usize)>,
}

#[derive(Debug)]
struct ParsedModule {
    arena: AstArena,
    root: usize,
}

fn shared_helpers_cache() -> &'static Mutex<HashMap<String, Arc<SharedHelpersStore>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Arc<SharedHelpersStore>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn test_module_cache() -> &'static Mutex<HashMap<String, Arc<ParsedModule>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Arc<ParsedModule>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

// ── Git / Filesystem Repo Context ─────────────────────────────────────────

#[derive(Debug)]
struct RepoGitState {
    stamp: (Option<u128>, Option<u64>, Option<u128>, Option<u64>),
    is_git_repo: bool,
    index_paths: HashSet<String>,
    ignored: HashMap<String, bool>,
}

fn file_stamp(path: &Path) -> (Option<u128>, Option<u64>) {
    match fs::metadata(path) {
        Ok(m) => {
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos());
            (mtime, Some(m.len()))
        }
        Err(_) => (None, None),
    }
}

fn git_index_path(repo: &Path) -> std::path::PathBuf {
    let dot_git = repo.join(".git");
    if dot_git.is_file() {
        if let Ok(content) = fs::read_to_string(&dot_git) {
            if let Some(rest) = content.trim().strip_prefix("gitdir:") {
                let raw = rest.trim();
                let dir = Path::new(raw);
                let resolved = if dir.is_absolute() {
                    dir.to_path_buf()
                } else {
                    repo.join(dir)
                };
                return resolved.join("index");
            }
        }
    }
    dot_git.join("index")
}

fn repo_git_stamp(repo: &Path) -> (Option<u128>, Option<u64>, Option<u128>, Option<u64>) {
    let (im, il) = file_stamp(&git_index_path(repo));
    let (gm, gl) = file_stamp(&repo.join(".gitignore"));
    (im, il, gm, gl)
}

fn git_cache() -> &'static Mutex<HashMap<String, RepoGitState>> {
    static CACHE: OnceLock<Mutex<HashMap<String, RepoGitState>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

struct RepoFs<'a> {
    repo: &'a str,
    repo_path: &'a Path,
    is_file_cache: HashMap<String, bool>,
    exists_cache: HashMap<String, bool>,
    text_cache: HashMap<String, Option<String>>,
}

impl<'a> RepoFs<'a> {
    fn new(repo: &'a str) -> Self {
        Self {
            repo,
            repo_path: Path::new(repo),
            is_file_cache: HashMap::new(),
            exists_cache: HashMap::new(),
            text_cache: HashMap::new(),
        }
    }

    fn is_file(&mut self, rel: &str) -> bool {
        if let Some(&v) = self.is_file_cache.get(rel) {
            return v;
        }
        let v = self.repo_path.join(rel).is_file();
        self.is_file_cache.insert(rel.to_string(), v);
        v
    }

    fn exists(&mut self, rel: &str) -> bool {
        if let Some(&v) = self.exists_cache.get(rel) {
            return v;
        }
        let v = self.repo_path.join(rel).exists();
        self.exists_cache.insert(rel.to_string(), v);
        v
    }

    fn repo_text(&mut self, rel: &str) -> Option<String> {
        if let Some(cached) = self.text_cache.get(rel) {
            return cached.clone();
        }
        let val = fs::read_to_string(self.repo_path.join(rel)).ok();
        self.text_cache.insert(rel.to_string(), val.clone());
        val
    }

    fn gitignored(&self, rel: &str) -> bool {
        let stamp = repo_git_stamp(self.repo_path);
        let mut guard = git_cache().lock().expect("git cache lock");
        let needs_init = match guard.get(self.repo) {
            Some(state) => state.stamp != stamp,
            None => true,
        };
        if needs_init {
            let output = Command::new("git")
                .args(["ls-files", "-z"])
                .current_dir(self.repo_path)
                .output();
            let (is_git_repo, index_paths) = match output {
                Ok(out) if out.status.success() => {
                    let set: HashSet<String> = out
                        .stdout
                        .split(|&b| b == 0)
                        .filter(|s| !s.is_empty())
                        .map(|s| String::from_utf8_lossy(s).into_owned())
                        .collect();
                    (true, set)
                }
                _ => (false, HashSet::new()),
            };
            guard.insert(
                self.repo.to_string(),
                RepoGitState {
                    stamp,
                    is_git_repo,
                    index_paths,
                    ignored: HashMap::new(),
                },
            );
        }
        let state = guard.get_mut(self.repo).expect("initialized git state");
        if !state.is_git_repo {
            return false;
        }
        if state.index_paths.contains(rel) {
            return false;
        }
        if let Some(&cached) = state.ignored.get(rel) {
            return cached;
        }
        let ignored = Command::new("git")
            .args(["check-ignore", "-q", "--", rel])
            .current_dir(self.repo_path)
            .output()
            .is_ok_and(|o| o.status.success());
        state.ignored.insert(rel.to_string(), ignored);
        ignored
    }
}

// ── Posix normpath matching Python os.path.normpath ───────────────────────

fn posix_normpath(raw: &str) -> String {
    if raw.is_empty() {
        return ".".to_string();
    }
    let mut initial_slashes: usize = if raw.starts_with('/') { 1 } else { 0 };
    if initial_slashes == 1 && raw.starts_with("//") && !raw.starts_with("///") {
        initial_slashes = 2;
    }
    let mut new_comps: Vec<&str> = Vec::new();
    for comp in raw.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp != ".."
            || (initial_slashes == 0 && new_comps.is_empty())
            || new_comps.last() == Some(&"..")
        {
            new_comps.push(comp);
        } else if !new_comps.is_empty() {
            new_comps.pop();
        }
    }
    let mut out = "/".repeat(initial_slashes);
    out.push_str(&new_comps.join("/"));
    if out.is_empty() {
        ".".to_string()
    } else {
        out
    }
}

// ── Per-Function Detectors ────────────────────────────────────────────────

fn comparison_call_ids(arena: &AstArena, fn_idx: usize) -> HashSet<usize> {
    let mut out = HashSet::new();
    for idx in arena.own_body_nodes(fn_idx) {
        if arena.node(idx).kind == "Compare" {
            for node_idx in arena.walk(idx) {
                if arena.node(node_idx).kind == "Call" {
                    out.insert(node_idx);
                }
            }
        }
    }
    out
}

fn body_asserts(arena: &AstArena, fn_idx: usize) -> bool {
    let compared_calls = comparison_call_ids(arena, fn_idx);
    let call_names = assert_call_names_set();
    let helper_re = assert_helper_re();

    for idx in arena.own_body_nodes(fn_idx) {
        let n = arena.node(idx);
        if n.kind == "Assert" || n.kind == "Raise" {
            return true;
        }
        if n.kind == "Call" {
            let nm = arena.call_name(idx);
            if nm == "approx" && !compared_calls.contains(&idx) {
                continue;
            }
            if call_names.contains(nm) || helper_re.is_match(nm) {
                return true;
            }
            if nm == "run" {
                if let Some(func_idx) = n.func {
                    let fnode = arena.node(func_idx);
                    if fnode.kind == "Attribute" {
                        if let Some(val_idx) = fnode.value {
                            let vnode = arena.node(val_idx);
                            if vnode.kind == "Name"
                                && vnode.id.as_deref() == Some("subprocess")
                                && n.keywords.iter().any(|&kw_idx| {
                                    let kw = arena.node(kw_idx);
                                    kw.arg.as_deref() == Some("check")
                                        && kw.value.is_some_and(|vi| {
                                            matches!(
                                                arena.node(vi).const_val,
                                                Some(ConstVal::Bool(true))
                                            )
                                        })
                                })
                            {
                                return true;
                            }
                        }
                    }
                }
            }
        }
    }
    false
}

fn callback_raises(arena: &AstArena, fn_idx: usize) -> bool {
    for idx in arena.own_body_nodes(fn_idx) {
        let n = arena.node(idx);
        if n.kind == "Raise" {
            return true;
        }
        if n.kind == "Call" {
            if let Some(fidx) = n.func {
                let qn = arena.qualified_name(fidx);
                if matches!(qn.as_str(), "pytest.fail" | "self.fail" | "self.failUnless")
                    || arena.call_name(idx) == "throw"
                {
                    return true;
                }
            }
        }
    }
    false
}

fn executable_callback_asserts(arena: &AstArena, fn_idx: usize) -> bool {
    if body_asserts(arena, fn_idx) {
        return true;
    }
    for idx in arena.own_body_nodes(fn_idx) {
        let n = arena.node(idx);
        if n.kind == "Call" {
            if let Some(fidx) = n.func {
                let qn = arena.qualified_name(fidx);
                if matches!(qn.as_str(), "pytest.fail" | "self.fail" | "self.failUnless")
                    || arena.call_name(idx) == "throw"
                {
                    return true;
                }
            }
        }
    }
    false
}

#[derive(Clone, PartialEq, Eq)]
enum CalleeRef {
    LocalFn(usize),
    ImportedFn { rel: String, fn_idx: usize },
    SharedHelper(String),
}

struct ClosureCtx<'a> {
    shared: Option<&'a SharedHelpersStore>,
    imported_modules: &'a HashMap<String, Arc<ParsedModule>>,
}

fn module_function_defs(arena: &AstArena, owner_idx: usize) -> HashMap<String, usize> {
    let mut out = HashMap::new();
    for &stmt in &arena.node(owner_idx).body {
        let n = arena.node(stmt);
        if is_func_def(&n.kind) {
            if let Some(name) = &n.name {
                out.insert(name.clone(), stmt);
            }
        }
    }
    out
}

fn test_module_functions<'a>(
    ctx: &'a ClosureCtx<'a>,
    module_name: &str,
) -> HashMap<String, CalleeRef> {
    if !module_name.starts_with("tests.") {
        return HashMap::new();
    }
    let rel = format!("{}.py", module_name.replace('.', "/"));
    let Some(parsed) = ctx.imported_modules.get(&rel) else {
        return HashMap::new();
    };
    module_function_defs(&parsed.arena, parsed.root)
        .into_iter()
        .map(|(fn_name, fn_idx)| {
            (
                fn_name,
                CalleeRef::ImportedFn {
                    rel: rel.clone(),
                    fn_idx,
                },
            )
        })
        .collect()
}

fn imported_test_helper_defs(
    ctx: &ClosureCtx<'_>,
    arena: &AstArena,
    scope_idx: usize,
) -> HashMap<String, CalleeRef> {
    let mut imported: HashMap<String, CalleeRef> = HashMap::new();
    for &stmt_idx in &arena.node(scope_idx).body {
        let stmt = arena.node(stmt_idx);
        if stmt.kind == "ImportFrom" && stmt.level == 0 {
            let mod_name = stmt.module.as_deref().unwrap_or("");
            let defs = test_module_functions(ctx, mod_name);
            for &alias_idx in &stmt.names {
                let alias = arena.node(alias_idx);
                let orig = alias.name.as_deref().unwrap_or("");
                if orig == "*" {
                    continue;
                }
                let bound = alias.asname.as_deref().unwrap_or(orig);
                if let Some(target) = defs.get(orig) {
                    imported.insert(bound.to_string(), target.clone());
                } else {
                    let sub_mod = format!("{mod_name}.{orig}");
                    for (fn_name, target) in test_module_functions(ctx, &sub_mod) {
                        imported.insert(format!("{bound}.{fn_name}"), target);
                    }
                }
            }
        } else if stmt.kind == "Import" {
            for &alias_idx in &stmt.names {
                let alias = arena.node(alias_idx);
                let orig = alias.name.as_deref().unwrap_or("");
                let bound = alias.asname.as_deref().unwrap_or(orig);
                for (fn_name, target) in test_module_functions(ctx, orig) {
                    imported.insert(format!("{bound}.{fn_name}"), target);
                }
            }
        }
    }
    imported
}

fn owned_method_defs(
    fn_arena: &AstArena,
    fn_idx: usize,
    mod_arena: &AstArena,
    mod_root: usize,
    fn_in_module: bool,
) -> HashMap<String, CalleeRef> {
    if !fn_in_module {
        return HashMap::new();
    }
    let Some(args_idx) = fn_arena.node(fn_idx).args_node else {
        return HashMap::new();
    };
    let Some(&first_arg_idx) = fn_arena.node(args_idx).args.first() else {
        return HashMap::new();
    };
    let receiver = fn_arena.node(first_arg_idx).arg.as_deref().unwrap_or("");
    if receiver != "self" && receiver != "cls" {
        return HashMap::new();
    }
    for owner_idx in mod_arena.walk(mod_root) {
        let owner = mod_arena.node(owner_idx);
        if owner.kind == "ClassDef" && owner.body.contains(&fn_idx) {
            return module_function_defs(mod_arena, owner_idx)
                .into_iter()
                .map(|(name, method_idx)| {
                    (format!("{receiver}.{name}"), CalleeRef::LocalFn(method_idx))
                })
                .collect();
        }
    }
    HashMap::new()
}

fn parametrized_drivers(
    fn_arena: &AstArena,
    fn_idx: usize,
    mod_arena: &AstArena,
    mod_root: usize,
    bindings: &HashMap<String, CalleeRef>,
) -> HashMap<String, Vec<CalleeRef>> {
    let mut drivers: HashMap<String, Vec<CalleeRef>> = HashMap::new();
    let mut constants: HashMap<String, Vec<usize>> = HashMap::new();
    for &stmt_idx in &mod_arena.node(mod_root).body {
        let stmt = mod_arena.node(stmt_idx);
        if stmt.kind == "Assign" {
            if let Some(val_idx) = stmt.value {
                for &t_idx in &stmt.targets {
                    let t = mod_arena.node(t_idx);
                    if t.kind == "Name" {
                        if let Some(tid) = &t.id {
                            constants.entry(tid.clone()).or_default().push(val_idx);
                        }
                    }
                }
            }
        }
    }

    for &dec_idx in &fn_arena.node(fn_idx).decorator_list {
        let dec = fn_arena.node(dec_idx);
        if dec.kind != "Call" {
            continue;
        }
        let Some(dec_func) = dec.func else {
            continue;
        };
        if fn_arena.qualified_name(dec_func) != "pytest.mark.parametrize" || dec.args.len() < 2 {
            continue;
        }
        let has_indirect = dec.keywords.iter().any(|&kw_idx| {
            let kw = fn_arena.node(kw_idx);
            kw.arg.as_deref() == Some("indirect")
                && !kw.value.is_some_and(|vi| {
                    matches!(fn_arena.node(vi).const_val, Some(ConstVal::Bool(false)))
                })
        });
        if has_indirect {
            continue;
        }
        let param_idx = dec.args[0];
        let cases_idx = dec.args[1];
        let Some(ConstVal::Str(param_name)) = &fn_arena.node(param_idx).const_val else {
            continue;
        };

        // Resolve cases either inside fn_arena or via module-level constant in mod_arena.
        let (cases_arena, resolved_cases_idx) = if fn_arena.node(cases_idx).kind == "Name" {
            if let Some(cid) = &fn_arena.node(cases_idx).id {
                if let Some(vals) = constants.get(cid) {
                    if vals.len() == 1 {
                        (mod_arena, vals[0])
                    } else {
                        (fn_arena, cases_idx)
                    }
                } else {
                    (fn_arena, cases_idx)
                }
            } else {
                (fn_arena, cases_idx)
            }
        } else {
            (fn_arena, cases_idx)
        };

        let cases_node = cases_arena.node(resolved_cases_idx);
        if (cases_node.kind == "List" || cases_node.kind == "Tuple") && !cases_node.elts.is_empty()
        {
            let mut targets: Vec<CalleeRef> = Vec::with_capacity(cases_node.elts.len());
            let mut all_found = true;
            for &elt_idx in &cases_node.elts {
                let qn = cases_arena.qualified_name(elt_idx);
                if let Some(t) = bindings.get(&qn) {
                    targets.push(t.clone());
                } else {
                    all_found = false;
                    break;
                }
            }
            if all_found {
                drivers.insert(param_name.clone(), targets);
            }
        }
    }
    drivers
}

fn callee_asserts(
    ctx: &ClosureCtx<'_>,
    callee: &CalleeRef,
    local_funcs: &HashMap<String, CalleeRef>,
    helper_funcs: &HashMap<String, CalleeRef>,
    depth: usize,
    mod_arena: &AstArena,
    mod_root: usize,
) -> bool {
    match callee {
        CalleeRef::ImportedFn { rel, fn_idx } => {
            let Some(parsed) = ctx.imported_modules.get(rel) else {
                return false;
            };
            let new_locals: HashMap<String, CalleeRef> =
                module_function_defs(&parsed.arena, parsed.root)
                    .into_iter()
                    .map(|(k, v)| (k, CalleeRef::LocalFn(v)))
                    .collect();
            let mut new_helpers: HashMap<String, CalleeRef> = HashMap::new();
            if let Some(sh) = ctx.shared {
                for name in sh.entries.keys() {
                    new_helpers.insert(name.clone(), CalleeRef::SharedHelper(name.clone()));
                }
            }
            new_helpers.extend(imported_test_helper_defs(ctx, &parsed.arena, parsed.root));
            closure_asserts(
                ctx,
                &CalleeRef::LocalFn(*fn_idx),
                &parsed.arena,
                *fn_idx,
                true,
                &new_locals,
                &new_helpers,
                depth,
                &parsed.arena,
                parsed.root,
            )
        }
        CalleeRef::LocalFn(fn_idx) => closure_asserts(
            ctx,
            callee,
            mod_arena,
            *fn_idx,
            true,
            local_funcs,
            helper_funcs,
            depth,
            mod_arena,
            mod_root,
        ),
        CalleeRef::SharedHelper(name) => {
            let Some(sh) = ctx.shared else {
                return false;
            };
            let Some((h_arena, h_idx)) = sh.entries.get(name) else {
                return false;
            };
            closure_asserts(
                ctx,
                callee,
                h_arena,
                *h_idx,
                false,
                local_funcs,
                helper_funcs,
                depth,
                mod_arena,
                mod_root,
            )
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn closure_asserts(
    ctx: &ClosureCtx<'_>,
    current_ref: &CalleeRef,
    fn_arena: &AstArena,
    fn_idx: usize,
    fn_in_module: bool,
    local_funcs: &HashMap<String, CalleeRef>,
    helper_funcs: &HashMap<String, CalleeRef>,
    depth: usize,
    mod_arena: &AstArena,
    mod_root: usize,
) -> bool {
    let mut direct: bool;
    if fn_in_module {
        direct = body_asserts(fn_arena, fn_idx);
        let mut installed_failure_callbacks = false;
        if !direct {
            let own_nodes = fn_arena.own_body_nodes(fn_idx);
            let mut local_defs: HashMap<String, usize> = HashMap::new();
            let mut local_classes: HashMap<String, usize> = HashMap::new();
            for &idx in &own_nodes {
                let n = fn_arena.node(idx);
                if is_func_def(&n.kind) {
                    if let Some(name) = &n.name {
                        local_defs.insert(name.clone(), idx);
                    }
                } else if n.kind == "ClassDef" {
                    if let Some(name) = &n.name {
                        local_classes.insert(name.clone(), idx);
                    }
                }
            }
            let mut local_callbacks: HashMap<String, usize> = local_defs.clone();
            let mut namespace_callbacks: HashMap<String, usize> = HashMap::new();
            for &stmt_idx in &own_nodes {
                let stmt = fn_arena.node(stmt_idx);
                if stmt.kind != "Assign" {
                    continue;
                }
                let Some(val_idx) = stmt.value else {
                    continue;
                };
                if fn_arena.node(val_idx).kind != "Lambda" {
                    continue;
                }
                for &t_idx in &stmt.targets {
                    let t = fn_arena.node(t_idx);
                    if t.kind == "Name" {
                        if let Some(tid) = &t.id {
                            local_callbacks.insert(tid.clone(), val_idx);
                        }
                    } else if t.kind == "Attribute" {
                        if let Some(tv_idx) = t.value {
                            let tv = fn_arena.node(tv_idx);
                            if tv.kind == "Name" {
                                if let Some(tvid) = &tv.id {
                                    namespace_callbacks.insert(tvid.clone(), val_idx);
                                }
                            }
                        }
                    }
                }
            }

            for &call_idx in &own_nodes {
                let call = fn_arena.node(call_idx);
                if call.kind != "Call" {
                    continue;
                }
                let name = call
                    .func
                    .map(|fi| fn_arena.qualified_name(fi))
                    .unwrap_or_default();
                if name == "monkeypatch.setattr" || name == "monkeypatch.setitem" {
                    for &arg_idx in &call.args {
                        let arg = fn_arena.node(arg_idx);
                        let callback_opt: Option<usize> = if arg.kind == "Lambda" {
                            Some(arg_idx)
                        } else if arg.kind == "Call" {
                            arg.func.and_then(|fi| {
                                let fn_n = fn_arena.node(fi);
                                if fn_n.kind == "Name" {
                                    fn_n.id
                                        .as_deref()
                                        .and_then(|id| local_classes.get(id).copied())
                                } else {
                                    None
                                }
                            })
                        } else if arg.kind == "Name" {
                            let id = arg.id.as_deref().unwrap_or("");
                            let cb = local_classes
                                .get(id)
                                .copied()
                                .or_else(|| local_callbacks.get(id).copied());
                            if cb.is_none() && namespace_callbacks.contains_key(id) {
                                installed_failure_callbacks = true;
                                continue;
                            }
                            cb
                        } else {
                            continue;
                        };
                        let Some(cb_idx) = callback_opt else {
                            continue;
                        };
                        let cb_raises = callback_raises(fn_arena, cb_idx)
                            || (fn_arena.node(cb_idx).kind == "ClassDef"
                                && fn_arena.walk(cb_idx).into_iter().any(|ni| {
                                    is_func_def(&fn_arena.node(ni).kind)
                                        && callback_raises(fn_arena, ni)
                                }));
                        if cb_raises {
                            installed_failure_callbacks = true;
                        }
                        if executable_callback_asserts(fn_arena, cb_idx) {
                            return true;
                        }
                    }
                }

                let first_arg = call.args.first().copied();
                let tail = name.rsplit('.').next().unwrap_or("");
                if matches!(tail, "map" | "submit" | "run" | "add_done_callback") {
                    if let Some(cb_idx) = first_arg {
                        let cb = fn_arena.node(cb_idx);
                        if cb.kind == "Name" {
                            if let Some(cid) = &cb.id {
                                if let Some(&def_idx) = local_defs.get(cid) {
                                    direct = fn_arena.walk(def_idx).into_iter().any(|ni| {
                                        is_func_def(&fn_arena.node(ni).kind)
                                            && executable_callback_asserts(fn_arena, ni)
                                    });
                                    if direct {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }

                if !local_defs.contains_key(tail) {
                    if tail.starts_with("register_") {
                        if let Some(cb_idx) = first_arg {
                            let cb = fn_arena.node(cb_idx);
                            if cb.kind == "Name" {
                                if let Some(cid) = &cb.id {
                                    if let Some(&def_idx) = local_defs.get(cid) {
                                        if callback_raises(fn_arena, def_idx) {
                                            installed_failure_callbacks = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    continue;
                }

                let target_idx = local_defs[tail];
                let matches_target = name == tail
                    || name.contains('.')
                    || fn_arena.walk(call_idx).into_iter().any(|item_idx| {
                        let item = fn_arena.node(item_idx);
                        (item.kind == "Name" && item.id.as_deref() == Some(tail))
                            || matches!(&item.const_val, Some(ConstVal::Str(s)) if s == tail)
                    });
                if matches_target {
                    direct = fn_arena.walk(target_idx).into_iter().any(|ni| {
                        is_func_def(&fn_arena.node(ni).kind)
                            && executable_callback_asserts(fn_arena, ni)
                    });
                }
                if direct {
                    break;
                }
            }

            // Check `with ...raises(...):` containing a raising handler
            for &stmt_idx in &own_nodes {
                let stmt = fn_arena.node(stmt_idx);
                if stmt.kind != "With" {
                    continue;
                }
                let has_raises_item = stmt.items.iter().any(|&item_idx| {
                    fn_arena.node(item_idx).context_expr.is_some_and(|ce| {
                        fn_arena.node(ce).kind == "Call" && fn_arena.call_name(ce) == "raises"
                    })
                });
                if has_raises_item
                    && stmt
                        .body
                        .iter()
                        .any(|&h_idx| callback_raises(fn_arena, h_idx))
                {
                    direct = true;
                    break;
                }
            }

            if installed_failure_callbacks {
                let has_subject_call = fn_arena.node(fn_idx).body.iter().any(|&stmt_idx| {
                    let stmt = fn_arena.node(stmt_idx);
                    if stmt.kind != "Expr" {
                        return false;
                    }
                    let Some(val_idx) = stmt.value else {
                        return false;
                    };
                    let val = fn_arena.node(val_idx);
                    if val.kind != "Call" {
                        return false;
                    }
                    let Some(func_idx) = val.func else {
                        return false;
                    };
                    let func = fn_arena.node(func_idx);
                    func.kind == "Attribute"
                        || (func.kind == "Name"
                            && func
                                .id
                                .as_deref()
                                .is_some_and(|id| !local_defs.contains_key(id) && id != "case"))
                });
                if has_subject_call {
                    direct = true;
                }
            }
        }
    } else {
        direct = fn_arena
            .walk(fn_idx)
            .into_iter()
            .any(|idx| is_def_or_lambda(&fn_arena.node(idx).kind) && body_asserts(fn_arena, idx));
    }

    if direct {
        return true;
    }
    if depth == 0 {
        return false;
    }

    let fn_walk = fn_arena.walk(fn_idx);
    let assigned: HashSet<String> = fn_walk
        .iter()
        .filter_map(|&idx| {
            let n = fn_arena.node(idx);
            if n.kind == "Name" && n.store {
                n.id.clone()
            } else {
                None
            }
        })
        .collect();

    let mut shadowed: HashSet<String> = assigned.clone();
    if let Some(args_idx) = fn_arena.node(fn_idx).args_node {
        for idx in fn_arena.walk(args_idx) {
            let n = fn_arena.node(idx);
            if n.kind == "arg" {
                if let Some(a) = &n.arg {
                    shadowed.insert(a.clone());
                }
            }
        }
    }

    let mut bindings: HashMap<String, CalleeRef> = HashMap::new();
    for (name, helper) in helper_funcs {
        let root_name = name.split('.').next().unwrap_or("");
        if !shadowed.contains(root_name) {
            bindings.insert(name.clone(), helper.clone());
        }
    }
    for (name, local) in local_funcs {
        let root_name = name.split('.').next().unwrap_or("");
        if !shadowed.contains(root_name) {
            bindings.insert(name.clone(), local.clone());
        }
    }

    let mut scoped = imported_test_helper_defs(ctx, fn_arena, fn_idx);
    scoped.extend(owned_method_defs(
        fn_arena,
        fn_idx,
        mod_arena,
        mod_root,
        fn_in_module,
    ));
    for (name, helper) in scoped {
        let root_name = name.split('.').next().unwrap_or("");
        if !assigned.contains(root_name) {
            bindings.insert(name, helper);
        }
    }

    let matrices = parametrized_drivers(fn_arena, fn_idx, mod_arena, mod_root, &bindings);
    for &idx in &fn_walk {
        let n = fn_arena.node(idx);
        if n.kind != "Call" {
            continue;
        }
        let nm = n
            .func
            .map(|fi| fn_arena.qualified_name(fi))
            .unwrap_or_default();
        if let Some(targets) = matrices.get(&nm) {
            if !assigned.contains(&nm)
                && targets.iter().all(|t| {
                    callee_asserts(
                        ctx,
                        t,
                        local_funcs,
                        helper_funcs,
                        depth - 1,
                        mod_arena,
                        mod_root,
                    )
                })
            {
                return true;
            }
        }
        if let Some(callee) = bindings.get(&nm) {
            if callee != current_ref
                && callee_asserts(
                    ctx,
                    callee,
                    local_funcs,
                    helper_funcs,
                    depth - 1,
                    mod_arena,
                    mod_root,
                )
            {
                return true;
            }
        }
    }
    false
}

fn skip_only(arena: &AstArena, fn_idx: usize) -> bool {
    let walked = arena.walk(fn_idx);
    let mut calls: HashSet<&str> = HashSet::new();
    let mut has_assert = false;
    let mut has_raise = false;
    for &idx in &walked {
        let n = arena.node(idx);
        match n.kind.as_str() {
            "Call" => {
                calls.insert(arena.call_name(idx));
            }
            "Assert" => has_assert = true,
            "Raise" => has_raise = true,
            _ => {}
        }
    }
    if !calls.contains("skip") {
        return false;
    }
    let call_names = assert_call_names_set();
    let has_hard = calls.iter().any(|&c| call_names.contains(c) || c == "fail");
    if has_hard || has_assert || has_raise {
        return false;
    }
    for &st_idx in &arena.node(fn_idx).body {
        let st = arena.node(st_idx);
        if st.kind == "Expr" {
            if let Some(val_idx) = st.value {
                if arena.node(val_idx).kind == "Call" {
                    let cn = arena.call_name(val_idx);
                    if !SKIP_NAMES.contains(&cn) {
                        return false;
                    }
                }
            }
        }
    }
    true
}

fn laundered(arena: &AstArena, fn_idx: usize) -> &'static str {
    for idx in arena.walk(fn_idx) {
        let n = arena.node(idx);
        if n.kind != "Try" {
            continue;
        }
        let body_has_call = arena
            .walk_list(&n.body)
            .into_iter()
            .any(|c| arena.node(c).kind == "Call");
        if !body_has_call {
            continue;
        }
        for &h_idx in &n.handlers {
            let h = arena.node(h_idx);
            if !h.body.iter().all(|&s| arena.node(s).kind == "Pass") {
                continue;
            }
            let broad = match h.exc_type {
                None => true,
                Some(t_idx) => {
                    let t = arena.node(t_idx);
                    t.kind == "Name"
                        && matches!(t.id.as_deref(), Some("Exception" | "BaseException"))
                }
            };
            if broad {
                return "subject call wrapped in bare `except Exception: pass`";
            }
        }
    }
    ""
}

fn vacuous_assert(arena: &AstArena, assert_idx: usize) -> String {
    let Some(test_idx) = arena.node(assert_idx).test else {
        return String::new();
    };
    let t = arena.node(test_idx);
    if t.kind == "Constant" {
        if let Some(cv) = &t.const_val {
            match cv {
                ConstVal::Bool(true) => return "assert True — true by construction".to_string(),
                ConstVal::Int(1) => return "assert 1 — true by construction".to_string(),
                ConstVal::Float(f) if *f == 1.0 => {
                    return "assert 1.0 — true by construction".to_string()
                }
                ConstVal::Str(s) if !s.is_empty() => {
                    return format!("assert {} — true by construction", py_repr(s));
                }
                _ => {}
            }
        }
    }
    if t.kind == "BoolOp" && t.op.as_deref() == Some("Or") {
        for &v_idx in &t.values {
            let v = arena.node(v_idx);
            if v.kind == "Constant" {
                if let Some(cv) = &v.const_val {
                    if const_is_truthy_one_or_true(cv) {
                        return "assert ... or True — short-circuits to green".to_string();
                    }
                }
            }
        }
    }
    String::new()
}

fn swallows(arena: &AstArena, fn_idx: usize) -> &'static str {
    let mut assertions: Option<Vec<String>> = None;
    let call_names = assert_call_names_set();

    for idx in arena.walk(fn_idx) {
        let n = arena.node(idx);
        if n.kind != "Try" {
            continue;
        }
        let body_has_assert = arena
            .walk_list(&n.body)
            .into_iter()
            .any(|b| arena.node(b).kind == "Assert");
        if !body_has_assert {
            continue;
        }
        for &h_idx in &n.handlers {
            let h_walk = arena.walk(h_idx);
            let mut names: HashSet<&str> = HashSet::new();
            let mut has_reraise = false;
            let mut has_assert = false;
            for &x in &h_walk {
                let xn = arena.node(x);
                match xn.kind.as_str() {
                    "Call" => {
                        names.insert(arena.call_name(x));
                    }
                    "Raise" => has_reraise = true,
                    "Assert" => has_assert = true,
                    _ => {}
                }
            }
            let mut fails =
                has_assert || names.iter().any(|&c| call_names.contains(c) || c == "fail");

            let asserts_ref = assertions.get_or_insert_with(|| {
                arena
                    .walk(fn_idx)
                    .into_iter()
                    .filter_map(|x| {
                        let xn = arena.node(x);
                        if xn.kind == "Assert" {
                            Some(xn.unparsed.clone().unwrap_or_default())
                        } else {
                            None
                        }
                    })
                    .collect()
            });

            for &x in &h_walk {
                let xn = arena.node(x);
                if xn.kind == "Call" {
                    let cn = arena.call_name(x);
                    if cn == "append"
                        && xn.func.is_some_and(|fi| arena.node(fi).kind == "Attribute")
                    {
                        if let Some(recv) = &xn.unparsed {
                            if asserts_ref
                                .iter()
                                .any(|check| check.contains(recv.as_str()))
                            {
                                fails = true;
                            }
                        }
                    }
                    if cn == "_exit" {
                        if let Some(&arg0) = xn.args.first() {
                            let a0 = arena.node(arg0);
                            if a0.kind == "Constant"
                                && a0
                                    .const_val
                                    .as_ref()
                                    .is_some_and(const_is_truthy_one_or_true)
                            {
                                fails = true;
                            }
                        }
                    }
                } else if xn.kind == "Assign" {
                    for &t_idx in &xn.targets {
                        let t = arena.node(t_idx);
                        if t.kind == "Attribute" {
                            if let Some(attr) = &t.attr {
                                let needle = format!(".{attr}");
                                if asserts_ref.iter().any(|check| check.contains(&needle)) {
                                    fails = true;
                                }
                            }
                        }
                    }
                }
            }

            if has_reraise || fails {
                continue;
            }
            if names.iter().any(|&c| SKIP_NAMES.contains(&c)) {
                return "assertions wrapped in try/except → pytest.skip()";
            }
            return "assertions wrapped in try/except that cannot fail";
        }
    }
    ""
}

fn unconditional_skip(arena: &AstArena, dec_idx: usize) -> String {
    let nm = arena.call_name(dec_idx);
    if nm != "skip" && nm != "xfail" {
        return String::new();
    }
    let dec = arena.node(dec_idx);
    if dec.kind == "Call" {
        for &kw_idx in &dec.keywords {
            if arena.node(kw_idx).arg.as_deref() == Some("condition") {
                return String::new();
            }
        }
        if nm == "xfail" {
            for &kw_idx in &dec.keywords {
                if arena.node(kw_idx).arg.as_deref() == Some("strict") {
                    return String::new();
                }
            }
        }
        if let Some(&arg0) = dec.args.first() {
            if arena.node(arg0).kind != "Constant" {
                return String::new();
            }
        }
    }
    format!("unconditional @{nm}")
}

// ── Shipped Source Reads (Provenance for E & G) ───────────────────────────

fn parses_json(arena: &AstArena, idx: usize) -> bool {
    let n = arena.node(idx);
    if n.kind != "Call" {
        return false;
    }
    let Some(fidx) = n.func else {
        return false;
    };
    let f = arena.node(fidx);
    if f.kind != "Attribute" || !matches!(f.attr.as_deref(), Some("load" | "loads")) {
        return false;
    }
    f.value.is_some_and(|vi| {
        let v = arena.node(vi);
        v.kind == "Name" && v.id.as_deref() == Some("json")
    })
}

fn reads_only_parsed_json(arena: &AstArena, fn_idx: usize, read_calls: &[usize]) -> bool {
    let walked = arena.walk(fn_idx);
    let mut handles: HashMap<String, usize> = HashMap::new();
    for &idx in &walked {
        let n = arena.node(idx);
        if n.kind == "With" {
            for &item_idx in &n.items {
                let item = arena.node(item_idx);
                if let (Some(ce), Some(ov)) = (item.context_expr, item.optional_vars) {
                    if arena.node(ce).kind == "Call"
                        && arena.call_name(ce) == "open"
                        && arena.node(ov).kind == "Name"
                    {
                        if let Some(oid) = &arena.node(ov).id {
                            handles.insert(oid.clone(), ce);
                        }
                    }
                }
            }
        }
    }
    let mut parsed: HashSet<usize> = HashSet::new();
    for &idx in &walked {
        if !parses_json(arena, idx) {
            continue;
        }
        let call = arena.node(idx);
        let Some(&arg0) = call.args.first() else {
            continue;
        };
        let mut arg = arg0;
        let an = arena.node(arg);
        if an.kind == "Name" {
            if let Some(aid) = &an.id {
                if let Some(&h) = handles.get(aid) {
                    arg = h;
                }
            }
        }
        parsed.insert(arg);
    }
    read_calls.iter().all(|c| parsed.contains(c))
}

fn literal_path_parts(arena: &AstArena, idx: usize) -> Vec<String> {
    let n = arena.node(idx);
    if n.kind == "Constant" {
        if let Some(ConstVal::Str(s)) = &n.const_val {
            let trimmed = s.trim_matches(|c| c == '/' || c == '\\');
            if !trimmed.is_empty() {
                return vec![trimmed.to_string()];
            }
        }
        return Vec::new();
    }
    if n.kind == "BinOp" && n.op.as_deref() == Some("Div") {
        let mut parts = n
            .left
            .map(|l| literal_path_parts(arena, l))
            .unwrap_or_default();
        if let Some(r) = n.right {
            parts.extend(literal_path_parts(arena, r));
        }
        return parts;
    }
    if n.kind == "Call" {
        let mut parts = Vec::new();
        for &arg in &n.args {
            parts.extend(literal_path_parts(arena, arg));
        }
        return parts;
    }
    if n.kind == "Attribute" || n.kind == "Subscript" {
        return n
            .value
            .map(|v| literal_path_parts(arena, v))
            .unwrap_or_default();
    }
    let mut parts = Vec::new();
    for &c in &n.children {
        parts.extend(literal_path_parts(arena, c));
    }
    parts
}

fn existing_shipped_path(repo_fs: &mut RepoFs<'_>, raw: &str) -> String {
    let norm = posix_normpath(raw.trim()).replace('\\', "/");
    let candidate = norm.strip_prefix("./").unwrap_or(&norm);
    if SHIPPED_DIRS.iter().any(|p| candidate.starts_with(p))
        && repo_fs.is_file(candidate)
        && !repo_fs.gitignored(candidate)
    {
        candidate.to_string()
    } else {
        String::new()
    }
}

fn path_from_expression(
    arena: &AstArena,
    idx: usize,
    temporary: &HashSet<String>,
    known_path_names: &HashMap<String, String>,
    repo_fs: &mut RepoFs<'_>,
) -> String {
    let n = arena.node(idx);
    if n.kind == "Name" {
        let id = n.id.as_deref().unwrap_or("");
        if temporary.contains(id) {
            return String::new();
        }
        return known_path_names.get(id).cloned().unwrap_or_default();
    }

    for item_idx in arena.walk(idx) {
        let item = arena.node(item_idx);
        if item.kind != "Name" {
            continue;
        }
        let id = item.id.as_deref().unwrap_or("");
        if temporary.contains(id) {
            return String::new();
        }
        if known_path_names.contains_key(id)
            || matches!(id, "Path" | "PurePath" | "os" | "pathlib" | "__file__")
        {
            continue;
        }
        let upper = id.to_uppercase();
        if matches!(
            upper.as_str(),
            "ROOT" | "REPO" | "PROJECT_ROOT" | "BASE_DIR" | "HERE"
        ) || upper.ends_with("_ROOT")
        {
            continue;
        }
        return String::new();
    }

    let parts = literal_path_parts(arena, idx);
    for literal in &parts {
        let resolved = existing_shipped_path(repo_fs, literal);
        if !resolved.is_empty() {
            return resolved;
        }
    }
    for start in 0..parts.len() {
        for end in (start + 2)..=parts.len() {
            let joined = parts[start..end].join("/");
            let resolved = existing_shipped_path(repo_fs, &joined);
            if !resolved.is_empty() {
                return resolved;
            }
        }
    }
    String::new()
}

fn temporary_tree_names(arena: &AstArena, scope_idx: usize) -> HashSet<String> {
    let mut bindings: HashMap<String, Vec<usize>> = HashMap::new();
    for stmt_idx in arena.scope_statements(scope_idx) {
        let stmt = arena.node(stmt_idx);
        if stmt.kind == "Assign" {
            if let Some(val_idx) = stmt.value {
                for &t_idx in &stmt.targets {
                    let t = arena.node(t_idx);
                    if t.kind == "Name" {
                        if let Some(tid) = &t.id {
                            bindings.entry(tid.clone()).or_default().push(val_idx);
                        }
                    }
                }
            }
        } else if stmt.kind == "With" {
            for &item_idx in &stmt.items {
                let item = arena.node(item_idx);
                if let (Some(ce), Some(ov)) = (item.context_expr, item.optional_vars) {
                    if arena.node(ov).kind == "Name" {
                        if let Some(oid) = &arena.node(ov).id {
                            bindings.entry(oid.clone()).or_default().push(ce);
                        }
                    }
                }
            }
        }
    }

    let mut names: HashSet<String> = HashSet::new();
    let mut changed = true;
    while changed {
        changed = false;
        for (name, values) in &bindings {
            if names.contains(name) {
                continue;
            }
            let all_tainted = values.iter().all(|&val_idx| {
                arena.walk(val_idx).into_iter().any(|item_idx| {
                    let item = arena.node(item_idx);
                    item.kind == "Name"
                        && item.id.as_deref().is_some_and(|id| {
                            TEMPORARY_TREE_SOURCES.contains(&id) || names.contains(id)
                        })
                })
            });
            if all_tainted {
                names.insert(name.clone());
                changed = true;
            }
        }
    }
    names
}

fn shipped_source_reads(
    arena: &AstArena,
    tree_idx: usize,
    repo_fs: &mut RepoFs<'_>,
) -> HashMap<(u64, String), (String, String)> {
    let mut out: HashMap<(u64, String), (String, String)> = HashMap::new();
    let mut known_path_names: HashMap<String, String> = HashMap::new();

    let module_temporary = temporary_tree_names(arena, tree_idx);
    for _round in 0..2 {
        for &stmt_idx in &arena.node(tree_idx).body {
            let stmt = arena.node(stmt_idx);
            if stmt.kind != "Assign" || stmt.targets.len() != 1 {
                continue;
            }
            let target = arena.node(stmt.targets[0]);
            if target.kind != "Name" {
                continue;
            }
            let Some(val_idx) = stmt.value else {
                continue;
            };
            let resolved = path_from_expression(
                arena,
                val_idx,
                &module_temporary,
                &known_path_names,
                repo_fs,
            );
            if !resolved.is_empty() {
                if let Some(tid) = &target.id {
                    known_path_names.insert(tid.clone(), resolved);
                }
            }
        }
    }

    let mut source_reader_helpers: HashMap<String, String> = HashMap::new();
    for &fn_idx in &arena.node(tree_idx).body {
        let func = arena.node(fn_idx);
        if !is_func_def(&func.kind) {
            continue;
        }
        let read_calls: Vec<usize> = arena
            .walk(fn_idx)
            .into_iter()
            .filter(|&idx| {
                arena.node(idx).kind == "Call"
                    && matches!(arena.call_name(idx), "open" | "read" | "read_text")
            })
            .collect();
        if read_calls.is_empty() || reads_only_parsed_json(arena, fn_idx, &read_calls) {
            continue;
        }
        let temporary = temporary_tree_names(arena, fn_idx);
        let mut helper_paths: HashSet<String> = HashSet::new();
        for &call_idx in &read_calls {
            let call = arena.node(call_idx);
            let cname = arena.call_name(call_idx);
            let resolved = if cname == "open" && !call.args.is_empty() {
                path_from_expression(arena, call.args[0], &temporary, &known_path_names, repo_fs)
            } else if let Some(fidx) = call.func {
                let f = arena.node(fidx);
                if f.kind == "Attribute" {
                    f.value
                        .map(|vi| {
                            path_from_expression(arena, vi, &temporary, &known_path_names, repo_fs)
                        })
                        .unwrap_or_default()
                } else {
                    String::new()
                }
            } else {
                String::new()
            };
            if !resolved.is_empty() {
                helper_paths.insert(resolved);
            }
        }
        let default_rel = if helper_paths.len() == 1 {
            helper_paths.into_iter().next().unwrap_or_default()
        } else {
            String::new()
        };
        if let Some(fname) = &func.name {
            source_reader_helpers.insert(fname.clone(), default_rel);
        }
    }

    let mut scopes = vec![tree_idx];
    for idx in arena.walk(tree_idx) {
        if is_func_def(&arena.node(idx).kind) {
            scopes.push(idx);
        }
    }

    for scope_idx in scopes {
        let statements = arena.scope_statements(scope_idx);
        let temporary = temporary_tree_names(arena, scope_idx);
        let mut handle_bindings: Vec<(String, i64, i64, String)> = Vec::new();
        for &ctx_idx in &statements {
            let ctx = arena.node(ctx_idx);
            if ctx.kind != "With" {
                continue;
            }
            for &item_idx in &ctx.items {
                let item = arena.node(item_idx);
                let (Some(ce), Some(ov)) = (item.context_expr, item.optional_vars) else {
                    continue;
                };
                let ce_node = arena.node(ce);
                let ov_node = arena.node(ov);
                if ce_node.kind != "Call"
                    || arena.call_name(ce) != "open"
                    || ce_node.args.is_empty()
                    || ov_node.kind != "Name"
                {
                    continue;
                }
                let resolved = path_from_expression(
                    arena,
                    ce_node.args[0],
                    &temporary,
                    &known_path_names,
                    repo_fs,
                );
                if let Some(oid) = &ov_node.id {
                    handle_bindings.push((oid.clone(), ctx.lineno, ctx.end_lineno, resolved));
                }
            }
        }

        let scope_py_id = arena.node(scope_idx).py_id;
        for &n_idx in &statements {
            let n = arena.node(n_idx);
            if n.kind != "Assign" || n.targets.len() != 1 {
                continue;
            }
            let tgt = arena.node(n.targets[0]);
            if tgt.kind != "Name" {
                continue;
            }
            let Some(val_idx) = n.value else {
                continue;
            };
            if parses_json(arena, val_idx) {
                continue;
            }
            let mut rel = String::new();
            for c_idx in arena.walk(val_idx) {
                let c = arena.node(c_idx);
                if c.kind != "Call" {
                    continue;
                }
                let nm = arena.call_name(c_idx);
                if nm == "open" && !c.args.is_empty() {
                    if rel.is_empty() {
                        rel = path_from_expression(
                            arena,
                            c.args[0],
                            &temporary,
                            &known_path_names,
                            repo_fs,
                        );
                    }
                } else if nm == "read" || nm == "read_text" {
                    let receiver = c.func.and_then(|fi| {
                        let f = arena.node(fi);
                        if f.kind == "Attribute" {
                            f.value
                        } else {
                            None
                        }
                    });
                    if let Some(recv_idx) = receiver {
                        let recv = arena.node(recv_idx);
                        if recv.kind == "Name" {
                            let rid = recv.id.as_deref().unwrap_or("");
                            let mut best: Option<(i64, &str)> = None;
                            for b in &handle_bindings {
                                if b.0 == rid
                                    && b.1 <= n.lineno
                                    && n.lineno <= b.2
                                    && best.is_none_or(|(best_line, _)| b.1 > best_line)
                                {
                                    best = Some((b.1, b.3.as_str()));
                                }
                            }
                            if let Some((_, matched_rel)) = best {
                                if rel.is_empty() {
                                    rel = matched_rel.to_string();
                                }
                            }
                        } else if rel.is_empty() {
                            rel = path_from_expression(
                                arena,
                                recv_idx,
                                &temporary,
                                &known_path_names,
                                repo_fs,
                            );
                        }
                    }
                } else if let Some(default_rel) = source_reader_helpers.get(nm) {
                    for &arg_idx in &c.args {
                        if rel.is_empty() {
                            rel = path_from_expression(
                                arena,
                                arg_idx,
                                &temporary,
                                &known_path_names,
                                repo_fs,
                            );
                        }
                    }
                    if rel.is_empty() {
                        rel = default_rel.clone();
                    }
                }
            }
            if rel.is_empty() {
                continue;
            }
            if let Some(text) = repo_fs.repo_text(&rel) {
                if let Some(tid) = &tgt.id {
                    out.insert((scope_py_id, tid.clone()), (text, rel));
                }
            }
        }
    }

    out
}

// ── Created Path Literal IDs (exact structural AST equivalence) ───────────

fn canonical_ast_key(val: &Value, out: &mut String) {
    match val {
        Value::Object(map) => {
            out.push('{');
            let mut first = true;
            for (k, v) in map {
                if matches!(k.as_str(), "i" | "l" | "e" | "u") {
                    continue;
                }
                if !first {
                    out.push(',');
                }
                first = false;
                out.push_str(k);
                out.push(':');
                canonical_ast_key(v, out);
            }
            out.push('}');
        }
        Value::Array(arr) => {
            out.push('[');
            for (idx, item) in arr.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                canonical_ast_key(item, out);
            }
            out.push(']');
        }
        other => {
            out.push_str(&other.to_string());
        }
    }
}

fn ast_key_string(val: &Value) -> String {
    let mut s = String::new();
    canonical_ast_key(val, &mut s);
    s
}

fn is_scope_type(kind: &str) -> bool {
    matches!(
        kind,
        "Module" | "ClassDef" | "FunctionDef" | "AsyncFunctionDef"
    )
}

fn value_children(val: &Value) -> Vec<&Value> {
    let mut out = Vec::new();
    let Some(obj) = val.as_object() else {
        return out;
    };
    for (k, v) in obj {
        if matches!(
            k.as_str(),
            "t" | "i" | "l" | "e" | "u" | "vt" | "v" | "id" | "st" | "op" | "ops"
        ) {
            continue;
        }
        if let Some(co) = v.as_object() {
            if co.contains_key("t") {
                out.push(v);
            }
        } else if let Some(arr) = v.as_array() {
            for elem in arr {
                if elem.as_object().is_some_and(|o| o.contains_key("t")) {
                    out.push(elem);
                }
            }
        }
    }
    out
}

fn value_walk(root: &Value) -> Vec<&Value> {
    let mut out = Vec::new();
    let mut todo = VecDeque::new();
    todo.push_back(root);
    while let Some(v) = todo.pop_front() {
        out.push(v);
        for c in value_children(v) {
            todo.push_back(c);
        }
    }
    out
}

fn local_value_nodes<'a>(node: &'a Value, out: &mut Vec<&'a Value>) {
    out.push(node);
    for child in value_children(node) {
        let ck = child.get("t").and_then(Value::as_str).unwrap_or("");
        if !is_scope_type(ck) {
            local_value_nodes(child, out);
        }
    }
}

fn created_path_literal_ids(tree: &Value) -> HashSet<u64> {
    let mut result: HashSet<u64> = HashSet::new();
    for scope in value_walk(tree) {
        let sk = scope.get("t").and_then(Value::as_str).unwrap_or("");
        if !is_scope_type(sk) {
            continue;
        }
        let mut nodes: Vec<&Value> = Vec::new();
        local_value_nodes(scope, &mut nodes);
        let mut created: HashMap<String, i64> = HashMap::new();
        for &node in &nodes {
            if node.get("t").and_then(Value::as_str) != Some("Call") {
                continue;
            }
            let Some(func) = node.get("func") else {
                continue;
            };
            if func.get("t").and_then(Value::as_str) != Some("Attribute") {
                continue;
            }
            if !matches!(
                func.get("attr").and_then(Value::as_str),
                Some("write_text" | "write_bytes" | "touch")
            ) {
                continue;
            }
            let Some(fval) = func.get("value") else {
                continue;
            };
            if !matches!(
                fval.get("t").and_then(Value::as_str),
                Some("BinOp" | "Call")
            ) {
                continue;
            }
            let lineno = node.get("l").and_then(Value::as_i64).unwrap_or(0);
            let key = ast_key_string(fval);
            created
                .entry(key)
                .and_modify(|m| *m = (*m).min(lineno))
                .or_insert(lineno);
        }
        if created.is_empty() {
            continue;
        }
        for &node in &nodes {
            if !matches!(
                node.get("t").and_then(Value::as_str),
                Some("BinOp" | "Call")
            ) {
                continue;
            }
            let key = ast_key_string(node);
            if let Some(&first_write) = created.get(&key) {
                let lineno = node.get("l").and_then(Value::as_i64).unwrap_or(0);
                if lineno >= first_write {
                    for item in value_walk(node) {
                        if item.get("t").and_then(Value::as_str) == Some("Constant") {
                            if let Some(pid) = item.get("i").and_then(Value::as_u64) {
                                result.insert(pid);
                            }
                        }
                    }
                }
            }
        }
    }
    result
}

fn innermost_def_scopes(arena: &AstArena, tree_idx: usize) -> HashMap<usize, u64> {
    let mut scopes: HashMap<usize, u64> = HashMap::new();
    let mut pending: Vec<(usize, u64)> = vec![(tree_idx, arena.node(tree_idx).py_id)];
    while let Some((idx, mut scope_id)) = pending.pop() {
        let n = arena.node(idx);
        if is_func_def(&n.kind) {
            scope_id = n.py_id;
        }
        scopes.insert(idx, scope_id);
        for &c in &n.children {
            pending.push((c, scope_id));
        }
    }
    scopes
}

// ── File Analysis ─────────────────────────────────────────────────────────

fn op_analyze_file(payload: &Value) -> RpcResult<Value> {
    let repo = payload
        .get("repo")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("analyze_file requires 'repo'"))?;
    let rel = payload
        .get("rel")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("analyze_file requires 'rel'"))?;
    let src = payload
        .get("src")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("analyze_file requires 'src'"))?;
    let tree_val = payload
        .get("tree")
        .ok_or_else(|| RpcError::value_error("analyze_file requires 'tree'"))?;

    let loc = src.bytes().filter(|&b| b == b'\n').count() + 1;
    let module_mentions: BTreeSet<String> = module_mentions_re()
        .captures_iter(src)
        .filter_map(|c| c.get(1).map(|m| m.as_str().to_string()))
        .collect();
    let path_mentions: BTreeSet<String> = path_mentions_re()
        .captures_iter(src)
        .filter_map(|c| c.get(1).map(|m| m.as_str().to_string()))
        .collect();

    let (arena, tree_idx) = AstArena::from_value(tree_val)?;
    let nodes = arena.walk(tree_idx);

    let mut findings: Vec<(String, i64, String)> = Vec::new();
    let mut test_names: BTreeSet<String> = BTreeSet::new();
    let mut imports: BTreeSet<String> = BTreeSet::new();
    let mut n_tests: usize = 0;

    // prose_ids (docstrings)
    let mut prose_ids: HashSet<u64> = HashSet::new();
    for &owner_idx in &nodes {
        let owner = arena.node(owner_idx);
        if !is_scope_type(&owner.kind) || owner.body.is_empty() {
            continue;
        }
        let first = arena.node(owner.body[0]);
        if first.kind == "Expr" {
            if let Some(val_idx) = first.value {
                let val = arena.node(val_idx);
                if val.kind == "Constant" && matches!(val.const_val, Some(ConstVal::Str(_))) {
                    prose_ids.insert(val.py_id);
                }
            }
        }
    }

    // negative_path_ids
    let mut negative_path_ids: HashSet<u64> = HashSet::new();
    for &idx in &nodes {
        let assertion = arena.node(idx);
        if assertion.kind != "Assert" {
            continue;
        }
        let Some(test_idx) = assertion.test else {
            continue;
        };
        let test = arena.node(test_idx);
        let mut neg_parts: Vec<usize> = Vec::new();
        if test.kind == "UnaryOp" && test.op.as_deref() == Some("Not") {
            if let Some(op_idx) = test.operand {
                neg_parts.push(op_idx);
            }
        }
        if test.kind == "Compare"
            && test
                .ops
                .iter()
                .any(|op| matches!(op.as_str(), "NotIn" | "NotEq" | "IsNot"))
        {
            neg_parts.push(test_idx);
        }
        for part_idx in neg_parts {
            for item_idx in arena.walk(part_idx) {
                let item = arena.node(item_idx);
                if item.kind == "Constant" && matches!(item.const_val, Some(ConstVal::Str(_))) {
                    negative_path_ids.insert(item.py_id);
                }
            }
        }
    }

    // synthetic_paths
    let mut synthetic_paths: HashSet<String> = HashSet::new();
    for &stmt_idx in &arena.node(tree_idx).body {
        let stmt = arena.node(stmt_idx);
        if stmt.kind != "Assign" && stmt.kind != "AnnAssign" {
            continue;
        }
        let is_target = if stmt.kind == "Assign" {
            stmt.targets.iter().any(|&t| {
                let tn = arena.node(t);
                tn.kind == "Name" && tn.id.as_deref() == Some("_AUDIT_SYNTHETIC_REPO_PATHS")
            })
        } else {
            stmt.target.is_some_and(|t| {
                let tn = arena.node(t);
                tn.kind == "Name" && tn.id.as_deref() == Some("_AUDIT_SYNTHETIC_REPO_PATHS")
            })
        };
        if !is_target {
            continue;
        }
        if let Some(val_idx) = stmt.value {
            for item_idx in arena.walk(val_idx) {
                let item = arena.node(item_idx);
                if item.kind == "Constant" {
                    if let Some(ConstVal::Str(s)) = &item.const_val {
                        synthetic_paths.insert(s.trim().to_string());
                    }
                }
            }
        }
    }

    // or_branch
    let mut or_branch: HashSet<usize> = HashSet::new();
    for &idx in &nodes {
        let n = arena.node(idx);
        if n.kind == "BoolOp" && n.op.as_deref() == Some("Or") {
            for &v in &n.values {
                or_branch.insert(v);
            }
        }
    }

    let created_path_ids = created_path_literal_ids(tree_val);
    let p_re = path_re();
    let n_re = neuter_var_re();

    let mut mentioned_paths: BTreeSet<String> = BTreeSet::new();
    let mut needles: Vec<(String, i64, String, usize)> = Vec::new();

    for &idx in &nodes {
        let n = arena.node(idx);
        if n.kind == "Constant"
            && !prose_ids.contains(&n.py_id)
            && !negative_path_ids.contains(&n.py_id)
            && !created_path_ids.contains(&n.py_id)
        {
            if let Some(ConstVal::Str(s)) = &n.const_val {
                let v = s.trim();
                if p_re.is_match(v) {
                    mentioned_paths.insert(v.to_string());
                }
            }
        }
        if n.kind == "Compare" && n.ops.len() == 1 && n.ops[0] == "In" && !or_branch.contains(&idx)
        {
            if let (Some(left_idx), Some(&hay_idx)) = (n.left, n.comparators.first()) {
                let left = arena.node(left_idx);
                if left.kind == "Constant" {
                    if let Some(ConstVal::Str(s)) = &left.const_val {
                        if s.chars().count() >= 12
                            && s.chars().any(|c| matches!(c, '(' | '_' | '.' | '[' | '='))
                        {
                            let hay = arena.node(hay_idx);
                            if hay.kind == "Name" {
                                if let Some(hid) = &hay.id {
                                    if !n_re.is_match(hid) {
                                        needles.push((s.clone(), n.lineno, hid.clone(), idx));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        if n.kind == "Import" || n.kind == "ImportFrom" {
            let mod_name = n.module.as_deref().unwrap_or("");
            for &a_idx in &n.names {
                let aname = arena.node(a_idx).name.as_deref().unwrap_or("");
                if !mod_name.is_empty() {
                    imports.insert(mod_name.to_string());
                } else if !aname.is_empty() {
                    imports.insert(aname.to_string());
                }
            }
            if !mod_name.is_empty() {
                imports.insert(mod_name.to_string());
            }
        }
    }

    mentioned_paths.retain(|p| !synthetic_paths.contains(p));

    // Runtime adapter & native orchestration virtual paths
    let has_runtime_adapter = nodes.iter().any(|&idx| {
        let n = arena.node(idx);
        if n.kind != "ImportFrom" {
            return false;
        }
        let m = n.module.as_deref().unwrap_or("");
        m.strip_prefix("tests.").unwrap_or(m) == "_runtime_sections"
    });
    if has_runtime_adapter {
        let runtime_path = Path::new(repo)
            .join("frontend")
            .join("src")
            .join("runtime")
            .join("app-runtime.js");
        let runtime_source = fs::read_to_string(runtime_path).unwrap_or_default();
        for cap in migrated_source_re().captures_iter(&runtime_source) {
            if let Some(m) = cap.get(1) {
                mentioned_paths.remove(&format!("static/js/{}", m.as_str()));
            }
        }

        let orchestration_dir = Path::new(repo)
            .join("frontend")
            .join("src")
            .join("features")
            .join("orchestration");
        let mut native_virtual_paths: HashSet<String> = HashSet::new();
        for mentioned in &mentioned_paths {
            if let Some(rest) = mentioned
                .strip_prefix("static/js/")
                .and_then(|s| s.strip_suffix(".js"))
            {
                let stem = rest.strip_prefix("orchestration-").unwrap_or(rest);
                if orchestration_dir.join(format!("{stem}.ts")).is_file() {
                    native_virtual_paths.insert(mentioned.clone());
                }
            }
        }
        for &idx in &nodes {
            let n = arena.node(idx);
            if n.kind == "Call" && arena.call_name(idx) == "native_module_graph" {
                for item_idx in arena.walk(idx) {
                    let item = arena.node(item_idx);
                    if item.kind == "Constant" {
                        if let Some(ConstVal::Str(s)) = &item.const_val {
                            if s.ends_with(".js") && !s.contains('/') {
                                native_virtual_paths.insert(format!("static/js/{s}"));
                            }
                        }
                    }
                }
            }
        }
        mentioned_paths.retain(|p| !native_virtual_paths.contains(p));
    }

    let mut repo_fs = RepoFs::new(repo);

    // F: dead path anchors
    for p in &mentioned_paths {
        if !repo_fs.exists(p) && !repo_fs.gitignored(p) {
            findings.push(("F".to_string(), 0, format!("references missing path {p}")));
        }
    }

    // Provenance + G: implementation-face
    let src_vars = shipped_source_reads(&arena, tree_idx, &mut repo_fs);
    let impl_paths: BTreeSet<String> = src_vars.values().map(|(_, r)| r.clone()).collect();
    for shipped_path in impl_paths {
        findings.push((
            "G".to_string(),
            0,
            format!("source-text read of {shipped_path}"),
        ));
    }

    // E: drifted anchor
    if !needles.is_empty() && !src_vars.is_empty() {
        let scope_of = innermost_def_scopes(&arena, tree_idx);
        let root_py_id = arena.node(tree_idx).py_id;
        for (needle, line, hay_name, node_idx) in needles {
            let sid = scope_of.get(&node_idx).copied().unwrap_or(root_py_id);
            let entry = src_vars
                .get(&(sid, hay_name.clone()))
                .or_else(|| src_vars.get(&(root_py_id, hay_name.clone())));
            if let Some((text, from_rel)) = entry {
                if !text.contains(&needle) {
                    let trunc: String = needle.chars().take(70).collect();
                    findings.push((
                        "E".to_string(),
                        line,
                        format!(
                            "anchor absent from {from_rel} (read into {}): {}",
                            py_repr(&hay_name),
                            py_repr(&trunc)
                        ),
                    ));
                }
            }
        }
    }

    // Resolve shared helpers and imported test modules
    let shared_arc: Option<Arc<SharedHelpersStore>> =
        if let Some(key) = payload.get("shared_helpers_key").and_then(Value::as_str) {
            shared_helpers_cache()
                .lock()
                .expect("shared helpers lock")
                .get(key)
                .cloned()
        } else if let Some(inline_obj) = payload
            .get("shared_helpers_inline")
            .and_then(Value::as_object)
        {
            if inline_obj.is_empty() {
                None
            } else {
                let mut entries = HashMap::new();
                for (hname, hval) in inline_obj {
                    let (h_arena, h_root) = AstArena::from_value(hval)?;
                    entries.insert(hname.clone(), (h_arena, h_root));
                }
                Some(Arc::new(SharedHelpersStore { entries }))
            }
        } else {
            None
        };

    let mut imported_modules: HashMap<String, Arc<ParsedModule>> = HashMap::new();
    if let Some(keys_obj) = payload
        .get("imported_module_keys")
        .and_then(Value::as_object)
    {
        let cache = test_module_cache().lock().expect("test module cache lock");
        for (mod_rel, key_val) in keys_obj {
            if let Some(k) = key_val.as_str() {
                if let Some(pm) = cache.get(k) {
                    imported_modules.insert(mod_rel.clone(), Arc::clone(pm));
                }
            }
        }
    }
    if let Some(inline_mods) = payload
        .get("imported_modules_inline")
        .and_then(Value::as_object)
    {
        for (mod_rel, mod_tree) in inline_mods {
            let (m_arena, m_root) = AstArena::from_value(mod_tree)?;
            imported_modules.insert(
                mod_rel.clone(),
                Arc::new(ParsedModule {
                    arena: m_arena,
                    root: m_root,
                }),
            );
        }
    }

    let closure_ctx = ClosureCtx {
        shared: shared_arc.as_deref(),
        imported_modules: &imported_modules,
    };

    let mut local_funcs: HashMap<String, CalleeRef> = HashMap::new();
    for &idx in &nodes {
        let n = arena.node(idx);
        if is_func_def(&n.kind) {
            if let Some(name) = &n.name {
                local_funcs.insert(name.clone(), CalleeRef::LocalFn(idx));
            }
        }
    }

    let mut helper_funcs: HashMap<String, CalleeRef> = HashMap::new();
    if let Some(sh) = closure_ctx.shared {
        for name in sh.entries.keys() {
            helper_funcs.insert(name.clone(), CalleeRef::SharedHelper(name.clone()));
        }
    }
    helper_funcs.extend(imported_test_helper_defs(&closure_ctx, &arena, tree_idx));

    for &idx in &nodes {
        let n = arena.node(idx);
        if n.kind == "Assert" {
            let why = vacuous_assert(&arena, idx);
            if !why.is_empty() {
                findings.push(("B".to_string(), n.lineno, why));
            }
        }
        if !is_test_func_node(n) {
            continue;
        }
        n_tests += 1;
        let fname = n.name.as_deref().unwrap_or("");
        test_names.insert(fname.to_string());
        if skip_only(&arena, idx) {
            findings.push((
                "A1".to_string(),
                n.lineno,
                format!("{fname}() can only skip — never fails"),
            ));
        } else if !closure_asserts(
            &closure_ctx,
            &CalleeRef::LocalFn(idx),
            &arena,
            idx,
            true,
            &local_funcs,
            &helper_funcs,
            2,
            &arena,
            tree_idx,
        ) {
            findings.push((
                "A".to_string(),
                n.lineno,
                format!("{fname}() has no assertion (incl. helpers)"),
            ));
        }
        let laun = laundered(&arena, idx);
        if !laun.is_empty() {
            findings.push(("A2".to_string(), n.lineno, format!("{fname}(): {laun}")));
        }
        let sw = swallows(&arena, idx);
        if !sw.is_empty() {
            findings.push(("C".to_string(), n.lineno, format!("{fname}(): {sw}")));
        }
        for &d_idx in &n.decorator_list {
            let why = unconditional_skip(&arena, d_idx);
            if !why.is_empty() {
                findings.push(("D".to_string(), n.lineno, format!("{fname}(): {why}")));
            }
        }
    }

    // module-level pytestmark skip
    for &stmt_idx in &arena.node(tree_idx).body {
        let stmt = arena.node(stmt_idx);
        if stmt.kind == "Assign" {
            if let Some(&t0) = stmt.targets.first() {
                let tn = arena.node(t0);
                if tn.kind == "Name" && tn.id.as_deref() == Some("pytestmark") {
                    for c_idx in arena.walk(stmt_idx) {
                        if arena.node(c_idx).kind == "Call" {
                            let why = unconditional_skip(&arena, c_idx);
                            if !why.is_empty() {
                                findings.push((
                                    "D".to_string(),
                                    stmt.lineno,
                                    format!("module-level {why}"),
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    let json_findings: Vec<Value> = findings
        .into_iter()
        .map(|(cat, line, detail)| json!([cat, line, detail]))
        .collect();

    Ok(json!({
        "rel": rel,
        "loc": loc,
        "n_tests": n_tests,
        "findings": json_findings,
        "test_names": test_names.into_iter().collect::<Vec<_>>(),
        "imports": imports.into_iter().collect::<Vec<_>>(),
        "module_mentions": module_mentions.into_iter().collect::<Vec<_>>(),
        "path_mentions": path_mentions.into_iter().collect::<Vec<_>>(),
    }))
}

// ── Cross-file Analysis & Reporting ───────────────────────────────────────

fn op_duplicate_names(payload: &Value) -> RpcResult<Value> {
    let reports = payload
        .get("reports")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("duplicate_names requires 'reports'"))?;
    let mut by_name: HashMap<String, Vec<String>> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for r in reports {
        let rel = r.get("rel").and_then(Value::as_str).unwrap_or("");
        if let Some(names) = r.get("test_names").and_then(Value::as_array) {
            for nv in names {
                if let Some(n) = nv.as_str() {
                    if !by_name.contains_key(n) {
                        order.push(n.to_string());
                    }
                    by_name
                        .entry(n.to_string())
                        .or_default()
                        .push(rel.to_string());
                }
            }
        }
    }
    let mut out: Vec<(String, Vec<String>, usize)> = Vec::new();
    for (idx, name) in order.into_iter().enumerate() {
        if let Some(mut files) = by_name.remove(&name) {
            if files.len() >= 3 {
                files.sort();
                out.push((name, files, idx));
            }
        }
    }
    out.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.2.cmp(&b.2)));
    Ok(json!(out
        .into_iter()
        .map(|(n, fs, _)| json!([n, fs]))
        .collect::<Vec<_>>()))
}

fn op_coverage_gaps_candidates(payload: &Value) -> RpcResult<Value> {
    let reports = payload
        .get("reports")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("coverage_gaps_candidates requires 'reports'"))?;
    let shipped = payload
        .get("shipped_files")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            RpcError::value_error("coverage_gaps_candidates requires 'shipped_files'")
        })?;

    let mut known_prefixes: HashSet<String> = HashSet::new();
    let mut blob_paths: HashSet<String> = HashSet::new();
    for r in reports {
        for field in ["imports", "module_mentions"] {
            if let Some(arr) = r.get(field).and_then(Value::as_array) {
                for item in arr {
                    if let Some(name) = item.as_str() {
                        let parts: Vec<&str> = name.split('.').collect();
                        for end in 1..=parts.len() {
                            known_prefixes.insert(parts[..end].join("."));
                        }
                    }
                }
            }
        }
        if let Some(arr) = r.get("path_mentions").and_then(Value::as_array) {
            for item in arr {
                if let Some(p) = item.as_str() {
                    blob_paths.insert(p.to_string());
                }
            }
        }
    }

    let mut seen: HashSet<String> = HashSet::new();
    let mut candidates: Vec<String> = Vec::new();
    for item in shipped {
        let Some(rel) = item.as_str() else {
            continue;
        };
        if rel.ends_with("__init__.py") || blob_paths.contains(rel) {
            continue;
        }
        let stem = rel.strip_suffix(".py").unwrap_or(rel);
        let mod_name = stem.replace('/', ".");
        if known_prefixes.contains(&mod_name) {
            continue;
        }
        if seen.insert(rel.to_string()) {
            candidates.push(rel.to_string());
        }
    }
    Ok(json!(candidates))
}

fn op_coverage_gaps_finalize(payload: &Value) -> RpcResult<Value> {
    let repo = payload
        .get("repo")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("coverage_gaps_finalize requires 'repo'"))?;
    let candidates = payload
        .get("candidates")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("coverage_gaps_finalize requires 'candidates'"))?;
    let repo_path = Path::new(repo);

    let mut gaps: Vec<(String, usize, &'static str)> = Vec::new();
    for item in candidates {
        let Some(rel) = item.as_str() else {
            continue;
        };
        let loc = fs::read_to_string(repo_path.join(rel)).map_or(0, |s| s.lines().count());
        let risk = if HIGH_RISK_PREFIXES.iter().any(|p| rel.starts_with(p)) {
            "high"
        } else {
            "low"
        };
        gaps.push((rel.to_string(), loc, risk));
    }
    gaps.sort_by(|a, b| {
        (a.2 != "high")
            .cmp(&(b.2 != "high"))
            .then_with(|| b.1.cmp(&a.1))
    });
    Ok(json!(gaps
        .into_iter()
        .map(|(path, loc, risk)| json!({"path": path, "loc": loc, "risk": risk}))
        .collect::<Vec<_>>()))
}

fn format_commas(n: usize) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, &b) in bytes.iter().enumerate() {
        if idx > 0 && (bytes.len() - idx) % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}

fn op_build_report_and_check(payload: &Value) -> RpcResult<Value> {
    let files_count = payload
        .get("files_count")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let reports = payload
        .get("reports")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("build_report_and_check requires 'reports'"))?;
    let dups = payload
        .get("dups")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let gaps = payload
        .get("gaps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let category = payload.get("category").and_then(Value::as_str);
    let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(25) as usize;
    let baseline_path = payload
        .get("baseline_path")
        .and_then(Value::as_str)
        .unwrap_or("");
    let write_baseline = payload
        .get("write_baseline")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let check = payload
        .get("check")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut per_cat: BTreeMap<String, Vec<(String, i64, String)>> = BTreeMap::new();
    let mut total_tests: usize = 0;
    let mut total_loc: usize = 0;

    for r in reports {
        let rel = r.get("rel").and_then(Value::as_str).unwrap_or("");
        total_tests += r.get("n_tests").and_then(Value::as_u64).unwrap_or(0) as usize;
        total_loc += r.get("loc").and_then(Value::as_u64).unwrap_or(0) as usize;
        if let Some(fs_arr) = r.get("findings").and_then(Value::as_array) {
            for f in fs_arr {
                if let Some(t) = f.as_array() {
                    if t.len() >= 3 {
                        let cat = t[0].as_str().unwrap_or("").to_string();
                        let line = t[1].as_i64().unwrap_or(0);
                        let detail = t[2].as_str().unwrap_or("").to_string();
                        *counts.entry(cat.clone()).or_insert(0) += 1;
                        per_cat
                            .entry(cat)
                            .or_default()
                            .push((rel.to_string(), line, detail));
                    }
                }
            }
        }
    }

    if let Some(cat_filter) = category {
        let mut items = per_cat.get(cat_filter).cloned().unwrap_or_default();
        items.sort();
        let lines: Vec<String> = items
            .into_iter()
            .map(|(rel, line, detail)| format!("{rel}:{line}: {detail}"))
            .collect();
        return Ok(json!({
            "lines": lines,
            "check_lines": [],
            "exit_code": 0,
            "census": Value::Null,
            "baseline": Value::Null,
        }));
    }

    let mut lines: Vec<String> = Vec::new();
    let bar = "═".repeat(72);
    lines.push(bar.clone());
    lines.push(format!(
        "  TEST CENSUS — {files_count} files · {total_tests} test fns · {} LOC",
        format_commas(total_loc)
    ));
    lines.push(bar);

    for &cat in REPORT_ORDER {
        let n = counts.get(cat).copied().unwrap_or(0);
        let mut items = per_cat.get(cat).cloned().unwrap_or_default();
        let files_hit_count = items
            .iter()
            .map(|(r, _, _)| r.as_str())
            .collect::<HashSet<_>>()
            .len();
        let flag = if n == 0 {
            "  "
        } else if BLOCKING.contains(&cat) {
            "!!"
        } else {
            " ·"
        };
        lines.push(format!(
            "{flag} [{cat}] {:<48} {n:>5} findings / {files_hit_count:>4} files",
            cat_label(cat),
        ));
        if n > 0 {
            items.sort();
            for (rel, line, detail) in items.iter().take(limit) {
                let trunc: String = detail.chars().take(100).collect();
                lines.push(format!("       {rel}:{line}: {trunc}"));
            }
            if n > limit {
                lines.push(format!("       … {} more (--category {cat})", n - limit));
            }
        }
    }

    lines.push(format!(
        "\n[H] test-function names defined in >=3 files: {}",
        dups.len()
    ));
    for dup in dups.iter().take(10) {
        if let Some(arr) = dup.as_array() {
            let name = arr.first().and_then(Value::as_str).unwrap_or("");
            let len = arr.get(1).and_then(Value::as_array).map_or(0, Vec::len);
            lines.push(format!("       {name} — {len} files"));
        }
    }

    let hi_count = gaps
        .iter()
        .filter(|g| g.get("risk").and_then(Value::as_str) == Some("high"))
        .count();
    let gap_loc: usize = gaps
        .iter()
        .map(|g| g.get("loc").and_then(Value::as_u64).unwrap_or(0) as usize)
        .sum();
    lines.push(format!(
        "\n[I] shipped modules NO test names: {} ({} LOC) — {hi_count} on the critical path",
        gaps.len(),
        format_commas(gap_loc)
    ));
    for g in gaps.iter().take(30) {
        let risk = g.get("risk").and_then(Value::as_str).unwrap_or("low");
        let gloc = g.get("loc").and_then(Value::as_u64).unwrap_or(0);
        let gpath = g.get("path").and_then(Value::as_str).unwrap_or("");
        lines.push(format!("       [{risk:>4}] {gloc:>5}L  {gpath}"));
    }

    let mut counts_map = Map::new();
    for (k, v) in &counts {
        counts_map.insert(k.clone(), json!(v));
    }
    let mut findings_map = Map::new();
    for (k, v) in &per_cat {
        let arr: Vec<Value> = v
            .iter()
            .map(|(rel, line, detail)| json!([rel, line, detail]))
            .collect();
        findings_map.insert(k.clone(), Value::Array(arr));
    }
    let dups_top: Vec<Value> = dups.into_iter().take(100).collect();
    let census = json!({
        "files": files_count,
        "tests": total_tests,
        "loc": total_loc,
        "counts": Value::Object(counts_map),
        "findings": Value::Object(findings_map),
        "duplicate_names": dups_top,
        "coverage_gaps": gaps,
    });

    let mut g_keys: Vec<String> = per_cat
        .get("G")
        .map(|items| {
            items
                .iter()
                .map(|(rel, _, detail)| format!("{rel}:{detail}"))
                .collect()
        })
        .unwrap_or_default();
    g_keys.sort();
    let g_digest = sha256_hex(&g_keys.join("\n"));

    let mut baseline_counts = Map::new();
    for &c in BLOCKING {
        baseline_counts.insert(c.to_string(), json!(counts.get(c).copied().unwrap_or(0)));
    }
    let baseline_doc = json!({
        "counts": Value::Object(baseline_counts),
        "finding_digests": {"G": g_digest},
    });

    if write_baseline {
        return Ok(json!({
            "lines": lines,
            "check_lines": [],
            "exit_code": 0,
            "census": census,
            "baseline": baseline_doc,
        }));
    }

    let mut check_lines: Vec<String> = Vec::new();
    let mut exit_code = 0;
    if check {
        match fs::read_to_string(baseline_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        {
            None => {
                check_lines.push("\nno baseline — run --write-baseline first".to_string());
                exit_code = 1;
            }
            Some(base_doc) => {
                let base_counts = base_doc.get("counts").and_then(Value::as_object);
                let mut grew: Vec<(&str, usize, usize)> = Vec::new();
                for &c in BLOCKING {
                    let b = base_counts
                        .and_then(|m| m.get(c))
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as usize;
                    let n = counts.get(c).copied().unwrap_or(0);
                    if n > b {
                        grew.push((c, b, n));
                    }
                }
                let base_g = base_doc
                    .get("finding_digests")
                    .and_then(|d| d.get("G"))
                    .and_then(Value::as_str);
                let g_changed = base_g != Some(g_digest.as_str());
                if !grew.is_empty() || g_changed {
                    check_lines.push("\nRATCHET BROKEN — these categories grew:".to_string());
                    for (c, b, n) in grew {
                        check_lines.push(format!("  [{c}] {}: {b} → {n}", cat_label(c)));
                    }
                    if g_changed {
                        check_lines.push(
                            "  [G] source-text read identity set changed; inspect --category G and regenerate only after debt shrank"
                                .to_string(),
                        );
                    }
                    exit_code = 1;
                } else {
                    check_lines.push("\nratchet OK".to_string());
                }
            }
        }
    }

    Ok(json!({
        "lines": lines,
        "check_lines": check_lines,
        "exit_code": exit_code,
        "census": census,
        "baseline": Value::Null,
    }))
}

// ── RPC Dispatcher ────────────────────────────────────────────────────────

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "store_shared_helpers" => {
            let key = payload
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("store_shared_helpers requires 'key'"))?;
            let helpers = payload
                .get("helpers")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::value_error("store_shared_helpers requires 'helpers'"))?;
            let mut entries = HashMap::with_capacity(helpers.len());
            for (name, node_val) in helpers {
                let (arena, root) = AstArena::from_value(node_val)?;
                entries.insert(name.clone(), (arena, root));
            }
            let count = entries.len();
            shared_helpers_cache()
                .lock()
                .expect("shared helpers lock")
                .insert(key.to_string(), Arc::new(SharedHelpersStore { entries }));
            Ok(json!({"stored": count}))
        }
        "store_test_module" => {
            let key = payload
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("store_test_module requires 'key'"))?;
            let tree_val = payload
                .get("tree")
                .ok_or_else(|| RpcError::value_error("store_test_module requires 'tree'"))?;
            let (arena, root) = AstArena::from_value(tree_val)?;
            test_module_cache()
                .lock()
                .expect("test module lock")
                .insert(key.to_string(), Arc::new(ParsedModule { arena, root }));
            Ok(json!({"stored": true}))
        }
        "is_test_func" => {
            let node_val = payload
                .get("node")
                .ok_or_else(|| RpcError::value_error("is_test_func requires 'node'"))?;
            let (arena, idx) = AstArena::from_value(node_val)?;
            Ok(Value::Bool(is_test_func_node(arena.node(idx))))
        }
        "body_asserts" => {
            let node_val = payload
                .get("node")
                .ok_or_else(|| RpcError::value_error("body_asserts requires 'node'"))?;
            let (arena, idx) = AstArena::from_value(node_val)?;
            Ok(Value::Bool(body_asserts(&arena, idx)))
        }
        "swallows" => {
            let node_val = payload
                .get("node")
                .ok_or_else(|| RpcError::value_error("swallows requires 'node'"))?;
            let (arena, idx) = AstArena::from_value(node_val)?;
            Ok(Value::String(swallows(&arena, idx).to_string()))
        }
        "shipped_source_reads" => {
            let repo = payload
                .get("repo")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::value_error("shipped_source_reads requires 'repo'"))?;
            let tree_val = payload
                .get("tree")
                .ok_or_else(|| RpcError::value_error("shipped_source_reads requires 'tree'"))?;
            let (arena, tree_idx) = AstArena::from_value(tree_val)?;
            let mut repo_fs = RepoFs::new(repo);
            let reads = shipped_source_reads(&arena, tree_idx, &mut repo_fs);
            let rows: Vec<Value> = reads
                .into_iter()
                .map(|((scope_id, var), (text, rel))| json!([scope_id, var, text, rel]))
                .collect();
            Ok(Value::Array(rows))
        }
        "analyze_file" => op_analyze_file(payload),
        "is_pure_facade" => {
            let kinds = payload
                .get("body_kinds")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::value_error("is_pure_facade requires 'body_kinds'"))?;
            let pure = kinds.iter().all(|k| {
                matches!(
                    k.as_str(),
                    Some("Import" | "ImportFrom" | "Expr" | "Assign" | "AnnAssign" | "If")
                )
            });
            Ok(Value::Bool(pure))
        }
        "duplicate_names" => op_duplicate_names(payload),
        "coverage_gaps_candidates" => op_coverage_gaps_candidates(payload),
        "coverage_gaps_finalize" => op_coverage_gaps_finalize(payload),
        "build_report_and_check" => op_build_report_and_check(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown scripts.audit_tests op: {op}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posix_normpath_matches_python() {
        assert_eq!(posix_normpath(""), ".");
        assert_eq!(posix_normpath("./lib//a/../b.py"), "lib/b.py");
        assert_eq!(posix_normpath("/a/b/.."), "/a");
        assert_eq!(posix_normpath("../lib/x.py"), "../lib/x.py");
    }

    #[test]
    fn is_test_func_follows_pytest_rule() {
        let yes = dispatch(
            "is_test_func",
            &json!({"node": {"t": "FunctionDef", "i": 1, "name": "test_ok"}}),
        )
        .expect("yes");
        let no = dispatch(
            "is_test_func",
            &json!({"node": {"t": "FunctionDef", "i": 2, "name": "testnot_ok"}}),
        )
        .expect("no");
        assert_eq!(yes, json!(true));
        assert_eq!(no, json!(false));
    }

    #[test]
    fn body_asserts_checks_subprocess_check_true_only() {
        let make_fn = |check_val: Value| {
            json!({
                "node": {
                    "t": "FunctionDef", "i": 1, "name": "test_child",
                    "body": [{
                        "t": "Expr", "i": 2,
                        "value": {
                            "t": "Call", "i": 3,
                            "func": {
                                "t": "Attribute", "i": 4, "attr": "run",
                                "value": {"t": "Name", "i": 5, "id": "subprocess"}
                            },
                            "args": [],
                            "keywords": [{
                                "t": "keyword", "i": 6, "arg": "check",
                                "value": {"t": "Constant", "i": 7, "vt": "b", "v": check_val}
                            }]
                        }
                    }]
                }
            })
        };
        assert_eq!(
            dispatch("body_asserts", &make_fn(json!(true))).unwrap(),
            json!(true)
        );
        assert_eq!(
            dispatch("body_asserts", &make_fn(json!(false))).unwrap(),
            json!(false)
        );
    }

    #[test]
    fn swallows_distinguishes_observed_vs_unobserved_collector() {
        let make_fn = |observed: bool| {
            let mut body = vec![json!({
                "t": "Try", "i": 10,
                "body": [{"t": "Assert", "i": 11, "u": "subject()", "test": {"t": "Name", "i": 12, "id": "ok"}}],
                "handlers": [{
                    "t": "ExceptHandler", "i": 13,
                    "body": [{
                        "t": "Expr", "i": 14,
                        "value": {
                            "t": "Call", "i": 15, "u": "errors",
                            "func": {
                                "t": "Attribute", "i": 16, "attr": "append",
                                "value": {"t": "Name", "i": 17, "id": "errors"}
                            },
                            "args": [{"t": "Name", "i": 18, "id": "error"}]
                        }
                    }]
                }]
            })];
            if observed {
                body.push(json!({
                    "t": "Assert", "i": 19, "u": "not errors",
                    "test": {"t": "UnaryOp", "i": 20, "op": "Not", "operand": {"t": "Name", "i": 21, "id": "errors"}}
                }));
            }
            json!({"node": {"t": "FunctionDef", "i": 1, "name": "test_worker", "body": body}})
        };
        assert!(!dispatch("swallows", &make_fn(false))
            .unwrap()
            .as_str()
            .unwrap()
            .is_empty());
        assert!(dispatch("swallows", &make_fn(true))
            .unwrap()
            .as_str()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn format_commas_formats_correctly() {
        assert_eq!(format_commas(0), "0");
        assert_eq!(format_commas(999), "999");
        assert_eq!(format_commas(1000), "1,000");
        assert_eq!(format_commas(1301132), "1,301,132");
    }

    #[test]
    fn is_pure_facade_checks_top_level_kinds() {
        assert_eq!(
            dispatch(
                "is_pure_facade",
                &json!({"body_kinds": ["Expr", "ImportFrom", "Assign"]})
            )
            .unwrap(),
            json!(true)
        );
        assert_eq!(
            dispatch(
                "is_pure_facade",
                &json!({"body_kinds": ["Import", "FunctionDef"]})
            )
            .unwrap(),
            json!(false)
        );
    }
}
