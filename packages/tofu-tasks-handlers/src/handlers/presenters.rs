use crate::error::RpcResult;
use crate::tool_display::short_url;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

const GIB: f64 = 1_073_741_824.0;
const LISTED_DIAGNOSTICS: usize = 16;
const LISTED_SEARCH_ROWS: usize = 12;
const LISTED_AUDIT_ROWS: usize = 16;
const MAX_PAPER_EDITS: usize = 20;

fn value_is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n
            .as_i64()
            .map_or_else(|| n.as_f64().is_some_and(|f| f != 0.0), |i| i != 0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn value_to_py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn format_commas_usize(n: usize) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, b) in bytes.iter().enumerate() {
        if idx > 0 && (bytes.len() - idx) % 3 == 0 {
            out.push(',');
        }
        out.push(*b as char);
    }
    out
}

fn format_commas_i64(n: i64) -> String {
    if n < 0 {
        format!("-{}", format_commas_usize(n.unsigned_abs() as usize))
    } else {
        format_commas_usize(n as usize)
    }
}

fn take_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

// ── Browser badge computation ────────────────────────────────

pub fn compute_browser_badge(
    fn_name: &str,
    display_text: &str,
    chars: usize,
    is_screenshot: bool,
    has_typed_error: bool,
) -> Value {
    static LIST_TABS_RE: OnceLock<Regex> = OnceLock::new();
    static FAIL_HEAD_RE: OnceLock<Regex> = OnceLock::new();
    static ERR_HEAD_RE: OnceLock<Regex> = OnceLock::new();
    static DEVTOOLS_RE: OnceLock<Regex> = OnceLock::new();
    static COOKIES_RE: OnceLock<Regex> = OnceLock::new();
    static HISTORY_RE: OnceLock<Regex> = OnceLock::new();

    let mut badge: Option<String> = None;
    let mut snippet: Option<String> = None;

    let ok_or_error = |label_ok: &str, label_fail: &str| -> String {
        if has_typed_error {
            return label_fail.to_string();
        }
        let head = take_chars(display_text, 80);
        let re = FAIL_HEAD_RE.get_or_init(|| {
            Regex::new(r"(?i)^\s*(?:error\b|no clear match\b|timeout\b|[\w .]*\bfailed\b|[\w .]*\berror\b)").unwrap()
        });
        if re.is_match(&head) {
            label_fail.to_string()
        } else {
            label_ok.to_string()
        }
    };

    match fn_name {
        "browser_list_tabs" => {
            if has_typed_error {
                badge = Some("error".to_string());
            } else {
                let re = LIST_TABS_RE.get_or_init(|| Regex::new(r"\((\d+) total\)").unwrap());
                let head = take_chars(display_text, 200);
                badge = Some(match re.captures(&head).and_then(|c| c.get(1)) {
                    Some(m) => format!("{} tabs", m.as_str()),
                    None => "tabs".to_string(),
                });
                snippet = Some(take_chars(display_text, 150).replace('\n', " "));
            }
        }
        "browser_read_page" | "browser_research_page" => {
            badge = Some(if has_typed_error {
                "error".to_string()
            } else {
                format!("{} chars", format_commas_usize(chars))
            });
        }
        "browser_screenshot" | "browser_preview_page" => {
            badge = Some(if is_screenshot { "captured" } else { "failed" }.to_string());
        }
        "browser_devtools" => {
            let err_re = ERR_HEAD_RE.get_or_init(|| Regex::new(r"(?i)^\s*error\b").unwrap());
            if has_typed_error || err_re.is_match(&take_chars(display_text, 80)) {
                badge = Some("error".to_string());
            } else {
                let dt_re = DEVTOOLS_RE.get_or_init(|| Regex::new(r"^DevTools ([a-z_]+)").unwrap());
                let head = take_chars(display_text, 100);
                badge = Some(match dt_re.captures(&head).and_then(|c| c.get(1)) {
                    Some(m) => m.as_str().replace('_', " "),
                    None => "devtools".to_string(),
                });
            }
        }
        "browser_get_cookies" => {
            if has_typed_error {
                badge = Some("error".to_string());
            } else {
                let re = COOKIES_RE.get_or_init(|| Regex::new(r"(\d+) cookies?").unwrap());
                let head = take_chars(display_text, 200);
                badge = Some(match re.captures(&head).and_then(|c| c.get(1)) {
                    Some(m) => format!("{} cookies", m.as_str()),
                    None => "done".to_string(),
                });
            }
        }
        "browser_get_history" => {
            if has_typed_error {
                badge = Some("error".to_string());
            } else {
                let re = HISTORY_RE.get_or_init(|| Regex::new(r"(\d+) results?").unwrap());
                let head = take_chars(display_text, 200);
                badge = Some(match re.captures(&head).and_then(|c| c.get(1)) {
                    Some(m) => format!("{} results", m.as_str()),
                    None => "done".to_string(),
                });
            }
        }
        "browser_site" => badge = Some(ok_or_error("site", "error")),
        "browser_execute_js" => badge = Some(ok_or_error("ok", "error")),
        "browser_click" | "browser_menu_click" => badge = Some(ok_or_error("clicked", "failed")),
        "browser_scroll" => badge = Some(ok_or_error("scrolled", "error")),
        "browser_type" => badge = Some(ok_or_error("typed", "failed")),
        "browser_press_key" => badge = Some(ok_or_error("sent", "failed")),
        "browser_check" => badge = Some(ok_or_error("set", "failed")),
        "browser_select_option" => badge = Some(ok_or_error("selected", "failed")),
        "browser_fill_form" => badge = Some(ok_or_error("filled", "failed")),
        "browser_close_tab" => badge = Some(ok_or_error("closed", "failed")),
        "browser_navigate" => badge = Some(ok_or_error("done", "failed")),
        _ => {}
    }

    json!({
        "badge": badge,
        "snippet": snippet,
    })
}

// ── LocalServe formatters ────────────────────────────────────

fn fmt_gib(v: Option<&Value>) -> String {
    match v {
        Some(Value::Number(n)) => n
            .as_f64()
            .map(|f| format!("{:.1}", f / GIB))
            .unwrap_or_else(|| "?".to_string()),
        _ => "?".to_string(),
    }
}

pub fn local_serve_fmt_hardware(hw: &Value) -> String {
    let map = hw.as_object();
    let gpus = map
        .and_then(|m| m.get("gpus"))
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty());
    let gpu_txt = if let Some(gpu_list) = gpus {
        gpu_list
            .iter()
            .map(|g| {
                let go = g.as_object();
                let idx = go
                    .and_then(|o| o.get("index"))
                    .map(value_to_py_str)
                    .unwrap_or_else(|| "?".to_string());
                let name = go
                    .and_then(|o| o.get("name"))
                    .map(value_to_py_str)
                    .unwrap_or_else(|| "?".to_string());
                format!(
                    "GPU{} {}（显存 {}/{} GiB 可用）",
                    idx,
                    name,
                    fmt_gib(go.and_then(|o| o.get("vram_free_bytes"))),
                    fmt_gib(go.and_then(|o| o.get("vram_total_bytes")))
                )
            })
            .collect::<Vec<_>>()
            .join("；")
    } else {
        "未检测到 NVIDIA GPU（将走 CPU/llama.cpp 路线）".to_string()
    };
    format!(
        "{}；内存可用 {} GiB；磁盘可用 {} GiB",
        gpu_txt,
        fmt_gib(map.and_then(|m| m.get("ram_available_bytes"))),
        fmt_gib(map.and_then(|m| m.get("disk_free_bytes")))
    )
}

pub fn local_serve_fmt_prepare(result: &Value) -> String {
    let Some(map) = result.as_object() else {
        return "本地部署预检失败（? 阶段）：未知原因".to_string();
    };
    if !map.get("ok").is_some_and(value_is_truthy) {
        let stage = map
            .get("stage")
            .map(value_to_py_str)
            .unwrap_or_else(|| "?".to_string());
        let err = map
            .get("error")
            .map(value_to_py_str)
            .unwrap_or_else(|| "未知原因".to_string());
        return format!("本地部署预检失败（{stage} 阶段）：{err}");
    }
    let plan = map.get("plan").and_then(Value::as_object);
    let insp = map.get("inspection").and_then(Value::as_object);
    let served = plan
        .and_then(|p| p.get("served_name"))
        .filter(|v| value_is_truthy(v))
        .or_else(|| insp.and_then(|i| i.get("path")))
        .map(value_to_py_str)
        .unwrap_or_else(|| "None".to_string());
    let fmt_s = insp
        .and_then(|i| i.get("format"))
        .map(value_to_py_str)
        .unwrap_or_else(|| "None".to_string());
    let arch = insp
        .and_then(|i| i.get("architecture"))
        .filter(|v| value_is_truthy(v))
        .map(value_to_py_str)
        .unwrap_or_else(|| "未知架构".to_string());
    let engine = plan
        .and_then(|p| p.get("engine"))
        .map(value_to_py_str)
        .unwrap_or_else(|| "None".to_string());
    let tier = plan
        .and_then(|p| p.get("tier"))
        .map(value_to_py_str)
        .unwrap_or_else(|| "None".to_string());
    let base_url = plan
        .and_then(|p| p.get("base_url"))
        .map(value_to_py_str)
        .unwrap_or_else(|| "None".to_string());
    let argv: Vec<String> = plan
        .and_then(|p| p.get("argv"))
        .and_then(Value::as_array)
        .map(|a| a.iter().map(value_to_py_str).collect())
        .unwrap_or_default();

    let mut lines = vec![
        "预检完成，推荐方案如下：".to_string(),
        format!("模型：{served}（{fmt_s}，{arch}）"),
        format!(
            "硬件：{}",
            local_serve_fmt_hardware(map.get("hardware").unwrap_or(&Value::Null))
        ),
        format!("引擎：{engine}（资源档位 {tier}）"),
        format!("端点：{base_url}"),
        format!("启动命令：{}", argv.join(" ")),
    ];
    if let Some(notes) = plan.and_then(|p| p.get("notes")).and_then(Value::as_array) {
        for note in notes {
            lines.push(format!("说明：{}", value_to_py_str(note)));
        }
    }
    if let Some(degrade) = plan
        .and_then(|p| p.get("degrade"))
        .and_then(Value::as_array)
    {
        let deg_notes: Vec<String> = degrade
            .iter()
            .filter_map(|d| {
                d.as_object()
                    .and_then(|o| o.get("note"))
                    .filter(|v| value_is_truthy(v))
                    .map(value_to_py_str)
            })
            .collect();
        if !deg_notes.is_empty() {
            lines.push(format!("OOM 兜底链：{}", deg_notes.join(" → ")));
        }
    }
    lines.push("用户确认后调用 local_serve_deploy 开始部署（会安装引擎并启动服务）。".to_string());
    lines.join("\n")
}

fn tier_label(raw: Option<&Value>) -> String {
    match raw.and_then(Value::as_str) {
        Some("comfortable") => "轻松运行".to_string(),
        Some("tight") => "刚好能跑".to_string(),
        Some("extreme") => "极限运行".to_string(),
        Some("cpu") => "CPU 慢速".to_string(),
        _ => raw
            .map(value_to_py_str)
            .unwrap_or_else(|| "None".to_string()),
    }
}

pub fn local_serve_fmt_candidate(rank: usize, cand: &Value) -> String {
    let map = cand.as_object();
    let best = map.and_then(|m| m.get("best")).and_then(Value::as_object);
    let download = best
        .and_then(|b| b.get("download"))
        .and_then(Value::as_object);
    let mut lines = vec![
        format!(
            "{}. {}（约 {}B 参数）— {}",
            rank,
            map.and_then(|m| m.get("display"))
                .map(value_to_py_str)
                .unwrap_or_else(|| "None".to_string()),
            map.and_then(|m| m.get("params_b"))
                .map(value_to_py_str)
                .unwrap_or_else(|| "None".to_string()),
            tier_label(map.and_then(|m| m.get("tier")))
        ),
        format!(
            "   变体 {} · 引擎 {} · 权重约 {} GiB",
            best.and_then(|b| b.get("variant"))
                .map(value_to_py_str)
                .unwrap_or_else(|| "None".to_string()),
            best.and_then(|b| b.get("engine"))
                .map(value_to_py_str)
                .unwrap_or_else(|| "None".to_string()),
            fmt_gib(best.and_then(|b| b.get("weight_bytes")))
        ),
        format!(
            "   下载：{}",
            download
                .and_then(|d| d.get("hf_cmd"))
                .map(value_to_py_str)
                .unwrap_or_else(|| "?".to_string())
        ),
    ];
    if let Some(ms) = download
        .and_then(|d| d.get("modelscope_cmd"))
        .filter(|v| value_is_truthy(v))
    {
        lines.push(format!("   国内镜像：{}", value_to_py_str(ms)));
    }
    if let Some(note) = map
        .and_then(|m| m.get("note"))
        .filter(|v| value_is_truthy(v))
    {
        lines.push(format!("   {}", value_to_py_str(note)));
    }
    lines.join("\n")
}

pub fn local_serve_fmt_recommend(result: &Value) -> String {
    let map = result.as_object();
    let mut lines = vec![format!(
        "硬件：{}",
        local_serve_fmt_hardware(map.and_then(|m| m.get("hardware")).unwrap_or(&Value::Null))
    )];
    let candidates = map
        .and_then(|m| m.get("candidates"))
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty());
    if let Some(cands) = candidates {
        lines.push("推荐（按适配度排序）：".to_string());
        for (i, c) in cands.iter().enumerate() {
            lines.push(local_serve_fmt_candidate(i + 1, c));
        }
    } else {
        lines.push("目录中没有模型能在本机硬件上运行。".to_string());
    }
    if let Some(alt) = map
        .and_then(|m| m.get("cloud_alternative"))
        .and_then(Value::as_object)
    {
        let pricing = alt.get("pricing").and_then(Value::as_object);
        lines.push(format!(
            "云端替代：{} — {}。API 价格约 ${}/${} 每百万 token（输入/输出），在 设置→服务商→从模板添加→DeepSeek 接入即可。",
            alt.get("display").map(value_to_py_str).unwrap_or_else(|| "None".to_string()),
            alt.get("reason").map(value_to_py_str).unwrap_or_else(|| "None".to_string()),
            pricing.and_then(|p| p.get("input")).map(value_to_py_str).unwrap_or_else(|| "None".to_string()),
            pricing.and_then(|p| p.get("output")).map(value_to_py_str).unwrap_or_else(|| "None".to_string()),
        ));
    }
    lines.push(
        "用户选定模型后：先给出下载命令，下载完成后用 local_serve_prepare 检查路径并生成部署计划。"
            .to_string(),
    );
    lines.join("\n")
}

fn status_label(raw: Option<&Value>) -> String {
    match raw.and_then(Value::as_str) {
        Some("planned") => "已规划".to_string(),
        Some("installing") => "安装引擎中".to_string(),
        Some("starting") => "启动中".to_string(),
        Some("running") => "运行中".to_string(),
        Some("stopped") => "已停止".to_string(),
        Some("failed") => "失败".to_string(),
        _ => raw
            .map(value_to_py_str)
            .unwrap_or_else(|| "None".to_string()),
    }
}

pub fn local_serve_fmt_instance(row: &Value) -> String {
    let map = row.as_object();
    let mut lines = vec![
        format!(
            "实例 {}：{}",
            map.and_then(|m| m.get("id"))
                .map(value_to_py_str)
                .unwrap_or_else(|| "None".to_string()),
            status_label(map.and_then(|m| m.get("status")))
        ),
        format!(
            "  引擎 {} · 模型 {}",
            map.and_then(|m| m.get("engine"))
                .map(value_to_py_str)
                .unwrap_or_else(|| "None".to_string()),
            map.and_then(|m| m.get("served_name"))
                .filter(|v| value_is_truthy(v))
                .or_else(|| map.and_then(|m| m.get("model_path")))
                .map(value_to_py_str)
                .unwrap_or_else(|| "None".to_string()),
        ),
    ];
    if let Some(url) = map
        .and_then(|m| m.get("base_url"))
        .filter(|v| value_is_truthy(v))
    {
        lines.push(format!("  端点 {}", value_to_py_str(url)));
    }
    if let Some(pid) = map
        .and_then(|m| m.get("provider_id"))
        .filter(|v| value_is_truthy(v))
    {
        lines.push(format!(
            "  已注册为模型提供商（{}），可在模型选择器中直接选用",
            value_to_py_str(pid)
        ));
    }
    if let Some(err) = map
        .and_then(|m| m.get("last_error"))
        .filter(|v| value_is_truthy(v))
    {
        lines.push(format!("  最近错误：{}", value_to_py_str(err)));
    }
    lines.join("\n")
}

pub fn local_serve_fmt_status(result: &Value) -> String {
    let Some(map) = result.as_object() else {
        return "查询失败：未知实例".to_string();
    };
    if !map.get("ok").is_some_and(value_is_truthy) {
        return format!(
            "查询失败：{}",
            map.get("error")
                .map(value_to_py_str)
                .unwrap_or_else(|| "未知实例".to_string())
        );
    }
    let mut lines = vec![local_serve_fmt_instance(result)];
    let status = map.get("status").and_then(Value::as_str).unwrap_or("");
    if status == "running" {
        lines.push(format!(
            "  进程存活：{}；/models 应答：{}",
            if map.get("pid_alive").is_some_and(value_is_truthy) {
                "是"
            } else {
                "否"
            },
            if map.get("serving").is_some_and(value_is_truthy) {
                "正常"
            } else {
                "异常"
            }
        ));
    }
    if let Some(diag) = map.get("diagnosis").and_then(Value::as_object) {
        lines.push(format!(
            "诊断（{}）：{}",
            diag.get("kind")
                .map(value_to_py_str)
                .unwrap_or_else(|| "None".to_string()),
            diag.get("summary")
                .map(value_to_py_str)
                .unwrap_or_else(|| "None".to_string())
        ));
        if let Some(sugs) = diag.get("suggestions").and_then(Value::as_array) {
            for s in sugs {
                lines.push(format!("  · {}", value_to_py_str(s)));
            }
        }
        lines.push(format!(
            "  重试部署是否有意义：{}",
            if diag.get("retryable").is_some_and(value_is_truthy) {
                "是"
            } else {
                "否"
            }
        ));
    }
    if let Some(tail) = map
        .get("log_tail")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        if matches!(status, "failed" | "installing" | "starting") {
            let chars: Vec<char> = tail.chars().collect();
            let start = chars.len().saturating_sub(1200);
            let slice: String = chars[start..].iter().collect();
            lines.push(format!("日志尾部：\n{slice}"));
        }
    }
    lines.join("\n")
}

// ── Paper build / citations / quality / edits ────────────────

pub fn paper_resolve_document_match(
    documents: &[Value],
    selected: Option<&Value>,
    path: &str,
) -> Value {
    if !path.is_empty() {
        let suffix = format!("/{path}");
        let candidates: Vec<&Value> = documents
            .iter()
            .filter(|doc| {
                let Some(o) = doc.as_object() else {
                    return false;
                };
                if o.get("source").and_then(Value::as_str) != Some("local") {
                    return false;
                }
                let dp = o.get("path").and_then(Value::as_str).unwrap_or("");
                let mf = o.get("main_file").and_then(Value::as_str).unwrap_or("");
                dp == path || mf == path || dp.ends_with(&suffix)
            })
            .collect();
        if candidates.len() == 1 {
            return json!({"document": candidates[0], "error": Value::Null});
        }
        if candidates.is_empty() {
            if let Some(sel) = selected {
                if sel
                    .as_object()
                    .and_then(|o| o.get("source"))
                    .and_then(Value::as_str)
                    == Some("local")
                {
                    return json!({"document": sel, "error": Value::Null});
                }
            }
        }
        return json!({
            "document": Value::Null,
            "error": format!(
                "没有找到与 `{path}` 匹配的唯一论文文档（候选 {} 个）。请用发现列表中的相对路径重试。",
                documents.len()
            ),
        });
    }
    if let Some(sel) = selected.filter(|v| value_is_truthy(v)) {
        return json!({"document": sel, "error": Value::Null});
    }
    if documents.len() == 1 {
        return json!({"document": documents[0], "error": Value::Null});
    }
    if documents.is_empty() {
        return json!({
            "document": Value::Null,
            "error": "这个会话还没有可编译的 TeX 论文项目。请先把包含 \\documentclass 的项目目录挂载为会话项目，或让用户在预览面板中选择主文档。",
        });
    }
    let listing: Vec<String> = documents
        .iter()
        .take(8)
        .map(|doc| {
            let o = doc.as_object();
            let p = o
                .and_then(|m| m.get("path"))
                .filter(|v| value_is_truthy(v))
                .or_else(|| o.and_then(|m| m.get("label")))
                .map(value_to_py_str)
                .unwrap_or_else(|| "None".to_string());
            let r = o
                .and_then(|m| m.get("project_root"))
                .filter(|v| value_is_truthy(v))
                .or_else(|| o.and_then(|m| m.get("source")))
                .map(value_to_py_str)
                .unwrap_or_else(|| "None".to_string());
            format!("  - `{p}`（{r}）")
        })
        .collect();
    json!({
        "document": Value::Null,
        "error": format!(
            "发现 {} 个候选论文文档，无法自动选择。请用 path 参数指定其一：\n{}",
            documents.len(),
            listing.join("\n")
        ),
    })
}

pub fn paper_fmt_diagnostics(diagnostics: &[Value]) -> String {
    if diagnostics.is_empty() {
        return "无诊断信息。".to_string();
    }
    let errors: Vec<&Value> = diagnostics
        .iter()
        .filter(|d| {
            d.as_object()
                .and_then(|o| o.get("severity"))
                .and_then(Value::as_str)
                == Some("error")
        })
        .collect();
    let warnings: Vec<&Value> = diagnostics
        .iter()
        .filter(|d| {
            d.as_object()
                .and_then(|o| o.get("severity"))
                .and_then(Value::as_str)
                == Some("warning")
        })
        .collect();
    let note = if diagnostics.len() > LISTED_DIAGNOSTICS {
        format!("（仅列出前 {LISTED_DIAGNOSTICS} 条）")
    } else {
        String::new()
    };
    let mut lines = vec![format!(
        "错误 {} 条，警告 {} 条{}：",
        errors.len(),
        warnings.len(),
        note
    )];
    for row in errors.into_iter().chain(warnings).take(LISTED_DIAGNOSTICS) {
        let Some(o) = row.as_object() else {
            continue;
        };
        let mut where_s = o
            .get("file")
            .filter(|v| value_is_truthy(v))
            .map(value_to_py_str)
            .unwrap_or_else(|| "?".to_string());
        if let Some(line) = o
            .get("line")
            .filter(|v| value_is_truthy(v))
            .and_then(Value::as_i64)
        {
            where_s.push_str(&format!(":{line}"));
        }
        let sev = o.get("severity").and_then(Value::as_str).unwrap_or("");
        let msg = take_chars(o.get("message").and_then(Value::as_str).unwrap_or(""), 300);
        let code = o.get("code").map(value_to_py_str).unwrap_or_default();
        lines.push(format!("  [{sev}] {where_s} {msg}（{code}）"));
    }
    lines.join("\n")
}

pub fn paper_receipt_verdict(receipt: &Value, log_tail_text: Option<&str>, pages: i64) -> String {
    let Some(map) = receipt.as_object() else {
        return String::new();
    };
    let status = map.get("status").and_then(Value::as_str).unwrap_or("");
    let started = map.get("started_at").and_then(Value::as_f64).unwrap_or(0.0);
    let completed = map
        .get("completed_at")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let duration = (completed - started) / 1000.0;
    let header = match status {
        "success" => "编译成功 ✓".to_string(),
        "failed" => "编译失败 ✗".to_string(),
        "cancelled" => "编译已取消".to_string(),
        other => format!("编译状态：{other}"),
    };
    let engine = map
        .get("engine")
        .filter(|v| value_is_truthy(v))
        .map(value_to_py_str)
        .unwrap_or_else(|| "?".to_string());
    let main_file = map
        .get("main_file")
        .filter(|v| value_is_truthy(v))
        .map(value_to_py_str)
        .unwrap_or_else(|| "?".to_string());
    let diags = map
        .get("diagnostics")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut lines = vec![
        format!("{header}（引擎 {engine}，耗时 {duration:.1}s，主文件 {main_file}）"),
        paper_fmt_diagnostics(diags),
    ];
    if status == "failed" {
        if let Some(tail) = log_tail_text.filter(|s| !s.is_empty()) {
            lines.push(format!("build.log 尾部：\n{tail}"));
        }
        lines.push(
            "请按上面的 file:line 定位并修复全部错误，然后重新调用 paper_build 验证，直到编译成功。"
                .to_string(),
        );
    } else if status == "success" {
        let bid = take_chars(
            map.get("build_id").and_then(Value::as_str).unwrap_or(""),
            12,
        );
        let pages_note = if pages > 0 {
            format!("，共 {pages} 页")
        } else {
            String::new()
        };
        lines.push(format!(
            "PDF 已发布（build_id {bid}{pages_note}）。引用/参考文献警告建议一并处理。"
        ));
    }
    lines.join("\n")
}

pub fn paper_layout_verdict(report: &Value) -> String {
    let Some(map) = report.as_object() else {
        return "最近一次构建没有可用的版面信息（缺 SyncTeX 产物）；请重新编译。".to_string();
    };
    let pages = map.get("pages").and_then(Value::as_i64).unwrap_or(0);
    if pages <= 0 {
        return "最近一次构建没有可用的版面信息（缺 SyncTeX 产物）；请重新编译。".to_string();
    }
    let bid = take_chars(
        map.get("build_id").and_then(Value::as_str).unwrap_or(""),
        12,
    );
    let mut lines = vec![format!("共 {pages} 页（build_id {bid}）")];
    let sections = map
        .get("sections")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if !sections.is_empty() {
        lines.push("章节页码（file:line → 页）:".to_string());
        for row in sections.iter().take(24) {
            if let Some(o) = row.as_object() {
                let page = o.get("page").and_then(Value::as_i64).unwrap_or(0);
                let level = o.get("level").and_then(Value::as_str).unwrap_or("");
                let title = o
                    .get("title")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("(无标题)");
                let file = o.get("file").and_then(Value::as_str).unwrap_or("");
                let line = o.get("line").and_then(Value::as_i64).unwrap_or(0);
                lines.push(format!("  p.{page:<4} {level} {title}（{file}:{line}）"));
            }
        }
        if sections.len() > 24 {
            lines.push(format!("  …共 {} 个章节", sections.len()));
        }
    }
    if let Some(end) = map.get("end").and_then(Value::as_object) {
        if let Some(fp) = end.get("fullness_page").and_then(Value::as_f64) {
            let end_page = end.get("page").and_then(Value::as_i64).unwrap_or(0);
            let mut line = format!("末页（第 {end_page} 页）填充度：整页 {:.0}%", fp * 100.0);
            if let Some(ft) = end.get("fullness_text").and_then(Value::as_f64) {
                line.push_str(&format!("，正文区 {:.0}%", ft * 100.0));
            }
            lines.push(line);
        }
    }
    lines.push("需要压缩页数时：优先缩短跨页最多的章节，然后调用 paper_build 复验。".to_string());
    lines.join("\n")
}

pub fn paper_import_verdict(result: &Value) -> String {
    let Some(map) = result.as_object() else {
        return String::new();
    };
    let files = map.get("files").and_then(Value::as_i64).unwrap_or(0);
    let bytes = map.get("bytes").and_then(Value::as_f64).unwrap_or(0.0);
    let dir = map.get("directory").and_then(Value::as_str).unwrap_or("");
    let mut lines = vec![format!(
        "已导入 arXiv 源码：{files} 个文件（{:.1} KiB）→ `{dir}/`",
        bytes / 1024.0
    )];
    if let Some(skipped) = map
        .get("skipped")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        lines.push(format!(
            "跳过 {} 个非常规条目（链接/特殊文件）。",
            skipped.len()
        ));
    }
    if let Some(doc) = map.get("document").and_then(Value::as_object) {
        let mf = doc
            .get("main_file")
            .filter(|v| value_is_truthy(v))
            .or_else(|| doc.get("path"))
            .map(value_to_py_str)
            .unwrap_or_default();
        lines.push(format!(
            "已选中主文档 `{mf}`；现在可以阅读/修改源码，并用 paper_build 编译验证。"
        ));
    } else if let Some(cands) = map
        .get("candidates")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let formatted: Vec<String> = cands
            .iter()
            .take(4)
            .map(|p| format!("`{}`", value_to_py_str(p)))
            .collect();
        lines.push(format!(
            "候选主文档：{}。用 paper_build 的 path 参数指定其一。",
            formatted.join("、")
        ));
    } else {
        lines.push("压缩包内没有 \\documentclass 主文档；该论文可能是 PDF-only 投稿。".to_string());
    }
    lines.join("\n")
}

pub fn paper_build_error_text(is_storage: bool, code: &str, message: &str) -> String {
    if is_storage {
        return format!("论文构建存储暂不可用（{code}）：{message}");
    }
    let hint = match code {
        "project_root" => "请先为会话挂载包含 TeX 项目的目录。",
        "source_path" => "源文件路径不可用或不在会话项目内。",
        "main_ambiguous" => "主文档不唯一，请用 path 参数明确指定。",
        "build_busy" => "构建队列正忙，请稍后重试。",
        "build_stopped" => "构建服务正在停止，请稍后重试。",
        "desktop_unavailable" => "远程桌面构建当前不可用。",
        "overleaf_capability" => "Overleaf 项目缺少编译能力，请检查绑定。",
        "arxiv_unavailable" => "arXiv 源不可用；检查 ID 或稍后重试。",
        "arxiv_source_unavailable" => "该论文没有可下载的 TeX 源码（PDF-only）。",
        "archive_invalid" => "仅支持 .zip/.tar/.tar.gz 源码包。",
        "archive_limit" => "源码包超出大小上限。",
        "archive_empty" => "源码包内没有可用文件。",
        _ => "",
    };
    format!("无法编译：{message}。{hint}")
}

pub fn paper_citations_error_text(is_storage: bool, code: &str, message: &str) -> String {
    if is_storage {
        return format!("引用存储暂不可用（{code}）：{message}");
    }
    let hint = match code {
        "citation_backend" => "文献服务（OpenAlex/Crossref）暂不可用，请稍后重试。",
        "citation_cursor" => "请使用上次审计返回的 cursor；重新开始时省略该参数。",
        "citation_source_changed" => "文稿或文献表已变化，请省略 cursor 从头核验新版本。",
        "citation_query" => "请检查标识符或检索词（DOI / OpenAlex ID / arXiv ID）。",
        "citation_not_found" => {
            "该标识符在公开索引中不存在；请用 paper_cite_search 重新检索真实文献。"
        }
        "invalid_key" => "引用键仅允许字母数字与 :_./-，最长 64 字符。",
        "anchor_not_found" => "锚点未命中：请提供在文件中出现的原文片段。",
        "anchor_ambiguous" => "锚点不唯一：请提供更长的原文片段。",
        "bib_limit" => ".bib 已达上限（4096 条 / 4 MiB）；请拆分子库。",
        "bibtex_invalid" => "获取到的 BibTeX 无法解析，请重试或换用 DOI。",
        "source_path" => "目标路径不可用或不在会话项目内。",
        "source_limit" => "源文件超出读取预算。",
        "write_failed" => "日志化写入失败；修改未生效，可重试。",
        _ => "",
    };
    format!("无法完成引用操作：{message}。{hint}")
}

pub fn paper_citations_format_search(works: &[Value]) -> String {
    if works.is_empty() {
        return "未检索到匹配文献（OpenAlex）。请更换关键词重试；严禁凭空编造参考文献。"
            .to_string();
    }
    let mut lines = vec![format!("检索到 {} 篇真实文献（OpenAlex）：", works.len())];
    for work in works.iter().take(LISTED_SEARCH_ROWS) {
        let Some(w) = work.as_object() else {
            continue;
        };
        let authors_vec: Vec<String> = w
            .get("authors")
            .and_then(Value::as_array)
            .map(|a| a.iter().take(3).map(value_to_py_str).collect())
            .unwrap_or_default();
        let authors = if authors_vec.is_empty() {
            "未知作者".to_string()
        } else {
            authors_vec.join("、")
        };
        let flags = if w.get("is_retracted").is_some_and(value_is_truthy) {
            "　⚠ 已撤稿！禁止引用"
        } else {
            ""
        };
        let key = w.get("bibtex_key").and_then(Value::as_str).unwrap_or("");
        let title = w
            .get("title")
            .filter(|v| value_is_truthy(v))
            .map(value_to_py_str)
            .unwrap_or_else(|| "(无标题)".to_string());
        let year = w
            .get("year")
            .filter(|v| value_is_truthy(v))
            .map(value_to_py_str)
            .unwrap_or_else(|| "?".to_string());
        let venue = w
            .get("venue")
            .filter(|v| value_is_truthy(v))
            .map(value_to_py_str)
            .unwrap_or_else(|| "未知出处".to_string());
        let cited = w.get("cited_by_count").and_then(Value::as_i64).unwrap_or(0);
        let doi = w
            .get("doi")
            .filter(|v| value_is_truthy(v))
            .map(value_to_py_str)
            .unwrap_or_else(|| "无".to_string());
        let oa = w
            .get("openalex_id")
            .filter(|v| value_is_truthy(v))
            .map(value_to_py_str)
            .unwrap_or_else(|| "无".to_string());
        lines.push(format!(
            "  - `{key}` {title}（{year}，{venue}，被引 {cited}）{flags}\n    作者：{authors}；DOI：`{doi}`；OpenAlex：`{oa}`"
        ));
    }
    lines.push(
        "用 paper_cite_insert 并传入所选文献的 doi 插入引用；键名建议用列出的 bibtex_key。绝不要手写参考文献条目。"
            .to_string(),
    );
    lines.join("\n")
}

fn citation_status_label(status: &str) -> &str {
    match status {
        "verified" => "✓ 已核实",
        "mismatch" => "✗ 元数据不符",
        "not_found" => "✗ 疑似幻觉（OpenAlex 未找到）",
        "retracted" => "⚠ 已撤稿",
        "skipped" => "– 跳过",
        other => other,
    }
}

pub fn paper_citations_format_audit(report: &Value) -> Value {
    let Some(map) = report.as_object() else {
        return json!({"content": "文档根目录下没有 .tex/.bib 文件可审计。", "status": "error"});
    };
    let bib_files = map
        .get("bib_files")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let tex_files = map
        .get("tex_files")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if bib_files.is_empty() && tex_files.is_empty() {
        return json!({"content": "文档根目录下没有 .tex/.bib 文件可审计。", "status": "error"});
    }
    let rows = map
        .get("verifications")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut counts: HashMap<String, usize> = HashMap::new();
    for row in rows {
        if let Some(st) = row
            .as_object()
            .and_then(|o| o.get("status"))
            .and_then(Value::as_str)
        {
            *counts.entry(st.to_string()).or_insert(0) += 1;
        }
    }
    let entries_total = map
        .get("entries_total")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let coverage = map.get("coverage").and_then(Value::as_object);
    let cov_start = coverage
        .and_then(|c| c.get("start"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cov_end = coverage
        .and_then(|c| c.get("end"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let source_digest = map
        .get("source_digest")
        .and_then(Value::as_str)
        .unwrap_or("");
    let c_ver = counts.get("verified").copied().unwrap_or(0);
    let c_mis = counts.get("mismatch").copied().unwrap_or(0);
    let c_nf = counts.get("not_found").copied().unwrap_or(0);
    let c_ret = counts.get("retracted").copied().unwrap_or(0);
    let c_skip = counts.get("skipped").copied().unwrap_or(0);

    let mut lines = vec![
        format!(
            "引用审计：{} 个 .bib 文件 / {entries_total} 条条目，{} 个 .tex 文件。",
            bib_files.len(),
            tex_files.len()
        ),
        format!(
            "OpenAlex 核验：已核实 {c_ver}，元数据不符 {c_mis}，疑似幻觉 {c_nf}，已撤稿 {c_ret}，跳过 {c_skip}。"
        ),
        format!("本批范围：[{cov_start}, {cov_end}) / {entries_total}；source_digest: {source_digest}"),
    ];
    if let Some(nc) = map
        .get("next_cursor")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!(
            "继续核验：再次调用 paper_citation_audit，沿用 path，传入 cursor。\nnext_cursor: {nc}"
        ));
    }
    if let Some(rc) = map
        .get("retry_cursor")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!(
            "本批有未核验条目，服务恢复后用此 cursor 重试本批。\nretry_cursor: {rc}"
        ));
    }
    let mut shown = 0usize;
    for row in rows {
        let Some(ro) = row.as_object() else {
            continue;
        };
        let st = ro.get("status").and_then(Value::as_str).unwrap_or("");
        if st == "verified" && rows.len() > LISTED_AUDIT_ROWS {
            continue;
        }
        let evidence = ro.get("evidence").and_then(Value::as_object);
        let detail = if matches!(st, "mismatch" | "retracted") {
            let mt = take_chars(
                &evidence
                    .and_then(|e| e.get("matched_title"))
                    .filter(|v| value_is_truthy(v))
                    .map(value_to_py_str)
                    .unwrap_or_else(|| "?".to_string()),
                80,
            );
            let my = evidence
                .and_then(|e| e.get("matched_year"))
                .filter(|v| value_is_truthy(v))
                .map(value_to_py_str)
                .unwrap_or_else(|| "?".to_string());
            let sim = evidence
                .and_then(|e| e.get("similarity"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            format!("（匹配到：{mt}，{my}，相似度 {sim:.2}）")
        } else if st == "skipped" {
            if let Some(note) = ro
                .get("note")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                format!("（{}）", take_chars(note, 80))
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        let key = ro.get("key").and_then(Value::as_str).unwrap_or("");
        lines.push(format!("  {} `{key}`{detail}", citation_status_label(st)));
        shown += 1;
        if shown >= LISTED_AUDIT_ROWS {
            lines.push(format!("  …其余 {} 条从略", rows.len() - shown));
            break;
        }
    }
    let duplicates = map
        .get("duplicates")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let undefined = map
        .get("undefined")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let unused = map
        .get("unused")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if !duplicates.is_empty() {
        let joined = duplicates
            .iter()
            .take(8)
            .map(|k| format!("`{}`", value_to_py_str(k)))
            .collect::<Vec<_>>()
            .join("、");
        lines.push(format!("✗ 重复键：{joined}"));
    }
    if !undefined.is_empty() {
        let joined = undefined
            .iter()
            .take(8)
            .map(|k| format!("`{}`", value_to_py_str(k)))
            .collect::<Vec<_>>()
            .join("、");
        lines.push(format!("✗ 未定义引用（.bib 中无条目）：{joined}"));
    }
    if !unused.is_empty() {
        let joined = unused
            .iter()
            .take(4)
            .map(|k| format!("`{}`", value_to_py_str(k)))
            .collect::<Vec<_>>()
            .join("、");
        lines.push(format!(
            "注意：{} 条条目从未被引用（如 {joined}）。",
            unused.len()
        ));
    }
    let problems = c_mis + c_nf + c_ret + duplicates.len() + undefined.len();
    if problems > 0 {
        lines.push(
            "请逐条处理上述问题：疑似幻觉条目必须用 paper_cite_search + paper_cite_insert 换成真实文献；撤稿文献禁止引用。修复后运行 paper_build 复验。"
                .to_string(),
        );
        return json!({"content": lines.join("\n"), "status": "error"});
    }
    if entries_total == 0 {
        lines.push(
            "没有可进行外部核验的文献条目；此结果不确认论文的引用充分性或真实性。".to_string(),
        );
        return json!({"content": lines.join("\n"), "status": "done"});
    }
    let complete = coverage
        .and_then(|c| c.get("complete"))
        .is_some_and(value_is_truthy);
    if !complete {
        let remaining = coverage
            .and_then(|c| c.get("remaining"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        lines.push(format!(
            "引用核验未完成：本批跳过 {c_skip} 条，后续待核验 {remaining} 条。当前结果仅覆盖本批；请继续 next_cursor，并补齐 retry_cursor，汇总同一 source_digest 下所有批次的结果后再判断整篇引用。到达末页不证明先前批次已通过；paper_build 只能检查编译。"
        ));
        return json!({"content": lines.join("\n"), "status": "done"});
    }
    lines.push(
        "全部已核验条目均为真实文献。投稿/提交前可用 paper_build 做最终编译验证。".to_string(),
    );
    json!({"content": lines.join("\n"), "status": "done"})
}

pub fn paper_quality_error_text(is_storage: bool, code: &str, message: &str) -> String {
    if is_storage {
        return format!("论文检查存储暂不可用（{code}）：{message}");
    }
    let hint = match code {
        "project_root" => "请先为会话挂载包含 TeX 项目的目录。",
        "source_path" => "源文件路径不可用或不在会话项目内。",
        "main_ambiguous" => "主文档不唯一，请用 path 参数明确指定。",
        "document_not_found" => "论文文档记录不可用，请重新选择主文档。",
        _ => "",
    };
    format!("无法检查：{message}。{hint}")
}

pub fn paper_scaffold_verdict(scaffold: &Value, target: &str) -> String {
    let Some(map) = scaffold.as_object() else {
        return String::new();
    };
    let target_note = if !target.is_empty() {
        format!("，目标目录 `{target}`")
    } else {
        String::new()
    };
    let mut lines = vec![
        format!("论文骨架提案（确认后用 write_file 逐文件创建{target_note}）："),
        format!(
            "`main.tex`：\n```latex\n{}```",
            map.get("main_tex").and_then(Value::as_str).unwrap_or("")
        ),
    ];
    if let Some(files) = map.get("files").and_then(Value::as_array) {
        for stub in files {
            if let Some(so) = stub.as_object() {
                let p = so.get("path").and_then(Value::as_str).unwrap_or("");
                let c = so.get("content").and_then(Value::as_str).unwrap_or("");
                lines.push(format!("`{p}`：\n```latex\n{c}```"));
            }
        }
    }
    lines.push("确认后可增删章节；文件创建完成后用 paper_build 编译验证。".to_string());
    lines.join("\n\n")
}

pub fn normalize_paper_edits(raw: &Value) -> Value {
    let Some(arr) = raw.as_array() else {
        return Value::Null;
    };
    let mut edits = Vec::new();
    for entry in arr.iter().take(MAX_PAPER_EDITS) {
        let Some(obj) = entry.as_object() else {
            return Value::Null;
        };
        let path = obj
            .get("path")
            .filter(|v| value_is_truthy(v))
            .map(value_to_py_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let Some(search) = obj
            .get("search")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Value::Null;
        };
        if path.is_empty() {
            return Value::Null;
        }
        let replace = obj
            .get("replace")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let desc = take_chars(
            &obj.get("description")
                .filter(|v| value_is_truthy(v))
                .map(value_to_py_str)
                .unwrap_or_default(),
            200,
        );
        edits.push(json!({
            "path": path,
            "search": search,
            "replace": replace,
            "description": desc,
        }));
    }
    if edits.is_empty() {
        Value::Null
    } else {
        Value::Array(edits)
    }
}

pub fn paper_edits_verdict(proposal: &Value) -> String {
    let Some(map) = proposal.as_object() else {
        return String::new();
    };
    let pid = map.get("proposal_id").and_then(Value::as_str).unwrap_or("");
    let edits = map
        .get("edits")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let failed: Vec<&Value> = edits
        .iter()
        .filter(|r| {
            r.as_object()
                .and_then(|o| o.get("status"))
                .and_then(Value::as_str)
                == Some("failed")
        })
        .collect();
    let mut lines = vec![
        format!("proposal_id: {pid}"),
        format!(
            "已生成修改提案 {}：{} 处修改待确认（{} 处预检失败）。请在预览面板中逐条接受或拒绝。",
            take_chars(pid, 12),
            edits.len(),
            failed.len()
        ),
    ];
    for row in failed {
        if let Some(o) = row.as_object() {
            let idx = o.get("index").and_then(Value::as_i64).unwrap_or(0);
            let p = o.get("path").and_then(Value::as_str).unwrap_or("");
            let err = take_chars(o.get("error").and_then(Value::as_str).unwrap_or(""), 200);
            lines.push(format!("  [{idx}] {p} 预检失败：{err}"));
        }
    }
    lines.join("\n")
}

// ── Poll & Kill helpers ──────────────────────────────────────

pub fn normalize_poll_ids(fn_args: &Value) -> Vec<String> {
    let Some(map) = fn_args.as_object() else {
        return Vec::new();
    };
    let mut raw = Vec::new();
    for key in ["id", "command_id", "agent_id", "task_id"] {
        if let Some(s) = map.get(key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                raw.push(trimmed.to_string());
            }
        }
    }
    for key in ["ids", "agent_ids", "assignment_ids"] {
        if let Some(arr) = map.get(key).and_then(Value::as_array) {
            for v in arr {
                let s = match v {
                    Value::Null => String::new(),
                    Value::String(st) => st.trim().to_string(),
                    other => value_to_py_str(other).trim().to_string(),
                };
                if !s.is_empty() {
                    raw.push(s);
                }
            }
        }
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in raw {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

pub fn coerce_wait_s(fn_args: &Value, cap_s: f64) -> f64 {
    let raw = fn_args
        .as_object()
        .and_then(|m| m.get("wait_s").or_else(|| m.get("timeout_seconds")));
    let parsed = match raw {
        None | Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    };
    let requested = if parsed.is_nan() || parsed <= 0.0 {
        0.0
    } else {
        parsed
    };
    if requested > 0.0 {
        requested.min(cap_s)
    } else {
        0.0
    }
}

pub fn format_poll_command_section(
    info: &Value,
    waited: bool,
    wait_ended_text: Option<&str>,
    wait_cap_advice: Option<&str>,
) -> String {
    let Some(map) = info.as_object() else {
        return String::new();
    };
    let command_id = map.get("command_id").and_then(Value::as_str).unwrap_or("");
    let status = map.get("status").and_then(Value::as_str).unwrap_or("");
    let elapsed_s = map
        .get("elapsed_s")
        .map(value_to_py_str)
        .unwrap_or_else(|| "0".to_string());
    if status == "completed" {
        let result_text = map
            .get("result")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("(no output)");
        let elapsed = if map.get("elapsed_s").is_none_or(|value| !value.is_null()) {
            format!(" (elapsed {elapsed_s}s)")
        } else {
            String::new()
        };
        return format!("== {command_id} (background command) ==\ncompleted{elapsed}:\n\n{result_text}");
    }
    let state = if let Some(adm) = map
        .get("admission")
        .filter(|v| value_is_truthy(v))
        .map(value_to_py_str)
    {
        format!("not started (elapsed {elapsed_s}s): {adm}.")
    } else {
        format!("still running (elapsed {elapsed_s}s).")
    };
    let cmd = take_chars(
        map.get("command").and_then(Value::as_str).unwrap_or(""),
        200,
    );
    let mut text = format!("== {command_id} (background command) ==\n{state} Command: {cmd}");
    if let Some(ended) = wait_ended_text.filter(|s| !s.is_empty()) {
        text.push_str("\n\n");
        text.push_str(ended);
    } else if waited {
        text.push_str("\n\nWait cap reached. ");
        if let Some(adv) = wait_cap_advice {
            text.push_str(adv);
        }
    }
    text
}

pub fn format_poll_dashboard(
    commands: &[Value],
    swarm_agents: &[Value],
    tasks: &[Value],
) -> String {
    let mut lines = Vec::new();
    for cmd in commands {
        let Some(c) = cmd.as_object() else {
            continue;
        };
        let cid = c.get("command_id").and_then(Value::as_str).unwrap_or("");
        let status = c.get("status").and_then(Value::as_str).unwrap_or("");
        let elapsed = c.get("elapsed_s").map(value_to_py_str).unwrap_or_default();
        let conv = c
            .get("conv_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|s| format!(", conv {}", take_chars(s, 8)))
            .unwrap_or_default();
        let text = take_chars(c.get("command").and_then(Value::as_str).unwrap_or(""), 120);
        lines.push(format!(
            "- {cid} [command, {status}, {elapsed}s{conv}] {text}"
        ));
    }
    for agent in swarm_agents {
        let Some(a) = agent.as_object() else {
            continue;
        };
        let status = a.get("status").and_then(Value::as_str).unwrap_or("");
        if matches!(status, "completed" | "failed" | "cancelled") {
            continue;
        }
        let aid = a.get("agent_id").and_then(Value::as_str).unwrap_or("");
        let role = a
            .get("role")
            .map(value_to_py_str)
            .unwrap_or_else(|| "None".to_string());
        let obj = take_chars(
            a.get("objective").and_then(Value::as_str).unwrap_or(""),
            120,
        );
        lines.push(format!(
            "- {aid} [swarm agent, {status}, role={role}] {obj}"
        ));
    }
    for task in tasks {
        let Some(t) = task.as_object() else {
            continue;
        };
        let tid = t.get("id").and_then(Value::as_str).unwrap_or("");
        let elapsed = t.get("elapsed").and_then(Value::as_i64).unwrap_or(0);
        let conv = take_chars(
            t.get("conv_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("?"),
            12,
        );
        lines.push(format!(
            "- {tid} [task, running {elapsed}s] conversation {conv}"
        ));
    }
    if lines.is_empty() {
        "No background work is currently running.".to_string()
    } else {
        format!("Background handles:\n{}", lines.join("\n"))
    }
}

pub fn format_durable_command_section(
    handle_id: &str,
    storage_error_code: Option<&str>,
    receipt: Option<&Value>,
    record: Option<&Value>,
) -> String {
    let header = format!("== {handle_id} (background command) ==\n");
    if let Some(code) = storage_error_code {
        return format!(
            "{header}not registered in this server process, and its durable receipt could not be read ({code}). Poll it again; do not rerun it yet."
        );
    }
    if let Some(rec) = receipt.and_then(Value::as_object) {
        let meta = rec.get("backgroundCommand").and_then(Value::as_object);
        let mut state = meta
            .and_then(|m| m.get("status"))
            .filter(|v| value_is_truthy(v))
            .map(value_to_py_str)
            .unwrap_or_else(|| "completed".to_string());
        if let Some(ec) = meta
            .and_then(|m| m.get("exitCode"))
            .filter(|v| !v.is_null())
        {
            state.push_str(&format!(", exit code {}", value_to_py_str(ec)));
        }
        let body = rec
            .get("payload")
            .and_then(Value::as_object)
            .and_then(|p| p.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("");
        return format!(
            "{header}{state}. The server restarted since this command started; this is its durable completion receipt:\n\n{body}"
        );
    }
    if let Some(r) = record.and_then(Value::as_object) {
        let state = if let Some(ec) = r.get("exit_code").filter(|v| !v.is_null()) {
            format!(
                "finished before a server restart (exit code {})",
                value_to_py_str(ec)
            )
        } else {
            "started before a server restart; it has not been reattached yet".to_string()
        };
        let cmd = take_chars(r.get("command").and_then(Value::as_str).unwrap_or(""), 200);
        return format!(
            "{header}{state}. Startup recovery delivers its result into this conversation once it settles the command's record. Poll again later; do not rerun it. Command: {cmd}"
        );
    }
    format!(
        "{header}lost with a server restart: this server process does not know the handle, and this conversation holds no durable receipt or record for it. Its result was either delivered into this conversation earlier (look for its completion notice) or lost with the restart, so its outcome is unknown. Check what the command changed before running it again."
    )
}

// ── Search display & presentation ────────────────────────────

pub fn format_fetch_display(item: &Value) -> Value {
    let Some(map) = item.as_object() else {
        return Value::Object(Map::new());
    };
    let target_url = map.get("url").and_then(Value::as_str).unwrap_or("");
    let short = short_url(target_url, 50);
    if let Some(err) = map.get("error_msg").filter(|v| value_is_truthy(v)) {
        return json!({
            "title": format!("Rejected: {short}"),
            "snippet": err,
            "url": target_url,
            "source": "N/A",
            "fetched": false,
            "fetchedChars": 0,
        });
    }
    let filtered_chars = map
        .get("filtered_chars")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let raw_chars = map.get("raw_chars").and_then(Value::as_i64).unwrap_or(0);
    let has_content = map.get("page_content").is_some_and(value_is_truthy);
    let is_pdf = map.get("is_pdf").is_some_and(value_is_truthy);
    let reason = map.get("reason").and_then(Value::as_str).unwrap_or("");
    if reason == "soft_blocked" {
        return json!({
            "title": format!("Blocked: {short}"),
            "snippet": "Host answered HTTP 200 with a region-unavailable page",
            "url": target_url,
            "source": "Host Blocked",
            "fetched": false,
            "fetchedChars": 0,
        });
    }
    if reason == "irrelevant" {
        return json!({
            "title": format!("Irrelevant: {short}"),
            "snippet": format!("Read {} chars — filtered out as off-topic", format_commas_i64(raw_chars)),
            "url": target_url,
            "source": "Filtered",
            "fetched": false,
            "fetchedChars": 0,
        });
    }
    if map.get("is_asset").is_some_and(value_is_truthy) {
        let authenticated =
            map.get("transport").and_then(Value::as_str) == Some("browser_authenticated");
        let snippet = if has_content {
            if authenticated {
                format!(
                    "Transferred {} bytes via authenticated browser → server staging (read via read_files)",
                    format_commas_i64(raw_chars)
                )
            } else {
                format!(
                    "Saved {} bytes → server staging (read via read_files)",
                    format_commas_i64(raw_chars)
                )
            }
        } else {
            "Failed".to_string()
        };
        return json!({
            "title": format!("File: {short}"),
            "snippet": snippet,
            "url": target_url,
            "source": if authenticated { "Browser → Server" } else { "File Asset" },
            "fetched": has_content,
            "fetchedChars": filtered_chars,
        });
    }
    let unknown = map
        .get("browser_status_unknown")
        .is_some_and(value_is_truthy);
    let snippet = if has_content {
        let mut s = format!("{} chars", format_commas_i64(filtered_chars));
        if filtered_chars < raw_chars {
            s.push_str(&format!(
                " (filtered from {})",
                format_commas_i64(raw_chars)
            ));
        }
        if unknown {
            s.push_str(" — browser HTTP status unknown");
        }
        s
    } else {
        "Failed".to_string()
    };
    let source = if is_pdf {
        "PDF"
    } else if unknown {
        "Browser (HTTP status unknown)"
    } else {
        "Direct Fetch"
    };
    json!({
        "title": format!("{}: {short}", if is_pdf { "PDF" } else { "Page" }),
        "snippet": snippet,
        "url": target_url,
        "source": source,
        "fetched": has_content,
        "fetchedChars": filtered_chars,
    })
}

pub fn format_search_display_for_results(results: &[Value]) -> Vec<Value> {
    let mut out = Vec::with_capacity(results.len());
    for r in results {
        let Some(map) = r.as_object() else {
            continue;
        };
        let mut dr = Map::new();
        for (k, v) in map {
            if k != "full_content" {
                dr.insert(k.clone(), v.clone());
            }
        }
        if let Some(fc) = map
            .get("full_content")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            dr.insert("fetched".to_string(), Value::Bool(true));
            dr.insert("fetchedChars".to_string(), Value::from(fc.chars().count()));
        }
        out.push(Value::Object(dr));
    }
    out
}

pub fn vertical_to_sse_payload(vertical_result: &Value) -> Value {
    let Some(map) = vertical_result.as_object() else {
        return Value::Null;
    };
    if map.is_empty() {
        return Value::Null;
    }
    let domain = map
        .get("domain")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("vertical");
    if map.contains_key("items") && map.contains_key("sources") {
        return json!({
            "domain": domain,
            "sources": map.get("sources").cloned().unwrap_or_else(|| json!([])),
            "items": map.get("items").cloned().unwrap_or_else(|| json!([])),
        });
    }
    let sub_type = map.get("type").and_then(Value::as_str).unwrap_or("");
    let source = map
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or(sub_type);
    let mut items = Vec::new();
    if let Some(raw_items) = map.get("items").and_then(Value::as_array) {
        for it in raw_items {
            if let Some(obj) = it.as_object() {
                let mut copy = obj.clone();
                copy.entry("type".to_string())
                    .or_insert_with(|| Value::String(sub_type.to_string()));
                copy.entry("source".to_string())
                    .or_insert_with(|| Value::String(source.to_string()));
                items.push(Value::Object(copy));
            }
        }
    }
    if items.is_empty() {
        let content = map.get("content").and_then(Value::as_str).unwrap_or("");
        let title = match content.lines().next() {
            Some(first) => first.trim_start_matches(['#', ' ']).trim().to_string(),
            None => {
                if !source.is_empty() {
                    source.to_string()
                } else if !sub_type.is_empty() {
                    sub_type.to_string()
                } else {
                    "Result".to_string()
                }
            }
        };
        items.push(json!({
            "title": title,
            "snippet": "",
            "url": "",
            "type": sub_type,
            "source": source,
        }));
    }
    json!({
        "domain": domain,
        "sources": [{
            "type": sub_type,
            "source": source,
            "identifier": map.get("identifier").cloned().unwrap_or_else(|| Value::String(String::new())),
        }],
        "items": items,
    })
}

pub fn vertical_header_for_llm(vertical_result: &Value) -> String {
    let Some(map) = vertical_result.as_object() else {
        return String::new();
    };
    if map.is_empty() {
        return String::new();
    }
    let content = map.get("content").and_then(Value::as_str).unwrap_or("");
    if let Some(sources) = map.get("sources").and_then(Value::as_array) {
        let names: Vec<String> = sources
            .iter()
            .map(|s| {
                s.as_object()
                    .and_then(|o| {
                        o.get("source")
                            .filter(|v| value_is_truthy(v))
                            .or_else(|| o.get("type").filter(|v| value_is_truthy(v)))
                    })
                    .map(value_to_py_str)
                    .unwrap_or_else(|| "?".to_string())
            })
            .collect();
        let label = names.join(" + ");
        let domain = map
            .get("domain")
            .and_then(Value::as_str)
            .unwrap_or("vertical");
        return format!(
            "═══ Vertical Search ({domain}: {label}) ═══\n\n{content}\n\n═══ Web Search Results ═══\n\n"
        );
    }
    let source = map
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("vertical");
    format!(
        "═══ Vertical Search Result ({source}) ═══\n\n{content}\n\n═══ Web Search Results ═══\n\n"
    )
}

pub fn oversized_query_refusal(query: &str, max_chars: usize) -> String {
    let length = query.trim().chars().count();
    if length <= max_chars {
        return String::new();
    }
    format!(
        "Error: this search query is {length} characters; web_search accepts at most {max_chars}, so it was not run. Shorten it to keywords and search again."
    )
}

// ── Project image result presentation ────────────────────────

fn screenshot_to_descriptor(img: &Value, filename: &str) -> Value {
    let Some(map) = img.as_object() else {
        return json!({"uri": "", "format": "", "filename": filename});
    };
    json!({
        "uri": map.get("dataUrl").and_then(Value::as_str).unwrap_or(""),
        "format": map.get("format").and_then(Value::as_str).unwrap_or("png"),
        "filename": filename,
    })
}

pub fn prepare_project_image_result(
    fn_name: &str,
    fn_args: &Value,
    tool_content: &Value,
    svg_renders: &[Value],
    response_assets: Option<&Value>,
) -> Value {
    let mut current = tool_content.clone();
    let mut img_descriptors: Option<Vec<Value>> = None;
    let mut video: Option<Value> = None;

    if let Some(obj) = current.as_object() {
        if obj.get("__batch_images__").is_some_and(value_is_truthy) {
            if let Some(images_map) = obj.get("__batch_images__").and_then(Value::as_object) {
                let text = obj
                    .get("_text_content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let no_vision = obj
                    .get("_no_vision_fallback")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                video = obj.get("videoInspect").cloned();
                let img_list: Vec<Value> = images_map
                    .values()
                    .filter(|img| {
                        img.as_object()
                            .and_then(|o| o.get("__screenshot__"))
                            .is_some_and(value_is_truthy)
                    })
                    .cloned()
                    .collect();
                let descs: Vec<Value> = img_list
                    .iter()
                    .map(|img| {
                        let fname = img
                            .as_object()
                            .and_then(|o| o.get("filename"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        screenshot_to_descriptor(img, fname)
                    })
                    .collect();
                img_descriptors = Some(descs);
                let mut first = img_list
                    .first()
                    .cloned()
                    .or_else(|| images_map.values().next().cloned())
                    .unwrap_or(Value::Null);
                if let Some(fo) = first.as_object_mut() {
                    if img_list.len() > 1 {
                        fo.insert("images".to_string(), Value::Array(img_list));
                    }
                    if !text.is_empty() {
                        fo.insert("_text_fallback".to_string(), Value::String(text));
                    }
                    if !no_vision.is_empty() {
                        fo.insert("_no_vision_fallback".to_string(), Value::String(no_vision));
                    }
                }
                current = first;
            }
        }
    }

    let is_image = current
        .as_object()
        .and_then(|o| o.get("__screenshot__"))
        .is_some_and(value_is_truthy);
    if !is_image {
        return Value::Null;
    }

    let file_path = fn_args
        .as_object()
        .and_then(|a| a.get("path"))
        .and_then(Value::as_str)
        .unwrap_or("?");
    let filename = file_path.rsplit('/').next().unwrap_or(file_path);
    let obj = current.as_object().unwrap();
    let fmt = obj.get("format").and_then(Value::as_str).unwrap_or("png");
    let orig_size = obj.get("originalSize").and_then(Value::as_i64).unwrap_or(0);
    let comp_size = obj
        .get("compressedSize")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let size_info = if obj.get("compressionApplied").is_some_and(value_is_truthy) && orig_size != 0
    {
        format!(
            "{} → {} bytes (compressed)",
            format_commas_i64(orig_size),
            format_commas_i64(comp_size)
        )
    } else {
        format!("{} bytes", format_commas_i64(comp_size))
    };
    let descs =
        img_descriptors.unwrap_or_else(|| vec![screenshot_to_descriptor(&current, filename)]);
    let mut image_data_uris: Vec<Value> = descs
        .iter()
        .filter(|d| {
            d.as_object()
                .and_then(|o| o.get("uri"))
                .is_some_and(value_is_truthy)
        })
        .cloned()
        .collect();
    for s in svg_renders {
        if s.as_object()
            .and_then(|o| o.get("uri"))
            .is_some_and(value_is_truthy)
        {
            image_data_uris.push(s.clone());
        }
    }

    let mut meta = Map::new();
    meta.insert("toolName".to_string(), Value::String(fn_name.to_string()));
    meta.insert("title".to_string(), Value::String(filename.to_string()));
    meta.insert(
        "snippet".to_string(),
        Value::String(format!("{filename} ({fmt}, {size_info})")),
    );
    meta.insert("source".to_string(), Value::String("Project".to_string()));
    meta.insert("fetched".to_string(), Value::Bool(true));
    meta.insert("fetchedChars".to_string(), Value::from(comp_size));
    meta.insert("url".to_string(), Value::String(String::new()));
    meta.insert("badge".to_string(), Value::String(fmt.to_string()));
    meta.insert("imageDataUris".to_string(), Value::Array(image_data_uris));

    if let Some(ra) = response_assets.filter(|v| value_is_truthy(v)) {
        meta.insert("responseAssets".to_string(), ra.clone());
        if let Some(co) = current.as_object_mut() {
            co.insert("responseAssets".to_string(), ra.clone());
        }
    }

    if fn_name == "inspect_image" {
        let co = current.as_object().unwrap();
        let ops = co.get("inspectOps").and_then(Value::as_str).unwrap_or("");
        meta.insert("inspectOps".to_string(), Value::String(ops.to_string()));
        let view = co.get("viewSize").and_then(Value::as_array);
        let src = co.get("sourceSize").and_then(Value::as_array);
        if let (Some(v), Some(s)) = (view, src) {
            if v.len() == 2 && s.len() == 2 {
                meta.insert(
                    "snippet".to_string(),
                    Value::String(format!(
                        "{filename}: {}×{} → {}×{}px ({ops})",
                        value_to_py_str(&s[0]),
                        value_to_py_str(&s[1]),
                        value_to_py_str(&v[0]),
                        value_to_py_str(&v[1]),
                    )),
                );
            }
        }
        if !ops.is_empty() {
            meta.insert("badge".to_string(), Value::String(ops.to_string()));
        }
    }

    if fn_name == "inspect_video" {
        if let Some(vid) = video.as_ref().and_then(Value::as_object) {
            let vname = vid
                .get("name")
                .filter(|v| value_is_truthy(v))
                .map(value_to_py_str)
                .unwrap_or_else(|| filename.to_string());
            let dur = vid.get("durationS").and_then(Value::as_f64).unwrap_or(0.0);
            let mut facts = vec![vname.clone(), format!("{dur:.2}s")];
            if let (Some(w), Some(h)) = (
                vid.get("width").filter(|v| value_is_truthy(v)),
                vid.get("height").filter(|v| value_is_truthy(v)),
            ) {
                facts.push(format!("{}x{}", value_to_py_str(w), value_to_py_str(h)));
            }
            if let Some(win) = vid.get("window").and_then(Value::as_array) {
                if win.len() == 2 {
                    let w0 = win[0].as_f64().unwrap_or(0.0);
                    let w1 = win[1].as_f64().unwrap_or(0.0);
                    if w0 > 0.0 || w1 < dur {
                        facts.push(format!("window {w0:.2}–{w1:.2}s"));
                    }
                }
            }
            let frames = vid
                .get("frames")
                .map(value_to_py_str)
                .unwrap_or_else(|| descs.len().to_string());
            let transcript = vid
                .get("transcript")
                .filter(|v| value_is_truthy(v))
                .map(value_to_py_str)
                .unwrap_or_else(|| "unavailable".to_string());
            facts.push(format!("{frames} frames"));
            facts.push(format!("transcript {transcript}"));
            meta.insert("title".to_string(), Value::String(vname));
            meta.insert("snippet".to_string(), Value::String(facts.join(" · ")));
            meta.insert(
                "badge".to_string(),
                Value::String(format!("{frames} frames")),
            );
        }
    }

    json!({
        "toolContent": current,
        "meta": Value::Object(meta),
    })
}

// ── Misc human / agents / motion_video / skills helpers ──────

pub fn normalize_ask_human_options(raw_options: &Value) -> Vec<Value> {
    let parsed: Value = match raw_options {
        Value::String(s) => serde_json::from_str(s).unwrap_or_else(|_| json!([])),
        other => other.clone(),
    };
    let Some(arr) = parsed.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        match item {
            Value::Object(_) => out.push(item.clone()),
            Value::String(s) => out.push(json!({"label": s})),
            _ => {}
        }
    }
    out
}

pub fn normalize_batch_questions(raw_questions: &[Value]) -> Vec<Value> {
    let mut normalized = Vec::new();
    for q in raw_questions {
        let Some(obj) = q.as_object() else {
            continue;
        };
        let text = obj
            .get("question")
            .filter(|v| value_is_truthy(v))
            .map(value_to_py_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        if text.is_empty() {
            continue;
        }
        let rt = match obj.get("response_type").and_then(Value::as_str) {
            Some("choice") => "choice",
            _ => "free_text",
        };
        let opts = normalize_ask_human_options(obj.get("options").unwrap_or(&Value::Null));
        normalized.push(json!({
            "question": text,
            "response_type": rt,
            "options": opts,
        }));
    }
    normalized
}

pub fn format_batch_answers(questions: &[Value], user_response: &str) -> Value {
    let answers: Vec<Value> = serde_json::from_str::<Value>(user_response)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_else(|| {
            (0..questions.len())
                .map(|i| json!({"index": i, "answer": user_response}))
                .collect()
        });
    let mut parts = Vec::new();
    for (i, q) in questions.iter().enumerate() {
        let q_text = take_chars(
            q.as_object()
                .and_then(|o| o.get("question"))
                .and_then(Value::as_str)
                .unwrap_or(""),
            200,
        );
        let ans_entry = answers.iter().find(|a| {
            a.as_object()
                .and_then(|o| o.get("index"))
                .and_then(Value::as_u64)
                == Some(i as u64)
        });
        let answer_text = match ans_entry {
            Some(a) => a
                .as_object()
                .and_then(|o| o.get("answer"))
                .map(value_to_py_str)
                .unwrap_or_default(),
            None => "(no answer)".to_string(),
        };
        parts.push(format!("Q{}: {q_text}", i + 1));
        parts.push(format!("A{}: {answer_text}", i + 1));
        parts.push(String::new());
    }
    json!({
        "answers": answers,
        "toolContent": format!("Human responses (batch):\n{}", parts.join("\n")),
    })
}

pub fn compute_await_post_build(data: &Value) -> Value {
    let Some(map) = data.as_object() else {
        return Value::Object(Map::new());
    };
    let mut updates = Map::new();
    if map.get("status").and_then(Value::as_str) == Some("error") {
        updates.insert("badge".to_string(), Value::String("no swarm".to_string()));
        return Value::Object(updates);
    }
    let completed = map
        .get("completed")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let still_running = map
        .get("still_running")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let timed_out = map.get("timed_out").is_some_and(value_is_truthy);
    let roster = map
        .get("swarm_status")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty());
    let (n_done, n_total) = if let Some(r) = roster {
        let done = r
            .iter()
            .filter(|e| {
                e.as_object().is_some_and(|o| {
                    !matches!(
                        o.get("status").and_then(Value::as_str),
                        None | Some("running") | Some("pending")
                    )
                })
            })
            .count();
        (done, r.len())
    } else {
        (completed.len(), completed.len() + still_running.len())
    };
    if map.get("yield_reason").and_then(Value::as_str) == Some("pending_input") {
        updates.insert(
            "badge".to_string(),
            Value::String("yielded · pending input".to_string()),
        );
        updates.insert(
            "awaitYieldReason".to_string(),
            Value::String("pending_input".to_string()),
        );
        if !still_running.is_empty() {
            updates.insert(
                "awaitStillRunning".to_string(),
                Value::Array(still_running.to_vec()),
            );
        }
        return Value::Object(updates);
    }
    if timed_out {
        updates.insert(
            "badge".to_string(),
            Value::String(format!("timed out · {n_done}/{n_total} done")),
        );
        updates.insert("awaitTimedOut".to_string(), Value::Bool(true));
    } else if n_total > 0 {
        updates.insert(
            "badge".to_string(),
            Value::String(format!("{n_done}/{n_total} done")),
        );
    } else {
        updates.insert("badge".to_string(), Value::String("done".to_string()));
    }
    if !still_running.is_empty() {
        updates.insert(
            "awaitStillRunning".to_string(),
            Value::Array(still_running.to_vec()),
        );
    }
    Value::Object(updates)
}

pub fn motion_video_accepted_spec(fn_name: &str, result: &Value, round_num: i64) -> Value {
    let Some(map) = result.as_object() else {
        return Value::Null;
    };
    if map.get("ok") != Some(&Value::Bool(true)) {
        return Value::Null;
    }
    let task_id = take_chars(
        &map.get("task_id")
            .filter(|v| value_is_truthy(v))
            .map(value_to_py_str)
            .unwrap_or_default(),
        80,
    );
    if task_id.is_empty() {
        return Value::Null;
    }
    let lang = map
        .get("lang")
        .filter(|v| value_is_truthy(v))
        .map(value_to_py_str)
        .unwrap_or_else(|| "zh".to_string());
    let (zh_label, en_label) = match fn_name {
        "produce_video" => ("视频", "video"),
        "produce_report" => ("报告", "report"),
        "produce_slides" => ("PPT", "PPT deck"),
        "produce_research" => ("研究任务", "research job"),
        "edit_video" => ("镜头编辑", "scene edit"),
        "revert_video" => ("镜头回滚", "scene revert"),
        _ => ("后台任务", "background job"),
    };
    let message = if lang == "en" {
        format!(
            "The {en_label} is now running in the background (task `{task_id}`). Track it in the task panel; completion and artifact quality will be reported there."
        )
    } else {
        format!(
            "{zh_label} 已在后台开始生成（任务 `{task_id}`）。请在任务面板查看进度；完成状态和成品质量会以后台任务结果为准。"
        )
    };
    json!({
        "tool": fn_name,
        "taskId": task_id,
        "poll": take_chars(&map.get("poll").filter(|v| value_is_truthy(v)).map(value_to_py_str).unwrap_or_default(), 240),
        "download": take_chars(&map.get("download").filter(|v| value_is_truthy(v)).map(value_to_py_str).unwrap_or_default(), 240),
        "deduped": map.get("deduped").is_some_and(value_is_truthy),
        "continueConversation": true,
        "round": round_num + 1,
        "message": message,
    })
}

pub fn resolve_scene_id(scene_ref: &str, scenes: &[Value]) -> String {
    if scene_ref.is_empty() {
        return String::new();
    }
    for sc in scenes {
        if sc
            .as_object()
            .and_then(|o| o.get("id"))
            .and_then(Value::as_str)
            == Some(scene_ref)
        {
            return scene_ref.to_string();
        }
    }
    let Ok(n) = scene_ref.parse::<i64>() else {
        return String::new();
    };
    let padded = format!("scene-{n:03}");
    let plain = n.to_string();
    for sc in scenes {
        let sid = sc
            .as_object()
            .and_then(|o| o.get("id"))
            .map(value_to_py_str)
            .unwrap_or_default();
        if sid == padded || sid == plain {
            return sid;
        }
    }
    String::new()
}

pub fn edit_video_note(op: &str, lang: &str) -> &'static str {
    let en = lang == "en";
    match (op, en) {
        ("swap_asset", true) => "The asset swap is running in the background: the replacement resolves from your query, the composition updates honestly, then only that scene is re-rendered and the film re-assembles in place.",
        ("swap_asset", false) => "素材替换已在后台进行：按你的描述解析新素材并诚实更新构图引用，然后只重渲该镜头并原地重组装。",
        ("set_subtitle_style", true) => "The subtitle restyle is running in the background: the overrides are pinned for every later revision, then the film is re-burned and re-muxed in place.",
        ("set_subtitle_style", false) => "字幕样式替换已在后台进行：样式会先固定下来（后续所有修订都会沿用），然后重烧字幕并原地重新混流。",
        ("set_narration", true) => "The narration swap is running in the background: new TTS for that scene (it must fit the existing duration), then the audio track and subtitles rebuild — the frame is untouched.",
        ("set_narration", false) => "旁白替换已在后台进行：为该镜头合成新配音（须容纳于现有时长），随后重建音轨与字幕——画面不变。",
        (_, true) => "The scene edit is running in the background: the author rewrites the composition with your instruction, the better of old/new wins, then only that scene is re-rendered and the final video is re-assembled at its original URL.",
        (_, false) => "镜头编辑已在后台进行：作者会基于当前画面按你的指令重写构图，新旧两版择优保留，然后只重渲该镜头并在原链接上重新合成最终视频。",
    }
}

pub fn skill_content_is_ok(status: &str, content: &str) -> bool {
    if status != "done" {
        return false;
    }
    ![
        "Skill not found:",
        "Skill **",
        "Invalid skill",
        "Failed to read skill",
        "Failed to stat skill resource:",
        "Failed to read skill resource:",
        "Skill resource not found:",
        "Skill resource is too large",
        "Skill resource is binary",
        "Skill operation failed:",
    ]
    .iter()
    .any(|prefix| content.starts_with(prefix))
}

// ── RPC entry points ─────────────────────────────────────────

pub fn rpc_compute_browser_badge(payload: &Value) -> RpcResult<Value> {
    Ok(compute_browser_badge(
        payload.get("fn_name").and_then(Value::as_str).unwrap_or(""),
        payload
            .get("display_text")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload.get("chars").and_then(Value::as_u64).unwrap_or(0) as usize,
        payload
            .get("is_screenshot")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        payload
            .get("has_typed_error")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    ))
}

pub fn rpc_local_serve_format(payload: &Value) -> RpcResult<Value> {
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
    let data = payload.get("data").unwrap_or(&Value::Null);
    let rank = payload.get("rank").and_then(Value::as_u64).unwrap_or(1) as usize;
    let out = match kind {
        "hardware" => local_serve_fmt_hardware(data),
        "prepare" => local_serve_fmt_prepare(data),
        "candidate" => local_serve_fmt_candidate(rank, data),
        "recommend" => local_serve_fmt_recommend(data),
        "instance" => local_serve_fmt_instance(data),
        "status" => local_serve_fmt_status(data),
        _ => String::new(),
    };
    Ok(Value::String(out))
}

pub fn rpc_paper_resolve_document_match(payload: &Value) -> RpcResult<Value> {
    let empty = Vec::new();
    let docs = payload
        .get("documents")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    Ok(paper_resolve_document_match(
        docs,
        payload.get("selected").filter(|v| !v.is_null()),
        payload.get("path").and_then(Value::as_str).unwrap_or(""),
    ))
}

pub fn rpc_paper_fmt_diagnostics(payload: &Value) -> RpcResult<Value> {
    let empty = Vec::new();
    let diags = payload
        .get("diagnostics")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    Ok(Value::String(paper_fmt_diagnostics(diags)))
}

pub fn rpc_paper_receipt_verdict(payload: &Value) -> RpcResult<Value> {
    Ok(Value::String(paper_receipt_verdict(
        payload.get("receipt").unwrap_or(&Value::Null),
        payload.get("log_tail").and_then(Value::as_str),
        payload.get("pages").and_then(Value::as_i64).unwrap_or(0),
    )))
}

pub fn rpc_paper_layout_verdict(payload: &Value) -> RpcResult<Value> {
    Ok(Value::String(paper_layout_verdict(
        payload.get("report").unwrap_or(&Value::Null),
    )))
}

pub fn rpc_paper_import_verdict(payload: &Value) -> RpcResult<Value> {
    Ok(Value::String(paper_import_verdict(
        payload.get("result").unwrap_or(&Value::Null),
    )))
}

pub fn rpc_paper_error_text(payload: &Value) -> RpcResult<Value> {
    let domain = payload
        .get("domain")
        .and_then(Value::as_str)
        .unwrap_or("build");
    let is_storage = payload
        .get("is_storage")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let code = payload.get("code").and_then(Value::as_str).unwrap_or("");
    let message = payload.get("message").and_then(Value::as_str).unwrap_or("");
    let text = match domain {
        "citations" => paper_citations_error_text(is_storage, code, message),
        "quality" => paper_quality_error_text(is_storage, code, message),
        _ => paper_build_error_text(is_storage, code, message),
    };
    Ok(Value::String(text))
}

pub fn rpc_paper_citations_format_search(payload: &Value) -> RpcResult<Value> {
    let empty = Vec::new();
    let works = payload
        .get("works")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    Ok(Value::String(paper_citations_format_search(works)))
}

pub fn rpc_paper_citations_format_audit(payload: &Value) -> RpcResult<Value> {
    Ok(paper_citations_format_audit(
        payload.get("report").unwrap_or(&Value::Null),
    ))
}

pub fn rpc_paper_scaffold_verdict(payload: &Value) -> RpcResult<Value> {
    Ok(Value::String(paper_scaffold_verdict(
        payload.get("scaffold").unwrap_or(&Value::Null),
        payload.get("target").and_then(Value::as_str).unwrap_or(""),
    )))
}

pub fn rpc_normalize_paper_edits(payload: &Value) -> RpcResult<Value> {
    Ok(normalize_paper_edits(
        payload.get("raw").unwrap_or(&Value::Null),
    ))
}

pub fn rpc_paper_edits_verdict(payload: &Value) -> RpcResult<Value> {
    Ok(Value::String(paper_edits_verdict(
        payload.get("proposal").unwrap_or(&Value::Null),
    )))
}

pub fn rpc_normalize_poll_ids(payload: &Value) -> RpcResult<Value> {
    Ok(Value::Array(
        normalize_poll_ids(payload.get("fn_args").unwrap_or(&Value::Null))
            .into_iter()
            .map(Value::String)
            .collect(),
    ))
}

pub fn rpc_coerce_wait_s(payload: &Value) -> RpcResult<Value> {
    let cap_s = payload.get("cap_s").and_then(Value::as_f64).unwrap_or(0.0);
    Ok(json!(coerce_wait_s(
        payload.get("fn_args").unwrap_or(&Value::Null),
        cap_s
    )))
}

pub fn rpc_format_poll_command_section(payload: &Value) -> RpcResult<Value> {
    Ok(Value::String(format_poll_command_section(
        payload.get("info").unwrap_or(&Value::Null),
        payload
            .get("waited")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        payload.get("wait_ended_text").and_then(Value::as_str),
        payload.get("wait_cap_advice").and_then(Value::as_str),
    )))
}

pub fn rpc_format_poll_dashboard(payload: &Value) -> RpcResult<Value> {
    let empty = Vec::new();
    let commands = payload
        .get("commands")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let swarm = payload
        .get("swarm_agents")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let tasks = payload
        .get("tasks")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    Ok(Value::String(format_poll_dashboard(commands, swarm, tasks)))
}

pub fn rpc_format_durable_command_section(payload: &Value) -> RpcResult<Value> {
    Ok(Value::String(format_durable_command_section(
        payload
            .get("handle_id")
            .and_then(Value::as_str)
            .unwrap_or(""),
        payload.get("storage_error_code").and_then(Value::as_str),
        payload.get("receipt").filter(|v| !v.is_null()),
        payload.get("record").filter(|v| !v.is_null()),
    )))
}

pub fn rpc_format_fetch_display(payload: &Value) -> RpcResult<Value> {
    Ok(format_fetch_display(
        payload.get("item").unwrap_or(&Value::Null),
    ))
}

pub fn rpc_format_search_display_for_results(payload: &Value) -> RpcResult<Value> {
    let empty = Vec::new();
    let results = payload
        .get("results")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    Ok(Value::Array(format_search_display_for_results(results)))
}

pub fn rpc_vertical_to_sse_payload(payload: &Value) -> RpcResult<Value> {
    Ok(vertical_to_sse_payload(
        payload.get("vertical_result").unwrap_or(&Value::Null),
    ))
}

pub fn rpc_vertical_header_for_llm(payload: &Value) -> RpcResult<Value> {
    Ok(Value::String(vertical_header_for_llm(
        payload.get("vertical_result").unwrap_or(&Value::Null),
    )))
}

pub fn rpc_oversized_query_refusal(payload: &Value) -> RpcResult<Value> {
    Ok(Value::String(oversized_query_refusal(
        payload.get("query").and_then(Value::as_str).unwrap_or(""),
        payload
            .get("max_chars")
            .and_then(Value::as_u64)
            .unwrap_or(400) as usize,
    )))
}

pub fn rpc_prepare_project_image_result(payload: &Value) -> RpcResult<Value> {
    let empty = Vec::new();
    let svgs = payload
        .get("svg_renders")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    Ok(prepare_project_image_result(
        payload.get("fn_name").and_then(Value::as_str).unwrap_or(""),
        payload.get("fn_args").unwrap_or(&Value::Null),
        payload.get("tool_content").unwrap_or(&Value::Null),
        svgs,
        payload.get("response_assets").filter(|v| !v.is_null()),
    ))
}

pub fn rpc_normalize_ask_human_options(payload: &Value) -> RpcResult<Value> {
    Ok(Value::Array(normalize_ask_human_options(
        payload.get("options").unwrap_or(&Value::Null),
    )))
}

pub fn rpc_normalize_batch_questions(payload: &Value) -> RpcResult<Value> {
    let empty = Vec::new();
    let qs = payload
        .get("questions")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    Ok(Value::Array(normalize_batch_questions(qs)))
}

pub fn rpc_format_batch_answers(payload: &Value) -> RpcResult<Value> {
    let empty = Vec::new();
    let qs = payload
        .get("questions")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let resp = payload
        .get("user_response")
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(format_batch_answers(qs, resp))
}

pub fn rpc_compute_await_post_build(payload: &Value) -> RpcResult<Value> {
    Ok(compute_await_post_build(
        payload.get("data").unwrap_or(&Value::Null),
    ))
}

pub fn rpc_motion_video_accepted_spec(payload: &Value) -> RpcResult<Value> {
    Ok(motion_video_accepted_spec(
        payload.get("fn_name").and_then(Value::as_str).unwrap_or(""),
        payload.get("result").unwrap_or(&Value::Null),
        payload
            .get("round_num")
            .and_then(Value::as_i64)
            .unwrap_or(0),
    ))
}

pub fn rpc_resolve_scene_id(payload: &Value) -> RpcResult<Value> {
    let empty = Vec::new();
    let scenes = payload
        .get("scenes")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    Ok(Value::String(resolve_scene_id(
        payload
            .get("scene_ref")
            .and_then(Value::as_str)
            .unwrap_or(""),
        scenes,
    )))
}

pub fn rpc_edit_video_note(payload: &Value) -> RpcResult<Value> {
    Ok(Value::String(
        edit_video_note(
            payload.get("op").and_then(Value::as_str).unwrap_or(""),
            payload.get("lang").and_then(Value::as_str).unwrap_or("zh"),
        )
        .to_string(),
    ))
}

pub fn rpc_skill_content_is_ok(payload: &Value) -> RpcResult<Value> {
    Ok(Value::Bool(skill_content_is_ok(
        payload.get("status").and_then(Value::as_str).unwrap_or(""),
        payload.get("content").and_then(Value::as_str).unwrap_or(""),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_badges_match_contract() {
        let b = compute_browser_badge(
            "browser_list_tabs",
            "Open tabs (3 total)\n...",
            25,
            false,
            false,
        );
        assert_eq!(b["badge"], "3 tabs");
        let b2 = compute_browser_badge(
            "browser_click",
            "Click failed: no element",
            24,
            false,
            false,
        );
        assert_eq!(b2["badge"], "failed");
        let b3 = compute_browser_badge(
            "browser_devtools",
            "DevTools console_logs\nok",
            24,
            false,
            false,
        );
        assert_eq!(b3["badge"], "console logs");
    }

    #[test]
    fn poll_ids_dedupes_preserving_order() {
        let ids = normalize_poll_ids(&json!({"id": "bg_1", "ids": ["bg_2", "bg_1", "bg_3"]}));
        assert_eq!(ids, vec!["bg_1", "bg_2", "bg_3"]);
    }

    #[test]
    fn vertical_header_formats_sources() {
        let hdr = vertical_header_for_llm(&json!({
            "domain": "weather",
            "sources": [{"source": "OpenMeteo"}, {"type": "NOAA"}],
            "content": "Sunny"
        }));
        assert!(hdr.contains("Vertical Search (weather: OpenMeteo + NOAA)"));
        assert!(hdr.contains("Sunny"));
    }
}
