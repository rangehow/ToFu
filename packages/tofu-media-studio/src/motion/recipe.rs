//! Topic -> scenes.json pure-domain helpers (port of `packages/tofu-media-studio/src`).

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};
use url::Url;

use crate::common::{as_finite_f64, compact_ws, py_round, py_str_or_empty, RpcError};

pub const DEFAULT_MAX_SCENES: usize = 8;
pub const MIN_SCENE_S: f64 = 2.5;
pub const MAX_SCENE_S: f64 = 15.0;
pub const FALLBACK_CHARS_PER_SECOND: f64 = 4.2;
pub const SOURCES_CARD_S: f64 = 3.5;
pub const MAX_ASSET_PROMPT: usize = 1200;

pub const ASSET_ROLES: &[&str] = &["subject", "diagram", "background"];
pub const ASSET_ROLES_REQUIRING_FILE: &[&str] = &["subject", "diagram"];
pub const MEDIA_QUERY_KINDS: &[&str] = &["image", "video", "gif", "webpage"];
pub const VISUAL_MODALITIES: &[&str] = &[
    "generated-still",
    "stock-video",
    "stock-gif",
    "web-capture",
    "native-data",
    "native-diagram",
    "kinetic-type",
    "hybrid",
];

static URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"https?://[^\s)>\]"']+"#).expect("valid regex"));
static JSON_BLOCK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)\{.*\}").expect("valid regex"));
static SOURCE_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^S\d+$").expect("valid regex"));

use tofu_bytes_util::truncate_chars;

fn compact_all(s: &str) -> String {
    compact_ws(s, usize::MAX)
}

fn compact_limit(v: Option<&Value>, limit: usize) -> String {
    let raw = py_str_or_empty(v);
    compact_ws(&raw, limit)
}

fn url_host(raw: &str) -> String {
    if let Ok(parsed) = Url::parse(raw) {
        let host = parsed.host_str().unwrap_or("");
        if let Some(port) = parsed.port() {
            format!("{host}:{port}").to_lowercase()
        } else {
            host.to_lowercase()
        }
    } else {
        String::new()
    }
}

pub fn normalise_source_ids(
    raw: Option<&Value>,
    valid_ids: &[String],
    limit: usize,
) -> Vec<String> {
    let Some(arr) = raw.and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    if limit == 0 {
        return Vec::new();
    }
    let allowed: HashSet<&str> = valid_ids.iter().map(|s| s.as_str()).collect();
    let mut out: Vec<String> = Vec::new();
    for val in arr {
        let sid = py_str_or_empty(Some(val)).trim().to_uppercase();
        if !SOURCE_ID_RE.is_match(&sid) {
            continue;
        }
        if !allowed.is_empty() && !allowed.contains(sid.as_str()) {
            continue;
        }
        if !out.contains(&sid) {
            out.push(sid);
        }
        if out.len() >= limit {
            break;
        }
    }
    out
}

pub fn normalise_assets(raw: Option<&Value>) -> Vec<Value> {
    let Some(arr) = raw.and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out: Vec<Value> = Vec::new();
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let prompt = compact_limit(obj.get("prompt"), MAX_ASSET_PROMPT);
        if prompt.is_empty() {
            continue;
        }
        let mut role = py_str_or_empty(obj.get("role")).trim().to_lowercase();
        if !ASSET_ROLES.contains(&role.as_str()) {
            role = "background".to_string();
        }
        let mut brief = Map::new();
        brief.insert("role".to_string(), Value::String(role));
        brief.insert("prompt".to_string(), Value::String(prompt));
        let semantic_target = compact_limit(
            obj.get("semantic_target")
                .filter(|v| !is_falsy_val(v))
                .or_else(|| obj.get("supports")),
            280,
        );
        if !semantic_target.is_empty() {
            brief.insert(
                "semantic_target".to_string(),
                Value::String(semantic_target),
            );
        }
        out.push(Value::Object(brief));
        if out.len() >= 3 {
            break;
        }
    }
    out
}

fn is_falsy_val(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Bool(b) => !*b,
        Value::String(s) => s.is_empty(),
        Value::Number(n) => n.as_f64().is_some_and(|x| x == 0.0),
        Value::Array(a) => a.is_empty(),
        Value::Object(m) => m.is_empty(),
    }
}

pub fn normalise_media_queries(raw: Option<&Value>, max_items: usize) -> Vec<Value> {
    let Some(arr) = raw.and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    if max_items == 0 {
        return Vec::new();
    }
    let mut out: Vec<Value> = Vec::new();
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let query = compact_limit(obj.get("query"), 500);
        let semantic_target = compact_limit(
            obj.get("semantic_target")
                .filter(|v| !is_falsy_val(v))
                .or_else(|| obj.get("must_show")),
            280,
        );
        if query.is_empty() || semantic_target.is_empty() {
            continue;
        }
        let raw_kind = obj
            .get("kind")
            .filter(|v| !is_falsy_val(v))
            .map(|v| py_str_or_empty(Some(v)))
            .unwrap_or_else(|| "image".to_string());
        let mut kind = raw_kind.trim().to_lowercase();
        if !MEDIA_QUERY_KINDS.contains(&kind.as_str()) {
            kind = "image".to_string();
        }
        let mut req = Map::new();
        req.insert("kind".to_string(), Value::String(kind));
        req.insert("query".to_string(), Value::String(query));
        req.insert(
            "semantic_target".to_string(),
            Value::String(semantic_target),
        );
        let source_url = compact_limit(obj.get("source_url"), 4096);
        if source_url.starts_with("https://") || source_url.starts_with("http://") {
            req.insert("source_url".to_string(), Value::String(source_url));
        }
        let license_hint = compact_limit(obj.get("license_hint"), 160);
        if !license_hint.is_empty() {
            req.insert("license_hint".to_string(), Value::String(license_hint));
        }
        out.push(Value::Object(req));
        if out.len() >= max_items {
            break;
        }
    }
    out
}

/// Turn web-search results into fact cards `{id, point, url, host, title, ...}`.
pub fn cards_from_results(results: &[Value]) -> Vec<Value> {
    let mut cards: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for r in results {
        let Some(obj) = r.as_object() else {
            continue;
        };
        let mut url = obj
            .get("url")
            .filter(|v| !is_falsy_val(v))
            .or_else(|| obj.get("link").filter(|v| !is_falsy_val(v)))
            .map(|v| py_str_or_empty(Some(v)).trim().to_string())
            .unwrap_or_default();
        if url.is_empty() {
            let body = obj
                .get("content")
                .filter(|v| !is_falsy_val(v))
                .or_else(|| obj.get("snippet").filter(|v| !is_falsy_val(v)))
                .map(|v| py_str_or_empty(Some(v)))
                .unwrap_or_default();
            if let Some(m) = URL_RE.find(&body) {
                url = m.as_str().to_string();
            }
        }
        let url_low = url.to_lowercase();
        if url.is_empty() || (!url_low.starts_with("http://") && !url_low.starts_with("https://")) {
            continue;
        }
        if !seen.insert(url.clone()) {
            continue;
        }
        let raw_point = obj
            .get("snippet")
            .filter(|v| !is_falsy_val(v))
            .or_else(|| obj.get("content").filter(|v| !is_falsy_val(v)))
            .or_else(|| obj.get("title").filter(|v| !is_falsy_val(v)))
            .map(|v| py_str_or_empty(Some(v)).trim().to_string())
            .unwrap_or_default();
        let point = compact_ws(&raw_point, 400);
        if point.is_empty() {
            continue;
        }
        let host_raw = url_host(&url);
        let host = host_raw
            .strip_prefix("www.")
            .unwrap_or(&host_raw)
            .to_string();
        let title = truncate_chars(py_str_or_empty(obj.get("title")).trim(), 200);
        cards.push(json!({
            "id": format!("S{}", cards.len() + 1),
            "point": point,
            "url": url,
            "host": host,
            "title": title,
            "published_at": "",
            "query_lane": "background",
            "query_lanes": ["background"],
            "freshness": "none",
            "source_hints": [],
        }));
    }
    cards
}

/// Build the script-generation prompt from pre-formatted research cards and signals.
pub fn build_script_prompt(
    topic: &str,
    numbered: &str,
    signals: &Value,
    today: &str,
    lang: &str,
    max_scenes: i64,
    gate_feedback: &[String],
) -> String {
    let join_list = |key: &str| -> String {
        let items: Vec<String> = signals
            .get(key)
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .map(|v| py_str_or_empty(Some(v)))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if items.is_empty() {
            "none".to_string()
        } else {
            items.join(",")
        }
    };
    let signal_doc = format!(
        "Automated temporal scan (not an authority verdict): \
         current_status_sources={}; \
         prices corroborated by 2+ independent hosts={}; \
         single-host price candidates={}.\n",
        join_list("status_source_ids"),
        join_list("corroborated_price_values"),
        join_list("single_source_price_values"),
    );
    let feedback_doc = if !gate_feedback.is_empty() {
        let joined = gate_feedback
            .iter()
            .take(6)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n- ");
        format!("Previous script attempt was rejected. Correct every item below:\n- {joined}\n")
    } else {
        String::new()
    };
    let max_beats = max_scenes - 1;
    if lang == "zh" {
        format!(
            "今天是 {today}。你是一名品牌短片与科普短视频编导。请把下面这些带来源的事实卡片,\
改写成一段口语化、准确、适合配音的短视频脚本,主题是《{topic}》。\n\n\
严格要求:\n\
1. 输出 JSON:{{\"title\":\"...\",\"beats\":[{{\"text\":\"口播\",\
\"on_screen\":\"画面短文案\",\"visual\":\"构图与动效方向\",\
\"visual_modality\":\"generated-still|stock-video|stock-gif|\
web-capture|native-data|native-diagram|kinetic-type|hybrid\",\
\"source_ids\":[\"S1\"],\
\"assets\":[{{\"role\":\"subject|diagram|background\",\
\"semantic_target\":\"该素材必须在画面中支撑的具体对象/部位/判断\",\
\"prompt\":\"English text-free image prompt\"}}],\
\"media_queries\":[{{\"kind\":\"image|video|gif|webpage\",\
\"query\":\"可检索的具体查询\",\"semantic_target\":\"必须真实可见的对象/行为\"}}]}}]}}。\n\
2. beats 数量在 3 到 {max_beats} 之间(不含片尾来源卡,系统会自动追加)。\n\
3. text 每段 1~3 句,口语、连贯、可直接配音;on_screen 是不超过18字的标题式短句。\n\
4. visual 明确主体、景别、空间层次和一个可执行动效,相邻镜头不能同构。\n\
5. 每个内容镜头给 1~2 个 assets。具体汽车/人物/场景用 subject;解释结构用 diagram;\
纯转场才可为空。prompt 必须英文、无文字、无 Logo、无水印,不得要求生成图表文字。\n\
   semantic_target 必须明确写出素材要证明的可见对象、部位或关系;例如要讲\
“纯平地板”就必须要求看见地板/中央通道,不能用窗户或泛化座舱图代替。\n\
6. 每个包含事实陈述的 beat 必须在 source_ids 列出支持它的 [S#];\
不得用“片尾有来源”代替逐镜证据关联。\n\
7. 先处理当前状态:只要 current/official 车道出现发布、预售、价格\
更新,脚本必须引用对应 [S#],严格区分预售价、最终售价、传闻和估算;\
较新证据已公布预售价时不得说“价格尚未公布”。\n\
8. 精确价格/日期/参数优先第一方页面;若只有二手来源,必须两家独立\
来源一致才写成确定数字。只依据事实卡片,不得编造。\n\
9. stock-video/stock-gif/web-capture 镜头必须给 media_queries;\
native-data/native-diagram 不得伪造数据,优先用原生可编辑图形。\n\
10. 只输出 JSON 本身,不要解释、不要代码围栏。\n\n\
{signal_doc}{feedback_doc}事实卡片:\n{numbered}"
        )
    } else {
        format!(
            "Today is {today}. You are a brand-film and explainer writer. Rewrite the sourced fact \
cards below into a spoken, accurate, voice-over-ready short-video \
script about \"{topic}\".\n\n\
Strict requirements:\n\
1. Output JSON: {{\"title\":\"...\",\"beats\":[{{\"text\":\"...\",\
\"on_screen\":\"...\",\"visual\":\"...\",\"visual_modality\":\"\
generated-still|stock-video|stock-gif|web-capture|native-data|\
native-diagram|kinetic-type|hybrid\",\"source_ids\":[\"S1\"],\
\"assets\":[{{\"role\":\
\"subject|diagram|background\",\"semantic_target\":\"visible object/detail \
that supports the claim\",\"prompt\":\"English text-free image \
prompt\"}}],\"media_queries\":[{{\"kind\":\"image|video|gif|webpage\",\
\"query\":\"specific searchable query\",\"semantic_target\":\"object or \
action that must be visible\"}}]}}]}}.\n\
2. Between 3 and {max_beats} beats (the sources card is \
appended automatically).\n\
3. text is 1-3 spoken sentences; on_screen is a short headline; \
visual names composition, depth and one executable motion idea.\n\
4. Give each content beat 1-2 real asset briefs; prompts are English, \
text-free, logo-free and watermark-free. Never ask image generation \
to draw charts or labels. semantic_target names the visible object, \
part or relationship the asset must actually prove; never substitute \
a generic cabin/window image for a floor or rail claim.\n\
5. Every factual beat lists its supporting [S#] values in source_ids; \
end credits do not replace beat-level grounding.\n\
6. Address current-state evidence first. Distinguish presale price, \
final price, rumor and estimate; never say price is unannounced when \
newer evidence announces a presale price. Exact prices/dates/specs \
need a first-party card or agreement across two independent hosts.\n\
7. Ground every claim in the cards; invent no specs, prices, dates or promises.\n\
8. stock-video/stock-gif/web-capture beats require media_queries. \
Native data/diagram beats use editable graphics and never invent data.\n\
9. Output ONLY the JSON — no commentary, no fences.\n\n\
{signal_doc}{feedback_doc}Fact cards:\n{numbered}"
        )
    }
}

/// Extract and validate the script JSON object from an LLM reply.
pub fn parse_script(content: &str) -> Result<Value, RpcError> {
    let text = content.trim();
    let Some(m) = JSON_BLOCK_RE.find(text) else {
        return Err(RpcError::value_error("no JSON object in script reply"));
    };
    let raw: Value = serde_json::from_str(m.as_str())
        .map_err(|e| RpcError::value_error(format!("invalid JSON in script reply: {e}")))?;
    let Some(obj) = raw.as_object() else {
        return Err(RpcError::value_error("script JSON is not an object"));
    };
    let has_segs = obj.get("segments").is_some_and(|v| v.is_array());
    let has_beats = obj.get("beats").is_some_and(|v| v.is_array());
    if !has_segs && !has_beats {
        return Err(RpcError::value_error(
            "script JSON has neither segments nor beats array",
        ));
    }
    Ok(raw)
}

/// Format the end-card sources credit line from fact cards.
pub fn sources_line(cards: &[Value], lang: &str) -> String {
    let mut hosts: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for c in cards {
        let url_str = py_str_or_empty(c.get("url"));
        let host = if let Ok(parsed) = Url::parse(&url_str) {
            let netloc = if let Some(port) = parsed.port() {
                format!("{}:{port}", parsed.host_str().unwrap_or(""))
            } else {
                parsed.host_str().unwrap_or("").to_string()
            };
            netloc.replace("www.", "")
        } else {
            String::new()
        };
        if !host.is_empty() && seen.insert(host.clone()) {
            hosts.push(host);
        }
        if hosts.len() >= 4 {
            break;
        }
    }
    let joined = hosts.join(" · ");
    if lang == "zh" {
        if joined.is_empty() {
            "资料来源见简介".to_string()
        } else {
            format!("资料来源:{joined}")
        }
    } else if joined.is_empty() {
        "Sources in description".to_string()
    } else {
        format!("Sources: {joined}")
    }
}

pub fn normalise_visual_modality(
    value: Option<&Value>,
    assets: &[Value],
    media: &[Value],
) -> String {
    let modality = py_str_or_empty(value).trim().to_lowercase();
    if VISUAL_MODALITIES.contains(&modality.as_str()) {
        return modality;
    }
    if media
        .iter()
        .any(|item| item.get("kind").and_then(|v| v.as_str()) == Some("video"))
    {
        return "stock-video".to_string();
    }
    if media
        .iter()
        .any(|item| item.get("kind").and_then(|v| v.as_str()) == Some("gif"))
    {
        return "stock-gif".to_string();
    }
    if assets
        .iter()
        .any(|item| item.get("role").and_then(|v| v.as_str()) == Some("diagram"))
    {
        return "native-diagram".to_string();
    }
    if !assets.is_empty() {
        "generated-still".to_string()
    } else {
        "kinetic-type".to_string()
    }
}

/// Normalize one script draft into the checkpointed beat contract.
pub fn script_candidate(
    raw: &Value,
    topic: &str,
    lang: &str,
    research: &Value,
    max_scenes: usize,
    usage: &Value,
) -> Value {
    let cards: &[Value] = research
        .get("cards")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[]);
    let raw_beats: &[Value] = raw
        .get("beats")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[]);
    let valid_source_ids: Vec<String> =
        cards.iter().map(|c| py_str_or_empty(c.get("id"))).collect();
    let max_beats = max_scenes.saturating_sub(1);

    let mut beats: Vec<Value> = Vec::new();
    for item in raw_beats {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let spoken = compact_all(&py_str_or_empty(obj.get("text")));
        if spoken.is_empty() {
            continue;
        }
        let assets = normalise_assets(obj.get("assets"));
        let media_queries = normalise_media_queries(obj.get("media_queries"), 4);
        let modality =
            normalise_visual_modality(obj.get("visual_modality"), &assets, &media_queries);
        let sids = normalise_source_ids(obj.get("source_ids"), &valid_source_ids, 6);
        beats.push(json!({
            "text": spoken,
            "on_screen": compact_limit(obj.get("on_screen"), 88),
            "visual": compact_limit(obj.get("visual"), 800),
            "source_ids": sids,
            "assets": assets,
            "media_queries": media_queries,
            "visual_modality": modality,
        }));
    }

    let mut segments: Vec<String>;
    if !beats.is_empty() {
        beats.truncate(max_beats);
        segments = beats
            .iter()
            .map(|b| py_str_or_empty(b.get("text")))
            .collect();
    } else {
        segments = raw
            .get("segments")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .map(|s| compact_all(&py_str_or_empty(Some(s))))
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
    }
    segments.truncate(max_beats);

    let title_raw = raw
        .get("title")
        .filter(|v| !is_falsy_val(v))
        .map(|v| py_str_or_empty(Some(v)))
        .unwrap_or_else(|| topic.to_string());
    let title = title_raw.trim().to_string();
    let src_line = sources_line(cards, lang);

    let mut combined_sids: Vec<Value> = Vec::new();
    for beat in &beats {
        if let Some(arr) = beat.get("source_ids").and_then(|v| v.as_array()) {
            combined_sids.extend(arr.iter().cloned());
        }
    }
    if let Some(arr) = raw.get("source_ids").and_then(|v| v.as_array()) {
        combined_sids.extend(arr.iter().cloned());
    }
    let source_ids =
        normalise_source_ids(Some(&Value::Array(combined_sids)), &valid_source_ids, 12);

    let usage_out = if usage.is_object() {
        usage.clone()
    } else {
        json!({})
    };

    json!({
        "title": title,
        "segments": segments,
        "beats": beats,
        "source_ids": source_ids,
        "sources_line": src_line,
        "research_as_of": py_str_or_empty(research.get("as_of")),
        "usage": usage_out,
    })
}

pub fn script_score(candidate: &Value) -> i64 {
    let beats: &[Value] = candidate
        .get("beats")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[]);
    let modalities: HashSet<String> = beats
        .iter()
        .map(|b| py_str_or_empty(b.get("visual_modality")))
        .collect();
    let grounded = beats
        .iter()
        .filter(|b| {
            b.get("source_ids")
                .and_then(|v| v.as_array())
                .is_some_and(|a| !a.is_empty())
        })
        .count();
    let semantic_assets: usize = beats
        .iter()
        .flat_map(|b| {
            b.get("assets")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
        })
        .filter(|a| a.get("semantic_target").is_some_and(|v| !is_falsy_val(v)))
        .count();
    let media: usize = beats
        .iter()
        .map(|b| {
            b.get("media_queries")
                .and_then(|v| v.as_array())
                .map_or(0, |a| a.len())
        })
        .sum();
    let visual_directions: HashSet<String> = beats
        .iter()
        .filter(|b| b.get("visual").is_some_and(|v| !is_falsy_val(v)))
        .map(|b| py_str_or_empty(b.get("visual")).trim().to_lowercase())
        .collect();
    (beats.len() * 3
        + modalities.len() * 8
        + grounded * 4
        + semantic_assets * 2
        + media * 3
        + visual_directions.len() * 2) as i64
}

pub fn script_digest(candidate: &Value) -> Value {
    let keys = [
        "text",
        "on_screen",
        "visual",
        "visual_modality",
        "source_ids",
        "assets",
        "media_queries",
    ];
    let beats: Vec<Value> = candidate
        .get("beats")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .map(|beat| {
                    let mut m = Map::new();
                    for k in keys {
                        if let Some(v) = beat.get(k) {
                            if !is_falsy_val(v) {
                                m.insert(k.to_string(), v.clone());
                            }
                        }
                    }
                    Value::Object(m)
                })
                .collect()
        })
        .unwrap_or_default();
    json!({
        "title": candidate.get("title").cloned().unwrap_or(Value::Null),
        "beats": beats,
    })
}

pub fn build_source_beat_prompt(
    source_text: &str,
    lang: &str,
    max_scenes: i64,
    char_budget: i64,
    caption_capacity: i64,
) -> String {
    let body = truncate_chars(source_text, 24000);
    if lang == "zh" {
        format!(
            "你是科普短视频编导。把下面这份资料改写成一条短视频的分镜口播稿。\n\n\
严格要求:\n\
1. 输出 JSON:{{\"beats\": [{{\"text\": \"...\", \"on_screen\": \"...\", \
\"visual\": \"...\", \"assets\": [{{\"role\": \"subject\", \"prompt\": \"...\"}}]}}]}}。\n\
2. beats 数量 3 到 {max_scenes} 个。\n\
3. text = 该镜的口播旁白,**每条不超过 {char_budget} 字**,口语、\
连贯、可直接配音。\n\
4. on_screen = 该镜画面上出现的短文案,**每条不超过 \
{caption_capacity} 字**,是标题式短句而不是旁白全文。\n\
5. visual = 该镜的美术方向(构图/主体/动效意象),一句话。\n\
6. assets = 该镜**必须真实生成的图像素材**清单,1~2 件。每件写 \
{{\"role\": \"subject|diagram|background\", \"prompt\": \"...\"}}。\n\
   - subject:该镜的主体插画(讲一个具体事物/场景时用);\n\
   - diagram:解释性图示(讲机制/流程/对比时用);\n\
   - background:仅作背景肌理,可选。\n\
   prompt 用英文写,包含:主体 + 风格(flat vector / UI illustration / \
paper-cut collage 等)+ 配色 + negative 约束。**不要写\"图表\"这类\
可以用代码画出来的东西当 subject**——那应该由构图代码画。\n\
   纯过渡/停顿镜可以给空数组 [],但必须在 visual 里说明它是过渡。\n\
7. 只依据资料,不得编造;只输出 JSON,不要解释或代码围栏。\n\n\
资料:\n{body}"
        )
    } else {
        format!(
            "You are a science-explainer video writer. Rewrite the material below \
into the beats of a short video.\n\n\
Strict requirements:\n\
1. Output JSON: {{\"beats\": [{{\"text\": \"...\", \"on_screen\": \"...\", \
\"visual\": \"...\", \"assets\": [{{\"role\": \"subject\", \"prompt\": \"...\"}}]}}]}}.\n\
2. Between 3 and {max_scenes} beats.\n\
3. text = spoken narration for that beat, AT MOST {char_budget} \
characters each, voice-over ready.\n\
4. on_screen = the short caption drawn ON the frame, AT MOST \
{caption_capacity} characters each — a title-style line, NOT the \
narration.\n\
5. visual = art direction for that beat (composition / subject / \
motion idea), one sentence.\n\
6. assets = the image assets this beat MUST really generate, 1-2 of \
them. Each is {{\"role\": \"subject|diagram|background\", \"prompt\": \"...\"}}.\n\
   - subject: the hero illustration (a concrete thing or scene);\n\
   - diagram: an explanatory graphic (a mechanism, flow, contrast);\n\
   - background: texture only, optional.\n\
   Write prompt in English: subject + style (flat vector / UI \
illustration / paper-cut collage) + palette + negative constraints. \
Do NOT ask for a bar chart as a subject — code draws those better.\n\
   A pure transition/hold beat may use [], but its visual must say so.\n\
7. Ground everything in the material; output ONLY the JSON.\n\n\
Material:\n{body}"
        )
    }
}

pub fn parse_source_beats_reply(content: &str, max_scenes: usize) -> Result<Vec<Value>, RpcError> {
    let text = content.trim();
    let Some(m) = JSON_BLOCK_RE.find(text) else {
        return Err(RpcError::value_error("no JSON object in source-beat reply"));
    };
    let raw: Value = serde_json::from_str(m.as_str())
        .map_err(|e| RpcError::value_error(format!("invalid JSON in source-beat reply: {e}")))?;
    let Some(raw_beats) = raw
        .as_object()
        .and_then(|o| o.get("beats"))
        .and_then(|v| v.as_array())
    else {
        return Err(RpcError::value_error("source-beat JSON has no beats array"));
    };
    let mut beats: Vec<Value> = Vec::new();
    for item in raw_beats {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let spoken = compact_all(&py_str_or_empty(obj.get("text")));
        if spoken.is_empty() {
            continue;
        }
        beats.push(json!({
            "text": spoken,
            "on_screen": compact_all(&py_str_or_empty(obj.get("on_screen"))),
            "visual": compact_all(&py_str_or_empty(obj.get("visual"))),
            "assets": normalise_assets(obj.get("assets")),
            "media_queries": normalise_media_queries(obj.get("media_queries"), 4),
        }));
    }
    if beats.len() < 2 {
        return Err(RpcError::value_error(format!(
            "source-beat reply yielded {} usable beat(s)",
            beats.len()
        )));
    }
    beats.truncate(max_scenes);
    Ok(beats)
}

/// First-cut provisional storyboard (contiguous from 0) used to drive TTS.
pub fn provisional_scenes(
    segments: &[String],
    sources_line_str: &str,
    beats: &[Value],
) -> Vec<Value> {
    let mut scenes: Vec<Value> = Vec::new();
    let mut cursor = 0.0_f64;
    for (idx, seg) in segments.iter().enumerate() {
        let i = idx + 1;
        let beat = beats.get(idx);
        let char_len = seg.chars().count() as f64;
        let est = MIN_SCENE_S.max((char_len / FALLBACK_CHARS_PER_SECOND).min(MAX_SCENE_S));
        let start = py_round(cursor, 3);
        let end = py_round(cursor + est, 3);
        let get_arr = |k: &str| -> Vec<Value> {
            beat.and_then(|b| b.get(k))
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
        };
        let modality = beat
            .and_then(|b| b.get("visual_modality"))
            .filter(|v| !is_falsy_val(v))
            .map(|v| py_str_or_empty(Some(v)))
            .unwrap_or_else(|| "kinetic-type".to_string());
        scenes.push(json!({
            "id": format!("scene-{i:03}"),
            "start": start,
            "end": end,
            "text": seg,
            "on_screen": py_str_or_empty(beat.and_then(|b| b.get("on_screen"))),
            "visual": py_str_or_empty(beat.and_then(|b| b.get("visual"))),
            "source_ids": get_arr("source_ids"),
            "assets": get_arr("assets"),
            "media_queries": get_arr("media_queries"),
            "visual_modality": modality,
        }));
        cursor += est;
    }
    if !sources_line_str.is_empty() {
        scenes.push(json!({
            "id": format!("scene-{:03}", scenes.len() + 1),
            "start": py_round(cursor, 3),
            "end": py_round(cursor + SOURCES_CARD_S, 3),
            "text": sources_line_str,
            "visual": "sources",
            "spoken": false,
        }));
    }
    scenes
}

/// Rewrite scene start/end from the TTS manifest's real durations.
pub fn rescore_from_manifest(scenes: &[Value], manifest: &Value) -> Vec<Value> {
    let mut by_id: std::collections::HashMap<String, &Value> = std::collections::HashMap::new();
    if let Some(entries) = manifest.get("scenes").and_then(|v| v.as_array()) {
        for e in entries {
            if let Some(sid) = e.get("scene_id").and_then(|v| v.as_str()) {
                by_id.insert(sid.to_string(), e);
            }
        }
    }
    let mut out: Vec<Value> = Vec::with_capacity(scenes.len());
    let mut cursor = 0.0_f64;
    for sc in scenes {
        let mut obj = sc.as_object().cloned().unwrap_or_default();
        let sid = py_str_or_empty(obj.get("id"));
        let raw_dur = if let Some(entry) = by_id.get(&sid) {
            as_finite_f64(entry.get("target_duration")).unwrap_or(0.0)
        } else {
            let end = as_finite_f64(obj.get("end")).unwrap_or(0.0);
            let start = as_finite_f64(obj.get("start")).unwrap_or(0.0);
            end - start
        };
        let dur = MIN_SCENE_S.max(py_round(raw_dur, 3));
        obj.insert("start".to_string(), json!(py_round(cursor, 3)));
        obj.insert("end".to_string(), json!(py_round(cursor + dur, 3)));
        cursor += dur;
        out.push(Value::Object(obj));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_source_beats_provisional_scenes_and_rescore_maintain_contiguity_and_clamping() {
        let reply = r#"```json
        {"beats": [
            {"text": "  First   beat  ", "on_screen": "Beat 1", "visual": "chart"},
            {"text": "", "on_screen": "Skipped"},
            {"text": "Second beat with more detail", "on_screen": "Beat 2", "visual": "flow"}
        ]}
        ```"#;
        let beats = parse_source_beats_reply(reply, 10).expect("parsed beats");
        assert_eq!(beats.len(), 2);
        assert_eq!(beats[0]["text"], json!("First beat"));

        let too_few =
            parse_source_beats_reply(r#"{"beats":[{"text":"Only one"}]}"#, 10).unwrap_err();
        assert_eq!(too_few.error_type, "ValueError");
        assert_eq!(
            too_few.message,
            "source-beat reply yielded 1 usable beat(s)"
        );

        let segs = vec![
            "First beat".to_string(),
            "Second beat with more detail".to_string(),
        ];
        let scenes = provisional_scenes(&segs, "Sources: example.com", &beats);
        assert_eq!(scenes.len(), 3);
        assert_eq!(scenes[0]["start"], json!(0.0));
        assert_eq!(scenes[0]["end"], scenes[1]["start"]);
        assert_eq!(scenes[1]["end"], scenes[2]["start"]);
        assert_eq!(scenes[2]["spoken"], json!(false));

        let manifest = json!({
            "scenes": [
                {"scene_id": "scene-001", "target_duration": 4.25},
                {"scene_id": "scene-002", "target_duration": 0.5}
            ]
        });
        let rescored = rescore_from_manifest(&scenes, &manifest);
        assert_eq!(rescored[0]["start"], json!(0.0));
        assert_eq!(rescored[0]["end"], json!(4.25));
        // scene-002 target_duration 0.5s clamps up to MIN_SCENE_S (2.5s).
        assert_eq!(rescored[1]["start"], json!(4.25));
        assert_eq!(rescored[1]["end"], json!(6.75));
        assert_eq!(rescored[2]["start"], json!(6.75));
    }
}
