use crate::common::{py_str, py_str_or_empty, replace_html_tags, ExactDecimal, RpcError};
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

use super::author::visible_text_values;
use super::components::expand_page_components;
use super::contracts::{normalise_slide_briefs, MIN_SLIDE_PAGES};
use super::coverage::assign_coverage;
use super::creative_plan::normalise_deck_plan;
use super::material::evidence_numbers_set;

const OUTLINE_CONTENT_RULES_ZH: &str = "\
内容纪律(最高优先级,先于版式):
a. 先通读全部证据,找出最重要的结论与结果,按受众需要组织成一条主线:问题/背景 → 做法 → 关键结果(带数字) → 局限/没做成的 → 结论;页面围绕这些结果,而不是平均覆盖每一节;
b. content 页的 key_message 是一句带具体数字或具体对象的判断,可直接作页标题(如“新检索器把召回率从 61% 提到 78%,延迟不变”),禁止“结果”“概览”“设计理念”式的栏目名;它会成为页标题,压缩时不得超出证据:相对数字写明对照基线,保留结果的时间窗、样本和条件,前后对比或同期变化不写成因果(证据写明原因时除外),署名与角色照证据原样写;
c. content_notes 逐条列出本页要放的证据:每条写出原样的数字、单位、对照、条件和限定语,并标注 [M#]/[S#];不写泛泛的描述;
d. 有证据时,每个 content 页至少引用一个证据编号;
e. 不规划关于演示本身的页(议程、讲述路线、怎么读、致谢、Q&A);final 页用 2-4 条带数字的结论收束,回答开篇问题;
f. 面试/工作汇报:区分本人做的决定和贡献与团队结果,讲清问题、取舍和实测证据,并说明没做成或落后的地方。
";

const OUTLINE_CONTENT_RULES_EN: &str = "\
Content discipline (highest priority, before layout): read all the evidence first and build one storyline around its most important results for this audience (problem/context -> approach -> key results with numbers -> limits / what did not work -> conclusion) rather than covering every section evenly. Every content page key_message is one assertion carrying its specific number or object, usable as the slide title (e.g. \"The new retriever lifts recall from 61% to 78% at equal latency\"), never a topic label such as \"Results\" or \"Overview\". It becomes the slide title, so compressing it never goes beyond the evidence: a relative number names its baseline; a result keeps its time window, sample and conditions; a before/after or concurrent change is stated as such, never as a cause unless the evidence states one; roles keep their attribution exactly as written. content_notes lists the page evidence item by item with the exact numbers, units, baselines, conditions and qualifiers, each citing [M#]/[S#]; no generic description. When evidence exists every content page cites at least one id. Plan no pages about the presentation itself (agenda, roadmap, how to read, thanks, Q&A); the final page closes with 2-4 numbered conclusions that answer the opening question. For interviews and work reviews separate the speaker's own decisions and contributions from team results, state trade-offs and measured evidence, and say where it lost.
";

fn s_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\bS\d+\b").expect("valid regex"))
}

fn m_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\bM\d+\b").expect("valid regex"))
}

fn slug_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^a-z0-9]+").expect("valid regex"))
}

fn safe_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"[\\/:*?"<>|\s]+"#).expect("valid regex"))
}

fn remote_asset_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^media/remote_[0-9a-f]{16}\.(?:png|jpe?g|gif|webp|svg)$").expect("valid regex")
    })
}

fn ws_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+").expect("valid regex"))
}

#[allow(clippy::too_many_arguments)]
pub fn build_outline_prompt(
    topic: &str,
    lang: &str,
    max_pages: usize,
    scenarios_doc: &str,
    themes_doc: &str,
    audience_guidance: &str,
    style_hint: &str,
    research_doc: &str,
    research_as_of: &str,
    material: &str,
    coverage: &str,
) -> String {
    let mut research_block = if !material.is_empty() {
        let cov = if !coverage.is_empty() {
            format!("{coverage}\n")
        } else {
            String::new()
        };
        format!(
            "## Caller-supplied source material (AUTHORITATIVE — read fully)\n\
             This is the only evidence for this deck, split into verbatim units [M#] (with their section). Treat its facts, figures, dates, conditions and attributions as ground truth: reproduce them exactly, never from memory, and never invent, round or inflate a metric. Keep every qualifier the material attaches (not significant, single run, estimate, component-level, unverified). Where the material marks a team result, keep that attribution; where a number is absent, use a qualitative statement.\n\
             {material}\n\n{cov}"
        )
    } else if !research_doc.is_empty() {
        format!("## Grounded research cards (cite source ids in content_notes)\n{research_doc}\n\n")
    } else {
        "## Research status\nNo grounded cards were available. Do not invent specific facts, dates, quotations or statistics.\n\n".to_string()
    };

    research_block.push_str(&format!(
        "## Audience and evidence guidance\n\
         The following scenario is a provisional hint; the actual user request and supplied template take precedence. Research talks must separate claims, experimental conditions and limitations. Interview/work decks must distinguish personal contribution from team outcomes and retain the measurement basis. Never infer personal achievements from public web sources. Missing evidence requires a qualitative statement or an explicit unresolved question, never invented numbers.\n\
         {audience_guidance}\n\n"
    ));

    let min_p = MIN_SLIDE_PAGES;
    if lang == "zh" {
        let style_line = if style_hint.is_empty() {
            String::new()
        } else {
            format!("用户风格要求:{style_hint}")
        };
        let as_of = if research_as_of.is_empty() {
            "未知"
        } else {
            research_as_of
        };
        format!(
            "你是一名演示文稿总编。为主题《{topic}》设计一份演示 deck 的大纲。\n\
             {style_line}\n\n\
             研究截止时间: {as_of}\n\
             {research_block}\
             输出严格 JSON(无围栏无解释):\n\
             {{\"title\": \"deck 标题\", \"scenario\": \"场景id\", \"theme_id\": \"主题id或空\",\n\
              \"pages\": [{{\"pageType\": \"cover|table_of_contents|chapter|content|final\",\n\
               \"purpose\": \"本页读者任务(一句话)\", \"key_message\": \"本页核心信息/判断句\",\n\
               \"layout_hint\": \"版式提示(如: 左图右文/大数字+三行支撑/时间线)\",\n\
               \"content_notes\": \"本页要点素材(事实/数据/要点,供页作者展开)\",\n\
               \"layout_archetype\": \"full-bleed-hero|split-editorial|metric-focus|diagram-flow|comparison-field|timeline-ribbon|evidence-quote|closing-resolve\", \"asset_mode\": \"generate|code|none\",\n\
              \"visual_modality\": \"hero-image|annotated-evidence|native-chart|native-diagram|timeline|comparison|table|quote|code|formula|map|minimal-type\",\n\
              \"asset_prompt\": \"若 generate,用英文写无文字的主视觉提示词\"}}]}}\n\
             要求:\n1. pages 数量 {min_p} 到 {max_pages};\n\
             2. scenario 从以下选择: {scenarios_doc};theme_id 只能从下列属于所选 scenario 的主题中选择,按用户风格要求的深/浅与气质匹配,无合适项时留空: {themes_doc};\n\
             3. 首页 cover,末页 final(回答开篇问题/给出行动,禁止孤悬\"谢谢\");\n\
             4. 每页 key_message 必须是完整判断句,不是栏目名;\n\
             5. 节奏:密页与呼吸页交替;内容页不连续同构;\n\
             6. 事实/数字/引语必须在 content_notes 标注支持它的 [S#];没有来源卡支持时不得编造;\n\
             7. 先回答“截至研究截止时间，最新状态是什么”：只要 current 或 official 检索车道出现发布、预售、价格等状态更新，至少一页必须引用对应 [S#]，不得只使用 background 旧材料;\n\
             8. 冲突时优先时间更近且真正的第一方官方来源；official 只是“官方来源候选检索车道”，仍须根据域名和正文判断，不能因检索词含“官方”就认定为官方;\n\
             9. 严格区分预售价、最终售价、传闻和估算；较新证据已给出预售价时，不得继续写“价格尚未公布”或省略已经公布的价格状态;\n\
             10. 精确价格/日期/参数优先直接引用第一方页面；若只有二手来源，至少两家独立来源一致才写成确定数字，单一二手摘要只能写成待核实状态，不能擅自修正或四舍五入;\n\
             11. generate 只用于照片感/编辑插画主视觉;数据图表、流程和对比必须由 PPTD 原生元素绘制(asset_mode=code),避免图生文字和虚构数据;\n\
             12. 每页选择一个 visual_modality:引用的证据里有可比数字才选 native-chart/table/comparison,真实流程才选 native-diagram/timeline,否则用 minimal-type,不要为了版式多样编造图形。\n\
             {OUTLINE_CONTENT_RULES_ZH}"
        )
    } else {
        let style_line = if style_hint.is_empty() {
            String::new()
        } else {
            format!("Style request: {style_hint}")
        };
        let as_of = if research_as_of.is_empty() {
            "unknown"
        } else {
            research_as_of
        };
        format!(
            "You are a presentation editor. Design the outline of a deck about \"{topic}\".\n\
             {style_line}\n\n\
             Research cutoff: {as_of}\n\
             {research_block}\
             Output strict JSON (no fences):\n\
             {{\"title\": \"...\", \"scenario\": \"scenario-id\", \"theme_id\": \"or empty\",\n\
              \"pages\": [{{\"pageType\": \"cover|table_of_contents|chapter|content|final\", \"purpose\": \"reader task, one sentence\", \"key_message\": \"the judgment\", \"layout_hint\": \"e.g. image-left-text-right / big number + supports\", \"content_notes\": \"facts/points the page author expands\", \"layout_archetype\": \"full-bleed-hero|split-editorial|metric-focus|diagram-flow|comparison-field|timeline-ribbon|evidence-quote|closing-resolve\", \"asset_mode\": \"generate|code|none\", \"visual_modality\": \"hero-image|annotated-evidence|native-chart|native-diagram|timeline|comparison|table|quote|code|formula|map|minimal-type\", \"asset_prompt\": \"English, text-free hero visual prompt if generate\"}}]}}\n\
             Rules: {min_p}..{max_pages} pages; scenario one of {scenarios_doc}; theme_id one of the themes registered for that scenario, matched to the style request's light/dark tone and mood, else empty: {themes_doc}; first page cover, last page final (answer the opening question, never a bare \"thank you\"); every key_message is a complete judgment sentence; alternate dense and breathing pages; cite [S#] in content_notes for every fact, number or quote and invent nothing unsupported; if current/official-search cards contain a launch, availability, presale, or price update, at least one page must cite that current-state evidence instead of relying only on background cards; prefer the newest genuine first-party source when sources conflict (the official lane contains candidates, not an authority guarantee); distinguish presale price, final price, rumor, and estimate; never say price is unannounced when newer evidence already announces a presale price; exact prices, dates, and specs must come from a first-party page or agree across two independent secondary sources—never silently round or repair one secondary snippet; use generate only for photographic/editorial hero art, while charts, flows and comparisons use native PPTD elements (asset_mode=code); choose one visual_modality per page: native-chart/table/comparison only when the cited evidence has comparable numbers, native-diagram/timeline only for a real process in the source, otherwise minimal-type; never invent a graphic for layout variety.\n\
             {OUTLINE_CONTENT_RULES_EN}"
        )
    }
}

pub fn json_object_closes(text: &str, start: usize) -> bool {
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    for ch in text[start..].chars() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
        } else if ch == '"' {
            in_string = true;
        } else if ch == '{' || ch == '[' {
            depth += 1;
        } else if ch == '}' || ch == ']' {
            depth -= 1;
            if depth == 0 {
                return true;
            }
        }
    }
    false
}

pub fn outline_json(content: &str, usage: &Value) -> Result<Value, RpcError> {
    let start = content.find('{');
    let finish_reason = usage
        .get("finish_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let cut_off =
        finish_reason == "length" || start.is_some_and(|s| !json_object_closes(content, s));
    if cut_off {
        let tokens = usage.get("completion_tokens").filter(|v| match v {
            Value::Null => false,
            Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
            Value::String(s) => !s.is_empty(),
            _ => true,
        });
        let detail = match tokens {
            Some(t) => format!(" ({} completion tokens)", py_str(t)),
            None => String::new(),
        };
        return Err(RpcError::new(
            "ValueError",
            format!("outline reply was cut off at the output limit{detail} before its JSON closed"),
        ));
    }
    let Some(s) = start else {
        return Err(RpcError::new(
            "ValueError",
            "outline reply has no JSON object",
        ));
    };
    let mut stream = serde_json::Deserializer::from_str(&content[s..]).into_iter::<Value>();
    let raw = match stream.next() {
        Some(Ok(v)) => v,
        Some(Err(e)) => return Err(RpcError::new("ValueError", format!("{e}"))),
        None => {
            return Err(RpcError::new(
                "ValueError",
                "outline reply has no JSON object",
            ))
        }
    };
    if !raw.is_object() {
        return Err(RpcError::new(
            "ValueError",
            "outline reply is not a JSON object",
        ));
    }
    Ok(raw)
}

pub fn outline_candidate(
    content: &str,
    topic: &str,
    research: &Value,
    maximum: usize,
    usage: &Value,
    known_scenarios: &[String],
    fallback_scenario: &str,
) -> Result<Value, RpcError> {
    let raw = outline_json(content, usage)?;
    let pages_raw = raw.get("pages").and_then(Value::as_array);
    let raw_len = pages_raw.map(Vec::len).unwrap_or(0);
    let min_pages = MIN_SLIDE_PAGES as usize;
    if pages_raw.is_none() || raw_len < min_pages {
        return Err(RpcError::new(
            "ValueError",
            format!("outline has {raw_len} pages (need ≥{MIN_SLIDE_PAGES})"),
        ));
    }
    let pages_val = Value::Array(pages_raw.unwrap().clone());
    let pages = normalise_slide_briefs(Some(&pages_val), maximum);
    if pages.len() < min_pages {
        return Err(RpcError::new(
            "ValueError",
            format!(
                "outline has {} usable page briefs (need ≥{MIN_SLIDE_PAGES})",
                pages.len()
            ),
        ));
    }
    let raw_scenario = py_str_or_empty(raw.get("scenario"));
    let scenario = if known_scenarios.iter().any(|s| s == &raw_scenario) {
        raw_scenario
    } else {
        fallback_scenario.to_string()
    };
    let cards = research
        .get("cards")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let title_raw = py_str_or_empty(raw.get("title"));
    let title: String = (if title_raw.is_empty() {
        topic
    } else {
        &title_raw
    })
    .trim()
    .chars()
    .take(120)
    .collect();
    let theme_id = py_str_or_empty(raw.get("theme_id")).trim().to_string();
    let visual_motif: String = py_str_or_empty(raw.get("visual_motif"))
        .trim()
        .chars()
        .take(600)
        .collect();
    let mut out = json!({
        "title": title,
        "scenario": scenario,
        "theme_id": theme_id,
        "visual_motif": visual_motif,
        "pages": pages,
        "source_cards": cards,
        "research_as_of": py_str_or_empty(research.get("as_of")),
        "usage": if usage.is_object() { usage.clone() } else { json!({}) },
    });
    out = normalise_deck_plan(&out);

    let mut cards_by_id: HashMap<String, Value> = HashMap::new();
    for card in research
        .get("cards")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let cid = py_str_or_empty(card.get("id"));
        cards_by_id.insert(cid, card.clone());
    }
    let mut material_by_id: HashMap<String, Value> = HashMap::new();
    for card in research
        .get("material_cards")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let cid = py_str_or_empty(card.get("id"));
        material_by_id.insert(cid, card.clone());
    }

    if let Some(page_arr) = out.get_mut("pages").and_then(Value::as_array_mut) {
        for page in page_arr {
            let notes = py_str_or_empty(page.get("content_notes"));
            let mut sources: Vec<Value> = s_id_re()
                .find_iter(&notes)
                .filter_map(|m| cards_by_id.get(m.as_str()).cloned())
                .take(4)
                .collect();
            let mut seen_m: HashSet<String> = HashSet::new();
            for m in m_id_re().find_iter(&notes) {
                let uid = m.as_str().to_string();
                if seen_m.insert(uid.clone()) {
                    if let Some(card) = material_by_id.get(&uid) {
                        sources.push(card.clone());
                    }
                }
            }
            if let Some(obj) = page.as_object_mut() {
                obj.insert("sources".to_string(), Value::Array(sources));
            }
        }
    }
    Ok(out)
}

pub fn outline_errors_core(research: &Value, artifact: &Value) -> Value {
    let empty_vec = Vec::new();
    let pages = artifact
        .get("pages")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    if pages.len() < MIN_SLIDE_PAGES as usize {
        return json!({
            "errors": [format!("outline too thin ({} pages)", pages.len())],
            "outline_text": "",
            "cited_ids": [],
            "early_return": true,
        });
    }
    for (i, p) in pages.iter().enumerate() {
        let has_km = !py_str_or_empty(p.get("key_message")).is_empty();
        let has_purp = !py_str_or_empty(p.get("purpose")).is_empty();
        if !(has_km || has_purp) {
            return json!({
                "errors": [format!("outline page {} has neither key_message nor purpose", i + 1)],
                "outline_text": "",
                "cited_ids": [],
                "early_return": true,
            });
        }
    }
    let mut errors: Vec<String> = Vec::new();
    if research
        .get("material_cards")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        let uncited: Vec<usize> = pages
            .iter()
            .enumerate()
            .filter_map(|(idx, page)| {
                if page.get("pageType").and_then(Value::as_str) != Some("content") {
                    return None;
                }
                let has_mat = page
                    .get("sources")
                    .and_then(Value::as_array)
                    .is_some_and(|s| {
                        s.iter()
                            .any(|src| src.get("kind").and_then(Value::as_str) == Some("material"))
                    });
                if !has_mat {
                    Some(idx + 1)
                } else {
                    None
                }
            })
            .collect();
        if !uncited.is_empty() {
            let list_s = format!(
                "[{}]",
                uncited
                    .iter()
                    .map(|i| i.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            errors.push(format!(
                "content pages {list_s} cite no supplied-material evidence [M#]; every content page must carry the exact facts it presents from the material"
            ));
        }
    }
    if let Some(cov) = artifact.get("coverage").filter(|v| !v.is_null()) {
        if cov.as_object().is_some_and(|m| !m.is_empty()) {
            let (_assigned, gaps) = assign_coverage(Some(cov), pages);
            errors.extend(gaps);
        }
    }
    let mut parts = Vec::new();
    for page in pages {
        for field in ["purpose", "key_message", "content_notes"] {
            parts.push(py_str_or_empty(page.get(field)));
        }
    }
    let outline_text = parts.join("\n");
    let mut cited_ids: Vec<String> = s_id_re()
        .find_iter(&outline_text)
        .map(|m| m.as_str().to_string())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    cited_ids.sort();
    json!({
        "errors": errors,
        "outline_text": outline_text,
        "cited_ids": cited_ids,
        "early_return": false,
    })
}

pub fn outline_score(candidate: &Value) -> i64 {
    let empty_vec = Vec::new();
    let pages = candidate
        .get("pages")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    let layouts: Vec<String> = pages
        .iter()
        .map(|p| py_str_or_empty(p.get("layout_archetype")))
        .collect();
    let modalities: Vec<String> = pages
        .iter()
        .map(|p| py_str_or_empty(p.get("visual_modality")))
        .collect();
    let cited: i64 = pages
        .iter()
        .filter(|p| {
            p.get("sources")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
        })
        .count() as i64;
    let consecutive_repeats: i64 = layouts.windows(2).filter(|w| w[0] == w[1]).count() as i64;
    let unique_layouts = layouts.into_iter().collect::<HashSet<_>>().len() as i64;
    let unique_mods = modalities.into_iter().collect::<HashSet<_>>().len() as i64;
    (pages.len() as i64) * 2 + unique_layouts * 5 + unique_mods * 6 + cited * 3
        - consecutive_repeats * 8
}

pub fn outline_digest(candidate: &Value) -> Value {
    const FIELDS: &[&str] = &[
        "pageType",
        "purpose",
        "key_message",
        "content_notes",
        "layout_archetype",
        "visual_modality",
        "asset_mode",
        "narrative_role",
    ];
    let pages: Vec<Value> = candidate
        .get("pages")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|p| {
                    let mut m = Map::new();
                    for &f in FIELDS {
                        if let Some(v) = p.get(f) {
                            let truthy = match v {
                                Value::Null => false,
                                Value::Bool(b) => *b,
                                Value::String(s) => !s.is_empty(),
                                Value::Array(a) => !a.is_empty(),
                                Value::Object(o) => !o.is_empty(),
                                Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
                            };
                            if truthy {
                                m.insert(f.to_string(), v.clone());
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
        "scenario": candidate.get("scenario").cloned().unwrap_or(Value::Null),
        "visual_motif": candidate.get("visual_motif").cloned().unwrap_or(Value::Null),
        "pages": pages,
    })
}

pub fn coverage_prompt_block(coverage: &Value) -> String {
    let inv = coverage
        .get("inventory")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty());
    let figs = coverage
        .get("figures")
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty());
    if inv.is_none() && figs.is_none() {
        return String::new();
    }
    let mut lines = vec![
        "## Source coverage (binding)".to_string(),
        "The deck must carry every headline result below with its numbers: some page cites its [M#] units and writes the values in content_notes. A page that presents a figure or table must write the values that figure shows (from the units listed for it) so the page can plot or tabulate them; never describe a figure in words when its values are in the material. The [H#] ids are bookkeeping: never write them into key_message.".to_string(),
        "Headline results:".to_string(),
    ];
    if let Some(entries) = inv {
        for entry in entries {
            let nums: Vec<String> = entry
                .get("numbers")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(py_str).collect())
                .unwrap_or_default();
            let values = if nums.is_empty() {
                "qualitative".to_string()
            } else {
                nums.join(", ")
            };
            let units: Vec<String> = entry
                .get("units")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(py_str).collect())
                .unwrap_or_default();
            lines.push(format!(
                "- [{}] {} [{}] values: {values}",
                py_str_or_empty(entry.get("id")),
                py_str_or_empty(entry.get("claim")),
                units.join(", ")
            ));
        }
    }
    if let Some(fig_map) = figs {
        lines.push("Figures and tables with values in the material:".to_string());
        for (key, entry) in fig_map {
            let units: Vec<String> = entry
                .get("units")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(py_str).collect())
                .unwrap_or_default();
            lines.push(format!("- {key}: [{}]", units.join(", ")));
        }
    }
    format!("{}\n", lines.join("\n"))
}

pub fn slug(value: &Value) -> String {
    let raw = py_str_or_empty(Some(value));
    let src = if raw.is_empty() { "content" } else { &raw };
    let lower = src.to_ascii_lowercase();
    let replaced = slug_re().replace_all(&lower, "_");
    let trimmed = replaced.trim_matches('_');
    if trimmed.is_empty() {
        "content".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn author_page_name(index: usize, brief: &Value) -> String {
    format!(
        "pages/{:02}_{}.page",
        index + 1,
        slug(brief.get("pageType").unwrap_or(&Value::Null))
    )
}

pub fn gate_author(artifact: &Value) -> Vec<String> {
    let has_files = artifact
        .get("page_files")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    if !has_files {
        return vec!["author produced zero pages".to_string()];
    }
    let total = artifact.get("total").and_then(Value::as_i64).unwrap_or(0);
    let authored = artifact
        .get("authored")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if total != 0 && authored < total {
        let pages: Vec<String> = artifact
            .get("fallback_pages")
            .and_then(Value::as_array)
            .map(|a| a.iter().take(12).map(py_str).collect())
            .unwrap_or_default();
        let suffix = if pages.is_empty() {
            String::new()
        } else {
            format!(" (pages {})", pages.join(", "))
        };
        let detail = artifact
            .get("fallback_findings")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .map(py_str)
            .unwrap_or_default();
        let msg = format!(
            "{} of {total} pages used a fallback{suffix}; designer-quality publication requires every page to pass the author contract. {detail}",
            total - authored
        );
        return vec![msg.trim().to_string()];
    }
    Vec::new()
}

pub fn remote_asset_name(url: &str) -> String {
    let base = url.split('?').next().unwrap_or(url);
    let ext = Path::new(base)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_ascii_lowercase()))
        .filter(|e| {
            matches!(
                e.as_str(),
                ".png" | ".jpg" | ".jpeg" | ".gif" | ".webp" | ".svg"
            )
        })
        .unwrap_or_else(|| ".jpg".to_string());
    let mut hasher = Sha256::new();
    hasher.update(url.as_bytes());
    let hex_digest = hex::encode(hasher.finalize());
    format!("media/remote_{}{ext}", &hex_digest[..16])
}

pub fn remote_paths_in_deck(pages: &[Value]) -> Vec<String> {
    let mut paths: HashSet<String> = HashSet::new();
    for page in pages {
        if let Some(elements) = page.get("elements").and_then(Value::as_array) {
            for el in elements {
                if el.is_object() {
                    let src = py_str_or_empty(el.get("src"));
                    if remote_asset_path_re().is_match(&src) {
                        paths.insert(src);
                    }
                }
            }
        }
        if let Some(bg) = page.get("background").and_then(Value::as_object) {
            let src = py_str_or_empty(bg.get("src"));
            if remote_asset_path_re().is_match(&src) {
                paths.insert(src);
            }
        }
    }
    let mut out: Vec<String> = paths.into_iter().collect();
    out.sort();
    out
}

pub fn gate_render(expected: usize, artifact: &Value) -> Vec<String> {
    if artifact.get("skipped").and_then(Value::as_bool) == Some(true) {
        return Vec::new();
    }
    let previews_len = artifact
        .get("previews")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let failed_len = artifact
        .get("failed")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let mut errors = Vec::new();
    if failed_len > 0 {
        errors.push(format!("{failed_len} preview page(s) failed to render"));
    }
    if expected > 0 && previews_len != expected {
        errors.push(format!(
            "render produced {previews_len} of {expected} page previews"
        ));
    }
    errors
}

pub fn gate_layout_qa(artifact: &Value) -> Vec<String> {
    if artifact.get("ran").and_then(Value::as_bool) != Some(true) {
        return Vec::new();
    }
    let empty_vec = Vec::new();
    let findings = artifact
        .get("findings")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    if artifact.get("ok").and_then(Value::as_bool) == Some(true) && findings.is_empty() {
        return Vec::new();
    }
    let examples: Vec<String> = findings
        .iter()
        .take(3)
        .filter(|i| i.is_object())
        .map(|i| {
            let m = py_str_or_empty(i.get("message"));
            if m.is_empty() {
                py_str(i)
            } else {
                m
            }
        })
        .collect();
    let detail = examples.join("; ");
    let suffix = if detail.is_empty() {
        String::new()
    } else {
        format!(": {detail}")
    };
    vec![format!(
        "layout QA still has {} unresolved finding(s){suffix}",
        findings.len()
    )]
}

pub fn page_review_evidence(
    research: &Value,
    outline: &Value,
    page_index: usize,
    page_data: &Value,
    total: i64,
) -> Value {
    if !page_data.is_object() {
        return json!({});
    }
    let elements = match expand_page_components(page_data) {
        Ok(e) => e,
        Err(_) => return json!({}),
    };
    let texts: Vec<String> = visible_text_values(&json!({"elements": elements}))
        .into_iter()
        .filter_map(|v| {
            let stripped = replace_html_tags(&v, " ");
            let collapsed = ws_re().replace_all(&stripped, " ").trim().to_string();
            if collapsed.is_empty() {
                None
            } else {
                Some(collapsed)
            }
        })
        .collect();
    let mut cards: Vec<&Value> = Vec::new();
    for key in ["material_cards", "cards"] {
        if let Some(arr) = research.get(key).and_then(Value::as_array) {
            cards.extend(arr.iter().filter(|c| c.is_object()));
        }
    }
    let page = outline
        .get("pages")
        .and_then(Value::as_array)
        .and_then(|p| p.get(page_index));
    let cited_texts: Vec<String> = page
        .and_then(|p| p.get("sources"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|s| s.is_object())
                .map(|s| py_str_or_empty(s.get("point")))
                .collect()
        })
        .unwrap_or_default();
    let cited = evidence_numbers_set(cited_texts.iter().map(String::as_str));
    let mut wanted: Vec<ExactDecimal> = evidence_numbers_set(texts.iter().map(String::as_str))
        .into_iter()
        .filter(|n| {
            !cited.contains(n)
                && !n
                    .to_i64_if_integral()
                    .is_some_and(|iv| (0..=total).contains(&iv))
        })
        .collect();
    wanted.sort();

    let mut units: Vec<Value> = Vec::new();
    for number in &wanted {
        for card in &cards {
            let pt = py_str_or_empty(card.get("point"));
            let card_nums = evidence_numbers_set([pt.as_str()]);
            if card_nums.contains(number) {
                if !units.iter().any(|u| u == *card) {
                    units.push((*card).clone());
                }
                break;
            }
        }
    }
    json!({
        "page_texts": texts,
        "number_sources": units,
    })
}

pub fn page_numbers(page_data: &Value) -> Vec<String> {
    if !page_data.is_object() {
        return Vec::new();
    }
    let elements = match expand_page_components(page_data) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };
    let vis: Vec<String> = visible_text_values(&json!({"elements": elements}))
        .into_iter()
        .map(|v| replace_html_tags(&v, " "))
        .collect();
    let mut nums: Vec<ExactDecimal> = evidence_numbers_set(vis.iter().map(String::as_str))
        .into_iter()
        .collect();
    nums.sort();
    nums.into_iter().map(|d| d.display).collect()
}

pub fn dropped_numbers(seed_data: &Value, candidate_data: &Value, feedback: &str) -> Vec<String> {
    let parse_set = |data: &Value| -> HashSet<ExactDecimal> {
        if !data.is_object() {
            return HashSet::new();
        }
        let Ok(elements) = expand_page_components(data) else {
            return HashSet::new();
        };
        let vis: Vec<String> = visible_text_values(&json!({"elements": elements}))
            .into_iter()
            .map(|v| replace_html_tags(&v, " "))
            .collect();
        evidence_numbers_set(vis.iter().map(String::as_str))
    };
    let seed_set = parse_set(seed_data);
    let cand_set = parse_set(candidate_data);
    let fb_set = evidence_numbers_set([feedback]);
    let mut dropped: Vec<ExactDecimal> = seed_set
        .into_iter()
        .filter(|n| !cand_set.contains(n) && !fb_set.contains(n))
        .collect();
    dropped.sort();
    dropped.into_iter().map(|d| d.display).collect()
}

pub fn actionable_visual_findings(result: &Value) -> Vec<Value> {
    result
        .get("findings")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter(|item| {
                    matches!(
                        item.get("severity").and_then(Value::as_str),
                        Some("blocker" | "major")
                    )
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

pub fn visual_score(findings: &[Value]) -> (usize, usize) {
    let blockers = findings
        .iter()
        .filter(|i| i.get("severity").and_then(Value::as_str) == Some("blocker"))
        .count();
    let majors = findings
        .iter()
        .filter(|i| i.get("severity").and_then(Value::as_str) == Some("major"))
        .count();
    (blockers, majors)
}

pub fn gate_visual_qa(artifact: &Value) -> Vec<String> {
    let empty_vec = Vec::new();
    let remaining = artifact
        .get("remaining")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    if remaining.is_empty() {
        return Vec::new();
    }
    let issues: Vec<String> = remaining
        .iter()
        .take(3)
        .map(|f| {
            let iss = py_str_or_empty(f.get("issue"));
            if iss.is_empty() {
                py_str(f)
            } else {
                iss
            }
        })
        .collect();
    vec![format!(
        "visual QA has {} unresolved major/blocker finding(s): {}",
        remaining.len(),
        issues.join("; ")
    )]
}

pub fn safe_name(title: &str) -> String {
    let src = if title.trim().is_empty() {
        "deck"
    } else {
        title.trim()
    };
    let replaced = safe_name_re().replace_all(src, "_");
    let clipped: String = replaced.chars().take(80).collect();
    if clipped.is_empty() {
        "deck".to_string()
    } else {
        clipped
    }
}

pub fn build_deck_quality_summary(
    author: &Value,
    research: &Value,
    layout_qa: &Value,
    qa: &Value,
) -> Value {
    let mut quality_issues: Vec<String> = Vec::new();
    if let Some(fb) = author
        .get("fallback_pages")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let slice: Vec<String> = fb.iter().take(12).map(py_str).collect();
        quality_issues.push(format!("fallback pages remained: [{}]", slice.join(", ")));
    }
    if let Some(af) = author
        .get("asset_findings")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        quality_issues.push(format!(
            "{} planned visual asset(s) were unavailable",
            af.len()
        ));
    }
    if research.get("degraded").and_then(Value::as_bool) == Some(true) {
        let r = py_str_or_empty(research.get("reason"));
        quality_issues.push(if r.is_empty() {
            "research evidence was degraded".to_string()
        } else {
            r
        });
    }
    if layout_qa.get("ran").and_then(Value::as_bool) != Some(true) {
        let r = py_str_or_empty(layout_qa.get("reason"));
        quality_issues.push(if r.is_empty() {
            "layout QA did not run".to_string()
        } else {
            r
        });
    }
    if qa.get("ran").and_then(Value::as_bool) != Some(true) {
        let r = py_str_or_empty(qa.get("reason"));
        quality_issues.push(if r.is_empty() {
            "visual QA did not run".to_string()
        } else {
            r
        });
    } else {
        let unrev = qa.get("unreviewed").and_then(Value::as_i64).unwrap_or(0);
        if unrev != 0 {
            quality_issues.push(format!("{unrev} page(s) were not reviewed by visual QA"));
        }
    }
    if qa.get("coherenceReviewed").and_then(Value::as_bool) == Some(false) {
        quality_issues.push("whole-deck visual coherence was not reviewed".to_string());
    }
    let reason = quality_issues
        .iter()
        .take(6)
        .cloned()
        .collect::<Vec<_>>()
        .join("; ");
    json!({
        "degraded": !quality_issues.is_empty(),
        "reason": reason,
        "issues": quality_issues,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_object_closes_and_outline_json_classify_truncation_missing_and_valid_replies() {
        assert!(json_object_closes(r#"{"a": "brace } inside string"}"#, 0));
        assert!(!json_object_closes(r#"{"a": [1, 2"#, 0));

        let ok = outline_json(r#"prefix {"title":"Demo","pages":[]} suffix"#, &json!({}))
            .expect("valid json");
        assert_eq!(ok["title"], json!("Demo"));

        let cut_reason = outline_json(
            r#"{"title":"Demo"}"#,
            &json!({"finish_reason": "length", "completion_tokens": 4096}),
        )
        .unwrap_err();
        assert_eq!(cut_reason.error_type, "ValueError");
        assert!(
            cut_reason.message.contains("cut off at the output limit")
                && cut_reason.message.contains("4096 completion tokens"),
            "{}",
            cut_reason.message
        );

        let unclosed = outline_json(r#"{"title":"Demo""#, &json!({})).unwrap_err();
        assert_eq!(unclosed.error_type, "ValueError");
        assert!(
            unclosed.message.contains("before its JSON closed"),
            "{}",
            unclosed.message
        );

        let no_json = outline_json("plain prose without braces", &json!({})).unwrap_err();
        assert_eq!(no_json.error_type, "ValueError");
        assert_eq!(no_json.message, "outline reply has no JSON object");
    }

    #[test]
    fn outline_candidate_scoring_and_error_checks_enforce_page_count_and_material_citations() {
        let research = json!({
            "as_of": "2026-12-01",
            "cards": [{"id": "S1", "point": "Web fact 42"}],
            "material_cards": [{"id": "M1", "kind": "material", "point": "Latency drops 35%"}]
        });
        let raw = json!({
            "title": "Latency Study",
            "scenario": "unknown-scenario",
            "pages": [
                {"pageType": "cover", "key_message": "Latency Study", "layout_archetype": "full-bleed-hero", "visual_modality": "hero-image", "content_notes": "Overview"},
                {"pageType": "content", "key_message": "Latency drops 35%", "layout_archetype": "metric-focus", "visual_modality": "native-chart", "content_notes": "Measured drop [M1] and [S1]"},
                {"pageType": "final", "key_message": "Adopt v2", "layout_archetype": "closing-resolve", "visual_modality": "minimal-type", "content_notes": "Summary"}
            ]
        })
        .to_string();

        let cand = outline_candidate(
            &raw,
            "Fallback",
            &research,
            10,
            &json!({}),
            &["academic-research".to_string()],
            "academic-research",
        )
        .expect("valid candidate");
        assert_eq!(cand["scenario"], json!("academic-research"));
        assert_eq!(cand["pages"][1]["sources"].as_array().unwrap().len(), 2);

        let check = outline_errors_core(&research, &cand);
        assert_eq!(check["errors"], json!([]));
        assert_eq!(check["cited_ids"], json!(["S1"]));

        // Removing material citation from content page triggers uncited error.
        let mut uncited = cand.clone();
        uncited["pages"][1]["sources"] = json!([]);
        let bad_check = outline_errors_core(&research, &uncited);
        assert!(
            bad_check["errors"][0]
                .as_str()
                .unwrap()
                .contains("content pages [2] cite no supplied-material evidence"),
            "{bad_check}"
        );

        // Repeated consecutive layouts reduce outline_score vs varied layouts.
        let varied_score = outline_score(&cand);
        let mut repeated = cand.clone();
        repeated["pages"][0]["layout_archetype"] = json!("metric-focus");
        repeated["pages"][2]["layout_archetype"] = json!("metric-focus");
        assert!(varied_score > outline_score(&repeated));

        // Too few pages fails closed with exact ValueError.
        let too_short = outline_candidate(
            r#"{"title":"Tiny","pages":[{"pageType":"cover","key_message":"Only one"}]}"#,
            "T",
            &research,
            10,
            &json!({}),
            &[],
            "general",
        )
        .unwrap_err();
        assert_eq!(too_short.error_type, "ValueError");
        assert!(
            too_short.message.contains("outline has 1 pages"),
            "{}",
            too_short.message
        );
    }

    #[test]
    fn gates_dropped_numbers_safe_name_and_quality_summary_enforce_release_contracts() {
        assert_eq!(
            gate_author(&json!({"page_files": []})),
            vec!["author produced zero pages"]
        );
        let fb_err = gate_author(&json!({
            "page_files": ["p1", "p2"],
            "total": 2,
            "authored": 1,
            "fallback_pages": [2],
            "fallback_findings": ["invalid yaml"]
        }));
        assert_eq!(fb_err.len(), 1);
        assert!(
            fb_err[0].contains("1 of 2 pages used a fallback (pages 2)"),
            "{}",
            fb_err[0]
        );

        assert!(gate_render(3, &json!({"skipped": true})).is_empty());
        let render_errs = gate_render(3, &json!({"previews": ["a"], "failed": ["b"]}));
        assert_eq!(render_errs.len(), 2);
        assert!(render_errs[0].contains("1 preview page(s) failed"));
        assert!(render_errs[1].contains("render produced 1 of 3 page previews"));

        let layout_errs = gate_layout_qa(&json!({
            "ran": true,
            "ok": false,
            "findings": [{"message": "overflow on p1"}]
        }));
        assert_eq!(layout_errs.len(), 1);
        assert!(
            layout_errs[0].contains("overflow on p1"),
            "{}",
            layout_errs[0]
        );

        let vis_errs = gate_visual_qa(&json!({
            "remaining": [{"severity": "blocker", "issue": "clipped title"}]
        }));
        assert_eq!(vis_errs.len(), 1);
        assert!(vis_errs[0].contains("clipped title"), "{}", vis_errs[0]);

        // dropped_numbers reports seed numbers removed without feedback mention.
        let seed =
            json!({"elements": [{"elementType": "text", "content": {"text": "42.5% vs 18.2%"}}]});
        let repaired =
            json!({"elements": [{"elementType": "text", "content": {"text": "42.5% only"}}]});
        assert_eq!(
            dropped_numbers(&seed, &repaired, "tighten copy"),
            vec!["18.2"]
        );
        assert!(dropped_numbers(&seed, &repaired, "remove 18.2 as out of scope").is_empty());

        assert_eq!(safe_name("  Q4: Launch / Plan?  "), "Q4_Launch_Plan_");
        assert_eq!(safe_name("   "), "deck");

        let summary = build_deck_quality_summary(
            &json!({"fallback_pages": [2]}),
            &json!({"degraded": true, "reason": "search offline"}),
            &json!({"ran": false}),
            &json!({"ran": true, "unreviewed": 1, "coherenceReviewed": false}),
        );
        assert_eq!(summary["degraded"], json!(true));
        let issues = summary["issues"].as_array().unwrap();
        assert_eq!(issues.len(), 5);
    }
}
