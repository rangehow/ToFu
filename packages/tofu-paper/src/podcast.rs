//! Pure-Rust podcast script prompts, deterministic validation gates,
//! figure-list rendering, JSON parsing, normalization, and duration estimation.
//!
//! Replaces 100% of pure-domain logic in:
//!   - `packages/tofu-paper/src`
//!   - `packages/tofu-paper/src`
//!   - `packages/tofu-paper/src` (pure helpers)

use std::collections::{BTreeSet, HashSet};
use std::sync::OnceLock;

use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::error::{PaperError, PaperResult};

const PY_QUOTE_SAFE_EMPTY: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

pub const PAUSE_SAME_SEGMENT_MS: i64 = 150;
pub const PAUSE_SAME_SECTION_MS: i64 = 300;
pub const PAUSE_SECTION_BREAK_MS: i64 = 800;
pub const MAX_SYNTHESIS_CHUNKS: usize = 160;
pub const MAX_AUDIO_PART_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_AUDIO_INPUT_BYTES: usize = 192 * 1024 * 1024;
pub const PODCAST_PHASES: &[&str] = &["source", "script", "audio"];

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
        let Some(ch) = template[i..].chars().next() else {
            break;
        };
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

// ── Quality gates (`packages/tofu-paper/src`) ────────────────

fn latex_patterns() -> &'static [Regex] {
    static PATS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATS.get_or_init(|| {
        vec![
            Regex::new(r"(?s)\$\$[^$]+\$\$").expect("static regex"),
            Regex::new(r"\$[^$\n]+\$").expect("static regex"),
            Regex::new(r"\\[a-zA-Z]+\s*\{").expect("static regex"),
            Regex::new(r"\\[a-zA-Z]+\b").expect("static regex"),
            Regex::new(r"\^\s*\{").expect("static regex"),
            Regex::new(r"_\s*\{").expect("static regex"),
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
            masked = String::from_utf8(bytes)
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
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
        .expect("static regex")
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
        let m_full = cap.get_match();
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
    RE.get_or_init(|| {
        Regex::new(r"[\u{4e00}-\u{9fff}\u{3000}-\u{303f}\u{ff00}-\u{ffef}]").expect("static regex")
    })
}

fn re_latin_word() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[A-Za-z0-9]+").expect("static regex"))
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

// ── Script assembly pure helpers (`packages/tofu-paper/src`) ───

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

// ── Podcast audio planning, stitching, critic, revision, worker payloads ──

fn is_podcast_sentence_end(c: char) -> bool {
    matches!(c, '。' | '！' | '？' | '；' | '!' | '?' | ';' | '.')
}

/// Split `text` into <= `max_chars` chunks on sentence boundaries, matching
/// `packages/tofu-paper/src`.
pub fn podcast_chunk_text(text: &str, max_chars: usize) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let cap = max_chars.max(1);
    if trimmed.chars().count() <= cap {
        return vec![trimmed.to_string()];
    }

    // Equivalent to `[s for s in re.compile(r'(?<=[。！？；!?;.])\s*').split(text) if s.strip()]`
    let mut sentences: Vec<String> = Vec::new();
    let mut seg = String::new();
    let mut chars = trimmed.chars().peekable();
    while let Some(c) = chars.next() {
        seg.push(c);
        if is_podcast_sentence_end(c) {
            if !seg.trim().is_empty() {
                sentences.push(std::mem::take(&mut seg));
            } else {
                seg.clear();
            }
            while chars.peek().is_some_and(|nx| nx.is_whitespace()) {
                chars.next();
            }
        }
    }
    if !seg.trim().is_empty() {
        sentences.push(seg);
    }

    let mut chunks: Vec<String> = Vec::new();
    let mut cur = String::new();
    for s in sentences {
        let cur_len = cur.chars().count();
        let s_len = s.chars().count();
        if !cur.is_empty() && cur_len + s_len + 1 > cap {
            chunks.push(cur);
            cur = s;
        } else if !cur.is_empty() {
            cur = format!("{cur} {s}").trim().to_string();
        } else {
            cur = s;
        }
        while cur.chars().count() > cap {
            let head: String = cur.chars().take(cap).collect();
            let tail: String = cur.chars().skip(cap).collect();
            chunks.push(head);
            cur = tail.trim().to_string();
        }
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }
    chunks
}

fn parse_py_int_worker(val: &Value) -> PaperResult<i64> {
    match val {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i)
            } else if let Some(u) = n.as_u64() {
                Ok(i64::try_from(u).unwrap_or(i64::MAX))
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    Ok(f.trunc() as i64)
                } else {
                    Err(PaperError::value_error(
                        "max_workers must be a positive integer",
                    ))
                }
            } else {
                Err(PaperError::value_error(
                    "max_workers must be a positive integer",
                ))
            }
        }
        Value::Bool(b) => Ok(if *b { 1 } else { 0 }),
        Value::String(s) => s
            .trim()
            .parse::<i64>()
            .map_err(|_| PaperError::value_error("max_workers must be a positive integer")),
        _ => Err(PaperError::value_error(
            "max_workers must be a positive integer",
        )),
    }
}

/// Validate a script and build its bounded segment/chunk synthesis plan.
pub fn plan_podcast_audio_synthesis(
    script: &Value,
    max_chars: usize,
    max_workers: Option<&Value>,
    default_workers: Option<usize>,
) -> PaperResult<Value> {
    let segments = script
        .get("segments")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if segments.is_empty() {
        return Ok(json!({
            "ok": false,
            "status": 400,
            "detail": "script has no segments to synthesize",
        }));
    }
    let mode = match script.get("mode").and_then(Value::as_str) {
        Some("full") => "full",
        _ => "short",
    };
    let seg_limit = segment_limit(mode);
    if segments.len() > seg_limit {
        return Ok(json!({
            "ok": false,
            "status": 400,
            "detail": format!(
                "{mode} podcast has {} segments; limit is {seg_limit}",
                segments.len()
            ),
        }));
    }
    let estimated_seconds: f64 = segments
        .iter()
        .map(|seg| estimate_seconds(seg.get("text").and_then(Value::as_str).unwrap_or("")))
        .sum();
    let duration_limit = (mode_bounds(mode).2 as f64) * 1.25;
    if estimated_seconds > duration_limit {
        return Ok(json!({
            "ok": false,
            "status": 400,
            "detail": format!(
                "{mode} podcast estimates {estimated_seconds:.0}s; synthesis ceiling is {duration_limit:.0}s"
            ),
        }));
    }

    let mut segment_plans: Vec<Value> = Vec::with_capacity(segments.len());
    let mut chunk_count = 0usize;
    for seg in segments {
        let section = seg.get("section").and_then(Value::as_str).unwrap_or("");
        let text = seg.get("text").and_then(Value::as_str).unwrap_or("");
        let chunks = podcast_chunk_text(text, max_chars);
        chunk_count += chunks.len();
        segment_plans.push(json!({
            "section": section,
            "chunks": chunks,
        }));
    }
    if chunk_count > MAX_SYNTHESIS_CHUNKS {
        return Ok(json!({
            "ok": false,
            "status": 400,
            "detail": format!(
                "podcast requires {chunk_count} synthesis chunks; limit is {MAX_SYNTHESIS_CHUNKS}"
            ),
        }));
    }

    let idle_reuse_hint = match max_workers {
        Some(v) if !v.is_null() => parse_py_int_worker(v)?.clamp(1, 8) as usize,
        _ => default_workers.unwrap_or(1).clamp(1, 8),
    };

    Ok(json!({
        "ok": true,
        "mode": mode,
        "segment_plans": segment_plans,
        "chunk_count": chunk_count,
        "estimated_seconds": estimated_seconds,
        "duration_limit": duration_limit,
        "max_workers": idle_reuse_hint,
    }))
}

/// Compute pauses, container summary, size guard, and measured PCM timeline
/// from synthesized per-segment audio part metadata.
pub fn plan_podcast_audio_stitch(
    segment_results: &[Value],
    segments: &[Value],
    exact_wav_duration: Option<f64>,
) -> Value {
    let mut retained_audio_bytes: usize = 0;
    let mut pauses: Vec<i64> = Vec::new();
    let mut containers: BTreeSet<String> = BTreeSet::new();
    let mut tts_model = String::new();
    let mut prev_section: Option<String> = None;
    let mut segment_parts: Vec<[usize; 2]> = Vec::with_capacity(segment_results.len());
    let mut part_wav_params: Vec<Option<[u64; 4]>> = Vec::new();
    let mut part_count = 0usize;

    for seg_res in segment_results {
        let first_part = part_count;
        let section = seg_res
            .get("section")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let rows = seg_res
            .get("parts")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        for (chunk_index, row) in rows.iter().enumerate() {
            let blen = row.get("bytes_len").and_then(Value::as_u64).unwrap_or(0) as usize;
            retained_audio_bytes = retained_audio_bytes.saturating_add(blen);
            let model = row.get("model").and_then(Value::as_str).unwrap_or("");
            if tts_model.is_empty() && !model.is_empty() {
                tts_model = model.to_string();
            }
            let container = row
                .get("container")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            containers.insert(container.to_string());
            if part_count == 0 {
                pauses.push(0);
            } else if chunk_index > 0 {
                pauses.push(PAUSE_SAME_SEGMENT_MS);
            } else if prev_section.as_deref() == Some(section.as_str()) {
                pauses.push(PAUSE_SAME_SECTION_MS);
            } else {
                pauses.push(PAUSE_SECTION_BREAK_MS);
            }
            let wp = row
                .get("wav_params")
                .and_then(Value::as_array)
                .filter(|a| a.len() == 4)
                .and_then(|a| {
                    Some([
                        a[0].as_u64()?,
                        a[1].as_u64()?,
                        a[2].as_u64()?,
                        a[3].as_u64()?,
                    ])
                });
            part_wav_params.push(wp);
            part_count += 1;
        }
        prev_section = Some(section);
        segment_parts.push([first_part, part_count]);
    }

    if retained_audio_bytes > MAX_AUDIO_INPUT_BYTES {
        return json!({
            "ok": false,
            "status": 502,
            "detail": format!(
                "TTS parts retain {retained_audio_bytes} bytes; assembly limit is {MAX_AUDIO_INPUT_BYTES}"
            ),
        });
    }

    let containers_vec: Vec<String> = containers.into_iter().collect();
    let mut timeline = Value::Null;
    if containers_vec.len() == 1
        && containers_vec[0] == "wav"
        && !part_wav_params.is_empty()
        && part_wav_params.iter().all(Option::is_some)
        && segment_parts.iter().all(|[first, last]| first < last)
    {
        let params_list: Vec<[u64; 4]> = part_wav_params.into_iter().flatten().collect();
        let first_shape = [params_list[0][0], params_list[0][1], params_list[0][2]];
        if first_shape[2] > 0
            && params_list
                .iter()
                .all(|p| [p[0], p[1], p[2]] == first_shape)
        {
            let rate = first_shape[2] as f64;
            let mut frames: u64 = 0;
            let mut starts: Vec<f64> = Vec::with_capacity(params_list.len());
            let mut ends: Vec<f64> = Vec::with_capacity(params_list.len());
            for (index, params) in params_list.iter().enumerate() {
                if index > 0 {
                    let silence = ((rate * (pauses[index] as f64)) / 1000.0).trunc() as u64;
                    frames = frames.saturating_add(silence);
                }
                starts.push((frames as f64) / rate);
                frames = frames.saturating_add(params[3]);
                ends.push((frames as f64) / rate);
            }
            let dur = exact_wav_duration.unwrap_or((frames as f64) / rate);
            let tl_segments: Vec<Value> = segment_parts
                .iter()
                .enumerate()
                .map(|(idx, &[first, last])| {
                    json!({
                        "index": idx,
                        "startSec": starts[first],
                        "endSec": ends[last - 1],
                    })
                })
                .collect();
            timeline = json!({
                "format": "paper.podcast.timeline.v1",
                "basis": "measured_pcm",
                "durationSec": dur,
                "segments": tl_segments,
            });
        }
    }

    let fallback_est: f64 = segments
        .iter()
        .map(|s| s.get("est_seconds").and_then(Value::as_f64).unwrap_or(0.0))
        .sum();
    let joined_container = if containers_vec.is_empty() {
        "unknown".to_string()
    } else {
        containers_vec.join("+")
    };

    json!({
        "ok": true,
        "retained_audio_bytes": retained_audio_bytes,
        "pauses": pauses,
        "containers": containers_vec,
        "tts_model": tts_model,
        "segment_parts": segment_parts,
        "timelineV1": timeline,
        "fallback_est_seconds": fallback_est,
        "joined_container": joined_container,
    })
}

/// Extract critic issue strings from an LLM critic reply (mirrors `_script:_critic_review`).
pub fn parse_podcast_critic_verdict(content: &str) -> Vec<String> {
    let trimmed = content.trim();
    let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}')) else {
        return Vec::new();
    };
    if end < start {
        return Vec::new();
    }
    let Ok(payload) = serde_json::from_str::<Value>(&trimmed[start..=end]) else {
        return Vec::new();
    };
    let Some(issues) = payload.get("issues").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in issues {
        let s = match item {
            Value::String(st) => st.clone(),
            Value::Null => "None".to_string(),
            Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
            other => other.to_string(),
        };
        if s.trim().is_empty() {
            continue;
        }
        out.push(s.chars().take(200).collect());
        if out.len() >= 10 {
            break;
        }
    }
    out
}

/// Character target instructed to the script generator (en word target * 6).
pub fn podcast_script_char_target(lang: &str, mode: &str) -> usize {
    let m = if mode == "full" { "full" } else { "short" };
    if lang == "zh" {
        if m == "full" {
            4500
        } else {
            1500
        }
    } else {
        let words = if m == "full" { 2900 } else { 950 };
        words * 6
    }
}

/// Build the revision follow-up message list for `json_repair`, `gate_feedback`,
/// or `critic_feedback` rounds (mirrors `_script` lines 329–388).
pub fn build_podcast_revision_messages(
    base_messages: &[Value],
    reason: &str,
    lang: &str,
    script: Option<&Value>,
    issues: &[String],
) -> PaperResult<Vec<Value>> {
    let mut msgs = base_messages.to_vec();
    let zh = lang == "zh";
    match reason {
        "json_repair" => {
            msgs.push(json!({"role": "assistant", "content": "(上一条回复不是合法 JSON)"}));
            let prompt = if zh {
                "上一条回复不是合法的剧本 JSON。只重新输出 JSON 对象本身,不要任何解释、不要代码围栏。"
            } else {
                "The previous reply was not valid script JSON. Re-output ONLY the JSON object — no commentary, no fences."
            };
            msgs.push(json!({"role": "user", "content": prompt}));
        }
        "gate_feedback" => {
            let script_json = serde_json::to_string(script.unwrap_or(&json!({})))
                .unwrap_or_else(|_| "{}".to_string());
            let issue_list = issues
                .iter()
                .map(|i| format!("- {i}"))
                .collect::<Vec<_>>()
                .join("\n");
            let prompt = if zh {
                format!(
                    "上一版剧本未通过质检,请按以下清单逐条修订后重新输出完整 JSON(只输出 JSON):\n{issue_list}"
                )
            } else {
                format!(
                    "The previous script failed QA. Fix every issue below and re-output the COMPLETE JSON (JSON only):\n{issue_list}"
                )
            };
            msgs.push(json!({"role": "assistant", "content": script_json}));
            msgs.push(json!({"role": "user", "content": prompt}));
        }
        "critic_feedback" => {
            let script_json = serde_json::to_string(script.unwrap_or(&json!({})))
                .unwrap_or_else(|_| "{}".to_string());
            let issue_list = issues
                .iter()
                .map(|i| format!("- {i}"))
                .collect::<Vec<_>>()
                .join("\n");
            let prompt = if zh {
                format!(
                    "审听编辑提出以下意见,请逐条落实后重新输出完整 JSON(只输出 JSON;修订后仍须通过之前的全部质检):\n{issue_list}"
                )
            } else {
                format!(
                    "The review editor raised the points below. Apply every one and re-output the COMPLETE JSON (JSON only; the revision must still pass all QA gates):\n{issue_list}"
                )
            };
            msgs.push(json!({"role": "assistant", "content": script_json}));
            msgs.push(json!({"role": "user", "content": prompt}));
        }
        other => {
            return Err(PaperError::value_error(format!(
                "unknown podcast revision reason: {other}"
            )));
        }
    }
    Ok(msgs)
}

/// Safe filesystem voice slug (mirrors `worker:_voice_slug`).
pub fn podcast_voice_slug(voice: &str) -> String {
    let slug: String = voice
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    if slug.is_empty() {
        "v".to_string()
    } else {
        slug
    }
}

/// Client-facing v4 podcast audio URL (mirrors `worker:podcast_audio_url`).
pub fn podcast_audio_url(paper_hash: &str, mode: &str, lang: &str, voice: &str) -> String {
    let raw_voice = if voice.is_empty() { "-" } else { voice };
    let quoted = utf8_percent_encode(raw_voice, PY_QUOTE_SAFE_EMPTY).to_string();
    format!("/api/v4/paper/podcast/audio/{paper_hash}/{mode}/{lang}/{quoted}")
}

/// Build the `phase_started` stepper event (mirrors `worker:_phase_started`).
pub fn podcast_phase_event(phase: &str, started_at: f64) -> PaperResult<Value> {
    let Some(idx) = PODCAST_PHASES.iter().position(|&p| p == phase) else {
        return Err(PaperError::value_error(format!(
            "'{phase}' is not in podcast phases"
        )));
    };
    Ok(json!({
        "type": "phase_started",
        "phase": phase,
        "phase_index": idx + 1,
        "phase_total": PODCAST_PHASES.len(),
        "phases": PODCAST_PHASES,
        "started_at": started_at,
    }))
}

/// Assemble terminal payloads, persist metadata, and filename/URL for podcast
/// worker completion, script-only fallback, abort persistence, and TTS errors.
pub fn build_podcast_terminal_payloads(
    kind: &str,
    paper_hash: &str,
    mode: &str,
    lang: &str,
    voice: &str,
    script: &Value,
    script_meta: &Value,
    audio: Option<&Value>,
    error_status: Option<i64>,
    error_detail: Option<&str>,
) -> PaperResult<Value> {
    let base_meta = script_meta.as_object().cloned().unwrap_or_default();
    match kind {
        "script_only" => {
            let mut meta = base_meta;
            meta.insert("degrade_reason".into(), json!("no_tts_slot"));
            let meta_val = Value::Object(meta);
            Ok(json!({
                "status": "script_only",
                "meta": meta_val,
                "result": {
                    "script": script,
                    "meta": meta_val,
                    "scriptOnly": true,
                    "audioUrl": "",
                    "durationSec": 0,
                },
                "terminal_event_fields": {
                    "type": "done",
                    "script": script,
                    "meta": meta_val,
                    "scriptOnly": true,
                    "reason": "no_tts_slot",
                    "audioUrl": "",
                    "durationSec": 0,
                },
            }))
        }
        "done" => {
            let audio_obj = audio.and_then(Value::as_object);
            let ext = audio_obj
                .and_then(|o| o.get("ext"))
                .and_then(Value::as_str)
                .unwrap_or("mp3");
            let duration_sec = audio_obj
                .and_then(|o| o.get("duration_sec"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let duration_estimated = audio_obj
                .and_then(|o| o.get("duration_estimated"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let container = audio_obj
                .and_then(|o| o.get("container"))
                .and_then(Value::as_str)
                .unwrap_or(ext);
            let mut meta = base_meta;
            meta.insert("duration_estimated".into(), json!(duration_estimated));
            meta.insert("container".into(), json!(container));
            if let Some(tl) = audio_obj.and_then(|o| o.get("timelineV1")) {
                if !tl.is_null() && !matches!(tl, Value::Object(m) if m.is_empty()) {
                    meta.insert("timelineV1".into(), tl.clone());
                }
            }
            let meta_val = Value::Object(meta);
            let audio_url = podcast_audio_url(paper_hash, mode, lang, voice);
            let fname = format!("{mode}_{lang}_{}.{ext}", podcast_voice_slug(voice));
            Ok(json!({
                "status": "done",
                "filename": fname,
                "audio_url": audio_url,
                "meta": meta_val,
                "audio_ready_event": {
                    "type": "audio_ready",
                    "url": audio_url,
                    "durationSec": duration_sec,
                    "ext": ext,
                },
                "result": {
                    "script": script,
                    "meta": meta_val,
                    "scriptOnly": false,
                    "audioUrl": audio_url,
                    "durationSec": duration_sec,
                },
                "terminal_event_fields": {
                    "type": "done",
                    "script": script,
                    "meta": meta_val,
                    "scriptOnly": false,
                    "audioUrl": audio_url,
                    "durationSec": duration_sec,
                },
            }))
        }
        "aborted_persist" => {
            let has_script = match script {
                Value::Object(m) => !m.is_empty(),
                _ => false,
            };
            if has_script {
                let mut meta = base_meta;
                meta.insert("degrade_reason".into(), json!("aborted_before_audio"));
                Ok(json!({
                    "status": "script_only",
                    "script": script,
                    "meta": Value::Object(meta),
                }))
            } else {
                Ok(json!({
                    "status": "aborted",
                    "script": {},
                    "meta": Value::Object(Map::new()),
                }))
            }
        }
        "tts_error" => {
            let reason = if error_status == Some(503) {
                "tts_unavailable"
            } else {
                "tts_failed"
            };
            Ok(json!({
                "error_detail": error_detail.unwrap_or(""),
                "error_reason": reason,
                "terminal_event_fields": {"reason": reason},
            }))
        }
        other => Err(PaperError::value_error(format!(
            "unknown podcast terminal payload kind: {other}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_text_splits_on_sentences_and_hard_wraps() {
        let chunks = podcast_chunk_text("第一句。第二句！第三句。", 9);
        assert_eq!(chunks, vec!["第一句。 第二句！", "第三句。"]);
        let long = podcast_chunk_text("abcdefghij", 4);
        assert_eq!(long, vec!["abcd", "efgh", "ij"]);
    }

    #[test]
    fn stitch_plan_builds_pcm_timeline() {
        let seg_res = vec![
            json!({
                "section": "cold_open",
                "parts": [
                    {"bytes_len": 100, "model": "tts-1", "container": "wav", "wav_params": [1, 2, 1000, 500]},
                    {"bytes_len": 100, "model": "tts-1", "container": "wav", "wav_params": [1, 2, 1000, 500]},
                ]
            }),
            json!({
                "section": "method",
                "parts": [
                    {"bytes_len": 200, "model": "tts-1", "container": "wav", "wav_params": [1, 2, 1000, 1000]},
                ]
            }),
        ];
        let plan = plan_podcast_audio_stitch(&seg_res, &[], Some(2.95));
        assert_eq!(plan["ok"], true);
        assert_eq!(plan["pauses"], json!([0, 150, 800]));
        let tl = &plan["timelineV1"];
        assert_eq!(tl["format"], "paper.podcast.timeline.v1");
        assert_eq!(tl["segments"][0]["startSec"], 0.0);
        assert_eq!(tl["segments"][0]["endSec"], 1.15);
        assert_eq!(tl["segments"][1]["startSec"], 1.95);
        assert_eq!(tl["segments"][1]["endSec"], 2.95);
    }

    #[test]
    fn voice_slug_and_audio_url_match_python() {
        assert_eq!(podcast_voice_slug("nova/1:2"), "nova_1_2");
        assert_eq!(podcast_voice_slug(""), "v");
        assert_eq!(
            podcast_audio_url("abc", "short", "zh", "a/b"),
            "/api/v4/paper/podcast/audio/abc/short/zh/a%2Fb"
        );
        assert_eq!(
            podcast_audio_url("abc", "short", "zh", ""),
            "/api/v4/paper/podcast/audio/abc/short/zh/-"
        );
    }

    #[test]
    fn critic_verdict_and_phase_event_work() {
        let issues = parse_podcast_critic_verdict(
            "```json\n{\"issues\": [\"bad number\", \"  \", \"too vague\"]}\n```",
        );
        assert_eq!(issues, vec!["bad number", "too vague"]);
        let ev = podcast_phase_event("script", 123.5).unwrap();
        assert_eq!(ev["phase_index"], 2);
        assert_eq!(ev["phase_total"], 3);

        let bad_phase = podcast_phase_event("unknown_phase", 1.0).unwrap_err();
        assert_eq!(bad_phase.error_type, "ValueError");
        assert!(bad_phase.message.contains("unknown_phase"));
    }

    #[test]
    fn podcast_terminal_payloads_cover_done_script_only_abort_and_tts_errors() {
        let script = json!({"segments": [{"section": "intro", "text": "Hi"}]});
        let meta = json!({"model": "m1"});

        let done = build_podcast_terminal_payloads(
            "done",
            "hash1",
            "deep",
            "en",
            "alloy",
            &script,
            &meta,
            Some(&json!({"ext": "wav", "duration_sec": 42.5, "container": "wav", "timelineV1": {"format": "v1"}})),
            None,
            None,
        )
        .unwrap();
        assert_eq!(done["status"], "done");
        assert_eq!(done["filename"], "deep_en_alloy.wav");
        assert_eq!(done["result"]["scriptOnly"], false);
        assert_eq!(done["result"]["durationSec"], 42.5);
        assert_eq!(done["meta"]["timelineV1"]["format"], "v1");

        let degraded = build_podcast_terminal_payloads(
            "script_only",
            "hash1",
            "deep",
            "en",
            "alloy",
            &script,
            &meta,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(degraded["status"], "script_only");
        assert_eq!(degraded["meta"]["degrade_reason"], "no_tts_slot");
        assert_eq!(degraded["terminal_event_fields"]["reason"], "no_tts_slot");

        let aborted_with_script = build_podcast_terminal_payloads(
            "aborted_persist",
            "hash1",
            "deep",
            "en",
            "alloy",
            &script,
            &meta,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(aborted_with_script["status"], "script_only");
        assert_eq!(
            aborted_with_script["meta"]["degrade_reason"],
            "aborted_before_audio"
        );

        let aborted_empty = build_podcast_terminal_payloads(
            "aborted_persist",
            "hash1",
            "deep",
            "en",
            "alloy",
            &json!({}),
            &meta,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(aborted_empty["status"], "aborted");

        let tts_503 = build_podcast_terminal_payloads(
            "tts_error",
            "h",
            "m",
            "en",
            "v",
            &script,
            &meta,
            None,
            Some(503),
            Some("overloaded"),
        )
        .unwrap();
        assert_eq!(tts_503["error_reason"], "tts_unavailable");
        let tts_500 = build_podcast_terminal_payloads(
            "tts_error",
            "h",
            "m",
            "en",
            "v",
            &script,
            &meta,
            None,
            Some(500),
            Some("boom"),
        )
        .unwrap();
        assert_eq!(tts_500["error_reason"], "tts_failed");

        let unknown = build_podcast_terminal_payloads(
            "bogus", "h", "m", "en", "v", &script, &meta, None, None, None,
        )
        .unwrap_err();
        assert_eq!(unknown.error_type, "ValueError");
        assert_eq!(
            unknown.message,
            "unknown podcast terminal payload kind: bogus"
        );
    }
}
