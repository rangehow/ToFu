//! Discovery vocabulary, request-local native routing, sticky exposure state,
//! search tokenization/concept expansion, and bounded Tool Search disclosure state.
//!
//! Mirrors `packages/tofu-core-rs/src/tools_catalog`, `packages/tofu-core-rs/src/tools_catalog`,
//! `packages/tofu-core-rs/src/tools_catalog`, and the search-concept tokenizer of
//! `packages/tofu-core-rs/src/tools_catalog`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::OnceLock;
use std::time::Instant;

use regex::Regex;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::tools_catalog::json_exact::dump_python_json;

pub const TOOL_DISCLOSURE_STATE_CONTRACT: &str = "tofu.tool-disclosure-state/v1";
pub const TOOL_DISCLOSURE_STATE_TASK_KEY: &str = "_toolDisclosureState";
pub const TOOL_DISCLOSURE_STATE_MAXIMUM: usize = 512;
const SIGNATURE_ARGUMENT_NAME_LIMIT: usize = 16;
const SIGNATURE_ARGUMENT_NAME_LENGTH: usize = 64;
const STICKY_TTL_SECONDS: f64 = 24.0 * 60.0 * 60.0;

pub const CAPABILITY_SEARCH_CONCEPTS: &[(&str, &[&str])] = &[
    (
        "slides",
        &[
            "slides",
            "slide",
            "deck",
            "presentation",
            "powerpoint",
            "ppt",
            "pptx",
            "keynote",
            "slide deck",
            "幻灯片",
            "演示文稿",
            "演示",
            "课件",
            "路演",
        ],
    ),
    (
        "video",
        &[
            "video",
            "videos",
            "film",
            "films",
            "clip",
            "clips",
            "short video",
            "motion graphics",
            "mg animation",
            "视频",
            "短视频",
            "影片",
            "短片",
            "宣传片",
            "科普视频",
            "视频成片",
        ],
    ),
    (
        "image",
        &[
            "image",
            "images",
            "picture",
            "pictures",
            "photo",
            "illustration",
            "cover image",
            "poster",
            "artwork",
            "图片",
            "图像",
            "封面图",
            "配图",
            "海报",
            "插画",
        ],
    ),
    (
        "page_render",
        &[
            "render",
            "rendered",
            "render page",
            "page preview",
            "preview",
            "headless browser",
            "chromium",
            "visual check",
            "frontend preview",
            "webpage preview",
            "ui",
            "渲染",
            "预览",
            "实际打开",
            "真实浏览器",
            "看看效果",
            "网页效果",
            "页面效果",
            "前端页面",
            "界面效果",
        ],
    ),
    (
        "browser_action",
        &[
            "click",
            "press",
            "tap",
            "type",
            "fill",
            "input",
            "submit",
            "navigate",
            "browse",
            "dropdown",
            "checkbox",
            "scroll",
            "web page",
            "webpage",
            "website",
            "button",
            "form field",
            "浏览器",
            "网页操作",
            "点击页面",
            "网页填写",
        ],
    ),
];

/// Return the shared capability-search vocabulary once.
pub fn capability_search_concepts() -> serde_json::Value {
    let mut out = serde_json::Map::new();
    for (group, concepts) in CAPABILITY_SEARCH_CONCEPTS {
        out.insert(
            (*group).to_string(),
            serde_json::Value::Array(
                concepts
                    .iter()
                    .map(|concept| serde_json::Value::String((*concept).to_string()))
                    .collect(),
            ),
        );
    }
    serde_json::Value::Object(out)
}

pub fn route_capability_aliases(group: &str) -> Vec<String> {
    let concepts: &[&str] = match group {
        "image" => &["image"],
        "video" => &["video", "slides"],
        "page_preview" => &["page_render"],
        _ => &[],
    };
    let mut aliases: Vec<String> = Vec::new();
    for concept in concepts {
        if let Some((_, list)) = CAPABILITY_SEARCH_CONCEPTS
            .iter()
            .find(|(name, _)| name == concept)
        {
            for &alias in *list {
                if alias.is_ascii() && alias.len() < 3 {
                    continue;
                }
                if !aliases.iter().any(|existing| existing == alias) {
                    aliases.push(alias.to_string());
                }
            }
        }
    }
    aliases
}

// ── Gateway Search Concepts & Tokenizer ──────────────────────────────────

pub const SEARCH_CONCEPTS: &[(&str, &[&str])] = &[
    (
        "search",
        &[
            "search",
            "find",
            "locate",
            "lookup",
            "look up",
            "discover",
            "retrieve",
            "recall",
            "搜索",
            "搜一下",
            "查找",
            "找一下",
            "定位",
            "找回",
            "回忆",
            "想起",
            "记得",
            "上次",
        ],
    ),
    (
        "code_reference",
        &[
            "grep",
            "regex",
            "regexp",
            "contents",
            "reference",
            "references",
            "usage",
            "usages",
            "occurrence",
            "occurrences",
            "symbol",
            "symbols",
            "引用",
            "调用",
            "使用位置",
            "出现位置",
            "出现",
            "函数",
            "变量",
        ],
    ),
    (
        "source_code",
        &[
            "code",
            "source",
            "implementation",
            "codebase",
            "代码",
            "源码",
            "实现",
        ],
    ),
    (
        "file",
        &[
            "file",
            "files",
            "filename",
            "filenames",
            "path",
            "paths",
            "文件",
            "文件名",
            "路径",
        ],
    ),
    (
        "configuration",
        &[
            "config",
            "configs",
            "configuration",
            "settings",
            "setup",
            "yaml",
            "toml",
            "ini",
            "配置",
            "设置",
            "配置文件",
        ],
    ),
    (
        "edit",
        &[
            "edit",
            "update",
            "change",
            "modify",
            "fix",
            "revise",
            "patch",
            "rewrite",
            "adjust",
            "tweak",
            "编辑",
            "更新",
            "修改",
            "修复",
            "改一下",
            "重写",
            "调整",
            "改动",
        ],
    ),
    (
        "screen",
        &[
            "screen",
            "display",
            "monitor",
            "screenshot",
            "capture",
            "desktop",
            "屏幕",
            "显示器",
            "截屏",
            "桌面",
            "电脑画面",
        ],
    ),
    (
        "schedule",
        &[
            "schedule",
            "scheduled",
            "scheduler",
            "recurring",
            "reminder",
            "timed",
            "cron",
            "定时",
            "日程",
            "计划任务",
            "提醒",
            "周期",
        ],
    ),
    (
        "cancel",
        &[
            "cancel", "stop", "remove", "delete", "clear", "disable", "取消", "停止", "删除",
            "不再", "别再", "关闭",
        ],
    ),
    (
        "claim",
        &[
            "claim",
            "ownership",
            "own",
            "assign",
            "volunteer",
            "take",
            "认领",
            "领取",
            "负责",
            "我来做",
            "交给我",
            "接手",
            "我来扛",
            "扛了",
        ],
    ),
    (
        "message",
        &[
            "message",
            "post",
            "send",
            "tell",
            "notify",
            "broadcast",
            "chat",
            "channel",
            "coworker",
            "team",
            "slack",
            "消息",
            "发消息",
            "通知",
            "群里",
            "群聊",
            "团队",
            "说一声",
        ],
    ),
    (
        "channel_chat",
        &[
            "slack",
            "chat",
            "channel",
            "workspace",
            "group chat",
            "群里",
            "群聊",
            "工作群",
            "频道",
        ],
    ),
    (
        "pull_request",
        &[
            "pull request",
            "pull requests",
            "pr",
            "prs",
            "code review",
            "code reviews",
            "awaiting review",
            "pending merge",
            "merge request",
            "待合并",
            "拉取请求",
            "代码审查",
            "评审改动",
        ],
    ),
    (
        "documentation",
        &[
            "documentation",
            "docs",
            "document",
            "wiki",
            "article",
            "page",
            "knowledge base",
            "文档",
            "文章",
            "页面",
            "知识库",
            "维基",
        ],
    ),
    (
        "memory",
        &[
            "memory",
            "memories",
            "recall",
            "remember",
            "remembered",
            "past",
            "previous",
            "earlier",
            "decision",
            "decisions",
            "decide",
            "decided",
            "记忆",
            "记住",
            "回忆",
            "之前",
            "上次",
            "决定",
            "拍板",
        ],
    ),
    (
        "calendar",
        &[
            "calendar",
            "meeting",
            "appointment",
            "event",
            "book",
            "日历",
            "日程",
            "会议",
            "预约",
            "安排时间",
        ],
    ),
    // CAPABILITY_SEARCH_CONCEPTS merged in exact declaration order
    (
        "slides",
        &[
            "slides",
            "slide",
            "deck",
            "presentation",
            "powerpoint",
            "ppt",
            "pptx",
            "keynote",
            "slide deck",
            "幻灯片",
            "演示文稿",
            "演示",
            "课件",
            "路演",
        ],
    ),
    (
        "video",
        &[
            "video",
            "videos",
            "film",
            "films",
            "clip",
            "clips",
            "short video",
            "motion graphics",
            "mg animation",
            "视频",
            "短视频",
            "影片",
            "短片",
            "宣传片",
            "科普视频",
            "视频成片",
        ],
    ),
    (
        "image",
        &[
            "image",
            "images",
            "picture",
            "pictures",
            "photo",
            "illustration",
            "cover image",
            "poster",
            "artwork",
            "图片",
            "图像",
            "封面图",
            "配图",
            "海报",
            "插画",
        ],
    ),
    (
        "page_render",
        &[
            "render",
            "rendered",
            "render page",
            "page preview",
            "preview",
            "headless browser",
            "chromium",
            "visual check",
            "frontend preview",
            "webpage preview",
            "ui",
            "渲染",
            "预览",
            "实际打开",
            "真实浏览器",
            "看看效果",
            "网页效果",
            "页面效果",
            "前端页面",
            "界面效果",
        ],
    ),
    (
        "browser_action",
        &[
            "click",
            "press",
            "tap",
            "type",
            "fill",
            "input",
            "submit",
            "navigate",
            "browse",
            "dropdown",
            "checkbox",
            "scroll",
            "web page",
            "webpage",
            "website",
            "button",
            "form field",
            "浏览器",
            "网页操作",
            "点击页面",
            "网页填写",
        ],
    ),
    (
        "create",
        &[
            "create",
            "make",
            "generate",
            "add",
            "new",
            "build",
            "produce",
            "创建",
            "新建",
            "生成",
            "制作",
            "添加",
            "做一份",
            "做一个",
            "做个",
            "做段",
            "做条",
            "画一张",
        ],
    ),
    (
        "authenticate",
        &[
            "login",
            "log in",
            "sign in",
            "signin",
            "authenticate",
            "authentication",
            "authorize",
            "authorization",
            "access approval",
            "not_logged_in",
            "登录",
            "登陆",
            "登入",
            "认证",
            "鉴权",
            "授权",
            "开通权限",
        ],
    ),
    (
        "download",
        &[
            "download",
            "save",
            "copy",
            "export",
            "archive",
            "zip",
            "install",
            "unzip",
            "staging",
            "local",
            "latest",
            "下载",
            "保存",
            "拷贝",
            "复制",
            "导出",
            "压缩包",
            "安装",
            "解压",
            "服务器",
            "本地",
            "最新版",
        ],
    ),
    (
        "list",
        &[
            "list",
            "show",
            "open",
            "what",
            "which",
            "see",
            "列出",
            "查看",
            "看看",
            "有哪些",
            "显示",
        ],
    ),
];

pub fn is_name_weighted_concept(concept: &str) -> bool {
    matches!(
        concept,
        "@search"
            | "@edit"
            | "@cancel"
            | "@create"
            | "@list"
            | "@download"
            | "@authenticate"
            | "@slides"
            | "@video"
            | "@image"
            | "@page_render"
            | "@browser_action"
    )
}

struct ConceptIndex {
    token_concepts: HashMap<&'static str, Vec<&'static str>>,
    phrase_concepts: Vec<(&'static str, &'static str)>,
}

fn concept_index() -> &'static ConceptIndex {
    static IDX: OnceLock<ConceptIndex> = OnceLock::new();
    IDX.get_or_init(|| {
        let mut token_sets: HashMap<&'static str, HashSet<&'static str>> = HashMap::new();
        let mut phrase_concepts: Vec<(&'static str, &'static str)> = Vec::new();
        for &(concept, aliases) in SEARCH_CONCEPTS {
            for &alias in aliases {
                let has_cjk = alias
                    .chars()
                    .any(|c| ('\u{3400}'..='\u{9fff}').contains(&c));
                if alias.contains(' ') || has_cjk {
                    phrase_concepts.push((alias, concept));
                } else {
                    token_sets.entry(alias).or_default().insert(concept);
                }
            }
        }
        let mut token_concepts: HashMap<&'static str, Vec<&'static str>> = HashMap::new();
        for (alias, set) in token_sets {
            let ordered: Vec<&'static str> = SEARCH_CONCEPTS
                .iter()
                .map(|(c, _)| *c)
                .filter(|c| set.contains(c))
                .collect();
            token_concepts.insert(alias, ordered);
        }
        ConceptIndex {
            token_concepts,
            phrase_concepts,
        }
    })
}

fn word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)[a-z0-9_./:+-]+|[\u{3400}-\u{9fff}]+").expect("valid regex"))
}

fn split_sep_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[_./:+-]+").expect("valid regex"))
}

pub fn extract_terms(text_lower: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for m in word_re().find_iter(text_lower) {
        let word = m.as_str();
        let is_cjk = word.chars().all(|c| ('\u{3400}'..='\u{9fff}').contains(&c));
        if is_cjk {
            if !word.is_empty() && word.chars().count() <= 12 {
                out.push(word.to_string());
            }
        } else {
            out.push(word.to_string());
            for part in split_sep_re().split(word) {
                if !part.is_empty() && part != word {
                    out.push(part.to_string());
                }
            }
        }
    }
    let idx = concept_index();
    let mut concepts: HashSet<&'static str> = HashSet::new();
    let unique_terms: HashSet<&str> = out.iter().map(String::as_str).collect();
    for term in unique_terms {
        if let Some(cs) = idx.token_concepts.get(term) {
            for &c in cs {
                concepts.insert(c);
            }
        }
    }
    for &(phrase, concept) in &idx.phrase_concepts {
        if text_lower.contains(phrase) {
            concepts.insert(concept);
        }
    }
    for &(concept, _) in SEARCH_CONCEPTS {
        if concepts.contains(concept) {
            out.push(format!("@{concept}"));
        }
    }
    out
}

// ── Request-Local Conservative Native Routing & Sticky Union ─────────────

const ALWAYS_ROUTE_KEYS: &[&str] = &[
    "read_files",
    "inspect_image",
    "inspect_video",
    "knowledge",
    "skills",
    "todo",
    "mcp",
    "custom",
    "swarm",
    "background",
    "tool_result_artifacts",
    "timer_watcher",
    "tool_effect_inspection",
];

fn route_keywords(group: &str) -> Vec<String> {
    match group {
        "search" => vec![
            "search", "research", "browse", "online", "latest", "news", "查找", "搜索", "检索",
            "联网", "最新", "调研", "网页", "http",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        "project" => vec![
            "code",
            "repo",
            "file",
            "test",
            "bug",
            "fix",
            "implement",
            "build",
            "terminal",
            "command",
            "代码",
            "仓库",
            "文件",
            "测试",
            "修复",
            "实现",
            "构建",
            "命令",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        "browser" => vec![
            "browser",
            "page",
            "dom",
            "click",
            "tab",
            "cookie",
            "浏览器",
            "页面",
            "点击",
            "标签页",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        "download" => vec![
            "download",
            "save",
            "copy",
            "archive",
            "zip",
            "install",
            "unzip",
            "export",
            "下载",
            "保存",
            "拷贝",
            "复制",
            "压缩包",
            "安装",
            "解压",
            "导出",
            "最新版",
            "本地",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        "desktop" => vec![
            "desktop",
            "clipboard",
            "application",
            "桌面",
            "剪贴板",
            "应用",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        "image" => route_capability_aliases("image"),
        "video" => {
            let mut v: Vec<String> = vec![
                "motion",
                "animation",
                "report",
                "research report",
                "动画",
                "报告",
            ]
            .into_iter()
            .map(String::from)
            .collect();
            v.extend(route_capability_aliases("video"));
            v
        }
        "page_preview" => route_capability_aliases("page_preview"),
        "conversation" => vec![
            "conversation",
            "peer",
            "project board",
            "charter",
            "会话",
            "对话",
            "协作",
            "看板",
            "章程",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        "memory" => vec!["remember", "memory", "recall", "记住", "记忆", "回忆"]
            .into_iter()
            .map(String::from)
            .collect(),
        "scheduler" => vec![
            "schedule",
            "timer",
            "remind",
            "later",
            "cron",
            "定时",
            "提醒",
            "计划任务",
            "稍后",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        _ => Vec::new(),
    }
}

fn matches_route_group(text: &str, group: &str) -> bool {
    route_keywords(group)
        .iter()
        .any(|term| text.contains(term.as_str()))
}

fn bare_code_word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b(code|repo|test|bug|file)\b").expect("valid regex"))
}

pub fn latest_user_text(messages: &Value) -> String {
    let Some(arr) = messages.as_array() else {
        return String::new();
    };
    for msg in arr.iter().rev() {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        if obj.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        match obj.get("content") {
            Some(Value::String(s)) => return s.to_lowercase(),
            Some(Value::Array(blocks)) => {
                let parts: Vec<String> = blocks
                    .iter()
                    .filter_map(Value::as_object)
                    .map(|b| {
                        b.get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_lowercase()
                    })
                    .collect();
                return parts.join(" ");
            }
            _ => return String::new(),
        }
    }
    String::new()
}

#[derive(Default)]
pub struct StickyExposureCache {
    order: VecDeque<String>,
    entries: HashMap<String, (HashSet<String>, Instant)>,
}

impl StickyExposureCache {
    pub fn union(&mut self, key: &str, selected: HashSet<String>) -> HashSet<String> {
        let now = Instant::now();
        while let Some(oldest_key) = self.order.front() {
            let expired = self.entries.get(oldest_key).is_none_or(|(_, touched)| {
                now.duration_since(*touched).as_secs_f64() > STICKY_TTL_SECONDS
            });
            if expired {
                if let Some(removed) = self.order.pop_front() {
                    self.entries.remove(&removed);
                }
            } else {
                break;
            }
        }
        let mut union = if let Some((prev, _)) = self.entries.remove(key) {
            self.order.retain(|k| k != key);
            prev
        } else {
            HashSet::new()
        };
        union.extend(selected);
        self.order.push_back(key.to_string());
        self.entries.insert(key.to_string(), (union.clone(), now));
        union
    }

    pub fn clear(&mut self) {
        self.order.clear();
        self.entries.clear();
    }
}

pub fn routed_native_spec_keys(
    ctx: &Map<String, Value>,
    specs: &[Value],
    sticky: &mut StickyExposureCache,
) -> Vec<String> {
    let text = ctx
        .get("messages")
        .map(latest_user_text)
        .unwrap_or_default();
    let mut selected: HashSet<String> =
        ALWAYS_ROUTE_KEYS.iter().map(|s| (*s).to_string()).collect();

    let search_mode = ctx
        .get("search_mode")
        .and_then(Value::as_str)
        .unwrap_or("off");
    let search_enabled = ctx
        .get("search_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let fetch_enabled = ctx
        .get("fetch_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let browser_enabled = ctx
        .get("browser_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let desktop_enabled = ctx
        .get("desktop_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let image_gen_enabled = ctx
        .get("image_gen_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let human_guidance_enabled = ctx
        .get("human_guidance_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let scheduler_enabled = ctx
        .get("scheduler_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let project_enabled = ctx
        .get("project_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let code_exec_enabled = ctx
        .get("code_exec_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_conv_ref = ctx
        .get("has_conv_ref")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if matches!(search_mode, "single" | "multi") || search_enabled {
        selected.insert("search".into());
        selected.insert("fetch".into());
        selected.insert("search_settings".into());
    } else if fetch_enabled {
        selected.insert("fetch".into());
    }
    if browser_enabled {
        selected.insert("browser".into());
    }
    if desktop_enabled {
        selected.insert("desktop".into());
    }
    if image_gen_enabled {
        selected.insert("image_gen".into());
    }
    if human_guidance_enabled {
        selected.insert("human_guidance".into());
    }
    if scheduler_enabled {
        selected.insert("scheduler".into());
    }
    let cfg = ctx.get("cfg").and_then(Value::as_object);
    if cfg
        .and_then(|c| c.get("memoryEnabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true)
    {
        selected.insert("memory".into());
    }
    if cfg
        .and_then(|c| c.get("mcpEnabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true)
    {
        selected.insert("mcp".into());
    }

    if project_enabled || code_exec_enabled || matches_route_group(&text, "project") {
        selected.insert("project".into());
        selected.insert("page_preview".into());
    }
    if project_enabled {
        selected.insert("conv_ref".into());
        selected.insert("project_integration".into());
    }
    if matches_route_group(&text, "search") {
        selected.insert("search".into());
        selected.insert("fetch".into());
        selected.insert("search_settings".into());
    }
    if matches_route_group(&text, "browser") {
        selected.insert("browser".into());
    }
    if matches_route_group(&text, "desktop") {
        selected.insert("desktop".into());
    }
    if matches_route_group(&text, "image") {
        selected.insert("image_gen".into());
    }
    if matches_route_group(&text, "video") {
        selected.insert("motion_video".into());
        selected.insert("produce".into());
        selected.insert("page_preview".into());
    }
    if matches_route_group(&text, "page_preview") {
        selected.insert("page_preview".into());
    }
    if matches_route_group(&text, "conversation") || has_conv_ref {
        selected.insert("conv_ref".into());
        selected.insert("project_integration".into());
    }
    if matches_route_group(&text, "memory") {
        selected.insert("memory".into());
    }
    if matches_route_group(&text, "scheduler") {
        selected.insert("scheduler".into());
    }

    let mut active_groups = selected.clone();
    if matches_route_group(&text, "download") {
        active_groups.insert("download".into());
    }
    let mut changed = true;
    while changed {
        changed = false;
        for spec in specs {
            let Some(sm) = spec.as_object() else {
                continue;
            };
            let matches_any = sm
                .get("native_route_groups")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .any(|g| active_groups.contains(g))
                });
            if !matches_any {
                continue;
            }
            let key = sm.get("key").and_then(Value::as_str).unwrap_or("");
            if !key.is_empty() && !selected.contains(key) {
                selected.insert(key.to_string());
                active_groups.insert(key.to_string());
                changed = true;
            }
        }
    }
    selected.remove("");

    if !project_enabled && !bare_code_word_re().is_match(&text) {
        selected.insert("search".into());
        selected.insert("fetch".into());
    }

    let conv = ctx
        .get("conv_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let final_set = if conv.is_empty() {
        selected
    } else {
        let owner = ctx
            .get("owner_user_id")
            .and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
            })
            .unwrap_or(0);
        let key = format!("{owner}:{conv}");
        sticky.union(&key, selected)
    };
    let mut out: Vec<String> = final_set.into_iter().collect();
    out.sort();
    out
}

// ── Disclosure State ─────────────────────────────────────────────────────

pub fn schema_fingerprint(schema: &Value) -> String {
    let target = if schema.is_object() {
        schema.clone()
    } else {
        Value::Object(Map::new())
    };
    let payload = dump_python_json(&target, false, true);
    let mut hasher = Sha256::new();
    hasher.update(payload.as_bytes());
    let digest = hex::encode(hasher.finalize());
    digest[..24].to_string()
}

fn clip_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

pub fn argument_signature(schema: &Value) -> Map<String, Value> {
    let Some(map) = schema.as_object() else {
        return Map::new();
    };
    let prop_names: Vec<String> = map
        .get("properties")
        .and_then(Value::as_object)
        .map(|props| {
            props
                .keys()
                .map(|k| clip_chars(k, SIGNATURE_ARGUMENT_NAME_LENGTH))
                .collect()
        })
        .unwrap_or_default();
    let required_all: Vec<String> = map
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| clip_chars(s, SIGNATURE_ARGUMENT_NAME_LENGTH))
                .collect()
        })
        .unwrap_or_default();
    let required_set: HashSet<&str> = required_all.iter().map(String::as_str).collect();
    let required: Vec<Value> = required_all
        .iter()
        .take(SIGNATURE_ARGUMENT_NAME_LIMIT)
        .cloned()
        .map(Value::String)
        .collect();
    let optional: Vec<Value> = prop_names
        .iter()
        .filter(|name| !required_set.contains(name.as_str()))
        .take(SIGNATURE_ARGUMENT_NAME_LIMIT)
        .cloned()
        .map(Value::String)
        .collect();
    let mut out = Map::new();
    if !required.is_empty() {
        out.insert("required".into(), Value::Array(required));
    }
    if !optional.is_empty() {
        out.insert("optional".into(), Value::Array(optional));
    }
    out
}

fn normalized_signature(value: &Value) -> Map<String, Value> {
    let Some(map) = value.as_object() else {
        return Map::new();
    };
    let mut out = Map::new();
    for key in ["required", "optional"] {
        let Some(names) = map.get(key).and_then(Value::as_array) else {
            continue;
        };
        let cleaned: Vec<Value> = names
            .iter()
            .filter_map(Value::as_str)
            .filter(|s| !s.is_empty())
            .take(SIGNATURE_ARGUMENT_NAME_LIMIT)
            .map(|s| Value::String(clip_chars(s, SIGNATURE_ARGUMENT_NAME_LENGTH)))
            .collect();
        if !cleaned.is_empty() {
            out.insert(key.into(), Value::Array(cleaned));
        }
    }
    out
}

pub fn normalized_entries(value: &Value) -> Vec<Map<String, Value>> {
    let source = match value.as_object() {
        Some(obj) => obj.get("entries"),
        None => Some(value),
    };
    let Some(arr) = source.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut entries: Vec<Map<String, Value>> = Vec::new();
    let mut by_name: HashMap<String, usize> = HashMap::new();
    for raw in arr {
        let Some(obj) = raw.as_object() else {
            continue;
        };
        let name = clip_chars(
            obj.get("name").and_then(Value::as_str).unwrap_or("").trim(),
            160,
        );
        let fp = clip_chars(
            obj.get("schemaFingerprint")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim(),
            64,
        );
        if name.is_empty() || fp.is_empty() {
            continue;
        }
        let mut row = Map::new();
        row.insert("name".into(), Value::String(name.clone()));
        row.insert("schemaFingerprint".into(), Value::String(fp));
        if let Some(sig_val) = obj.get("signature") {
            let sig = normalized_signature(sig_val);
            if !sig.is_empty() {
                row.insert("signature".into(), Value::Object(sig));
            }
        }
        if let Some(&prev_idx) = by_name.get(&name) {
            entries[prev_idx] = row;
        } else {
            by_name.insert(name, entries.len());
            entries.push(row);
        }
    }
    if entries.len() > TOOL_DISCLOSURE_STATE_MAXIMUM {
        let drop_n = entries.len() - TOOL_DISCLOSURE_STATE_MAXIMUM;
        entries.drain(..drop_n);
    }
    entries
}

pub fn disclosed_names_for_catalog(state: &Value, catalog: &[Value]) -> Vec<String> {
    let fingerprints: HashMap<String, String> = normalized_entries(state)
        .into_iter()
        .filter_map(|row| {
            let n = row.get("name")?.as_str()?.to_string();
            let fp = row.get("schemaFingerprint")?.as_str()?.to_string();
            Some((n, fp))
        })
        .collect();
    let mut disclosed: HashSet<String> = HashSet::new();
    for tool in catalog {
        let Some(obj) = tool.as_object() else {
            continue;
        };
        let func = obj
            .get("function")
            .and_then(Value::as_object)
            .unwrap_or(obj);
        let name = func
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if name.is_empty() {
            continue;
        }
        let schema = func.get("parameters").unwrap_or(&Value::Null);
        if fingerprints.get(name).map(String::as_str) == Some(schema_fingerprint(schema).as_str()) {
            disclosed.insert(name.to_string());
        }
    }
    let mut out: Vec<String> = disclosed.into_iter().collect();
    out.sort();
    out
}

pub fn record_search_items(existing_state: &Value, items: &[Value], catalog: &[Value]) -> Value {
    let mut catalog_schemas: HashMap<String, Value> = HashMap::new();
    for tool in catalog {
        let Some(obj) = tool.as_object() else {
            continue;
        };
        let func = obj
            .get("function")
            .and_then(Value::as_object)
            .unwrap_or(obj);
        let name = func
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !name.is_empty() {
            catalog_schemas.insert(
                name.to_string(),
                func.get("parameters").cloned().unwrap_or(Value::Null),
            );
        }
    }

    let entries = normalized_entries(existing_state);
    let mut order: Vec<String> = Vec::with_capacity(entries.len() + items.len());
    let mut fingerprints: HashMap<String, String> = HashMap::new();
    let mut signatures: HashMap<String, Map<String, Value>> = HashMap::new();
    for row in entries {
        let name = row
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let fp = row
            .get("schemaFingerprint")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        order.push(name.clone());
        fingerprints.insert(name.clone(), fp);
        if let Some(sig) = row.get("signature").and_then(Value::as_object) {
            if !sig.is_empty() {
                signatures.insert(name, sig.clone());
            }
        }
    }

    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let name = clip_chars(
            obj.get("name").and_then(Value::as_str).unwrap_or("").trim(),
            160,
        );
        if name.is_empty() {
            continue;
        }
        let schema = catalog_schemas
            .get(&name)
            .or_else(|| obj.get("arguments_schema"))
            .unwrap_or(&Value::Null);
        if fingerprints.contains_key(&name) {
            order.retain(|x| x != &name);
        }
        order.push(name.clone());
        fingerprints.insert(name.clone(), schema_fingerprint(schema));
        let sig = argument_signature(schema);
        if sig.is_empty() {
            signatures.remove(&name);
        } else {
            signatures.insert(name, sig);
        }
    }

    if order.len() > TOOL_DISCLOSURE_STATE_MAXIMUM {
        let drop_n = order.len() - TOOL_DISCLOSURE_STATE_MAXIMUM;
        order.drain(..drop_n);
    }

    let out_entries: Vec<Value> = order
        .into_iter()
        .map(|name| {
            let mut row = Map::new();
            row.insert("name".into(), Value::String(name.clone()));
            row.insert(
                "schemaFingerprint".into(),
                Value::String(fingerprints.get(&name).cloned().unwrap_or_default()),
            );
            if let Some(sig) = signatures.get(&name) {
                if !sig.is_empty() {
                    row.insert("signature".into(), Value::Object(sig.clone()));
                }
            }
            Value::Object(row)
        })
        .collect();

    let mut out = Map::new();
    out.insert(
        "contractVersion".into(),
        Value::String(TOOL_DISCLOSURE_STATE_CONTRACT.into()),
    );
    out.insert("entries".into(), Value::Array(out_entries));
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn route_aliases_omit_short_ascii() {
        let aliases = route_capability_aliases("page_preview");
        assert!(!aliases.contains(&"ui".to_string()));
        assert!(aliases.contains(&"preview".to_string()));
        assert!(aliases.contains(&"渲染".to_string()));
    }

    #[test]
    fn extract_terms_maps_concepts() {
        let terms = extract_terms("find symbol references in 源码");
        assert!(terms.contains(&"@search".to_string()));
        assert!(terms.contains(&"@code_reference".to_string()));
        assert!(terms.contains(&"@source_code".to_string()));
    }

    #[test]
    fn disclosure_records_and_matches_catalog() {
        let catalog = vec![json!({
            "type": "function",
            "function": {
                "name": "demo_tool",
                "parameters": {"type": "object", "properties": {"a": {"type": "string"}, "b": {"type": "integer"}}, "required": ["a"]}
            }
        })];
        let state = record_search_items(&Value::Null, &[json!({"name": "demo_tool"})], &catalog);
        let names = disclosed_names_for_catalog(&state, &catalog);
        assert_eq!(names, vec!["demo_tool"]);
    }
}
