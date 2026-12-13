use crate::common::{
    fmt_g, py_str, py_str_or_empty, replace_html_tags, sort_json_value, ExactDecimal,
};
use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use super::components::expand_page_components;
use super::coverage::shows_entry;
use super::creative_plan::page_packet;
use super::material::evidence_numbers_set;
use super::pptd::{py_repr_str, validate_deck, CHART_PALETTE_TOKENS};
use super::richtext::has_rich_markup;

pub const MAX_ROUNDS: i64 = 3;
pub const MAX_TOKENS: i64 = 6000;
pub const AUTHOR_INPUT_VERSION: &str = "slide-page-author-v5-coverage";
const MIN_LEGIBLE_TEXT_PX: f64 = 14.0;

pub const PAGE_STYLES_DOC: &str = "\
- $title    页标题(判断句/问句,大字号,结构色)
- $body     正文(可读字号,墨色)
- $caption  辅助/来源/页脚(小字号,辅助色,可加字距)
- $bignum   巨型数字(强调色,特大字号)
";

const CONTENT_RULES_ZH: &str = "\
## 内容纪律（先于版式）
- 页标题就是本页的核心判断句（按“核心信息”写），带上最关键的数字；不要用“结果”“概览”这类栏目名。
- 标题和正文的措辞不得超出证据：相对数字（+2.7%、10.8×）写明对照基线；保留结果的时间窗、样本和条件（如“春节前两周”“单次”），不扩大成整体；证据只给出前后对比或同期变化时写成“之后/同期”，不写成“把……降到”这类因果；证据明确写出原因时才写因果；署名与角色（一作、共同一作、团队结果）照证据原样写。“核心信息”与证据不一致时以证据为准。
- 正文每一条都要携带具体信息：数字及其对照、条件、样本量、具体做法或反例，只用上方证据和内容素材；删掉口号、抽象形容和“读法”“要点”之类的元说明。
- 一页只讲一件事；放不下时删减次要信息，不要缩小字号。
- 只有证据里有可比的数字时才画图表或表格；不要画不承载数据的装饰曲线、箭头、雷达图或空框架。
- 不要在图表（chart）上方叠加形状或线条（圆点、引线、参考线、高亮框）：PowerPoint 和 LibreOffice 各自排布图表绘图区，叠加物对不上数据点；参考值画成图表里的一个系列，标注用数据标签或图表外的文字。
- 不要用 line 元素手绘曲线或折线来表示数据形状（如 U 型曲线）：有数字就用 chart，没有数字就用文字说明形状。
- 线条、箭头、圆环和形状边缘不得穿过任何文字；分隔线放在文字行之间的空白里。

";

const CONTENT_RULES_EN: &str = "\
## Content discipline (before layout)
- The page title IS the key message: one assertion with its decisive number, never a topic label such as \"Results\" or \"Overview\".
- Title and body wording never go beyond the evidence: a relative number (+2.7%, 10.8x) names its baseline; a result keeps its time window, sample and conditions (e.g. \"two weeks before the holiday\", \"single run\") instead of growing into a general claim; a before/after or concurrent change is stated as \"after\" or \"over the same period\", never as a cause (\"cut X to Y\"), unless the evidence states the cause; roles and attribution (first author, co-first author, team result) are written exactly as in the evidence. Where the key message and the evidence disagree, the evidence wins.
- Every body item carries specific information (a number and its comparison, a condition, a sample size, a concrete mechanism or a counter-example) taken from the evidence and material above; delete slogans, vague adjectives and meta labels.
- One point per page; cut secondary detail instead of shrinking text.
- Draw a chart or table only for comparable numbers in the evidence; never draw decorative curves, arrows, radar shapes or empty frameworks that encode no data.
- Never draw shapes or lines over a chart (dots, leader lines, reference lines, highlight boxes): PowerPoint and LibreOffice lay out the plot area themselves, so overlays miss the data points; draw a reference value as a chart series, label with data labels or text outside the chart.
- Never sketch a data shape (a U curve, a trend) with line elements: plot evidence numbers as a chart, or state the shape in words.
- Lines, arrows, rings and shape edges never cross any text; put rules in the empty space between text lines.

";

fn internal_copy_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:章节|本章|过渡|转场|承上启下)(?:引导|过渡|转场)?页|引出(?:后续|下一页|下文|时间线|章节)|(?:用于|意在)(?:引出|过渡|承接)|(?:placeholder|section\s+(?:divider|transition)|transition\s+page|introduc(?:e|ing)\s+the\s+next|\bTODO\b|\bTBD\b|占位|待补充)",
        )
        .expect("valid regex")
    })
}

fn source_marker_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\[[SMH]\d{1,4}\]").expect("valid regex"))
}

fn inline_size_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"font-size:\s*(\d+(?:\.\d+)?)px").expect("valid regex"))
}

fn cjk_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\u{4e00}-\u{9fff}]").expect("valid regex"))
}

fn cjk_run_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\u{4e00}-\u{9fff}]+").expect("valid regex"))
}

fn latin_label_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Z][A-Z&/·\- ]{3,}$").expect("valid regex"))
}

fn rich_tag_start_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^</?(?:p|span|strong|em|u|s|sup|sub|a|ul|ol|li|br|b|i)\b")
            .expect("valid regex")
    })
}

fn yaml_fence_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)```(?:yaml|yml)?\s*\n(.*?)```").expect("valid regex"))
}

fn yaml_key_start_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?m)^(pageType|background|elements|components|notes):").expect("valid regex")
    })
}

fn ws_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+").expect("valid regex"))
}

/// Hand-crafted scanner matching Python `author._NUMBER_RE`:
/// `(?<![A-Za-z0-9_.,])[-+]?(?:(?:\d{1,3}(?:,\d{3})+|\d+)(?:\.\d+)?|\.\d+)(?:[eE][-+]?\d+)?(?![A-Za-z0-9_]|\.\d)`
pub fn scan_signed_number_tokens(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < n {
        let prev = if i > 0 { Some(bytes[i - 1]) } else { None };
        let blocked_before =
            prev.is_some_and(|p| p.is_ascii_alphanumeric() || p == b'_' || p == b'.' || p == b',');
        if blocked_before {
            i += 1;
            continue;
        }
        let start = i;
        let mut p = i;
        if p < n && (bytes[p] == b'+' || bytes[p] == b'-') {
            p += 1;
        }
        let mut matched_end: Option<usize> = None;
        if p < n && bytes[p].is_ascii_digit() {
            // Try grouped \d{1,3}(?:,\d{3})+ first, else \d+
            let mut d = p;
            while d < n && bytes[d].is_ascii_digit() && d - p < 3 {
                d += 1;
            }
            let int_end = if d > p
                && d + 3 < n
                && bytes[d] == b','
                && bytes[d + 1].is_ascii_digit()
                && bytes[d + 2].is_ascii_digit()
                && bytes[d + 3].is_ascii_digit()
            {
                let mut g = d;
                while g + 3 < n
                    && bytes[g] == b','
                    && bytes[g + 1].is_ascii_digit()
                    && bytes[g + 2].is_ascii_digit()
                    && bytes[g + 3].is_ascii_digit()
                {
                    g += 4;
                }
                g
            } else {
                let mut q = p;
                while q < n && bytes[q].is_ascii_digit() {
                    q += 1;
                }
                q
            };
            let mut end = int_end;
            if end + 1 < n && bytes[end] == b'.' && bytes[end + 1].is_ascii_digit() {
                end += 1;
                while end < n && bytes[end].is_ascii_digit() {
                    end += 1;
                }
            }
            matched_end = Some(end);
        } else if p + 1 < n && bytes[p] == b'.' && bytes[p + 1].is_ascii_digit() {
            let mut end = p + 1;
            while end < n && bytes[end].is_ascii_digit() {
                end += 1;
            }
            matched_end = Some(end);
        }
        if let Some(mut end) = matched_end {
            // Optional exponent (?:[eE][-+]?\d+)?
            if end < n && (bytes[end] == b'e' || bytes[end] == b'E') {
                let mut ep = end + 1;
                if ep < n && (bytes[ep] == b'+' || bytes[ep] == b'-') {
                    ep += 1;
                }
                let dstart = ep;
                while ep < n && bytes[ep].is_ascii_digit() {
                    ep += 1;
                }
                if ep > dstart {
                    end = ep;
                }
            }
            // Lookahead (?![A-Za-z0-9_]|\.\d)
            let blocked_after = if end < n {
                bytes[end].is_ascii_alphanumeric()
                    || bytes[end] == b'_'
                    || (bytes[end] == b'.' && end + 1 < n && bytes[end + 1].is_ascii_digit())
            } else {
                false
            };
            if !blocked_after {
                out.push(&text[start..end]);
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out
}

pub fn visible_text_values(data: &Value) -> Vec<String> {
    let mut values: Vec<String> = Vec::new();
    fn visit(value: &Value, text_context: bool, out: &mut Vec<String>) {
        match value {
            Value::Object(m) => {
                for (k, item) in m {
                    visit(item, text_context || k == "text", out);
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    visit(item, text_context, out);
                }
            }
            Value::String(s) if text_context => out.push(s.clone()),
            Value::Number(_) | Value::Bool(_) if text_context => out.push(py_str(value)),
            _ => {}
        }
    }
    if let Some(elements) = data.get("elements").and_then(Value::as_array) {
        for el in elements {
            if !el.is_object() {
                continue;
            }
            if let Some(content) = el.get("content") {
                if let Some(cobj) = content.as_object() {
                    if let Some(t) = cobj.get("text").filter(|v| !v.is_null()) {
                        values.push(py_str(t));
                    }
                } else if let Some(s) = content.as_str() {
                    values.push(s.to_string());
                }
            }
            let etype = el.get("elementType").and_then(Value::as_str);
            if etype == Some("table") {
                if let Some(rows) = el.get("rows") {
                    visit(rows, true, &mut values);
                }
            }
            if etype == Some("chart") {
                if let Some(data_obj) = el.get("data") {
                    if let Some(cats) = data_obj.get("categories") {
                        visit(cats, true, &mut values);
                    }
                    if let Some(series) = data_obj.get("series").and_then(Value::as_array) {
                        for s in series {
                            if let Some(name) = s.get("name").filter(|v| !v.is_null()) {
                                values.push(py_str(name));
                            }
                        }
                    }
                }
            }
        }
    }
    values
}

pub fn brief_evidence_text(brief: &Value) -> String {
    let mut parts = vec![
        py_str_or_empty(brief.get("key_message")),
        py_str_or_empty(brief.get("content_notes")),
    ];
    if let Some(sources) = brief.get("sources").and_then(Value::as_array) {
        for s in sources {
            if s.is_object() {
                parts.push(py_str_or_empty(s.get("title")));
                parts.push(py_str_or_empty(s.get("point")));
            }
        }
    }
    parts.join("\n")
}

pub fn legibility_findings(deck_width: i64, theme: &Value, elements: &[Value]) -> Vec<String> {
    let floor = MIN_LEGIBLE_TEXT_PX * (deck_width as f64) / 1280.0;
    let styles = theme.get("textStyles").and_then(Value::as_object);
    let mut small = Vec::new();
    for el in elements {
        if !el.is_object() || el.get("elementType").and_then(Value::as_str) != Some("text") {
            continue;
        }
        let content = el.get("content").and_then(Value::as_object);
        let style_key = content
            .and_then(|c| c.get("style"))
            .map(|v| py_str_or_empty(Some(v)).trim_start_matches('$').to_string())
            .unwrap_or_default();
        let style = styles
            .and_then(|s| s.get(&style_key))
            .and_then(Value::as_object);
        let size_val = content
            .and_then(|c| {
                if c.contains_key("fontSize") {
                    c.get("fontSize")
                } else {
                    style.and_then(|st| st.get("fontSize"))
                }
            })
            .or_else(|| style.and_then(|st| st.get("fontSize")));
        let mut too_small = match size_val {
            Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v < floor),
            Some(Value::Bool(b)) => (if *b { 1.0 } else { 0.0 }) < floor,
            _ => false,
        };
        if !too_small {
            let txt = py_str_or_empty(content.and_then(|c| c.get("text")));
            for cap in inline_size_re().captures_iter(&txt) {
                if let Ok(px) = cap[1].parse::<f64>() {
                    if px < floor {
                        too_small = true;
                        break;
                    }
                }
            }
        }
        if too_small {
            let eid = py_str_or_empty(el.get("elementId"));
            small.push(if eid.is_empty() { "?".to_string() } else { eid });
        }
    }
    if small.is_empty() {
        return Vec::new();
    }
    vec![format!(
        "文字小于投影可读下限 {}px: {}。放大字号并删减文字，或把次要内容移到讲稿，不要靠缩小字号塞内容。",
        fmt_g(floor),
        small.iter().take(6).cloned().collect::<Vec<_>>().join(", ")
    )]
}

pub fn raise_to_legibility_floor_data(deck_width: i64, theme: &Value, data_in: &Value) -> Value {
    let Some(obj) = data_in.as_object() else {
        return json!({"changed": false, "data": data_in});
    };
    if !obj.get("elements").is_some_and(Value::is_array) {
        return json!({"changed": false, "data": data_in});
    }
    let mut data = data_in.clone();
    let floor = MIN_LEGIBLE_TEXT_PX * (deck_width as f64) / 1280.0;
    let floor_str = format!("font-size:{}px", fmt_g(floor));
    let styles = theme.get("textStyles").and_then(Value::as_object);
    let mut changed = false;

    if let Some(elements) = data.get_mut("elements").and_then(Value::as_array_mut) {
        for el in elements {
            if !el.is_object() || el.get("elementType").and_then(Value::as_str) != Some("text") {
                continue;
            }
            let Some(content) = el.get_mut("content").and_then(Value::as_object_mut) else {
                continue;
            };
            let style_key = content
                .get("style")
                .map(|v| py_str_or_empty(Some(v)).trim_start_matches('$').to_string())
                .unwrap_or_default();
            let style = styles
                .and_then(|s| s.get(&style_key))
                .and_then(Value::as_object);
            let size_val = if content.contains_key("fontSize") {
                content.get("fontSize")
            } else {
                style.and_then(|st| st.get("fontSize"))
            };
            if let Some(Value::Number(n)) = size_val {
                if n.as_f64().is_some_and(|v| v < floor) {
                    content.insert("fontSize".to_string(), json!(floor));
                    changed = true;
                }
            }
            if let Some(text) = content
                .get("text")
                .and_then(Value::as_str)
                .map(String::from)
            {
                let lifted = inline_size_re()
                    .replace_all(&text, |caps: &regex::Captures| {
                        let px = caps[1].parse::<f64>().unwrap_or(floor);
                        if px < floor {
                            floor_str.clone()
                        } else {
                            caps[0].to_string()
                        }
                    })
                    .into_owned();
                if lifted != text {
                    content.insert("text".to_string(), Value::String(lifted));
                    changed = true;
                }
            }
        }
    }
    json!({"changed": changed, "data": data})
}

#[allow(clippy::too_many_arguments)]
pub fn validate_page_data(
    deck_title: &str,
    deck_size: [i64; 2],
    deck_theme: &Value,
    deck_root: &str,
    page_path: &str,
    data: &Value,
    brief: Option<&Value>,
    lang: &str,
) -> Vec<String> {
    let Some(obj) = data.as_object() else {
        return vec!["页面必须是 YAML mapping".to_string()];
    };
    if let Some(els) = obj.get("elements") {
        if !els.is_null() && !els.is_array() {
            return vec!["页面 elements 必须是数组".to_string()];
        }
    }
    let elements = match expand_page_components(data) {
        Ok(e) => e,
        Err(exc) => return vec![format!("语义组件无效: {exc}")],
    };
    if elements.is_empty() {
        return vec!["页面需要非空 elements 或 components 数组".to_string()];
    }
    let bg = obj
        .get("background")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| json!({"type": "solid", "color": "#FFFFFF"}));
    let page_type = py_str_or_empty(obj.get("pageType"));
    let trial = json!({
        "title": deck_title,
        "size": [deck_size[0], deck_size[1]],
        "theme": deck_theme,
        "root": deck_root,
        "pages": [{
            "path": page_path,
            "page_type": if page_type.is_empty() { "content" } else { &page_type },
            "background": bg,
            "elements": elements,
            "motion": obj.get("motion").cloned().unwrap_or(Value::Null),
        }],
    });
    let mut findings = validate_deck(&trial);
    findings.extend(legibility_findings(deck_size[0], deck_theme, &elements));

    let vis_vals = visible_text_values(data);
    let visible_text = vis_vals.join("\n");

    let mut unknown_set: HashSet<String> = HashSet::new();
    for val in &vis_vals {
        if has_rich_markup(val) {
            for tag in crate::common::find_html_tags(val) {
                if !rich_tag_start_re().is_match(tag) {
                    unknown_set.insert(tag.to_string());
                }
            }
        }
    }
    if !unknown_set.is_empty() {
        let mut unknown: Vec<String> = unknown_set.into_iter().collect();
        unknown.sort();
        let preview = unknown
            .iter()
            .take(3)
            .map(|t| py_repr_str(t))
            .collect::<Vec<_>>()
            .join(", ");
        findings.push(format!(
            "富文本里有不支持的标签，渲染时会被删掉: {preview}。若是字面文字，写成 &lt;ctx&gt; 这样的转义形式。"
        ));
    }

    let empty_brief = json!({});
    let brief_ref = brief.unwrap_or(&empty_brief);
    if cjk_re().is_match(deck_title) {
        let evidence = brief_evidence_text(brief_ref);
        let labels: Vec<String> = vis_vals
            .iter()
            .filter_map(|v| {
                let stripped = replace_html_tags(v, "").trim().to_string();
                if latin_label_re().is_match(&stripped) && !evidence.contains(&stripped) {
                    Some(stripped)
                } else {
                    None
                }
            })
            .collect();
        if !labels.is_empty() {
            let preview = labels
                .iter()
                .take(3)
                .map(|s| py_repr_str(s))
                .collect::<Vec<_>>()
                .join(", ");
            findings.push(format!(
                "中文页面出现装饰性英文大写标签: {preview}。删除它，或改成告诉读者信息的中文小标题。"
            ));
        }
    }

    if lang == "en" {
        let evidence = brief_evidence_text(brief_ref);
        let mut foreign_set: HashSet<String> = HashSet::new();
        for val in &vis_vals {
            let stripped = replace_html_tags(val, "");
            for m in cjk_run_re().find_iter(&stripped) {
                let run = m.as_str();
                if !evidence.contains(run) {
                    foreign_set.insert(run.to_string());
                }
            }
        }
        if !foreign_set.is_empty() {
            let mut foreign: Vec<String> = foreign_set.into_iter().collect();
            foreign.sort();
            let preview = foreign
                .iter()
                .take(3)
                .map(|s| py_repr_str(s))
                .collect::<Vec<_>>()
                .join(", ");
            findings.push(format!(
                "This deck is written in English, but the page shows Chinese text: {preview}. Write every visible word in English; keep Chinese only where the evidence quotes it."
            ));
        }
    }

    if let Some(leaked) = internal_copy_re().find(&visible_text) {
        findings.push(format!(
            "页面正文泄漏了内部策划/版式指令: {}。请改成读者可见的事实、判断或章节标题。",
            py_repr_str(leaked.as_str())
        ));
    }
    if source_marker_re().is_match(&visible_text) {
        findings.push(
            "页面正文仍含 [S1] 这类内部来源编号；请改为页脚来源域名，不要把研究阶段标记展示给读者。"
                .to_string(),
        );
    }
    findings
}

pub fn text_number_findings(brief: &Value, data: &Value, total: i64) -> Vec<String> {
    let deck_numbers: HashSet<ExactDecimal> = brief
        .get("deck_evidence_numbers")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| ExactDecimal::parse(&py_str(v)))
                .collect()
        })
        .unwrap_or_default();
    if deck_numbers.is_empty() {
        return Vec::new();
    }
    let elements = match expand_page_components(data) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };
    let mut allowed = deck_numbers;
    let mut brief_texts: Vec<String> = vec![
        py_str_or_empty(brief.get("key_message")),
        py_str_or_empty(brief.get("content_notes")),
    ];
    if let Some(sources) = brief.get("sources").and_then(Value::as_array) {
        for s in sources {
            if s.is_object() {
                brief_texts.push(py_str_or_empty(s.get("point")));
            }
        }
    }
    allowed.extend(evidence_numbers_set(brief_texts.iter().map(String::as_str)));

    let visible: Vec<String> = visible_text_values(&json!({"elements": elements}))
        .into_iter()
        .map(|v| replace_html_tags(&v, " "))
        .collect();
    let mut unsupported: Vec<String> = evidence_numbers_set(visible.iter().map(String::as_str))
        .into_iter()
        .filter(|num| {
            !allowed.contains(num)
                && !num
                    .to_i64_if_integral()
                    .is_some_and(|iv| (0..=total).contains(&iv))
        })
        .map(|d| d.display)
        .collect();
    if unsupported.is_empty() {
        return Vec::new();
    }
    unsupported.sort();
    unsupported.dedup();
    vec![format!(
        "页面数字在源材料中找不到: {}。只写源材料原样给出的数字（含单位、条件与限定语）；不要换算、四舍五入或估算出新数字。",
        unsupported
            .into_iter()
            .take(8)
            .collect::<Vec<_>>()
            .join(", ")
    )]
}

pub fn coverage_findings(brief: &Value, data: &Value) -> Vec<String> {
    let entries: Vec<&Value> = brief
        .get("coverage")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter(|e| {
                    e.is_object()
                        && e.get("numbers")
                            .and_then(Value::as_array)
                            .is_some_and(|n| !n.is_empty())
                })
                .collect()
        })
        .unwrap_or_default();
    if entries.is_empty() {
        return Vec::new();
    }
    let elements = match expand_page_components(data) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };
    let mut shown: Vec<String> = visible_text_values(&json!({"elements": elements}))
        .into_iter()
        .map(|v| replace_html_tags(&v, " "))
        .collect();
    for el in &elements {
        if el.get("elementType").and_then(Value::as_str) == Some("chart") {
            if let Some(series) = el
                .get("data")
                .and_then(|d| d.get("series"))
                .and_then(Value::as_array)
            {
                for s in series {
                    if let Some(vals) = s.get("values").and_then(Value::as_array) {
                        for v in vals {
                            if v.is_number() {
                                shown.push(py_str(v));
                            }
                        }
                    }
                }
            }
        }
    }
    let planned = vec![
        py_str_or_empty(brief.get("key_message")),
        py_str_or_empty(brief.get("content_notes")),
    ];
    let mut missing = Vec::new();
    for entry in entries {
        if shows_entry(entry, &shown) {
            continue;
        }
        let nums = entry
            .get("numbers")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut values = Vec::new();
        for n in nums {
            let mut single = entry.clone();
            single["numbers"] = json!([n]);
            if shows_entry(&single, &planned) {
                values.push(py_str(n));
            }
        }
        let label = py_str_or_empty(entry.get("label"));
        if values.is_empty() {
            missing.push(label);
        } else {
            missing.push(format!("{label}（本页素材里写着: {}）", values.join(", ")));
        }
    }
    if missing.is_empty() {
        return Vec::new();
    }
    vec![format!(
        "本页承载的结果/图表没有出现它的数字: {}。把证据里这些结果的实际数值画成图表、表格或写进正文，不要只用文字描述图形或趋势。",
        missing.join("; ")
    )]
}

pub fn series_colour_findings(data: &Value) -> Vec<String> {
    let mut findings = Vec::new();
    let Some(elements) = data.get("elements").and_then(Value::as_array) else {
        return findings;
    };
    for el in elements {
        if !el.is_object() || el.get("elementType").and_then(Value::as_str) != Some("chart") {
            continue;
        }
        let ctype = py_str_or_empty(el.get("chartType"));
        if ctype == "pie" || ctype == "doughnut" {
            continue;
        }
        let mut seen: HashMap<String, String> = HashMap::new();
        let Some(series) = el
            .get("data")
            .and_then(|d| d.get("series"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for (idx, s) in series.iter().enumerate() {
            if !s.is_object() {
                continue;
            }
            let raw_col = py_str_or_empty(s.get("color"));
            let colour = if raw_col.is_empty() {
                CHART_PALETTE_TOKENS[idx % CHART_PALETTE_TOKENS.len()]
                    .0
                    .to_ascii_lowercase()
            } else {
                raw_col.trim().to_ascii_lowercase()
            };
            let raw_name = py_str_or_empty(s.get("name"));
            let name = if raw_name.is_empty() {
                format!("series {}", idx + 1)
            } else {
                raw_name
            };
            if let Some(prev) = seen.get(&colour) {
                let eid = el
                    .get("elementId")
                    .map(py_str)
                    .unwrap_or_else(|| "None".to_string());
                findings.push(format!(
                    "图表 {eid} 的系列“{prev}”和“{name}”颜色相同（{colour}），读者无法区分。每个系列用不同颜色；系列多于可区分的颜色时，只画支撑本页判断的系列，其余数值放进表格或拆成两张图。"
                ));
                break;
            }
            seen.insert(colour, name);
        }
    }
    findings
}

pub fn brief_fidelity_findings(brief: &Value, data: &Value, total: i64) -> Vec<String> {
    if !data.is_object() {
        return Vec::new();
    }
    let ev_text = brief_evidence_text(brief);
    let allowed: HashSet<ExactDecimal> = scan_signed_number_tokens(&ev_text)
        .into_iter()
        .filter_map(ExactDecimal::parse)
        .collect();
    let mut unsupported: Vec<String> = Vec::new();
    let mut seen_u: HashSet<String> = HashSet::new();
    if let Some(elements) = data.get("elements").and_then(Value::as_array) {
        for el in elements {
            if !el.is_object() || el.get("elementType").and_then(Value::as_str) != Some("chart") {
                continue;
            }
            if let Some(series) = el
                .get("data")
                .and_then(|d| d.get("series"))
                .and_then(Value::as_array)
            {
                for s in series {
                    if let Some(vals) = s.get("values").and_then(Value::as_array) {
                        for v in vals {
                            if !v.is_number() {
                                continue;
                            }
                            let vs = py_str(v);
                            if let Some(dec) = ExactDecimal::parse(&vs) {
                                if !allowed.contains(&dec) && seen_u.insert(vs.clone()) {
                                    unsupported.push(vs);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    let mut findings = text_number_findings(brief, data, total);
    findings.extend(coverage_findings(brief, data));
    findings.extend(series_colour_findings(data));
    if !unsupported.is_empty() {
        findings.push(format!(
            "图表包含本页事实素材中不存在的数值: {}。禁止为了“看起来像图表”而编造归一化分数；没有精确数据时，改用定性对比、流程图或结构图。",
            unsupported
                .into_iter()
                .take(8)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    findings
}

fn title_texts(data: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(elements) = data.get("elements").and_then(Value::as_array) {
        for el in elements {
            let Some(content) = el.get("content").and_then(Value::as_object) else {
                continue;
            };
            let is_title = el.get("elementId").and_then(Value::as_str) == Some("title")
                || content.get("style").and_then(Value::as_str) == Some("$title");
            if is_title {
                out.push(py_str_or_empty(content.get("text")));
            }
        }
    }
    out
}

pub fn claim_number_findings(seed: &Value, data: &Value) -> Vec<String> {
    if !seed.is_object() || !data.is_object() {
        return Vec::new();
    }
    let claim_texts: Vec<String> = title_texts(seed)
        .into_iter()
        .map(|t| replace_html_tags(&t, " "))
        .collect();
    let claim = evidence_numbers_set(claim_texts.iter().map(String::as_str));
    let elements = match expand_page_components(data) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };
    let kept_texts: Vec<String> = visible_text_values(&json!({"elements": elements}))
        .into_iter()
        .map(|v| replace_html_tags(&v, " "))
        .collect();
    let kept = evidence_numbers_set(kept_texts.iter().map(String::as_str));
    let mut lost: Vec<String> = claim.difference(&kept).map(|d| d.display.clone()).collect();
    if lost.is_empty() {
        return Vec::new();
    }
    lost.sort();
    vec![format!(
        "修复删掉了页标题判断中的数字: {}。页标题的判断和数字必须原样保留，只删减次要文案。",
        lost.join(", ")
    )]
}

pub fn extract_yaml(content: &str) -> String {
    let text = content.trim();
    if let Some(cap) = yaml_fence_re().captures(text) {
        return cap[1].trim().to_string();
    }
    if let Some(m) = yaml_key_start_re().find(text) {
        return text[m.start()..].trim().to_string();
    }
    text.to_string()
}

fn without_source_markers(v: Option<&Value>) -> String {
    let s = py_str_or_empty(v);
    source_marker_re().replace_all(&s, "").into_owned()
}

#[allow(clippy::too_many_arguments)]
pub fn shared_author_prompt_prefix(
    deck_title: &str,
    deck_width: i64,
    deck_height: i64,
    total: i64,
    theme_block: &str,
    bible_excerpt: &str,
    cheatsheet: &str,
    lang: &str,
) -> String {
    if lang == "zh" {
        let grounding_rules = "\
## 素材—文案关联纪律(强制)
- 每句贴在图片上或紧邻图片的判断,都必须由当前裁切区域中真实可见的物体/部位支持。
- 若使用引线、箭头或圆点标注,逐条确认端点落在语义对应部位；禁止指着窗户写地板、指着座椅写滑轨。
- 无法从图片明确确认具体部位时,不要猜也不要画引线,改用图片外 caption。标注组使用 anno-line-N / anno-dot-N / anno-text-N 对应命名。
";
        format!(
            "你是顶级演示设计师,正在为《{deck_title}》设计一套 {total} 页的演示。\n\n\
             {theme_block}\n\n\
             ## 主题文字样式\n{PAGE_STYLES_DOC}\n\
             {grounding_rules}\n\
             ## 设计圣经(本场景纪律,必须遵守)\n{bible_excerpt}\n\n\
             ## PPTD 格式(只允许这个子集)\n{cheatsheet}\n\n\
             页面尺寸 {deck_width}×{deck_height} px。"
        )
    } else {
        let grounding_rules = "\
## Asset-to-copy grounding (binding)
- Every claim on or beside an image must be supported by a visible object/feature in the current crop.
- Trace every callout line/arrow/dot to its endpoint; the endpoint must land on the feature named by the label.
- If the exact feature cannot be verified, omit the callout and use an outside caption. Name groups anno-line-N / anno-dot-N / anno-text-N.
";
        format!(
            "You are a world-class presentation designer authoring a {total}-page deck titled \"{deck_title}\".\n\n\
             {theme_block}\n\n\
             ## Theme text styles\n{PAGE_STYLES_DOC}\n\
             {grounding_rules}\n\
             ## Design bible (binding)\n{bible_excerpt}\n\n\
             ## PPTD format (this subset only)\n{cheatsheet}\n\n\
             Page geometry {deck_width}×{deck_height} px."
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub fn build_prompt(
    deck_title: &str,
    deck_width: i64,
    deck_height: i64,
    brief: &Value,
    page_index: usize,
    total: usize,
    theme_block: &str,
    bible_excerpt: &str,
    cheatsheet: &str,
    image_urls: &[String],
    lang: &str,
    extra_findings: Option<&[String]>,
    seed_yaml: Option<&str>,
) -> String {
    let purpose = without_source_markers(brief.get("purpose"));
    let key = without_source_markers(brief.get("key_message"));
    let layout = without_source_markers(brief.get("layout_hint"));
    let notes = without_source_markers(brief.get("content_notes"));
    let ptype_raw = py_str_or_empty(brief.get("pageType"));
    let ptype = if ptype_raw.is_empty() {
        "content"
    } else {
        &ptype_raw
    };
    let packet_raw = page_packet(brief, page_index, total, deck_title);
    let packet = source_marker_re().replace_all(&packet_raw, "").into_owned();

    let mut images_block = String::new();
    if !image_urls.is_empty() {
        let lines: Vec<String> = image_urls
            .iter()
            .take(12)
            .map(|u| format!("- {u}"))
            .collect();
        images_block = format!(
            "\n## 可用图片(只允许引用以下 URL;不允许编造其他图片地址)\n{}\n",
            lines.join("\n")
        );
    }
    let assigned: Vec<String> = brief
        .get("resolved_assets")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|p| {
                    let s = py_str_or_empty(Some(p));
                    if s.is_empty() {
                        None
                    } else {
                        Some(s)
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    if !assigned.is_empty() {
        let lines: Vec<String> = assigned.iter().map(|p| format!("- {p}")).collect();
        images_block = format!(
            "\n## 本页已生成并验证的主视觉(必须实际放入页面)\n{}\n这些路径是 deck 内的真实文件。至少一个 image 元素必须引用本页指定路径;生成后不用等于没有素材。用裁切/蒙版/留白把它做成构图主体,不要缩成卡片角落的装饰。\n",
            lines.join("\n")
        );
    }

    let empty_vec = Vec::new();
    let sources = brief
        .get("sources")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let source_cards: Vec<&Value> = sources
        .iter()
        .filter(|s| {
            s.is_object()
                && s.get("url")
                    .and_then(Value::as_str)
                    .is_some_and(|u| !u.is_empty())
        })
        .collect();
    let material_cards: Vec<&Value> = sources
        .iter()
        .filter(|s| s.is_object() && s.get("kind").and_then(Value::as_str) == Some("material"))
        .collect();

    let mut material_block = String::new();
    if !material_cards.is_empty() {
        let heading = if lang == "zh" {
            "\n## 本页证据（逐字摘自用户材料；数字、单位、条件和限定语如“不显著”“单次”“估算”必须原样保留）\n"
        } else {
            "\n## Evidence for this page (verbatim from the supplied material; keep numbers, units, conditions and qualifiers such as \"not significant\", \"single run\", \"estimate\" exactly)\n"
        };
        let body: Vec<String> = material_cards
            .iter()
            .map(|s| {
                format!(
                    "- {}",
                    s.get("point")
                        .map(py_str)
                        .unwrap_or_else(|| "None".to_string())
                )
            })
            .collect();
        material_block.push_str(heading);
        material_block.push_str(&body.join("\n"));
        material_block.push('\n');
    }

    let carried: Vec<&Value> = brief
        .get("coverage")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter(|e| {
                    e.is_object()
                        && e.get("numbers")
                            .and_then(Value::as_array)
                            .is_some_and(|n| !n.is_empty())
                })
                .collect()
        })
        .unwrap_or_default();
    if !carried.is_empty() {
        let heading = if lang == "zh" {
            "\n## 本页必须带数字呈现的结果与图表（数值见上方证据；用图表、表格或正文写出实际数值，不要只描述形状或趋势）\n"
        } else {
            "\n## Results and figures this page must show with their numbers (values are in the evidence above; plot, tabulate or state the actual values, never only describe a shape or trend)\n"
        };
        let body: Vec<String> = carried
            .iter()
            .map(|e| format!("- {}", without_source_markers(e.get("label"))))
            .collect();
        material_block.push_str(heading);
        material_block.push_str(&body.join("\n"));
        material_block.push('\n');
    }

    let sources_block = if !source_cards.is_empty() {
        let heading = if lang == "zh" {
            "\n## 本页事实来源(必须保持事实与数字一致,并用 $caption 在页脚标注来源域名)\n"
        } else {
            "\n## Sources for this page (keep facts/numbers exact and cite the source domains in a $caption footer)\n"
        };
        let body: Vec<String> = source_cards
            .iter()
            .map(|s| {
                format!(
                    "- {} — {}",
                    without_source_markers(s.get("point")),
                    s.get("url")
                        .map(py_str)
                        .unwrap_or_else(|| "None".to_string())
                )
            })
            .collect();
        format!("{heading}{}\n", body.join("\n"))
    } else if lang == "zh" {
        "\n## 本页事实来源\n本页没有带 URL 的来源卡：事实来自用户提供的素材（即上方内容素材），不要添加来源页脚，也不要写“来源：待补充”“TBD”等占位文字。\n".to_string()
    } else {
        "\n## Sources for this page\nNo URL-bearing source cards: the facts come from the user's supplied material above. Do not add a source footer or any placeholder such as \"Source: TBD\".\n".to_string()
    };

    let stable_prefix = shared_author_prompt_prefix(
        deck_title,
        deck_width,
        deck_height,
        total as i64,
        theme_block,
        bible_excerpt,
        cheatsheet,
        lang,
    );
    let mut prompt = if lang == "zh" {
        format!(
            "{stable_prefix}\n\n\
             ## 本页任务\n- 页码: {}/{total}\n\
             - pageType: {ptype}\n- 读者任务: {purpose}\n- 核心信息: {key}\n\
             - 版式提示: {layout}\n- 内容素材: {notes}\n\n\
             {packet}\n\
             {images_block}\n\
             {material_block}\
             {sources_block}\
             {CONTENT_RULES_ZH}\
             读者任务、版式提示、内容素材是内部输入，禁止把“章节引导页”“引出下一页”“过渡页”等策划语原样放进页面。研究阶段的内部来源编号（形如 [S#]）只供内部核对，禁止出现在页面任何文字中。禁止编造来源中不存在的数字或评测分数；没有精确数据时使用定性对比或流程图。\n\
             只输出本页的 YAML (pageType/background/elements/components),不要代码围栏外的任何解释。",
            page_index + 1
        )
    } else {
        format!(
            "{stable_prefix}\n\n\
             ## This page\n- page: {}/{total}\n\
             - pageType: {ptype}\n- reader task: {purpose}\n- key message: {key}\n\
             - layout hint: {layout}\n- material: {notes}\n\n\
             {packet}\n\
             {images_block}\n\
             {material_block}\
             {sources_block}\
             {CONTENT_RULES_EN}\
             Write every visible word on the page in English, the deck language. Chinese in the format guide, theme labels or style notes above only illustrates the format; never copy it onto the page.\n\
             Reader task, layout hint, and material are internal inputs; never render phrases such as \"section divider\", \"transition page\", or \"introduce the next page\". Research-stage internal source ids such as [S#] are bookkeeping only; never show them in any page text. Never invent benchmark numbers; use a qualitative comparison or diagram when exact sourced data is absent.\n\
             Output ONLY this page's YAML (pageType/background/elements/components), no commentary.",
            page_index + 1
        )
    };

    let english = lang == "en";
    if let Some(ef) = extra_findings.filter(|f| !f.is_empty()) {
        prompt.push_str(if english {
            "\n\n## Review findings (fix them in this round)\n"
        } else {
            "\n\n## 质检发现的问题(本轮必须修复)\n"
        });
        let lines: Vec<String> = ef.iter().take(8).map(|f| format!("- {f}")).collect();
        prompt.push_str(&lines.join("\n"));
    }
    if let Some(seed) = seed_yaml.filter(|s| !s.is_empty()) {
        if english {
            prompt.push_str(&format!(
                "\n\n## Current page source (make the smallest repair)\n\
                 ```yaml\n{seed}\n```\n\
                 Keep the composition, assets and unrelated elements. For a layout finding first move or enlarge the element's bounds into empty space; if it still does not fit, cut its copy to the length given above (drop secondary modifiers, repetition and examples; keep the assertion and its numbers, and every number in the page title), never shrinking type below the legibility floor. For a wording finding (source mismatch, a claim beyond its evidence: baseline, scope, cause, attribution) rewrite that wording from the evidence for this page, the title included, even where it then differs from the key message: the key message is a plan, the evidence is the authority; keep the numbers. allowOverlap is only for deliberately layered decorative characters, never to hide body collisions or overflow. Output the complete page YAML."
            ));
        } else {
            prompt.push_str(&format!(
                "\n\n## 当前页面源码(在此基础上做最小修复)\n\
                 ```yaml\n{seed}\n```\n\
                 保留当前构图、素材和无关元素。版式问题：先在空白处移动或放大问题元素的 bounds；放不下时删减问题元素的文案到上面给出的长度：删次要的修饰、重复和例子，保留判断句和其中的数字（页标题的数字必须原样保留），不要缩小字号到可读下限以下。措辞问题（与来源不符、结论超出证据：基线、范围、因果、署名）：按上方本页证据改写那句文字，页标题也照改，即使因此与“核心信息”不同——核心信息是规划，证据才是依据；数字保留。allowOverlap 只允许用于确实有意叠放的装饰字符，不得用来掩盖正文碰撞或溢出。输出完整页面 YAML。"
            ));
        }
    }
    prompt
}

pub fn author_page_input_sha256(prompt: &str, model: &str, max_rounds: i64) -> String {
    let payload_val = sort_json_value(&json!({
        "version": AUTHOR_INPUT_VERSION,
        "prompt": prompt,
        "model": model,
        "max_rounds": max_rounds,
        "max_tokens": MAX_TOKENS,
    }));
    let encoded = serde_json::to_string(&payload_val).unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(encoded.as_bytes());
    hex::encode(hasher.finalize())
}

#[allow(clippy::too_many_arguments)]
pub fn edit_page_prompt(
    deck_title: &str,
    deck_width: i64,
    deck_height: i64,
    page_index: usize,
    current_yaml: &str,
    instruction: &str,
    theme_block: &str,
    bible: &str,
    cheatsheet: &str,
    lang: &str,
) -> String {
    if lang == "zh" {
        format!(
            "你是顶级演示设计师。这是《{deck_title}》第 {} 页的当前 PPTD 源文件:\n\
             ```yaml\n{current_yaml}\n```\n\n\
             ## 用户的修改指令(必须完成)\n{instruction}\n\n\
             要求:在现有页面基础上修改,保持其余元素不动;输出修改后的完整页面 YAML(只输出 YAML)。\n\n\
             {theme_block}\n\n## 设计纪律\n{bible}\n\n\
             ## PPTD 格式子集\n{cheatsheet}\n\
             页面尺寸 {deck_width}×{deck_height} px。",
            page_index + 1
        )
    } else {
        format!(
            "You are a world-class presentation designer. Current PPTD source of page {} of \"{deck_title}\":\n\
             ```yaml\n{current_yaml}\n```\n\n\
             ## Edit instruction (must do)\n{instruction}\n\n\
             Modify the existing page; keep everything else intact. Output the COMPLETE updated page YAML only.\n\n\
             {theme_block}\n\n## Design discipline\n{bible}\n\n\
             ## PPTD subset\n{cheatsheet}\n\
             Page geometry {deck_width}×{deck_height} px.",
            page_index + 1
        )
    }
}

pub fn fallback_page_data(
    deck_title: &str,
    deck_width: i64,
    deck_height: i64,
    brief: &Value,
) -> Value {
    let clean = |value: &str, limit: usize| -> String {
        let stripped = source_marker_re().replace_all(value, "");
        let collapsed = ws_re().replace_all(&stripped, " ");
        let trimmed = collapsed.trim_matches(&[' ', '；', ';', '。'][..]);
        if internal_copy_re().is_match(trimmed) {
            return String::new();
        }
        let chars: Vec<char> = trimmed.chars().collect();
        if chars.len() <= limit {
            return trimmed.to_string();
        }
        let prefix: String = chars[..limit].iter().collect();
        let clipped = match prefix.rsplit_once(' ') {
            Some((left, _)) if !left.is_empty() => left,
            _ => prefix.as_str(),
        };
        format!(
            "{}…",
            clipped.trim_end_matches(&['，', ',', '；', ';', '：', ':'][..])
        )
    };

    let pt_raw = py_str_or_empty(brief.get("pageType"));
    let page_type = if pt_raw.is_empty() {
        "content".to_string()
    } else {
        pt_raw
    };
    let km = py_str_or_empty(brief.get("key_message"));
    let purp = py_str_or_empty(brief.get("purpose"));
    let title_src = if !km.is_empty() {
        km.as_str()
    } else if !purp.is_empty() {
        purp.as_str()
    } else {
        deck_title
    };
    let mut title = clean(title_src, 72);
    if title.is_empty() {
        title = clean(deck_title, 72);
    }
    let mut body = clean(&py_str_or_empty(brief.get("content_notes")), 420);
    if body.is_empty() {
        body = clean(&purp, 220);
    }
    if body == title {
        body.clear();
    }

    let mut elements = vec![
        json!({
            "elementId": "accent-rail",
            "elementType": "shape",
            "bounds": [0, 0, 18, deck_height],
            "shapeName": "rect",
            "fill": {"type": "solid", "color": "$accent"},
        }),
        json!({
            "elementId": "page-kind",
            "elementType": "text",
            "bounds": [72, 54, deck_width - 144, 30],
            "content": {
                "style": "$body",
                "fontSize": 12,
                "color": "$muted",
                "align": ["left", "middle"],
                "letterSpacing": 3,
                "text": page_type.replace('_', " ").to_uppercase(),
            },
        }),
    ];

    if page_type == "chapter" {
        elements.push(json!({
            "elementId": "chapter-panel",
            "elementType": "shape",
            "bounds": [0, 0, 360, deck_height],
            "shapeName": "rect",
            "fill": {"type": "solid", "color": "$primary"},
        }));
        elements.push(json!({
            "elementId": "chapter-mark",
            "elementType": "shape",
            "bounds": [420, 210, 72, 6],
            "shapeName": "rect",
            "fill": {"type": "solid", "color": "$accent"},
        }));
        elements.push(json!({
            "elementId": "title",
            "elementType": "text",
            "bounds": [420, 240, deck_width - 500, 220],
            "content": {
                "style": "$title",
                "fontSize": 42,
                "lineHeight": 1.25,
                "align": ["left", "middle"],
                "text": title,
            },
        }));
        if !body.is_empty() {
            elements.push(json!({
                "elementId": "body",
                "elementType": "text",
                "bounds": [420, 480, deck_width - 500, 100],
                "content": {
                    "style": "$body",
                    "color": "$muted",
                    "lineHeight": 1.5,
                    "align": ["left", "top"],
                    "text": body,
                },
            }));
        }
    } else {
        elements.push(json!({
            "elementId": "title",
            "elementType": "text",
            "bounds": [72, 112, deck_width - 180, 150],
            "content": {
                "style": "$title",
                "fontSize": 38,
                "lineHeight": 1.25,
                "align": ["left", "middle"],
                "text": title,
            },
        }));
        elements.push(json!({
            "elementId": "rule",
            "elementType": "shape",
            "bounds": [72, 282, 72, 6],
            "shapeName": "rect",
            "fill": {"type": "solid", "color": "$accent"},
        }));
        elements.push(json!({
            "elementId": "body-panel",
            "elementType": "shape",
            "bounds": [72, 326, deck_width - 144, deck_height - 398],
            "shapeName": "roundRect",
            "fill": {"type": "solid", "color": "$hairline"},
        }));
        if !body.is_empty() {
            elements.push(json!({
                "elementId": "body",
                "elementType": "text",
                "bounds": [112, 362, deck_width - 224, deck_height - 470],
                "content": {
                    "style": "$body",
                    "fontSize": 20,
                    "lineHeight": 1.55,
                    "align": ["left", "top"],
                    "text": body,
                },
            }));
        }
    }

    json!({
        "pageType": page_type,
        "background": {"type": "solid", "color": "$bg"},
        "elements": elements,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legibility_floor_detection_and_raise_lift_explicit_inherited_and_inline_sizes() {
        let theme = json!({
            "textStyles": {
                "caption": {"fontSize": 11},
                "body": {"fontSize": 18}
            }
        });
        let page = json!({
            "elements": [
                {
                    "elementId": "cap",
                    "elementType": "text",
                    "bounds": [40, 660, 400, 30],
                    "content": {"style": "$caption", "text": "Footnote"}
                },
                {
                    "elementId": "inline-small",
                    "elementType": "text",
                    "bounds": [40, 200, 400, 80],
                    "content": {
                        "style": "$body",
                        "text": "<p>Normal <span style=\"font-size:10.5px\">tiny</span></p>"
                    }
                }
            ]
        });

        let findings = legibility_findings(1280, &theme, page["elements"].as_array().unwrap());
        assert_eq!(findings.len(), 1);
        assert!(findings[0].contains("14px"), "{}", findings[0]);
        assert!(
            findings[0].contains("cap") && findings[0].contains("inline-small"),
            "{}",
            findings[0]
        );

        let raised = raise_to_legibility_floor_data(1280, &theme, &page);
        assert_eq!(raised["changed"], json!(true));
        let updated = &raised["data"];
        assert_eq!(updated["elements"][0]["content"]["fontSize"], json!(14.0));
        assert!(
            updated["elements"][1]["content"]["text"]
                .as_str()
                .unwrap()
                .contains("font-size:14px"),
            "{updated}"
        );
        // After raising, no legibility findings remain and a second pass is a no-op.
        assert!(
            legibility_findings(1280, &theme, updated["elements"].as_array().unwrap()).is_empty()
        );
        assert_eq!(
            raise_to_legibility_floor_data(1280, &theme, updated)["changed"],
            json!(false)
        );
    }

    #[test]
    fn brief_fidelity_text_numbers_coverage_and_claim_numbers_enforce_evidence_grounding() {
        let brief = json!({
            "key_message": "Retriever lifts recall from 61% to 78%",
            "content_notes": "Measured on 200 queries: baseline 61%, new 78%.",
            "deck_evidence_numbers": ["61", "78", "200"],
            "coverage": [
                {"kind": "result", "label": "Recall jump", "numbers": ["78"]}
            ]
        });
        let bad_page = json!({
            "elements": [
                {
                    "elementId": "title",
                    "elementType": "text",
                    "bounds": [40, 40, 900, 80],
                    "content": {"style": "$title", "text": "Retriever hits 99.9% accuracy"}
                },
                {
                    "elementId": "chart1",
                    "elementType": "chart",
                    "bounds": [40, 160, 600, 300],
                    "chartType": "column",
                    "data": {
                        "categories": ["Base", "New"],
                        "series": [
                            {"name": "S1", "color": "$primary", "values": [61, 88]},
                            {"name": "S2", "color": "$primary", "values": [61, 78]}
                        ]
                    }
                }
            ]
        });

        let findings = brief_fidelity_findings(&brief, &bad_page, 10);
        let joined = findings.join("\n");
        assert!(
            joined.contains("99.9"),
            "expected unsupported text number 99.9:\n{joined}"
        );
        assert!(
            joined.contains("颜色相同"),
            "expected duplicate series color:\n{joined}"
        );
        assert!(
            joined.contains("88"),
            "expected unsupported chart value 88:\n{joined}"
        );

        // Missing coverage number when neither text nor chart shows 78.
        let missing_cov_page = json!({
            "elements": [{
                "elementId": "title",
                "elementType": "text",
                "bounds": [40, 40, 900, 80],
                "content": {"style": "$title", "text": "Baseline stays at 61%"}
            }]
        });
        let cov = coverage_findings(&brief, &missing_cov_page);
        assert_eq!(cov.len(), 1);
        assert!(
            cov[0].contains("Recall jump") && cov[0].contains("78"),
            "{}",
            cov[0]
        );

        // Repair dropping a headline number from the seed title is flagged.
        let seed = json!({
            "elements": [{
                "elementId": "title",
                "elementType": "text",
                "content": {"style": "$title", "text": "Recall rises from 61% to 78%"}
            }]
        });
        let dropped = claim_number_findings(&seed, &missing_cov_page);
        assert_eq!(dropped.len(), 1);
        assert!(dropped[0].contains("78"), "{}", dropped[0]);
    }

    #[test]
    fn extract_yaml_and_validate_page_data_catch_markup_leak_and_language_violations() {
        let fenced = "Here is the slide:\n```yaml\npageType: content\nelements: []\n```\nDone.";
        assert_eq!(extract_yaml(fenced), "pageType: content\nelements: []");
        let bare = "Draft:\npageType: cover\nelements: []";
        assert_eq!(extract_yaml(bare), "pageType: cover\nelements: []");

        let theme = json!({"colors": {"bg": "#FFFFFF", "ink": "#111111"}});
        let page = json!({
            "pageType": "content",
            "background": {"type": "solid", "color": "#FFFFFF"},
            "elements": [{
                "elementId": "body",
                "elementType": "text",
                "bounds": [40, 40, 800, 120],
                "content": {
                    "fontSize": 20,
                    "text": "<p>See [S1] placeholder <script>x</script> 中文泄漏</p>"
                }
            }]
        });
        let findings = validate_page_data(
            "English Deck",
            [1280, 720],
            &theme,
            ".",
            "pages/01.page",
            &page,
            None,
            "en",
        );
        let joined = findings.join("\n");
        assert!(joined.contains("不支持的标签"), "{joined}");
        assert!(joined.contains("Chinese text"), "{joined}");
        assert!(joined.contains("内部策划/版式指令"), "{joined}");
        assert!(joined.contains("[S1]"), "{joined}");
    }
}
