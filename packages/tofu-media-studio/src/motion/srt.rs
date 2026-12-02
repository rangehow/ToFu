use crate::common::{py_round_i64, RpcError};
use crate::slides::pptd::py_repr_str;
use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;

fn ts_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(\d{1,2}):(\d{2}):(\d{2})[,.](\d{1,3})\s*-->\s*(\d{1,2}):(\d{2}):(\d{2})[,.](\d{1,3})",
        )
        .expect("valid regex")
    })
}

fn single_ts_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*(\d{1,2}):(\d{2}):(\d{2})[,.](\d{1,3})\s*$").expect("valid regex")
    })
}

fn blank_sep_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\n\s*\n").expect("valid regex"))
}

fn parts_to_seconds(h: &str, m: &str, s: &str, ms: &str) -> f64 {
    let mut padded = ms.to_string();
    while padded.len() < 3 {
        padded.push('0');
    }
    let millis: u64 = padded[..3].parse().unwrap_or(0);
    let hh: u64 = h.parse().unwrap_or(0);
    let mm: u64 = m.parse().unwrap_or(0);
    let ss: u64 = s.parse().unwrap_or(0);
    (hh * 3600 + mm * 60 + ss) as f64 + (millis as f64) / 1000.0
}

pub fn parse_timestamp(ts: &str) -> Result<f64, RpcError> {
    let Some(cap) = single_ts_re().captures(ts) else {
        return Err(RpcError::value_error(format!(
            "invalid SRT timestamp: {}",
            py_repr_str(ts)
        )));
    };
    Ok(parts_to_seconds(&cap[1], &cap[2], &cap[3], &cap[4]))
}

pub fn format_timestamp(seconds: f64) -> String {
    let clamped = if seconds < 0.0 { 0.0 } else { seconds };
    let total_ms = py_round_i64(clamped * 1000.0).max(0);
    let h = total_ms / 3_600_000;
    let rem = total_ms % 3_600_000;
    let m = rem / 60_000;
    let rem = rem % 60_000;
    let s = rem / 1000;
    let ms = rem % 1000;
    format!("{h:02}:{m:02}:{s:02},{ms:03}")
}

#[derive(Clone, Debug)]
pub struct SrtEntry {
    pub index: usize,
    pub start: f64,
    pub end: f64,
    pub text: String,
}

impl SrtEntry {
    pub fn to_value(&self) -> Value {
        json!({
            "index": self.index,
            "start": self.start,
            "end": self.end,
            "text": self.text,
        })
    }
}

pub fn parse_srt(text: &str) -> (Vec<SrtEntry>, usize) {
    if text.is_empty() {
        return (Vec::new(), 0);
    }
    let cleaned = text
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let mut entries: Vec<SrtEntry> = Vec::new();
    let mut skipped = 0usize;

    for raw_block in blank_sep_re().split(&cleaned) {
        let block = raw_block.trim_matches('\n');
        if block.trim().is_empty() {
            continue;
        }
        let lines: Vec<&str> = block.split('\n').collect();
        let mut ts_line_idx = None;
        let mut caps_opt = None;
        for (i, ln) in lines.iter().take(3).enumerate() {
            if let Some(c) = ts_re().captures(ln) {
                ts_line_idx = Some(i);
                caps_opt = Some(c);
                break;
            }
        }
        let (Some(idx), Some(cap)) = (ts_line_idx, caps_opt) else {
            skipped += 1;
            continue;
        };
        let start = parts_to_seconds(&cap[1], &cap[2], &cap[3], &cap[4]);
        let end = parts_to_seconds(&cap[5], &cap[6], &cap[7], &cap[8]);
        if end <= start {
            skipped += 1;
            continue;
        }
        let body = lines[idx + 1..]
            .iter()
            .map(|ln| ln.trim())
            .filter(|ln| !ln.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        entries.push(SrtEntry {
            index: entries.len() + 1,
            start,
            end,
            text: body,
        });
    }
    entries.sort_by(|a, b| a.start.total_cmp(&b.start));
    for (i, e) in entries.iter_mut().enumerate() {
        e.index = i + 1;
    }
    (entries, skipped)
}

pub fn total_span(entries: &[Value]) -> (f64, f64) {
    if entries.is_empty() {
        return (0.0, 0.0);
    }
    let first_start = entries[0]
        .get("start")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let last_end = entries
        .iter()
        .filter_map(|e| e.get("end").and_then(Value::as_f64))
        .fold(f64::NEG_INFINITY, f64::max);
    let end = if last_end.is_finite() { last_end } else { 0.0 };
    (first_start, end)
}
