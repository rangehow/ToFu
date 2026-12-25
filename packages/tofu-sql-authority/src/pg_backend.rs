//! Pure-Rust PostgreSQL storage backend (`adapters/postgres::PostgresBackend`),
//! SQLite→PostgreSQL SQL dialect translation, one-shot external schema migration,
//! and cutover quiescence probing.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::control::{
    decode_pg_wake_payload, encode_pg_wake_payloads, WorkerControl, WorkerLeaseClock, PG_NOTIFY_CHANNEL,
};
use crate::error::{map_failure, Failure, OpResult, StorageError};
use crate::mount;
use crate::params;
use crate::pg_wire::{PgConfig, PgConnection, PgInterruptHandle, PgPool};
use crate::receipt;
use crate::schema;
use crate::session::{Row, Session, SqlValue};
use crate::sync_util::{lock_unpoisoned, wait_timeout_unpoisoned};
use crate::turn_projection_cache::TurnProjectionCache;

const MAX_DSN_FILE_BYTES: u64 = 16 * 1024;
const POSTGRES_INTEGRITY_QUERY: &str =
    "SELECT NOT pg_is_in_recovery() AS ok, current_setting('data_checksums') AS checksums";

// ── SQLite → PostgreSQL Dialect Translator (Single-Pass Lexer) ─────────────

/// Translate internal catalog SQL authored in SQLite style into PostgreSQL SQL
/// in a single lexical pass.
///
/// Respects single-quoted string literals (`'...'` with `''`), double-quoted
/// identifiers (`"..."` with `""`), dollar-quoted strings (`$tag$...$tag$`),
/// and SQL comments (`--` / `/* ... */`) so literal contents are never altered.
/// Returns `Cow::Borrowed(sql)` with zero allocation when no dialect rewrite
/// or positional `?` placeholder is present.
pub fn translate_sql_for_postgres(sql: &str) -> Cow<'_, str> {
    let mut param_idx = 0usize;
    translate_sql_inner(sql, &mut param_idx, true)
}

/// Replace `?` positional placeholders outside string literals, dollar-quoted
/// strings, double-quoted identifiers, and comments with `$1..$N`.
pub fn replace_positional_placeholders(sql: &str) -> Cow<'_, str> {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut out: Option<String> = None;
    let mut copied_until = 0usize;
    let mut i = 0usize;
    let mut param_idx = 0usize;

    while i < len {
        if let Some(next) = skip_non_code_span(sql, i) {
            i = next;
            continue;
        }
        if bytes[i] == b'?' {
            param_idx += 1;
            let buf = out.get_or_insert_with(|| String::with_capacity(len + 16));
            buf.push_str(&sql[copied_until..i]);
            let _ = write!(buf, "${param_idx}");
            i += 1;
            copied_until = i;
        } else {
            i += 1;
        }
    }

    match out {
        None => Cow::Borrowed(sql),
        Some(mut buf) => {
            buf.push_str(&sql[copied_until..]);
            Cow::Owned(buf)
        }
    }
}

#[inline]
fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

#[inline]
fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[inline]
fn is_dollar_tag_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

#[inline]
fn is_dollar_tag_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

/// Skip a SQL literal (`'...'`, `E'...'`, `"..."`, `$tag$...$tag$`) or comment
/// (`--...\n`, `/*...*/`) starting at byte index `i`. Returns the byte index
/// immediately after the skipped span, or `None` if `sql[i..]` is SQL code.
fn skip_non_code_span(sql: &str, i: usize) -> Option<usize> {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    if i >= len {
        return None;
    }
    if (bytes[i] == b'E' || bytes[i] == b'e')
        && i + 1 < len
        && bytes[i + 1] == b'\''
        && (i == 0 || !is_ident_continue(bytes[i - 1]))
    {
        let mut j = i + 2;
        while j < len {
            if bytes[j] == b'\\' && j + 1 < len {
                j += 2;
            } else if bytes[j] == b'\'' {
                if j + 1 < len && bytes[j + 1] == b'\'' {
                    j += 2;
                } else {
                    return Some(j + 1);
                }
            } else {
                j += 1;
            }
        }
        return Some(len);
    }
    match bytes[i] {
        b'\'' => {
            let mut j = i + 1;
            while j < len {
                if bytes[j] == b'\'' {
                    if j + 1 < len && bytes[j + 1] == b'\'' {
                        j += 2;
                    } else {
                        return Some(j + 1);
                    }
                } else {
                    j += 1;
                }
            }
            Some(len)
        }
        b'"' => {
            let mut j = i + 1;
            while j < len {
                if bytes[j] == b'"' {
                    if j + 1 < len && bytes[j + 1] == b'"' {
                        j += 2;
                    } else {
                        return Some(j + 1);
                    }
                } else {
                    j += 1;
                }
            }
            Some(len)
        }
        b'$' => {
            let mut j = i + 1;
            if j < len && bytes[j] == b'$' {
                j += 1;
            } else if j < len && is_dollar_tag_start(bytes[j]) {
                j += 1;
                while j < len && is_dollar_tag_continue(bytes[j]) {
                    j += 1;
                }
                if j >= len || bytes[j] != b'$' {
                    return None;
                }
                j += 1;
            } else {
                return None;
            }
            let tag = &sql[i..j];
            if let Some(rel_end) = sql[j..].find(tag) {
                Some(j + rel_end + tag.len())
            } else {
                Some(len)
            }
        }
        b'-' if i + 1 < len && bytes[i + 1] == b'-' => {
            let mut j = i + 2;
            while j < len && bytes[j] != b'\n' {
                j += 1;
            }
            Some(j)
        }
        b'/' if i + 1 < len && bytes[i + 1] == b'*' => {
            let mut j = i + 2;
            let mut depth = 1usize;
            while j + 1 < len && depth > 0 {
                if bytes[j] == b'/' && bytes[j + 1] == b'*' {
                    depth += 1;
                    j += 2;
                } else if bytes[j] == b'*' && bytes[j + 1] == b'/' {
                    depth -= 1;
                    j += 2;
                } else {
                    j += 1;
                }
            }
            Some(if depth == 0 { j } else { len })
        }
        _ => None,
    }
}

#[inline]
fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

#[inline]
fn skip_ws_required(bytes: &[u8], i: usize) -> Option<usize> {
    let next = skip_ws(bytes, i);
    (next > i).then_some(next)
}

fn match_keyword_ci(sql: &str, i: usize, kw: &str) -> Option<usize> {
    let bytes = sql.as_bytes();
    let end = i + kw.len();
    if end > bytes.len() {
        return None;
    }
    if !bytes[i..end].eq_ignore_ascii_case(kw.as_bytes()) {
        return None;
    }
    if end < bytes.len() && is_ident_continue(bytes[end]) {
        return None;
    }
    Some(end)
}

fn scan_ident(sql: &str, i: usize) -> Option<(&str, usize)> {
    let bytes = sql.as_bytes();
    if i >= bytes.len() || !is_ident_start(bytes[i]) {
        return None;
    }
    let mut j = i + 1;
    while j < bytes.len() && is_ident_continue(bytes[j]) {
        j += 1;
    }
    Some((&sql[i..j], j))
}

/// Find the closing `)` matching the `(` at `open_paren`, skipping literals
/// and comments. Returns the index of the matching `)`.
fn find_matching_paren(sql: &str, open_paren: usize) -> Option<usize> {
    let bytes = sql.as_bytes();
    if bytes.get(open_paren) != Some(&b'(') {
        return None;
    }
    let mut depth = 1usize;
    let mut i = open_paren + 1;
    while i < bytes.len() {
        if let Some(next) = skip_non_code_span(sql, i) {
            i = next;
            continue;
        }
        match bytes[i] {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Parse a simple single-quoted string literal (no internal escaped quotes)
/// at `i`, returning `(inner_str, end_after_closing_quote)`.
fn parse_simple_sq_literal(sql: &str, i: usize) -> Option<(&str, usize)> {
    let bytes = sql.as_bytes();
    if bytes.get(i) != Some(&b'\'') {
        return None;
    }
    let mut j = i + 1;
    while j < bytes.len() {
        if bytes[j] == b'\'' {
            if j + 1 < bytes.len() && bytes[j + 1] == b'\'' {
                return None;
            }
            return Some((&sql[i + 1..j], j + 1));
        }
        j += 1;
    }
    None
}

/// Parse `CAST( <expr> AS BLOB )` starting at `cast_start`. Returns
/// `(expr_slice, end_after_close_paren)`.
fn parse_cast_as_blob(sql: &str, cast_start: usize) -> Option<(&str, usize)> {
    let bytes = sql.as_bytes();
    let after_cast = match_keyword_ci(sql, cast_start, "CAST")?;
    let open = skip_ws(bytes, after_cast);
    let close = find_matching_paren(sql, open)?;
    // Walk backward from `close` to match `<expr> AS BLOB` at top-level.
    let inner = &sql[open + 1..close];
    let inner_trimmed = inner.trim_end();
    if inner_trimmed.len() < 4 || !inner_trimmed.as_bytes()[inner_trimmed.len() - 4..].eq_ignore_ascii_case(b"BLOB") {
        return None;
    }
    let before_blob_end = inner_trimmed.len() - 4;
    if before_blob_end == 0 || !inner_trimmed.as_bytes()[before_blob_end - 1].is_ascii_whitespace() {
        return None;
    }
    let before_blob = inner_trimmed[..before_blob_end].trim_end();
    if before_blob.len() < 2 || !before_blob.as_bytes()[before_blob.len() - 2..].eq_ignore_ascii_case(b"AS") {
        return None;
    }
    let before_as_end = before_blob.len() - 2;
    if before_as_end == 0 || !before_blob.as_bytes()[before_as_end - 1].is_ascii_whitespace() {
        return None;
    }
    let expr = before_blob[..before_as_end].trim();
    if expr.is_empty() {
        return None;
    }
    Some((expr, close + 1))
}

/// Split top-level comma arguments inside `(start..end)`, skipping nested
/// parens, string literals, and comments.
fn split_top_level_args(sql: &str, start: usize, end: usize) -> Option<(&str, &str)> {
    let bytes = sql.as_bytes();
    let mut depth = 0usize;
    let mut i = start;
    let mut comma = None;
    while i < end {
        if let Some(next) = skip_non_code_span(sql, i) {
            i = next.min(end);
            continue;
        }
        match bytes[i] {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                if comma.is_some() {
                    return None;
                }
                comma = Some(i);
            }
            _ => {}
        }
        i += 1;
    }
    let comma = comma?;
    Some((sql[start..comma].trim(), sql[comma + 1..end].trim()))
}

fn translate_sql_inner<'a>(sql: &'a str, param_idx: &mut usize, top_level: bool) -> Cow<'a, str> {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut out: Option<String> = None;
    let mut copied_until = 0usize;
    let mut i = 0usize;

    let mut append_on_conflict_do_nothing = false;
    let mut saw_on_conflict = false;
    let mut pending_replace_suffix: Option<String> = None;
    let mut at_statement_start = top_level;

    macro_rules! push_rewrite {
        ($match_start:expr, $match_end:expr, $write_body:expr) => {{
            let buf = out.get_or_insert_with(|| String::with_capacity(len + 32));
            buf.push_str(&sql[copied_until..$match_start]);
            ($write_body)(buf);
            copied_until = $match_end;
            i = $match_end;
        }};
    }

    while i < len {
        if let Some(next) = skip_non_code_span(sql, i) {
            if bytes[i] == b'E' || bytes[i] == b'e' {
                at_statement_start = false;
            }
            i = next;
            continue;
        }

        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }

        if bytes[i] == b'?' {
            *param_idx += 1;
            let p = *param_idx;
            push_rewrite!(i, i + 1, |buf: &mut String| {
                let _ = write!(buf, "${p}");
            });
            at_statement_start = false;
            continue;
        }

        if is_ident_start(bytes[i]) {
            let ident_start = i;
            let mut ident_end = i + 1;
            while ident_end < len && is_ident_continue(bytes[ident_end]) {
                ident_end += 1;
            }
            let word = &sql[ident_start..ident_end];

            // Track `ON CONFLICT` outside literals/comments for `INSERT OR IGNORE`.
            if top_level && word.eq_ignore_ascii_case("ON") {
                if let Some(ws) = skip_ws_required(bytes, ident_end) {
                    if match_keyword_ci(sql, ws, "CONFLICT").is_some() {
                        saw_on_conflict = true;
                    }
                }
            }

            // 1 & 2. `INSERT OR IGNORE INTO` / `INSERT OR REPLACE INTO table(cols) VALUES (...)`
            if top_level && word.eq_ignore_ascii_case("INSERT") {
                if let Some(after_or_ws) = skip_ws_required(bytes, ident_end) {
                    if let Some(after_or) = match_keyword_ci(sql, after_or_ws, "OR") {
                        if let Some(after_kind_ws) = skip_ws_required(bytes, after_or) {
                            if let Some(after_ignore) = match_keyword_ci(sql, after_kind_ws, "IGNORE") {
                                if let Some(after_into_ws) = skip_ws_required(bytes, after_ignore) {
                                    if let Some(after_into) = match_keyword_ci(sql, after_into_ws, "INTO") {
                                        append_on_conflict_do_nothing = true;
                                        push_rewrite!(ident_start, after_into, |buf: &mut String| {
                                            buf.push_str("INSERT INTO");
                                        });
                                        at_statement_start = false;
                                        continue;
                                    }
                                }
                            } else if at_statement_start {
                                if let Some(after_replace) = match_keyword_ci(sql, after_kind_ws, "REPLACE") {
                                    if let Some(after_into_ws) = skip_ws_required(bytes, after_replace) {
                                        if let Some(after_into) = match_keyword_ci(sql, after_into_ws, "INTO") {
                                            if let Some(table_start) = skip_ws_required(bytes, after_into) {
                                                if let Some((table, after_table)) = scan_ident(sql, table_start) {
                                                    let open_cols = skip_ws(bytes, after_table);
                                                    if let Some(close_cols) = find_matching_paren(sql, open_cols) {
                                                        let after_cols = skip_ws(bytes, close_cols + 1);
                                                        if let Some(after_values) =
                                                            match_keyword_ci(sql, after_cols, "VALUES")
                                                        {
                                                            let open_vals = skip_ws(bytes, after_values);
                                                            if let Some(close_vals) =
                                                                find_matching_paren(sql, open_vals)
                                                            {
                                                                let rest = sql[close_vals + 1..].trim();
                                                                if rest.is_empty() || rest == ";" {
                                                                    let cols_raw =
                                                                        sql[open_cols + 1..close_cols].trim();
                                                                    let cols: Vec<&str> = cols_raw
                                                                        .split(',')
                                                                        .map(str::trim)
                                                                        .filter(|c| !c.is_empty())
                                                                        .collect();
                                                                    if let Some((pk_cols, non_pk)) =
                                                                        split_conflict_columns(table, &cols)
                                                                    {
                                                                        let suffix = if non_pk.is_empty() {
                                                                            format!(
                                                                                " ON CONFLICT ({}) DO NOTHING",
                                                                                pk_cols.join(", ")
                                                                            )
                                                                        } else {
                                                                            let updates = non_pk
                                                                                .iter()
                                                                                .map(|c| format!("{c} = EXCLUDED.{c}"))
                                                                                .collect::<Vec<_>>()
                                                                                .join(", ");
                                                                            format!(
                                                                                " ON CONFLICT ({}) DO UPDATE SET {updates}",
                                                                                pk_cols.join(", ")
                                                                            )
                                                                        };
                                                                        pending_replace_suffix = Some(suffix);
                                                                        push_rewrite!(
                                                                            ident_start,
                                                                            close_cols + 1,
                                                                            |buf: &mut String| {
                                                                                let _ = write!(
                                                                                    buf,
                                                                                    "INSERT INTO {table}({cols_raw})"
                                                                                );
                                                                            }
                                                                        );
                                                                        at_statement_start = false;
                                                                        continue;
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // 3. `COLLATE BINARY` -> `COLLATE "C"`
            if word.eq_ignore_ascii_case("COLLATE") {
                if let Some(ws) = skip_ws_required(bytes, ident_end) {
                    if let Some(after_bin) = match_keyword_ci(sql, ws, "BINARY") {
                        push_rewrite!(ident_start, after_bin, |buf: &mut String| {
                            buf.push_str(r#"COLLATE "C""#);
                        });
                        at_statement_start = false;
                        continue;
                    }
                }
            }

            // 4. `LENGTH(CAST(expr AS BLOB))` -> `octet_length(convert_to(CAST(expr AS TEXT), 'UTF8'))`
            if word.eq_ignore_ascii_case("LENGTH") {
                let open = skip_ws(bytes, ident_end);
                if let Some(close) = find_matching_paren(sql, open) {
                    let cast_pos = skip_ws(bytes, open + 1);
                    if let Some((expr, after_cast_close)) = parse_cast_as_blob(sql, cast_pos) {
                        if skip_ws(bytes, after_cast_close) == close {
                            let translated_expr = translate_sql_inner(expr, param_idx, false);
                            push_rewrite!(ident_start, close + 1, |buf: &mut String| {
                                let _ =
                                    write!(buf, "octet_length(convert_to(CAST({translated_expr} AS TEXT), 'UTF8'))");
                            });
                            at_statement_start = false;
                            continue;
                        }
                    }
                }
            }

            // 5. `CAST(expr AS BLOB)` -> `convert_to(CAST(expr AS TEXT), 'UTF8')`
            if word.eq_ignore_ascii_case("CAST") {
                if let Some((expr, after_close)) = parse_cast_as_blob(sql, ident_start) {
                    let translated_expr = translate_sql_inner(expr, param_idx, false);
                    push_rewrite!(ident_start, after_close, |buf: &mut String| {
                        let _ = write!(buf, "convert_to(CAST({translated_expr} AS TEXT), 'UTF8')");
                    });
                    at_statement_start = false;
                    continue;
                }
            }

            // 6. `json_extract(expr, '$.a.b')` and `json_extract(expr, '$[0]')`
            if word.eq_ignore_ascii_case("json_extract") {
                let open = skip_ws(bytes, ident_end);
                if let Some(close) = find_matching_paren(sql, open) {
                    if let Some((expr, arg2)) = split_top_level_args(sql, open + 1, close) {
                        if let Some((lit, lit_end)) = parse_simple_sq_literal(arg2, 0) {
                            if lit_end == arg2.len() {
                                if let Some(path) = lit.strip_prefix("$.") {
                                    if !path.is_empty()
                                        && path.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
                                    {
                                        let translated_expr = translate_sql_inner(expr, param_idx, false);
                                        push_rewrite!(ident_start, close + 1, |buf: &mut String| {
                                            buf.push_str("((");
                                            buf.push_str(&translated_expr);
                                            buf.push_str(")::jsonb #>> '{");
                                            for ch in path.chars() {
                                                buf.push(if ch == '.' { ',' } else { ch });
                                            }
                                            buf.push_str("}')");
                                        });
                                        at_statement_start = false;
                                        continue;
                                    }
                                } else if let Some(rest) = lit.strip_prefix("$[") {
                                    if let Some(idx_str) = rest.strip_suffix(']') {
                                        if !idx_str.is_empty() && idx_str.bytes().all(|b| b.is_ascii_digit()) {
                                            let translated_expr = translate_sql_inner(expr, param_idx, false);
                                            push_rewrite!(ident_start, close + 1, |buf: &mut String| {
                                                let _ = write!(buf, "(({translated_expr})::jsonb -> {idx_str})");
                                            });
                                            at_statement_start = false;
                                            continue;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // 7. `json_valid(expr)` and `json_type(expr)`
            if word.eq_ignore_ascii_case("json_valid") {
                let open = skip_ws(bytes, ident_end);
                if let Some(close) = find_matching_paren(sql, open) {
                    let expr = &sql[open + 1..close];
                    if !expr.is_empty() {
                        let translated_expr = translate_sql_inner(expr, param_idx, false);
                        push_rewrite!(ident_start, close + 1, |buf: &mut String| {
                            let _ = write!(
                                buf,
                                "(({translated_expr}) IS NOT NULL AND CAST(({translated_expr}) AS TEXT) IS JSON)"
                            );
                        });
                        at_statement_start = false;
                        continue;
                    }
                }
            }
            if word.eq_ignore_ascii_case("json_type") {
                let open = skip_ws(bytes, ident_end);
                if let Some(close) = find_matching_paren(sql, open) {
                    let expr = &sql[open + 1..close];
                    if !expr.is_empty() {
                        let translated_expr = translate_sql_inner(expr, param_idx, false);
                        push_rewrite!(ident_start, close + 1, |buf: &mut String| {
                            let _ = write!(buf, "jsonb_typeof(({translated_expr})::jsonb)");
                        });
                        at_statement_start = false;
                        continue;
                    }
                }
            }

            // 8. `datetime('now')` and `strftime('%s', 'now')`
            if word.eq_ignore_ascii_case("datetime") {
                let open = skip_ws(bytes, ident_end);
                if let Some(close) = find_matching_paren(sql, open) {
                    let inner = sql[open + 1..close].trim();
                    if inner.eq_ignore_ascii_case("'now'") {
                        push_rewrite!(ident_start, close + 1, |buf: &mut String| {
                            buf.push_str("CURRENT_TIMESTAMP");
                        });
                        at_statement_start = false;
                        continue;
                    }
                }
            }
            if word.eq_ignore_ascii_case("strftime") {
                let open = skip_ws(bytes, ident_end);
                if let Some(close) = find_matching_paren(sql, open) {
                    if let Some((arg1, arg2)) = split_top_level_args(sql, open + 1, close) {
                        if arg1 == "'%s'" && arg2.eq_ignore_ascii_case("'now'") {
                            push_rewrite!(ident_start, close + 1, |buf: &mut String| {
                                buf.push_str("EXTRACT(EPOCH FROM NOW())::BIGINT");
                            });
                            at_statement_start = false;
                            continue;
                        }
                    }
                }
            }

            // 9. `instr(haystack, needle)` -> `strpos(CAST(haystack AS TEXT), CAST(needle AS TEXT))`
            if word.eq_ignore_ascii_case("instr") {
                let open = skip_ws(bytes, ident_end);
                if let Some(close) = find_matching_paren(sql, open) {
                    if let Some((haystack, needle)) = split_top_level_args(sql, open + 1, close) {
                        let translated_haystack = translate_sql_inner(haystack, param_idx, false);
                        let translated_needle = translate_sql_inner(needle, param_idx, false);
                        push_rewrite!(ident_start, close + 1, |buf: &mut String| {
                            let _ = write!(
                                buf,
                                "strpos(CAST({translated_haystack} AS TEXT), CAST({translated_needle} AS TEXT))"
                            );
                        });
                        at_statement_start = false;
                        continue;
                    }
                }
            }

            // 10. `FROM sqlite_master|sqlite_schema WHERE type = 'table' AND name = ?`
            if word.eq_ignore_ascii_case("FROM") {
                if let Some(p1) = skip_ws_required(bytes, ident_end) {
                    let after_tbl = match_keyword_ci(sql, p1, "sqlite_master")
                        .or_else(|| match_keyword_ci(sql, p1, "sqlite_schema"));
                    if let Some(p2) = after_tbl.and_then(|pos| skip_ws_required(bytes, pos)) {
                        if let Some(p3) =
                            match_keyword_ci(sql, p2, "WHERE").and_then(|pos| skip_ws_required(bytes, pos))
                        {
                            if let Some(p4) = match_keyword_ci(sql, p3, "type") {
                                let p5 = skip_ws(bytes, p4);
                                if bytes.get(p5) == Some(&b'=') {
                                    let p6 = skip_ws(bytes, p5 + 1);
                                    if let Some((lit, p7)) = parse_simple_sq_literal(sql, p6) {
                                        if lit.eq_ignore_ascii_case("table") {
                                            if let Some(p8) = skip_ws_required(bytes, p7)
                                                .and_then(|pos| match_keyword_ci(sql, pos, "AND"))
                                                .and_then(|pos| skip_ws_required(bytes, pos))
                                                .and_then(|pos| match_keyword_ci(sql, pos, "name"))
                                            {
                                                let p9 = skip_ws(bytes, p8);
                                                if bytes.get(p9) == Some(&b'=') {
                                                    let p10 = skip_ws(bytes, p9 + 1);
                                                    if bytes.get(p10) == Some(&b'?') {
                                                        *param_idx += 1;
                                                        let p = *param_idx;
                                                        push_rewrite!(ident_start, p10 + 1, |buf: &mut String| {
                                                            let _ = write!(
                                                                    buf,
                                                                    "FROM information_schema.tables WHERE table_schema = current_schema() AND table_name = ${p}"
                                                                );
                                                        });
                                                        at_statement_start = false;
                                                        continue;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // 9. `<col_ident> GLOB ?` or `<col_ident> GLOB '...'` (including dotted `table.col`)
            let mut col_end = ident_end;
            while col_end < len && (is_ident_continue(bytes[col_end]) || bytes[col_end] == b'.') {
                col_end += 1;
            }
            if let Some(ws1) = skip_ws_required(bytes, col_end) {
                if let Some(after_glob) = match_keyword_ci(sql, ws1, "GLOB") {
                    if let Some(ws2) = skip_ws_required(bytes, after_glob) {
                        if bytes.get(ws2) == Some(&b'?') {
                            *param_idx += 1;
                            let p = *param_idx;
                            let col = &sql[ident_start..col_end];
                            push_rewrite!(ident_start, ws2 + 1, |buf: &mut String| {
                                buf.push_str(col);
                                buf.push_str(" ~ ('(?s)^' || replace(replace(replace(regexp_replace($");
                                let _ = write!(buf, "{p}");
                                buf.push_str(
                                    ", '([.^$+(){}|\\\\])', '\\\\\\1', 'g'), '[!', '[^'), '*', '.*'), '?', '.') || '$')",
                                );
                            });
                            at_statement_start = false;
                            continue;
                        } else if bytes.get(ws2) == Some(&b'\'') {
                            if let Some(lit_end) = skip_non_code_span(sql, ws2) {
                                let col = &sql[ident_start..col_end];
                                let pat_lit = &sql[ws2..lit_end];
                                push_rewrite!(ident_start, lit_end, |buf: &mut String| {
                                    buf.push_str(col);
                                    buf.push_str(" ~ ('(?s)^' || replace(replace(replace(regexp_replace(");
                                    buf.push_str(pat_lit);
                                    buf.push_str(
                                        ", '([.^$+(){}|\\\\])', '\\\\\\1', 'g'), '[!', '[^'), '*', '.*'), '?', '.') || '$')",
                                    );
                                });
                                at_statement_start = false;
                                continue;
                            }
                        }
                    }
                }
            }

            i = ident_end;
            at_statement_start = false;
            continue;
        }

        i += 1;
        at_statement_start = false;
    }

    let trailing_suffix: Option<&str> = if let Some(ref suffix) = pending_replace_suffix {
        Some(suffix.as_str())
    } else if append_on_conflict_do_nothing && !saw_on_conflict {
        Some(" ON CONFLICT DO NOTHING")
    } else {
        None
    };

    if let Some(suffix) = trailing_suffix {
        let mut buf = match out {
            Some(mut buf) => {
                buf.push_str(&sql[copied_until..]);
                buf
            }
            None => sql.to_owned(),
        };
        let trimmed_len = buf.trim_end().len();
        buf.truncate(trimmed_len);
        if buf.ends_with(';') && pending_replace_suffix.is_none() {
            buf.pop();
            buf.push_str(suffix);
            buf.push(';');
        } else if buf.ends_with(';') {
            buf.pop();
            buf.push_str(suffix);
        } else {
            buf.push_str(suffix);
        }
        return Cow::Owned(buf);
    }

    match out {
        None => Cow::Borrowed(sql),
        Some(mut buf) => {
            buf.push_str(&sql[copied_until..]);
            Cow::Owned(buf)
        }
    }
}

fn split_conflict_columns<'a>(table: &str, cols: &[&'a str]) -> Option<(Vec<&'a str>, Vec<&'a str>)> {
    if cols.is_empty() {
        return None;
    }
    let pk_names: &[&str] = match table {
        "storage_meta" => &["meta_key"],
        "storage_records" => &["namespace", "record_key"],
        "storage_command_receipts_v2" => &["command_key"],
        "storage_conversations" => &["id"],
        "storage_conversation_turns" => &["conversation_id", "turn_id"],
        "storage_plugin_rows" => &["namespace", "table_name", "row_key"],
        _ => &[cols[0]],
    };
    let pk: Vec<&'a str> = cols.iter().copied().filter(|c| pk_names.contains(c)).collect();
    if pk.is_empty() {
        return Some((vec![cols[0]], cols[1..].to_vec()));
    }
    let non_pk: Vec<&'a str> = cols.iter().copied().filter(|c| !pk.contains(c)).collect();
    Some((pk, non_pk))
}

// ── PgBackend Configuration ─────────────────────────────────────────────────

pub struct PgBackendConfig {
    pub data_dir: PathBuf,
    pub dsn: String,
    pub allow_schema_migration: bool,
    pub read_pool_size: usize,
    pub write_pool_size: usize,
    pub rpc_capacity: i64,
    pub transaction_timeout_s: f64,
    pub turn_projection_cache_mib: i64,
    pub max_lifetime_s: f64,
    pub idle_lifetime_s: f64,
}

fn read_dsn_file(path: &Path, label: &str) -> Result<String, String> {
    if !path.is_absolute() || !path.is_file() {
        return Err(format!("{label} must be an absolute readable file"));
    }
    let meta = std::fs::metadata(path).map_err(|_| format!("{label} is not readable"))?;
    if meta.len() == 0 || meta.len() > MAX_DSN_FILE_BYTES {
        return Err(format!("{label} has invalid size"));
    }
    let content = std::fs::read_to_string(path).map_err(|_| format!("{label} is not readable"))?;
    let dsn = content.trim().to_owned();
    if dsn.is_empty() || dsn.contains('\0') {
        return Err(format!("{label} contains an invalid DSN"));
    }
    Ok(dsn)
}

fn env_bounded_int(name: &str, default: i64, min: i64, max: i64) -> Result<i64, String> {
    let val = match std::env::var(name).ok().filter(|v| !v.trim().is_empty()) {
        Some(raw) => raw.trim().parse::<i64>().map_err(|_| format!("invalid {name}"))?,
        None => default,
    };
    if !(min..=max).contains(&val) {
        return Err(format!("{name} must be between {min} and {max}"));
    }
    Ok(val)
}

fn env_bounded_float(name: &str, default: f64, min: f64, max: f64) -> Result<f64, String> {
    let val = match std::env::var(name).ok().filter(|v| !v.trim().is_empty()) {
        Some(raw) => raw.trim().parse::<f64>().map_err(|_| format!("invalid {name}"))?,
        None => default,
    };
    if !(min..=max).contains(&val) {
        return Err(format!("{name} must be between {min} and {max}"));
    }
    Ok(val)
}

impl PgBackendConfig {
    pub fn from_environment(
        data_dir: PathBuf,
        cli_dsn: Option<String>,
        cli_dsn_file: Option<PathBuf>,
        cli_allow_schema_migration: bool,
    ) -> Result<Self, String> {
        let allow_override = std::env::var("TOFU_STORAGE_ALLOW_PROJECT_OVERRIDE").as_deref() == Ok("1");
        let test_backend = std::env::var("TOFU_STORAGE_TEST_BACKEND").unwrap_or_default().trim().to_lowercase();

        let dsn = if let Some(explicit) = cli_dsn.filter(|v| !v.trim().is_empty()) {
            explicit.trim().to_owned()
        } else if let Some(file) = cli_dsn_file {
            read_dsn_file(&file, "--dsn-file")?
        } else {
            let prod_file = std::env::var("TOFU_POSTGRES_DSN_FILE").unwrap_or_default().trim().to_owned();
            if !prod_file.is_empty() {
                read_dsn_file(Path::new(&prod_file), "TOFU_POSTGRES_DSN_FILE")?
            } else {
                let test_file =
                    std::env::var("TOFU_STORAGE_TEST_POSTGRES_DSN_FILE").unwrap_or_default().trim().to_owned();
                if allow_override && !test_file.is_empty() {
                    read_dsn_file(Path::new(&test_file), "TOFU_STORAGE_TEST_POSTGRES_DSN_FILE")?
                } else {
                    return Err(
                        "PostgreSQL backend requires --dsn, --dsn-file, TOFU_POSTGRES_DSN_FILE, or TOFU_STORAGE_TEST_POSTGRES_DSN_FILE".into(),
                    );
                }
            }
        };

        let _ = PgConfig::parse_dsn(&dsn).map_err(|e| e.message().to_owned())?;

        Ok(Self {
            data_dir,
            dsn,
            allow_schema_migration: cli_allow_schema_migration || !test_backend.is_empty(),
            read_pool_size: env_bounded_int("TOFU_STORAGE_PG_READ_POOL", 32, 1, 256)? as usize,
            write_pool_size: env_bounded_int("TOFU_STORAGE_PG_WRITE_POOL", 16, 1, 128)? as usize,
            rpc_capacity: env_bounded_int("TOFU_STORAGE_RPC_CAPACITY", 64, 2, 256)?,
            transaction_timeout_s: env_bounded_float("TOFU_STORAGE_TRANSACTION_TIMEOUT_S", 5.0, 1.0, 120.0)?,
            turn_projection_cache_mib: env_bounded_int("TOFU_STORAGE_TURN_PROJECTION_CACHE_MIB", 16, 8, 1024)?,
            max_lifetime_s: 900.0,
            idle_lifetime_s: 60.0,
        })
    }
}

// ── PgBackend ───────────────────────────────────────────────────────────────

struct PgMetrics {
    queries: u64,
    commands: u64,
    retries: u64,
    failures: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TxPhase {
    Begin,
    Execute,
    Commit,
    Rollback,
}

/// Wait window per `wait_notification` socket read on the dedicated `LISTEN`
/// connection; acts only as a liveness check while the thread sleeps in the
/// kernel waiting for server push frames.
const PG_NOTIFY_KEEPALIVE_WAIT: Duration = Duration::from_secs(30);
/// Brief pause between reconnect attempts after a dropped `LISTEN` connection,
/// immediately interruptible by `PgBackend::close()`.
const PG_NOTIFY_RECONNECT_WAIT: Duration = Duration::from_millis(200);

struct PgNotifyMetrics {
    connected: AtomicBool,
    received: AtomicU64,
    published: AtomicU64,
    reconnects: AtomicU64,
    errors: AtomicU64,
}

impl Default for PgNotifyMetrics {
    fn default() -> Self {
        Self {
            connected: AtomicBool::new(false),
            received: AtomicU64::new(0),
            published: AtomicU64::new(0),
            reconnects: AtomicU64::new(0),
            errors: AtomicU64::new(0),
        }
    }
}

struct PgNotifyListener {
    stop: Arc<(Mutex<bool>, Condvar)>,
    interrupt: Arc<Mutex<Option<PgInterruptHandle>>>,
    metrics: Arc<PgNotifyMetrics>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl PgNotifyListener {
    fn start(config: PgConfig, origin: String, worker_control: Arc<WorkerControl>) -> Self {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let interrupt = Arc::new(Mutex::new(None));
        let metrics = Arc::new(PgNotifyMetrics::default());

        let t_stop = Arc::clone(&stop);
        let t_interrupt = Arc::clone(&interrupt);
        let t_metrics = Arc::clone(&metrics);
        let listener_cfg = config.with_application_name("tofu-storage-notify");

        let handle = thread::Builder::new()
            .name("tofu-pg-notify".into())
            .spawn(move || {
                let mut had_connection = false;
                loop {
                    if *lock_unpoisoned(&t_stop.0) {
                        break;
                    }
                    let mut conn = match PgConnection::connect(&listener_cfg) {
                        Ok(conn) => conn,
                        Err(_) => {
                            t_metrics.connected.store(false, Ordering::Release);
                            t_metrics.errors.fetch_add(1, Ordering::Relaxed);
                            if wait_stop_or_timeout(&t_stop, PG_NOTIFY_RECONNECT_WAIT) {
                                break;
                            }
                            continue;
                        }
                    };
                    let _ = conn.enable_tcp_keepalive();
                    if let Ok(handle) = conn.interrupt_handle() {
                        let mut slot = lock_unpoisoned(&t_interrupt);
                        if *lock_unpoisoned(&t_stop.0) {
                            drop(slot);
                            conn.terminate();
                            break;
                        }
                        *slot = Some(handle);
                    }
                    if conn.listen(PG_NOTIFY_CHANNEL).is_err() {
                        *lock_unpoisoned(&t_interrupt) = None;
                        t_metrics.connected.store(false, Ordering::Release);
                        t_metrics.errors.fetch_add(1, Ordering::Relaxed);
                        conn.terminate();
                        if wait_stop_or_timeout(&t_stop, PG_NOTIFY_RECONNECT_WAIT) {
                            break;
                        }
                        continue;
                    }
                    if had_connection {
                        t_metrics.reconnects.fetch_add(1, Ordering::Relaxed);
                    }
                    had_connection = true;
                    t_metrics.connected.store(true, Ordering::Release);

                    loop {
                        if *lock_unpoisoned(&t_stop.0) {
                            break;
                        }
                        match conn.wait_notification(PG_NOTIFY_KEEPALIVE_WAIT) {
                            Ok(Some(notif)) => {
                                if notif.channel == PG_NOTIFY_CHANNEL {
                                    if let Some(wake) = decode_pg_wake_payload(&notif.payload) {
                                        if worker_control.apply_remote_wake(&wake, &origin) {
                                            t_metrics.received.fetch_add(1, Ordering::Relaxed);
                                        }
                                    }
                                }
                            }
                            Ok(None) => {
                                if *lock_unpoisoned(&t_stop.0) {
                                    break;
                                }
                                // Probe half-open sockets after an idle keepalive window
                                // so dead/firewalled TCP sessions reconnect immediately.
                                let _ = conn.set_io_timeout(Some(Duration::from_secs(5)));
                                if conn.simple_query("SELECT 1").is_err() {
                                    if !*lock_unpoisoned(&t_stop.0) {
                                        t_metrics.errors.fetch_add(1, Ordering::Relaxed);
                                    }
                                    break;
                                }
                            }
                            Err(_) => {
                                if !*lock_unpoisoned(&t_stop.0) {
                                    t_metrics.errors.fetch_add(1, Ordering::Relaxed);
                                }
                                break;
                            }
                        }
                    }

                    t_metrics.connected.store(false, Ordering::Release);
                    *lock_unpoisoned(&t_interrupt) = None;
                    conn.terminate();
                    if wait_stop_or_timeout(&t_stop, PG_NOTIFY_RECONNECT_WAIT) {
                        break;
                    }
                }
            })
            .ok();

        Self { stop, interrupt, metrics, thread: Mutex::new(handle) }
    }

    fn stop_and_join(&self) {
        {
            let mut stopped = lock_unpoisoned(&self.stop.0);
            *stopped = true;
            self.stop.1.notify_all();
        }
        if let Some(handle) = lock_unpoisoned(&self.interrupt).take() {
            handle.interrupt();
        }
        if let Some(thread) = lock_unpoisoned(&self.thread).take() {
            let _ = thread.join();
        }
    }

    fn is_connected(&self) -> bool {
        self.metrics.connected.load(Ordering::Acquire)
    }

    fn record_published(&self, count: u64) {
        if count > 0 {
            self.metrics.published.fetch_add(count, Ordering::Relaxed);
        }
    }

    fn snapshot(&self) -> Value {
        json!({
            "channel": PG_NOTIFY_CHANNEL,
            "connected": self.is_connected(),
            "received": self.metrics.received.load(Ordering::Relaxed),
            "published": self.metrics.published.load(Ordering::Relaxed),
            "reconnects": self.metrics.reconnects.load(Ordering::Relaxed),
            "errors": self.metrics.errors.load(Ordering::Relaxed),
        })
    }
}

fn wait_stop_or_timeout(stop: &(Mutex<bool>, Condvar), duration: Duration) -> bool {
    let guard = lock_unpoisoned(&stop.0);
    if *guard {
        return true;
    }
    let (guard, _) = wait_timeout_unpoisoned(&stop.1, guard, duration);
    *guard
}

pub struct PgBackend {
    pub config: PgBackendConfig,
    read_pool: PgPool,
    write_pool: PgPool,
    pub event_read_epoch: String,
    pub worker_control: Arc<WorkerControl>,
    pub lease_clock: Option<WorkerLeaseClock>,
    notify_listener: PgNotifyListener,
    preflight: Value,
    metrics: Mutex<PgMetrics>,
    turn_projection_cache: TurnProjectionCache,
    closed: Mutex<bool>,
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn run_operation<T>(operation: impl FnOnce() -> OpResult<T>) -> OpResult<T> {
    match catch_unwind(AssertUnwindSafe(operation)) {
        Ok(result) => result,
        Err(_) => Err(Failure::Internal("operation panicked".into())),
    }
}

impl PgBackend {
    /// Start the PostgreSQL backend: durability preflight, schema validation/migration,
    /// and isolated read/write demand pools (`adapters/postgres::PostgresBackend.start`).
    pub fn start(config: PgBackendConfig) -> Result<Self, StorageError> {
        std::fs::create_dir_all(&config.data_dir)
            .map_err(|_| StorageError::retryable("database_unavailable", "PostgreSQL data dir is unavailable", 100))?;
        let fs_preflight = mount::filesystem_preflight(&config.data_dir)?;
        if config.dsn.trim().is_empty() {
            return Err(StorageError::new("database_unavailable", "External PostgreSQL DSN is missing"));
        }

        let base_pg = PgConfig::parse_dsn(&config.dsn).map_err(|e| e.to_storage_error())?;
        let probe_cfg = base_pg
            .clone()
            .with_application_name("tofu-storage-sidecar-startup")
            .with_connect_timeout(Duration::from_secs(5));
        let mut probe = PgConnection::connect(&probe_cfg).map_err(|e| e.to_storage_error())?;

        let settings = (|| -> Result<Value, StorageError> {
            probe.begin().map_err(|e| e.to_storage_error())?;
            let row = probe
                .query_one(
                    "SELECT current_setting('fsync') AS fsync, \
                     current_setting('synchronous_commit') AS synchronous_commit, \
                     current_setting('full_page_writes') AS full_page_writes, \
                     current_setting('data_checksums') AS data_checksums, \
                     current_setting('max_connections')::int AS max_connections, \
                     pg_is_in_recovery() AS in_recovery",
                    &[],
                )
                .map_err(|e| e.to_storage_error())?
                .ok_or_else(|| StorageError::new("database_unavailable", "PostgreSQL durability preflight failed"))?;

            let fsync = row.text("fsync");
            let sync_commit = row.text("synchronous_commit");
            let full_page = row.text("full_page_writes");
            let data_checksums = row.text("data_checksums");
            let max_connections = row.opt_int("max_connections").unwrap_or(0);
            let in_recovery = row.get("in_recovery").truthy();

            if fsync != "on"
                || !matches!(sync_commit.as_str(), "on" | "remote_apply")
                || full_page != "on"
                || in_recovery
            {
                return Err(StorageError::new("database_unavailable", "PostgreSQL durability preflight failed"));
            }

            {
                let startup_session = Session::new_postgres(&mut probe, "", None, config.allow_schema_migration);
                if config.allow_schema_migration {
                    schema::initialize_schema(&startup_session).map_err(|f| map_failure(f, false))?;
                    for statement in schema::deferred_index_statements_postgres() {
                        startup_session.execute(&statement, &[]).map_err(|f| map_failure(f, false))?;
                    }
                    for index_name in schema::OBSOLETE_DEFERRED_INDEX_NAMES {
                        startup_session
                            .execute(&format!("DROP INDEX IF EXISTS {index_name}"), &[])
                            .map_err(|f| map_failure(f, false))?;
                    }
                } else {
                    schema::validate_schema_version(&startup_session)?;
                }
            }
            if config.allow_schema_migration {
                probe.commit().map_err(|e| e.to_storage_error())?;
            } else {
                probe.rollback().map_err(|e| e.to_storage_error())?;
            }

            Ok(json!({
                "fsync": fsync,
                "synchronous_commit": sync_commit,
                "full_page_writes": full_page,
                "data_checksums": data_checksums,
                "max_connections": max_connections,
            }))
        })();

        let settings = match settings {
            Ok(val) => {
                probe.terminate();
                val
            }
            Err(err) => {
                let _ = probe.rollback();
                probe.terminate();
                return Err(err);
            }
        };

        let max_life = Duration::from_secs_f64(config.max_lifetime_s);
        let idle_life = Duration::from_secs_f64(config.idle_lifetime_s);
        let read_pool = PgPool::new(
            base_pg.clone().with_application_name("tofu-storage-read"),
            config.read_pool_size,
            max_life,
            idle_life,
        );
        let write_pool = PgPool::new(
            base_pg.clone().with_application_name("tofu-storage-write"),
            config.write_pool_size,
            max_life,
            idle_life,
        );

        let mut preflight = fs_preflight;
        if let Some(obj) = preflight.as_object_mut() {
            obj.insert(
                "durability".into(),
                json!({
                    "fsync": settings["fsync"],
                    "synchronous_commit": settings["synchronous_commit"],
                    "full_page_writes": settings["full_page_writes"],
                    "data_checksums": settings["data_checksums"],
                }),
            );
            obj.insert("read_pool_capacity".into(), json!(0));
            obj.insert("write_pool_capacity".into(), json!(0));
            obj.insert("read_idle_reuse_hint".into(), json!(config.read_pool_size));
            obj.insert("write_idle_reuse_hint".into(), json!(config.write_pool_size));
            obj.insert("server_max_connections".into(), settings["max_connections"].clone());
            obj.insert(
                "schema_migration_authority".into(),
                json!(if config.allow_schema_migration { "test-only" } else { "external-job" }),
            );
        }

        let turn_projection_cache = TurnProjectionCache::new(config.turn_projection_cache_mib * 1024 * 1024);
        let event_read_epoch = uuid::Uuid::new_v4().simple().to_string();
        let worker_control = Arc::new(WorkerControl::default());
        let notify_listener = PgNotifyListener::start(base_pg, event_read_epoch.clone(), Arc::clone(&worker_control));

        Ok(Self {
            config,
            read_pool,
            write_pool,
            event_read_epoch,
            worker_control,
            lease_clock: None,
            notify_listener,
            preflight,
            metrics: Mutex::new(PgMetrics { queries: 0, commands: 0, retries: 0, failures: 0 }),
            turn_projection_cache,
            closed: Mutex::new(false),
        })
    }

    /// True once the dedicated PostgreSQL `LISTEN` connection has subscribed to
    /// [`PG_NOTIFY_CHANNEL`] and is ready to deliver cross-replica wakeups.
    pub fn notify_listener_connected(&self) -> bool {
        self.notify_listener.is_connected()
    }

    #[allow(clippy::too_many_arguments)]
    fn transaction<T>(
        &self,
        pool: &PgPool,
        operation: &dyn Fn(&Session<'_>) -> OpResult<T>,
        deadline: Instant,
        readonly: bool,
        retries: usize,
        consistent_snapshot: bool,
        transaction_timeout_s: Option<f64>,
        replay_safe: bool,
    ) -> Result<T, StorageError> {
        if let Some(override_s) = transaction_timeout_s {
            if !(0.05..=300.0).contains(&override_s) {
                return Err(StorageError::protocol("Invalid storage transaction timeout override"));
            }
        }
        let mut attempt = 0usize;
        loop {
            let mut lease = pool.acquire(deadline)?;
            let mut phase = TxPhase::Begin;
            let now = Instant::now();
            let budget_s = transaction_timeout_s.unwrap_or(self.config.transaction_timeout_s);
            let remaining_s = deadline.saturating_duration_since(now).as_secs_f64().min(budget_s);
            let remaining_ms = ((remaining_s * 1000.0) as i64).max(1);
            let lock_ms = remaining_ms.min(2000);

            let outcome: OpResult<(T, Option<crate::session::WorkerHints>, u64)> = (|| {
                let conn = lease.connection_mut();
                let _ = conn.set_io_timeout(Some(Duration::from_millis((remaining_ms as u64).saturating_add(2000))));
                // Collapse BEGIN + transaction mode + 3 timeout settings into one
                // compound simple-query round trip (1 RTT instead of 4-5 RTTs).
                let begin_clause = if readonly {
                    if consistent_snapshot {
                        "BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY"
                    } else {
                        "BEGIN READ ONLY"
                    }
                } else {
                    "BEGIN"
                };
                let setup_sql = format!(
                    "{begin_clause}; SET LOCAL statement_timeout = '{remaining_ms}ms'; SET LOCAL lock_timeout = '{lock_ms}ms'; SET LOCAL idle_in_transaction_session_timeout = '{remaining_ms}ms'"
                );
                conn.simple_query(&setup_sql)?;

                phase = TxPhase::Execute;
                let (value, hints) = {
                    let session =
                        Session::new_postgres(conn, &self.event_read_epoch, self.lease_clock.as_ref(), !readonly)
                            .with_turn_projection_cache(&self.turn_projection_cache);
                    let value = run_operation(|| operation(&session))?;
                    (value, session.worker_hints.into_inner())
                };

                if readonly {
                    phase = TxPhase::Rollback;
                    conn.rollback()?;
                    Ok((value, None, 0u64))
                } else {
                    let wake_payloads = encode_pg_wake_payloads(
                        &self.event_read_epoch,
                        hints.queue_changed,
                        &hints.cancelled_tasks,
                        &hints.conversation_changes,
                        &hints.swarm_result_changes,
                    );
                    let published = wake_payloads.len() as u64;
                    for wake_payload in &wake_payloads {
                        conn.notify(PG_NOTIFY_CHANNEL, wake_payload)?;
                    }
                    phase = TxPhase::Commit;
                    conn.commit()?;
                    Ok((value, Some(hints), published))
                }
            })();

            match outcome {
                Ok((value, hints, published)) => {
                    pool.release(lease);
                    self.notify_listener.record_published(published);
                    if let Some(hints) = hints {
                        self.worker_control.publish(
                            hints.queue_changed,
                            &hints.cancelled_tasks,
                            &hints.conversation_changes,
                        );
                        self.worker_control.publish_swarm_results(hints.swarm_result_changes);
                    }
                    return Ok(value);
                }
                Err(failure) => {
                    if matches!(&failure, Failure::Postgres(e) if e.is_connection_broken())
                        || lease.connection_mut().rollback().is_err()
                    {
                        lease.mark_broken();
                    }
                    pool.release(lease);

                    let mapped = map_failure(failure, Instant::now() >= deadline);
                    let can_retry = mapped.retryable
                        && attempt < retries
                        && (phase != TxPhase::Commit || replay_safe)
                        && Instant::now() + Duration::from_millis(20) < deadline;
                    if can_retry {
                        attempt += 1;
                        lock_unpoisoned(&self.metrics).retries += 1;
                        std::thread::sleep(Duration::from_millis(10 * (1u64 << attempt)));
                        continue;
                    }
                    lock_unpoisoned(&self.metrics).failures += 1;
                    return Err(mapped);
                }
            }
        }
    }

    pub fn query<T>(
        &self,
        operation_name: &str,
        operation: impl Fn(&Session<'_>) -> OpResult<T>,
        deadline: Instant,
    ) -> Result<T, StorageError> {
        let result = self.transaction(
            &self.read_pool,
            &operation,
            deadline,
            true,
            1,
            matches!(
                operation_name,
                "turn.context.read" | tofu_contracts::headless_client_sqlite::REPLAY_PAGE_OPERATION
            ),
            None,
            true,
        )?;
        lock_unpoisoned(&self.metrics).queries += 1;
        Ok(result)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn command(
        &self,
        operation_name: &str,
        payload_digest: &str,
        command_id: Option<&str>,
        operation: &dyn Fn(&Session<'_>) -> OpResult<Value>,
        deadline: Instant,
        receipt_required: bool,
        transaction_timeout_s: Option<f64>,
    ) -> Result<Value, StorageError> {
        crate::receipt::require_command_id(operation_name, command_id, receipt_required)?;
        let identity = if receipt_required {
            Some(receipt::command_receipt_identity_v2(command_id.unwrap_or_default(), operation_name, payload_digest)?)
        } else {
            None
        };
        if *lock_unpoisoned(&self.closed) {
            return Err(StorageError::retryable("database_unavailable", "PostgreSQL write pool is not ready", 100));
        }

        let transactional = |session: &Session<'_>| -> OpResult<Value> {
            if let Some((command_key, request_digest)) = &identity {
                session.fetch_one(
                    "SELECT pg_advisory_xact_lock(hashtext(?)) AS locked",
                    &params![command_id.unwrap_or_default()],
                )?;
                let rows = session.fetch_all(
                    receipt::COMMAND_RECEIPT_LOOKUP_SQL,
                    &params![
                        operation_name,
                        payload_digest,
                        command_id.unwrap_or_default(),
                        operation_name,
                        request_digest.clone(),
                        command_key.clone()
                    ],
                )?;
                if let Some(replay) = receipt::decode_command_receipt_lookup(&rows)? {
                    return Ok(replay);
                }
            }
            let response = operation(session)?;
            if let Some((command_key, request_digest)) = &identity {
                if receipt::receipt_cacheable(&response) {
                    session.execute(
                        "INSERT INTO storage_command_receipts_v2(command_key, operation, request_digest, \
                         response_json, committed_at_ms) VALUES (?, ?, ?, ?, ?)",
                        &params![
                            command_key.clone(),
                            operation_name,
                            request_digest.clone(),
                            SqlValue::Blob(receipt::encode_receipt_response(operation_name, &response)),
                            now_ms()
                        ],
                    )?;
                }
            }
            Ok(response)
        };

        let result = self.transaction(
            &self.write_pool,
            &transactional,
            deadline,
            false,
            3,
            false,
            transaction_timeout_s,
            receipt_required,
        )?;
        lock_unpoisoned(&self.metrics).commands += 1;
        Ok(result)
    }

    pub fn health(&self, deadline: Instant) -> Value {
        let deadline = deadline.min(Instant::now() + Duration::from_secs_f64(self.config.transaction_timeout_s));
        let closed = *lock_unpoisoned(&self.closed);
        let ready = if closed {
            false
        } else if let Ok(mut lease) = self.read_pool.acquire(deadline) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let connection = lease.connection_mut();
            let ready = !remaining.is_zero()
                && connection.set_io_timeout(Some(remaining)).is_ok()
                && connection.query_one("SELECT 1 AS ready", &[]).is_ok_and(|row| row.is_some())
                && Instant::now() < deadline;
            if !ready {
                lease.mark_broken();
            }
            self.read_pool.release(lease);
            ready
        } else {
            false
        };
        json!({
            "ready": ready,
            "backend": "postgres",
            "protocol": "storage.v1",
            "preflight": self.preflight,
            "authority_implementation": "rust",
        })
    }

    pub(crate) fn startup_preflight(&self) -> &Value {
        &self.preflight
    }

    pub fn diagnostic_locator(&self) -> Value {
        // Credential-free locator: never publish DSN/credentials into the lease file.
        json!({
            "format": "tofu.storage-locator/v1",
            "backend": "postgres",
        })
    }

    pub fn metrics(&self) -> Value {
        let m = lock_unpoisoned(&self.metrics);
        let rp = self.read_pool.metrics();
        let wp = self.write_pool.metrics();
        let rp_rot = rp["connections_num"].as_i64().unwrap_or(0) - rp["pool_size"].as_i64().unwrap_or(0);
        let wp_rot = wp["connections_num"].as_i64().unwrap_or(0) - wp["pool_size"].as_i64().unwrap_or(0);
        json!({
            "backend": "postgres",
            "queries": m.queries,
            "commands": m.commands,
            "retries": m.retries,
            "failures": m.failures,
            "read_pool_available": rp["pool_available"],
            "write_pool_available": wp["pool_available"],
            "read_pool_rotations": rp_rot.max(0),
            "write_pool_rotations": wp_rot.max(0),
            "read_pool": rp,
            "write_pool": wp,
            "notify_listener": self.notify_listener.snapshot(),
            "turn_projection_cache": self.turn_projection_cache.stats(),
        })
    }

    pub fn integrity_check(&self, deadline: Instant) -> Result<Value, StorageError> {
        self.query(
            "system.integrity_check",
            |session| Ok(postgres_integrity_report(session.fetch_one(POSTGRES_INTEGRITY_QUERY, &[])?)?),
            deadline,
        )
    }

    pub fn backup(&self, _deadline: Instant) -> Result<Value, StorageError> {
        Err(StorageError::protocol("External PostgreSQL backups are platform-managed"))
    }

    pub fn baseline(&self, deadline: Instant) -> Result<Value, StorageError> {
        self.query(
            "system.baseline",
            |session| {
                let rows = session.fetch_all(
                    "SELECT tablename AS name FROM pg_tables WHERE schemaname = 'public' ORDER BY tablename",
                    &[],
                )?;
                let mut tables = Vec::with_capacity(rows.len());
                for row in rows {
                    if Instant::now() >= deadline {
                        return Err(StorageError::retryable(
                            "database_timeout",
                            "Storage baseline deadline expired",
                            100,
                        )
                        .into());
                    }
                    let name = row.text("name");
                    let ident = name.replace('"', "\"\"");
                    let count_row = session.fetch_one(&format!("SELECT COUNT(*) AS count FROM \"{ident}\""), &[])?;
                    let count = count_row.and_then(|r| r.opt_int("count")).unwrap_or(0);
                    tables.push(json!({"name": name, "rows": count}));
                }
                let index_rows = session.fetch_all(
                    "SELECT indexname AS name FROM pg_indexes WHERE schemaname = 'public' ORDER BY indexname",
                    &[],
                )?;
                let indexes: Vec<String> = index_rows.into_iter().map(|r| r.text("name")).collect();
                let version = session
                    .fetch_one("SELECT meta_value FROM storage_meta WHERE meta_key = ?", &params!["schema_version"])?
                    .and_then(|r| r.get("meta_value").as_int());
                Ok(json!({
                    "backend": "postgres",
                    "schema_version": version,
                    "tables": tables,
                    "indexes": indexes,
                }))
            },
            deadline,
        )
    }

    pub fn close(&self) {
        *lock_unpoisoned(&self.closed) = true;
        self.notify_listener.stop_and_join();
        self.read_pool.begin_close();
        self.write_pool.begin_close();
        self.read_pool.close();
        self.write_pool.close();
        self.worker_control.close();
        self.turn_projection_cache.clear();
    }
}

impl Drop for PgBackend {
    fn drop(&mut self) {
        self.close();
    }
}

// ── One-shot External PostgreSQL Migration & Cutover Quiescence ─────────────

fn postgres_integrity_report(row: Option<Row>) -> Result<Value, StorageError> {
    let row =
        row.ok_or_else(|| StorageError::new("database_unavailable", "PostgreSQL integrity check returned no rows"))?;
    Ok(json!({"ok": row.get("ok").truthy(), "checksums": row.text("checksums")}))
}

/// Report the existing primary and checksums witness from a configured external store.
pub fn inspect_external_postgres_integrity(dsn: &str) -> Result<Value, StorageError> {
    let cfg = PgConfig::parse_dsn(dsn)
        .map_err(|error| error.to_storage_error())?
        .with_application_name("tofu-storage-integrity-check")
        .with_connect_timeout(Duration::from_secs(10));
    let mut connection = PgConnection::connect(&cfg).map_err(|error| error.to_storage_error())?;
    let outcome = connection
        .query_one(POSTGRES_INTEGRITY_QUERY, &[])
        .map_err(|error| error.to_storage_error())
        .and_then(postgres_integrity_report);
    connection.terminate();

    let mut report = outcome?;
    if report["ok"] != true {
        return Err(StorageError::new("database_unavailable", "PostgreSQL is in recovery"));
    }
    report["backend"] = json!("postgres");
    Ok(report)
}

/// `packages/tofu-sql-authority/src`.
pub fn migrate_external_postgres(dsn: &str) -> Result<i64, StorageError> {
    let cfg = PgConfig::parse_dsn(dsn)
        .map_err(|e| e.to_storage_error())?
        .with_application_name("tofu-storage-migrate")
        .with_connect_timeout(Duration::from_secs(10));
    let mut conn = PgConnection::connect(&cfg).map_err(|e| e.to_storage_error())?;

    let migrate_result = (|| -> Result<i64, StorageError> {
        conn.begin().map_err(|e| e.to_storage_error())?;
        {
            let session = Session::new_postgres(&mut conn, "", None, true);
            session.lock_key("tofu.storage", "schema-migration").map_err(|f| map_failure(f, false))?;
            schema::initialize_schema(&session).map_err(|f| map_failure(f, false))?;
            for statement in schema::deferred_index_statements_postgres() {
                session.execute(&statement, &[]).map_err(|f| map_failure(f, false))?;
            }
            for index_name in schema::OBSOLETE_DEFERRED_INDEX_NAMES {
                session
                    .execute(&format!("DROP INDEX IF EXISTS {index_name}"), &[])
                    .map_err(|f| map_failure(f, false))?;
            }
        }
        conn.commit().map_err(|e| e.to_storage_error())?;

        conn.begin().map_err(|e| e.to_storage_error())?;
        let version = {
            let session = Session::new_postgres(&mut conn, "", None, false);
            schema::validate_schema_version(&session)?
        };
        conn.rollback().map_err(|e| e.to_storage_error())?;
        Ok(version)
    })();

    if migrate_result.is_err() {
        let _ = conn.rollback();
    }
    conn.terminate();
    migrate_result
}

/// `packages/tofu-xtask/src` over pure-Rust PG wire v3.
pub fn pg_quiescence(dsn: &str) -> Result<Value, StorageError> {
    let cfg = PgConfig::parse_dsn(dsn)
        .map_err(|e| e.to_storage_error())?
        .with_application_name("tofu-sqlite-cutover-check")
        .with_connect_timeout(Duration::from_secs(10));
    let mut conn = PgConnection::connect(&cfg).map_err(|e| e.to_storage_error())?;
    let result = (|| -> Result<Value, StorageError> {
        let ro_out = conn.simple_query("SHOW default_transaction_read_only").map_err(|e| e.to_storage_error())?;
        let ro_text = ro_out
            .first()
            .and_then(|q| q.rows.first())
            .map(|r| r.first().text_or_empty().trim().to_ascii_lowercase())
            .unwrap_or_default();
        let read_only = ro_text == "on";

        let peers_rows = conn
            .query_rows(
                "SELECT pid, application_name, state \
                 FROM pg_stat_activity \
                 WHERE datname=current_database() \
                   AND pid <> pg_backend_pid() \
                   AND backend_type='client backend' \
                 ORDER BY pid",
                &[],
            )
            .map_err(|e| e.to_storage_error())?;
        let peer_sample: Vec<Value> = peers_rows
            .iter()
            .take(10)
            .map(|r| json!([r.opt_int("pid").unwrap_or(0), r.text("application_name"), r.text("state"),]))
            .collect();
        Ok(json!({
            "default_transaction_read_only": read_only,
            "other_client_sessions": peers_rows.len(),
            "peer_sample": peer_sample,
        }))
    })();
    conn.terminate();
    result
}

#[cfg(test)]
mod utf8_boundary_tests {
    use super::*;

    #[test]
    fn keyword_and_cast_as_blob_scanners_handle_multibyte_utf8_without_panicking() {
        // Multi-byte CJK/emoji bytes crossing keyword length and trailing offsets must never panic.
        assert_eq!(match_keyword_ci("你好CAST世界", 1, "CAST"), None);
        assert_eq!(parse_cast_as_blob("CAST(你好 AS 世界)", 0), None);
        assert_eq!(parse_cast_as_blob("CAST(🦀 AS 🦀)", 0), None);
        assert_eq!(parse_cast_as_blob("CAST(你好 AS BLOB)", 0), Some(("你好", 20)));
    }
}
