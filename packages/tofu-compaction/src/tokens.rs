//! Token estimation, image dimension probing, overflow parsing & context limits (`_tokens`).

use std::collections::VecDeque;
use std::sync::OnceLock;

use base64::Engine as _;
use regex::Regex;
use serde_json::{json, Value};

use crate::common::{estimate_audio_tokens, estimate_msg_tokens, image_block_tokens, sha256_hex};

pub const AUDIO_TOKEN_CACHE_SIZE: usize = 32;
pub const AUDIO_TOKENS_PER_SECOND: f64 = 10.0;

/// Bounded 32-entry LRU cache for audio token estimates (matches `_tokens._audio_token_cache`).
#[derive(Default)]
pub struct AudioTokenCache {
    entries: VecDeque<(String, usize)>,
}

fn extract_audio_payload(block: &Value) -> &str {
    let Some(obj) = block.as_object() else {
        return "";
    };
    if let Some(inner) = obj.get("input_audio").and_then(Value::as_object) {
        return inner.get("data").and_then(Value::as_str).unwrap_or("");
    }
    if let Some(url) = obj.get("audio_url").and_then(Value::as_str) {
        if url
            .as_bytes()
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"data:"))
        {
            if let Some((_, data)) = url.split_once(',') {
                return data;
            }
        }
    }
    ""
}

impl AudioTokenCache {
    pub fn estimate(&mut self, block: &Value) -> usize {
        let payload = extract_audio_payload(block);
        if payload.is_empty() {
            return 0;
        }
        let key = sha256_hex(payload.as_bytes());
        if let Some(pos) = self.entries.iter().position(|(k, _)| k == &key) {
            if let Some(entry) = self.entries.remove(pos) {
                let val = entry.1;
                self.entries.push_back(entry);
                return val;
            }
        }
        let val = estimate_audio_tokens(block);
        self.entries.push_back((key, val));
        while self.entries.len() > AUDIO_TOKEN_CACHE_SIZE {
            self.entries.pop_front();
        }
        val
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

pub const DEFAULT_CONTEXT_LIMIT: i64 = 1_000_000;
pub const OUTPUT_RESERVE: i64 = 128_000;
pub const COMPACTION_RESERVE: i64 = 8_000;
pub const SUMMARY_TRIGGER_RATIO: f64 = 0.90;
pub const MIN_USABLE_RATIO: f64 = 0.7;
pub const COMPACTION_CADENCE_MAX_GAPS: usize = 8;
pub const COMPACTION_CADENCE_MAX_PAYBACK_ROUNDS: f64 = 6.0;
pub const AUTO_COMPACT_MIN_PAYBACK_ROUNDS: f64 = 1.0;

const CLAUDE_IMAGE_MAX_EDGE_PX: f64 = 1568.0;
const CLAUDE_IMAGE_MAX_PIXELS: f64 = 1_150_000.0;
const CLAUDE_IMAGE_PIXELS_PER_TOKEN: f64 = 750.0;

fn is_jpeg_sof_marker(marker: u8) -> bool {
    (0xC0..0xD0).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC)
}

/// Read `(width, height)` from a base64 image data URL header (PNG/GIF/WebP/JPEG).
pub fn data_url_image_size(url: &str) -> Option<(u32, u32)> {
    if !url.starts_with("data:") {
        return None;
    }
    let comma = url.find(',')?;
    if !url[..comma].contains(";base64") {
        return None;
    }
    let b64_bytes = url.as_bytes().get(comma + 1..)?;

    let read_bytes = |offset: usize, size: usize| -> Vec<u8> {
        let first = (offset / 3).saturating_mul(4);
        let last = offset.saturating_add(size).div_ceil(3).saturating_mul(4);
        if first >= b64_bytes.len() {
            return Vec::new();
        }
        let end = last.min(b64_bytes.len());
        // Filter raw ASCII bytes directly so multi-byte UTF-8 payloads can never
        // panic on non-char-boundary slicing.
        let cleaned: Vec<u8> = b64_bytes[first..end]
            .iter()
            .copied()
            .filter(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
            .collect();
        let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(&cleaned) else {
            return Vec::new();
        };
        let sub_start = offset % 3;
        if sub_start >= raw.len() {
            return Vec::new();
        }
        let sub_end = sub_start.saturating_add(size).min(raw.len());
        raw[sub_start..sub_end].to_vec()
    };

    let head = read_bytes(0, 30);
    let mut size: Option<(u32, u32)> = None;

    if head.len() >= 24 && &head[..8] == b"\x89PNG\r\n\x1a\n" && &head[12..16] == b"IHDR" {
        let w = u32::from_be_bytes([head[16], head[17], head[18], head[19]]);
        let h = u32::from_be_bytes([head[20], head[21], head[22], head[23]]);
        size = Some((w, h));
    } else if head.len() >= 10 && (&head[..6] == b"GIF87a" || &head[..6] == b"GIF89a") {
        let w = u16::from_le_bytes([head[6], head[7]]) as u32;
        let h = u16::from_le_bytes([head[8], head[9]]) as u32;
        size = Some((w, h));
    } else if head.len() >= 25 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        let chunk = &head[12..16];
        if chunk == b"VP8X" && head.len() >= 30 {
            let w = 1 + (head[24] as u32 | ((head[25] as u32) << 8) | ((head[26] as u32) << 16));
            let h = 1 + (head[27] as u32 | ((head[28] as u32) << 8) | ((head[29] as u32) << 16));
            size = Some((w, h));
        } else if chunk == b"VP8L" && head.len() >= 25 {
            let bits = u32::from_le_bytes([head[21], head[22], head[23], head[24]]);
            let w = (bits & 0x3FFF) + 1;
            let h = ((bits >> 14) & 0x3FFF) + 1;
            size = Some((w, h));
        } else if chunk == b"VP8 " && head.len() >= 30 {
            let w = (u16::from_le_bytes([head[26], head[27]]) & 0x3FFF) as u32;
            let h = (u16::from_le_bytes([head[28], head[29]]) & 0x3FFF) as u32;
            size = Some((w, h));
        }
    } else if head.len() >= 2 && head[0] == 0xFF && head[1] == 0xD8 {
        let mut offset = 2usize;
        let max_offset = (b64_bytes.len() / 4).saturating_mul(3).saturating_add(3);
        while size.is_none() && offset < max_offset {
            let segment = read_bytes(offset, 9);
            if segment.len() < 4 || segment[0] != 0xFF {
                return None;
            }
            if segment[1] == 0xFF {
                // Skip contiguous JPEG 0xFF fill-byte runs in batches to avoid
                // O(N) single-byte decode loops on crafted headers.
                let mut skip = segment.iter().skip(1).take_while(|&&b| b == 0xFF).count();
                if skip == segment.len() - 1 {
                    let probe = read_bytes(offset, 256);
                    skip = probe.iter().skip(1).take_while(|&&b| b == 0xFF).count();
                    if skip == 0 {
                        return None;
                    }
                }
                offset = offset.checked_add(skip)?;
                continue;
            }
            let marker = segment[1];
            if is_jpeg_sof_marker(marker) {
                if segment.len() < 9 {
                    return None;
                }
                let h = u16::from_be_bytes([segment[5], segment[6]]) as u32;
                let w = u16::from_be_bytes([segment[7], segment[8]]) as u32;
                size = Some((w, h));
            } else {
                let length = u16::from_be_bytes([segment[2], segment[3]]) as usize;
                if marker == 0xD9 || marker == 0xDA || length < 2 {
                    return None;
                }
                offset = offset.checked_add(2 + length)?;
            }
        }
    }

    match size {
        Some((w, h)) if w > 0 && h > 0 => Some((w, h)),
        _ => None,
    }
}

pub fn claude_image_tokens_from_url(url: &str) -> Option<usize> {
    let (w, h) = data_url_image_size(url)?;
    let wf = w as f64;
    let hf = h as f64;
    let scale = 1.0_f64
        .min(CLAUDE_IMAGE_MAX_EDGE_PX / wf.max(hf))
        .min((CLAUDE_IMAGE_MAX_PIXELS / (wf * hf)).sqrt());
    let raw = (wf * hf * scale * scale / CLAUDE_IMAGE_PIXELS_PER_TOKEN).ceil();
    Some((raw as usize).max(1))
}

pub fn claude_image_tokens(block: &Value, is_claude_model: bool) -> Option<usize> {
    if !is_claude_model {
        return None;
    }
    let url = match block.as_object()?.get("image_url")? {
        Value::Object(u) => u.get("url")?.as_str()?,
        Value::String(s) => s.as_str(),
        _ => return None,
    };
    claude_image_tokens_from_url(url)
}

pub fn estimate_msg_tokens_for_model(msg: &Value, is_claude_model: bool) -> usize {
    let mut tokens = estimate_msg_tokens(msg) as isize;
    if !is_claude_model {
        return tokens.max(0) as usize;
    }
    if let Some(mobj) = msg.as_object() {
        for field in ["content", "reasoning_content"] {
            if let Some(arr) = mobj.get(field).and_then(Value::as_array) {
                for block in arr {
                    if block
                        .as_object()
                        .and_then(|b| b.get("type"))
                        .and_then(Value::as_str)
                        == Some("image_url")
                    {
                        if let Some(billed) = claude_image_tokens(block, true) {
                            tokens += billed as isize - image_block_tokens(block) as isize;
                        }
                    }
                }
            }
        }
    }
    tokens.max(0) as usize
}

fn prompt_too_long_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(\d[\d,]*)\s*tokens?\s*(?:>|exceeds?|greater than)?\s*(\d[\d,]*)?\s*(?:maximum|limit)?")
            .expect("valid regex")
    })
}

fn stated_max_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:maximum\s+context\s+length\s+is|context\s+length\s+is|maximum\s+(?:is|of)|max(?:imum)?\s+tokens?\s+(?:is|of)?)\s*(\d[\d,]*)")
            .expect("valid regex")
    })
}

fn stated_max_trailing_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)>\s*(\d[\d,]*)\s*(?:tokens?\s*)?(?:maximum|limit)").expect("valid regex")
    })
}

fn requested_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)(?:you\s+)?requested\s+(\d[\d,]*)").expect("valid regex"))
}

fn coerce_overflow_num(s: &str) -> Option<i64> {
    let cleaned = s.replace(',', "");
    let n: i64 = cleaned.parse().ok()?;
    if n > 0 && n < 50_000_000 {
        Some(n)
    } else {
        None
    }
}

pub fn parse_context_overflow(error_text: &str) -> (Option<i64>, Option<i64>) {
    if error_text.is_empty() {
        return (None, None);
    }
    let mut stated_max = stated_max_re()
        .captures(error_text)
        .and_then(|c| c.get(1))
        .and_then(|m| coerce_overflow_num(m.as_str()));
    if stated_max.is_none() {
        stated_max = stated_max_trailing_re()
            .captures(error_text)
            .and_then(|c| c.get(1))
            .and_then(|m| coerce_overflow_num(m.as_str()));
    }

    let mut requested = requested_re()
        .captures(error_text)
        .and_then(|c| c.get(1))
        .and_then(|m| coerce_overflow_num(m.as_str()));
    if requested.is_none() {
        requested = prompt_too_long_re()
            .captures(error_text)
            .and_then(|c| c.get(1))
            .and_then(|m| coerce_overflow_num(m.as_str()));
    }
    (requested, stated_max)
}

pub fn usable_context(context_limit: i64, output_reserve: i64, compaction_reserve: i64) -> i64 {
    let raw = context_limit
        .saturating_sub(output_reserve)
        .saturating_sub(compaction_reserve);
    let floor = ((context_limit as f64) * MIN_USABLE_RATIO) as i64;
    raw.max(floor).max(0)
}

pub fn build_context_policy(
    default_limit: i64,
    output_reserve: i64,
    compaction_reserve: i64,
    summary_trigger_ratio: f64,
) -> Value {
    json!({
        "runtime_fallback_limit": default_limit,
        "default_limit": null,
        "output_reserve": output_reserve,
        "compaction_reserve": compaction_reserve,
        "summary_trigger_ratio": summary_trigger_ratio,
        "working_set_tokens": 0,
        "min_usable_ratio": MIN_USABLE_RATIO,
    })
}

fn parse_int_tolerant(v: Option<&Value>) -> Option<i64> {
    let val = v?;
    match val {
        Value::Null => None,
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => n.as_i64().or_else(|| {
            n.as_f64()
                .filter(|f| f.is_finite())
                .map(|f| f.trunc() as i64)
        }),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

pub type CadenceUpdate = (Option<i64>, Option<i64>, Option<Vec<i64>>);

/// Pure cadence update calculation for `_record_compaction_cadence`.
/// Returns `(gap, new_last_round, new_gaps)` when state changes, or `None` if invalid.
pub fn compute_compaction_cadence_update(
    previous_last_round: Option<&Value>,
    existing_gaps: Option<&Value>,
    current_round: Option<&Value>,
) -> Option<CadenceUpdate> {
    let round_num = parse_int_tolerant(current_round)?;
    if round_num < 0 {
        return None;
    }
    let previous = parse_int_tolerant(previous_last_round);
    let mut gap = None;
    let mut updated_gaps = None;
    if let Some(prev) = previous {
        if round_num > prev {
            let g = round_num - prev;
            gap = Some(g);
            let mut gaps: Vec<i64> = existing_gaps
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| parse_int_tolerant(Some(x)))
                        .collect()
                })
                .unwrap_or_default();
            gaps.push(g);
            if gaps.len() > COMPACTION_CADENCE_MAX_GAPS {
                let drop_n = gaps.len() - COMPACTION_CADENCE_MAX_GAPS;
                gaps.drain(0..drop_n);
            }
            updated_gaps = Some(gaps);
        }
    }
    let new_last = if previous.is_none() || previous.is_some_and(|p| round_num > p) {
        Some(round_num)
    } else {
        None
    };
    Some((gap, new_last, updated_gaps))
}

pub fn observed_compaction_cadence_payback_horizon(
    raw_gaps: Option<&Value>,
    previous_last_round: Option<&Value>,
    current_round: Option<&Value>,
    remaining_api_rounds: Option<&Value>,
    min_payback_rounds: f64,
) -> f64 {
    let minimum = min_payback_rounds.max(0.0);
    let round_num = parse_int_tolerant(current_round).unwrap_or(0).max(0);
    let mut observations: Vec<i64> = Vec::new();
    if let Some(arr) = raw_gaps.and_then(Value::as_array) {
        let start = arr.len().saturating_sub(4);
        for item in &arr[start..] {
            if let Some(g) = parse_int_tolerant(Some(item)) {
                if g > 0 {
                    observations.push(g);
                }
            }
        }
    }
    if let Some(prev) = parse_int_tolerant(previous_last_round) {
        if round_num > prev {
            observations.push(round_num - prev);
        }
    }
    let mut horizon = minimum;
    if let Some(&min_obs) = observations.iter().min() {
        horizon = minimum.max(COMPACTION_CADENCE_MAX_PAYBACK_ROUNDS.min(min_obs as f64));
    }
    if let Some(rem) = parse_int_tolerant(remaining_api_rounds) {
        let rem_nonneg = rem.max(0) as f64;
        horizon = horizon.min(minimum.max(rem_nonneg));
    }
    horizon
}

pub fn compaction_trigger_threshold(
    context_limit: i64,
    output_reserve: i64,
    compaction_reserve: i64,
    summary_trigger_ratio: f64,
    coordinator_working_set: i64,
    pricing_tier_ceiling: i64,
) -> (i64, i64, i64) {
    let usable = usable_context(context_limit, output_reserve, compaction_reserve);
    let window_threshold = ((usable as f64) * summary_trigger_ratio) as i64;
    let mut candidates = Vec::new();
    for val in [coordinator_working_set, pricing_tier_ceiling] {
        if val > 0 && val < window_threshold {
            candidates.push(val);
        }
    }
    if let Some(&ws) = candidates.iter().min() {
        (ws, window_threshold, ws)
    } else {
        (window_threshold, window_threshold, 0)
    }
}
