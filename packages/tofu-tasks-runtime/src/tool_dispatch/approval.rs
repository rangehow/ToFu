//! Pure-Rust write-approval metadata enrichment and receipt validation (`_approval.py`).

use serde_json::{json, Map, Value};

use crate::crypto::{py_json_dumps, sha256_hex};
use crate::rpc::RpcError;

pub const APPROVAL_RECEIPT_MAX: usize = 64;
pub const APPROVAL_RECEIPT_TTL_SECONDS: f64 = 300.0;

pub const APPROVAL_RECEIPT_AUTHORITIES: &[&str] = &[
    "human",
    "auto_write_mode",
    "agent_adjudicator",
    "agent_git_guard_ack",
    "agent_git_guard_solo",
    "git_safe_write",
];

pub const APPROVAL_ENRICHER_NAMES: &[&str] = &[
    "cancel_project_work",
    "finish_project_request",
    "request_user_decision",
    "delegate_project_work",
    "review_project_work",
    "manage_agents",
    "kill_background_command",
    "kill",
    "run_command",
    "request_skill_install",
    "write_file",
    "edit_file",
    "apply_diff",
    "apply_diffs",
    "browser_execute_js",
    "browser_devtools",
    "browser_navigate",
    "browser_research_page",
    "browser_site",
    "browser_fill_form",
    "schedule_create",
    "schedule_manage",
    "timer_create",
    "timer_manage",
    "await_device",
    "browser_click",
    "browser_close_tab",
    "browser_type",
    "browser_press_key",
    "browser_check",
    "browser_select_option",
    "browser_menu_click",
    "desktop_run_command",
    "desktop_write_file",
    "desktop_open_file",
    "desktop_open_app",
    "record_working_fact",
    "create_memory",
    "update_memory",
    "delete_memory",
    "merge_memories",
    "motion_video_render",
    "motion_video_concat",
    "motion_video_mux",
    "motion_video_narrate",
    "update_search_settings",
    "local_serve_deploy",
    "local_serve_stop",
    "local_serve_remove",
    "call_mcp_write_tool",
    "owner_settings",
    "router_project",
    "router_portfolio",
    "repair_project",
    "broadcast_project_message",
    "paper_import_arxiv",
    "paper_cite_insert",
];

pub fn fmt_commas(n: i64) -> String {
    let neg = n < 0;
    let digits = n.unsigned_abs().to_string();
    let bytes = digits.as_bytes();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    if neg {
        out.push('-');
    }
    let len = bytes.len();
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (len - i) % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

pub fn trunc_chars(s: &str, max_chars: usize, suffix: &str) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let head: String = s.chars().take(max_chars).collect();
        format!("{head}{suffix}")
    }
}

fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(_) | Value::Object(_) => py_json_dumps(v, false, false, false),
    }
}

fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn get_str<'a>(args: &'a Map<String, Value>, key: &str) -> &'a str {
    args.get(key).and_then(Value::as_str).unwrap_or("")
}

fn get_truthy_str(args: &Map<String, Value>, key: &str) -> Option<String> {
    args.get(key).filter(|v| is_truthy(Some(v))).map(py_str)
}

fn get_non_null_str(args: &Map<String, Value>, key: &str) -> Option<String> {
    args.get(key).filter(|v| !v.is_null()).map(py_str)
}

fn py_json_mcp_args(v: &Value) -> String {
    // Python: json.dumps(obj, ensure_ascii=False, sort_keys=True, separators=(',', ': '))
    match v {
        Value::Null => "null".into(),
        Value::Bool(true) => "true".into(),
        Value::Bool(false) => "false".into(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into()),
        Value::Array(arr) => {
            let items: Vec<String> = arr.iter().map(py_json_mcp_args).collect();
            format!("[{}]", items.join(","))
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let pairs: Vec<String> = keys
                .into_iter()
                .map(|k| {
                    let ks = serde_json::to_string(k).unwrap_or_else(|_| "\"\"".into());
                    format!("{ks}: {}", py_json_mcp_args(&map[k]))
                })
                .collect();
            format!("{{{}}}", pairs.join(","))
        }
    }
}

pub fn apply_risk(meta: &mut Map<String, Value>, fields: &[(&str, Option<String>)], note: &str) {
    let mut rows = Vec::new();
    for (label, val_opt) in fields {
        let Some(text) = val_opt else {
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        rows.push(json!({ "label": label, "value": text }));
    }
    if !rows.is_empty() {
        meta.insert("riskFields".into(), Value::Array(rows));
    }
    if !note.is_empty() {
        meta.insert("description".into(), Value::String(note.to_string()));
    }
}

pub fn apply_risk_owned(
    meta: &mut Map<String, Value>,
    fields: &[(String, Option<String>)],
    note: &str,
) {
    let refs: Vec<(&str, Option<String>)> = fields
        .iter()
        .map(|(k, v)| (k.as_str(), v.clone()))
        .collect();
    apply_risk(meta, &refs, note);
}

pub fn call_id_signature(fn_name: &str, fn_args: &Value) -> String {
    let args_val = if fn_args.is_object() {
        fn_args.clone()
    } else {
        Value::Object(Map::new())
    };
    let mut payload_obj = Map::new();
    payload_obj.insert("arguments".into(), args_val);
    payload_obj.insert("name".into(), Value::String(fn_name.to_string()));
    let dumped = py_json_dumps(&Value::Object(payload_obj), true, true, false);
    sha256_hex(dumped.as_bytes())
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn check_approval_receipt(payload: &Value) -> Value {
    let Some(received) = payload.get("received").and_then(Value::as_object) else {
        return json!({ "valid": false, "authority": null });
    };
    let Some(sig) = received.get("signature").and_then(Value::as_str) else {
        return json!({ "valid": false, "authority": null });
    };
    let minted_at = match received.get("minted_at").and_then(Value::as_f64) {
        Some(v) if v.is_finite() => v,
        _ => return json!({ "valid": false, "authority": null }),
    };
    let now = match payload.get("now").and_then(Value::as_f64) {
        Some(v) if v.is_finite() => v,
        _ => return json!({ "valid": false, "authority": null }),
    };
    let ttl = payload
        .get("ttl_seconds")
        .and_then(Value::as_f64)
        .unwrap_or(APPROVAL_RECEIPT_TTL_SECONDS);
    let age = now - minted_at;
    if !age.is_finite() || age < 0.0 || age > ttl {
        return json!({ "valid": false, "authority": null });
    }
    let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
    let fn_args = payload
        .get("fn_args")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let expected = call_id_signature(fn_name, &fn_args);
    if !ct_eq(sig.as_bytes(), expected.as_bytes()) {
        return json!({ "valid": false, "authority": null });
    }
    let authority = received
        .get("authority")
        .and_then(Value::as_str)
        .filter(|a| APPROVAL_RECEIPT_AUTHORITIES.contains(a));
    json!({ "valid": true, "authority": authority })
}

pub fn enrich_approval_metadata(payload: &Value) -> Result<Value, RpcError> {
    let mut meta = payload
        .get("approval_meta")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let fn_name = payload.get("fn_name").and_then(Value::as_str).unwrap_or("");
    let empty_map = Map::new();
    let fn_args_val = payload
        .get("fn_args")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let args = fn_args_val.as_object().unwrap_or(&empty_map);
    let catalog_entry = payload
        .get("catalog_entry")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let redacted_params = payload.get("redacted_params");

    match fn_name {
        "run_command" => {
            meta.insert(
                "command".into(),
                args.get("command")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new())),
            );
            meta.insert(
                "description".into(),
                args.get("description")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new())),
            );
        }
        "paper_import_arxiv" => {
            let arxiv = get_truthy_str(args, "arxiv").unwrap_or_default();
            meta.insert("path".into(), Value::String(arxiv.clone()));
            apply_risk(
                &mut meta,
                &[("arXiv paper", Some(arxiv))],
                "Download the paper's TeX source from arxiv.org and extract it into a fresh arxiv-<id>/ directory inside the workspace. Existing files are never overwritten.",
            );
        }
        "paper_cite_insert" => {
            let identifier = get_truthy_str(args, "doi")
                .or_else(|| get_truthy_str(args, "openalex_id"))
                .or_else(|| get_truthy_str(args, "arxiv"))
                .unwrap_or_default();
            let cite_file =
                get_truthy_str(args, "cite_file").unwrap_or_else(|| "refs.bib".to_string());
            let key = get_truthy_str(args, "key").unwrap_or_else(|| "(auto-proposed)".to_string());
            let tex_file =
                get_truthy_str(args, "tex_file").unwrap_or_else(|| "(paper main file)".to_string());
            meta.insert("path".into(), Value::String(cite_file));
            apply_risk(
                &mut meta,
                &[
                    ("Work identifier", Some(identifier)),
                    ("Cite key", Some(key)),
                    ("Anchor file", Some(tex_file)),
                ],
                "Fetch the work's real BibTeX from Crossref/OpenAlex, append it to the project .bib (deduplicated), and insert \\cite{key} at the anchor in the .tex file. Both edits are journaled and undoable.",
            );
        }
        "request_skill_install" => {
            let catalog_id = get_truthy_str(args, "catalog_id").unwrap_or_default();
            let scope = get_truthy_str(args, "scope").unwrap_or_else(|| "global".to_string());
            let overwrite = is_truthy(args.get("overwrite"));
            meta.insert("path".into(), Value::String(catalog_id.clone()));
            apply_risk(
                &mut meta,
                &[
                    ("Catalog skill", Some(catalog_id)),
                    ("Package name", get_non_null_str(&catalog_entry, "name")),
                    ("Publisher", get_non_null_str(&catalog_entry, "author")),
                    (
                        "Pinned revision",
                        get_non_null_str(&catalog_entry, "source_revision"),
                    ),
                    (
                        "Verified content SHA-256",
                        get_non_null_str(&catalog_entry, "content_sha256"),
                    ),
                    ("Install scope", Some(scope)),
                    (
                        "Replace same-id package",
                        Some(if overwrite { "yes" } else { "no" }.into()),
                    ),
                    ("Why this task needs it", get_non_null_str(args, "reason")),
                ],
                "Download and install a verified instruction package. Bundled scripts will be retained but not executed.",
            );
        }
        "write_file" => {
            let content = get_str(args, "content");
            meta.insert(
                "contentPreview".into(),
                Value::String(trunc_chars(content, 500, "…")),
            );
            meta.insert(
                "contentLines".into(),
                json!(content.matches('\n').count() + 1),
            );
            meta.insert("contentChars".into(), json!(content.chars().count()));
        }
        "apply_diff" => {
            let search = get_str(args, "search");
            let replace = get_str(args, "replace");
            meta.insert(
                "search".into(),
                Value::String(trunc_chars(search, 2000, "…")),
            );
            meta.insert(
                "replace".into(),
                Value::String(trunc_chars(replace, 2000, "…")),
            );
            meta.insert(
                "searchLines".into(),
                json!(search.matches('\n').count() + 1),
            );
            meta.insert("searchChars".into(), json!(search.chars().count()));
            meta.insert(
                "replaceLines".into(),
                json!(replace.matches('\n').count() + 1),
            );
            meta.insert("replaceChars".into(), json!(replace.chars().count()));
            if is_truthy(args.get("replace_all")) {
                meta.insert("replaceAll".into(), Value::Bool(true));
            }
        }
        "apply_diffs" => {
            let edits = args
                .get("edits")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut paths: Vec<String> = Vec::new();
            for e in edits {
                if let Some(obj) = e.as_object() {
                    let p = obj
                        .get("path")
                        .and_then(Value::as_str)
                        .unwrap_or("?")
                        .to_string();
                    if !paths.contains(&p) {
                        paths.push(p);
                    }
                }
            }
            let path_display = if paths.len() > 5 {
                format!("{} +{} more", paths[..5].join(", "), paths.len() - 5)
            } else {
                paths.join(", ")
            };
            meta.insert("path".into(), Value::String(path_display));
            meta.insert("editCount".into(), json!(edits.len()));
            meta.insert("batchMode".into(), Value::Bool(true));
            meta.insert(
                "description".into(),
                Value::String(format!(
                    "Batch: {} edits across {} file(s)",
                    edits.len(),
                    paths.len()
                )),
            );
            let mut summaries = Vec::new();
            for e in edits.iter().take(20) {
                let Some(obj) = e.as_object() else {
                    continue;
                };
                let s_text = get_str(obj, "search");
                let r_text = get_str(obj, "replace");
                summaries.push(json!({
                    "path": obj.get("path").and_then(Value::as_str).unwrap_or("?"),
                    "description": get_str(obj, "description"),
                    "search": trunc_chars(s_text, 500, "…"),
                    "replace": trunc_chars(r_text, 500, "…"),
                    "searchLines": s_text.matches('\n').count() + 1,
                    "replaceLines": r_text.matches('\n').count() + 1,
                }));
            }
            meta.insert("editSummaries".into(), Value::Array(summaries));
        }
        "edit_file" => {
            let edits = args
                .get("edits")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut paths: Vec<String> = Vec::new();
            for e in edits {
                if let Some(obj) = e.as_object() {
                    let p = obj
                        .get("path")
                        .and_then(Value::as_str)
                        .unwrap_or("?")
                        .to_string();
                    if !paths.contains(&p) {
                        paths.push(p);
                    }
                }
            }
            let path_display = if paths.len() > 5 {
                format!("{} +{} more", paths[..5].join(", "), paths.len() - 5)
            } else {
                paths.join(", ")
            };
            meta.insert("path".into(), Value::String(path_display));
            meta.insert("editCount".into(), json!(edits.len()));
            meta.insert("batchMode".into(), Value::Bool(true));
            let desc = get_truthy_str(args, "description")
                .unwrap_or_else(|| format!("{} edits across {} file(s)", edits.len(), paths.len()));
            meta.insert("description".into(), Value::String(desc));
            let mut summaries = Vec::new();
            for e in edits.iter().take(20) {
                let Some(obj) = e.as_object() else {
                    continue;
                };
                let anchor = get_str(obj, "anchor");
                let content = get_str(obj, "content");
                let op = obj
                    .get("operation")
                    .and_then(Value::as_str)
                    .unwrap_or("replace");
                let edesc =
                    get_truthy_str(obj, "description").unwrap_or_else(|| op.replace('_', " "));
                summaries.push(json!({
                    "path": obj.get("path").and_then(Value::as_str).unwrap_or("?"),
                    "operation": op,
                    "description": edesc,
                    "search": trunc_chars(anchor, 500, "…"),
                    "replace": trunc_chars(content, 500, "…"),
                    "searchLines": anchor.matches('\n').count() + 1,
                    "replaceLines": content.matches('\n').count() + 1,
                }));
            }
            meta.insert("editSummaries".into(), Value::Array(summaries));
        }
        "browser_execute_js" => {
            let code = get_truthy_str(args, "code").unwrap_or_default();
            meta.insert("codeChars".into(), json!(code.chars().count()));
            meta.insert("codeLines".into(), json!(code.matches('\n').count() + 1));
            let tab = get_truthy_str(args, "tab_id").or_else(|| get_truthy_str(args, "tabId"));
            if let Some(ref t) = tab {
                meta.insert("path".into(), Value::String(format!("tab {t}")));
            }
            apply_risk(
                &mut meta,
                &[("JavaScript to run in your page", Some(code)), ("Tab", tab)],
                "Execute JavaScript in the browser page",
            );
        }
        "browser_devtools" => {
            let action =
                get_truthy_str(args, "action").unwrap_or_else(|| "console_read".to_string());
            let expression = get_truthy_str(args, "expression");
            let source_url = get_truthy_str(args, "source_url")
                .or_else(|| get_truthy_str(args, "sourceUrl"))
                .unwrap_or_default();
            let line = args
                .get("line_number")
                .or_else(|| args.get("lineNumber"))
                .filter(|v| !v.is_null());
            let col = args
                .get("column_number")
                .or_else(|| args.get("columnNumber"))
                .filter(|v| !v.is_null());
            let location = if !source_url.is_empty() || line.is_some() {
                let s_part = if source_url.is_empty() {
                    "script"
                } else {
                    &source_url
                };
                let l_part = line.map(py_str).unwrap_or_else(|| "0".into());
                let mut loc = format!("{s_part}:{l_part}");
                if let Some(c) = col {
                    loc.push(':');
                    loc.push_str(&py_str(c));
                }
                Some(loc)
            } else {
                None
            };
            let tab = args
                .get("tab_id")
                .or_else(|| args.get("tabId"))
                .filter(|v| !v.is_null());
            meta.insert(
                "description".into(),
                Value::String(format!("DevTools: {action}")),
            );
            if let Some(t) = tab {
                meta.insert("path".into(), Value::String(format!("tab {}", py_str(t))));
            }
            let bp = get_truthy_str(args, "breakpoint_id")
                .or_else(|| get_truthy_str(args, "breakpointId"));
            let cf = get_truthy_str(args, "call_frame_id")
                .or_else(|| get_truthy_str(args, "callFrameId"));
            apply_risk(
                &mut meta,
                &[
                    ("DevTools action", Some(action)),
                    ("Expression", expression),
                    ("Script location", location),
                    ("Breakpoint condition", get_non_null_str(args, "condition")),
                    ("Breakpoint", bp),
                    ("Call frame", cf),
                    ("Tab", tab.map(py_str)),
                ],
                "Control JavaScript execution in the browser page",
            );
        }
        "browser_navigate" => {
            let url = get_truthy_str(args, "url").unwrap_or_default();
            meta.insert("path".into(), Value::String(url.clone()));
            meta.insert("url".into(), Value::String(url.clone()));
            apply_risk(
                &mut meta,
                &[("Destination URL", Some(url))],
                "Navigate the browser to this URL",
            );
        }
        "browser_research_page" => {
            let url = get_truthy_str(args, "url").unwrap_or_default();
            let max_scrolls = args
                .get("max_scrolls")
                .or_else(|| args.get("maxScrolls"))
                .cloned()
                .unwrap_or_else(|| json!(5));
            let max_pages = args
                .get("max_pages")
                .or_else(|| args.get("maxPages"))
                .cloned()
                .unwrap_or_else(|| json!(3));
            let pagination =
                get_truthy_str(args, "pagination").unwrap_or_else(|| "auto".to_string());
            meta.insert("path".into(), Value::String(url.clone()));
            meta.insert("url".into(), Value::String(url.clone()));
            meta.insert("maxScrolls".into(), max_scrolls.clone());
            meta.insert("maxPages".into(), max_pages.clone());
            meta.insert("pagination".into(), Value::String(pagination.clone()));
            let bounds = format!(
                "{} page(s), {} scroll(s), pagination={pagination}",
                py_str(&max_pages),
                py_str(&max_scrolls)
            );
            apply_risk(
                &mut meta,
                &[
                    ("Research URL", Some(url)),
                    ("Traversal bounds", Some(bounds)),
                ],
                "Read this URL in a bounded temporary browser tab",
            );
        }
        "browser_site" => {
            let site: String = get_truthy_str(args, "site")
                .unwrap_or_default()
                .chars()
                .take(64)
                .collect();
            let operation: String = get_truthy_str(args, "operation")
                .unwrap_or_default()
                .chars()
                .take(64)
                .collect();
            let preview = if let Some(rp) = redacted_params.filter(|v| !v.is_null()) {
                let raw = py_json_dumps(rp, false, false, false);
                trunc_chars(&raw, 4000, "… (parameter preview truncated)")
            } else if let Some(p) = args.get("params").filter(|v| v.is_object()) {
                let raw = py_json_dumps(p, false, false, false);
                trunc_chars(&raw, 4000, "… (parameter preview truncated)")
            } else {
                String::new()
            };
            meta.insert("path".into(), Value::String(site.clone()));
            apply_risk(
                &mut meta,
                &[
                    (
                        "Native site",
                        Some(if site.is_empty() {
                            "Discover permitted sites".into()
                        } else {
                            site
                        }),
                    ),
                    (
                        "Read operation",
                        Some(if operation.is_empty() {
                            "Inspect available operations".into()
                        } else {
                            operation
                        }),
                    ),
                    ("Parameters", Some(preview)),
                ],
                "Use a declared read-only capability in the selected browser; site policy still applies",
            );
        }
        "browser_fill_form" => {
            let fields_val = args
                .get("fields")
                .filter(|v| is_truthy(Some(v)))
                .or_else(|| args.get("form_data").filter(|v| is_truthy(Some(v))));
            let mut items: Vec<(String, String)> = Vec::new();
            match fields_val {
                Some(Value::Object(map)) => {
                    for (k, v) in map {
                        items.push((k.clone(), py_str(v)));
                    }
                }
                Some(Value::Array(arr)) => {
                    for f in arr {
                        if let Some(obj) = f.as_object() {
                            let sel = obj
                                .get("selector")
                                .map(py_str)
                                .unwrap_or_else(|| "?".into());
                            let val = obj.get("value").map(py_str).unwrap_or_default();
                            items.push((sel, val));
                        }
                    }
                }
                _ => {}
            }
            let pairs: Vec<String> = items
                .iter()
                .take(20)
                .map(|(k, v)| format!("{k} = {}", trunc_chars(v, 120, "…")))
                .collect();
            meta.insert("fieldCount".into(), json!(items.len()));
            apply_risk(
                &mut meta,
                &[("Fields to fill", Some(pairs.join("\n")))],
                &format!("Fill {} form field(s) in the browser", items.len()),
            );
        }
        "schedule_create" => {
            let cmd = get_truthy_str(args, "command").unwrap_or_default();
            let sched = args
                .get("schedule")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            let task_type = args
                .get("task_type")
                .cloned()
                .unwrap_or_else(|| Value::String("command".into()));
            let name = args
                .get("name")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            let sched_s = py_str(&sched);
            let tt_s = py_str(&task_type);
            meta.insert("schedule".into(), sched);
            meta.insert("taskType".into(), task_type);
            meta.insert("path".into(), name);
            apply_risk(
                &mut meta,
                &[
                    ("Payload that will run", Some(cmd)),
                    ("Schedule (cron)", Some(sched_s.clone())),
                    ("Task type", Some(tt_s.clone())),
                    ("Name", get_truthy_str(args, "name")),
                ],
                &format!(
                    "Persist a recurring {tt_s} job on schedule '{sched_s}' (outlives this turn)"
                ),
            );
        }
        "schedule_manage" => {
            let action = get_truthy_str(args, "action").unwrap_or_default();
            let task_id = get_truthy_str(args, "task_id").unwrap_or_default();
            meta.insert("action".into(), Value::String(action.clone()));
            meta.insert("path".into(), Value::String(task_id.clone()));
            let eff_action = if action.is_empty() {
                "manage".to_string()
            } else {
                action
            };
            apply_risk(
                &mut meta,
                &[
                    ("Action", Some(eff_action.clone())),
                    ("Scheduled task id", Some(task_id)),
                ],
                &format!("{eff_action} a scheduled task"),
            );
        }
        "timer_create" => {
            let cont = get_truthy_str(args, "continuation_message").unwrap_or_default();
            let check = get_truthy_str(args, "check_command")
                .or_else(|| get_truthy_str(args, "condition_command"))
                .unwrap_or_default();
            meta.insert(
                "search".into(),
                Value::String(trunc_chars(&check, 1000, "…")),
            );
            meta.insert(
                "replace".into(),
                Value::String(trunc_chars(&cont, 1000, "…")),
            );
            meta.insert(
                "pollInterval".into(),
                args.get("poll_interval")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new())),
            );
            meta.insert(
                "description".into(),
                Value::String("Create a polling watcher (runs unattended)".into()),
            );
        }
        "await_device" => {
            apply_risk(
                &mut meta,
                &[
                    ("Device", get_non_null_str(args, "device")),
                    ("Reason", get_non_null_str(args, "reason")),
                ],
                "Registers a durable wait. When the device reconnects this conversation continues without human input; device tools keep their approvals.",
            );
        }
        "timer_manage" => {
            let action = get_truthy_str(args, "action").unwrap_or_default();
            let timer_id = get_truthy_str(args, "timer_id").unwrap_or_default();
            meta.insert("action".into(), Value::String(action.clone()));
            meta.insert("path".into(), Value::String(timer_id.clone()));
            let eff_action = if action.is_empty() {
                "manage".to_string()
            } else {
                action
            };
            apply_risk(
                &mut meta,
                &[
                    ("Action", Some(eff_action.clone())),
                    ("Timer id", Some(timer_id)),
                ],
                &format!("{eff_action} a polling watcher"),
            );
        }
        "browser_click" => {
            let sel = get_truthy_str(args, "selector").unwrap_or_default();
            meta.insert("path".into(), Value::String(sel.clone()));
            apply_risk(
                &mut meta,
                &[
                    ("Element to click", Some(sel)),
                    ("Tab", get_truthy_str(args, "tab_id")),
                    (
                        "Right-click",
                        if is_truthy(args.get("right_click")) {
                            Some("true".into())
                        } else {
                            None
                        },
                    ),
                ],
                "Click an element in your browser page",
            );
        }
        "browser_type" => {
            let target = get_truthy_str(args, "text")
                .or_else(|| get_truthy_str(args, "selector"))
                .unwrap_or_default();
            meta.insert("path".into(), Value::String(target.clone()));
            apply_risk(
                &mut meta,
                &[
                    ("Text to type", get_truthy_str(args, "value")),
                    (
                        "Into field",
                        if target.is_empty() {
                            None
                        } else {
                            Some(target)
                        },
                    ),
                    ("Tab", get_truthy_str(args, "tab_id")),
                ],
                "Type text into a field in your browser page",
            );
        }
        "browser_press_key" => {
            let keys = get_truthy_str(args, "keys").unwrap_or_default();
            apply_risk(
                &mut meta,
                &[
                    ("Keys to send", Some(keys)),
                    ("Focus element", get_truthy_str(args, "selector")),
                    ("Tab", get_truthy_str(args, "tab_id")),
                ],
                "Send synthetic keystrokes to your browser page",
            );
        }
        "browser_menu_click" => {
            let item = get_truthy_str(args, "item_text").unwrap_or_default();
            let target = get_truthy_str(args, "target_text")
                .or_else(|| get_truthy_str(args, "target_selector"))
                .unwrap_or_default();
            meta.insert("path".into(), Value::String(item.clone()));
            apply_risk(
                &mut meta,
                &[
                    ("Menu item to activate", Some(item)),
                    (
                        "Menu opened on",
                        if target.is_empty() {
                            None
                        } else {
                            Some(target)
                        },
                    ),
                    ("Via", get_truthy_str(args, "via")),
                    ("Submenu item", get_truthy_str(args, "submenu_text")),
                    ("Tab", get_truthy_str(args, "tab_id")),
                ],
                "Open a menu and activate an item in your browser",
            );
        }
        "browser_check" => {
            let target = get_truthy_str(args, "text")
                .or_else(|| get_truthy_str(args, "selector"))
                .unwrap_or_default();
            let checked = args
                .get("checked")
                .map(|v| is_truthy(Some(v)))
                .unwrap_or(true);
            meta.insert("path".into(), Value::String(target.clone()));
            apply_risk(
                &mut meta,
                &[
                    ("Control to set", Some(target)),
                    (
                        "New state",
                        Some(if checked { "checked" } else { "unchecked" }.into()),
                    ),
                    ("Tab", get_truthy_str(args, "tab_id")),
                ],
                "Set a radio/checkbox/switch in your browser page",
            );
        }
        "browser_select_option" => {
            let target = get_truthy_str(args, "text")
                .or_else(|| get_truthy_str(args, "selector"))
                .unwrap_or_default();
            let option = get_truthy_str(args, "option");
            meta.insert(
                "path".into(),
                Value::String(option.clone().unwrap_or_else(|| target.clone())),
            );
            apply_risk(
                &mut meta,
                &[
                    ("Option to choose", option),
                    (
                        "In select",
                        if target.is_empty() {
                            None
                        } else {
                            Some(target)
                        },
                    ),
                    ("Tab", get_truthy_str(args, "tab_id")),
                ],
                "Choose an option in a dropdown in your browser page",
            );
        }
        "browser_close_tab" => {
            let target = match args.get("tab_ids").and_then(Value::as_array) {
                Some(ids) if !ids.is_empty() => {
                    ids.iter().map(py_str).collect::<Vec<_>>().join(", ")
                }
                _ => get_non_null_str(args, "tab_id").unwrap_or_default(),
            };
            apply_risk(
                &mut meta,
                &[(
                    "Tab(s) to close",
                    Some(if target.is_empty() {
                        "active tab".into()
                    } else {
                        target
                    }),
                )],
                "Close browser tab(s) — unsaved page state is lost",
            );
        }
        "desktop_run_command" => {
            let cmd = get_truthy_str(args, "command").unwrap_or_default();
            let cwd = get_truthy_str(args, "cwd").unwrap_or_default();
            meta.insert("path".into(), Value::String(cwd.clone()));
            apply_risk(
                &mut meta,
                &[
                    ("Command to run on YOUR machine", Some(cmd)),
                    (
                        "Working directory",
                        if cwd.is_empty() { None } else { Some(cwd) },
                    ),
                    ("Timeout", get_truthy_str(args, "timeout")),
                ],
                "Run a shell command on your local machine (not the server)",
            );
        }
        "desktop_write_file" => {
            let path = get_truthy_str(args, "path").unwrap_or_default();
            let content = get_truthy_str(args, "content").unwrap_or_default();
            let chars = content.chars().count();
            meta.insert("path".into(), Value::String(path.clone()));
            meta.insert("contentChars".into(), json!(chars));
            apply_risk(
                &mut meta,
                &[
                    ("File to write on YOUR machine", Some(path)),
                    ("New content", Some(content)),
                    (
                        "Create parent dirs",
                        if is_truthy(args.get("createDirs")) {
                            Some("true".into())
                        } else {
                            None
                        },
                    ),
                ],
                &format!(
                    "Overwrite a local file ({} chars)",
                    fmt_commas(chars as i64)
                ),
            );
        }
        "desktop_open_file" => {
            let path = get_truthy_str(args, "path").unwrap_or_default();
            meta.insert("path".into(), Value::String(path.clone()));
            apply_risk(
                &mut meta,
                &[("File to open on YOUR machine", Some(path))],
                "Open a local file with its default application",
            );
        }
        "desktop_open_app" => {
            let app = get_truthy_str(args, "app").unwrap_or_default();
            let arg_text = match args.get("args") {
                Some(Value::Array(arr)) => arr.iter().map(py_str).collect::<Vec<_>>().join(" "),
                Some(Value::Null) | None => String::new(),
                Some(other) => py_str(other),
            };
            meta.insert("path".into(), Value::String(app.clone()));
            apply_risk(
                &mut meta,
                &[
                    ("Application to launch on YOUR machine", Some(app)),
                    (
                        "Arguments",
                        if arg_text.is_empty() {
                            None
                        } else {
                            Some(arg_text)
                        },
                    ),
                ],
                "Launch a local application",
            );
        }
        "record_working_fact" => {
            let fact = get_truthy_str(args, "id").unwrap_or_else(|| "New fact".into());
            let rev = args.get("revision").map(py_str).unwrap_or_default();
            let sources = args
                .get("sources")
                .cloned()
                .unwrap_or_else(|| Value::Array(Vec::new()));
            let sources_s = py_json_dumps(&sources, false, false, false);
            apply_risk(
                &mut meta,
                &[
                    ("Fact", Some(fact)),
                    ("Revision", Some(rev)),
                    ("Kind", get_non_null_str(args, "kind")),
                    ("Claim", get_non_null_str(args, "text")),
                    ("Sources", Some(sources_s)),
                ],
                "Persist a sourced working claim; this does not verify an inference.",
            );
        }
        "create_memory" => {
            let name = get_truthy_str(args, "name").unwrap_or_default();
            let body = get_truthy_str(args, "body").unwrap_or_default();
            meta.insert("path".into(), Value::String(name.clone()));
            meta.insert("contentChars".into(), json!(body.chars().count()));
            apply_risk(
                &mut meta,
                &[
                    ("Memory name", Some(name)),
                    ("Description", get_truthy_str(args, "description")),
                    ("Body", Some(body)),
                    ("Scope", get_truthy_str(args, "scope")),
                ],
                "Save a new memory (persists across sessions)",
            );
        }
        "update_memory" => {
            let mid = get_truthy_str(args, "memory_id").unwrap_or_default();
            let body = get_truthy_str(args, "body");
            meta.insert("path".into(), Value::String(mid.clone()));
            apply_risk(
                &mut meta,
                &[
                    ("Memory to overwrite", Some(mid)),
                    ("New description", get_truthy_str(args, "description")),
                    ("New name", get_truthy_str(args, "name")),
                    ("New body", body),
                ],
                "Overwrite an existing memory (previous content is replaced)",
            );
        }
        "delete_memory" => {
            let mid = get_truthy_str(args, "memory_id").unwrap_or_default();
            meta.insert("path".into(), Value::String(mid.clone()));
            apply_risk(
                &mut meta,
                &[("Memory to DELETE", Some(mid))],
                "Permanently delete a memory",
            );
        }
        "merge_memories" => {
            let id_list: Vec<String> = args
                .get("memory_ids")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(py_str).collect())
                .unwrap_or_default();
            let body = get_truthy_str(args, "body").unwrap_or_default();
            let name = get_truthy_str(args, "name").unwrap_or_default();
            meta.insert("path".into(), Value::String(name.clone()));
            meta.insert("mergeSourceCount".into(), json!(id_list.len()));
            apply_risk_owned(
                &mut meta,
                &[
                    (
                        format!("{} memory(ies) to DELETE", id_list.len()),
                        Some(id_list.join("\n")),
                    ),
                    (
                        "Replacement name".into(),
                        if name.is_empty() { None } else { Some(name) },
                    ),
                    ("Replacement body".into(), Some(body)),
                    ("Scope".into(), get_truthy_str(args, "scope")),
                ],
                &format!(
                    "Delete {} memory(ies) and replace them with one merged note",
                    id_list.len()
                ),
            );
        }
        "motion_video_render" => {
            let out = get_truthy_str(args, "output").unwrap_or_default();
            meta.insert("path".into(), Value::String(out.clone()));
            apply_risk(
                &mut meta,
                &[
                    ("Output MP4 (overwritten)", Some(out)),
                    ("Scene project dir", get_truthy_str(args, "project_dir")),
                    ("Quality", get_truthy_str(args, "quality")),
                    ("fps", get_truthy_str(args, "fps")),
                ],
                "Render a scene to MP4 (headless Chrome; minutes of CPU)",
            );
        }
        "motion_video_concat" => {
            let out = get_truthy_str(args, "output").unwrap_or_default();
            let in_list: Vec<String> = args
                .get("inputs")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(py_str).collect())
                .unwrap_or_default();
            meta.insert("path".into(), Value::String(out.clone()));
            apply_risk_owned(
                &mut meta,
                &[
                    ("Output MP4 (overwritten)".into(), Some(out)),
                    (
                        format!("{} input scene(s)", in_list.len()),
                        Some(in_list.join("\n")),
                    ),
                ],
                "Concatenate scene MP4s into the final video",
            );
        }
        "motion_video_mux" => {
            let out = get_truthy_str(args, "output").unwrap_or_default();
            meta.insert("path".into(), Value::String(out.clone()));
            apply_risk(
                &mut meta,
                &[
                    ("Output MP4 (overwritten)", Some(out)),
                    ("Video track", get_truthy_str(args, "video")),
                    ("Audio track", get_truthy_str(args, "audio")),
                ],
                "Mux video with the narration track",
            );
        }
        "motion_video_narrate" => {
            let out_dir = get_truthy_str(args, "out_dir").unwrap_or_default();
            meta.insert("path".into(), Value::String(out_dir.clone()));
            apply_risk(
                &mut meta,
                &[
                    ("Output directory for narration WAVs", Some(out_dir)),
                    ("Storyboard", get_truthy_str(args, "scenes_path")),
                    ("Voice", get_truthy_str(args, "voice")),
                    ("Speed", get_truthy_str(args, "speed")),
                ],
                "Synthesize per-scene TTS narration (spends TTS quota)",
            );
        }
        "local_serve_deploy" => {
            let path = get_truthy_str(args, "model_path").unwrap_or_default();
            meta.insert("path".into(), Value::String(path.clone()));
            apply_risk(
                &mut meta,
                &[
                    ("Model path to deploy", Some(path)),
                    ("Engine override", get_truthy_str(args, "engine")),
                ],
                "Download & install an inference engine into an isolated venv (bounded 20 GiB budget), start it as a managed local server, and register it as a selectable model provider",
            );
        }
        "local_serve_stop" => {
            let iid = get_truthy_str(args, "instance_id").unwrap_or_default();
            meta.insert("path".into(), Value::String(iid.clone()));
            apply_risk(
                &mut meta,
                &[("Deployment to stop", Some(iid))],
                "Stop the managed local server (frees GPU/RAM; conversations using this model lose it until redeployed)",
            );
        }
        "local_serve_remove" => {
            let iid = get_truthy_str(args, "instance_id").unwrap_or_default();
            meta.insert("path".into(), Value::String(iid.clone()));
            apply_risk(
                &mut meta,
                &[("Deployment to REMOVE", Some(iid))],
                "Stop the server, unregister its provider (the model vanishes from the picker), and delete the deployment record. Engine venv and model files are kept",
            );
        }
        "update_search_settings" => {
            let mut changes: Vec<(String, Option<String>)> = Vec::new();
            for k in ["block_domain", "unblock_domain"] {
                if let Some(v) = args.get(k).filter(|v| !v.is_null()) {
                    changes.push((format!("Setting: {k}"), Some(py_str(v))));
                }
            }
            if changes.is_empty() {
                apply_risk(
                    &mut meta,
                    &[(
                        "Change set",
                        Some("none — read-only inspection of current values".into()),
                    )],
                    "Read the current fetch blocklist (no change)",
                );
            } else {
                let path = changes
                    .iter()
                    .map(|(k, _)| k.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                meta.insert("path".into(), Value::String(path));
                apply_risk_owned(
                    &mut meta,
                    &changes,
                    "Change the SERVER-WIDE fetch blocklist — applies globally, persists across restarts, affects every conversation",
                );
            }
        }
        "owner_settings" => {
            let action = get_truthy_str(args, "action").unwrap_or_else(|| "list".into());
            if action == "list" || action == "get" {
                apply_risk(
                    &mut meta,
                    &[
                        ("Action", Some(action)),
                        ("Settings key", get_non_null_str(args, "path")),
                    ],
                    "Read-only inspection of reversible owner settings",
                );
            } else if action == "channel" {
                apply_risk(
                    &mut meta,
                    &[
                        ("Action", Some("channel toggle".into())),
                        ("Channel", get_non_null_str(args, "channel")),
                        ("Enabled", get_non_null_str(args, "enabled")),
                        ("Reason", get_non_null_str(args, "reason")),
                    ],
                    "Enable or disable a messaging channel server-wide. A relaunch that would push a login card is never automatic.",
                );
            } else {
                apply_risk(
                    &mut meta,
                    &[
                        ("Action", Some("set".into())),
                        ("Settings key", get_non_null_str(args, "path")),
                        ("New value", get_non_null_str(args, "value")),
                        ("Reason", get_non_null_str(args, "reason")),
                    ],
                    "Change a reversible owner setting through the Settings Save — applies server-wide, recorded in the owner audit log",
                );
            }
        }
        "router_project" => {
            let action = get_truthy_str(args, "action").unwrap_or_else(|| "list".into());
            if action == "list" || action == "get" {
                let proj = get_truthy_str(args, "project_path")
                    .or_else(|| get_non_null_str(args, "folder_id"));
                apply_risk(
                    &mut meta,
                    &[("Action", Some(action)), ("Project", proj)],
                    "Read-only inspection of the owner's projects",
                );
            } else {
                apply_risk(
                    &mut meta,
                    &[
                        ("Action", Some(action)),
                        ("Parent directory", get_non_null_str(args, "parent")),
                        ("New folder", get_non_null_str(args, "folder_name")),
                        ("Project name", get_non_null_str(args, "name")),
                        ("Project path", get_non_null_str(args, "project_path")),
                        ("Folder id", get_non_null_str(args, "folder_id")),
                        ("New defaults", get_non_null_str(args, "defaults")),
                        ("Router settings", get_non_null_str(args, "settings")),
                        ("Worker model", get_non_null_str(args, "worker_model")),
                        ("Reason", get_non_null_str(args, "reason")),
                    ],
                    "Create or change a project and bind its Project Router under the owner's delegation; recorded in the owner audit log",
                );
            }
        }
        "repair_project" => {
            if args.get("action").and_then(Value::as_str) == Some("replace_own_binding") {
                apply_risk(
                    &mut meta,
                    &[("Reason", get_non_null_str(args, "reason"))],
                    "Replace only the current project lead binding. No Turn starts, but grants pinned to the old binding lose authority. This action is audited.",
                );
            } else {
                apply_risk(
                    &mut meta,
                    &[
                        ("Project", get_non_null_str(args, "project_path")),
                        ("Title", get_non_null_str(args, "title")),
                        ("Repair brief", get_non_null_str(args, "note")),
                        ("Reason", get_non_null_str(args, "reason")),
                    ],
                    "Start a conversation with full project tools in a project whose Project Router cannot run, under the owner's delegation; recorded in the owner audit log",
                );
            }
        }
        "broadcast_project_message" => {
            let targets: Vec<String> = args
                .get("targets")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(py_str).collect())
                .unwrap_or_default();
            apply_risk(
                &mut meta,
                &[
                    ("Targets", Some(targets.join(", "))),
                    ("Message", get_non_null_str(args, "content")),
                    ("Reason", get_non_null_str(args, "reason")),
                ],
                "Send one nonhuman message to every targeted Project Router and running Worker; recorded in audit.log",
            );
        }
        "router_portfolio" => {
            let op = get_truthy_str(args, "operation").unwrap_or_else(|| "list".into());
            if op == "list" {
                apply_risk(
                    &mut meta,
                    &[("Operation", Some("list".into()))],
                    "Read-only inspection of the portfolio registry and ledger",
                );
            } else {
                apply_risk(
                    &mut meta,
                    &[
                        ("Operation", Some(op)),
                        ("Opportunity", get_non_null_str(args, "opportunity_id")),
                        ("Title", get_non_null_str(args, "title")),
                        ("Project", get_non_null_str(args, "project_path")),
                        ("Problem", get_non_null_str(args, "problem")),
                        ("Drop reason", get_non_null_str(args, "drop_reason")),
                        ("Approval reason", get_non_null_str(args, "approval_reason")),
                    ],
                    "Record, approve, start or settle an owner-authorized initiative; starting spends the promised compute and model budget",
                );
            }
        }
        "call_mcp_write_tool" => {
            let name = get_truthy_str(args, "name").unwrap_or_default();
            let arguments = args.get("arguments");
            let arguments_text = match arguments {
                Some(v) if v.is_object() => py_json_mcp_args(v),
                _ => "{}".into(),
            };
            meta.insert("path".into(), Value::String(name.clone()));
            apply_risk(
                &mut meta,
                &[
                    ("Remote MCP write tool", Some(name)),
                    ("Arguments", Some(arguments_text)),
                ],
                "Invoke a state-changing tool on an external MCP server",
            );
        }
        "kill_background_command" => {
            apply_risk(
                &mut meta,
                &[("command_id", get_non_null_str(args, "command_id"))],
                "The process tree receives SIGTERM then SIGKILL.",
            );
        }
        "kill" => {
            let handle = get_truthy_str(args, "id").or_else(|| get_truthy_str(args, "command_id"));
            let ids = args
                .get("ids")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
                .map(|a| a.iter().map(py_str).collect::<Vec<_>>().join(", "));
            apply_risk(
                &mut meta,
                &[("id", handle.or(ids))],
                "Background commands receive SIGTERM then SIGKILL; running swarm agents are aborted.",
            );
        }
        "manage_agents" => {
            let action = get_truthy_str(args, "action").unwrap_or_default();
            let scope = get_truthy_str(args, "scope")
                .unwrap_or_else(|| "current project/conversation".into());
            let abandon = if args.get("abandon") == Some(&Value::Bool(true)) {
                Some("yes".into())
            } else {
                None
            };
            apply_risk(
                &mut meta,
                &[
                    ("Action", Some(action)),
                    ("Scope", Some(scope)),
                    ("Agent ID", get_non_null_str(args, "agent_id")),
                    ("Source child ID", get_non_null_str(args, "source_agent_id")),
                    ("Name", get_non_null_str(args, "name")),
                    ("Role", get_non_null_str(args, "role")),
                    ("Objective", get_non_null_str(args, "objective")),
                    ("Abandon active run", abandon),
                ],
                "This action changes a reusable agent record or launches a child. The child uses the current task permissions.",
            );
        }
        "cancel_project_work"
        | "finish_project_request"
        | "request_user_decision"
        | "delegate_project_work"
        | "review_project_work" => {
            let decision =
                get_truthy_str(args, "decision").or_else(|| get_non_null_str(args, "outcome"));
            apply_risk(
                &mut meta,
                &[
                    ("Worker", get_non_null_str(args, "title")),
                    ("Objective", get_non_null_str(args, "brief")),
                    ("Recommendation", get_non_null_str(args, "recommendation")),
                    ("Assignment", get_non_null_str(args, "assignment_id")),
                    ("Result revision", get_non_null_str(args, "result_revision")),
                    ("Decision", decision),
                    ("Report", get_non_null_str(args, "report_turn_id")),
                    ("Evidence", get_non_null_str(args, "note")),
                    ("Checkpoint to integrate", get_non_null_str(args, "checkpoint_sha")),
                ],
                "Independent project work under the current request; publication uses existing verification gates.",
            );
        }
        _ => {
            let pretty = serde_json::to_string_pretty(&fn_args_val)
                .map_err(|e| RpcError::value(format!("arguments not JSON serializable: {e}")))?;
            apply_risk(&mut meta, &[("Arguments", Some(pretty))], "");
        }
    }

    Ok(Value::Object(meta))
}

pub fn enrich_file_recovery(payload: &Value) -> Value {
    let mut meta = payload
        .get("approval_meta")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let unknown = payload
        .get("unknown")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let fn_args = payload
        .get("fn_args")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let mut parts = Vec::new();
    for (idx, row) in unknown.iter().enumerate() {
        let Some(arr) = row.as_array() else {
            continue;
        };
        let kind = arr.get(1).and_then(Value::as_str).unwrap_or("");
        let producer = arr.get(2).map(py_str).unwrap_or_default();
        let operation = arr.get(3).map(py_str).unwrap_or_default();
        let reason = arr.get(5).and_then(Value::as_str).unwrap_or("");
        let explanation = match reason {
            "missing_evidence" => "The saved publication receipt is missing.",
            "evidence_conflict" => "Saved evidence does not match the current file or project.",
            "unsupported" => "This operation has no supported publication proof.",
            _ => "Publication could not be established.",
        };
        let prod_label = if kind == "invocation" {
            "invocation"
        } else {
            "Turn"
        };
        parts.push(format!(
            "Earlier write {}: {explanation}\nOperation: {operation}\nProducing {prod_label}: {producer}",
            idx + 1
        ));
    }
    let pretty_args = serde_json::to_string_pretty(&fn_args).unwrap_or_else(|_| "{}".into());
    apply_risk(
        &mut meta,
        &[
            ("Unresolved earlier writes", Some(parts.join("\n\n"))),
            ("Requested new write", Some(pretty_args)),
        ],
        "Earlier writes may already have taken effect. Approving permits only this new write, which may duplicate or replace earlier work; it does not resolve or replay the earlier operation.",
    );
    Value::Object(meta)
}
