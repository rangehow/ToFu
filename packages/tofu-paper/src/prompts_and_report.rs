//! Pure-Rust paper-report prompts, Markdown normalization, required-section
//! repair, figure/table image injection, title recovery, length-continuation
//! seam joining, report metadata totals, and artifact cache keys.
//!
//! Replaces 100% of pure-domain logic in:
//!   - `packages/tofu-paper/src`
//!   - `packages/tofu-paper/src`
//!   - `packages/tofu-paper/src`
//!   - `packages/tofu-paper/src`
//!   - `packages/tofu-paper/src`
//!   - `packages/tofu-paper/src`
//!   - `packages/tofu-paper/src`
//!   - `packages/tofu-paper/src`

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;

use chrono::Utc;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use unicode_general_category::{get_general_category, GeneralCategory};

use crate::error::{PaperError, PaperResult};

pub const REPORT_PROMPT_EN: &str = include_str!("data/report_prompt_en.txt");
pub const REPORT_PROMPT_ZH: &str = include_str!("data/report_prompt_zh.txt");

// ── Prompts & date anchor (`packages/tofu-paper/src`) ──────────────────────────

pub fn date_anchor_clause(ui_lang: &str, utc_date_override: Option<&str>) -> String {
    let today = match utc_date_override {
        Some(d) if !d.is_empty() => d.to_owned(),
        _ => Utc::now().format("%Y-%m-%d").to_string(),
    };
    if ui_lang == "zh" {
        format!(
            "今天的日期是 {today}（UTC）。\n\
             注意：论文正文里印的发表/上线日期是**过去**的时间点，绝不是\
             “现在”。你此刻是在该发表日期**之后**（往往已数月）撰写这篇报告——\
             在这段间隔里很可能已经出现了引用、扩展或质疑本文的后续工作。\
             因此**禁止**写“截至写作时尚无可检索的后续论文”这类话；请以今天为基准，\
             用 web_search 实际去检索自论文发表以来出现的后续工作。\n\n"
        )
    } else {
        format!(
            "Today's date is {today} (UTC).\n\
             Note: any publication / release date printed in the paper text is a \
             PAST point in time, NOT 'now'. You are writing this report AFTER that \
             date (often by months), and follow-up work that cites, extends, or \
             critiques this paper has very likely appeared in the interval. Do NOT \
             write anything like 'no follow-up papers are searchable at the time of \
             writing' — anchor on today's date and actually use web_search to find \
             post-publication follow-ups.\n\n"
        )
    }
}

pub fn length_continuation_prompt(ui_lang: &str) -> &'static str {
    if ui_lang == "zh" {
        "你上一条回复因达到输出长度上限而被截断。请从被截断的**确切位置**继续写，\
         只输出剩余内容，紧接着最后一个字符开始：不要重复任何已写内容，不要任何开场白、\
         确认或总结，不要重新开始当前章节。若截断发生在句子、单词、表格行、代码块或公式中间，\
         直接无缝续写；之后按原要求写完剩余的全部内容。"
    } else {
        "Your previous response was cut off by the output length limit. Continue \
         EXACTLY where it stopped: output only the remaining text, starting with \
         the very next character. Do not repeat anything already written, and add \
         no preamble, acknowledgement or summary; do not restart the current \
         section. If the cut fell mid-sentence, mid-word, mid-table-row, or inside \
         a code or math block, continue it seamlessly, then complete everything \
         that remains as originally instructed."
    }
}

// ── Report Markdown normalization (`packages/tofu-paper/src`) ─

fn re_fence() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*(`{3,}|~{3,})(.*)$").expect("static regex"))
}

fn is_thematic_break(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut lead_spaces = 0;
    while i < bytes.len() && bytes[i] == b' ' && lead_spaces < 3 {
        i += 1;
        lead_spaces += 1;
    }
    if i >= bytes.len() {
        return false;
    }
    let marker = bytes[i];
    if !matches!(marker, b'-' | b'*' | b'_') {
        return false;
    }
    let mut count = 0;
    for &b in &bytes[i..] {
        if b == marker {
            count += 1;
        } else if b != b' ' {
            return false;
        }
    }
    count >= 3
}

fn re_structural_line() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*(?:#|\||>|[-*+]\s|\d+[.)]\s|!\[|<|\$\$)").expect("static regex")
    })
}

fn re_leading_decoration() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[^\w\u{4e00}-\u{9fff}]+").expect("static regex"))
}

fn closing_remark_res() -> &'static [Regex] {
    static RES: OnceLock<Vec<Regex>> = OnceLock::new();
    RES.get_or_init(|| {
        vec![
            Regex::new(r"(?i)^(?:please )?let me know\b").expect("static regex"),
            Regex::new(r"(?i)^i hope (?:this|that|it|the above)\b.*\b(?:help|useful)")
                .expect("static regex"),
            Regex::new(r"(?i)^hope (?:this|that|it) helps").expect("static regex"),
            Regex::new(r"(?i)^feel free to (?:ask|reach|let|contact)").expect("static regex"),
            Regex::new(
                r"(?i)^if you (?:have|need) any (?:further |other |more |additional )?(?:questions|clarification|help)",
            )
            .expect("static regex"),
            Regex::new(r"(?i)^if you(?:'d| would) like (?:me )?to\b").expect("static regex"),
            Regex::new(r"(?i)^is there anything else").expect("static regex"),
            Regex::new(r"^希望[^。！!\n]*帮助").expect("static regex"),
            Regex::new(r"^(?:如|若)果?(?:你|您)?还?(?:有|对)[^。\n]*(?:问题|疑问)")
                .expect("static regex"),
            Regex::new(r"^(?:如|若)果?(?:你|您)?(?:需要|想|希望)[^。\n]*(?:告诉我|随时|欢迎)")
                .expect("static regex"),
            Regex::new(r"^欢迎(?:随时|继续|进一步)?(?:提问|交流|讨论|告诉我)")
                .expect("static regex"),
        ]
    })
}

fn latex_math_commands() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| {
        "\
alpha beta gamma delta epsilon varepsilon zeta eta theta vartheta iota kappa \
lambda mu nu xi pi varpi rho varrho sigma varsigma tau upsilon phi varphi chi \
psi omega Gamma Delta Theta Lambda Xi Pi Sigma Upsilon Phi Psi Omega \
frac dfrac tfrac binom sqrt text textbf textit textrm mathrm mathbf mathit \
mathcal mathbb mathsf mathtt mathfrak boldsymbol bm operatorname \
hat widehat tilde widetilde bar overline underline vec dot ddot \
sum prod int oint lim max min argmax argmin arg exp log ln sin cos tanh det \
cdot cdots ldots dots times div pm mp leq geq le ge neq ne approx sim simeq \
equiv propto in notin subset subseteq supset supseteq cup cap setminus \
infty partial nabla forall exists emptyset ell hbar prime \
left right big Big bigl bigr Bigl Bigr top intercal mid vert Vert lVert rVert \
langle rangle lfloor rfloor lceil rceil \
to mapsto gets rightarrow leftarrow Rightarrow Leftarrow leftrightarrow \
odot oplus otimes circ star ast quad qquad underbrace overbrace"
            .split_whitespace()
            .collect()
    })
}

fn re_latex_command() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\([A-Za-z]+)").expect("static regex"))
}

fn re_math_script() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[_^]\{").expect("static regex"))
}

fn re_code_signal() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"[$|"';#@`\n]|::|->|=>|==|!=|&&|\\\\|://|\[\^|\(\?|~/|\w:\\|\w\.[A-Za-z_]"#)
            .expect("static regex")
    })
}

fn re_backtick_run() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"`+").expect("static regex"))
}

fn fence_map(lines: &[String]) -> (Vec<bool>, Option<usize>) {
    let mut flags = Vec::with_capacity(lines.len());
    let mut open_char = '\0';
    let mut open_len = 0usize;
    let mut open_idx: Option<usize> = None;

    for (i, line) in lines.iter().enumerate() {
        let cap = re_fence().captures(line);
        if open_idx.is_none() {
            if let Some(c) = cap {
                let marker = &c[1];
                let info = &c[2];
                if let Some(ch) = marker.chars().next() {
                    if !(ch == '`' && info.contains('`')) {
                        open_char = ch;
                        open_len = marker.len();
                        open_idx = Some(i);
                        flags.push(true);
                        continue;
                    }
                }
            }
            flags.push(false);
            continue;
        }
        flags.push(true);
        if let Some(c) = cap {
            let marker = &c[1];
            let info = &c[2];
            if marker.starts_with(open_char) && marker.len() >= open_len && info.trim().is_empty() {
                open_idx = None;
            }
        }
    }
    (flags, open_idx)
}

fn collect_paragraphs(lines: &[String]) -> Vec<String> {
    let mut paragraphs = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in lines {
        let t = line.trim();
        if !t.is_empty() {
            current.push(t);
        } else if !current.is_empty() {
            paragraphs.push(current.join(" "));
            current.clear();
        }
    }
    if !current.is_empty() {
        paragraphs.push(current.join(" "));
    }
    paragraphs
}

fn is_closing_remark(paragraph: &str) -> bool {
    if re_structural_line().is_match(paragraph) {
        return false;
    }
    let text = re_leading_decoration().replace(paragraph, "");
    closing_remark_res().iter().any(|rx| rx.is_match(&text))
}

fn only_remarks(lines: &[String]) -> bool {
    collect_paragraphs(lines)
        .iter()
        .all(|p| is_closing_remark(p))
}

fn unwrap_outer_markdown_fence(lines: &mut Vec<String>) -> bool {
    let Some(first) = lines.iter().position(|l| !l.trim().is_empty()) else {
        return false;
    };
    let Some(opener) = re_fence().captures(&lines[first]) else {
        return false;
    };
    let info = opener[2].trim().to_ascii_lowercase();
    if info != "markdown" && info != "md" {
        return false;
    }
    let Some(ch) = opener[1].chars().next() else {
        return false;
    };
    let len = opener[1].len();
    for j in (first + 1..lines.len()).rev() {
        if let Some(closer) = re_fence().captures(&lines[j]) {
            if closer[1].starts_with(ch) && closer[1].len() >= len && closer[2].trim().is_empty() {
                if !only_remarks(&lines[j + 1..]) {
                    return false;
                }
                lines.remove(j);
                lines.remove(first);
                return true;
            }
        }
    }
    false
}

fn drop_orphan_trailing_fence(lines: &mut Vec<String>) -> bool {
    let (_, open_idx) = fence_map(lines);
    let Some(idx) = open_idx else {
        return false;
    };
    let Some(cap) = re_fence().captures(&lines[idx]) else {
        return false;
    };
    if !cap[2].trim().is_empty() {
        return false;
    }
    if !only_remarks(&lines[idx + 1..]) {
        return false;
    }
    if !lines[..idx].iter().any(|l| !l.trim().is_empty()) {
        return false;
    }
    lines.remove(idx);
    true
}

fn drop_trailing_closing_remarks(lines: &mut Vec<String>) -> usize {
    let mut removed = 0usize;
    loop {
        let mut end = lines.len();
        while end > 0 && lines[end - 1].trim().is_empty() {
            end -= 1;
        }
        let mut start = end;
        while start > 0 && !lines[start - 1].trim().is_empty() {
            start -= 1;
        }
        if !lines[..start].iter().any(|l| !l.trim().is_empty()) {
            break;
        }
        let (in_fence, _) = fence_map(lines);
        let para = lines[start..end]
            .iter()
            .map(|l| l.trim())
            .collect::<Vec<_>>()
            .join(" ");
        if in_fence[start..end].iter().any(|&f| f) || !is_closing_remark(&para) {
            break;
        }
        lines.truncate(start);
        removed += 1;
    }
    if removed > 0 {
        let mut end = lines.len();
        while end > 0 && lines[end - 1].trim().is_empty() {
            end -= 1;
        }
        if end >= 2 && is_thematic_break(&lines[end - 1]) && lines[end - 2].trim().is_empty() {
            lines.truncate(end - 1);
        }
    }
    removed
}

fn is_unambiguous_math(content: &str) -> bool {
    let text = content.trim();
    if text.is_empty() || re_code_signal().is_match(text) {
        return false;
    }
    let mut depth = 0i32;
    for ch in text.chars() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            _ => {}
        }
    }
    if depth != 0 {
        return false;
    }
    let cmds = latex_math_commands();
    let mut has_cmd = false;
    for cap in re_latex_command().captures_iter(text) {
        has_cmd = true;
        if !cmds.contains(&cap[1]) {
            return false;
        }
    }
    has_cmd || re_math_script().is_match(text)
}

fn convert_math_backticks(line: &str) -> (String, usize) {
    let mut out = String::with_capacity(line.len());
    let mut pos = 0usize;
    let mut converted = 0usize;
    let re = re_backtick_run();
    while let Some(opener) = re.find_at(line, pos) {
        let closer = re
            .find_iter(&line[opener.end()..])
            .find(|m| m.as_str().len() == opener.as_str().len())
            .map(|m| (opener.end() + m.start(), opener.end() + m.end()));
        let Some((c_start, c_end)) = closer else {
            break;
        };
        let content = &line[opener.end()..c_start];
        out.push_str(&line[pos..opener.start()]);
        if opener.as_str().len() == 1 && is_unambiguous_math(content) {
            out.push('$');
            out.push_str(content.trim());
            out.push('$');
            converted += 1;
        } else {
            out.push_str(&line[opener.start()..c_end]);
        }
        pos = c_end;
    }
    out.push_str(&line[pos..]);
    (out, converted)
}

pub fn normalize_report_markdown_with_changes(md: &str) -> (String, Vec<Value>) {
    let mut changes: Vec<Value> = Vec::new();
    let mut lines: Vec<String> = md.split('\n').map(str::to_owned).collect();

    if unwrap_outer_markdown_fence(&mut lines) {
        changes.push(json!({"kind": "unwrapped_outer_fence", "count": 1}));
    }
    if drop_orphan_trailing_fence(&mut lines) {
        changes.push(json!({"kind": "removed_orphan_fence", "count": 1}));
    }
    let removed_remarks = drop_trailing_closing_remarks(&mut lines);
    if removed_remarks > 0 {
        changes.push(json!({"kind": "removed_closing_remark", "count": removed_remarks}));
    }
    let tail_changed = !changes.is_empty();

    let (in_fence, _) = fence_map(&lines);
    let mut converted = 0usize;
    for (i, line) in lines.iter_mut().enumerate() {
        if !in_fence[i] && line.contains('`') {
            let (new_line, n) = convert_math_backticks(line);
            *line = new_line;
            converted += n;
        }
    }
    if converted > 0 {
        changes.push(json!({"kind": "backtick_math", "count": converted}));
    }

    if changes.is_empty() {
        return (md.to_owned(), changes);
    }
    let mut out = lines.join("\n");
    if tail_changed {
        out = out.trim_end_matches('\n').to_owned();
        if md.ends_with('\n') {
            out.push('\n');
        }
    }
    (out, changes)
}

// ── Required sections & repair splice (`packages/tofu-paper/src`)

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequiredSection {
    pub index: usize,
    pub heading: String,
    pub emoji: String,
    pub stems: Vec<String>,
}

fn re_section_heading() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^ {0,3}(#{1,6})[ \t]+(.+?)[ \t]*#*[ \t]*$").expect("static regex")
    })
}

fn re_fence_start() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^ {0,3}(`{3,}|~{3,})").expect("static regex"))
}

fn re_stem_cut() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s*[(（:：—–]|\s+-\s+").expect("static regex"))
}

fn re_display_heading_tail() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s*[(（][^()（）]*[)）]\s*$").expect("static regex"))
}

fn re_leading_num() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\d+[.)、]\s*").expect("static regex"))
}

fn re_non_word_or_underscore() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\W_]+").expect("static regex"))
}

pub fn section_headings_from_prompt(template: &str) -> PaperResult<Vec<String>> {
    let lines: Vec<&str> = template.lines().collect();
    let separators: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, l)| if l.trim() == "---" { Some(i) } else { None })
        .collect();
    if separators.len() < 2 {
        return Err(PaperError::value_error(
            "report prompt lacks the --- delimited section specification",
        ));
    }
    let mut headings = Vec::new();
    let mut in_fence = false;
    for &line in &lines[separators[0] + 1..separators[1]] {
        if re_fence_start().is_match(line) {
            in_fence = !in_fence;
            continue;
        }
        if !in_fence {
            if let Some(rest) = line.strip_prefix("## ") {
                headings.push(rest.trim().to_owned());
            }
        }
    }
    Ok(headings)
}

fn display_heading(prompt_heading: &str) -> String {
    re_display_heading_tail()
        .replace(prompt_heading, "")
        .trim()
        .to_owned()
}

fn is_unicode_punctuation(c: char) -> bool {
    matches!(
        get_general_category(c),
        GeneralCategory::ConnectorPunctuation
            | GeneralCategory::DashPunctuation
            | GeneralCategory::OpenPunctuation
            | GeneralCategory::ClosePunctuation
            | GeneralCategory::InitialPunctuation
            | GeneralCategory::FinalPunctuation
            | GeneralCategory::OtherPunctuation
    )
}

fn split_heading_key(text: &str) -> (String, String) {
    let cleaned = text.replace(['*', '_', '`'], "");
    let trimmed = cleaned.trim();
    let no_num = re_leading_num().replace(trimmed, "");
    let mut lead = String::new();
    let mut rest = "";
    for (byte_idx, ch) in no_num.char_indices() {
        if ch.is_alphanumeric() || ch.is_whitespace() {
            rest = &no_num[byte_idx..];
            break;
        }
        lead.push(ch);
    }
    let emoji: String = lead
        .chars()
        .filter(|&c| {
            !matches!(c, '\u{fe0f}' | '\u{fe0e}' | '\u{200d}') && !is_unicode_punctuation(c)
        })
        .collect();
    let name = re_stem_cut().splitn(rest.trim(), 2).next().unwrap_or("");
    let lower = name.to_lowercase();
    let replaced = re_non_word_or_underscore().replace_all(&lower, " ");
    let stem = replaced.split_whitespace().collect::<Vec<_>>().join(" ");
    (emoji, stem)
}

pub fn required_sections(lang: &str) -> PaperResult<Vec<RequiredSection>> {
    let en_h = section_headings_from_prompt(REPORT_PROMPT_EN)?;
    let zh_h = section_headings_from_prompt(REPORT_PROMPT_ZH)?;
    let en_keys: Vec<(String, String)> = en_h.iter().map(|h| split_heading_key(h)).collect();
    let zh_keys: Vec<(String, String)> = zh_h.iter().map(|h| split_heading_key(h)).collect();
    if en_keys.iter().map(|(e, _)| e).collect::<Vec<_>>()
        != zh_keys.iter().map(|(e, _)| e).collect::<Vec<_>>()
    {
        return Err(PaperError::value_error(
            "EN and ZH report prompts disagree on the section list",
        ));
    }
    let lang_headings = if lang == "zh" { &zh_h } else { &en_h };
    let mut out = Vec::with_capacity(lang_headings.len());
    for (i, heading) in lang_headings.iter().enumerate() {
        let mut stems_set: Vec<String> = Vec::new();
        for s in [&en_keys[i].1, &zh_keys[i].1] {
            if !s.is_empty() && !stems_set.contains(s) {
                stems_set.push(s.clone());
            }
        }
        stems_set.sort();
        out.push(RequiredSection {
            index: i,
            heading: display_heading(heading),
            emoji: en_keys[i].0.clone(),
            stems: stems_set,
        });
    }
    Ok(out)
}

fn match_section(heading_text: &str, sections: &[RequiredSection]) -> Option<usize> {
    let (emoji, stem) = split_heading_key(heading_text);
    if !emoji.is_empty() {
        for section in sections {
            if section.emoji == emoji {
                return Some(section.index);
            }
        }
    }
    if !stem.is_empty() {
        for section in sections {
            if section.stems.iter().any(|s| stem.starts_with(s.as_str())) {
                return Some(section.index);
            }
        }
    }
    None
}

fn scan_headings(
    text: &str,
    sections: &[RequiredSection],
) -> Vec<(usize, usize, usize, Option<usize>)> {
    let mut out = Vec::new();
    let mut in_fence = false;
    let mut offset = 0usize;
    for line in text.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        if re_fence_start().is_match(line) {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let stripped = line.trim_end_matches(['\r', '\n']);
        if let Some(cap) = re_section_heading().captures(stripped) {
            out.push((
                start,
                offset,
                cap[1].len(),
                match_section(&cap[2], sections),
            ));
        }
    }
    // Handle trailing line without '\n' if text didn't end with '\n'
    // Note: split_inclusive already yields the last segment even without '\n'!
    out
}

fn present_headings(
    text: &str,
    sections: &[RequiredSection],
) -> HashMap<usize, (usize, usize, usize)> {
    let mut present = HashMap::new();
    for (start, end, level, index) in scan_headings(text, sections) {
        if let Some(idx) = index {
            present.entry(idx).or_insert((start, end, level));
        }
    }
    present
}

pub fn find_missing_sections(report: &str, lang: &str) -> PaperResult<Vec<RequiredSection>> {
    let sections = required_sections(lang)?;
    let present = present_headings(report, &sections);
    Ok(sections
        .into_iter()
        .filter(|s| !present.contains_key(&s.index))
        .collect())
}

pub fn build_section_repair_request(missing_headings: &[String], lang: &str) -> String {
    let listing = missing_headings
        .iter()
        .map(|h| format!("## {h}"))
        .collect::<Vec<_>>()
        .join("\n");
    if lang == "zh" {
        format!(
            "你上面的报告缺少以下必需章节：\n\n\
             {listing}\n\n\
             现在**只**撰写这些缺失的章节，按上面列出的顺序，每节以上面给出的标题原样开头，\
             内容完整，满足原始要求中该节的全部深度要求。语言与格式规则（KaTeX 公式、\
             图片嵌入、提示框）与原报告保持一致。**不要**重复或改写已经存在的任何章节，\
             第一个标题之前和最后一节之后不要输出任何文字。不要调用工具，\
             使用本对话中已经获得的资料。"
        )
    } else {
        format!(
            "Your report above is missing these required top-level sections:\n\n\
             {listing}\n\n\
             Write ONLY these missing sections now, in the order listed, each starting \
             with exactly the heading shown and complete to the depth the original \
             instructions require for it. Use the same language and formatting rules \
             (KaTeX math, figure embedding, callouts) as the report above. Do NOT repeat \
             or rewrite any section that already exists, and write nothing before the \
             first heading or after the last section. Do not call tools; use the \
             research already gathered in this conversation."
        )
    }
}

fn section_end_offset(report: &str, heading_end: usize, level: usize) -> usize {
    for (start, _end, other_level, _idx) in scan_headings(&report[heading_end..], &[]) {
        if other_level <= level {
            return heading_end + start;
        }
    }
    report.len()
}

pub fn insert_repaired_sections(
    report: &str,
    repair_text: &str,
    missing_indices: &[usize],
    lang: &str,
) -> PaperResult<(String, Vec<RequiredSection>)> {
    let sections = required_sections(lang)?;
    let present = present_headings(report, &sections);
    if present.is_empty() {
        return Ok((report.to_owned(), Vec::new()));
    }
    let missing_set: HashSet<usize> = missing_indices.iter().copied().collect();
    let missing_objs: Vec<RequiredSection> = missing_indices
        .iter()
        .filter_map(|&idx| sections.iter().find(|s| s.index == idx).cloned())
        .collect();

    let repair_headings: Vec<_> = scan_headings(repair_text, &sections)
        .into_iter()
        .filter_map(|(start, end, level, idx_opt)| idx_opt.map(|idx| (start, end, level, idx)))
        .collect();
    let mut bodies: HashMap<usize, String> = HashMap::new();
    for (pos, &(_start, end, _level, idx)) in repair_headings.iter().enumerate() {
        if !missing_set.contains(&idx) || bodies.contains_key(&idx) {
            continue;
        }
        let stop = repair_headings
            .get(pos + 1)
            .map(|h| h.0)
            .unwrap_or(repair_text.len());
        let body = repair_text[end..stop].trim_matches('\n').trim_end();
        if !body.trim().is_empty() {
            bodies.insert(idx, body.to_owned());
        }
    }
    let repaired: Vec<RequiredSection> = missing_objs
        .into_iter()
        .filter(|s| bodies.contains_key(&s.index))
        .collect();
    if repaired.is_empty() {
        return Ok((report.to_owned(), Vec::new()));
    }

    let (first_start, _, first_level) = present.values().copied().min().unwrap_or((0, 0, 2));
    let mut insertions: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for section in &repaired {
        let anchor = present.keys().copied().filter(|&i| i < section.index).max();
        let (offset, level) = match anchor {
            Some(a_idx) => {
                let (_s, end, lvl) = present[&a_idx];
                (section_end_offset(report, end, lvl), lvl)
            }
            None => (first_start, first_level),
        };
        let hashes = "#".repeat(level);
        insertions.entry(offset).or_default().push(format!(
            "{hashes} {}\n\n{}",
            section.heading, bodies[&section.index]
        ));
    }

    static RE_TRAILING_HR: OnceLock<Regex> = OnceLock::new();
    let re_hr =
        RE_TRAILING_HR.get_or_init(|| Regex::new(r"(?:^|\n)\s*---\s*$").expect("static regex"));

    let mut out = report.to_owned();
    for (offset, blocks) in insertions.into_iter().rev() {
        let mut block = blocks.join("\n\n");
        let head = out[..offset].trim_end_matches('\n');
        let tail = out[offset..].trim_start_matches('\n');
        if !tail.is_empty() && re_hr.is_match(head) {
            block.push_str("\n\n---");
        }
        let mut next = String::new();
        if !head.is_empty() {
            next.push_str(head);
            next.push_str("\n\n");
        }
        next.push_str(&block);
        next.push('\n');
        if !tail.is_empty() {
            next.push('\n');
            next.push_str(tail);
        }
        out = next;
    }
    Ok((out, repaired))
}

// ── Image injection (`packages/tofu-paper/src`) ──────────────────────

fn re_img_protect() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?s)```.*?```|~~~.*?~~~|`[^`\n]+`|\$\$.*?\$\$|\$[^$\n]+\$")
            .expect("static regex")
    })
}

fn re_inline_img() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"!\[([^\]]*)\]\([^)]*\)").expect("static regex"))
}

fn re_inline_img_nonempty() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"!\[([^\]]*)\]\(([^)]+)\)").expect("static regex"))
}

fn re_ref_img() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"!\[([^\]]*)\]\[([^\]]*)\]").expect("static regex"))
}

fn re_shortcut_img() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"!\[([^\]]*)\]").expect("static regex"))
}

fn re_link_def() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*\[([^\]]+)\]:\s*(\S+)").expect("static regex"))
}

fn re_img_url_ext() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\.(?:png|jpe?g|gif|webp|svg|bmp|tiff?|avif)(?:[?#]|$)")
            .expect("static regex")
    })
}

fn re_raw_html_tag() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"</?[A-Za-z][A-Za-z0-9:-]*(?:\s(?:"[^"]*"|'[^']*'|[^>])*)?/?>"#)
            .expect("static regex")
    })
}

fn re_valid_img_scheme() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:https?://|/|data:|#)").expect("static regex"))
}

fn re_already_embedded() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"!\[[^\]]*\]\(/api/paper/images/").expect("static regex"))
}

fn re_fig_cap() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^\s*(?:Figure|Fig\.?|图)\s*\.?\s*(\d+)").expect("static regex")
    })
}

fn re_tab_cap() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^\s*(?:Table|Tab\.?|表)\s*\.?\s*(\d+)").expect("static regex")
    })
}

fn re_para_sep() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\n\n+").expect("static regex"))
}

pub fn inject_images_into_report(
    report_md: &str,
    images: &[Value],
    lang: &str,
    appendix: bool,
    allow_images: bool,
) -> String {
    if report_md.is_empty() {
        return String::new();
    }
    if !allow_images {
        let mut protected: Vec<String> = Vec::new();
        let mut masked = String::with_capacity(report_md.len());
        let mut last = 0;
        for m in re_img_protect().find_iter(report_md) {
            masked.push_str(&report_md[last..m.start()]);
            let idx = protected.len();
            protected.push(m.as_str().to_owned());
            masked.push('\0');
            masked.push_str(&idx.to_string());
            masked.push('\0');
            last = m.end();
        }
        masked.push_str(&report_md[last..]);

        let mut image_ref_labels: HashSet<String> = HashSet::new();
        let s1 = re_inline_img()
            .replace_all(&masked, |caps: &regex::Captures| {
                let alt = caps[1].trim();
                if alt.is_empty() {
                    String::new()
                } else {
                    format!("*{alt}*")
                }
            })
            .into_owned();
        let s2 = re_ref_img()
            .replace_all(&s1, |caps: &regex::Captures| {
                let alt = caps[1].trim();
                let ref_lbl = caps[2].trim();
                let label = if ref_lbl.is_empty() { alt } else { ref_lbl };
                image_ref_labels.insert(label.to_lowercase());
                if alt.is_empty() {
                    String::new()
                } else {
                    format!("*{alt}*")
                }
            })
            .into_owned();
        let s3 = re_shortcut_img()
            .replace_all(&s2, |caps: &regex::Captures| {
                let alt = caps[1].trim();
                image_ref_labels.insert(alt.to_lowercase());
                if alt.is_empty() {
                    String::new()
                } else {
                    format!("*{alt}*")
                }
            })
            .into_owned();

        let s4 = s3
            .split('\n')
            .filter(|line| {
                if let Some(cap) = re_link_def().captures(line) {
                    let label = cap[1].trim().to_lowercase();
                    let url = cap[2].trim();
                    let is_img_url = re_img_url_ext().is_match(url)
                        || url.to_ascii_lowercase().starts_with("data:image")
                        || url.contains("/api/paper/images/");
                    !(image_ref_labels.contains(&label) || is_img_url)
                } else {
                    true
                }
            })
            .collect::<Vec<_>>()
            .join("\n");

        let s5 = re_raw_html_tag().replace_all(&s4, "").into_owned();
        static RE_UNMASK: OnceLock<Regex> = OnceLock::new();
        let re_u = RE_UNMASK.get_or_init(|| Regex::new(r"\x00(\d+)\x00").expect("static regex"));
        return re_u
            .replace_all(&s5, |caps: &regex::Captures| {
                let idx: usize = caps[1].parse().unwrap_or(0);
                protected.get(idx).cloned().unwrap_or_default()
            })
            .into_owned();
    }

    let cleaned = re_inline_img_nonempty()
        .replace_all(report_md, |caps: &regex::Captures| {
            let alt = &caps[1];
            let url = caps[2].trim();
            if re_valid_img_scheme().is_match(url) {
                caps[0].to_owned()
            } else if !alt.trim().is_empty() {
                format!("*{alt}*")
            } else {
                String::new()
            }
        })
        .into_owned();

    if images.is_empty() || re_already_embedded().is_match(&cleaned) {
        return cleaned;
    }

    struct ParsedImg {
        url: String,
        caption: String,
        alt: String,
        kind: Option<&'static str>,
        num: Option<u64>,
    }

    let mut parsed = Vec::new();
    for img in images {
        let url = img
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let cap = img
            .get("caption")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if url.is_empty() {
            continue;
        }
        let (kind, num) = if let Some(c) = re_fig_cap().captures(&cap) {
            (Some("figure"), c[1].parse::<u64>().ok())
        } else if let Some(c) = re_tab_cap().captures(&cap) {
            (Some("table"), c[1].parse::<u64>().ok())
        } else {
            (None, None)
        };
        let cleaned_alt: String = cap
            .replace('\n', " ")
            .replace(']', ")")
            .replace('[', "(")
            .trim()
            .chars()
            .take(200)
            .collect();
        let alt = if !cleaned_alt.is_empty() {
            cleaned_alt
        } else {
            let prefix = if kind == Some("table") {
                "Table"
            } else {
                "Figure"
            };
            match num {
                Some(n) => format!("{prefix} {n}"),
                None => prefix.to_owned(),
            }
        };
        parsed.push(ParsedImg {
            url,
            caption: cap,
            alt,
            kind,
            num,
        });
    }

    // Split preserving separators (identical to re.split(r'(\n\n+)', cleaned))
    let mut paras: Vec<String> = Vec::new();
    let mut last = 0;
    for m in re_para_sep().find_iter(&cleaned) {
        paras.push(cleaned[last..m.start()].to_owned());
        paras.push(m.as_str().to_owned());
        last = m.end();
    }
    paras.push(cleaned[last..].to_owned());

    let mut candidate_paras: Vec<(usize, usize)> = Vec::new();
    for i in (0..paras.len()).step_by(2) {
        let stripped = paras[i].trim();
        if stripped.is_empty() || stripped.starts_with("```") || stripped.starts_with('|') {
            continue;
        }
        candidate_paras.push((i, stripped.chars().count()));
    }

    let mut placed: HashSet<usize> = HashSet::new();
    let mut by_para: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for (pi, img) in parsed.iter().enumerate() {
        let (Some(kind), Some(num)) = (img.kind, img.num) else {
            continue;
        };
        let pat_str = if kind == "figure" {
            format!(r"(?i)(?:Figure|Fig\.?|图)\s*\.?\s*{num}\b")
        } else {
            format!(r"(?i)(?:Table|Tab\.?|表)\s*\.?\s*{num}\b")
        };
        let Ok(pat) = Regex::new(&pat_str) else {
            continue;
        };
        let mut best: Option<(usize, usize)> = None;
        for &(idx, plen) in &candidate_paras {
            if pat.is_match(&paras[idx]) && best.is_none_or(|(_, bl)| plen > bl) {
                best = Some((idx, plen));
            }
        }
        if let Some((best_idx, _)) = best {
            by_para
                .entry(best_idx)
                .or_default()
                .push(format!("\n\n![{}]({})\n\n", img.alt, img.url));
            placed.insert(pi);
        }
    }

    for (idx, inserts) in by_para.into_iter().rev() {
        paras.insert(idx + 1, inserts.concat());
    }
    let mut out = paras.concat();

    let unplaced: Vec<&ParsedImg> = parsed
        .iter()
        .enumerate()
        .filter(|(pi, _)| !placed.contains(pi))
        .map(|(_, img)| img)
        .collect();
    if !unplaced.is_empty() && appendix {
        let title = if lang == "zh" {
            "图表附录"
        } else {
            "Figures & Tables (Appendix)"
        };
        let blurb = if lang == "zh" {
            "论文中未在报告正文中显式引用的图表："
        } else {
            "Figures and tables from the paper not referenced above:"
        };
        out = format!("{}\n\n---\n\n## 📎 {title}\n\n{blurb}\n\n", out.trim_end());
        for img in unplaced {
            out.push_str(&format!("![{}]({})\n\n", img.alt, img.url));
            if !img.caption.is_empty() {
                let cap_clean = img.caption.replace('\n', " ");
                out.push_str(&format!("*{}*\n\n", cap_clean.trim()));
            }
        }
    }
    out
}

// ── Title recovery (`packages/tofu-paper/src`) ──────────────────────────

fn re_paper_card_title() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?im)^\|\s*\*{0,2}\s*(?:Title|标题)\s*\*{0,2}\s*\|\s*(.+?)\s*\|")
            .expect("static regex")
    })
}

fn re_md_link() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[([^\]]+)\]\([^)]*\)").expect("static regex"))
}

fn re_arxiv_title_prefix() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^arxiv[:\s]").expect("static regex"))
}

pub fn extract_title_from_report(report_md: &str) -> String {
    if report_md.is_empty() {
        return String::new();
    }
    let Some(cap) = re_paper_card_title().captures(report_md) else {
        return String::new();
    };
    let raw0 = cap[1].trim();
    let raw1 = re_md_link().replace_all(raw0, "$1");
    let raw2 = raw1.replace(['*', '`', '_'], "");
    let raw = raw2.trim();
    if raw.is_empty() {
        return String::new();
    }
    let lower = raw.to_lowercase();
    if matches!(
        lower.as_str(),
        "(full title)"
            | "（完整标题）"
            | "(完整标题)"
            | "full title"
            | "完整标题"
            | "n/a"
            | "na"
            | "-"
            | "—"
            | "title"
    ) {
        return String::new();
    }
    if re_arxiv_title_prefix().is_match(raw) {
        return String::new();
    }
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(500)
        .collect()
}

pub fn is_placeholder_title(t: &str) -> bool {
    let trimmed = t.trim();
    trimmed.is_empty() || re_arxiv_title_prefix().is_match(trimmed)
}

pub fn ensure_title_heading_with_fallback(report_md: &str, fallback_title: &str) -> String {
    if report_md.is_empty() {
        return String::new();
    }
    static RE_H1_LINE: OnceLock<Regex> = OnceLock::new();
    static RE_H1_START: OnceLock<Regex> = OnceLock::new();
    let re_h1_line =
        RE_H1_LINE.get_or_init(|| Regex::new(r"(?m)^\s*#\s+(.+?)\s*$").expect("static regex"));
    let re_h1_start = RE_H1_START.get_or_init(|| Regex::new(r"^\s*#\s+\S").expect("static regex"));

    // Python uses re.match(..., re.MULTILINE) which anchors at position 0!
    let existing_h1 = re_h1_line.captures(report_md).and_then(|c| {
        let m = c.get_match();
        (m.start() == 0).then(|| (m.end(), c[1].trim().to_owned()))
    });
    let has_h1 = re_h1_start.is_match(report_md);

    let card_title = extract_title_from_report(report_md);
    let title = if !card_title.is_empty() {
        card_title
    } else {
        fallback_title.to_owned()
    };

    if has_h1 {
        let first_h1 = existing_h1.as_ref().map(|(_, t)| t.as_str()).unwrap_or("");
        if is_placeholder_title(first_h1) && !title.is_empty() && !is_placeholder_title(&title) {
            return re_h1_line
                .replace(report_md, format!("# {title}"))
                .into_owned();
        }
        return report_md.to_owned();
    }
    if title.is_empty() {
        return report_md.to_owned();
    }
    format!("# {title}\n\n{}", report_md.trim_start())
}

// ── Length continuation seam joiner (`packages/tofu-paper/src`) ───

pub fn join_length_continuation(prefix: &str, continuation: &str) -> String {
    let trimmed_end = prefix.trim_end_matches('\n');
    let line_start = trimmed_end.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let last_line = &prefix[line_start..];
    if !last_line.trim().is_empty() && continuation.starts_with(last_line) {
        return continuation[last_line.len()..].to_owned();
    }
    static RE_WS: OnceLock<Regex> = OnceLock::new();
    let re_ws = RE_WS.get_or_init(|| Regex::new(r"\s+").expect("static regex"));
    for m in re_ws.find_iter(last_line) {
        let tail = &last_line[m.end()..];
        if !tail.is_empty() && continuation.starts_with(tail) {
            let after = &continuation[tail.len()..];
            if after.chars().next().is_some_and(char::is_whitespace) {
                return after.to_owned();
            }
        }
    }
    continuation.to_owned()
}

// ── Report metadata totals (`packages/tofu-paper/src`) ────────────────

pub fn recorded_usage_integer(value: Option<&Value>) -> i64 {
    match value {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        _ => 0,
    }
}

fn recorded_cost(value: Option<&Value>) -> f64 {
    match value {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        _ => 0.0,
    }
}

const REPORT_TOKEN_FIELDS: &[(&str, &str)] = &[
    ("prompt_tokens", "promptTokens"),
    ("completion_tokens", "completionTokens"),
    ("cache_read_tokens", "cacheReadTokens"),
    ("cache_write_tokens", "cacheWriteTokens"),
    ("reasoning_tokens", "reasoningTokens"),
];

pub fn recompute_report_totals(metadata: &mut Map<String, Value>) {
    let entries: Vec<Map<String, Value>> = metadata
        .get("secondPasses")
        .and_then(Value::as_object)
        .map(|passes| {
            passes
                .values()
                .filter_map(|v| v.as_object().cloned())
                .collect()
        })
        .unwrap_or_default();

    let mut total = Map::new();
    for &(key, field) in REPORT_TOKEN_FIELDS {
        let mut sum = recorded_usage_integer(metadata.get(field));
        for entry in &entries {
            if let Some(usage) = entry.get("usage").and_then(Value::as_object) {
                sum += recorded_usage_integer(usage.get(key));
            }
        }
        total.insert(key.to_owned(), json!(sum));
    }
    metadata.insert("totalUsage".to_owned(), Value::Object(total));

    for suffix in ["Cny", "Usd"] {
        let field = format!("cost{suffix}");
        let total_field = format!("totalCost{suffix}");
        let mut amount = recorded_cost(metadata.get(&field));
        for entry in &entries {
            amount += recorded_cost(entry.get(&field));
        }
        if amount != 0.0 || metadata.contains_key(&total_field) {
            metadata.insert(total_field, json!(amount));
        }
    }
}

pub fn merge_report_second_pass(
    metadata: &mut Map<String, Value>,
    name: &str,
    entry: Value,
) -> Value {
    if !metadata.get("secondPasses").is_some_and(Value::is_object) {
        metadata.insert("secondPasses".to_owned(), Value::Object(Map::new()));
    }
    if let Some(passes) = metadata
        .get_mut("secondPasses")
        .and_then(Value::as_object_mut)
    {
        passes.insert(name.to_owned(), entry);
    }
    recompute_report_totals(metadata);
    Value::Object(metadata.clone())
}

// ── Report artifact keys (`packages/tofu-paper/src`) ─────────────

pub fn insight_lang_key(ui_lang: &str) -> String {
    let ul = if ui_lang.is_empty() { "en" } else { ui_lang };
    format!("insight:{ul}")
}

pub fn termfill_lang_key(ui_lang: &str) -> String {
    let ul = if ui_lang.is_empty() { "en" } else { ui_lang };
    format!("termfill:{ul}")
}

pub fn checkpoints_lang_key(ui_lang: &str) -> String {
    let ul = if ui_lang.is_empty() { "en" } else { ui_lang };
    format!("checkpoints:{ul}")
}

pub fn report_reopen_sibling_langs(ui_lang: &str) -> [String; 3] {
    [
        insight_lang_key(ui_lang),
        termfill_lang_key(ui_lang),
        checkpoints_lang_key(ui_lang),
    ]
}

// ── Deep Pass 2: Report Worker/Hooks/Body/Meta, Figures, Markup Ops ──────

fn heading_start_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^#{1,6}\s").expect("valid heading start regex"))
}

fn leading_h1_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)\A\s*#\s+(.+?)\s*$").expect("valid leading h1 regex"))
}

/// Op: `clean_and_normalize_report_body`
pub fn clean_and_normalize_report_body(payload: &Value) -> PaperResult<Value> {
    let raw = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let normalize_markdown = payload
        .get("normalize_markdown")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let mut text = raw.to_string();
    let mut stripped_preamble_chars: usize = 0;
    let mut preamble_preview = String::new();

    if let Some(m) = heading_start_re().find(&text) {
        if m.start() > 0 {
            let preamble = text[..m.start()].trim();
            if !preamble.is_empty() {
                stripped_preamble_chars = preamble.chars().count();
                preamble_preview = preamble.replace('\n', " ").chars().take(120).collect();
                text = text[m.start()..].to_string();
            }
        }
    }

    let changes = if normalize_markdown {
        let (norm_text, md_changes) = normalize_report_markdown_with_changes(&text);
        text = norm_text;
        md_changes
    } else {
        Vec::new()
    };

    Ok(json!({
        "text": text,
        "stripped_preamble_chars": stripped_preamble_chars,
        "preamble_preview": preamble_preview,
        "changes": changes,
    }))
}

/// Op: `apply_report_title_heading`
pub fn apply_report_title_heading(payload: &Value) -> PaperResult<Value> {
    let raw_text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let stored_title = payload
        .get("stored_title")
        .and_then(Value::as_str)
        .unwrap_or("");
    let client_title = payload
        .get("client_title")
        .and_then(Value::as_str)
        .unwrap_or("");

    let effective_stored = if !stored_title.is_empty() {
        stored_title
    } else {
        client_title
    };
    let card_title = extract_title_from_report(raw_text);

    let title = if !is_placeholder_title(effective_stored) {
        effective_stored.to_string()
    } else if !card_title.is_empty() {
        card_title.clone()
    } else {
        effective_stored.to_string()
    };

    let mut text = raw_text.to_string();
    let action: &str;

    if !title.is_empty() && !text.is_empty() {
        if let Some(caps) = leading_h1_re().captures(&text) {
            let first_h1 = caps.get(1).map(|m| m.as_str().trim()).unwrap_or("");
            if is_placeholder_title(first_h1) && !is_placeholder_title(&title) {
                let whole = caps.get(0).expect("group 0");
                let mut replaced = String::with_capacity(text.len() + title.len());
                replaced.push_str(&format!("# {title}"));
                replaced.push_str(&text[whole.end()..]);
                text = replaced;
                action = "replaced_placeholder";
            } else {
                action = "skipped_existing_h1";
            }
        } else {
            text = format!("# {title}\n\n{}", text.trim_start());
            action = "prepended";
        }
    } else {
        action = "no_title";
    }

    Ok(json!({
        "text": text,
        "title": title,
        "card_title": card_title,
        "action": action,
    }))
}

/// Op: `finalize_review_or_rebuttal_body`
pub fn finalize_review_or_rebuttal_body(payload: &Value) -> PaperResult<Value> {
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let lang = payload.get("lang").and_then(Value::as_str).unwrap_or("");
    let ui_lang = payload
        .get("ui_lang")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(lang);

    if crate::review::is_review_lang(lang) {
        let cleaned = crate::review::finalize_review_body(
            &crate::review::strip_slop_dashes(&crate::review::smarten_quotes(text)),
            ui_lang,
        );
        let changed = cleaned != text;
        Ok(json!({
            "text": cleaned,
            "changed": changed,
            "kind": "review",
            "rebuttal_decision": Value::Null,
        }))
    } else if crate::review::is_rebuttal_lang(lang) {
        let cleaned = crate::review::finalize_rebuttal_body(
            &crate::review::strip_slop_dashes(&crate::review::smarten_quotes(text)),
            ui_lang,
        );
        let changed = cleaned != text;
        let decision = crate::review::parse_rebuttal_decision(&cleaned);
        Ok(json!({
            "text": cleaned,
            "changed": changed,
            "kind": "rebuttal",
            "rebuttal_decision": decision,
        }))
    } else {
        Ok(json!({
            "text": text,
            "changed": false,
            "kind": "report",
            "rebuttal_decision": Value::Null,
        }))
    }
}

/// Op: `build_report_meta`
pub fn build_report_meta(payload: &Value) -> PaperResult<Value> {
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let provider_id = payload
        .get("provider_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let usage_total = payload
        .get("usage_total")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let round_count = payload
        .get("round_count")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let elapsed_s = payload
        .get("elapsed_s")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let cost = payload.get("cost").and_then(Value::as_object);

    Ok(json!({
        "model": model,
        "providerId": provider_id,
        "rounds": round_count,
        "elapsedSec": crate::paper_tools::py_round(elapsed_s, 1),
        "promptTokens": usage_total.get("prompt_tokens").and_then(Value::as_i64).unwrap_or(0),
        "completionTokens": usage_total.get("completion_tokens").and_then(Value::as_i64).unwrap_or(0),
        "cacheReadTokens": usage_total.get("cache_read_tokens").and_then(Value::as_i64).unwrap_or(0),
        "cacheWriteTokens": usage_total.get("cache_write_tokens").and_then(Value::as_i64).unwrap_or(0),
        "costUsd": cost.and_then(|c| c.get("costUsd")).cloned().unwrap_or(Value::Null),
        "costCny": cost.and_then(|c| c.get("costCny")).cloned().unwrap_or(Value::Null),
    }))
}

/// Op: `accumulate_normalized_usage`
pub fn accumulate_normalized_usage(payload: &Value) -> PaperResult<Value> {
    let mut usage_total = payload
        .get("usage_total")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let round_count = payload
        .get("round_count")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        + 1;
    let mut resolved_model = payload
        .get("resolved_model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut provider_id = payload.get("provider_id").cloned().unwrap_or(Value::Null);

    if let Some(nu) = payload.get("normalized").and_then(Value::as_object) {
        let add = |map: &mut Map<String, Value>, dst: &str, src: &str| {
            let cur = map.get(dst).and_then(Value::as_i64).unwrap_or(0);
            let inc = nu.get(src).and_then(Value::as_i64).unwrap_or(0);
            map.insert(dst.to_string(), json!(cur + inc));
        };
        add(&mut usage_total, "prompt_tokens", "input");
        add(&mut usage_total, "completion_tokens", "output");
        add(&mut usage_total, "cache_read_tokens", "cache_read");
        add(&mut usage_total, "cache_write_tokens", "cache_write");
        add(&mut usage_total, "reasoning_tokens", "thinking");
    }

    if let Some(disp) = payload
        .get("usage")
        .and_then(|u| u.get("_dispatch"))
        .and_then(Value::as_object)
    {
        if let Some(lm) = disp
            .get("logical_model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            resolved_model = lm.to_string();
        } else if let Some(m) = disp
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            resolved_model = m.to_string();
        }
        if let Some(pid) = disp
            .get("provider_id")
            .filter(|v| crate::paper_tools::py_truthy(v))
        {
            provider_id = pid.clone();
        }
    }

    Ok(json!({
        "usage_total": Value::Object(usage_total),
        "round_count": round_count,
        "resolved_model": resolved_model,
        "provider_id": provider_id,
    }))
}

/// Op: `build_postpass_second_pass_entry`
pub fn build_postpass_second_pass_entry(payload: &Value) -> PaperResult<Value> {
    let mut entry = Map::new();
    if let Some(src) = payload.get("payload").and_then(Value::as_object) {
        for (k, v) in src {
            if !v.is_null() {
                entry.insert(k.clone(), v.clone());
            }
        }
    }
    if let Some(cost) = payload.get("cost").and_then(Value::as_object) {
        if !cost.is_empty() {
            entry.insert(
                "costCny".to_string(),
                cost.get("costCny").cloned().unwrap_or(Value::Null),
            );
            entry.insert(
                "costUsd".to_string(),
                cost.get("costUsd").cloned().unwrap_or(Value::Null),
            );
        }
    }
    Ok(Value::Object(entry))
}

/// Op: `build_postpass_events`
pub fn build_postpass_events(payload: &Value) -> PaperResult<Value> {
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
    let phash = payload.get("phash").and_then(Value::as_str).unwrap_or("");
    let ui_lang = payload
        .get("ui_lang")
        .and_then(Value::as_str)
        .unwrap_or("en");
    let res = payload.get("result").unwrap_or(&Value::Null);

    match kind {
        "insight" => {
            let second_pass_payload = json!({
                "fired": res.get("fired").cloned().unwrap_or(Value::Bool(false)),
                "baseline": res.get("baseline").cloned().unwrap_or(Value::Null),
                "usage": res.get("usage").cloned().unwrap_or(Value::Null),
                "agentUsageV1": res.get("agentUsageV1").cloned().unwrap_or(Value::Null),
            });
            let has_md = res
                .get("markdown")
                .map(crate::paper_tools::py_truthy)
                .unwrap_or(false);
            let has_ins = res
                .get("insight")
                .map(crate::paper_tools::py_truthy)
                .unwrap_or(false);
            if has_md && has_ins {
                let md = res.get("markdown").cloned().unwrap_or_else(|| json!(""));
                Ok(json!({
                    "second_pass_payload": second_pass_payload,
                    "emitted": true,
                    "task_patch": {"insight_text": md},
                    "event": {
                        "type": "insight",
                        "paperHash": phash,
                        "insight": res.get("markdown").cloned().unwrap_or_else(|| json!("")),
                        "items": res.get("insight").cloned().unwrap_or(Value::Null),
                        "lang": ui_lang,
                        "baseline": res.get("baseline").cloned().unwrap_or(Value::Null),
                        "grounded": res.get("grounded").cloned().unwrap_or_else(|| json!(0)),
                        "selfref": res.get("selfref").cloned().unwrap_or_else(|| json!(0)),
                        "anchors": res.get("anchors").cloned().unwrap_or(Value::Null),
                    },
                }))
            } else {
                Ok(json!({
                    "second_pass_payload": second_pass_payload,
                    "emitted": false,
                    "task_patch": {},
                    "event": {
                        "type": "insight_skipped",
                        "paperHash": phash,
                        "fired": res.get("fired").cloned().unwrap_or(Value::Bool(false)),
                        "baseline": res.get("baseline").cloned().unwrap_or(Value::Null),
                        "llmError": res.get("llmError").cloned().unwrap_or(Value::Bool(false)),
                    },
                }))
            }
        }
        "checkpoints" => {
            let items = res
                .get("items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let second_pass_payload = json!({
                "cards": items.len(),
                "usage": res.get("usage").cloned().unwrap_or(Value::Null),
            });
            if !items.is_empty() {
                Ok(json!({
                    "second_pass_payload": second_pass_payload,
                    "emitted": true,
                    "task_patch": {"checkpoints": items},
                    "event": {
                        "type": "checkpoints",
                        "paperHash": phash,
                        "items": res.get("items").cloned().unwrap_or_else(|| json!([])),
                        "lang": ui_lang,
                    },
                }))
            } else {
                Ok(json!({
                    "second_pass_payload": second_pass_payload,
                    "emitted": false,
                    "task_patch": {},
                    "event": {
                        "type": "checkpoints_skipped",
                        "paperHash": phash,
                    },
                }))
            }
        }
        "termfill" => {
            let second_pass_payload = json!({
                "closed": res.get("closed").cloned().unwrap_or(Value::Bool(false)),
                "usage": res.get("usage").cloned().unwrap_or(Value::Null),
            });
            let has_md = res
                .get("markdown")
                .map(crate::paper_tools::py_truthy)
                .unwrap_or(false);
            let closed = res
                .get("closed")
                .map(crate::paper_tools::py_truthy)
                .unwrap_or(false);
            if has_md && closed {
                let md = res.get("markdown").cloned().unwrap_or_else(|| json!(""));
                Ok(json!({
                    "second_pass_payload": second_pass_payload,
                    "emitted": true,
                    "task_patch": {"termfill_text": md},
                    "event": {
                        "type": "termfill",
                        "paperHash": phash,
                        "addendum": res.get("markdown").cloned().unwrap_or_else(|| json!("")),
                        "lang": ui_lang,
                    },
                }))
            } else {
                Ok(json!({
                    "second_pass_payload": second_pass_payload,
                    "emitted": false,
                    "task_patch": {},
                    "event": {
                        "type": "termfill_skipped",
                        "paperHash": phash,
                    },
                }))
            }
        }
        other => Err(PaperError::value_error(format!(
            "unknown postpass kind: {other:?}"
        ))),
    }
}

/// Op: `resolve_canonical_report_body`
pub fn resolve_canonical_report_body(payload: &Value) -> PaperResult<Value> {
    let streamed = payload
        .get("streamed_body")
        .and_then(Value::as_str)
        .unwrap_or("");
    match payload.get("terminal_body") {
        None | Some(Value::Null) => Ok(json!({
            "canonical_body": streamed,
            "needs_reset": false,
        })),
        Some(v) => {
            let term = v.as_str().unwrap_or("");
            Ok(json!({
                "canonical_body": term,
                "needs_reset": term != streamed,
            }))
        }
    }
}

/// Op: `build_image_manifest`
pub fn build_image_manifest(payload: &Value) -> PaperResult<Value> {
    let images = payload
        .get("images")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if images.is_empty() {
        return Ok(Value::String(String::new()));
    }
    let lang = payload.get("lang").and_then(Value::as_str).unwrap_or("en");
    let header = if lang != "zh" {
        "Image manifest — figures/tables extracted from the paper.\n\
         Embed each as `![caption](url)` in Markdown where relevant.\n\
         URLs must be copied VERBATIM from this list.\n"
    } else {
        "图像清单 —— 从论文中抽取的图/表。\n\
         如需引用请在正文中用 `![说明](url)` 嵌入，URL 必须原样照抄。\n"
    };
    let mut lines: Vec<String> = vec![header.to_string()];
    for (idx, img) in images.iter().enumerate() {
        let url = img.get("url").and_then(Value::as_str).unwrap_or("");
        if url.is_empty() {
            continue;
        }
        let cap: String = img
            .get("caption")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .replace('\n', " ")
            .chars()
            .take(160)
            .collect();
        let page = match img.get("page") {
            None | Some(Value::Null) => "?".to_string(),
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
        };
        let src = img.get("source").and_then(Value::as_str).unwrap_or("");
        let kind = if src.contains("table") {
            "table"
        } else {
            "figure"
        };
        lines.push(format!(
            "{}. [{kind} · p.{page}] {url}\n   caption: {cap}",
            idx + 1
        ));
    }
    Ok(Value::String(lines.join("\n")))
}

/// Op: `validate_figure_manifest`
pub fn validate_figure_manifest(payload: &Value) -> PaperResult<Value> {
    let data = payload.get("data").unwrap_or(&Value::Null);
    let expected_version = payload
        .get("expected_version")
        .and_then(Value::as_i64)
        .unwrap_or(8);
    let require_url = payload
        .get("require_url")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if data.is_array() {
        return Ok(json!({
            "valid": false,
            "is_legacy_list": true,
            "images": [],
        }));
    }
    let Some(obj) = data.as_object() else {
        return Ok(json!({
            "valid": false,
            "is_legacy_list": false,
            "images": [],
        }));
    };

    let version_ok = obj.get("version").and_then(Value::as_i64) == Some(expected_version);
    let complete_ok = obj.get("complete") == Some(&Value::Bool(true));

    let selection_ok =
        if let Some(exp_sel) = payload.get("expected_selection").filter(|v| !v.is_null()) {
            obj.get("selection")
                .map(crate::security_qa::canonical_sort_json)
                == Some(crate::security_qa::canonical_sort_json(exp_sel))
        } else {
            obj.get("selection")
                .and_then(Value::as_object)
                .and_then(|s| s.get("max_images"))
                .map(Value::is_null)
                .unwrap_or(false)
        };

    if version_ok && complete_ok && selection_ok {
        if let Some(imgs) = obj.get("images").and_then(Value::as_array) {
            let filtered: Vec<Value> = if require_url {
                imgs.iter()
                    .filter(|im| {
                        im.is_object()
                            && im
                                .get("url")
                                .map(crate::paper_tools::py_truthy)
                                .unwrap_or(false)
                    })
                    .cloned()
                    .collect()
            } else {
                imgs.clone()
            };
            return Ok(json!({
                "valid": true,
                "is_legacy_list": false,
                "images": filtered,
            }));
        }
    }

    Ok(json!({
        "valid": false,
        "is_legacy_list": false,
        "images": [],
    }))
}

/// Op: `build_figure_entry`
pub fn build_figure_entry(payload: &Value) -> PaperResult<Value> {
    let phash = payload.get("phash").and_then(Value::as_str).unwrap_or("");
    let index = payload.get("index").and_then(Value::as_u64).unwrap_or(1);
    let page_index = payload
        .get("page_index")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let img = payload.get("img").unwrap_or(&Value::Null);

    let media_type = img.get("mediaType").and_then(Value::as_str).unwrap_or("");
    let ext = if media_type.contains("jpeg") {
        ".jpg"
    } else {
        ".png"
    };
    let page_for_name = img
        .get("page")
        .and_then(Value::as_i64)
        .unwrap_or(page_index + 1);
    let fname = format!("fig_{index:02}_p{page_for_name}{ext}");
    let entry = json!({
        "url": format!("/api/paper/images/{phash}/{fname}"),
        "caption": img.get("caption").and_then(Value::as_str).unwrap_or(""),
        "page": img.get("page").cloned().unwrap_or(Value::Null),
        "source": img.get("source").and_then(Value::as_str).unwrap_or(""),
        "width": img.get("width").cloned().unwrap_or(Value::Null),
        "height": img.get("height").cloned().unwrap_or(Value::Null),
    });

    Ok(json!({
        "fname": fname,
        "entry": entry,
    }))
}

fn html_escape_py(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            c => out.push(c),
        }
    }
    out
}

fn stash_inline_single_dollar(
    input: &str,
    prefix: &str,
    suffix: &str,
    stashed: &mut Vec<String>,
) -> String {
    // Matches r"\$(?!\$)((?:[^$\\\n|]|\\.)+?)\$(?!\$)" without lookahead.
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    while i < len {
        if bytes[i] == b'$' && bytes.get(i + 1) != Some(&b'$') {
            // Scan inner body: one or more ([^$\\\n|] | \.) where . != \n
            let mut j = i + 1;
            let mut found_end: Option<usize> = None;
            while j < len {
                let b = bytes[j];
                if b == b'\n' || b == b'|' {
                    break;
                }
                if b == b'\\' {
                    if j + 1 < len && bytes[j + 1] != b'\n' {
                        let next_ch = input[j + 1..].chars().next().expect("utf8");
                        j += 1 + next_ch.len_utf8();
                        continue;
                    }
                    break;
                }
                if b == b'$' {
                    if j > i + 1 && bytes.get(j + 1) != Some(&b'$') {
                        found_end = Some(j + 1);
                    }
                    break;
                }
                let ch = input[j..].chars().next().expect("utf8");
                j += ch.len_utf8();
            }
            if let Some(end) = found_end {
                let idx = stashed.len();
                stashed.push(html_escape_py(&input[i..end]));
                out.push_str(&format!("{prefix}{idx}{suffix}"));
                i = end;
                continue;
            }
        }
        let ch = input[i..].chars().next().expect("utf8");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn math_display_dollar_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)\$\$.+?\$\$").expect("valid $$ regex"))
}

fn math_display_bracket_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)\\\[.+?\\\]").expect("valid \\[ regex"))
}

fn math_inline_paren_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\\(.+?\\\)").expect("valid \\( regex"))
}

/// Op: `stash_report_math`
pub fn stash_report_math(payload: &Value) -> PaperResult<Value> {
    let source = payload.get("source").and_then(Value::as_str).unwrap_or("");
    let prefix = payload
        .get("placeholder_prefix")
        .and_then(Value::as_str)
        .unwrap_or("\x02TOFU_MATH_");
    let suffix = payload
        .get("placeholder_suffix")
        .and_then(Value::as_str)
        .unwrap_or("\x03");

    let mut stashed: Vec<String> = Vec::new();
    let replace_with = |re: &Regex, text: &str, stashed: &mut Vec<String>| -> String {
        let mut out = String::with_capacity(text.len());
        let mut last = 0usize;
        for m in re.find_iter(text) {
            out.push_str(&text[last..m.start()]);
            let idx = stashed.len();
            stashed.push(html_escape_py(m.as_str()));
            out.push_str(&format!("{prefix}{idx}{suffix}"));
            last = m.end();
        }
        out.push_str(&text[last..]);
        out
    };

    let s1 = replace_with(math_display_dollar_re(), source, &mut stashed);
    let s2 = replace_with(math_display_bracket_re(), &s1, &mut stashed);
    let s3 = stash_inline_single_dollar(&s2, prefix, suffix, &mut stashed);
    let s4 = replace_with(math_inline_paren_re(), &s3, &mut stashed);

    Ok(json!({
        "protected_text": s4,
        "stashed": stashed,
    }))
}

#[cfg(test)]
mod deep_pass2_tests {
    use super::*;

    #[test]
    fn clean_title_and_stash_math() {
        let cleaned = clean_and_normalize_report_body(&json!({
            "text": "Let me compile this.\n\n## TL;DR\nBody text.",
            "normalize_markdown": false,
        }))
        .unwrap();
        assert_eq!(cleaned["text"], "## TL;DR\nBody text.");
        assert!(cleaned["stripped_preamble_chars"].as_u64().unwrap() > 0);

        let titled = apply_report_title_heading(&json!({
            "text": "# arXiv:2501.00001\n\n## TL;DR\nBody",
            "stored_title": "Real Paper Title",
        }))
        .unwrap();
        assert_eq!(titled["action"], "replaced_placeholder");
        assert!(titled["text"]
            .as_str()
            .unwrap()
            .starts_with("# Real Paper Title\n"));

        let stashed = stash_report_math(&json!({
            "source": "Look at $a < b$ and $$x^2$$ and | $1 | $2 |",
            "placeholder_prefix": "{{M:",
            "placeholder_suffix": "}}",
        }))
        .unwrap();
        let arr = stashed["stashed"].as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0], "$$x^2$$");
        assert_eq!(arr[1], "$a &lt; b$");
        assert!(stashed["protected_text"]
            .as_str()
            .unwrap()
            .contains("| $1 | $2 |"));
    }

    #[test]
    fn stash_math_brackets_escaped_dollars_and_figure_manifest_validation() {
        let stashed = stash_report_math(&json!({
            "source": r"Cost is 5 USD, inline \(x & y\), display \[a > b\], plus $z + \$1$.",
            "placeholder_prefix": "<M:",
            "placeholder_suffix": ">",
        }))
        .unwrap();
        let arr = stashed["stashed"].as_array().unwrap();
        assert_eq!(arr.len(), 3);
        assert_eq!(arr[0], r"\[a &gt; b\]");
        assert_eq!(arr[1], r"$z + \$1$");
        assert_eq!(arr[2], r"\(x &amp; y\)");
        assert!(stashed["protected_text"]
            .as_str()
            .unwrap()
            .contains("Cost is 5 USD, inline <M:2>, display <M:0>, plus <M:1>."));

        // Figure manifest rejects legacy array, incomplete, wrong version, and filters missing URLs when required.
        let legacy = validate_figure_manifest(&json!({"data": []})).unwrap();
        assert_eq!(legacy["valid"], false);
        assert_eq!(legacy["is_legacy_list"], true);

        let valid = validate_figure_manifest(&json!({
            "data": {
                "version": 8,
                "complete": true,
                "selection": {"max_images": null},
                "images": [
                    {"id": "f1", "url": "/img/f1.png"},
                    {"id": "f2", "url": ""}
                ]
            },
            "expected_version": 8,
            "require_url": true,
        }))
        .unwrap();
        assert_eq!(valid["valid"], true);
        assert_eq!(valid["images"].as_array().unwrap().len(), 1);
        assert_eq!(valid["images"][0]["id"], "f1");

        let wrong_ver = validate_figure_manifest(&json!({
            "data": {"version": 7, "complete": true, "selection": {"max_images": null}, "images": []},
            "expected_version": 8,
        }))
        .unwrap();
        assert_eq!(wrong_ver["valid"], false);
    }
}
