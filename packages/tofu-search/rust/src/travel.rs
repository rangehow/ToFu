//! Deterministic travel slot extraction, FlyAI HMAC-SHA256 signing & formatting,
//! RollingGo airport matching & formatting, and vertical streamable-HTTP MCP
//! envelope/SSE helpers.
//!
//! Pure Rust, `#![forbid(unsafe_code)]`.

use chrono::{Datelike, Days, NaiveDate};
use sha2::{Digest, Sha256};

use crate::json_lite::{self, JsonValue};

// ═══════════════════════════════════════════════════════
//  SHA-256 + HMAC-SHA256 + Base64url (no pad)
// ═══════════════════════════════════════════════════════

pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

pub use tofu_bytes_util::sha256_hex;

pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        let hashed = sha256_bytes(key);
        k[..32].copy_from_slice(&hashed);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0u8; 64];
    let mut opad = [0u8; 64];
    for i in 0..64 {
        ipad[i] = k[i] ^ 0x36;
        opad[i] = k[i] ^ 0x5c;
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

pub fn base64url_nopad(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((input.len() * 4).div_ceil(3));
    let mut i = 0;
    while i + 3 <= input.len() {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8) | (input[i + 2] as u32);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push(TABLE[(n & 63) as usize] as char);
        i += 3;
    }
    let rem = input.len() - i;
    if rem == 1 {
        let n = (input[i] as u32) << 16;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
    } else if rem == 2 {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
    }
    out
}

// ═══════════════════════════════════════════════════════
//  Travel slot extraction (port of travel_slots)
// ═══════════════════════════════════════════════════════

const FLIGHT_CUES: &[&str] = &[
    "机票", "航班", "飞机", "飞", "航线", "flight", "flights", "airfare", "fly", "flying",
    "airline",
];
const HOTEL_CUES: &[&str] = &[
    "酒店",
    "住宿",
    "宾馆",
    "民宿",
    "客栈",
    "住",
    "hotel",
    "hotels",
    "stay",
    "accommodation",
    "lodging",
    "resort",
];
const FLIGHT_STRONG: &[&str] = &["机票", "航班", "flight", "flights", "airfare", "airline"];
const HOTEL_STRONG: &[&str] = &[
    "酒店",
    "住宿",
    "宾馆",
    "民宿",
    "客栈",
    "hotel",
    "hotels",
    "accommodation",
    "lodging",
];
const ROUND_TRIP_CUES: &[&str] = &[
    "往返",
    "来回",
    "双程",
    "round trip",
    "round-trip",
    "roundtrip",
    "return",
];
const CABINS: &[(&str, &[&str])] = &[
    ("ECONOMY", &["经济舱", "经济", "economy", "coach"]),
    (
        "PREMIUM_ECONOMY",
        &[
            "超级经济舱",
            "豪华经济舱",
            "premium economy",
            "premium-economy",
        ],
    ),
    ("BUSINESS", &["商务舱", "商务", "business"]),
    ("FIRST", &["头等舱", "头等", "first class", "first-class"]),
];
const WEEKDAYS: &[(&str, u32)] = &[
    ("周一", 0),
    ("星期一", 0),
    ("monday", 0),
    ("周二", 1),
    ("星期二", 1),
    ("tuesday", 1),
    ("周三", 2),
    ("星期三", 2),
    ("wednesday", 2),
    ("周四", 3),
    ("星期四", 3),
    ("thursday", 3),
    ("周五", 4),
    ("星期五", 4),
    ("friday", 4),
    ("周六", 5),
    ("星期六", 5),
    ("saturday", 5),
    ("周日", 6),
    ("周天", 6),
    ("星期日", 6),
    ("星期天", 6),
    ("sunday", 6),
];
const PLACE_TYPE_CUES: &[(&str, &[&str])] = &[
    (
        "景点",
        &[
            "外滩",
            "西湖",
            "故宫",
            "天安门",
            "迪士尼",
            "兵马俑",
            "景点",
            "公园",
            "广场",
            "塔",
            "寺",
            "湖",
            "山",
            "海滩",
            "古城",
        ],
    ),
    ("机场", &["机场", "airport"]),
    ("火车站", &["火车站", "高铁站", "station"]),
];
const STOPWORDS_PLACE: &[&str] = &[
    "的", "附近", "周边", "一带", "区域", "near", "nearby", "around", "in", "at",
];
const NON_PLACE: &[&str] = &[
    "以上",
    "以下",
    "左右",
    "附近",
    "周边",
    "一带",
    "区域",
    "星级",
    "入住",
    "预订",
    "推荐",
    "帮我",
    "找个",
    "搜一下",
    "价格",
    "便宜",
];

fn is_cjk(c: char) -> bool {
    ('\u{4e00}'..='\u{9fff}').contains(&c)
}

fn cn_num(c: char) -> Option<i64> {
    match c {
        '一' => Some(1),
        '两' | '二' => Some(2),
        '三' => Some(3),
        '四' => Some(4),
        '五' => Some(5),
        '六' => Some(6),
        '七' => Some(7),
        '八' => Some(8),
        '九' => Some(9),
        '十' => Some(10),
        _ => None,
    }
}

fn has_any(text: &str, cues: &[&str]) -> bool {
    let low = text.to_lowercase();
    cues.iter().any(|c| low.contains(c))
}

pub fn looks_like_flight(q: &str) -> bool {
    if has_any(q, FLIGHT_STRONG) {
        return true;
    }
    let chars: Vec<char> = q.chars().collect();
    let n = chars.len();
    for i in 0..n {
        if chars[i] == '飞' {
            let mut left = i;
            while left > 0 && chars[left - 1].is_whitespace() {
                left -= 1;
            }
            let mut l_cjk = 0;
            while left > 0 && is_cjk(chars[left - 1]) {
                left -= 1;
                l_cjk += 1;
            }
            let mut right = i + 1;
            while right < n && chars[right].is_whitespace() {
                right += 1;
            }
            let mut r_cjk = 0;
            while right < n && is_cjk(chars[right]) {
                right += 1;
                r_cjk += 1;
            }
            if l_cjk >= 2 && r_cjk >= 2 {
                return true;
            }
        }
    }
    false
}

pub fn looks_like_hotel(q: &str) -> bool {
    if has_any(q, HOTEL_STRONG) {
        return true;
    }
    // 住\s*\d+\s*晚
    let chars: Vec<char> = q.chars().collect();
    let n = chars.len();
    for i in 0..n {
        if chars[i] == '住' {
            let mut j = i + 1;
            while j < n && chars[j].is_whitespace() {
                j += 1;
            }
            let d_start = j;
            while j < n && chars[j].is_ascii_digit() {
                j += 1;
            }
            if j > d_start {
                while j < n && chars[j].is_whitespace() {
                    j += 1;
                }
                if j < n && chars[j] == '晚' {
                    return true;
                }
            }
        }
    }
    let low = q.to_lowercase();
    if let Some(stay_pos) = find_word(&low, "stay") {
        let rest = &low[stay_pos + 4..];
        if find_word(rest, "night").is_some() || find_word(rest, "nights").is_some() {
            return true;
        }
    }
    false
}

fn is_word_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn find_word(haystack: &str, needle: &str) -> Option<usize> {
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    if nb.is_empty() || hb.len() < nb.len() {
        return None;
    }
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(needle) {
        let abs = start + pos;
        let left_ok = abs == 0 || !is_word_char(hb[abs - 1]);
        let end = abs + nb.len();
        let right_ok = end == hb.len() || !is_word_char(hb[end]);
        if left_ok && right_ok {
            return Some(abs);
        }
        start = abs + 1;
    }
    None
}

#[derive(Debug, Clone, PartialEq)]
pub struct FlightSlots {
    pub from_text: String,
    pub to_text: String,
    pub from_date: String,
    pub trip_type: String,
    pub ret_date: String,
    pub adults: i64,
    pub children: i64,
    pub cabin: String,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HotelSlots {
    pub place: String,
    pub check_in_date: String,
    pub place_type: String,
    pub stay_nights: i64,
    pub star_ratings: Vec<f64>,
    pub origin_query: String,
    pub notes: Vec<String>,
}

fn parse_uint_prefix(s: &str, max_digits: usize) -> Option<(u32, usize)> {
    let bytes = s.as_bytes();
    let mut n = 0;
    while n < bytes.len() && n < max_digits && bytes[n].is_ascii_digit() {
        n += 1;
    }
    if n == 0 {
        return None;
    }
    s[..n].parse::<u32>().ok().map(|v| (v, n))
}

fn parse_explicit_date(text: &str, today: NaiveDate) -> Option<NaiveDate> {
    // 1. 20\d{2}[-/.]\d{1,2}[-/.]\d{1,2}
    let bytes = text.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i..].starts_with(b"20")
            && i + 4 < bytes.len()
            && bytes[i + 2].is_ascii_digit()
            && bytes[i + 3].is_ascii_digit()
            && matches!(bytes[i + 4], b'-' | b'/' | b'.')
        {
            let year: i32 = text[i..i + 4].parse().ok()?;
            let rest = &text[i + 5..];
            if let Some((m, mlen)) = parse_uint_prefix(rest, 2) {
                let after_m = &rest[mlen..];
                if !after_m.is_empty() && matches!(after_m.as_bytes()[0], b'-' | b'/' | b'.') {
                    let after_sep = &after_m[1..];
                    if let Some((d, _)) = parse_uint_prefix(after_sep, 2) {
                        return NaiveDate::from_ymd_opt(year, m, d);
                    }
                }
            }
        }
    }
    // 2. (\d{1,2})\s*月\s*(\d{1,2})\s*[日号]?
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    for &(start, ch) in &chars {
        if ch.is_ascii_digit() {
            if let Some((m, mlen)) = parse_uint_prefix(&text[start..], 2) {
                let mut pos = start + mlen;
                let trimmed = text[pos..].trim_start();
                pos = text.len() - trimmed.len();
                if let Some(rest) = text[pos..].strip_prefix('月') {
                    let rest2 = rest.trim_start();
                    if let Some((d, _)) = parse_uint_prefix(rest2, 2) {
                        let mut cand = NaiveDate::from_ymd_opt(today.year(), m, d)?;
                        if cand < today {
                            cand = NaiveDate::from_ymd_opt(today.year() + 1, m, d)?;
                        }
                        return Some(cand);
                    }
                }
            }
        }
    }
    // 3. (?<![\d/])(\d{1,2})/(\d{1,2})(?![\d/])
    for i in 0..bytes.len() {
        if bytes[i].is_ascii_digit() {
            if i > 0 && (bytes[i - 1].is_ascii_digit() || bytes[i - 1] == b'/') {
                continue;
            }
            if let Some((m, mlen)) = parse_uint_prefix(&text[i..], 2) {
                let sep_i = i + mlen;
                if sep_i < bytes.len() && bytes[sep_i] == b'/' {
                    let d_start = sep_i + 1;
                    if let Some((d, dlen)) = parse_uint_prefix(&text[d_start..], 2) {
                        let end = d_start + dlen;
                        if end < bytes.len() && (bytes[end].is_ascii_digit() || bytes[end] == b'/')
                        {
                            continue;
                        }
                        let mut cand = NaiveDate::from_ymd_opt(today.year(), m, d)?;
                        if cand < today {
                            cand = NaiveDate::from_ymd_opt(today.year() + 1, m, d)?;
                        }
                        return Some(cand);
                    }
                }
            }
        }
    }
    None
}

fn parse_relative_date(text: &str, today: NaiveDate) -> Option<NaiveDate> {
    let low = text.to_lowercase();
    for &(phrase, delta) in &[
        ("后天", 2u64),
        ("明天", 1),
        ("今天", 0),
        ("大后天", 3),
        ("tomorrow", 1),
        ("today", 0),
    ] {
        if low.contains(phrase) {
            return today.checked_add_days(Days::new(delta));
        }
    }
    // (\d+)\s*天后
    for (i, ch) in text.char_indices() {
        if ch.is_ascii_digit() {
            let mut j = i;
            while j < text.len() && text.as_bytes()[j].is_ascii_digit() {
                j += 1;
            }
            let after = text[j..].trim_start();
            if after.starts_with("天后") {
                if let Ok(days) = text[i..j].parse::<u64>() {
                    return today.checked_add_days(Days::new(days));
                }
            }
        }
    }
    // in\s+(\d+)\s+days?
    let mut start = 0;
    while let Some(pos) = low[start..].find("in") {
        let abs = start + pos;
        let rest = &low[abs + 2..];
        let trimmed = rest.trim_start();
        if trimmed.len() < rest.len() {
            let mut dlen = 0;
            while dlen < trimmed.len() && trimmed.as_bytes()[dlen].is_ascii_digit() {
                dlen += 1;
            }
            if dlen > 0 {
                let after_num = &trimmed[dlen..];
                let after_ws = after_num.trim_start();
                if after_ws.len() < after_num.len() && after_ws.starts_with("day") {
                    if let Ok(days) = trimmed[..dlen].parse::<u64>() {
                        return today.checked_add_days(Days::new(days));
                    }
                }
            }
        }
        start = abs + 2;
    }
    // Weekdays
    for &(phrase, target) in WEEKDAYS {
        if let Some(idx) = low.find(phrase) {
            let prefix_chars: Vec<char> = low[..idx].chars().collect();
            let prefix_start = prefix_chars.len().saturating_sub(4);
            let prefix: String = prefix_chars[prefix_start..].iter().collect();
            let next_week = prefix.contains('下') || prefix.contains("next");
            let mut ahead = ((target as i64 - today.weekday().num_days_from_monday() as i64)
                .rem_euclid(7)) as u64;
            if ahead == 0 {
                ahead = 7;
            }
            if next_week && ahead < 7 {
                ahead += 7;
            }
            return today.checked_add_days(Days::new(ahead));
        }
    }
    None
}

fn is_range_sep(c: char) -> bool {
    matches!(c, '-' | '~' | '—' | '到' | '至')
}

fn parse_date_range(text: &str, today: NaiveDate) -> Option<(NaiveDate, NaiveDate)> {
    // Pattern 1: (\d{1,2})[/月](\d{1,2})\s*[日号]?\s*[-~—到至]\s*(\d{1,2})[/月](\d{1,2})\s*[日号]?
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    for &(start_b, ch) in &chars {
        if !ch.is_ascii_digit() {
            continue;
        }
        if let Some((m1, m1len)) = parse_uint_prefix(&text[start_b..], 2) {
            let after_m1 = &text[start_b + m1len..];
            let sep1_rest = after_m1
                .strip_prefix('/')
                .or_else(|| after_m1.strip_prefix('月'));
            if let Some(after_sep1) = sep1_rest {
                if let Some((d1, d1len)) = parse_uint_prefix(after_sep1, 2) {
                    let mut rest = after_sep1[d1len..].trim_start();
                    if let Some(r) = rest.strip_prefix('日').or_else(|| rest.strip_prefix('号')) {
                        rest = r;
                    }
                    rest = rest.trim_start();
                    if let Some(sep_ch) = rest.chars().next().filter(|&c| is_range_sep(c)) {
                        let rest2 = rest[sep_ch.len_utf8()..].trim_start();
                        if let Some((m2, m2len)) = parse_uint_prefix(rest2, 2) {
                            let after_m2 = &rest2[m2len..];
                            let sep2_rest = after_m2
                                .strip_prefix('/')
                                .or_else(|| after_m2.strip_prefix('月'));
                            if let Some(after_sep2) = sep2_rest {
                                if let Some((d2, _)) = parse_uint_prefix(after_sep2, 2) {
                                    let mut s = NaiveDate::from_ymd_opt(today.year(), m1, d1)?;
                                    let mut e = NaiveDate::from_ymd_opt(today.year(), m2, d2)?;
                                    if s < today {
                                        s = NaiveDate::from_ymd_opt(
                                            today.year() + 1,
                                            s.month(),
                                            s.day(),
                                        )?;
                                        e = NaiveDate::from_ymd_opt(
                                            today.year() + 1,
                                            e.month(),
                                            e.day(),
                                        )?;
                                    }
                                    if e < s {
                                        e = NaiveDate::from_ymd_opt(
                                            e.year() + 1,
                                            e.month(),
                                            e.day(),
                                        )?;
                                    }
                                    return Some((s, e));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    // Pattern 2: (20\d{2})[-/](\d{1,2})[-/](\d{1,2})\s*[-~—到至]\s*(20\d{2})[-/](\d{1,2})[-/](\d{1,2})
    let bytes = text.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i..].starts_with(b"20")
            && i + 4 < bytes.len()
            && bytes[i + 2].is_ascii_digit()
            && bytes[i + 3].is_ascii_digit()
            && matches!(bytes[i + 4], b'-' | b'/')
        {
            let y1: i32 = text[i..i + 4].parse().ok()?;
            let r1 = &text[i + 5..];
            let Some((m1, m1len)) = parse_uint_prefix(r1, 2) else {
                continue;
            };
            if r1.len() <= m1len || !matches!(r1.as_bytes()[m1len], b'-' | b'/') {
                continue;
            }
            let r2 = &r1[m1len + 1..];
            let Some((d1, d1len)) = parse_uint_prefix(r2, 2) else {
                continue;
            };
            let rest = r2[d1len..].trim_start();
            let Some(sep_ch) = rest.chars().next().filter(|&c| is_range_sep(c)) else {
                continue;
            };
            let r3 = rest[sep_ch.len_utf8()..].trim_start();
            let rb = r3.as_bytes();
            if rb.len() >= 5
                && rb.starts_with(b"20")
                && rb[2].is_ascii_digit()
                && rb[3].is_ascii_digit()
                && matches!(rb[4], b'-' | b'/')
            {
                let y2: i32 = r3[..4].parse().ok()?;
                let r4 = &r3[5..];
                let Some((m2, m2len)) = parse_uint_prefix(r4, 2) else {
                    continue;
                };
                if r4.len() <= m2len || !matches!(r4.as_bytes()[m2len], b'-' | b'/') {
                    continue;
                }
                let r5 = &r4[m2len + 1..];
                if let Some((d2, _)) = parse_uint_prefix(r5, 2) {
                    let s = NaiveDate::from_ymd_opt(y1, m1, d1)?;
                    let e = NaiveDate::from_ymd_opt(y2, m2, d2)?;
                    return Some((s, e));
                }
            }
        }
    }
    None
}

fn collapse_spaces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_ws = false;
    for ch in s.trim().chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out
}

fn scrub_temporal(text: &str) -> String {
    let mut out = text.to_string();
    // 20\d{2}[-/.]\d{1,2}[-/.]\d{1,2}
    out = strip_regex_like_ymd(&out);
    // \d{1,2}\s*月\s*\d{1,2}\s*[日号]?
    out = strip_cjk_md(&out);
    // (?<![\d/])\d{1,2}/\d{1,2}(?![\d/])
    out = strip_slash_md(&out);
    // 大?后天, 明天, 今天
    for phrase in ["大后天", "后天", "明天", "今天"] {
        out = out.replace(phrase, " ");
    }
    // \d+\s*天后
    out = strip_days_later_cjk(&out);
    // \bin\s+\d+\s+days?\b
    out = strip_in_n_days(&out);
    // \btomorrow\b, \btoday\b
    out = strip_word_icase(&out, "tomorrow");
    out = strip_word_icase(&out, "today");
    // (?:下{1,2}|本|这)?(?:周|星期)[一二三四五六日天]
    out = strip_cjk_weekday(&out);
    // \b(?:next\s+|this\s+)?(?:monday|...)
    out = strip_en_weekday(&out);
    collapse_spaces(&out)
}

fn strip_regex_like_ymd(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while let Some(ch) = s[i..].chars().next() {
        if b[i..].starts_with(b"20")
            && i + 4 < b.len()
            && b[i + 2].is_ascii_digit()
            && b[i + 3].is_ascii_digit()
            && matches!(b[i + 4], b'-' | b'/' | b'.')
        {
            if let Some((_, mlen)) = parse_uint_prefix(&s[i + 5..], 2) {
                let sep2 = i + 5 + mlen;
                if sep2 < b.len() && matches!(b[sep2], b'-' | b'/' | b'.') {
                    if let Some((_, dlen)) = parse_uint_prefix(&s[sep2 + 1..], 2) {
                        out.push(' ');
                        i = sep2 + 1 + dlen;
                        continue;
                    }
                }
            }
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_cjk_md(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while let Some(ch) = s[i..].chars().next() {
        if s.as_bytes()[i].is_ascii_digit() {
            if let Some((_, mlen)) = parse_uint_prefix(&s[i..], 2) {
                let after_m = &s[i + mlen..];
                let ws1 = after_m.len() - after_m.trim_start().len();
                let after_ws1 = &after_m[ws1..];
                if let Some(after_yue) = after_ws1.strip_prefix('月') {
                    let ws2 = after_yue.len() - after_yue.trim_start().len();
                    let after_ws2 = &after_yue[ws2..];
                    if let Some((_, dlen)) = parse_uint_prefix(after_ws2, 2) {
                        let after_d = &after_ws2[dlen..];
                        let ws3 = after_d.len() - after_d.trim_start().len();
                        let after_ws3 = &after_d[ws3..];
                        let tail_skip = if after_ws3.starts_with('日') {
                            '日'.len_utf8()
                        } else if after_ws3.starts_with('号') {
                            '号'.len_utf8()
                        } else {
                            0
                        };
                        let consumed = mlen
                            + ws1
                            + '月'.len_utf8()
                            + ws2
                            + dlen
                            + if tail_skip > 0 { ws3 + tail_skip } else { 0 };
                        out.push(' ');
                        i += consumed;
                        continue;
                    }
                }
            }
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_slash_md(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while let Some(ch) = s[i..].chars().next() {
        if b[i].is_ascii_digit() && (i == 0 || (!b[i - 1].is_ascii_digit() && b[i - 1] != b'/')) {
            if let Some((_, mlen)) = parse_uint_prefix(&s[i..], 2) {
                let sep = i + mlen;
                if sep < b.len() && b[sep] == b'/' {
                    if let Some((_, dlen)) = parse_uint_prefix(&s[sep + 1..], 2) {
                        let end = sep + 1 + dlen;
                        if end == b.len() || (!b[end].is_ascii_digit() && b[end] != b'/') {
                            out.push(' ');
                            i = end;
                            continue;
                        }
                    }
                }
            }
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_days_later_cjk(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while let Some(ch) = s[i..].chars().next() {
        if s.as_bytes()[i].is_ascii_digit() {
            let mut j = i;
            while j < s.len() && s.as_bytes()[j].is_ascii_digit() {
                j += 1;
            }
            let after = &s[j..];
            let ws = after.len() - after.trim_start().len();
            if after[ws..].starts_with("天后") {
                out.push(' ');
                i = j + ws + "天后".len();
                continue;
            }
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_in_n_days(s: &str) -> String {
    let low = s.to_lowercase();
    let mut out = String::with_capacity(s.len());
    let b = low.as_bytes();
    let mut i = 0;
    while i < s.len() {
        let left_ok = i == 0 || !is_word_char(b[i - 1]);
        if left_ok && b[i..].starts_with(b"in") {
            let after_in = &low[i + 2..];
            let ws1 = after_in.len() - after_in.trim_start().len();
            if ws1 > 0 {
                let mut dlen = 0;
                while i + 2 + ws1 + dlen < b.len() && b[i + 2 + ws1 + dlen].is_ascii_digit() {
                    dlen += 1;
                }
                if dlen > 0 {
                    let after_d = &low[i + 2 + ws1 + dlen..];
                    let ws2 = after_d.len() - after_d.trim_start().len();
                    if ws2 > 0 {
                        let wstart = i + 2 + ws1 + dlen + ws2;
                        let day_len = if b[wstart..].starts_with(b"days")
                            && (wstart + 4 == b.len() || !is_word_char(b[wstart + 4]))
                        {
                            4
                        } else if b[wstart..].starts_with(b"day")
                            && (wstart + 3 == b.len() || !is_word_char(b[wstart + 3]))
                        {
                            3
                        } else {
                            0
                        };
                        if day_len > 0 {
                            out.push(' ');
                            i = wstart + day_len;
                            continue;
                        }
                    }
                }
            }
        }
        let Some(ch) = s.get(i..).and_then(|rest| rest.chars().next()) else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_word_icase(s: &str, word: &str) -> String {
    let low = s.to_lowercase();
    let b = low.as_bytes();
    let wb = word.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        let left_ok = i == 0 || !is_word_char(b[i - 1]);
        let end = i + wb.len();
        if left_ok
            && end <= b.len()
            && &b[i..end] == wb
            && (end == b.len() || !is_word_char(b[end]))
        {
            out.push(' ');
            i = end;
            continue;
        }
        let Some(ch) = s.get(i..).and_then(|rest| rest.chars().next()) else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_cjk_weekday(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let mut j = i;
        if chars[j] == '下' {
            j += 1;
            if j < chars.len() && chars[j] == '下' {
                j += 1;
            }
        } else if matches!(chars[j], '本' | '这') {
            j += 1;
        }
        let mut matched = false;
        if j < chars.len() && chars[j] == '周' {
            if j + 1 < chars.len()
                && matches!(
                    chars[j + 1],
                    '一' | '二' | '三' | '四' | '五' | '六' | '日' | '天'
                )
            {
                out.push(' ');
                i = j + 2;
                matched = true;
            }
        } else if j + 2 < chars.len()
            && chars[j] == '星'
            && chars[j + 1] == '期'
            && matches!(
                chars[j + 2],
                '一' | '二' | '三' | '四' | '五' | '六' | '日' | '天'
            )
        {
            out.push(' ');
            i = j + 3;
            matched = true;
        }
        if !matched {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

fn strip_en_weekday(s: &str) -> String {
    const DAYS: &[&str] = &[
        "monday",
        "tuesday",
        "wednesday",
        "thursday",
        "friday",
        "saturday",
        "sunday",
    ];
    let low = s.to_lowercase();
    let b = low.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        let left_ok = i == 0 || !is_word_char(b[i - 1]);
        if left_ok {
            let mut j = i;
            if (b[j..].starts_with(b"next") || b[j..].starts_with(b"this"))
                && j + 4 < b.len()
                && b[j + 4].is_ascii_whitespace()
            {
                j += 4;
                while j < b.len() && b[j].is_ascii_whitespace() {
                    j += 1;
                }
            }
            let mut hit_end = None;
            for day in DAYS {
                let db = day.as_bytes();
                let end = j + db.len();
                if end <= b.len() && &b[j..end] == db && (end == b.len() || !is_word_char(b[end])) {
                    hit_end = Some(end);
                    break;
                }
            }
            if let Some(end) = hit_end {
                out.push(' ');
                i = end;
                continue;
            }
        }
        let Some(ch) = s.get(i..).and_then(|rest| rest.chars().next()) else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn clean_place(raw: &str) -> String {
    let mut out = raw.trim().to_string();
    for cue in FLIGHT_CUES.iter().chain(HOTEL_CUES.iter()) {
        if out.to_lowercase().ends_with(cue) {
            let new_len = out.len().saturating_sub(cue.len());
            if out.is_char_boundary(new_len) {
                out = out[..new_len].trim().to_string();
            }
        }
    }
    for word in STOPWORDS_PLACE {
        let prefix = format!("{word} ");
        if out.to_lowercase().starts_with(&prefix) {
            let rest = &out[prefix.len()..];
            out = rest.trim().to_string();
        }
    }
    out.trim_matches(|c| matches!(c, '的' | ' ' | ',' | '，'))
        .to_string()
}

fn parse_route(text: &str) -> Option<(String, String)> {
    // 1. ([\u4e00-\u9fff]{2,10})\s*(?:到|至|飞往|飞|去)\s*([\u4e00-\u9fff]{2,10})
    let cjk_seps = ["到", "至", "飞往", "飞", "去"];
    if let Some(pair) = parse_cjk_route_with_seps(text, &cjk_seps) {
        return Some(pair);
    }
    // 2. ([\u4e00-\u9fff]{2,10})\s*[-→~]\s*([\u4e00-\u9fff]{2,10})
    let sym_seps = ["-", "→", "~"];
    if let Some(pair) = parse_cjk_route_with_seps(text, &sym_seps) {
        return Some(pair);
    }
    // 3. \bfrom\s+([A-Za-z][A-Za-z\s]{1,20}?)\s+to\s+([A-Za-z][A-Za-z\s]{1,20}?)(?=\s*(?:on|at|,|$))
    if let Some(pair) = parse_en_from_to(text, true) {
        return Some(pair);
    }
    // 4. \b([A-Z]{3})\s*(?:to|-|→)\s*([A-Z]{3})\b
    if let Some(pair) = parse_iata_route(text) {
        return Some(pair);
    }
    // 5. \b([A-Za-z][A-Za-z\s]{1,20}?)\s+to\s+([A-Za-z][A-Za-z\s]{1,20}?)(?=\s*(?:on|at|,|$))
    if let Some(pair) = parse_en_from_to(text, false) {
        return Some(pair);
    }
    None
}

fn parse_cjk_route_with_seps(text: &str, seps: &[&str]) -> Option<(String, String)> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let n = chars.len();
    let mut idx = 0;
    while idx < n {
        if is_cjk(chars[idx].1) {
            let run_start = idx;
            while idx < n && is_cjk(chars[idx].1) {
                idx += 1;
            }
            let run_end = idx;
            let run_len = run_end - run_start;
            // Try matching separator inside or right after this CJK run
            for split_at in (run_start + 2)..=run_end {
                let left_len = split_at - run_start;
                if left_len > 10 {
                    // Python regex takes up to 10 CJK chars ending right before sep
                    let l_start = split_at - 10;
                    let left_str = &text[chars[l_start].0
                        ..chars[split_at - 1].0 + chars[split_at - 1].1.len_utf8()];
                    let after_left = if split_at < n {
                        &text[chars[split_at].0..]
                    } else {
                        ""
                    };
                    if let Some(dest_str) = match_sep_then_cjk(after_left, seps) {
                        let o = clean_place(left_str);
                        let d = clean_place(&dest_str);
                        if !o.is_empty() && !d.is_empty() && o != d {
                            return Some((o, d));
                        }
                    }
                    continue;
                }
                let left_str = &text
                    [chars[run_start].0..chars[split_at - 1].0 + chars[split_at - 1].1.len_utf8()];
                let after_left = if split_at < n {
                    &text[chars[split_at].0..]
                } else {
                    ""
                };
                if let Some(dest_str) = match_sep_then_cjk(after_left, seps) {
                    let o = clean_place(left_str);
                    let d = clean_place(&dest_str);
                    if !o.is_empty() && !d.is_empty() && o != d {
                        return Some((o, d));
                    }
                }
            }
            if run_len >= 2 {
                // Already checked split_at == run_end above
            }
        } else {
            idx += 1;
        }
    }
    None
}

fn match_sep_then_cjk(after_left: &str, seps: &[&str]) -> Option<String> {
    let trimmed = after_left.trim_start();
    for sep in seps {
        if let Some(rest) = trimmed.strip_prefix(sep) {
            let after_sep = rest.trim_start();
            let cjk: String = after_sep
                .chars()
                .take_while(|&c| is_cjk(c))
                .take(10)
                .collect();
            if cjk.chars().count() >= 2 {
                return Some(cjk);
            }
        }
    }
    None
}

fn is_en_stop_boundary(rest: &str) -> bool {
    let t = rest.trim_start();
    t.is_empty()
        || t.starts_with(',')
        || t.starts_with("on ")
        || t == "on"
        || t.starts_with("at ")
        || t == "at"
}

fn parse_en_from_to(text: &str, require_from: bool) -> Option<(String, String)> {
    let bytes = text.as_bytes();
    let mut start = 0;
    while start < bytes.len() {
        let origin_start = if require_from {
            let Some(pos) = text[start..].find("from") else {
                break;
            };
            let abs = start + pos;
            start = abs + 4;
            if abs > 0 && is_word_char(bytes[abs - 1]) {
                continue;
            }
            let after = &text[abs + 4..];
            let ws = after.len() - after.trim_start().len();
            if ws == 0 {
                continue;
            }
            abs + 4 + ws
        } else {
            // Find start of next ASCII alphabetic word
            while start < bytes.len() && !bytes[start].is_ascii_alphabetic() {
                start += 1;
            }
            if start >= bytes.len() {
                break;
            }
            if start > 0 && is_word_char(bytes[start - 1]) {
                start += 1;
                continue;
            }
            let s = start;
            while start < bytes.len() && bytes[start].is_ascii_alphabetic() {
                start += 1;
            }
            s
        };

        let after_o = &text[origin_start..];
        if !after_o
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
        {
            continue;
        }
        // Scan up to 21 ASCII letters/spaces for " to "
        let mut o_len = 1;
        while o_len < after_o.len()
            && o_len <= 21
            && (after_o.as_bytes()[o_len].is_ascii_alphabetic()
                || after_o.as_bytes()[o_len].is_ascii_whitespace())
        {
            if o_len >= 2 {
                let candidate_o = &after_o[..o_len];
                let after_cand = &after_o[o_len..];
                let ws1 = after_cand.len() - after_cand.trim_start().len();
                if ws1 > 0 && after_cand[ws1..].starts_with("to") {
                    let after_to = &after_cand[ws1 + 2..];
                    let ws2 = after_to.len() - after_to.trim_start().len();
                    if ws2 > 0 {
                        let dest_slice = &after_to[ws2..];
                        if dest_slice
                            .as_bytes()
                            .first()
                            .is_some_and(u8::is_ascii_alphabetic)
                        {
                            let mut d_len = 2;
                            while d_len <= dest_slice.len()
                                && d_len <= 21
                                && dest_slice[..d_len]
                                    .bytes()
                                    .all(|b| b.is_ascii_alphabetic() || b.is_ascii_whitespace())
                            {
                                if is_en_stop_boundary(&dest_slice[d_len..]) {
                                    let o = clean_place(candidate_o);
                                    let d = clean_place(&dest_slice[..d_len]);
                                    if !o.is_empty() && !d.is_empty() && o != d {
                                        return Some((o, d));
                                    }
                                }
                                d_len += 1;
                            }
                        }
                    }
                }
            }
            o_len += 1;
        }
    }
    None
}

fn parse_iata_route(text: &str) -> Option<(String, String)> {
    let b = text.as_bytes();
    for i in 0..b.len().saturating_sub(5) {
        if (i == 0 || !is_word_char(b[i - 1]))
            && b[i].is_ascii_uppercase()
            && b[i + 1].is_ascii_uppercase()
            && b[i + 2].is_ascii_uppercase()
        {
            let o = &text[i..i + 3];
            let after_o = text[i + 3..].trim_start();
            let sep_rest = after_o
                .strip_prefix("to")
                .or_else(|| after_o.strip_prefix('-'))
                .or_else(|| after_o.strip_prefix('→'));
            if let Some(rest) = sep_rest {
                let d_str = rest.trim_start();
                let db = d_str.as_bytes();
                if db.len() >= 3
                    && db[0].is_ascii_uppercase()
                    && db[1].is_ascii_uppercase()
                    && db[2].is_ascii_uppercase()
                    && (db.len() == 3 || !is_word_char(db[3]))
                {
                    let d = &d_str[..3];
                    if o != d {
                        return Some((o.to_string(), d.to_string()));
                    }
                }
            }
        }
    }
    None
}

fn parse_passengers(text: &str) -> (i64, i64) {
    let mut adults: i64 = 1;
    let mut children: i64 = 0;

    let find_cjk_count = |labels: &[&str]| -> Option<i64> {
        // digits first
        for (i, ch) in text.char_indices() {
            if ch.is_ascii_digit() {
                let mut j = i;
                while j < text.len() && text.as_bytes()[j].is_ascii_digit() {
                    j += 1;
                }
                let mut rest = text[j..].trim_start();
                if let Some(r) = rest.strip_prefix('个') {
                    rest = r.trim_start();
                }
                if labels.iter().any(|l| rest.starts_with(l)) {
                    if let Ok(v) = text[i..j].parse::<i64>() {
                        return Some(v);
                    }
                }
            }
        }
        // Chinese numeral
        for (i, ch) in text.char_indices() {
            if let Some(v) = cn_num(ch) {
                let mut rest = text[i + ch.len_utf8()..].trim_start();
                if let Some(r) = rest.strip_prefix('个') {
                    rest = r.trim_start();
                }
                if labels.iter().any(|l| rest.starts_with(l)) {
                    return Some(v);
                }
            }
        }
        None
    };

    if let Some(v) = find_cjk_count(&["成人", "大人"]) {
        adults = v;
    } else {
        let low = text.to_lowercase();
        for (i, ch) in low.char_indices() {
            if ch.is_ascii_digit() {
                let mut j = i;
                while j < low.len() && low.as_bytes()[j].is_ascii_digit() {
                    j += 1;
                }
                let rest = low[j..].trim_start();
                if rest.starts_with("adult") {
                    if let Ok(v) = low[i..j].parse::<i64>() {
                        adults = v;
                        break;
                    }
                }
            }
        }
    }

    if let Some(v) = find_cjk_count(&["儿童", "小孩", "孩子"]) {
        children = v;
    } else {
        let low = text.to_lowercase();
        for (i, ch) in low.char_indices() {
            if ch.is_ascii_digit() {
                let mut j = i;
                while j < low.len() && low.as_bytes()[j].is_ascii_digit() {
                    j += 1;
                }
                let rest = low[j..].trim_start();
                if rest.starts_with("children")
                    || rest.starts_with("kid")
                    || rest.starts_with("child")
                {
                    if let Ok(v) = low[i..j].parse::<i64>() {
                        children = v;
                        break;
                    }
                }
            }
        }
    }

    // "2大1小" shorthand
    for (i, ch) in text.char_indices() {
        if ch.is_ascii_digit() {
            let mut j = i;
            while j < text.len() && text.as_bytes()[j].is_ascii_digit() {
                j += 1;
            }
            let after = text[j..].trim_start();
            if let Some(after_da) = after.strip_prefix('大') {
                let after_da = after_da.trim_start();
                let mut k = 0;
                while k < after_da.len() && after_da.as_bytes()[k].is_ascii_digit() {
                    k += 1;
                }
                if k > 0 && after_da[k..].trim_start().starts_with('小') {
                    if let (Ok(a), Ok(c)) =
                        (text[i..j].parse::<i64>(), after_da[..k].parse::<i64>())
                    {
                        adults = a;
                        children = c;
                        break;
                    }
                }
            }
        }
    }

    (adults.max(1), children.max(0))
}

fn parse_cabin(text: &str) -> String {
    let low = text.to_lowercase();
    let mut best = "ECONOMY";
    let mut best_len = 0usize;
    for &(grade, cues) in CABINS {
        for cue in cues {
            if low.contains(cue) && cue.chars().count() > best_len {
                best = grade;
                best_len = cue.chars().count();
            }
        }
    }
    best.to_string()
}

fn parse_nights(text: &str) -> i64 {
    let low = text.to_lowercase();
    // (?:住|连住|stay)\s*(\d+)\s*(?:晚|夜|nights?)
    for prefix in ["连住", "住", "stay"] {
        let mut s = 0;
        while let Some(pos) = low[s..].find(prefix) {
            let abs = s + pos;
            let rest = low[abs + prefix.len()..].trim_start();
            let mut dlen = 0;
            while dlen < rest.len() && rest.as_bytes()[dlen].is_ascii_digit() {
                dlen += 1;
            }
            if dlen > 0 {
                let tail = rest[dlen..].trim_start();
                if tail.starts_with('晚') || tail.starts_with('夜') || tail.starts_with("night") {
                    if let Ok(v) = rest[..dlen].parse::<i64>() {
                        return v.max(1);
                    }
                }
            }
            s = abs + prefix.len();
        }
    }
    // (\d+)\s*(?:晚|夜)
    for (i, ch) in text.char_indices() {
        if ch.is_ascii_digit() {
            let mut j = i;
            while j < text.len() && text.as_bytes()[j].is_ascii_digit() {
                j += 1;
            }
            let tail = text[j..].trim_start();
            if tail.starts_with('晚') || tail.starts_with('夜') {
                if let Ok(v) = text[i..j].parse::<i64>() {
                    return v.max(1);
                }
            }
        }
    }
    // ([一两二三四五六七八九十])\s*(?:晚|夜)
    for (i, ch) in text.char_indices() {
        if let Some(v) = cn_num(ch) {
            let tail = text[i + ch.len_utf8()..].trim_start();
            if tail.starts_with('晚') || tail.starts_with('夜') {
                return v.max(1);
            }
        }
    }
    // (\d+)\s*nights?
    for (i, ch) in low.char_indices() {
        if ch.is_ascii_digit() {
            let mut j = i;
            while j < low.len() && low.as_bytes()[j].is_ascii_digit() {
                j += 1;
            }
            if low[j..].trim_start().starts_with("night") {
                if let Ok(v) = low[i..j].parse::<i64>() {
                    return v.max(1);
                }
            }
        }
    }
    1
}

fn parse_stars(text: &str) -> Vec<f64> {
    let mut stars: Vec<i64> = Vec::new();
    for (i, ch) in text.char_indices() {
        let val = match ch {
            '一' | '1' => Some(1),
            '二' | '2' => Some(2),
            '三' | '3' => Some(3),
            '四' | '4' => Some(4),
            '五' | '5' => Some(5),
            _ => None,
        };
        if let Some(v) = val {
            if text[i + ch.len_utf8()..].trim_start().starts_with('星') {
                stars.push(v);
            }
        }
    }
    let low = text.to_lowercase();
    for (i, ch) in low.char_indices() {
        if ch.is_ascii_digit() {
            let v = (ch as u8 - b'0') as i64;
            let mut rest = low[i + 1..].trim_start();
            if let Some(r) = rest.strip_prefix('-') {
                rest = r.trim_start();
            }
            if rest.starts_with("star") && (1..=5).contains(&v) {
                stars.push(v);
            }
        }
    }
    stars.sort_unstable();
    stars.dedup();
    if let Some(&top) = stars.last() {
        if text.contains("以上")
            || text.contains('+')
            || text.contains("or above")
            || text.contains("and up")
        {
            return (top..=5).map(|v| v as f64).collect();
        }
    }
    stars.into_iter().map(|v| v as f64).collect()
}

fn scrub_qualifiers(text: &str) -> String {
    let mut out = text.to_string();
    // Strip [一..十\d]\s*星级?
    let mut buf = String::with_capacity(out.len());
    let mut i = 0;
    while let Some(ch) = out[i..].chars().next() {
        if ch.is_ascii_digit() || cn_num(ch).is_some() {
            let after = &out[i + ch.len_utf8()..];
            let ws = after.len() - after.trim_start().len();
            if after[ws..].starts_with("星级") {
                buf.push(' ');
                i += ch.len_utf8() + ws + "星级".len();
                continue;
            }
            if after[ws..].starts_with('星') {
                buf.push(' ');
                i += ch.len_utf8() + ws + '星'.len_utf8();
                continue;
            }
        }
        buf.push(ch);
        i += ch.len_utf8();
    }
    out = buf;
    // Strip \d+\s*大\s*\d+\s*小
    let mut buf2 = String::with_capacity(out.len());
    i = 0;
    while let Some(ch) = out[i..].chars().next() {
        if out.as_bytes()[i].is_ascii_digit() {
            let mut j = i;
            while j < out.len() && out.as_bytes()[j].is_ascii_digit() {
                j += 1;
            }
            let after = &out[j..];
            let ws1 = after.len() - after.trim_start().len();
            if let Some(after_da) = after[ws1..].strip_prefix('大') {
                let ws2 = after_da.len() - after_da.trim_start().len();
                let mut k = 0;
                let after_da_b = &after_da.as_bytes()[ws2..];
                while k < after_da_b.len() && after_da_b[k].is_ascii_digit() {
                    k += 1;
                }
                if k > 0 {
                    let after_c = &after_da[ws2 + k..];
                    let ws3 = after_c.len() - after_c.trim_start().len();
                    if after_c[ws3..].starts_with('小') {
                        buf2.push(' ');
                        i = j + ws1 + '大'.len_utf8() + ws2 + k + ws3 + '小'.len_utf8();
                        continue;
                    }
                }
            }
        }
        buf2.push(ch);
        i += ch.len_utf8();
    }
    out = buf2;
    // Strip [一..十\d]+\s*(?:个)?\s*(?:成人|大人|儿童|小孩|孩子|晚|夜)
    let mut buf3 = String::with_capacity(out.len());
    i = 0;
    while let Some(ch) = out[i..].chars().next() {
        if ch.is_ascii_digit() || cn_num(ch).is_some() {
            let mut j = i;
            while let Some(c) = out[j..].chars().next() {
                if c.is_ascii_digit() || cn_num(c).is_some() {
                    j += c.len_utf8();
                } else {
                    break;
                }
            }
            let mut rest = &out[j..];
            let ws1 = rest.len() - rest.trim_start().len();
            rest = &rest[ws1..];
            let mut extra = ws1;
            if let Some(r) = rest.strip_prefix('个') {
                extra += '个'.len_utf8();
                let ws2 = r.len() - r.trim_start().len();
                extra += ws2;
                rest = &r[ws2..];
            }
            let mut hit = 0usize;
            for lbl in ["成人", "大人", "儿童", "小孩", "孩子", "晚", "夜"] {
                if rest.starts_with(lbl) {
                    hit = lbl.len();
                    break;
                }
            }
            if hit > 0 {
                buf3.push(' ');
                i = j + extra + hit;
                continue;
            }
        }
        buf3.push(ch);
        i += ch.len_utf8();
    }
    out = buf3;
    // Strip fixed qualifier tokens
    for tok in [
        "高性价比",
        "性价比",
        "可取消",
        "含早",
        "以上",
        "以下",
        "左右",
        "起",
    ] {
        out = out.replace(tok, " ");
    }
    // Strip \b\d+\s*(?:nights?|adults?|children|kids?|child)\b
    let low = out.to_lowercase();
    let lb = low.as_bytes();
    let mut buf4 = String::with_capacity(out.len());
    i = 0;
    while i < out.len() {
        let left_ok = i == 0 || !is_word_char(lb[i - 1]);
        if left_ok && lb[i].is_ascii_digit() {
            let mut j = i;
            while j < lb.len() && lb[j].is_ascii_digit() {
                j += 1;
            }
            let ws = low[j..].len() - low[j..].trim_start().len();
            let rest = &low[j + ws..];
            let mut hit = 0usize;
            for w in [
                "nights", "night", "adults", "adult", "children", "kids", "kid", "child",
            ] {
                let end = j + ws + w.len();
                if rest.starts_with(w) && (end == lb.len() || !is_word_char(lb[end])) {
                    hit = w.len();
                    break;
                }
            }
            if hit > 0 {
                buf4.push(' ');
                i = j + ws + hit;
                continue;
            }
        }
        let Some(ch) = out.get(i..).and_then(|rest| rest.chars().next()) else {
            break;
        };
        buf4.push(ch);
        i += ch.len_utf8();
    }
    collapse_spaces(&buf4)
}

fn is_place_like(token: &str) -> bool {
    if token.chars().count() < 2 {
        return false;
    }
    if NON_PLACE.contains(&token) {
        return false;
    }
    !has_any(token, HOTEL_CUES) && !has_any(token, FLIGHT_CUES)
}

fn parse_hotel_place(text: &str) -> (Option<String>, String) {
    let mut place_type = "城市".to_string();
    for &(ptype, cues) in PLACE_TYPE_CUES {
        if has_any(text, cues) {
            place_type = ptype.to_string();
            break;
        }
    }
    let mut scrubbed = scrub_qualifiers(&scrub_temporal(text));
    for ch in ['-', '~', '—', '到', '至'] {
        scrubbed = scrubbed.replace(ch, " ");
    }

    // 1. ([\u4e00-\u9fff]{2,12}?)(?:附近|周边|一带)
    for suf in ["附近", "周边", "一带"] {
        if let Some(pos) = scrubbed.find(suf) {
            let before_chars: Vec<char> = scrubbed[..pos].chars().collect();
            let mut take = 0;
            while take < before_chars.len()
                && take < 12
                && is_cjk(before_chars[before_chars.len() - 1 - take])
            {
                take += 1;
            }
            if take >= 2 {
                let raw: String = before_chars[before_chars.len() - take..].iter().collect();
                let cand = clean_place(&raw);
                if is_place_like(&cand) {
                    return (Some(cand), place_type);
                }
            }
        }
    }
    // 2. ([\u4e00-\u9fff]{2,12})\s*(?:的)?\s*(?:酒店|住宿|宾馆|民宿|客栈)
    for suf in ["酒店", "住宿", "宾馆", "民宿", "客栈"] {
        let mut search_from = 0;
        while let Some(pos) = scrubbed[search_from..].find(suf) {
            let abs = search_from + pos;
            search_from = abs + suf.len();
            let mut before = scrubbed[..abs].trim_end();
            if let Some(stripped) = before.strip_suffix('的') {
                before = stripped.trim_end();
            }
            let before_chars: Vec<char> = before.chars().collect();
            let mut take = 0;
            while take < before_chars.len()
                && take < 12
                && is_cjk(before_chars[before_chars.len() - 1 - take])
            {
                take += 1;
            }
            if take >= 2 {
                let raw: String = before_chars[before_chars.len() - take..].iter().collect();
                let cand = clean_place(&raw);
                if is_place_like(&cand) {
                    return (Some(cand), place_type);
                }
            }
        }
    }
    // 3. (?:hotels?|stay|accommodation)\s+(?:in|near|around)\s+([A-Za-z][A-Za-z\s]{1,25}?)(?=\s*(?:on|for|,|$))
    let low = scrubbed.to_lowercase();
    for kw in ["hotels", "hotel", "stay", "accommodation"] {
        if let Some(pos) = find_word(&low, kw) {
            let after_kw = &low[pos + kw.len()..];
            let ws1 = after_kw.len() - after_kw.trim_start().len();
            if ws1 > 0 {
                for prep in ["in", "near", "around"] {
                    let after_ws1 = &after_kw[ws1..];
                    if let Some(after_prep) = after_ws1.strip_prefix(prep) {
                        let ws2 = after_prep.len() - after_prep.trim_start().len();
                        if ws2 > 0 {
                            let place_start = pos + kw.len() + ws1 + prep.len() + ws2;
                            if let Some(cand) = match_en_hotel_place(&scrubbed[place_start..]) {
                                return (Some(clean_place(&cand)), place_type);
                            }
                        }
                    }
                }
            }
        }
    }
    // 4. \bin\s+([A-Za-z][A-Za-z\s]{1,25}?)(?=\s*(?:on|for|,|$))
    if let Some(pos) = find_word(&low, "in") {
        let after = &low[pos + 2..];
        let ws = after.len() - after.trim_start().len();
        if ws > 0 {
            if let Some(cand) = match_en_hotel_place(&scrubbed[pos + 2 + ws..]) {
                return (Some(clean_place(&cand)), place_type);
            }
        }
    }
    // 5. Fallback: any CJK run of length 2..=12
    let chars: Vec<char> = scrubbed.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if is_cjk(chars[i]) {
            let mut tok = String::new();
            while i < chars.len() && is_cjk(chars[i]) && tok.chars().count() < 12 {
                tok.push(chars[i]);
                i += 1;
            }
            if tok.chars().count() >= 2 {
                let cleaned = clean_place(&tok);
                if is_place_like(&cleaned) {
                    return (Some(cleaned), place_type);
                }
            }
        } else {
            i += 1;
        }
    }
    (None, place_type)
}

fn match_en_hotel_place(slice: &str) -> Option<String> {
    if !slice
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphabetic)
    {
        return None;
    }
    for len in 2..=slice.len().min(26) {
        if !slice[..len]
            .bytes()
            .all(|b| b.is_ascii_alphabetic() || b.is_ascii_whitespace())
        {
            break;
        }
        let rest = slice[len..].trim_start().to_lowercase();
        if rest.is_empty()
            || rest.starts_with(',')
            || rest == "on"
            || rest.starts_with("on ")
            || rest == "for"
            || rest.starts_with("for ")
        {
            return Some(slice[..len].to_string());
        }
    }
    None
}

pub fn parse_flight_query(q: &str, today: NaiveDate) -> Option<FlightSlots> {
    let text = q.trim();
    if text.is_empty() {
        return None;
    }
    let (origin, dest) = parse_route(&scrub_temporal(text))?;
    let mut notes = Vec::new();
    let (start, end) = match parse_date_range(text, today) {
        Some((s, e)) => (s, Some(e)),
        None => {
            let s =
                parse_explicit_date(text, today).or_else(|| parse_relative_date(text, today))?;
            (s, None)
        }
    };
    if start < today {
        return None;
    }
    let round_trip = has_any(text, ROUND_TRIP_CUES) || end.is_some();
    let mut trip_type = if round_trip { "ROUND_TRIP" } else { "ONE_WAY" }.to_string();
    let mut ret_date = String::new();
    if round_trip {
        if let Some(e) = end.filter(|&e| e > start) {
            ret_date = e.format("%Y-%m-%d").to_string();
        } else {
            trip_type = "ONE_WAY".to_string();
            notes.push("往返日期缺失，已按单程查询（需要往返请提供返程日期）".to_string());
        }
    }
    let (adults, children) = parse_passengers(text);
    Some(FlightSlots {
        from_text: origin,
        to_text: dest,
        from_date: start.format("%Y-%m-%d").to_string(),
        trip_type,
        ret_date,
        adults,
        children,
        cabin: parse_cabin(text),
        notes,
    })
}

pub fn parse_hotel_query(q: &str, today: NaiveDate) -> Option<HotelSlots> {
    let text = q.trim();
    if text.is_empty() {
        return None;
    }
    let (place_opt, place_type) = parse_hotel_place(text);
    let place = place_opt?;
    let (start, end) = match parse_date_range(text, today) {
        Some((s, e)) => (s, Some(e)),
        None => {
            let s =
                parse_explicit_date(text, today).or_else(|| parse_relative_date(text, today))?;
            (s, None)
        }
    };
    if start < today {
        return None;
    }
    let nights = match end {
        Some(e) if e > start => (e - start).num_days(),
        _ => parse_nights(text),
    };
    let origin_query: String = text.chars().take(120).collect();
    Some(HotelSlots {
        place,
        check_in_date: start.format("%Y-%m-%d").to_string(),
        place_type,
        stay_nights: nights,
        star_ratings: parse_stars(text),
        origin_query,
        notes: Vec::new(),
    })
}

// ═══════════════════════════════════════════════════════
//  FlyAI signing & formatting (port of travel_flyai)
// ═══════════════════════════════════════════════════════

pub fn sign_flyai_headers(
    body_text: &str,
    key: &str,
    secret: &str,
    pathname: &str,
    method: &str,
    ts: &str,
    nonce: &str,
) -> Vec<(String, String)> {
    let auth = format!("Bearer {key}");
    let payload = format!(
        "{method}\n{pathname}\n{ts}\n{nonce}\n{}\n{}",
        sha256_hex(body_text.as_bytes()),
        sha256_hex(auth.as_bytes()),
    );
    let sig = base64url_nopad(&hmac_sha256(secret.as_bytes(), payload.as_bytes()));
    vec![
        ("Content-Type".into(), "application/json".into()),
        (
            "Accept".into(),
            "application/json, text/event-stream".into(),
        ),
        ("Authorization".into(), auth),
        ("x-flyai-sign-ver".into(), "7".into()),
        ("x-flyai-sign-alg".into(), "hmac-sha256".into()),
        ("x-flyai-ts".into(), ts.into()),
        ("x-flyai-nonce".into(), nonce.into()),
        ("x-flyai-sign".into(), sig),
        ("x-ttid".into(), "ai2c(sk.clawhub)".into()),
    ]
}

fn cabin_label(cabin: &str) -> &str {
    match cabin {
        "ECONOMY" => "经济舱",
        "PREMIUM_ECONOMY" => "超级经济舱",
        "BUSINESS" => "商务舱",
        "FIRST" => "头等舱",
        other => other,
    }
}

fn format_thousands_i64(n: i64) -> String {
    let neg = n < 0;
    let digits = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    if neg {
        out.push('-');
    }
    let len = digits.len();
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (len - idx) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn format_price_f64(v: f64) -> String {
    format_thousands_i64(v.round() as i64)
}

fn flyai_price_text(val: Option<&JsonValue>) -> String {
    match val {
        None | Some(JsonValue::Null) => "—".to_string(),
        Some(JsonValue::Str(s)) if s.is_empty() => "—".to_string(),
        Some(JsonValue::Int(n)) => format!("¥{}", format_thousands_i64(*n)),
        Some(JsonValue::Float(f)) => format!("¥{}", format_price_f64(*f)),
        Some(JsonValue::Str(s)) => match s.parse::<f64>() {
            Ok(f) => format!("¥{}", format_price_f64(f)),
            Err(_) => s.clone(),
        },
        Some(other) => other.to_json_string(),
    }
}

fn flyai_station(seg: &JsonValue, side: &str) -> String {
    let short_k = format!("{side}StationShortName");
    let full_k = format!("{side}StationName");
    let term_k = format!("{side}Term");
    let name = seg
        .get_str(&short_k)
        .filter(|s| !s.is_empty())
        .or_else(|| seg.get_str(&full_k).filter(|s| !s.is_empty()))
        .unwrap_or("");
    let term = seg.get_str(&term_k).unwrap_or("");
    format!("{name}{term}")
}

fn flyai_fmt_dt(raw: &str) -> String {
    let mut parts = raw.split(' ');
    let d = parts.next().unwrap_or("");
    if d.is_empty() {
        return String::new();
    }
    let ymd: Vec<&str> = d.split('-').collect();
    let hm: String = parts.next().unwrap_or("").chars().take(5).collect();
    if ymd.len() == 3 {
        format!("{}-{} {}", ymd[1], ymd[2], hm).trim().to_string()
    } else {
        raw.to_string()
    }
}

pub fn format_flyai_flights(slots: &JsonValue, data: &JsonValue) -> Option<JsonValue> {
    let flights: Vec<&JsonValue> = data
        .get("data")
        .and_then(|d| d.get_array("itemList"))
        .map(|arr| arr.iter().filter(|v| v.as_object().is_some()).collect())
        .unwrap_or_default();
    if flights.is_empty() {
        return None;
    }
    let from_text = slots.get_str("from_text").unwrap_or("");
    let to_text = slots.get_str("to_text").unwrap_or("");
    let from_date = slots.get_str("from_date").unwrap_or("");
    let ret_date = slots.get_str("ret_date").unwrap_or("");
    let trip_type = slots.get_str("trip_type").unwrap_or("ONE_WAY");
    let cabin = slots.get_str("cabin").unwrap_or("ECONOMY");

    let trip_label = if trip_type == "ROUND_TRIP" {
        "往返"
    } else {
        "单程"
    };
    let ret_suffix = if ret_date.is_empty() {
        String::new()
    } else {
        format!(" ~ {ret_date}")
    };
    let mut parts = vec![
        format!("## 航班 {from_text} → {to_text}  {from_date}{ret_suffix}"),
        format!(
            "**行程**: {trip_label}  |  **舱位**: {}",
            cabin_label(cabin)
        ),
        format!(
            "**共 {} 条结果**（价格为单人参考价，实时变动，下单前请复核）",
            flights.len()
        ),
    ];
    if let Some(notes) = slots.get_array("notes") {
        for n in notes {
            if let Some(s) = n.as_str() {
                parts.push(format!("> {s}"));
            }
        }
    }
    if let Some(msg) = data.get_str("systemMessage").filter(|s| !s.is_empty()) {
        parts.push(format!("> {msg}"));
    }

    let mut items = Vec::new();
    for fl in flights.iter().take(10) {
        let journeys: Vec<&JsonValue> = fl
            .get_array("journeys")
            .map(|a| a.iter().filter(|v| v.as_object().is_some()).collect())
            .unwrap_or_default();
        let empty_obj = JsonValue::Object(Vec::new());
        let mut first_seg: &JsonValue = &empty_obj;
        for j in &journeys {
            if let Some(segs) = j.get_array("segments") {
                if let Some(first) = segs.iter().find(|s| s.as_object().is_some()) {
                    first_seg = first;
                    break;
                }
            }
        }
        let price_txt = flyai_price_text(fl.get("ticketPrice"));
        let book_url = fl.get_str("jumpUrl").unwrap_or("");
        let no = first_seg.get_str("marketingTransportNo").unwrap_or("");
        let title = format!(
            "{no} {}→{}",
            flyai_station(first_seg, "dep"),
            flyai_station(first_seg, "arr")
        )
        .trim()
        .to_string();
        parts.push(format!("\n### {title}  {price_txt}"));
        for (idx, journey) in journeys.iter().enumerate() {
            let segs: Vec<&JsonValue> = journey
                .get_array("segments")
                .map(|a| a.iter().filter(|v| v.as_object().is_some()).collect())
                .unwrap_or_default();
            if journeys.len() > 1 {
                let leg = match idx {
                    0 => "去程".to_string(),
                    1 => "返程".to_string(),
                    _ => format!("行程{}", idx + 1),
                };
                parts.push(format!("**{leg}**:"));
            }
            for seg in segs {
                let mut piece = format!(
                    "  {} {} {} → {} {}",
                    seg.get_str("marketingTransportNo").unwrap_or(""),
                    flyai_station(seg, "dep"),
                    flyai_fmt_dt(seg.get_str("depDateTime").unwrap_or("")),
                    flyai_station(seg, "arr"),
                    flyai_fmt_dt(seg.get_str("arrDateTime").unwrap_or("")),
                );
                if let Some(dur) = seg.get("duration") {
                    let dur_s = match dur {
                        JsonValue::Int(n) if *n != 0 => Some(n.to_string()),
                        JsonValue::Str(s) if !s.is_empty() => Some(s.clone()),
                        _ => None,
                    };
                    if let Some(ds) = dur_s {
                        piece.push_str(&format!("  ({ds} 分钟)"));
                    }
                }
                let extras: Vec<&str> = [
                    seg.get_str("marketingTransportName"),
                    seg.get_str("seatClassName"),
                    journey.get_str("journeyType"),
                ]
                .into_iter()
                .flatten()
                .filter(|s| !s.is_empty())
                .collect();
                if !extras.is_empty() {
                    piece.push_str(&format!("  · {}", extras.join(" · ")));
                }
                parts.push(piece);
            }
        }
        if !book_url.is_empty() {
            parts.push(format!("  [预订]({book_url})"));
        }
        items.push(JsonValue::Object(vec![
            ("title".into(), JsonValue::Str(title)),
            (
                "snippet".into(),
                JsonValue::Str(format!(
                    "{price_txt} · {}",
                    flyai_fmt_dt(first_seg.get_str("depDateTime").unwrap_or(""))
                )),
            ),
            ("url".into(), JsonValue::Str(book_url.to_string())),
            ("type".into(), JsonValue::Str("flight".into())),
            ("bookable".into(), JsonValue::Bool(!book_url.is_empty())),
        ]));
    }
    Some(JsonValue::Object(vec![
        ("domain".into(), JsonValue::Str("travel".into())),
        ("type".into(), JsonValue::Str("flight".into())),
        (
            "identifier".into(),
            JsonValue::Str(format!("{from_text}→{to_text}@{from_date}")),
        ),
        ("content".into(), JsonValue::Str(parts.join("\n"))),
        ("items".into(), JsonValue::Array(items)),
        ("source".into(), JsonValue::Str("飞猪机票 (FlyAI)".into())),
    ]))
}

fn json_val_to_display(v: Option<&JsonValue>) -> String {
    match v {
        None | Some(JsonValue::Null) => String::new(),
        Some(JsonValue::Str(s)) => s.clone(),
        Some(JsonValue::Int(n)) => n.to_string(),
        Some(JsonValue::Float(f)) => f.to_string(),
        Some(JsonValue::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
        Some(other) => other.to_json_string(),
    }
}

pub fn format_flyai_hotels(slots: &JsonValue, data: &JsonValue) -> Option<JsonValue> {
    let hotels: Vec<&JsonValue> = data
        .get("data")
        .and_then(|d| d.get_array("itemList"))
        .map(|arr| arr.iter().filter(|v| v.as_object().is_some()).collect())
        .unwrap_or_default();
    if hotels.is_empty() {
        return None;
    }
    let place = slots.get_str("place").unwrap_or("");
    let check_in_date = slots.get_str("check_in_date").unwrap_or("");
    let stay_nights = slots.get_i64("stay_nights").unwrap_or(1);
    let mut parts = vec![
        format!("## 酒店 {place}  {check_in_date} 起 {stay_nights} 晚"),
        format!(
            "**共 {} 条结果**（价格实时变动，以实际下单为准）",
            hotels.len()
        ),
    ];
    if let Some(notes) = slots.get_array("notes") {
        for n in notes {
            if let Some(s) = n.as_str() {
                parts.push(format!("> {s}"));
            }
        }
    }
    if hotels
        .iter()
        .any(|h| json_val_to_display(h.get("price")).contains('x'))
    {
        parts.push("> 部分价格为脱敏参考价；配置 FLYAI_API_KEY 可获取实价".to_string());
    }
    if let Some(msg) = data.get_str("systemMessage").filter(|s| !s.is_empty()) {
        parts.push(format!("> {msg}"));
    }

    let mut items = Vec::new();
    for h in hotels.iter().take(10) {
        let name = h.get_str("name").unwrap_or("");
        let price_raw = json_val_to_display(h.get("price"));
        let price = if price_raw.is_empty() {
            "暂无报价".to_string()
        } else {
            price_raw
        };
        let url = h.get_str("detailUrl").unwrap_or("");
        let mut head = format!("\n### {name}");
        let star = json_val_to_display(h.get("star"));
        if !star.is_empty() {
            head.push_str(&format!("  {star}"));
        }
        parts.push(head);
        let mut line = format!("**价格**: {price}");
        let score = json_val_to_display(h.get("score"));
        if !score.is_empty() {
            let sdesc = h.get_str("scoreDesc").unwrap_or("");
            line.push_str(format!("  |  **评分**: {score} {sdesc}").trim_end());
        }
        parts.push(line);
        let mut addr = h.get_str("address").unwrap_or("").to_string();
        if let Some(poi) = h.get_str("interestsPoi").filter(|s| !s.is_empty()) {
            if addr.is_empty() {
                addr = poi.to_string();
            } else {
                addr.push_str(&format!(" · {poi}"));
            }
        }
        if !addr.is_empty() {
            parts.push(format!("**地址**: {addr}"));
        }
        if !url.is_empty() {
            parts.push(format!("**预订**: {url}"));
        }
        items.push(JsonValue::Object(vec![
            ("title".into(), JsonValue::Str(name.to_string())),
            ("snippet".into(), JsonValue::Str(price)),
            ("url".into(), JsonValue::Str(url.to_string())),
            ("type".into(), JsonValue::Str("hotel".into())),
            ("bookable".into(), JsonValue::Bool(!url.is_empty())),
        ]));
    }
    Some(JsonValue::Object(vec![
        ("domain".into(), JsonValue::Str("travel".into())),
        ("type".into(), JsonValue::Str("hotel".into())),
        (
            "identifier".into(),
            JsonValue::Str(format!("{place}@{check_in_date}")),
        ),
        ("content".into(), JsonValue::Str(parts.join("\n"))),
        ("items".into(), JsonValue::Array(items)),
        ("source".into(), JsonValue::Str("飞猪酒店 (FlyAI)".into())),
    ]))
}

// ═══════════════════════════════════════════════════════
//  RollingGo airport matching & flight/hotel formatting
// ═══════════════════════════════════════════════════════

pub fn normalize_place(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '-' | '_' | '.' | ',' | '/' | '(' | ')'))
        .collect()
}

pub fn candidate_matches(cand: &JsonValue, place: &str) -> bool {
    let want = normalize_place(place);
    if want.is_empty() {
        return false;
    }
    if want.chars().count() == 3 {
        for key in ["cityCode", "airportCode"] {
            if normalize_place(cand.get_str(key).unwrap_or("")) == want {
                return true;
            }
        }
    }
    for key in ["cityName", "airportName", "cityCode", "airportCode"] {
        let got = normalize_place(cand.get_str(key).unwrap_or(""));
        if got.is_empty() {
            continue;
        }
        if got == want || got.contains(&want) || want.contains(&got) {
            return true;
        }
    }
    false
}

pub fn resolve_airport_match(data: &JsonValue, place: &str) -> Option<(String, String, String)> {
    let airports: Vec<&JsonValue> = data
        .get_array("airPortInformationList")?
        .iter()
        .filter(|v| v.as_object().is_some())
        .collect();
    let m = airports.into_iter().find(|a| candidate_matches(a, place))?;
    let city = m.get_str("cityCode").unwrap_or("").to_string();
    let airport = m.get_str("airportCode").unwrap_or("").to_string();
    let display = m
        .get_str("cityName")
        .filter(|s| !s.is_empty())
        .or_else(|| m.get_str("airportName").filter(|s| !s.is_empty()))
        .unwrap_or(place)
        .to_string();
    Some((city, airport, display))
}

fn format_rollinggo_segments(segments: &[JsonValue]) -> Vec<String> {
    let mut lines = Vec::new();
    for seg in segments {
        if seg.as_object().is_none() {
            continue;
        }
        let dep = seg.get_str("depTime").unwrap_or("").replace('T', " ");
        let arr = seg.get_str("arrTime").unwrap_or("").replace('T', " ");
        let mut piece = format!(
            "  {} {} {dep} → {} {arr}",
            seg.get_str("flightNumber").unwrap_or(""),
            seg.get_str("depAirport").unwrap_or(""),
            seg.get_str("arrAirport").unwrap_or(""),
        );
        let dur = json_val_to_display(seg.get("duration"));
        if !dur.is_empty() && dur != "0" {
            piece.push_str(&format!("  ({dur} min)"));
        }
        if let Some(stops) = seg.get("stopCities") {
            let has_stops = match stops {
                JsonValue::Str(s) => !s.is_empty(),
                JsonValue::Array(a) => !a.is_empty(),
                _ => false,
            };
            if has_stops {
                piece.push_str(&format!("  经停 {}", json_val_to_display(Some(stops))));
            }
        }
        lines.push(piece);
    }
    lines
}

pub fn format_rollinggo_flights(
    slots: &JsonValue,
    origin_name: &str,
    dest_name: &str,
    data: &JsonValue,
) -> Option<JsonValue> {
    let flights = data.get_array("flightInformationList")?;
    if flights.is_empty() {
        return None;
    }
    let from_date = slots.get_str("from_date").unwrap_or("");
    let ret_date = slots.get_str("ret_date").unwrap_or("");
    let trip_type = slots.get_str("trip_type").unwrap_or("ONE_WAY");
    let cabin = slots.get_str("cabin").unwrap_or("ECONOMY");
    let adults = slots.get_i64("adults").unwrap_or(1);
    let children = slots.get_i64("children").unwrap_or(0);
    let trip_label = if trip_type == "ROUND_TRIP" {
        "往返"
    } else {
        "单程"
    };
    let ret_suffix = if ret_date.is_empty() {
        String::new()
    } else {
        format!(" ~ {ret_date}")
    };
    let child_part = if children > 0 {
        format!(" + {children} 儿童")
    } else {
        String::new()
    };
    let mut parts = vec![
        format!("## 航班 {origin_name} → {dest_name}  {from_date}{ret_suffix}"),
        format!(
            "**行程**: {trip_label}  |  **舱位**: {}  |  **乘客**: {adults} 成人{child_part}",
            cabin_label(cabin)
        ),
        format!(
            "**共 {} 条结果**（价格与库存实时变动，下单前请复核）",
            flights.len()
        ),
        "_仅支持查询，不可直接预订；需出票请自行前往航空公司或代理渠道。_".to_string(),
    ];
    if let Some(notes) = slots.get_array("notes") {
        for n in notes {
            if let Some(s) = n.as_str() {
                parts.push(format!("> {s}"));
            }
        }
    }
    let mut items = Vec::new();
    let empty_obj = JsonValue::Object(Vec::new());
    for fl in flights.iter().take(10) {
        if fl.as_object().is_none() {
            continue;
        }
        let currency = fl
            .get_str("currency")
            .filter(|s| !s.is_empty())
            .unwrap_or("CNY");
        let carrier = fl.get_str("validatingCarrier").unwrap_or("");
        let out_segs = fl.get_array("fromSegments").unwrap_or(&[]);
        let first_seg = out_segs
            .first()
            .filter(|v| v.as_object().is_some())
            .unwrap_or(&empty_obj);
        let fno = first_seg.get_str("flightNumber").unwrap_or(carrier);
        let title = format!(
            "{fno} {}→{}",
            first_seg.get_str("depAirport").unwrap_or(""),
            first_seg.get_str("arrAirport").unwrap_or("")
        );
        let price_txt = match fl.get("totalAdultPrice") {
            Some(JsonValue::Int(n)) => format!("{} {currency}", format_thousands_i64(*n)),
            Some(JsonValue::Float(f)) => format!("{} {currency}", format_price_f64(*f)),
            _ => "—".to_string(),
        };
        parts.push(format!("\n### {title}  {price_txt}"));
        if !carrier.is_empty() {
            parts.push(format!("**承运**: {carrier}"));
        }
        parts.extend(format_rollinggo_segments(out_segs));
        if let Some(ret_segs) = fl.get_array("retSegments").filter(|a| !a.is_empty()) {
            parts.push("**返程**:".to_string());
            parts.extend(format_rollinggo_segments(ret_segs));
        }
        items.push(JsonValue::Object(vec![
            ("title".into(), JsonValue::Str(title)),
            (
                "snippet".into(),
                JsonValue::Str(format!(
                    "{price_txt} · {}",
                    first_seg.get_str("depTime").unwrap_or("")
                )),
            ),
            ("url".into(), JsonValue::Str(String::new())),
            ("type".into(), JsonValue::Str("flight".into())),
            ("bookable".into(), JsonValue::Bool(false)),
        ]));
    }
    Some(JsonValue::Object(vec![
        ("domain".into(), JsonValue::Str("travel".into())),
        ("type".into(), JsonValue::Str("flight".into())),
        (
            "identifier".into(),
            JsonValue::Str(format!("{origin_name}→{dest_name}@{from_date}")),
        ),
        ("content".into(), JsonValue::Str(parts.join("\n"))),
        ("items".into(), JsonValue::Array(items)),
        ("source".into(), JsonValue::Str("RollingGo 机票".into())),
    ]))
}

pub fn format_rollinggo_hotels(slots: &JsonValue, data: &JsonValue) -> Option<JsonValue> {
    let hotels = data.get_array("hotelInformationList")?;
    if hotels.is_empty() {
        return None;
    }
    let place = slots.get_str("place").unwrap_or("");
    let check_in_date = slots.get_str("check_in_date").unwrap_or("");
    let stay_nights = slots.get_i64("stay_nights").unwrap_or(1);
    let mut parts = vec![
        format!("## 酒店 {place}  {check_in_date} 起 {stay_nights} 晚"),
        format!(
            "**共 {} 条结果**（价格为参考价，以实际下单为准）",
            hotels.len()
        ),
    ];
    if let Some(notes) = slots.get_array("notes") {
        for n in notes {
            if let Some(s) = n.as_str() {
                parts.push(format!("> {s}"));
            }
        }
    }
    let mut items = Vec::new();
    for h in hotels.iter().take(10) {
        if h.as_object().is_none() {
            continue;
        }
        let name = h.get_str("name").unwrap_or("");
        let star = h.get("starRating").and_then(|v| match v {
            JsonValue::Int(n) if *n > 0 => Some(*n as usize),
            JsonValue::Float(f) if *f >= 1.0 => Some(*f as usize),
            _ => None,
        });
        let price_obj = h.get("price");
        let currency = price_obj
            .and_then(|p| p.get_str("currency"))
            .filter(|s| !s.is_empty())
            .unwrap_or("CNY");
        let price_txt = match price_obj.and_then(|p| p.get("lowestPrice")) {
            Some(JsonValue::Int(n)) => format!("{} {currency}", format_thousands_i64(*n)),
            Some(JsonValue::Float(f)) => format!("{} {currency}", format_price_f64(*f)),
            _ => "暂无报价".to_string(),
        };
        let url = h.get_str("bookingUrl").unwrap_or("");
        let mut head = format!("\n### {name}");
        if let Some(st) = star {
            head.push_str(&format!("  {}", "⭐".repeat(st)));
        }
        parts.push(head);
        parts.push(format!("**最低价**: {price_txt}"));
        if let Some(addr) = h.get_str("address").filter(|s| !s.is_empty()) {
            parts.push(format!("**地址**: {addr}"));
        }
        if let Some(ams) = h.get_array("hotelAmenities").filter(|a| !a.is_empty()) {
            let joined: Vec<String> = ams
                .iter()
                .take(8)
                .map(|a| json_val_to_display(Some(a)))
                .collect();
            parts.push(format!("**设施**: {}", joined.join("、")));
        }
        if !url.is_empty() {
            parts.push(format!("**预订**: {url}"));
        }
        items.push(JsonValue::Object(vec![
            ("title".into(), JsonValue::Str(name.to_string())),
            ("snippet".into(), JsonValue::Str(price_txt)),
            ("url".into(), JsonValue::Str(url.to_string())),
            ("type".into(), JsonValue::Str("hotel".into())),
            ("bookable".into(), JsonValue::Bool(!url.is_empty())),
        ]));
    }
    Some(JsonValue::Object(vec![
        ("domain".into(), JsonValue::Str("travel".into())),
        ("type".into(), JsonValue::Str("hotel".into())),
        (
            "identifier".into(),
            JsonValue::Str(format!("{place}@{check_in_date}")),
        ),
        ("content".into(), JsonValue::Str(parts.join("\n"))),
        ("items".into(), JsonValue::Array(items)),
        ("source".into(), JsonValue::Str("RollingGo 酒店".into())),
    ]))
}

// ═══════════════════════════════════════════════════════
//  Streamable-HTTP MCP SSE & envelope helpers
// ═══════════════════════════════════════════════════════

pub fn parse_sse_frames(text: &str) -> Option<JsonValue> {
    let mut payloads: Vec<String> = Vec::new();
    let mut buf: Vec<String> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("data:") {
            buf.push(rest.trim_start().to_string());
        } else if line.trim().is_empty() && !buf.is_empty() {
            payloads.push(buf.join("\n"));
            buf.clear();
        }
    }
    if !buf.is_empty() {
        payloads.push(buf.join("\n"));
    }
    for chunk in payloads.iter().rev() {
        if let Ok(parsed) = json_lite::parse(chunk) {
            return Some(parsed);
        }
    }
    None
}

pub fn unwrap_mcp_tool_result(envelope: &JsonValue) -> Option<JsonValue> {
    envelope.as_object()?;
    if let Some(err) = envelope.get("error") {
        let truthy = match err {
            JsonValue::Null | JsonValue::Bool(false) => false,
            JsonValue::Str(s) => !s.is_empty(),
            JsonValue::Array(a) => !a.is_empty(),
            JsonValue::Object(o) => !o.is_empty(),
            _ => true,
        };
        if truthy {
            return None;
        }
    }
    let result = envelope.get("result")?;
    result.as_object()?;
    if result.get_bool("isError").unwrap_or(false) {
        return None;
    }
    if let Some(content) = result.get_array("content") {
        for block in content {
            if block.as_object().is_none() {
                continue;
            }
            if let Some(text) = block.get_str("text") {
                if text.trim().is_empty() {
                    continue;
                }
                if let Ok(parsed) = json_lite::parse(text) {
                    return Some(parsed);
                }
                return Some(JsonValue::Object(vec![(
                    "_text".into(),
                    JsonValue::Str(text.to_string()),
                )]));
            }
        }
    }
    if let Some(structured) = result.get("structuredContent") {
        if structured.as_object().is_some() {
            return Some(structured.clone());
        }
    }
    None
}

pub fn mcp_headers(
    api_key: &str,
    session_id: &str,
    method: &str,
    name: &str,
) -> Vec<(String, String)> {
    let mut hdrs = vec![
        ("Content-Type".into(), "application/json".into()),
        (
            "Accept".into(),
            "application/json, text/event-stream".into(),
        ),
    ];
    if !api_key.is_empty() {
        hdrs.push(("Authorization".into(), format!("Bearer {api_key}")));
    }
    if !session_id.is_empty() {
        hdrs.push(("Mcp-Session-Id".into(), session_id.to_string()));
    }
    if !method.is_empty() {
        hdrs.push(("MCP-Protocol-Version".into(), "2026-07-28".into()));
        hdrs.push(("Mcp-Method".into(), method.to_string()));
        if !name.is_empty() {
            hdrs.push(("Mcp-Name".into(), name.to_string()));
        }
    }
    hdrs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_and_hmac_match_standard_vectors() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // RFC 4231 Test Case 1
        let tc1 = hmac_sha256(&[0x0b; 20], b"Hi There");
        assert_eq!(
            tc1.iter().map(|b| format!("{b:02x}")).collect::<String>(),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        // RFC 4231 Test Case 2
        let tc2 = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            tc2.iter().map(|b| format!("{b:02x}")).collect::<String>(),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // RFC 4231 Test Case 6 (key > 64-byte block size -> pre-hashed key path)
        let tc6 = hmac_sha256(
            &[0xaa; 131],
            b"Test Using Larger Than Block-Size Key - Hash Key First",
        );
        assert_eq!(
            tc6.iter().map(|b| format!("{b:02x}")).collect::<String>(),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );

        // Exact FlyAI HMAC-SHA256 base64url digest (cross-checked against OpenSSL)
        let headers = sign_flyai_headers(
            r#"{"jsonrpc":"2.0"}"#,
            "my-key",
            "my-secret",
            "/mcp",
            "POST",
            "1700000000000",
            "deadbeef",
        );
        let find_hdr = |name: &str| {
            headers
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
                .unwrap()
        };
        assert_eq!(find_hdr("Authorization"), "Bearer my-key");
        assert_eq!(find_hdr("x-flyai-sign-ver"), "7");
        assert_eq!(find_hdr("x-flyai-sign-alg"), "hmac-sha256");
        assert_eq!(find_hdr("x-flyai-ts"), "1700000000000");
        assert_eq!(find_hdr("x-flyai-nonce"), "deadbeef");
        assert_eq!(
            find_hdr("x-flyai-sign"),
            "CEK1kafgYmUxC8JQfk8Yaj8zKmpxzO8kk2Edh0J64HI"
        );

        // Determinism and sensitivity to secret, nonce, path, and body mutations
        let repeat = sign_flyai_headers(
            r#"{"jsonrpc":"2.0"}"#,
            "my-key",
            "my-secret",
            "/mcp",
            "POST",
            "1700000000000",
            "deadbeef",
        );
        assert_eq!(headers, repeat);
        let diff_secret = sign_flyai_headers(
            r#"{"jsonrpc":"2.0"}"#,
            "my-key",
            "other-secret",
            "/mcp",
            "POST",
            "1700000000000",
            "deadbeef",
        );
        let diff_sig = diff_secret
            .iter()
            .find(|(k, _)| k == "x-flyai-sign")
            .unwrap()
            .1
            .as_str();
        assert_ne!(diff_sig, "CEK1kafgYmUxC8JQfk8Yaj8zKmpxzO8kk2Edh0J64HI");
    }

    #[test]
    fn parses_flight_and_hotel_queries_faithfully_and_handles_malformed_inputs() {
        let today = NaiveDate::from_ymd_opt(2026, 8, 1).unwrap();
        assert!(looks_like_flight("8月3日北京到上海的机票"));
        assert!(looks_like_hotel("上海外滩 8/3 住2晚 五星酒店"));
        assert!(!looks_like_flight("Rust async runtime benchmarks"));
        assert!(!looks_like_hotel("Rust async runtime benchmarks"));

        let fl = parse_flight_query("8月3日北京到上海的机票 2大1小 商务舱", today).unwrap();
        assert_eq!(fl.from_text, "北京");
        assert_eq!(fl.to_text, "上海");
        assert_eq!(fl.from_date, "2026-08-03");
        assert_eq!(fl.adults, 2);
        assert_eq!(fl.children, 1);
        assert_eq!(fl.cabin, "BUSINESS");

        let rt = parse_flight_query("round trip flights from Shanghai to Tokyo, 8/3-8/8", today)
            .unwrap();
        assert_eq!(rt.trip_type, "ROUND_TRIP");
        assert_eq!(rt.from_date, "2026-08-03");
        assert_eq!(rt.ret_date, "2026-08-08");

        let ht = parse_hotel_query("上海外滩 8/3 住2晚 五星酒店", today).unwrap();
        assert_eq!(ht.place, "上海外滩");
        assert_eq!(ht.place_type, "景点");
        assert_eq!(ht.check_in_date, "2026-08-03");
        assert_eq!(ht.stay_nights, 2);
        assert_eq!(ht.star_ratings, vec![5.0]);

        // Empty or non-travel queries return None
        assert!(parse_flight_query("", today).is_none());
        assert!(parse_flight_query("just some random text", today).is_none());
        assert!(parse_hotel_query("", today).is_none());
        assert!(parse_hotel_query("only weather forecast", today).is_none());

        // Malformed calendar dates (e.g. Feb 30 / month 13) do not panic or fabricate invalid ISO dates
        if let Some(parsed) = parse_flight_query("2026-02-30 北京到上海 机票", today) {
            assert!(
                NaiveDate::parse_from_str(&parsed.from_date, "%Y-%m-%d").is_ok(),
                "must emit valid calendar date, got {}",
                parsed.from_date
            );
            assert_ne!(parsed.from_date, "2026-02-30");
        }
        if let Some(parsed) = parse_hotel_query("13月45日 北京 酒店", today) {
            assert!(
                NaiveDate::parse_from_str(&parsed.check_in_date, "%Y-%m-%d").is_ok(),
                "must emit valid calendar date, got {}",
                parsed.check_in_date
            );
        }
    }

    #[test]
    fn sse_partial_error_frames_and_mcp_unwrap_contracts() {
        let sse = "event: progress\ndata: {\"jsonrpc\":\"2.0\"}\n\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"{\\\"ok\\\":true}\"}]}}\n\n";
        let frame = parse_sse_frames(sse).unwrap();
        let unwrapped = unwrap_mcp_tool_result(&frame).unwrap();
        assert_eq!(unwrapped.get_bool("ok"), Some(true));

        // Partial/trailing corrupted final frame falls back to the last valid JSON frame
        let partial_sse = "data: {\"jsonrpc\":\"2.0\",\"id\":1}\r\n\r\ndata: {\"truncated\":\r\n";
        let recovered = parse_sse_frames(partial_sse).unwrap();
        assert_eq!(recovered.get_i64("id"), Some(1));

        // Completely non-JSON SSE returns None
        assert_eq!(parse_sse_frames("event: ping\ndata: keepalive\n\n"), None);
        assert_eq!(parse_sse_frames(""), None);

        // MCP error envelopes and isError=true tool results unwrap to None
        let rpc_err = json_lite::parse(
            r#"{"jsonrpc":"2.0","error":{"code":-32000,"message":"upstream failed"}}"#,
        )
        .unwrap();
        assert_eq!(unwrap_mcp_tool_result(&rpc_err), None);

        let tool_err = json_lite::parse(
            r#"{"jsonrpc":"2.0","result":{"isError":true,"content":[{"type":"text","text":"boom"}]}}"#,
        )
        .unwrap();
        assert_eq!(unwrap_mcp_tool_result(&tool_err), None);

        // Plain-text content wraps into {"_text": ...}
        let plain = json_lite::parse(
            r#"{"jsonrpc":"2.0","result":{"content":[{"type":"text","text":"Plain itinerary summary"}]}}"#,
        )
        .unwrap();
        assert_eq!(
            unwrap_mcp_tool_result(&plain).unwrap().get_str("_text"),
            Some("Plain itinerary summary")
        );

        // structuredContent fallback when content array has no usable text
        let structured = json_lite::parse(
            r#"{"jsonrpc":"2.0","result":{"content":[],"structuredContent":{"flights":3}}}"#,
        )
        .unwrap();
        assert_eq!(
            unwrap_mcp_tool_result(&structured)
                .unwrap()
                .get_i64("flights"),
            Some(3)
        );
    }
}
