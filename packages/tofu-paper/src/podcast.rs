//! Pure-Rust podcast script prompts, deterministic validation gates,
//! figure-list rendering, JSON parsing, normalization, and duration estimation.
//!
//! Replaces 100% of pure-domain logic in:
//!   - `lib/paper/podcast_prompts.py`
//!   - `lib/paper/podcast_engine/_validate.py`
//!   - `lib/paper/podcast_engine/_script.py` (pure helpers)

use std::collections::{BTreeSet, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::error::{PaperError, PaperResult};

const SCRIPT_PROMPT_ZH: &str = include_str!("data/podcast_script_zh.txt");
const SCRIPT_PROMPT_EN: &str = include_str!("data/podcast_script_en.txt");
const CRITIC_PROMPT_ZH: &str = include_str!("data/podcast_critic_zh.txt");
const CRITIC_PROMPT_EN: &str = include_str!("data/podcast_critic_en.txt");

pub const MAX_FIGURE_SEGMENTS: usize = 5;
const STRUCTURAL_YEAR_LO: f64 = 1900.0;
const STRUCTURAL_YEAR_HI: f64 = 2099.0;
const MAX_SOURCE_NUMBERS: usize = 150;
const ZH_CHARS_PER_MIN: f64 = 250.0;
const EN_WORDS_PER_MIN: f64 = 155.0;

pub const SCRIPT_SECTIONS: &[&str] = &[
    "cold_open",
    "roadmap",
    "problem",
    "method",
    "experiments",
    "strengths",
    "weaknesses",
    "landscape",
    "figure_walkthrough",
    "recap",
];

pub const ZH_ABBREV_WATCHLIST: &[(&str, &str)] = &[
    ("LLM", "大语言模型"),
    ("KV cache", "键值缓存"),
    ("KV", "键值"),
    ("SFT", "监督微调"),
    ("RLHF", "人类反馈强化学习"),
    ("RL", "强化学习"),
    ("MoE", "混合专家"),
    ("API", "接口"),
    ("GPU", "显卡"),
    ("CPU", "处理器"),
    ("TPU", "张量处理器"),
    ("ASR", "语音识别"),
    ("TTS", "语音合成"),
    ("OCR", "光学字符识别"),
    ("NLP", "自然语言处理"),
    ("RAG", "检索增强生成"),
    ("CoT", "思维链"),
    ("IoU", "交并比"),
    ("FPS", "每秒帧数"),
    ("QPS", "每秒查询数"),
    ("CNN", "卷积神经网络"),
    ("RNN", "循环神经网络"),
    ("LSTM", "长短期记忆网络"),
    ("GAN", "生成对抗网络"),
    ("VAE", "变分自编码器"),
];

pub const GREEK_SPOKEN_ZH: &[(&str, &str)] = &[
    ("α", "阿尔法"),
    ("β", "贝塔"),
    ("γ", "伽马"),
    ("δ", "德尔塔"),
    ("ε", "伊普西龙"),
    ("θ", "西塔"),
    ("λ", "拉姆达"),
    ("μ", "缪"),
    ("π", "派"),
    ("σ", "西格玛"),
    ("φ", "斐"),
    ("ω", "欧米伽"),
    ("η", "伊塔"),
    ("κ", "卡帕"),
    ("ν", "纽"),
    ("ρ", "柔"),
    ("τ", "陶"),
    ("Δ", "德尔塔"),
    ("Σ", "西格玛"),
    ("Ω", "欧米伽"),
];

pub const MATH_SYMBOLS: &str = concat!(
    "αβγδεζηθικλμνξπρστυφχψω",
    "ΑΒΓΔΕΖΗΘΙΚΛΜΝΞΠΡΣΤΥΦΧΨΩ",
    "⁰¹²³⁴⁵⁶⁷⁸⁹ⁿ",
    "₀₁₂₃₄₅₆₇₈₉",
    "×÷≤≥≈≠±√∑∏∫∂∇∞",
    "∈∉⊆⊂⊄∪∩∀∃¬∧∨∅",
    "→←↔⇒⇔↑↓⊥∝∘⊗⊕",
    "⟨⟩‖⌊⌋⌈⌉′″"
);

pub fn podcast_constants() -> Value {
    let mut watchlist = serde_json::Map::new();
    for &(k, v) in ZH_ABBREV_WATCHLIST {
        watchlist.insert(k.to_owned(), Value::String(v.to_owned()));
    }
    let mut greek = serde_json::Map::new();
    for &(k, v) in GREEK_SPOKEN_ZH {
        greek.insert(k.to_owned(), Value::String(v.to_owned()));
    }
    json!({
        "PODCAST_MODES": {
            "short": [300, 240, 360],
            "full": [900, 720, 1080],
        },
        "PODCAST_SEGMENT_LIMITS": {
            "short": 24,
            "full": 64,
        },
        "SCRIPT_SECTIONS": SCRIPT_SECTIONS,
        "ZH_ABBREV_WATCHLIST": Value::Object(watchlist),
        "GREEK_SPOKEN_ZH": Value::Object(greek),
        "MODE_LENGTH_ZH": {
            "short": [1200, 1500],
            "full": [3600, 4500],
        },
        "MODE_LENGTH_EN": {
            "short": [750, 950],
            "full": [2300, 2900],
        },
        "MAX_FIGURE_SEGMENTS": MAX_FIGURE_SEGMENTS,
        "MATH_SYMBOLS": MATH_SYMBOLS.chars().map(|c| c.to_string()).collect::<Vec<_>>(),
    })
}

fn mode_bounds(mode: &str) -> (u64, u64, u64) {
    match mode {
        "full" => (900, 720, 1080),
        _ => (300, 240, 360),
    }
}

fn segment_limit(mode: &str) -> usize {
    match mode {
        "full" => 64,
        _ => 24,
    }
}

/// Single-pass Python `str.format` renderer supporting `{{`, `}}`, and `{key}`.
fn render_py_format(template: &str, vars: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len() + 256);
    let bytes = template.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                out.push('{');
                i += 2;
                continue;
            }
            if let Some(rel_close) = template[i + 1..].find('}') {
                let key = &template[i + 1..i + 1 + rel_close];
                if let Some((_, val)) = vars.iter().find(|(k, _)| *k == key) {
                    out.push_str(val);
                    i = i + 1 + rel_close + 1;
                    continue;
                }
            }
        } else if bytes[i] == b'}' && i + 1 < bytes.len() && bytes[i + 1] == b'}' {
            out.push('}');
            i += 2;
            continue;
        }
        let ch = template[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn zh_abbrev_table() -> String {
    ZH_ABBREV_WATCHLIST
        .iter()
        .map(|(tok, spoken)| format!("  - {tok} → 「{spoken}」"))
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn build_script_prompt(
    lang: &str,
    mode: &str,
    title: &str,
    figure_list: &str,
    report_text: &str,
) -> String {
    let m = if mode == "full" { "full" } else { "short" };
    let max_figs = MAX_FIGURE_SEGMENTS.to_string();
    if lang == "zh" {
        let (lo, hi) = if m == "full" {
            ("3600", "4500")
        } else {
            ("1200", "1500")
        };
        let abbrev = zh_abbrev_table();
        let t = if title.is_empty() {
            "(未命名论文)"
        } else {
            title
        };
        render_py_format(
            SCRIPT_PROMPT_ZH,
            &[
                ("len_lo", lo),
                ("len_hi", hi),
                ("abbrev_table", &abbrev),
                ("max_figs", &max_figs),
                ("title", t),
                ("figure_list", figure_list),
                ("report_text", report_text),
            ],
        )
    } else {
        let (lo, hi) = if m == "full" {
            ("2300", "2900")
        } else {
            ("750", "950")
        };
        let t = if title.is_empty() {
            "(untitled paper)"
        } else {
            title
        };
        render_py_format(
            SCRIPT_PROMPT_EN,
            &[
                ("len_lo", lo),
                ("len_hi", hi),
                ("max_figs", &max_figs),
                ("title", t),
                ("figure_list", figure_list),
                ("report_text", report_text),
            ],
        )
    }
}

pub fn build_critic_prompt(
    lang: &str,
    script_text: &str,
    figure_list: &str,
    report_text: &str,
) -> String {
    let tpl = if lang == "zh" {
        CRITIC_PROMPT_ZH
    } else {
        CRITIC_PROMPT_EN
    };
    render_py_format(
        tpl,
        &[
            ("script_text", script_text),
            ("figure_list", figure_list),
            ("report_text", report_text),
        ],
    )
}

// ── Quality gates (`lib/paper/podcast_engine/_validate.py`) ────────────────

fn latex_patterns() -> &'static [Regex] {
    static PATS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATS.get_or_init(|| {
        vec![
            Regex::new(r"(?s)\$\$[^$]+\$\$").unwrap(),
            Regex::new(r"\$[^$\n]+\$").unwrap(),
            Regex::new(r"\\[a-zA-Z]+\s*\{").unwrap(),
            Regex::new(r"\\[a-zA-Z]+\b").unwrap(),
            Regex::new(r"\^\s*\{").unwrap(),
            Regex::new(r"_\s*\{").unwrap(),
        ]
    })
}

pub fn check_latex_residue(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for pat in latex_patterns() {
        for m in pat.find_iter(text) {
            let snippet: String = m.as_str().chars().take(24).collect();
            if seen.contains(&snippet) {
                continue;
            }
            seen.insert(snippet.clone());
            found.push(format!(
                "残留 LaTeX 记号 \"{snippet}\"(口播稿禁止出现公式符号)"
            ));
            if found.len() >= 8 {
                return found;
            }
        }
    }
    found
}

pub fn check_unicode_math(text: &str) -> Vec<String> {
    let hits: BTreeSet<char> = text
        .chars()
        .filter(|&ch| MATH_SYMBOLS.contains(ch))
        .collect();
    if hits.is_empty() {
        return Vec::new();
    }
    let joined = hits
        .into_iter()
        .map(|c| c.to_string())
        .collect::<Vec<_>>()
        .join(" ");
    vec![format!(
        "原始数学符号未口播化: {joined}(希腊字母写口播名如「阿尔法」,上标/运算符写成文字如「平方」「乘以」「不超过」)"
    )]
}

pub fn check_abbreviations(text: &str, lang: &str) -> Vec<String> {
    if lang != "zh" || text.is_empty() {
        return Vec::new();
    }
    let mut sorted_tokens: Vec<(&str, &str)> = ZH_ABBREV_WATCHLIST.to_vec();
    sorted_tokens.sort_by_key(|a| std::cmp::Reverse(a.0.len()));

    let mut issues = Vec::new();
    let mut masked = text.to_owned();
    for (token, spoken) in sorted_tokens {
        let mut ranges: Vec<(usize, usize)> = Vec::new();
        let mut search_from = 0usize;
        while let Some(rel) = masked[search_from..].find(token) {
            let start = search_from + rel;
            let end = start + token.len();
            let before_ok = masked[..start]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric());
            let after_ok = masked[end..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_ascii_alphanumeric());
            if before_ok && after_ok {
                ranges.push((start, end));
            }
            search_from = start + 1;
        }
        if !ranges.is_empty() {
            issues.push(format!("缩写 \"{token}\" 未口播化(应作「{spoken}」)"));
            // Replace matched ASCII token ranges with spaces of identical byte length
            let mut bytes = masked.into_bytes();
            for (s, e) in ranges {
                for b in &mut bytes[s..e] {
                    *b = b' ';
                }
            }
            masked = String::from_utf8(bytes).unwrap();
        }
    }
    issues
}

fn re_num() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(\d+(?:,\d{3})*(?:\.\d+)?)\s*(%|百分点|个\s*百分点|倍|percent|percentage\s*points?|pp\b)?",
        )
        .unwrap()
    })
}

fn count_decimals(raw: &str) -> usize {
    raw.split_once('.').map(|(_, frac)| frac.len()).unwrap_or(0)
}

fn parse_number(raw: &str) -> Option<f64> {
    raw.replace(',', "")
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
}

pub fn extract_data_numbers(text: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for cap in re_num().captures_iter(text) {
        let raw = &cap[1];
        let suffix = cap.get(2).map(|m| m.as_str()).unwrap_or("");
        let Some(value) = parse_number(raw) else {
            continue;
        };
        let has_decimal = raw.contains('.');
        let has_suffix = !suffix.trim().is_empty();
        let is_year = (STRUCTURAL_YEAR_LO..=STRUCTURAL_YEAR_HI).contains(&value)
            && !has_decimal
            && !has_suffix;
        if is_year {
            continue;
        }
        if !has_decimal && !has_suffix && value < 11.0 {
            continue;
        }
        let m_full = cap.get(0).unwrap();
        let ctx_start = text[..m_full.start()]
            .char_indices()
            .rev()
            .nth(23)
            .map(|(i, _)| i)
            .unwrap_or(0);
        let ctx_end = text[m_full.end()..]
            .char_indices()
            .nth(12)
            .map(|(i, _)| m_full.end() + i)
            .unwrap_or(text.len());
        let ctx = text[ctx_start..ctx_end].replace('\n', " ");
        out.push(json!({
            "value": value,
            "raw": format!("{raw}{suffix}"),
            "decimals": count_decimals(raw),
            "context": ctx.trim(),
        }));
    }
    out
}

fn source_values(source_text: &str) -> Vec<f64> {
    let mut vals: Vec<f64> = Vec::new();
    let mut seen: HashSet<u64> = HashSet::new();
    for cap in re_num().captures_iter(source_text) {
        if let Some(v) = parse_number(&cap[1]) {
            let bits = if v == 0.0 {
                0.0f64.to_bits()
            } else {
                v.to_bits()
            };
            if seen.insert(bits) {
                vals.push(v);
            }
        }
    }
    vals.sort_by(|a, b| a.total_cmp(b));
    vals.truncate(MAX_SOURCE_NUMBERS);
    vals
}

fn number_traces(n: f64, decimals: usize, src: &[f64]) -> bool {
    let tol = (0.5 * 10f64.powi(-(decimals as i32))).max(1e-9);
    for &s in src {
        if (s - n).abs() <= tol {
            return true;
        }
        if (s * 100.0 - n).abs() <= tol || (s / 100.0 - n).abs() <= tol {
            return true;
        }
    }
    for (i, &a) in src.iter().enumerate() {
        for (j, &b) in src.iter().enumerate() {
            if i == j {
                continue;
            }
            if ((a - b).abs() - n).abs() <= tol {
                return true;
            }
            if b != 0.0 {
                if ((a - b).abs() / b.abs() * 100.0 - n).abs() <= tol {
                    return true;
                }
                if (a / b - n).abs() <= tol || (b / a - n).abs() <= tol {
                    return true;
                }
            }
        }
    }
    false
}

pub fn check_number_provenance(
    script_text: &str,
    source_text: &str,
    max_issues: usize,
) -> Vec<String> {
    let src = source_values(source_text);
    if src.is_empty() {
        return Vec::new();
    }
    let mut issues = Vec::new();
    let mut seen: HashSet<u64> = HashSet::new();
    for item in extract_data_numbers(script_text) {
        let n = item["value"].as_f64().unwrap_or(0.0);
        let dec = item["decimals"].as_u64().unwrap_or(0) as usize;
        let bits = if n == 0.0 {
            0.0f64.to_bits()
        } else {
            n.to_bits()
        };
        if !seen.insert(bits) {
            continue;
        }
        if !number_traces(n, dec, &src) {
            let raw = item["raw"].as_str().unwrap_or("");
            let ctx = item["context"].as_str().unwrap_or("");
            issues.push(format!(
                "数字 \"{raw}\" 在素材中找不到依据(含派生通道:差值/相对变化/倍数)——上下文:\"…{ctx}…\""
            ));
            if issues.len() >= max_issues {
                break;
            }
        }
    }
    issues
}

pub fn check_structure(
    script: &Value,
    manifest_files: &[String],
    mode_override: Option<&str>,
) -> Vec<String> {
    let Some(segs) = script.get("segments").and_then(Value::as_array) else {
        return vec!["segments 为空或不是数组".to_owned()];
    };
    if segs.is_empty() {
        return vec!["segments 为空或不是数组".to_owned()];
    }
    let mut issues = Vec::new();
    let resolved_mode = mode_override
        .filter(|s| !s.is_empty())
        .or_else(|| {
            script
                .get("mode")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("short");
    let seg_limit = segment_limit(resolved_mode);
    let dropped = script
        .get("segments_dropped")
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        .map(|n| n.max(0) as usize)
        .unwrap_or(0);
    let overflow = dropped.max(segs.len().saturating_sub(seg_limit));
    if overflow > 0 {
        issues.push(format!(
            "{resolved_mode} 档段落超过上限 {seg_limit}(超出 {overflow} 段);请合并内容后重写"
        ));
    }
    let known: HashSet<&str> = SCRIPT_SECTIONS.iter().copied().collect();
    let first = &segs[0];
    let last = &segs[segs.len() - 1];
    let first_sec = first.get("section").and_then(Value::as_str);
    let first_text = first.get("text").and_then(Value::as_str).unwrap_or("");
    if first_sec != Some("cold_open") {
        issues.push(format!(
            "第一段必须是 cold_open(实际:\"{}\")",
            first_sec.unwrap_or("None")
        ));
    } else if !first_text.chars().any(|c| c.is_ascii_digit()) {
        issues.push("cold_open 缺少具体数字钩子(30 秒内必须给出最亮的数字)".to_owned());
    }
    let last_sec = last.get("section").and_then(Value::as_str);
    let last_text = last.get("text").and_then(Value::as_str).unwrap_or("");
    if last_sec != Some("recap") {
        issues.push(format!(
            "最后一段必须是 recap(实际:\"{}\")",
            last_sec.unwrap_or("None")
        ));
    } else if last_text.trim().chars().count() < 80 {
        issues.push("recap 过短(<80 字)——三条\"带走\"各一句话".to_owned());
    }
    let body_count = if segs.len() > 2 {
        segs[1..segs.len() - 1]
            .iter()
            .filter(|s| s.get("section").and_then(Value::as_str) != Some("roadmap"))
            .count()
    } else {
        0
    };
    if body_count < 3 {
        issues.push(format!("正文段落不足(仅 {body_count} 段,至少 3 段)"));
    }
    let allowed: HashSet<&str> = manifest_files.iter().map(String::as_str).collect();
    let mut fig_refs: Vec<String> = Vec::new();
    for (i, seg) in segs.iter().enumerate() {
        let sec = seg.get("section").and_then(Value::as_str);
        if sec.is_none_or(|s| !known.contains(s)) {
            issues.push(format!(
                "第 {i} 段未知 section:\"{}\"",
                sec.unwrap_or("None")
            ));
        }
        let tlen = seg
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .chars()
            .count();
        if tlen < 40 {
            issues.push(format!(
                "第 {i} 段({})过短({tlen} 字)——每段至少 40 字",
                sec.unwrap_or("None")
            ));
        }
        if let Some(r) = seg
            .get("figure_ref")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            fig_refs.push(r.to_owned());
            if !allowed.contains(r) {
                issues.push(format!(
                    "第 {i} 段 figure_ref \"{r}\" 不在图片清单中(不许虚构图片)"
                ));
            }
        }
    }
    if fig_refs.len() > MAX_FIGURE_SEGMENTS {
        issues.push(format!(
            "讲图段落 {} 个,超过上限 {MAX_FIGURE_SEGMENTS}",
            fig_refs.len()
        ));
    }
    let unique_refs: HashSet<&str> = fig_refs.iter().map(String::as_str).collect();
    if unique_refs.len() != fig_refs.len() {
        issues.push("同一张图被讲了两次(figure_ref 重复)".to_owned());
    }
    issues
}

fn re_cjk_spoken() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\u{4e00}-\u{9fff}\u{3000}-\u{303f}\u{ff00}-\u{ffef}]").unwrap())
}

fn re_latin_word() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[A-Za-z0-9]+").unwrap())
}

pub fn estimate_seconds(text: &str) -> f64 {
    let cjk = re_cjk_spoken().find_iter(text).count() as f64;
    let latin_words = re_latin_word().find_iter(text).count() as f64;
    (cjk / ZH_CHARS_PER_MIN + latin_words / EN_WORDS_PER_MIN) * 60.0
}

pub fn check_duration(script: &Value, mode: &str, _lang: &str) -> Vec<String> {
    let (target, lo, hi) = mode_bounds(mode);
    let total: f64 = script
        .get("segments")
        .and_then(Value::as_array)
        .map(|segs| {
            segs.iter()
                .map(|s| estimate_seconds(s.get("text").and_then(Value::as_str).unwrap_or("")))
                .sum()
        })
        .unwrap_or(0.0);
    if total < lo as f64 || total > hi as f64 {
        let dir = if total > hi as f64 {
            "压缩"
        } else {
            "扩写"
        };
        vec![format!(
            "预估时长 {total:.0}s 超出 {mode} 档要求 [{lo}, {hi}]s(目标 {target}s ±20%;{dir})"
        )]
    } else {
        Vec::new()
    }
}

pub fn validate_script(
    script: &Value,
    mode: &str,
    lang: &str,
    source_text: &str,
    manifest_files: &[String],
) -> Vec<String> {
    let full_text: String = script
        .get("segments")
        .and_then(Value::as_array)
        .map(|segs| {
            segs.iter()
                .map(|s| s.get("text").and_then(Value::as_str).unwrap_or(""))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let mut issues = Vec::new();
    issues.extend(check_latex_residue(&full_text));
    issues.extend(check_unicode_math(&full_text));
    issues.extend(check_abbreviations(&full_text, lang));
    issues.extend(check_number_provenance(&full_text, source_text, 10));
    issues.extend(check_structure(script, manifest_files, Some(mode)));
    issues.extend(check_duration(script, mode, lang));
    issues
}

// ── Script assembly pure helpers (`lib/paper/podcast_engine/_script.py`) ───

pub fn render_figure_list(images: &[Value]) -> (String, Vec<String>) {
    let mut files = Vec::new();
    let mut lines = Vec::new();
    for img in images {
        let url = img.get("url").and_then(Value::as_str).unwrap_or("");
        let fname = url.rsplit_once('/').map(|(_, tail)| tail).unwrap_or(url);
        if fname.is_empty() {
            continue;
        }
        files.push(fname.to_owned());
        let caption = img
            .get("caption")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let cap_show: String = if caption.is_empty() {
            "(无 caption)".to_owned()
        } else {
            caption.chars().take(160).collect()
        };
        let page = img.get("page").filter(|v| !v.is_null());
        if let Some(p) = page {
            let p_str = match p {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            lines.push(format!("- {fname}(第 {p_str} 页): {cap_show}"));
        } else {
            lines.push(format!("- {fname}: {cap_show}"));
        }
    }
    if lines.is_empty() {
        (
            "(本文没有可用的抽取图片;剧本不得设置 figure_ref,也不得描述任何图)".to_owned(),
            Vec::new(),
        )
    } else {
        (lines.join("\n"), files)
    }
}

pub fn parse_script_json(content: &str) -> PaperResult<Value> {
    let text = content.trim();
    if text.is_empty() {
        return Err(PaperError::script_parse_error("empty reply"));
    }
    let (Some(start), Some(end)) = (text.find('{'), text.rfind('}')) else {
        return Err(PaperError::script_parse_error(
            "no JSON object found in reply",
        ));
    };
    if end < start {
        return Err(PaperError::script_parse_error(
            "no JSON object found in reply",
        ));
    }
    let slice = &text[start..=end];
    let raw: Value = serde_json::from_str(slice)
        .map_err(|e| PaperError::script_parse_error(format!("invalid JSON: {e}")))?;
    if !raw.is_object() || !raw.get("segments").is_some_and(Value::is_array) {
        return Err(PaperError::script_parse_error(
            "JSON is not a script object with a segments array",
        ));
    }
    Ok(raw)
}

pub fn normalize_script(raw: &Value, mode: &str, lang: &str) -> Value {
    let limit = segment_limit(mode);
    let mut segs_out = Vec::new();
    let mut valid_segments = 0usize;
    if let Some(segs) = raw.get("segments").and_then(Value::as_array) {
        for seg in segs {
            if !seg.is_object() {
                continue;
            }
            let text = seg.get("text").and_then(Value::as_str).unwrap_or("").trim();
            if text.is_empty() {
                continue;
            }
            valid_segments += 1;
            if segs_out.len() >= limit {
                continue;
            }
            let section_raw = seg
                .get("section")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let section = if section_raw.is_empty() {
                "method"
            } else {
                section_raw
            };
            let speaker_raw = seg
                .get("speaker")
                .and_then(Value::as_str)
                .unwrap_or("host")
                .trim();
            let speaker = if speaker_raw.is_empty() {
                "host"
            } else {
                speaker_raw
            };
            let fig_ref = seg
                .get("figure_ref")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            segs_out.push(json!({
                "id": segs_out.len(),
                "section": section,
                "speaker": speaker,
                "text": text,
                "est_seconds": 0.0,
                "figure_ref": fig_ref,
            }));
        }
    }
    let title = raw
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    json!({
        "title": title,
        "lang": lang,
        "mode": mode,
        "segments": segs_out,
        "segments_dropped": valid_segments.saturating_sub(limit),
    })
}

pub fn stamp_estimates(script: &mut Value) {
    if let Some(segs) = script.get_mut("segments").and_then(Value::as_array_mut) {
        for seg in segs {
            if let Some(obj) = seg.as_object_mut() {
                let text = obj.get("text").and_then(Value::as_str).unwrap_or("");
                let est = (estimate_seconds(text) * 10.0).round() / 10.0;
                obj.insert("est_seconds".to_owned(), json!(est));
            }
        }
    }
}

pub fn script_plain_text(script: &Value) -> String {
    script
        .get("segments")
        .and_then(Value::as_array)
        .map(|segs| {
            segs.iter()
                .map(|s| s.get("text").and_then(Value::as_str).unwrap_or(""))
                .collect::<Vec<_>>()
                .join("\n\n")
        })
        .unwrap_or_default()
}
