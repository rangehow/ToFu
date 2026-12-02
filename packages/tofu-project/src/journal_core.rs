//! Pure-Rust project journal parsing, injection budgeting, and rotation planning
//! (`lib/project_mod/journal.py`).

use regex::Regex;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::OnceLock;

const HEADER_CAP: usize = 2_000;
const TITLE_CAP: usize = 160;

fn entry_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^### ").expect("entry regex"))
}

fn date_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(\d{4})-(\d{2})-\d{2}").expect("date regex"))
}

pub fn split_entries(text: &str) -> (String, Vec<String>) {
    let starts: Vec<usize> = entry_re().find_iter(text).map(|m| m.start()).collect();
    if starts.is_empty() {
        return (text.to_owned(), Vec::new());
    }
    let header = text[..starts[0]].to_owned();
    let mut entries = Vec::with_capacity(starts.len());
    for i in 0..starts.len() {
        let start = starts[i];
        let end = if i + 1 < starts.len() {
            starts[i + 1]
        } else {
            text.len()
        };
        entries.push(text[start..end].to_owned());
    }
    (header, entries)
}

pub fn partition_by_budget(entries: &[String], max_bytes: usize) -> (Vec<String>, Vec<String>) {
    let mut total = 0usize;
    for (i, entry) in entries.iter().enumerate() {
        let b = entry.len();
        if i > 0 && total + b > max_bytes {
            return (entries[..i].to_vec(), entries[i..].to_vec());
        }
        total += b;
    }
    (entries.to_vec(), Vec::new())
}

pub fn entry_title(entry: &str) -> String {
    let first = entry.lines().next().unwrap_or("");
    let trimmed = first.trim_start_matches('#').trim();
    trimmed.chars().take(TITLE_CAP).collect()
}

pub fn month_of(entry: &str) -> String {
    let first = entry.lines().next().unwrap_or("");
    if let Some(caps) = date_re().captures(first) {
        format!("{}-{}", &caps[1], &caps[2])
    } else {
        "undated".to_owned()
    }
}

pub fn build_injection(text: &str, recent_bytes: usize, index_max: usize) -> String {
    let (header, entries) = split_entries(text);
    if entries.is_empty() {
        return text.trim().to_owned();
    }
    let (recent, older) = partition_by_budget(&entries, recent_bytes);
    let mut parts: Vec<String> = Vec::new();
    let h = header.trim();
    if !h.is_empty() {
        parts.push(h.chars().take(HEADER_CAP).collect());
    }
    parts.push(recent.concat().trim_end().to_owned());
    if !older.is_empty() {
        let mut idx = vec![
            String::new(),
            format!(
                "<!-- The {} older entries below are shown as an INDEX only \
(title + date). Their full text is still in JOURNAL.md on disk and in \
.tofu/journal-archive/*.md \u{2014} grep the file or read_files the specific \
lines to expand any of them. -->",
                older.len()
            ),
        ];
        for e in older.iter().take(index_max) {
            idx.push(format!("- {}", entry_title(e)));
        }
        if older.len() > index_max {
            idx.push(format!(
                "- \u{2026} and {} more older entries (see JOURNAL.md / .tofu/journal-archive/)",
                older.len() - index_max
            ));
        }
        parts.push(idx.join("\n"));
    }
    parts.join("\n\n").trim().to_owned()
}

pub fn plan_rotation(text: &str, threshold: usize, keep_bytes: usize) -> Option<Value> {
    if text.len() < threshold {
        return None;
    }
    let (header, entries) = split_entries(text);
    let (keep, archive) = partition_by_budget(&entries, keep_bytes);
    if archive.is_empty() {
        return None;
    }
    let mut by_month: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for e in &archive {
        by_month.entry(month_of(e)).or_default().push(e.clone());
    }
    let mut new_text = format!("{header}{}", keep.concat());
    if !new_text.ends_with('\n') {
        new_text.push('\n');
    }
    let archive_map: serde_json::Map<String, Value> =
        by_month.into_iter().map(|(m, es)| (m, json!(es))).collect();
    Some(json!({
        "archived_count": archive.len(),
        "by_month": archive_map,
        "new_text": new_text,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_injection_and_rotation() {
        let txt = "# Journal\n\n### 2026-11-02 Second\nbody2\n\n### 2026-10-15 First\nbody1\n";
        let (h, es) = split_entries(txt);
        assert_eq!(h, "# Journal\n\n");
        assert_eq!(es.len(), 2);
        assert_eq!(month_of(&es[0]), "2026-11");
        assert_eq!(month_of(&es[1]), "2026-10");
        let inj = build_injection(txt, 30, 10);
        assert!(inj.contains("Second"));
        assert!(inj.contains("- 2026-10-15 First"));
        let plan = plan_rotation(txt, 20, 30).unwrap();
        assert_eq!(plan["archived_count"], 1);
    }
}
