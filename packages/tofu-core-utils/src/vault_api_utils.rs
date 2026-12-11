//! Pure-Rust domain engine for Cluster F:
//!   - `packages/tofu-core-utils/src` (terminal QR art detector, corner-finder validator, grayscale PNG encoder, signature)
//!   - `packages/tofu-front-rs/host/src/routes/credentials.rs` (name/hint/meta/env-var/index/plan/revision/pypirc helpers)
//!   - `packages/tofu-front-rs/host/src/routes/fernet.rs` (secret hint, binding builders, envelope verification)
//!   - `packages/tofu-core-utils/src` & `packages/tofu-core-utils/src/json_store.rs` (string-aware JSONC stripper, excludes merge)
//!   - `packages/tofu-core-utils/src` (pricing normalization, model entry normalization, routing cost)
//!   - `packages/tofu-front-rs/host/src/routes/mod.rs` (proxy JSON percent-unquoting, unknown-key guard, typed field extractors)
//!   - `packages/tofu-core-rs/src/engine/serve/attachment_input.rs` (budget, source URL, ref projection, bounded chunks, model block formatting)
//!   - `packages/tofu-front-rs/host/src/routes/envelopes.rs` & `packages/tofu-front-rs/host/src/routes/envelopes.rs` (RFC 7807 v4 problem derivation, passthrough body, path rewrite, envelope)
//!   - `packages/tofu-core-utils/src` (LLM JSON repair engine, bracket-match fix, safe_float)
//!   - `packages/tofu-core-utils/src` (string/comment-aware CSS minifier + content hash)
//!   - `packages/tofu-contracts/src/generated_events_v1.rs` (execution clock validation, envelope stamp/strip/readability)
//!   - `packages/tofu-core-utils/src` (8-rule volatile token normalizer)
//!   - `packages/tofu-core-utils/src` (branch title regex classifier)
//!   - `packages/tofu-core-utils/src` (navigation target markdown directory builder)
//!   - `packages/tofu-core-utils/src` (request ID / declared choice / answered round / answer preservation)
//!   - `packages/tofu-manager/src` (marker classifier, clean/drained transition, boot ring, storm detector)
//!   - `packages/tofu-core-utils/src` (PEP 503 canonical name, ext suffix parser, duplicate/shadow analyzer)
//!   - `packages/tofu-core-utils/src/artifacts` (rich response block semantic validator)
//!   - `frontend/src/settings-panels` (nav button/marker stripper, marker finder, fragment injector)
//!   - `packages/tofu-core-utils/src/network_auth` (IP public classifier & URL syntax/allow-list precheck)
//!   - `packages/tofu-core-utils/src`, `packages/tofu-core-utils/src`, `packages/tofu-core-utils/src`

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::OnceLock;

use base64::engine::general_purpose::STANDARD as B64_STD;
use base64::Engine as _;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use percent_encoding::{percent_decode_str, utf8_percent_encode, NON_ALPHANUMERIC};
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use url::Url;

use crate::cost_engine::py_round;
use crate::error::{CoreError, CoreResult};
use crate::pycompat::{py_str, py_strip, py_truthy, strict_int};

fn take_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn bad_request(msg: impl Into<String>, field: Option<&str>) -> CoreError {
    match field {
        Some(f) if !f.is_empty() => {
            CoreError::new("BadRequest", msg).with_field("field", Value::String(f.to_owned()))
        }
        _ => CoreError::new("BadRequest", msg),
    }
}

fn coerce_f64_opt(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

// ============================================================================
// 1. packages/tofu-core-utils/src
// ============================================================================

const QR_FINDER: [[u8; 7]; 7] = [
    [1, 1, 1, 1, 1, 1, 1],
    [1, 0, 0, 0, 0, 0, 1],
    [1, 0, 1, 1, 1, 0, 1],
    [1, 0, 1, 1, 1, 0, 1],
    [1, 0, 1, 1, 1, 0, 1],
    [1, 0, 0, 0, 0, 0, 1],
    [1, 1, 1, 1, 1, 1, 1],
];

const QR_UPPER_HALF: char = '\u{2580}';
const QR_LOWER_HALF: char = '\u{2584}';
const QR_FULL_BLOCK: char = '\u{2588}';
const QR_MAX_SCAN_CHARS: usize = 512 * 1024;
const QR_MAX_QRS: usize = 4;
const QR_MIN_BLOCK_LINES: usize = 8;

fn is_qr_solid(c: char) -> bool {
    matches!(
        c,
        '\u{2588}' | '#' | '@' | '\u{2593}' | '\u{2592}' | '\u{25a0}'
    )
}

fn is_qr_art_glyph(c: char) -> bool {
    is_qr_solid(c) || c == QR_UPPER_HALF || c == QR_LOWER_HALF
}

fn qr_ansi_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\x1b\[[0-9;?]*[a-zA-Z]").unwrap())
}

fn qr_finder_at(m: &[Vec<u8>], top: usize, left: usize) -> bool {
    for (dy, expected_row) in QR_FINDER.iter().enumerate() {
        let row = &m[top + dy];
        for (dx, &exp) in expected_row.iter().enumerate() {
            if row[left + dx] != exp {
                return false;
            }
        }
    }
    true
}

pub fn qr_is_valid_matrix(m: &[Vec<u8>]) -> bool {
    if m.is_empty() || m[0].is_empty() {
        return false;
    }
    let h = m.len();
    let w = m[0].len();
    if h != w || !(21..=177).contains(&h) || (h - 17) % 4 != 0 {
        return false;
    }
    if m.iter().any(|r| r.len() != w) {
        return false;
    }
    qr_finder_at(m, 0, 0) && qr_finder_at(m, 0, w - 7) && qr_finder_at(m, h - 7, 0)
}

fn qr_trim(m: &[Vec<u8>]) -> Vec<Vec<u8>> {
    if m.is_empty() || m[0].is_empty() {
        return Vec::new();
    }
    let mut top = 0usize;
    let mut bot = m.len() - 1;
    let mut left = 0usize;
    let mut right = m[0].len() - 1;

    let uniform_row = |i: usize, lo: usize, hi: usize| -> bool {
        let v = m[i][lo];
        (lo..=hi).all(|j| m[i][j] == v)
    };
    let uniform_col = |j: usize, lo: usize, hi: usize| -> bool {
        let v = m[lo][j];
        (lo..=hi).all(|i| m[i][j] == v)
    };

    let mut changed = true;
    while changed && top < bot && left < right {
        changed = false;
        if uniform_row(top, left, right) {
            top += 1;
            changed = true;
        }
        if bot > top && uniform_row(bot, left, right) {
            bot -= 1;
            changed = true;
        }
        if uniform_col(left, top, bot) {
            left += 1;
            changed = true;
        }
        if right > left && uniform_col(right, top, bot) {
            right -= 1;
            changed = true;
        }
    }
    m[top..=bot]
        .iter()
        .map(|r| r[left..=right].to_vec())
        .collect()
}

fn qr_collapse_columns(m: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    if m.is_empty() || m[0].is_empty() {
        return m;
    }
    let h = m.len();
    let w = m[0].len();
    if h == 0 || w % h != 0 {
        return m;
    }
    let k = w / h;
    if k < 2 {
        return m;
    }
    m.into_iter()
        .map(|row| row.into_iter().step_by(k).collect())
        .collect()
}

fn qr_grid_half_block(lines: &[Vec<char>], solid_is_dark: bool) -> Vec<Vec<u8>> {
    let mut out = Vec::with_capacity(lines.len() * 2);
    for line in lines {
        let mut top = Vec::with_capacity(line.len());
        let mut bot = Vec::with_capacity(line.len());
        for &ch in line {
            let (mut t, mut b) = match ch {
                QR_FULL_BLOCK => (1u8, 1u8),
                QR_UPPER_HALF => (1u8, 0u8),
                QR_LOWER_HALF => (0u8, 1u8),
                _ => (0u8, 0u8),
            };
            if !solid_is_dark {
                t = 1 - t;
                b = 1 - b;
            }
            top.push(t);
            bot.push(b);
        }
        out.push(top);
        out.push(bot);
    }
    out
}

fn qr_grid_cells(lines: &[Vec<char>], solid_is_dark: bool) -> Vec<Vec<u8>> {
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        let mut row = Vec::with_capacity(line.len());
        for &ch in line {
            let v = u8::from(is_qr_solid(ch));
            row.push(if solid_is_dark { v } else { 1 - v });
        }
        out.push(row);
    }
    out
}

pub fn qr_detect_terminal_matrices(text: &str) -> Vec<Vec<Vec<u8>>> {
    if text.is_empty() || text.chars().count() > QR_MAX_SCAN_CHARS {
        return Vec::new();
    }
    if !text.chars().any(is_qr_art_glyph) {
        return Vec::new();
    }
    let clean = qr_ansi_re().replace_all(text, "");
    let lines: Vec<Vec<char>> = clean.split('\n').map(|l| l.chars().collect()).collect();
    let mut blocks: Vec<Vec<Vec<char>>> = Vec::new();
    let mut run: Vec<usize> = Vec::new();
    for idx in 0..=lines.len() {
        if idx < lines.len() && lines[idx].iter().copied().any(is_qr_art_glyph) {
            run.push(idx);
            continue;
        }
        if run.len() >= QR_MIN_BLOCK_LINES {
            let start = run[0];
            let end = *run.last().unwrap();
            let width = lines[start..=end].iter().map(Vec::len).max().unwrap_or(0);
            let mut seg = Vec::with_capacity(end - start + 1);
            for ln in &lines[start..=end] {
                let mut padded = ln.clone();
                padded.resize(width, ' ');
                seg.push(padded);
            }
            blocks.push(seg);
        }
        run.clear();
    }

    let mut found = Vec::new();
    for blk in &blocks {
        'block: for use_half in [true, false] {
            for solid_is_dark in [true, false] {
                let grid = if use_half {
                    qr_grid_half_block(blk, solid_is_dark)
                } else {
                    qr_grid_cells(blk, solid_is_dark)
                };
                let cand = qr_collapse_columns(qr_trim(&grid));
                if qr_is_valid_matrix(&cand) {
                    found.push(cand);
                    break 'block;
                }
            }
        }
        if found.len() >= QR_MAX_QRS {
            break;
        }
    }
    found
}

fn png_chunk(chunk_type: &[u8; 4], data: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(chunk_type);
    hasher.update(data);
    out.extend_from_slice(&hasher.finalize().to_be_bytes());
}

/// Pure-Rust grayscale 8-bit PNG encoder matching Pillow's nearest-neighbour QR render.
pub fn qr_matrix_to_png_data_uri(matrix: &[Vec<u8>], scale: usize, quiet: usize) -> String {
    if matrix.is_empty() || matrix[0].is_empty() {
        return String::new();
    }
    let h = matrix.len();
    let w = matrix[0].len();
    let scale = scale.max(1);
    let out_w = (w + 2 * quiet) * scale;
    let out_h = (h + 2 * quiet) * scale;
    if out_w == 0 || out_h == 0 || out_w > 8192 || out_h > 8192 {
        return String::new();
    }

    let mut raw_scanlines = Vec::with_capacity(out_h * (1 + out_w));
    let white_row = vec![255u8; out_w];
    for my in 0..(h + 2 * quiet) {
        let mut row_pixels = Vec::with_capacity(out_w);
        if my < quiet || my >= quiet + h {
            row_pixels.extend_from_slice(&white_row);
        } else {
            let src_row = &matrix[my - quiet];
            row_pixels.extend(std::iter::repeat_n(255u8, quiet * scale));
            for x in 0..w {
                let px = if src_row.get(x).copied().unwrap_or(0) != 0 {
                    0u8
                } else {
                    255u8
                };
                row_pixels.extend(std::iter::repeat_n(px, scale));
            }
            row_pixels.extend(std::iter::repeat_n(255u8, quiet * scale));
        }
        for _ in 0..scale {
            raw_scanlines.push(0u8); // PNG filter type 0 (None)
            raw_scanlines.extend_from_slice(&row_pixels);
        }
    }

    let mut enc = ZlibEncoder::new(Vec::new(), Compression::best());
    if enc.write_all(&raw_scanlines).is_err() {
        return String::new();
    }
    let Ok(compressed) = enc.finish() else {
        return String::new();
    };

    let mut png = Vec::with_capacity(64 + compressed.len());
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]); // PNG signature
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&(out_w as u32).to_be_bytes());
    ihdr.extend_from_slice(&(out_h as u32).to_be_bytes());
    ihdr.push(8); // bit depth
    ihdr.push(0); // color type: grayscale
    ihdr.push(0); // compression
    ihdr.push(0); // filter
    ihdr.push(0); // interlace
    png_chunk(b"IHDR", &ihdr, &mut png);
    png_chunk(b"IDAT", &compressed, &mut png);
    png_chunk(b"IEND", &[], &mut png);

    format!("data:image/png;base64,{}", B64_STD.encode(&png))
}

pub fn qr_signature(uri: &str) -> String {
    if uri.is_empty() {
        return String::new();
    }
    let ascii: Vec<u8> = uri.bytes().filter(u8::is_ascii).collect();
    let digest = hex::encode(Sha256::digest(&ascii));
    digest[..16].to_owned()
}

pub fn qr_value_to_matrix(v: &Value) -> Vec<Vec<u8>> {
    let Some(rows) = v.as_array() else {
        return Vec::new();
    };
    rows.iter()
        .map(|row| {
            row.as_array()
                .map(|cells| cells.iter().map(|c| u8::from(py_truthy(c))).collect())
                .unwrap_or_default()
        })
        .collect()
}

// ============================================================================
// 2. packages/tofu-front-rs/host/src/routes/credentials.rs
// ============================================================================

fn vault_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z0-9][a-z0-9_.-]{0,63}$").unwrap())
}

fn vault_env_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^A-Z0-9]+").unwrap())
}

fn vault_ws_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+").unwrap())
}

fn vault_pypirc_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^\s*password\s*=\s*(\S+)\s*$").unwrap())
}

pub fn vault_normalize_name(raw: &str) -> CoreResult<String> {
    let n = py_strip(raw).to_lowercase();
    if n.is_empty() {
        return Err(bad_request("name is required", Some("name")));
    }
    if !vault_name_re().is_match(&n) {
        return Err(bad_request(
            format!(
                "'{n}' is not a valid credential name — use lowercase letters, digits, dot/dash/underscore, 1-64 chars, starting alphanumeric."
            ),
            None,
        ));
    }
    Ok(n)
}

pub fn vault_hint(value: &str) -> String {
    let v = py_strip(value);
    let chars: Vec<char> = v.chars().collect();
    if chars.len() <= 8 {
        return "****".to_owned();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}\u{2026}{tail}")
}

pub fn vault_env_var_name(entry: &str) -> String {
    let up = entry.to_uppercase();
    let replaced = vault_env_re().replace_all(&up, "_");
    replaced.trim_matches('_').to_owned()
}

pub fn vault_is_channel_entry(v: &Value) -> bool {
    let Some(s) = v.as_str() else {
        return false;
    };
    py_strip(s).to_lowercase().starts_with("channel.")
}

pub fn vault_meta(name: &str, row: &Value) -> Value {
    let m = row.as_object();
    let hint = m
        .and_then(|o| o.get("hint"))
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_else(|| "****".into());
    let note = m
        .and_then(|o| o.get("note"))
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    let created = coerce_f64_opt(m.and_then(|o| o.get("created_at"))).unwrap_or(0.0);
    let updated = coerce_f64_opt(m.and_then(|o| o.get("updated_at"))).unwrap_or(0.0);
    json!({
        "name": name,
        "hint": hint,
        "note": note,
        "created_at": created,
        "updated_at": updated,
    })
}

pub fn vault_entry_revision(ct: &str) -> String {
    hex::encode(Sha256::digest(ct.as_bytes()))
}

pub fn vault_requested_run_command_names(names: &Value) -> CoreResult<Vec<String>> {
    let items: &[Value] = match names {
        Value::Null => &[],
        Value::Array(a) => a.as_slice(),
        _ => {
            return Err(CoreError::value(
                "credentials must be an array of vault entry names",
            ));
        }
    };
    if items.len() > 16 {
        return Err(CoreError::value("credentials accepts at most 16 entries"));
    }
    let mut requested = Vec::new();
    let mut seen = HashSet::new();
    for raw in items {
        let Some(s) = raw.as_str() else {
            return Err(CoreError::value(
                "each credential must be a vault entry name string",
            ));
        };
        let name = vault_normalize_name(s)?;
        if name.starts_with("skill.") {
            return Err(CoreError::value(format!(
                "'{name}' is skill-scoped and cannot be requested by run_command"
            )));
        }
        if name.starts_with("channel.") {
            return Err(CoreError::value(format!(
                "'{name}' is a channel credential and cannot be requested by run_command"
            )));
        }
        if seen.insert(name.clone()) {
            requested.push(name);
        }
    }
    Ok(requested)
}

pub fn vault_plan_run_command_env(names: &Value, entries: &Value) -> CoreResult<Value> {
    let requested = vault_requested_run_command_names(names)?;
    let emap = entries.as_object();
    let mut available: HashSet<String> = HashSet::new();
    let mut strip_vars: Vec<String> = Vec::new();
    let mut strip_seen: HashSet<String> = HashSet::new();
    if let Some(m) = emap {
        for name in m.keys() {
            if !name.starts_with("skill.") && !name.starts_with("channel.") {
                available.insert(name.clone());
                let var = vault_env_var_name(name);
                if !var.is_empty() && strip_seen.insert(var.clone()) {
                    strip_vars.push(var);
                }
            }
        }
    }
    strip_vars.sort();
    let mut owners: HashMap<String, String> = HashMap::new();
    let mut items = Vec::new();
    for name in &requested {
        if !available.contains(name) {
            return Err(CoreError::value(format!(
                "vault credential '{name}' does not exist"
            )));
        }
        let var = vault_env_var_name(name);
        if let Some(prev) = owners.get(&var) {
            return Err(CoreError::value(format!(
                "vault credentials '{prev}' and '{name}' both map to ${var}"
            )));
        }
        let ct = emap
            .and_then(|m| m.get(name))
            .and_then(|r| r.get("ct"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                CoreError::value(format!("vault credential '{name}' could not be resolved"))
            })?;
        owners.insert(var.clone(), name.clone());
        items.push(json!({"name": name, "var": var, "ct": ct}));
    }
    Ok(json!({
        "requested": requested,
        "strip_vars": strip_vars,
        "items": items,
    }))
}

pub fn vault_build_index(rows: &Value) -> String {
    let Some(arr) = rows.as_array() else {
        return String::new();
    };
    let filtered: Vec<&Value> = arr
        .iter()
        .filter(|m| {
            let n = m.get("name").and_then(Value::as_str).unwrap_or("");
            !n.starts_with("skill.") && !n.starts_with("channel.")
        })
        .collect();
    if filtered.is_empty() {
        return String::new();
    }
    let mut lines: Vec<String> = vec![
        "<credential_vault>".into(),
        "The user stores machine credentials (API tokens, PATs, \u{2026}) in an \
         encrypted vault on this server. The entries below exist \u{2014} NAMES \
         ONLY; the values are never shown to you. To use one, include its \
         entry name in run_command's `credentials` array; only those selected \
         values are injected into that child process under the variable named \
         after `\u{2192}`. Reference the variable, never the value, and keep it out of \
         command arguments, which every local user can read with `ps`: pipe it \
         from a shell builtin instead (e.g. \
         `printf 'Authorization: Bearer %s' \"$VAR\" | curl -H @- \u{2026}`). Tools \
         like `gh`, `pip` and `twine` read their standard variables natively."
            .into(),
        String::new(),
    ];
    for m in filtered {
        let name = m.get("name").and_then(Value::as_str).unwrap_or("");
        let raw_note = m
            .get("note")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        let note = py_strip(&vault_ws_re().replace_all(&raw_note, " ")).to_owned();
        let mut line = format!("- {name} \u{2192} ${}", vault_env_var_name(name));
        if !note.is_empty() {
            line.push_str(&format!(" ({note})"));
        }
        lines.push(line);
    }
    lines.push(String::new());
    lines.push(
        "NEVER print, echo, copy, or write a credential value into chat, \
         files, command output, or logs \u{2014} if a command would expose one \
         (e.g. `echo $VAR`, `env`, `printenv`), do not run it. If a \
         credential you need is missing, tell the user to add it in \
         Settings \u{2192} Advanced \u{2192} \u{51ed}\u{8bc1}\u{4fdd}\u{7ba1}\u{5e93}."
            .into(),
    );
    lines.push("</credential_vault>".into());
    lines.join("\n")
}

pub fn vault_parse_pypirc_password(content: &str) -> Option<String> {
    vault_pypirc_re()
        .captures(content)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_owned())
}

// ============================================================================
// 3. packages/tofu-front-rs/host/src/routes/fernet.rs
// ============================================================================

pub fn secret_env_hint(value: &str) -> String {
    let norm = py_strip(value);
    if norm.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = norm.chars().collect();
    if chars.len() <= 8 {
        return "****".to_owned();
    }
    let hidden = (chars.len() - 8).min(40);
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}{}{tail}", "*".repeat(hidden))
}

pub fn secret_env_binding(
    purpose: &str,
    owner_user_id: &Value,
    record_id: &str,
) -> CoreResult<Map<String, Value>> {
    let p = py_strip(purpose);
    let r = py_strip(record_id);
    if p.is_empty() || p.chars().count() > 128 {
        return Err(CoreError::value("secret purpose must be 1-128 characters"));
    }
    if r.is_empty() || r.chars().count() > 256 {
        return Err(CoreError::value(
            "secret record_id must be 1-256 characters",
        ));
    }
    let uid = strict_int(owner_user_id)
        .filter(|&n| n >= 1)
        .ok_or_else(|| CoreError::value("secret owner must be a positive integer"))?;
    let mut out = Map::new();
    out.insert("owner_user_id".into(), Value::from(uid));
    out.insert("purpose".into(), Value::String(p.to_owned()));
    out.insert("record_id".into(), Value::String(r.to_owned()));
    out.insert("version".into(), Value::from(1));
    Ok(out)
}

pub fn secret_env_bound_binding(
    purpose: &str,
    tenant_id: &str,
    owner_user_id: &Value,
    record_id: &str,
) -> CoreResult<Map<String, Value>> {
    let p = py_strip(purpose);
    let t = py_strip(tenant_id);
    let r = py_strip(record_id);
    if p.is_empty() || p.chars().count() > 128 {
        return Err(CoreError::value("payload purpose must be 1-128 characters"));
    }
    if t.is_empty() || t.chars().count() > 128 {
        return Err(CoreError::value(
            "payload tenant_id must be 1-128 characters",
        ));
    }
    let uid = strict_int(owner_user_id)
        .filter(|&n| n >= 0)
        .ok_or_else(|| CoreError::value("payload owner_user_id must be non-negative"))?;
    if r.is_empty() || r.chars().count() > 256 {
        return Err(CoreError::value(
            "payload record_id must be 1-256 characters",
        ));
    }
    let mut out = Map::new();
    out.insert("owner_user_id".into(), Value::from(uid));
    out.insert("purpose".into(), Value::String(p.to_owned()));
    out.insert("record_id".into(), Value::String(r.to_owned()));
    out.insert("tenant_id".into(), Value::String(t.to_owned()));
    out.insert("version".into(), Value::from(1));
    Ok(out)
}

pub fn secret_env_verify(envelope: &Value, expected: &Value, kind: &str) -> CoreResult<String> {
    let env_map = envelope.as_object();
    let exp_map = expected.as_object();
    let (Some(em), Some(xm)) = (env_map, exp_map) else {
        return Err(CoreError::new(
            "SecretEnvelopeError",
            format!("stored {kind} ownership binding is invalid"),
        ));
    };
    for (k, v) in xm {
        if em.get(k) != Some(v) {
            return Err(CoreError::new(
                "SecretEnvelopeError",
                format!("stored {kind} ownership binding is invalid"),
            ));
        }
    }
    let val = em.get("value").and_then(Value::as_str).ok_or_else(|| {
        let msg = if kind == "secret" {
            "stored secret payload is invalid"
        } else {
            "stored payload value is invalid"
        };
        CoreError::new("SecretEnvelopeError", msg)
    })?;
    Ok(val.to_owned())
}

// ============================================================================
// 4. packages/tofu-core-utils/src & packages/tofu-core-utils/src/json_store.rs (_strip_jsonc)
// ============================================================================

fn trailing_comma_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r",(\s*[}\]])").unwrap())
}

pub fn jsonc_strip(text: &str, allow_single_quote: bool) -> String {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut in_string = false;
    let mut quote = '\0';
    while i < n {
        let ch = chars[i];
        if in_string {
            out.push(ch);
            if ch == '\\' && i + 1 < n {
                out.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if ch == quote {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if ch == '"' || (allow_single_quote && ch == '\'') {
            in_string = true;
            quote = ch;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == '/' && i + 1 < n {
            if chars[i + 1] == '/' {
                i += 2;
                while i < n && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            if chars[i + 1] == '*' {
                i += 2;
                let mut closed = false;
                while i + 1 < n {
                    if chars[i] == '*' && chars[i + 1] == '/' {
                        i += 2;
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    i = n;
                }
                continue;
            }
        }
        out.push(ch);
        i += 1;
    }
    trailing_comma_re().replace_all(&out, "$1").into_owned()
}

pub fn jsonc_merge_exclude_dict(existing: &Value, canonical: &Value) -> Value {
    let Some(canon) = canonical.as_object() else {
        return json!({"merged": existing, "added": []});
    };
    let Some(ex) = existing.as_object() else {
        let added: Vec<String> = canon.keys().cloned().collect();
        return json!({"merged": Value::Object(canon.clone()), "added": added});
    };
    let mut merged = ex.clone();
    let mut added = Vec::new();
    for (k, v) in canon {
        if !merged.contains_key(k) {
            merged.insert(k.clone(), v.clone());
            added.push(k.clone());
        }
    }
    json!({"merged": Value::Object(merged), "added": added})
}

pub fn jsonc_merge_exclude_list(existing: &Value, canonical: &Value) -> Value {
    let Some(canon) = canonical.as_array() else {
        return json!({"merged": existing, "added": []});
    };
    let Some(ex) = existing.as_array() else {
        return json!({"merged": Value::Array(canon.clone()), "added": Value::Array(canon.clone())});
    };
    let mut merged = ex.clone();
    let mut added = Vec::new();
    for item in canon {
        if !merged.contains(item) {
            merged.push(item.clone());
            added.push(item.clone());
        }
    }
    json!({"merged": Value::Array(merged), "added": Value::Array(added)})
}

const CS_SYNCED_KEYS: &[&str] = &[
    "files.watcherExclude",
    "search.exclude",
    "python.analysis.exclude",
];

pub fn jsonc_compute_merge(user_settings: &Value, canonical_source: &Value) -> Value {
    let mut updated = user_settings.as_object().cloned().unwrap_or_default();
    let Some(canon) = canonical_source.as_object() else {
        return json!({"updated": Value::Object(updated), "diff": {}});
    };
    let mut diff = Map::new();
    for &key in CS_SYNCED_KEYS {
        let Some(cval) = canon.get(key) else {
            continue;
        };
        let eval = updated.get(key).unwrap_or(&Value::Null);
        if cval.is_object() {
            let res = jsonc_merge_exclude_dict(eval, cval);
            let added = res["added"].as_array().cloned().unwrap_or_default();
            if !added.is_empty() {
                updated.insert(key.into(), res["merged"].clone());
                diff.insert(key.into(), Value::Array(added));
            }
        } else if cval.is_array() {
            let res = jsonc_merge_exclude_list(eval, cval);
            let added = res["added"].as_array().cloned().unwrap_or_default();
            if !added.is_empty() {
                updated.insert(key.into(), res["merged"].clone());
                diff.insert(key.into(), Value::Array(added));
            }
        }
    }
    json!({"updated": Value::Object(updated), "diff": Value::Object(diff)})
}

// ============================================================================
// 5. packages/tofu-core-utils/src
// ============================================================================

fn mr_err(msg: impl Into<String>) -> CoreError {
    CoreError::new("ModelRegistrationError", msg)
}

fn mr_finite_nonneg(v: &Value, field: &str) -> CoreResult<f64> {
    let num = match v {
        Value::Number(n) => n
            .as_f64()
            .ok_or_else(|| mr_err(format!("{field} must be numeric")))?,
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Value::String(s) => s
            .trim()
            .parse::<f64>()
            .map_err(|_| mr_err(format!("{field} must be numeric")))?,
        _ => return Err(mr_err(format!("{field} must be numeric"))),
    };
    if !num.is_finite() || num < 0.0 {
        return Err(mr_err(format!(
            "{field} must be a finite non-negative number"
        )));
    }
    Ok(num)
}

fn mr_positive_int(v: &Value, field: &str) -> CoreResult<i64> {
    let num = match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    f as i64
                } else {
                    return Err(mr_err(format!("{field} must be an integer")));
                }
            } else {
                return Err(mr_err(format!("{field} must be an integer")));
            }
        }
        Value::Bool(b) => i64::from(*b),
        Value::String(s) => s
            .trim()
            .parse::<i64>()
            .map_err(|_| mr_err(format!("{field} must be an integer")))?,
        _ => return Err(mr_err(format!("{field} must be an integer"))),
    };
    if num <= 0 {
        return Err(mr_err(format!("{field} must be greater than zero")));
    }
    Ok(num)
}

pub fn mr_normalize_pricing(raw: &Value) -> CoreResult<Value> {
    if raw.is_null() {
        return Ok(Value::Null);
    }
    let Some(m) = raw.as_object() else {
        return Err(mr_err("pricing must be an object"));
    };
    if m.is_empty() {
        return Ok(Value::Null);
    }
    let has_in = m.get("input").is_some_and(|v| !v.is_null());
    let has_out = m.get("output").is_some_and(|v| !v.is_null());
    if has_in != has_out {
        return Err(mr_err(
            "pricing.input and pricing.output must be registered together",
        ));
    }
    if !has_in {
        return Ok(Value::Null);
    }
    let mut pricing = m.clone();
    pricing.insert(
        "input".into(),
        json!(mr_finite_nonneg(&m["input"], "pricing.input")?),
    );
    pricing.insert(
        "output".into(),
        json!(mr_finite_nonneg(&m["output"], "pricing.output")?),
    );
    let cur_raw = m
        .get("currency")
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_else(|| "USD".into());
    let currency = py_strip(&cur_raw).to_uppercase();
    if currency != "USD" && currency != "CNY" {
        return Err(mr_err("pricing.currency must be USD or CNY"));
    }
    pricing.insert("currency".into(), Value::String(currency));
    pricing.insert("unit".into(), Value::String("per_million_tokens".into()));
    for field in ["cacheWriteMul", "cacheReadMul"] {
        if let Some(v) = m.get(field) {
            let num = mr_finite_nonneg(v, &format!("pricing.{field}"))?;
            pricing.insert(field.into(), json!(num));
        }
    }
    Ok(Value::Object(pricing))
}

pub fn mr_normalize_entry(
    entry: &Value,
    reject_legacy_cost: bool,
    inferred_caps: Option<&[String]>,
) -> CoreResult<Value> {
    let Some(m) = entry.as_object() else {
        return Err(mr_err("model entry must be an object"));
    };
    let raw_id = m
        .get("model_id")
        .filter(|v| py_truthy(v))
        .or_else(|| m.get("id").filter(|v| py_truthy(v)))
        .map(py_str)
        .unwrap_or_default();
    let model_id = py_strip(&raw_id).to_owned();
    if model_id.is_empty() {
        return Err(mr_err("model_id is required"));
    }
    if reject_legacy_cost && m.contains_key("cost") {
        return Err(mr_err(
            "cost is no longer a model-registration field; use pricing.input and pricing.output",
        ));
    }
    let mut out = m.clone();
    out.remove("id");
    out.remove("cost");
    out.insert("model_id".into(), Value::String(model_id));

    if m.get("capabilities_auto").is_some_and(py_truthy) {
        let mut caps: Vec<String> = inferred_caps
            .unwrap_or(&[])
            .iter()
            .filter(|c| c.as_str() != "thinking")
            .cloned()
            .collect();
        caps.sort();
        out.insert("capabilities".into(), json!(caps));
        out.insert("capabilities_auto".into(), Value::Bool(true));
        if !m.contains_key("thinking_default") {
            out.insert("thinking_default".into(), Value::Bool(false));
        }
    } else {
        out.remove("capabilities_auto");
        let caps_val = m.get("capabilities");
        let caps_arr = match caps_val {
            None => vec![Value::String("text".into())],
            Some(Value::Array(a)) => a.clone(),
            _ => return Err(mr_err("capabilities must be an array")),
        };
        let mut dedup = Vec::new();
        let mut seen = HashSet::new();
        for c in &caps_arr {
            let s = py_strip(&py_str(c)).to_owned();
            if !s.is_empty() && seen.insert(s.clone()) {
                dedup.push(s);
            }
        }
        if dedup.is_empty() {
            dedup.push("text".into());
        }
        out.insert("capabilities".into(), json!(dedup));
    }

    if let Some(rpm_v) = m.get("rpm").filter(|v| !v.is_null()) {
        out.insert("rpm".into(), Value::from(mr_positive_int(rpm_v, "rpm")?));
    } else {
        out.insert("rpm".into(), Value::from(30));
    }
    if let Some(lat_v) = m.get("latency").filter(|v| !v.is_null()) {
        out.insert("latency".into(), json!(mr_finite_nonneg(lat_v, "latency")?));
    }
    if let Some(cw_v) = m.get("context_window") {
        if !cw_v.is_null() {
            out.insert(
                "context_window".into(),
                Value::from(mr_positive_int(cw_v, "context_window")?),
            );
        } else {
            out.insert("context_window".into(), Value::Null);
        }
    }

    let raw_pricing: Value = match m.get("pricing") {
        Some(v) if !v.is_null() => v.clone(),
        _ => {
            if m.get("input_price").is_some_and(|v| !v.is_null())
                || m.get("output_price").is_some_and(|v| !v.is_null())
            {
                json!({
                    "input": m.get("input_price").cloned().unwrap_or(Value::Null),
                    "output": m.get("output_price").cloned().unwrap_or(Value::Null),
                    "currency": m.get("price_currency").filter(|v| py_truthy(v)).cloned().unwrap_or_else(|| Value::String("USD".into())),
                })
            } else {
                Value::Null
            }
        }
    };
    let pricing = mr_normalize_pricing(&raw_pricing)?;
    out.remove("input_price");
    out.remove("output_price");
    out.remove("price_currency");
    if pricing.is_null() {
        out.remove("pricing");
    } else {
        out.insert("pricing".into(), pricing);
    }

    for pool_field in ["request_ids", "aliases"] {
        if !out.contains_key(pool_field) {
            continue;
        }
        let Some(arr) = out.get(pool_field).and_then(Value::as_array) else {
            return Err(mr_err(format!("{pool_field} must be an array")));
        };
        let mut dedup = Vec::new();
        let mut seen = HashSet::new();
        for item in arr {
            let s = py_strip(&py_str(item)).to_owned();
            if !s.is_empty() && seen.insert(s.clone()) {
                dedup.push(s);
            }
        }
        out.insert(pool_field.into(), json!(dedup));
    }
    Ok(Value::Object(out))
}

pub fn mr_routing_cost_per_1k(
    info: &Value,
    usd_cny_rate: f64,
    legacy_fallback: &Value,
) -> CoreResult<f64> {
    if let Some(imap) = info.as_object().filter(|m| !m.is_empty()) {
        let rates = imap
            .get("selectedTier")
            .and_then(Value::as_object)
            .unwrap_or(imap);
        if let (Some(inp), Some(outp)) = (
            rates.get("input").filter(|v| !v.is_null()),
            rates.get("output").filter(|v| !v.is_null()),
        ) {
            let mut blended = (mr_finite_nonneg(inp, "pricing.input")?
                + mr_finite_nonneg(outp, "pricing.output")?)
                / 2.0;
            let cur = rates
                .get("currency")
                .filter(|v| py_truthy(v))
                .or_else(|| imap.get("currency").filter(|v| py_truthy(v)))
                .map(py_str)
                .unwrap_or_else(|| "USD".into())
                .to_uppercase();
            if cur == "CNY" {
                blended /= usd_cny_rate;
            }
            return Ok(py_round(blended / 1000.0, 6));
        }
    }
    if !legacy_fallback.is_null() {
        if let Some(f) = coerce_f64_opt(Some(legacy_fallback)) {
            return Ok(f.max(0.0));
        }
    }
    Ok(0.01)
}

// ============================================================================
// 6. packages/tofu-front-rs/host/src/routes/mod.rs
// ============================================================================

pub fn rp_decode_proxy_json_value(value: &str) -> String {
    let mut cur = value.to_owned();
    while cur.starts_with('%') {
        let decoded = percent_decode_str(&cur).decode_utf8_lossy().into_owned();
        if decoded == cur {
            break;
        }
        cur = decoded;
    }
    cur
}

pub fn rp_reject_unknown_keys(keys: &[String], exact: &[String]) -> CoreResult<()> {
    let allowed: HashSet<&str> = exact.iter().map(String::as_str).collect();
    let mut unknown: Vec<&str> = keys
        .iter()
        .map(String::as_str)
        .filter(|k| !allowed.contains(k))
        .collect();
    unknown.sort_unstable();
    unknown.dedup();
    if !unknown.is_empty() {
        return Err(bad_request(
            format!("Unexpected field(s): {}", unknown.join(", ")),
            None,
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn rp_extract_str(
    present: bool,
    val: &Value,
    field: &str,
    required: bool,
    default: &str,
    strip: bool,
    max_len: Option<usize>,
    allow_empty: bool,
) -> CoreResult<String> {
    if !present || val.is_null() {
        if required {
            return Err(bad_request(format!("{field} is required"), Some(field)));
        }
        return Ok(default.to_owned());
    }
    let Some(s) = val.as_str() else {
        return Err(bad_request(
            format!("{field} must be a string"),
            Some(field),
        ));
    };
    let s = if strip { py_strip(s) } else { s };
    if required && s.is_empty() && !allow_empty {
        return Err(bad_request(format!("{field} is required"), Some(field)));
    }
    if let Some(lim) = max_len {
        if s.chars().count() > lim {
            return Err(bad_request(
                format!("{field} too long (max {lim} chars)"),
                Some(field),
            ));
        }
    }
    Ok(s.to_owned())
}

fn rp_coerce_int(val: &Value, field: &str) -> CoreResult<i64> {
    if val.is_boolean() {
        return Err(bad_request(
            format!("{field} must be an integer"),
            Some(field),
        ));
    }
    if let Some(i) = val.as_i64() {
        return Ok(i);
    }
    if let Some(f) = val.as_f64() {
        if f.is_finite() && f.fract() == 0.0 {
            return Ok(f as i64);
        }
        return Err(bad_request(
            format!("{field} must be an integer"),
            Some(field),
        ));
    }
    if let Some(s) = val.as_str() {
        return py_strip(s)
            .parse::<i64>()
            .map_err(|_| bad_request(format!("{field} must be an integer"), Some(field)));
    }
    Err(bad_request(
        format!("{field} must be an integer"),
        Some(field),
    ))
}

pub fn rp_extract_int(
    present: bool,
    val: &Value,
    field: &str,
    required: bool,
    default: &Value,
    min: Option<i64>,
    max: Option<i64>,
) -> CoreResult<Value> {
    if !present || val.is_null() {
        if required {
            return Err(bad_request(format!("{field} is required"), Some(field)));
        }
        return Ok(default.clone());
    }
    let n = rp_coerce_int(val, field)?;
    if let Some(lo) = min {
        if n < lo {
            return Err(bad_request(format!("{field} must be >= {lo}"), Some(field)));
        }
    }
    if let Some(hi) = max {
        if n > hi {
            return Err(bad_request(format!("{field} must be <= {hi}"), Some(field)));
        }
    }
    Ok(Value::from(n))
}

pub fn rp_extract_bool(
    present: bool,
    val: &Value,
    field: &str,
    required: bool,
    default: bool,
) -> CoreResult<bool> {
    if !present || val.is_null() {
        if required {
            return Err(bad_request(format!("{field} is required"), Some(field)));
        }
        return Ok(default);
    }
    if let Some(b) = val.as_bool() {
        return Ok(b);
    }
    if let Some(n) = val.as_f64() {
        return Ok(n != 0.0);
    }
    if let Some(s) = val.as_str() {
        let low = py_strip(s).to_lowercase();
        return match low.as_str() {
            "true" | "1" | "yes" | "on" => Ok(true),
            "false" | "0" | "no" | "off" | "" => Ok(false),
            _ => Err(bad_request(
                format!("{field} must be a boolean"),
                Some(field),
            )),
        };
    }
    Err(bad_request(
        format!("{field} must be a boolean"),
        Some(field),
    ))
}

// ============================================================================
// 7. packages/tofu-core-rs/src/engine/serve/attachment_input.rs
// ============================================================================

const MEDIA_DOC_TEXT_CAP: i64 = 48_000;
const MEDIA_MAX_DOC_TEXT_CAP: i64 = 240_000;

pub fn media_document_text_budget(window: i64) -> i64 {
    if window <= 0 {
        return MEDIA_DOC_TEXT_CAP;
    }
    let scaled = ((window as f64) * 0.12 * 4.0) as i64;
    scaled.clamp(MEDIA_DOC_TEXT_CAP, MEDIA_MAX_DOC_TEXT_CAP)
}

pub fn media_attachment_source_url(attachment_id: &str) -> String {
    // Python quote(attachment_id, safe="") leaves A-Z a-z 0-9 _ . - ~ unescaped.
    const SET: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'.')
        .remove(b'_')
        .remove(b'~');
    let encoded = utf8_percent_encode(attachment_id, SET).to_string();
    format!("/api/v4/media/attachments/{encoded}/source")
}

pub fn media_attachment_ref(document: &Value, guessed_mime: &str) -> Value {
    let doc = document.as_object();
    let meta = doc
        .and_then(|d| d.get("media_metadata"))
        .and_then(Value::as_object);
    let attachment_id = doc
        .and_then(|d| d.get("id"))
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    let raw_kind = meta
        .and_then(|m| m.get("media_kind"))
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_else(|| "document".into());
    let media_kind = if raw_kind == "video" {
        "video"
    } else {
        "document"
    };
    let raw_status = meta
        .and_then(|m| m.get("status"))
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_else(|| "ready".into());
    let status = match raw_status.as_str() {
        "processing" | "ready" | "failed" | "unavailable" => raw_status.as_str(),
        _ => "unavailable",
    };
    let mut mime = meta
        .and_then(|m| m.get("mime_type"))
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    if mime.is_empty() {
        mime = guessed_mime.to_owned();
    }
    let name = doc
        .and_then(|d| d.get("name"))
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_else(|| "attachment".into());
    let mut res = Map::new();
    res.insert("attachmentId".into(), Value::String(attachment_id.clone()));
    res.insert("kind".into(), Value::String(media_kind.into()));
    res.insert("name".into(), Value::String(take_chars(&name, 240)));
    res.insert("status".into(), Value::String(status.into()));
    res.insert("mimeType".into(), Value::String(take_chars(&mime, 255)));
    res.insert(
        "sizeBytes".into(),
        Value::from(
            doc.and_then(|d| d.get("size_bytes"))
                .and_then(|v| coerce_f64_opt(Some(v)))
                .map(|f| f as i64)
                .unwrap_or(0),
        ),
    );
    res.insert(
        "sourceUrl".into(),
        Value::String(media_attachment_source_url(&attachment_id)),
    );
    if media_kind == "document" {
        res.insert(
            "pages".into(),
            Value::from(
                doc.and_then(|d| d.get("pages"))
                    .and_then(|v| coerce_f64_opt(Some(v)))
                    .map(|f| f as i64)
                    .unwrap_or(0),
            ),
        );
        res.insert(
            "textChars".into(),
            Value::from(
                doc.and_then(|d| d.get("text_chars"))
                    .and_then(|v| coerce_f64_opt(Some(v)))
                    .map(|f| f as i64)
                    .unwrap_or(0),
            ),
        );
        let method = doc
            .and_then(|d| d.get("method"))
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        res.insert("method".into(), Value::String(take_chars(&method, 255)));
    } else {
        let poster = meta
            .and_then(|m| m.get("poster_asset_id"))
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        res.insert(
            "durationSeconds".into(),
            json!(coerce_f64_opt(meta.and_then(|m| m.get("duration_s"))).unwrap_or(0.0)),
        );
        for (dst, src) in [
            ("width", "width"),
            ("height", "height"),
            ("frameCount", "frame_count"),
            ("avgFrameBytes", "avg_frame_bytes"),
        ] {
            res.insert(
                dst.into(),
                Value::from(
                    coerce_f64_opt(meta.and_then(|m| m.get(src)))
                        .map(|f| f as i64)
                        .unwrap_or(0),
                ),
            );
        }
        let ts = meta
            .and_then(|m| m.get("transcript_status"))
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_else(|| "none".into());
        res.insert(
            "transcriptStatus".into(),
            Value::String(take_chars(&ts, 32)),
        );
        if !poster.is_empty() {
            res.insert(
                "previewUrl".into(),
                Value::String(format!("/api/v4/knowledge/assets/{poster}?thumbnail=1")),
            );
        }
    }
    let err = meta
        .and_then(|m| m.get("error"))
        .filter(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();
    if !err.is_empty() {
        res.insert("error".into(), Value::String(take_chars(&err, 2000)));
    }
    Value::Object(res)
}

pub fn media_select_bounded_chunks(
    rows: &Value,
    char_cap: usize,
    total_text_chars: usize,
    from_search: bool,
) -> Value {
    let mut selected = Vec::new();
    let mut asset_ids = Vec::new();
    let mut seen_assets = HashSet::new();
    let mut consumed = 0usize;
    let marker = "\n[attachment excerpt truncated]";
    let marker_chars = marker.chars().count();
    if let Some(arr) = rows.as_array() {
        for row in arr {
            let remaining = char_cap.saturating_sub(consumed);
            if remaining == 0 {
                break;
            }
            let content = row
                .get("content")
                .filter(|v| py_truthy(v))
                .map(py_str)
                .unwrap_or_default();
            let content_len = content.chars().count();
            let final_content = if content_len > remaining {
                if remaining <= marker_chars {
                    take_chars(marker, remaining)
                } else {
                    format!("{}{marker}", take_chars(&content, remaining - marker_chars))
                }
            } else {
                content
            };
            consumed += final_content.chars().count();
            let mut copy = row.as_object().cloned().unwrap_or_default();
            copy.insert("content".into(), Value::String(final_content));
            selected.push(Value::Object(copy));
            if let Some(assets) = row.get("assets").and_then(Value::as_array) {
                for a in assets {
                    let aid = a
                        .get("id")
                        .filter(|v| py_truthy(v))
                        .map(py_str)
                        .unwrap_or_default();
                    if !aid.is_empty() && seen_assets.insert(aid.clone()) {
                        asset_ids.push(aid);
                    }
                }
            }
        }
    }
    let mode = if consumed >= total_text_chars {
        "full"
    } else if from_search {
        "search"
    } else {
        "head"
    };
    json!({
        "selected": selected,
        "asset_ids": asset_ids,
        "mode": mode,
        "consumed": consumed,
    })
}

fn fmt_commas(n: i64) -> String {
    let neg = n < 0;
    let s = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    if neg {
        out.push('-');
    }
    out.chars().rev().collect()
}

#[allow(clippy::too_many_arguments)]
pub fn media_format_projection_block(
    index: i64,
    ref_obj: &Value,
    stable_ref: &str,
    chunks: &Value,
    projection_mode: &str,
    injected_chars: i64,
    total_text_chars: i64,
    char_cap: i64,
    source_path: Option<&str>,
) -> Value {
    let mut body_parts = Vec::new();
    let mut used_chars = 0usize;
    if let Some(arr) = chunks.as_array() {
        for ch in arr {
            let section = ch
                .get("section")
                .filter(|v| py_truthy(v))
                .map(py_str)
                .unwrap_or_default();
            let content = ch
                .get("content")
                .filter(|v| py_truthy(v))
                .map(py_str)
                .unwrap_or_default();
            if !section.is_empty() {
                body_parts.push(format!("[{section}]\n{content}"));
            } else if !content.is_empty() {
                body_parts.push(content.clone());
            }
            used_chars += content.chars().count();
        }
    }
    let name = ref_obj
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("attachment");
    let kind = ref_obj
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("document");
    let pages = ref_obj
        .get("pages")
        .and_then(|v| coerce_f64_opt(Some(v)))
        .map(|f| f as i64)
        .unwrap_or(0);
    let mut lead = format!("{name} ({kind}");
    if pages != 0 {
        lead.push_str(&format!(", {pages} pages"));
    }
    if total_text_chars != 0 {
        lead.push_str(&format!(", {} chars", fmt_commas(total_text_chars)));
    }
    lead.push(')');
    let mut facts = vec![lead, format!("attachment ref: {stable_ref}")];
    if let Some(sp) = source_path {
        facts.push(format!("original file: {sp}"));
    }
    let mut header = format!("[Attachment {index}: {}]", facts.join("; "));
    if projection_mode == "search" {
        header.push_str(&format!(
            "\n[Showing {} of {} chars: excerpts selected by relevance to your message. To read more of this file, call read_files with path=\"{stable_ref}\" (optionally start_line/end_line to page).]",
            fmt_commas(injected_chars),
            fmt_commas(total_text_chars),
        ));
    } else if projection_mode == "head" {
        header.push_str(&format!(
            "\n[Relevance search matched nothing in this file for your message, so only the first {} of {} chars (from the head of the document) are shown. To read more, call read_files with path=\"{stable_ref}\" (optionally start_line/end_line to page).]",
            fmt_commas(injected_chars),
            fmt_commas(total_text_chars),
        ));
    }
    let text = if !body_parts.is_empty() {
        format!("{header}\n{}", body_parts.join("\n\n"))
    } else if char_cap <= 0 {
        format!("{header}\n[attachment text omitted: request budget exhausted]")
    } else {
        header
    };
    json!({"text": text, "used_text_chars": used_chars})
}

pub fn media_mcp_image_plan(
    mime_type: &str,
    content_sha256: &str,
    owner_user_id: i64,
    source_tool: &str,
    tool_call_id: &str,
    ordinal: i64,
) -> CoreResult<Value> {
    let mut norm = py_strip(mime_type).to_lowercase();
    if norm == "image/jpg" {
        norm = "image/jpeg".into();
    }
    let ext = match norm.as_str() {
        "image/png" => ".png",
        "image/jpeg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "image/bmp" => ".bmp",
        _ => {
            return Err(CoreError::value(format!(
                "Unsupported MCP image MIME type: {norm}"
            )));
        }
    };
    let id_input = format!("{source_tool}:{tool_call_id}:{ordinal}:{content_sha256}");
    let identity = &hex::encode(Sha256::digest(id_input.as_bytes()))[..20];
    Ok(json!({
        "identity": identity,
        "filename": format!("mcp-image-{identity}{ext}"),
        "command_id": format!("mcp.image.persist:{owner_user_id}:{identity}"),
        "meta_command_id": format!("mcp.image.metadata:{owner_user_id}:{identity}"),
    }))
}

// ============================================================================
// 8. packages/tofu-front-rs/host/src/routes/envelopes.rs & packages/tofu-front-rs/host/src/routes/envelopes.rs
// ============================================================================

const V4_RECEIPT_KEYS: &[&str] = &[
    "needsForce",
    "runningTasks",
    "restartPreflightFailed",
    "retryAfterSec",
    "restartPending",
];

fn valid_problem_code(candidate: &str) -> bool {
    let mut chars = candidate.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_alphabetic() && candidate.chars().all(|c| c == '_' || c.is_alphanumeric())
}

pub fn api_resp_v4_problem_spec(
    error: &Value,
    status: i64,
    extras: &Value,
    public_500_detail: Option<&str>,
) -> Value {
    let title = match status {
        400 => "Bad request",
        401 => "Authentication required",
        403 => "Permission denied",
        404 => "Resource not found",
        405 => "Method not allowed",
        409 => "Conflict",
        413 => "Payload too large",
        426 => "API client upgrade required",
        429 => "Rate limit exceeded",
        500 => "Internal server error",
        503 => "Service unavailable",
        _ => "HTTP error",
    };
    let mut detail = match status {
        400 | 401 | 403 | 404 | 405 | 409 | 413 | 426 | 429 | 500 | 503 => title.to_owned(),
        _ => "The API v4 request failed.".to_owned(),
    };
    let mut code = match status {
        400 => "bad_request",
        401 => "unauthorized",
        403 => "permission_denied",
        404 => "not_found",
        405 => "method_not_allowed",
        409 => "conflict",
        413 => "payload_too_large",
        426 => "api_version_upgrade_required",
        429 => "rate_limited",
        500 => "internal_error",
        503 => "service_unavailable",
        _ => "http_error",
    }
    .to_owned();

    if status == 500 {
        if let Some(p500) = public_500_detail.filter(|s| !s.is_empty()) {
            detail = p500.to_owned();
        }
    } else if let Some(s) = error.as_str() {
        let trimmed = py_strip(s);
        if !trimmed.is_empty() {
            detail = trimmed.to_owned();
        }
    } else if let Some(em) = error.as_object() {
        let msg = em
            .get("detail")
            .filter(|v| py_truthy(v))
            .or_else(|| em.get("message").filter(|v| py_truthy(v)));
        if let Some(ms) = msg.and_then(Value::as_str) {
            let trimmed = py_strip(ms);
            if !trimmed.is_empty() {
                detail = trimmed.to_owned();
            }
        }
        if let Some(kind) = em.get("kind").and_then(Value::as_str) {
            let cand = kind.to_lowercase().replace('-', "_");
            if valid_problem_code(&cand) {
                code = cand;
            }
        }
    }

    let mut receipts = Map::new();
    if status != 500 {
        if let Some(xm) = extras.as_object() {
            if let Some(ec) = xm.get("error_code").and_then(Value::as_str) {
                let cand = py_strip(ec).to_lowercase().replace('-', "_");
                if valid_problem_code(&cand) {
                    code = cand;
                }
            }
            for &rk in V4_RECEIPT_KEYS {
                if let Some(rv) = xm.get(rk) {
                    receipts.insert(rk.into(), rv.clone());
                }
            }
        }
    }

    json!({
        "title": title,
        "code": code,
        "detail": detail,
        "receipt_members": if receipts.is_empty() { Value::Null } else { Value::Object(receipts) },
    })
}

pub fn api_v4_rewrite_path(rule: &str) -> String {
    if rule == "/api/v1" {
        "/api/v4".into()
    } else if let Some(rest) = rule.strip_prefix("/api/v1/") {
        format!("/api/v4/{rest}")
    } else {
        rule.to_owned()
    }
}

pub fn api_v4_legacy_requires_upgrade(
    path: &str,
    active_major: i64,
    api_major: i64,
    legacy_prefixes: &[String],
) -> bool {
    if active_major < api_major {
        return false;
    }
    legacy_prefixes.iter().any(|prefix| {
        path == prefix
            || (path.starts_with(prefix.as_str())
                && path.as_bytes().get(prefix.len()) == Some(&b'/'))
    })
}

pub fn api_v4_success_envelope(data: &Value, request_id: &str, server_time_ms: i64) -> Value {
    let body = match data {
        Value::Object(m) => {
            let mut copy = m.clone();
            if copy.get("ok") == Some(&Value::Bool(true)) {
                copy.remove("ok");
            }
            Value::Object(copy)
        }
        other => other.clone(),
    };
    json!({
        "data": body,
        "meta": {
            "requestId": request_id,
            "serverTimeMs": server_time_ms,
        }
    })
}

// ============================================================================
// 9. packages/tofu-core-utils/src (repair_json, _bracket_match_fix, safe_float)
// ============================================================================

pub fn utils_bracket_match_fix(s: &str) -> String {
    let mut out: Vec<char> = s.chars().collect();
    let mut stack: Vec<char> = Vec::new();
    let mut in_str = false;
    let mut escaped = false;
    for ch in &mut out {
        if in_str {
            if escaped {
                escaped = false;
            } else if *ch == '\\' {
                escaped = true;
            } else if *ch == '"' {
                in_str = false;
            }
            continue;
        }
        match *ch {
            '"' => in_str = true,
            '{' | '[' => stack.push(*ch),
            '}' | ']' => {
                if let Some(open) = stack.pop() {
                    let want = if open == '{' { '}' } else { ']' };
                    if *ch != want {
                        *ch = want;
                    }
                }
            }
            _ => {}
        }
    }
    let mut res: String = out.into_iter().collect();
    for open in stack.into_iter().rev() {
        res.push(if open == '{' { '}' } else { ']' });
    }
    res
}

/// Escape literal control characters (0x00..=0x1f) inside JSON strings so strict
/// RFC 8259 parsers (serde_json) match Python's `json.loads(..., strict=False)`.
fn escape_control_chars_in_strings(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_str = false;
    let mut escaped = false;
    for ch in s.chars() {
        if in_str {
            if escaped {
                out.push(ch);
                escaped = false;
                continue;
            }
            if ch == '\\' {
                out.push(ch);
                escaped = true;
                continue;
            }
            if ch == '"' {
                in_str = false;
                out.push(ch);
                continue;
            }
            if (ch as u32) < 0x20 {
                match ch {
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    '\x08' => out.push_str("\\b"),
                    '\x0c' => out.push_str("\\f"),
                    other => out.push_str(&format!("\\u{:04x}", other as u32)),
                }
                continue;
            }
            out.push(ch);
        } else {
            if ch == '"' {
                in_str = true;
            }
            out.push(ch);
        }
    }
    out
}

fn try_loads_first_obj(s: &str) -> Option<Value> {
    let cleaned = escape_control_chars_in_strings(s);
    if let Ok(v) = serde_json::from_str::<Value>(&cleaned) {
        return Some(v);
    }
    // Trailing garbage ("Extra data"): extract first JSON object only.
    let mut de = serde_json::Deserializer::from_str(&cleaned).into_iter::<Value>();
    if let Some(Ok(v @ Value::Object(_))) = de.next() {
        return Some(v);
    }
    None
}

fn fix_invalid_json_escapes(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < n {
        if chars[i] != '"' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        // Scan a complete double-quoted string literal (matching `"(?:[^"\\]|\\.)*"`).
        let start = i;
        i += 1;
        let mut closed = false;
        while i < n {
            if chars[i] == '\\' && i + 1 < n {
                i += 2;
            } else if chars[i] == '"' {
                i += 1;
                closed = true;
                break;
            } else {
                i += 1;
            }
        }
        if !closed {
            for &c in &chars[start..] {
                out.push(c);
            }
            break;
        }
        // Rewrite invalid escapes inside chars[start..i].
        out.push('"');
        let mut j = start + 1;
        let end = i - 1;
        while j < end {
            if chars[j] == '\\' && j + 1 < end {
                let nxt = chars[j + 1];
                if nxt == 'u' {
                    let valid_hex =
                        j + 5 < end && chars[j + 2..j + 6].iter().all(|c| c.is_ascii_hexdigit());
                    if valid_hex {
                        out.push('\\');
                        out.push('u');
                    } else {
                        out.push_str("\\\\u");
                    }
                    j += 2;
                } else if matches!(nxt, '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't') {
                    out.push('\\');
                    out.push(nxt);
                    j += 2;
                } else {
                    out.push_str("\\\\");
                    out.push(nxt);
                    j += 2;
                }
            } else {
                out.push(chars[j]);
                j += 1;
            }
        }
        out.push('"');
    }
    out
}

fn count_unescaped_quotes(s: &str) -> usize {
    let chars: Vec<char> = s.chars().collect();
    let mut count = 0usize;
    for i in 0..chars.len() {
        if chars[i] == '"' && (i == 0 || chars[i - 1] != '\\') {
            count += 1;
        }
    }
    count
}

/// Mirror Python's `_parser_guided_delimiter_fix`: inspect where JSON parsing
/// expects `:` or `,` and insert it (up to `max_fixes` times).
fn parser_guided_delimiter_fix(s: &str, max_fixes: usize) -> Option<Value> {
    let mut cur = escape_control_chars_in_strings(s);
    for _ in 0..max_fixes {
        match serde_json::from_str::<Value>(&cur) {
            Ok(v) => return Some(v),
            Err(err) => {
                let msg = err.to_string();
                let insert_ch = if msg.contains("expected `:`") {
                    Some(':')
                } else if msg.contains("expected `,`") {
                    Some(',')
                } else {
                    None
                };
                let ch = insert_ch?;
                // Convert 1-based line/column to byte index.
                let target_line = err.line();
                let target_col = err.column();
                let mut line = 1usize;
                let mut col = 1usize;
                let mut pos = cur.len();
                for (byte_idx, c) in cur.char_indices() {
                    if line == target_line && col == target_col {
                        pos = byte_idx;
                        break;
                    }
                    if c == '\n' {
                        line += 1;
                        col = 1;
                    } else {
                        col += 1;
                    }
                }
                cur.insert(pos, ch);
            }
        }
    }
    serde_json::from_str::<Value>(&cur).ok()
}

pub fn utils_repair_json(raw: &str) -> Value {
    let trimmed = py_strip(raw);
    if trimmed.is_empty() {
        return json!({"ok": true, "value": {}});
    }
    let mut s = trailing_comma_re().replace_all(trimmed, "$1").into_owned();
    if let Some(v) = try_loads_first_obj(&s) {
        return json!({"ok": true, "value": v});
    }
    let s_esc = fix_invalid_json_escapes(&s);
    if s_esc != s {
        if let Some(v) = try_loads_first_obj(&s_esc) {
            return json!({"ok": true, "value": v});
        }
        s = s_esc;
    }
    if count_unescaped_quotes(&s) % 2 != 0 {
        s.push('"');
    }
    let opens = s.matches('{').count() as isize - s.matches('}').count() as isize;
    let opens_b = s.matches('[').count() as isize - s.matches(']').count() as isize;
    if opens_b > 0 {
        for _ in 0..opens_b {
            s.push(']');
        }
    }
    if opens > 0 {
        for _ in 0..opens {
            s.push('}');
        }
    }
    s = trailing_comma_re().replace_all(&s, "$1").into_owned();
    if let Some(v) = try_loads_first_obj(&s) {
        return json!({"ok": true, "value": v});
    }
    if let Some(v) = parser_guided_delimiter_fix(&s, 8) {
        return json!({"ok": true, "value": v});
    }
    let s_bm = utils_bracket_match_fix(&s);
    if s_bm != s {
        if let Some(v) = parser_guided_delimiter_fix(&s_bm, 8) {
            return json!({"ok": true, "value": v});
        }
    }
    json!({"ok": false, "candidate": s})
}

pub fn utils_safe_float(v: &Value, default: &Value) -> Value {
    match v {
        Value::Null => default.clone(),
        Value::Bool(b) => json!(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => n
            .as_f64()
            .map(|f| json!(f))
            .unwrap_or_else(|| default.clone()),
        Value::String(s) => {
            if matches!(s.as_str(), "" | "-" | "--") {
                return default.clone();
            }
            s.trim()
                .parse::<f64>()
                .ok()
                .map(|f| json!(f))
                .unwrap_or_else(|| default.clone())
        }
        _ => default.clone(),
    }
}

// ============================================================================
// 10. packages/tofu-core-utils/src
// ============================================================================

pub fn css_minify(src: &str) -> String {
    let chars: Vec<char> = src.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    let mut quote: Option<char> = None;
    let mut pending_ws = false;
    while i < n {
        let c = chars[i];
        if let Some(q) = quote {
            out.push(c);
            if c == '\\' && i + 1 < n {
                out.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if c == '"' || c == '\'' {
            if pending_ws {
                out.push(' ');
                pending_ws = false;
            }
            quote = Some(c);
            out.push(c);
            i += 1;
            continue;
        }
        if c == '/' && i + 1 < n && chars[i + 1] == '*' {
            i += 2;
            let mut closed = false;
            while i + 1 < n {
                if chars[i] == '*' && chars[i + 1] == '/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                i = n;
            }
            pending_ws = true;
            continue;
        }
        if matches!(c, ' ' | '\t' | '\r' | '\n' | '\x0c') {
            pending_ws = true;
            i += 1;
            continue;
        }
        if pending_ws {
            out.push(' ');
            pending_ws = false;
        }
        out.push(c);
        i += 1;
    }
    let mut minified = out;
    for tok in ["{", "}", ";"] {
        let before = format!(" {tok}");
        let after = format!("{tok} ");
        minified = minified.replace(&before, tok).replace(&after, tok);
    }
    py_strip(&minified).to_owned()
}

pub fn css_bundle_content(src: &str) -> Value {
    let hash = hex::encode(Sha256::digest(src.as_bytes()))[..8].to_owned();
    let minified = css_minify(src);
    json!({"hash": hash, "minified": minified})
}

// ============================================================================
// 11. packages/tofu-contracts/src/generated_events_v1.rs
// ============================================================================

const EVENT_FORMAT_VERSION: i64 = 1;
const MAX_JS_SAFE_INT: i64 = 9_007_199_254_740_991;

fn ev_err(msg: impl Into<String>) -> CoreError {
    CoreError::new("EventFormatError", msg)
}

pub fn ev_execution_event_time_ms(payload: &Value, fallback_ms: i64) -> CoreResult<i64> {
    let Some(m) = payload.as_object() else {
        return Ok(fallback_ms);
    };
    if !m.contains_key("executionAtMs")
        && !m.contains_key("executionOriginAtMs")
        && !m.contains_key("executionClockId")
    {
        return Ok(fallback_ms);
    }
    let ts = m
        .get("executionAtMs")
        .and_then(strict_int)
        .filter(|&t| t > 0 && t <= MAX_JS_SAFE_INT)
        .ok_or_else(|| ev_err("invalid server execution clock"))?;
    if m.get("type").and_then(Value::as_str) == Some("delta")
        && !m.contains_key("executionOriginAtMs")
        && !m.contains_key("executionClockId")
    {
        return Ok(ts);
    }
    let origin = m
        .get("executionOriginAtMs")
        .and_then(strict_int)
        .filter(|&o| o > 0 && o <= ts)
        .ok_or_else(|| ev_err("invalid server execution clock"))?;
    let _ = origin;
    let clock_id = m
        .get("executionClockId")
        .and_then(Value::as_str)
        .filter(|s| {
            let len = s.chars().count();
            (1..=128).contains(&len)
        })
        .ok_or_else(|| ev_err("invalid server execution clock"))?;
    let _ = clock_id;
    Ok(ts)
}

pub fn ev_stamp(payload: &Value) -> CoreResult<Value> {
    let Some(m) = payload.as_object() else {
        return Ok(payload.clone());
    };
    if m.contains_key("v") || m.contains_key("ignorable") {
        return Err(ev_err(
            "event payload uses the reserved format-envelope namespace ('v'/'ignorable')",
        ));
    }
    let mut stamped = m.clone();
    stamped.insert("v".into(), Value::from(EVENT_FORMAT_VERSION));
    Ok(Value::Object(stamped))
}

pub fn ev_without(payload: &Value) -> Value {
    let Some(m) = payload.as_object() else {
        return payload.clone();
    };
    let mut out = Map::new();
    for (k, v) in m {
        if k != "v" && k != "ignorable" {
            out.insert(k.clone(), v.clone());
        }
    }
    Value::Object(out)
}

pub fn ev_version(payload: &Value) -> i64 {
    payload
        .as_object()
        .and_then(|m| m.get("v"))
        .and_then(strict_int)
        .unwrap_or(0)
}

pub fn ev_is_ignorable(payload: &Value) -> bool {
    payload.as_object().and_then(|m| m.get("ignorable")) == Some(&Value::Bool(true))
}

pub fn ev_check_readable(payload: &Value) -> CoreResult<&'static str> {
    let version = ev_version(payload);
    if version <= EVENT_FORMAT_VERSION {
        return Ok("ok");
    }
    if ev_is_ignorable(payload) {
        return Ok("skip");
    }
    Err(ev_err(format!(
        "persisted event format v{version} is newer than supported v{EVENT_FORMAT_VERSION} and is not marked ignorable"
    )))
}

pub fn ev_validate_stream(payloads: &Value) -> CoreResult<Vec<Value>> {
    let mut readable = Vec::new();
    if let Some(arr) = payloads.as_array() {
        for p in arr {
            if ev_check_readable(p)? == "ok" {
                readable.push(p.clone());
            }
        }
    }
    Ok(readable)
}

// ============================================================================
// 12. packages/tofu-core-utils/src
// ============================================================================

fn fp_url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)https?://\S+").unwrap())
}

fn fp_uuid_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b").unwrap()
    })
}

fn fp_hexaddr_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b0x[0-9a-fA-F]+\b").unwrap())
}

fn fp_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:/[\w.\-]+){2,}").unwrap())
}

fn fp_longhex_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\b[0-9a-f]{16,}\b").unwrap())
}

fn fp_num_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\d+").unwrap())
}

fn fp_ws_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+").unwrap())
}

/// Replace single- or double-quoted spans (supporting backslash escapes),
/// equivalent to Python's `(['"])(?:\\.|(?!\1).)*\1` without backreferences.
fn replace_quoted_spans(s: &str, replacement: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < n {
        let ch = chars[i];
        if ch == '\'' || ch == '"' {
            let mut j = i + 1;
            let mut closed = false;
            while j < n {
                if chars[j] == '\\' && j + 1 < n {
                    j += 2;
                } else if chars[j] == ch {
                    j += 1;
                    closed = true;
                    break;
                } else {
                    j += 1;
                }
            }
            if closed {
                out.push_str(replacement);
                i = j;
                continue;
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

pub fn error_fingerprint(text: &str, exc_type: &str) -> String {
    let s = py_strip(text);
    if s.is_empty() {
        return if !exc_type.is_empty() {
            format!("{}: <empty>", exc_type.to_lowercase())
        } else {
            "<empty>".into()
        };
    }
    let s = fp_url_re().replace_all(s, "<URL>");
    let s = fp_uuid_re().replace_all(&s, "<UUID>");
    let s = fp_hexaddr_re().replace_all(&s, "<ADDR>");
    let s = fp_path_re().replace_all(&s, "<PATH>");
    let s = replace_quoted_spans(&s, "<S>");
    let s = fp_longhex_re().replace_all(&s, "<HEX>");
    let s = fp_num_re().replace_all(&s, "#");
    let s = fp_ws_re().replace_all(&s, " ");
    let s = take_chars(py_strip(&s), 200);
    let sig = s.to_lowercase();
    if !exc_type.is_empty() {
        format!("{}: {sig}", exc_type.to_lowercase())
    } else {
        sig
    }
}

// ============================================================================
// 13. packages/tofu-core-utils/src
// ============================================================================

fn branch_patterns() -> &'static [(Regex, &'static str)] {
    static PATS: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    PATS.get_or_init(|| {
        vec![
            (Regex::new(r"(?i)paper|论文|arxiv").unwrap(), "paper"),
            (Regex::new(r"(?i)code|代码|实现|implement").unwrap(), "code"),
            (Regex::new(r"(?i)data|数据|dataset").unwrap(), "data"),
            (Regex::new(r"(?i)math|公式|proof|证明").unwrap(), "math"),
            (Regex::new(r"(?i)image|图|visual|vision").unwrap(), "image"),
            (Regex::new(r"(?i)compare|对比|vs\.?").unwrap(), "compare"),
            (Regex::new(r"(?i)bug|error|issue|问题").unwrap(), "bug"),
            (Regex::new(r"(?i)todo|plan|计划").unwrap(), "todo"),
            (Regex::new(r"(?i)idea|想法|thought").unwrap(), "idea"),
            (Regex::new(r"(?i)summary|总结|概述").unwrap(), "summary"),
        ]
    })
}

pub fn branch_classify_title(title: &Value) -> Value {
    let Some(s) = title.as_str().filter(|t| !t.is_empty()) else {
        return json!({"icon": "", "kind": "generic"});
    };
    for (re, kind) in branch_patterns() {
        if re.is_match(s) {
            return json!({"icon": "", "kind": kind});
        }
    }
    json!({"icon": "", "kind": "generic"})
}

// ============================================================================
// 14. packages/tofu-core-utils/src
// ============================================================================

pub fn ui_nav_build_directory(doc: &Value) -> String {
    let Some(targets) = doc.get("targets").and_then(Value::as_array) else {
        return String::new();
    };
    if targets.is_empty() {
        return String::new();
    }
    let mut tabs = Vec::new();
    let mut controls = Vec::new();
    let mut pages = Vec::new();
    for t in targets {
        let Some(m) = t.as_object() else {
            continue;
        };
        let key = m
            .get("key")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .map(|s| py_strip(&s).to_owned())
            .unwrap_or_default();
        let name_obj = m.get("name").and_then(Value::as_object);
        let name = name_obj
            .and_then(|no| {
                no.get("zh")
                    .filter(|v| py_truthy(v))
                    .or_else(|| no.get("en").filter(|v| py_truthy(v)))
            })
            .map(py_str)
            .map(|s| py_strip(&s).to_owned())
            .unwrap_or_default();
        if key.is_empty() || name.is_empty() {
            continue;
        }
        let scheme = m.get("scheme").and_then(Value::as_str).unwrap_or("");
        if scheme == "page" {
            let mut line = format!("- `{key}` {name}");
            let flag = m
                .get("requiresFlag")
                .filter(|v| py_truthy(v))
                .map(py_str)
                .map(|s| py_strip(&s).to_owned())
                .unwrap_or_default();
            if !flag.is_empty() {
                line.push_str(&format!("（需先开启功能开关 {flag}）"));
            }
            pages.push(line);
        } else if scheme == "setting" && m.get("tabLevel").is_some_and(py_truthy) {
            tabs.push(format!("`{key}` {name}"));
        } else if scheme == "setting" {
            let mut desc = m
                .get("description")
                .and_then(Value::as_object)
                .and_then(|d| d.get("zh"))
                .filter(|v| py_truthy(v))
                .map(py_str)
                .map(|s| py_strip(&s).to_owned())
                .unwrap_or_default();
            if desc.chars().count() > 60 {
                desc = format!("{}…", take_chars(&desc, 59));
            }
            let mut line = format!("- `{key}` {name}");
            if !desc.is_empty() {
                line.push_str(&format!(" — {desc}"));
            }
            controls.push(line);
        }
    }
    if tabs.is_empty() && controls.is_empty() && pages.is_empty() {
        return String::new();
    }
    let mut sections: Vec<String> = vec![
        "## 界面导航目录".into(),
        String::new(),
        "当用户询问某个功能在哪里设置、或想打开某个页面时，在回答中附上跳转链接（前端会渲染成可点击按钮，点击直达对应界面并高亮目标）：".into(),
        "- 设置页签/设置项：`[按钮文字](setting:<key>)`".into(),
        "- 子页面：`[按钮文字](page:<key>)`".into(),
        "只能使用下面列出的 key，不要编造；一次回复最多给出一两个最相关的链接。".into(),
    ];
    if !tabs.is_empty() {
        sections.push(String::new());
        sections.push(format!("设置页签（setting:）：{}", tabs.join(" · ")));
    }
    if !controls.is_empty() {
        sections.push(String::new());
        sections.push("设置项（setting:）：".into());
        sections.extend(controls);
    }
    if !pages.is_empty() {
        sections.push(String::new());
        sections.push("子页面（page:）：".into());
        sections.extend(pages);
    }
    sections.join("\n")
}

// ============================================================================
// 15. packages/tofu-core-utils/src
// ============================================================================

pub fn hg_require_request_id(value: &Value, field: &str) -> CoreResult<String> {
    let Some(s) = value.as_str() else {
        return Err(CoreError::value(format!("{field} must be a string")));
    };
    let req_id = py_strip(s);
    if req_id.is_empty() {
        return Err(CoreError::value(format!("{field} is required")));
    }
    if req_id.chars().count() > 256 {
        return Err(CoreError::value(format!("{field} exceeds 256 characters")));
    }
    Ok(req_id.to_owned())
}

pub fn hg_require_declared_choice(question_round: &Value, response: &Value) -> CoreResult<Value> {
    let Some(qr) = question_round.as_object() else {
        return Err(CoreError::value("Invalid human guidance round"));
    };
    if qr.get("guidanceType").and_then(Value::as_str) != Some("choice") {
        return Ok(response.clone());
    }
    let Some(declared) = qr.get("guidanceOptions").and_then(Value::as_array) else {
        return Err(CoreError::value(
            "Human guidance has no valid declared choices",
        ));
    };
    if declared.is_empty() {
        return Err(CoreError::value(
            "Human guidance has no valid declared choices",
        ));
    }
    for opt in declared {
        let label = match opt {
            Value::Object(m) => m.get("label").and_then(Value::as_str),
            Value::String(s) => Some(s.as_str()),
            _ => None,
        };
        if label.is_none_or(str::is_empty) {
            return Err(CoreError::value(
                "Human guidance has no valid declared choices",
            ));
        }
    }
    let Some(resp_str) = response.as_str() else {
        return Err(bad_request(
            "Human guidance response is empty",
            Some("humanResponse"),
        ));
    };
    if py_strip(resp_str).is_empty() {
        return Err(bad_request(
            "Human guidance response is empty",
            Some("humanResponse"),
        ));
    }
    Ok(Value::String(resp_str.to_owned()))
}

pub fn hg_answered_guidance_round(question: &Value, response: &str, command_id: &str) -> Value {
    let mut res = question.as_object().cloned().unwrap_or_default();
    let gid = res.get("guidanceId").cloned();
    res.insert(
        "guidanceResponse".into(),
        Value::String(response.to_owned()),
    );
    res.insert(
        "guidanceAnswerCommandId".into(),
        Value::String(command_id.to_owned()),
    );
    res.insert("status".into(), Value::String("completed".into()));
    res.insert("resultSummary".into(), Value::String(response.to_owned()));
    let human_text = format!("Human response: {response}");
    res.insert("resultText".into(), Value::String(human_text.clone()));
    res.insert("toolContent".into(), Value::String(human_text));
    for key in ["results", "toolMeta"] {
        if let Some(entries) = res.get_mut(key).and_then(Value::as_array_mut) {
            for entry in entries.iter_mut() {
                if let Some(em) = entry.as_object_mut() {
                    if em.get("guidanceId") == gid.as_ref() {
                        em.insert("userResponse".into(), Value::String(response.to_owned()));
                        em.insert("waiting".into(), Value::Bool(false));
                        em.insert("received".into(), Value::Bool(true));
                    }
                }
            }
        }
    }
    Value::Object(res)
}

pub fn hg_preserve_guidance_answers(previous: &Value, candidate: &Value) -> Value {
    let mut accepted: Vec<(Value, Value)> = Vec::new();
    let mut accepted_map: HashMap<String, usize> = HashMap::new();
    if let Some(rounds) = previous.get("toolRounds").and_then(Value::as_array) {
        for r in rounds {
            if let Some(m) = r.as_object() {
                if m.get("guidanceAnswerCommandId").is_some_and(py_truthy) {
                    let gid = m.get("guidanceId").cloned().unwrap_or(Value::Null);
                    let k = serde_json::to_string(&gid).unwrap_or_default();
                    if let Some(&idx) = accepted_map.get(&k) {
                        accepted[idx] = (gid, r.clone());
                    } else {
                        accepted_map.insert(k, accepted.len());
                        accepted.push((gid, r.clone()));
                    }
                }
            }
        }
    }
    if accepted.is_empty() {
        return candidate.clone();
    }
    let mut result = candidate.as_object().cloned().unwrap_or_default();
    let rounds = result
        .entry("toolRounds")
        .or_insert_with(|| Value::Array(Vec::new()));
    if !rounds.is_array() {
        *rounds = Value::Array(Vec::new());
    }
    let rounds_arr = rounds.as_array_mut().unwrap();
    let mut present: HashSet<String> = HashSet::new();
    for slot in rounds_arr.iter_mut() {
        if let Some(m) = slot.as_object() {
            let gid = m.get("guidanceId").cloned().unwrap_or(Value::Null);
            let k = serde_json::to_string(&gid).unwrap_or_default();
            if let Some(&idx) = accepted_map.get(&k) {
                let receipt = &accepted[idx].1;
                let resp = receipt
                    .get("guidanceResponse")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let cid = receipt
                    .get("guidanceAnswerCommandId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                *slot = hg_answered_guidance_round(slot, resp, cid);
                present.insert(k);
            }
        }
    }
    for (gid, receipt) in accepted {
        let k = serde_json::to_string(&gid).unwrap_or_default();
        if !present.contains(&k) {
            rounds_arr.push(receipt);
        }
    }
    Value::Object(result)
}

// ============================================================================
// 16. packages/tofu-manager/src
// ============================================================================

const CLEAN_REASONS: &[&str] = &["manual", "signal", "restart", "memory_recycle"];
const SIGNAL_PRESERVES: &[&str] = &["manual", "restart", "memory_recycle"];

pub fn shutdown_classify_marker(marker: &Value, now: f64) -> Value {
    let Some(m) = marker.as_object().filter(|o| !o.is_empty()) else {
        return json!({
            "verdict": "first_boot",
            "manual": false,
            "reason": Value::Null,
            "prev_pid": Value::Null,
            "prev_host": Value::Null,
            "age_secs": Value::Null,
        });
    };
    let state = m.get("state").and_then(Value::as_str).unwrap_or("");
    let prev_pid = m.get("pid").cloned().unwrap_or(Value::Null);
    let prev_host = m.get("host").cloned().unwrap_or(Value::Null);
    let reason = m.get("reason").cloned().unwrap_or(Value::Null);
    let stamp = m
        .get("clean_ts")
        .filter(|v| py_truthy(v))
        .or_else(|| m.get("boot_ts").filter(|v| py_truthy(v)));
    let age = stamp
        .and_then(|s| coerce_f64_opt(Some(s)))
        .filter(|f| f.is_finite())
        .map(|f| (now - f).max(0.0));
    if state == "clean" {
        let manual = reason.as_str().is_some_and(|r| CLEAN_REASONS.contains(&r));
        json!({
            "verdict": "clean",
            "manual": manual,
            "reason": reason,
            "prev_pid": prev_pid,
            "prev_host": prev_host,
            "age_secs": age,
        })
    } else {
        json!({
            "verdict": "unclean",
            "manual": false,
            "reason": Value::Null,
            "prev_pid": prev_pid,
            "prev_host": prev_host,
            "age_secs": age,
        })
    }
}

pub fn shutdown_mark_clean_doc(
    current: &Value,
    reason: &str,
    pid: i64,
    host: &str,
    now: f64,
) -> Value {
    if let Some(m) = current.as_object() {
        let prior = m
            .get("reason")
            .filter(|v| py_truthy(v))
            .map(py_str)
            .unwrap_or_default();
        if reason == "signal"
            && m.get("state").and_then(Value::as_str) == Some("clean")
            && m.get("pid").and_then(strict_int) == Some(pid)
            && SIGNAL_PRESERVES.contains(&prior.as_str())
        {
            return json!({
                "document": current,
                "recorded_reason": prior,
            });
        }
    }
    json!({
        "document": {
            "state": "clean",
            "pid": pid,
            "host": host,
            "clean_ts": now,
            "reason": reason,
        },
        "recorded_reason": reason,
    })
}

pub fn shutdown_mark_drained_doc(
    current: &Value,
    reason: &str,
    pid: i64,
    host: &str,
    now: f64,
) -> Value {
    if let Some(m) = current.as_object() {
        if m.get("state").and_then(Value::as_str) == Some("running")
            && m.get("pid").and_then(strict_int) == Some(pid)
        {
            return json!({
                "state": "clean",
                "pid": pid,
                "host": host,
                "clean_ts": now,
                "reason": reason,
            });
        }
    }
    current.clone()
}

pub fn shutdown_append_boot(raw: &Value, stamp: f64, crashed: bool, keep: usize) -> Value {
    let mut boots: Vec<Value> = Vec::new();
    if let Some(arr) = raw.as_array() {
        for entry in arr {
            if let Some(m) = entry.as_object() {
                if coerce_f64_opt(m.get("at")).is_some_and(f64::is_finite) {
                    boots.push(entry.clone());
                }
            }
        }
    }
    boots.push(json!({"at": stamp, "crashed": crashed}));
    if boots.len() > keep {
        let drop_n = boots.len() - keep;
        boots.drain(0..drop_n);
    }
    let crash_boots: Vec<f64> = boots
        .iter()
        .filter_map(|e| {
            let m = e.as_object()?;
            if m.get("crashed") == Some(&Value::Bool(true)) {
                coerce_f64_opt(m.get("at")).filter(|f| f.is_finite())
            } else {
                None
            }
        })
        .collect();
    json!({"boots": boots, "crash_boots": crash_boots})
}

pub fn shutdown_is_restart_storm(
    boots: &Value,
    now: f64,
    window_secs: f64,
    threshold: usize,
) -> bool {
    let mut recent = 0usize;
    if let Some(arr) = boots.as_array() {
        for item in arr {
            let ts = if let Some(m) = item.as_object() {
                if m.get("crashed") == Some(&Value::Bool(true)) {
                    coerce_f64_opt(m.get("at"))
                } else {
                    None
                }
            } else {
                coerce_f64_opt(Some(item))
            };
            if let Some(t) = ts.filter(|f| f.is_finite()) {
                if (now - t) <= window_secs {
                    recent += 1;
                }
            }
        }
    }
    recent >= threshold
}

// ============================================================================
// 17. packages/tofu-core-utils/src
// ============================================================================

fn eh_canon_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[-_.]+").unwrap())
}

fn eh_ext_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?P<base>.+?)\.(?:cpython-\d+[^.]*|abi\d+|cp\d+[^.]*)?\.?(?:so|pyd|dylib)$")
            .unwrap()
    })
}

fn eh_dist_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?P<name>.+)-(?P<version>[^-]+)\.dist-info$").unwrap())
}

pub fn eh_canonical_name(name: &str) -> String {
    eh_canon_re().replace_all(name, "-").to_lowercase()
}

pub fn eh_strip_ext_suffix(filename: &str) -> Option<String> {
    let caps = eh_ext_re().captures(filename)?;
    let base = caps.name("base")?.as_str();
    if base.is_empty() {
        None
    } else {
        Some(base.to_owned())
    }
}

pub fn eh_analyze_dist_info(entries: &[String]) -> Vec<Value> {
    let mut by_name: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for entry in entries {
        if !entry.ends_with(".dist-info") {
            continue;
        }
        let Some(caps) = eh_dist_re().captures(entry) else {
            continue;
        };
        let cname = eh_canonical_name(&caps["name"]);
        let ver = caps["version"].to_owned();
        by_name.entry(cname).or_default().push((ver, entry.clone()));
    }
    let mut issues = Vec::new();
    for (cname, mut versions) in by_name {
        if versions.len() > 1 {
            versions.sort();
            let ver_list: Vec<&str> = versions.iter().map(|(v, _)| v.as_str()).collect();
            let paths: Vec<String> = versions.iter().map(|(_, d)| d.clone()).collect();
            issues.push(json!({
                "kind": "duplicate_dist_info",
                "package": cname,
                "detail": format!(
                    "{} dist-info dirs present ({}) — a reinstall left stale metadata; imported version may not match any dir",
                    versions.len(),
                    ver_list.join(", ")
                ),
                "paths": paths,
                "severity": "warning",
            }));
        }
    }
    issues
}

pub fn eh_analyze_shadow_so(candidates: &[String], recorded: &[String]) -> Vec<Value> {
    let rec_set: HashSet<&str> = recorded.iter().map(String::as_str).collect();
    let mut by_pkg: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for rel in candidates {
        let norm = rel.replace('\\', "/");
        if rec_set.contains(norm.as_str()) {
            continue;
        }
        let top_pkg = norm.split('/').next().unwrap_or(&norm);
        let pkg = if top_pkg.is_empty() {
            norm.clone()
        } else {
            top_pkg.to_owned()
        };
        by_pkg.entry(pkg).or_default().push(norm);
    }
    let mut issues = Vec::new();
    for (pkg, mut paths) in by_pkg {
        paths.sort();
        issues.push(json!({
            "kind": "shadow_so",
            "package": pkg,
            "detail": format!(
                "{} orphaned compiled file(s) shadow a sibling .py but are absent from every dist-info RECORD — a prior version was overwritten without cleanup; imports resolve the stale .so",
                paths.len()
            ),
            "paths": paths,
            "severity": "error",
        }));
    }
    issues
}

pub fn eh_correlate_issues(dupes: &Value, shadows: &Value) -> Vec<Value> {
    let mut shadow_names: HashSet<String> = HashSet::new();
    let shadow_arr = shadows.as_array().cloned().unwrap_or_default();
    for s in &shadow_arr {
        if let Some(pkg) = s.get("package").and_then(Value::as_str) {
            shadow_names.insert(eh_canonical_name(pkg));
        }
    }
    let mut out = Vec::new();
    if let Some(arr) = dupes.as_array() {
        for d in arr {
            let mut copy = d.as_object().cloned().unwrap_or_default();
            let pkg = copy.get("package").and_then(Value::as_str).unwrap_or("");
            if shadow_names.contains(&eh_canonical_name(pkg)) {
                copy.insert("severity".into(), Value::String("error".into()));
                let det = copy
                    .get("detail")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                copy.insert(
                    "detail".into(),
                    Value::String(format!(
                        "{det} — AND an orphaned shadow .so is present (half-overwrite)"
                    )),
                );
            }
            out.push(Value::Object(copy));
        }
    }
    out.extend(shadow_arr);
    out
}

// ============================================================================
// 18. packages/tofu-core-utils/src/artifacts (validate_rich blocks)
// ============================================================================

fn cit_bad_chars_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\s\x00-\x1f\x7f\\]").unwrap())
}

pub fn rich_resp_validate_blocks(blocks: &Value) -> CoreResult<Value> {
    let Some(arr) = blocks.as_array() else {
        return Err(CoreError::value("blocks must be a list"));
    };
    let mut ids: HashSet<String> = HashSet::new();
    let mut refs: Vec<Value> = Vec::new();
    for block in arr {
        let Some(bm) = block.as_object() else {
            return Err(CoreError::value("block must be an object"));
        };
        let bid = bm.get("id").and_then(Value::as_str).unwrap_or("");
        if !ids.insert(bid.to_owned()) {
            return Err(CoreError::value("Duplicate block id"));
        }
        let kind = bm.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "table" => {
                let col_n = bm
                    .get("columns")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                if let Some(rows) = bm.get("rows").and_then(Value::as_array) {
                    if rows
                        .iter()
                        .any(|r| r.as_array().map(Vec::len).unwrap_or(0) != col_n)
                    {
                        return Err(CoreError::value("Table row width must match columns"));
                    }
                }
            }
            "citations" => {
                let sources = bm
                    .get("sources")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let mut sids: HashSet<&str> = HashSet::new();
                for s in sources {
                    let sid = s.get("id").and_then(Value::as_str).unwrap_or("");
                    if !sids.insert(sid) {
                        return Err(CoreError::value("Duplicate citation source id"));
                    }
                    let raw_url = s.get("url").and_then(Value::as_str).unwrap_or("");
                    let low = raw_url.to_lowercase();
                    if !(low.starts_with("http://") || low.starts_with("https://"))
                        || cit_bad_chars_re().is_match(raw_url)
                    {
                        return Err(CoreError::value(
                            "Citation URL must be an unambiguous HTTP(S) URL",
                        ));
                    }
                    // Reject credentials in authority (even empty `user@` or `:pass@`) and invalid ports.
                    let after_scheme = raw_url.split_once("://").map(|(_, r)| r).unwrap_or("");
                    let authority = after_scheme
                        .split(&['/', '?', '#'][..])
                        .next()
                        .unwrap_or("");
                    if authority.contains('@') {
                        return Err(CoreError::value(
                            "Citation URL must have a host without credentials",
                        ));
                    }
                    let Ok(parsed) = Url::parse(raw_url) else {
                        return Err(CoreError::value(
                            "Citation URL must have a host without credentials",
                        ));
                    };
                    if parsed.host_str().is_none_or(str::is_empty)
                        || !parsed.username().is_empty()
                        || parsed.password().is_some()
                    {
                        return Err(CoreError::value(
                            "Citation URL must have a host without credentials",
                        ));
                    }
                }
            }
            "data_chart" => {
                let series = bm
                    .get("series")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let mut sids: HashSet<&str> = HashSet::new();
                let mut points: Vec<&Map<String, Value>> = Vec::new();
                for item in series {
                    let sid = item.get("id").and_then(Value::as_str).unwrap_or("");
                    if !sids.insert(sid) {
                        return Err(CoreError::value("Duplicate chart series id"));
                    }
                    if let Some(pts) = item.get("points").and_then(Value::as_array) {
                        for pt in pts {
                            if let Some(pm) = pt.as_object() {
                                points.push(pm);
                            }
                        }
                    }
                }
                let ckind = bm.get("kind").and_then(Value::as_str).unwrap_or("");
                if matches!(ckind, "line" | "scatter")
                    && points.iter().any(|p| !p.contains_key("x"))
                {
                    return Err(CoreError::value(
                        "Cartesian charts require numeric x coordinates",
                    ));
                }
                if matches!(ckind, "bar" | "pie")
                    && points
                        .iter()
                        .any(|p| !p.get("label").is_some_and(py_truthy))
                {
                    return Err(CoreError::value("Categorical charts require point labels"));
                }
                if ckind == "pie" {
                    let sum: f64 = points
                        .iter()
                        .filter_map(|p| p.get("value").and_then(Value::as_f64))
                        .sum();
                    let any_neg = points
                        .iter()
                        .any(|p| p.get("value").and_then(Value::as_f64).unwrap_or(0.0) < 0.0);
                    if series.len() != 1 || any_neg || sum <= 0.0 {
                        return Err(CoreError::value(
                            "Pie charts require one nonnegative series with a positive total",
                        ));
                    }
                }
            }
            "timeline" => {
                let axis = bm.get("axis").and_then(Value::as_object);
                let start = axis
                    .and_then(|a| a.get("start"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                let end = axis
                    .and_then(|a| a.get("end"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                if start.partial_cmp(&end) != Some(std::cmp::Ordering::Less) {
                    return Err(CoreError::value("Timeline axis start must precede end"));
                }
                let lanes = bm
                    .get("lanes")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let mut lane_ids: HashSet<&str> = HashSet::new();
                for lane in lanes {
                    let lid = lane.get("id").and_then(Value::as_str).unwrap_or("");
                    if !lane_ids.insert(lid) {
                        return Err(CoreError::value("Duplicate timeline lane id"));
                    }
                }
                for lane in lanes {
                    if let Some(ivs) = lane.get("intervals").and_then(Value::as_array) {
                        for iv in ivs {
                            let s = iv.get("start").and_then(Value::as_f64).unwrap_or(0.0);
                            let e = iv.get("end").and_then(Value::as_f64).unwrap_or(0.0);
                            if !(start <= s && s < e && e <= end) {
                                return Err(CoreError::value(
                                    "Timeline interval must be ordered within axis bounds",
                                ));
                            }
                        }
                    }
                }
                if let Some(markers) = bm.get("markers").and_then(Value::as_array) {
                    for mk in markers {
                        let t = mk.get("time").and_then(Value::as_f64).unwrap_or(0.0);
                        if !(start <= t && t <= end) {
                            return Err(CoreError::value(
                                "Timeline marker must be within axis bounds",
                            ));
                        }
                        if let Some(lid_v) = mk.get("laneId") {
                            let lid = lid_v.as_str().unwrap_or("");
                            if !lane_ids.contains(lid) {
                                return Err(CoreError::value("Timeline marker lane unavailable"));
                            }
                        }
                    }
                }
            }
            "comparison" | "chart" => {
                if let Some(metrics) = bm.get("metrics").and_then(Value::as_array) {
                    for m in metrics {
                        if m.get("status").and_then(Value::as_str) == Some("passed") {
                            if let Some(budget) = m.get("budget").and_then(Value::as_f64) {
                                let cand =
                                    m.get("candidate").and_then(Value::as_f64).unwrap_or(0.0);
                                let lower =
                                    m.get("direction").and_then(Value::as_str) == Some("lower");
                                if (lower && cand > budget) || (!lower && cand < budget) {
                                    return Err(CoreError::value(
                                        "Declared pass contradicts the absolute budget",
                                    ));
                                }
                            }
                        }
                    }
                }
            }
            "image_gallery" => {
                if let Some(imgs) = bm.get("images").and_then(Value::as_array) {
                    for img in imgs {
                        if let Some(id) = img.get("id").and_then(Value::as_str) {
                            refs.push(json!(["asset", id]));
                        }
                    }
                }
            }
            "artifact_reference" => {
                if let Some(id) = bm.get("artifactId").and_then(Value::as_str) {
                    refs.push(json!(["artifact", id]));
                }
            }
            "action_panel" => {
                if let Some(actions) = bm.get("actions").and_then(Value::as_array) {
                    for a in actions {
                        let ak = a.get("kind").and_then(Value::as_str).unwrap_or("");
                        if let Some(tid) = a.get("targetId").and_then(Value::as_str) {
                            let rkind = if ak.ends_with("_asset") {
                                "asset"
                            } else {
                                "artifact"
                            };
                            refs.push(json!([rkind, tid]));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(Value::Array(refs))
}

// ============================================================================
// 19. frontend/src/settings-panels
// ============================================================================

fn sp_marker_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<!--\s*SETTINGS_PANEL:([a-z_]+)\s*-->").unwrap())
}

pub fn sp_find_markers(html: &str) -> Vec<String> {
    sp_marker_re()
        .captures_iter(html)
        .filter_map(|c| c.get(1).map(|m| m.as_str().to_owned()))
        .collect()
}

pub fn sp_strip_tab(html: &str, tab: &str, kind: &str) -> Value {
    let escaped = regex::escape(tab);
    let pat = if kind == "nav" {
        format!(
            r#"(?sm)^[ \t]*<button class="settings-tab" data-tab="{escaped}"[^>]*>.*?</button>\n?"#
        )
    } else {
        format!(r"(?m)^[ \t]*<!--\s*SETTINGS_PANEL:{escaped}\s*-->[ \t]*\n?")
    };
    let Ok(re) = Regex::new(&pat) else {
        return json!({"html": html, "count": 0});
    };
    if let Some(m) = re.find(html) {
        let mut out = String::with_capacity(html.len() - (m.end() - m.start()));
        out.push_str(&html[..m.start()]);
        out.push_str(&html[m.end()..]);
        json!({"html": out, "count": 1})
    } else {
        json!({"html": html, "count": 0})
    }
}

// ============================================================================
// 20. packages/tofu-core-utils/src/network_auth (IP public classifier matching Python ipaddress.is_global)
// ============================================================================

fn ipv4_is_public(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    // Exclude non-global / special-purpose IPv4 blocks matching Python 3.12 ipaddress.IPv4Address.is_global
    if o[0] == 0                                        // 0.0.0.0/8 (unspecified / current network)
        || o[0] == 10                                   // 10.0.0.0/8 (RFC 1918)
        || (o[0] == 100 && (o[1] & 0xc0) == 64)         // 100.64.0.0/10 (RFC 6598 CGNAT)
        || o[0] == 127                                  // 127.0.0.0/8 (loopback)
        || (o[0] == 169 && o[1] == 254)                 // 169.254.0.0/16 (link-local)
        || (o[0] == 172 && (o[1] & 0xf0) == 16)         // 172.16.0.0/12 (RFC 1918)
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)      // 192.0.0.0/24 (IETF protocol)
        || (o[0] == 192 && o[1] == 0 && o[2] == 2)      // 192.0.2.0/24 (TEST-NET-1)
        || (o[0] == 192 && o[1] == 168)                 // 192.168.0.0/16 (RFC 1918)
        || (o[0] == 198 && (o[1] & 0xfe) == 18)         // 198.18.0.0/15 (benchmarking)
        || (o[0] == 198 && o[1] == 51 && o[2] == 100)   // 198.51.100.0/24 (TEST-NET-2)
        || (o[0] == 203 && o[1] == 0 && o[2] == 113)    // 203.0.113.0/24 (TEST-NET-3)
        || o[0] >= 224
    // 224.0.0.0/4 multicast + 240.0.0.0/4 reserved + 255.255.255.255
    {
        return false;
    }
    true
}

fn ipv6_is_public(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return ipv4_is_public(v4);
    }
    if ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() {
        return false;
    }
    let s = ip.segments();
    // Link-local fe80::/10
    if (s[0] & 0xffc0) == 0xfe80 {
        return false;
    }
    // Unique local fc00::/7
    if (s[0] & 0xfe00) == 0xfc00 {
        return false;
    }
    // Site-local fec0::/10 (deprecated / non-global)
    if (s[0] & 0xffc0) == 0xfec0 {
        return false;
    }
    // Documentation 2001:db8::/32
    if s[0] == 0x2001 && s[1] == 0x0db8 {
        return false;
    }
    // Discard 100::/64
    if s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0 {
        return false;
    }
    // 64:ff9b::/96 NAT64 well-known / 64:ff9b:1::/48 local-use
    if s[0] == 0x0064 && s[1] == 0xff9b {
        return false;
    }
    // 2001::/23 IETF protocol assignments (except 2001:1::1/128, 2001:1::2/128, 2001:3::/32, 2001:4:112::/48, 2001:20::/28, 2001:30::/28)
    if s[0] == 0x2001 && (s[1] & 0xfe00) == 0x0000 {
        let allowed_global =
            (s[1] == 0x0001 && s[2..7] == [0, 0, 0, 0, 0] && matches!(s[7], 1 | 2))
                || s[1] == 0x0003
                || (s[1] == 0x0004 && s[2] == 0x0112)
                || (s[1] & 0xfff0) == 0x0020
                || (s[1] & 0xfff0) == 0x0030;
        if !allowed_global {
            return false;
        }
    }
    // 2002::/16 6to4 is non-global in Python 3.12 ipaddress
    if s[0] == 0x2002 {
        return false;
    }
    // Only 2000::/3 (global unicast) is global in IANA IPv6 space
    (s[0] & 0xe000) == 0x2000
}

pub fn safe_fetch_ip_is_public(ip_string: &str) -> bool {
    let cleaned = ip_string.split('%').next().unwrap_or(ip_string);
    match cleaned.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => ipv4_is_public(v4),
        Ok(IpAddr::V6(v6)) => ipv6_is_public(v6),
        Err(_) => false,
    }
}

// ============================================================================
// 21. packages/tofu-core-utils/src, packages/tofu-core-utils/src, packages/tofu-core-utils/src
// ============================================================================

fn paper_hash_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-f0-9]{8,64}$").unwrap())
}

pub fn paper_hash(text: &str) -> String {
    let trimmed = py_strip(text);
    if trimmed.is_empty() {
        return String::new();
    }
    hex::encode(Sha256::digest(trimmed.as_bytes()))[..32].to_owned()
}

pub fn paper_safe_hash_dir(phash: &Value) -> Option<String> {
    let s = phash.as_str()?;
    if !s.is_empty() && paper_hash_re().is_match(s) {
        Some(s.to_owned())
    } else {
        None
    }
}

pub fn image_sniff_mime(head_b64: &str) -> Option<&'static str> {
    let bytes = B64_STD.decode(head_b64).ok()?;
    if bytes.starts_with(b"\x89PNG") {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF8") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

pub fn pptx_distribute_runs(translated_text: &str, orig_lengths: &[usize]) -> Vec<String> {
    let total_orig: usize = orig_lengths.iter().sum();
    if orig_lengths.is_empty() {
        return Vec::new();
    }
    if total_orig == 0 {
        return vec![translated_text.to_owned()];
    }
    let total_trans_chars = translated_text.chars().count();
    let mut remaining: Vec<char> = translated_text.chars().collect();
    let mut out = Vec::with_capacity(orig_lengths.len());
    for (idx, &olen) in orig_lengths.iter().enumerate() {
        if idx == orig_lengths.len() - 1 {
            out.push(remaining.iter().collect());
        } else {
            let proportion = (olen as f64) / (total_orig as f64);
            let chars = (py_round((total_trans_chars as f64) * proportion, 0) as usize).max(1);
            let mut cut_point = chars.min(remaining.len());
            if cut_point < remaining.len() {
                let lo = cut_point.saturating_sub(10);
                let hi = (cut_point + 10).min(remaining.len());
                if let Some(rel) = remaining[lo..hi].iter().rposition(|&c| c == ' ') {
                    let space_pos = lo + rel;
                    if space_pos > 0 {
                        cut_point = space_pos + 1;
                    }
                }
            }
            out.push(remaining[..cut_point].iter().collect());
            remaining = remaining[cut_point..].to_vec();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_qr_png_and_valid_matrix() {
        let mut m = vec![vec![0u8; 21]; 21];
        for (dy, row) in QR_FINDER.iter().enumerate() {
            for (dx, &v) in row.iter().enumerate() {
                m[dy][dx] = v;
                m[dy][14 + dx] = v;
                m[14 + dy][dx] = v;
            }
        }
        assert!(qr_is_valid_matrix(&m));
        let uri = qr_matrix_to_png_data_uri(&m, 2, 1);
        assert!(uri.starts_with("data:image/png;base64,"));
        let sig = qr_signature(&uri);
        assert_eq!(sig.len(), 16);
    }

    #[test]
    fn test_jsonc_and_css_minify() {
        let stripped = jsonc_strip(
            "{\"a\": \"**/data/**\", // comment\n /* x */ \"b\": 1,}",
            true,
        );
        let parsed: Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(parsed["a"], "**/data/**");
        assert_eq!(parsed["b"], 1);

        let css =
            css_minify("body { /* c */ color: red; background: url(\"data:image/svg+xml,//a\"); }");
        assert_eq!(
            css,
            "body{color: red;background: url(\"data:image/svg+xml,//a\");}"
        );
    }

    #[test]
    fn test_repair_json_and_fingerprint() {
        let r = utils_repair_json("{\"a\": \"C:\\Users\\x\", \"b\": [1, 2,}");
        assert_eq!(r["ok"], true);
        assert_eq!(r["value"]["a"], "C:\\Users\\x");
        assert_eq!(r["value"]["b"], json!([1, 2]));

        let fp = error_fingerprint(
            "Failed on https://x.com/a for '/tmp/foo/bar' id=12345",
            "ValueError",
        );
        assert_eq!(fp, "valueerror: failed on <url> for <s> id=#");
    }

    #[test]
    fn test_safe_fetch_public_ips() {
        assert!(safe_fetch_ip_is_public("8.8.8.8"));
        assert!(!safe_fetch_ip_is_public("127.0.0.1"));
        assert!(!safe_fetch_ip_is_public("169.254.169.254"));
        assert!(!safe_fetch_ip_is_public("::ffff:10.0.0.1"));
        assert!(safe_fetch_ip_is_public("2606:4700:4700::1111"));
    }
}
