//! Native Rust handlers for Translate & Agent Façade endpoints
//! (mirrors `packages/tofu-front-rs/host/src/routes`, `packages/tofu-front-rs/host/src/routes`, and
//! `packages/tofu-front-rs/host/src/routes`):
//! - `GET` / `HEAD` `/api/v4/translate/poll/{task_id}`
//! - `POST` `/api/v4/translate/poll-batch`
//! - `POST` `/api/v4/translate/abort/{task_id}`
//! - `POST` `/api/v4/translate`
//! - `POST` `/api/v4/translate/start`
//! - `POST` `/api/v4/translate/mt-test`
//! - `GET` / `HEAD` `/api/v4/agents/translate/poll/{task_id}`
//! - `POST` `/api/v4/agents/translate/poll/batch`
//! - `POST` `/api/v4/agents/translate`
//! - `POST` `/api/v4/agents/browser/fetch`
//! - `POST` `/api/v4/agents/image-gen`
//! - `POST` `/api/v4/agents/search`
//! - `POST` `/api/v4/agents/search/async`
//! - `POST` `/api/v4/agents/paper/report`
//! - `POST` `/api/v4/agents/paper/translate`

use crate::auth::AuthContext;
use crate::push::hub::PushHub;
use crate::routes::database_panel::{
    read_regular_nofollow_bounded, read_regular_nofollow_to_string_bounded, BoundedReadError,
};
use crate::routes::execution::{HeadlessTextRequest, HeadlessTextTarget, TaskExecutionPort};
use crate::routes::http_client::{
    request_bytes, validate_public_fetch_url_async, ResolvedProviderTarget,
};
use crate::routes::llm_live::generate_image_for_owner;
use crate::routes::llm_live::task_journal::TaskJournal;
use crate::routes::paper_pipeline::{start_paper_report_task, start_paper_translate_task};
use crate::routes::{
    is_strict_int, json_bytes_response, now_millis, now_seconds, parse_json_body,
    percent_decode_segment, percent_encode_component, random_hex, require_owner_id, sha256_hex,
    sorted_json_sha256_hex, tenant_id_str, v4_bad_request, v4_forbidden, v4_internal_error,
    v4_json_response, v4_not_found, v4_problem_with_code, v4_status_problem, v4_storage_problem,
    v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use tofu_search_native::formatting::SearchDiagnostics;
use tofu_search_native::fusion::SearchCandidate;
use tofu_search_native::host_search::{saved_fetch_skip_domains, strict_saved_skip_domains};
use tofu_search_native::http_fetch::{RuntimeConfig, SearchRequest, SearchRuntime};
use tofu_search_native::json_lite;
use tofu_storage_client::contract::TRANSLATE_TASK_NAMESPACE;

const SYNC_TRANSLATE_MAX_CHARS: usize = 8000;
const TRANSLATE_CHUNK_MAX_CHARS: usize = 6000;
const MAX_BROWSER_FETCH_BYTES: usize = 4 * 1024 * 1024;
const MAX_BROWSER_FETCH_CHARS: usize = 100_000;
const NIUTRANS_V1_DEFAULT_URL: &str = "https://api.niutrans.com/NiuTransServer/translation";
const NIUTRANS_V2_DEFAULT_URL: &str = "https://api.niutrans.com/v2/text/translate";

use tofu_bytes_util::md5_hex;

/// Matches `tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES` and SQL authority's
/// 200-char receipt `command_id` limit (stricter than storage.v2's 256-byte wire limit).
const MAX_RECEIPT_COMMAND_ID_BYTES: usize = 200;

fn content_addressed_record_put_command_id(
    owner_user_id: i64,
    candidate_prefix: &str,
    fallback_prefix: impl FnOnce() -> String,
    payload: Map<String, Value>,
) -> (Map<String, Value>, String) {
    let mut envelope = Map::with_capacity(3);
    envelope.insert(
        "operation".to_owned(),
        Value::String("record.put".to_owned()),
    );
    envelope.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    envelope.insert("payload".to_owned(), Value::Object(payload));
    let envelope = Value::Object(envelope);
    let digest = sorted_json_sha256_hex(&envelope);
    let mut payload_out = Map::new();
    if let Value::Object(mut map) = envelope {
        if let Some(Value::Object(inner)) = map.remove("payload") {
            payload_out = inner;
        }
    }
    let candidate = format!("{candidate_prefix}:{}", &digest[..16]);
    let cmd_id = if candidate.len() <= MAX_RECEIPT_COMMAND_ID_BYTES
        && !candidate.bytes().any(|b| b.is_ascii_control())
    {
        candidate
    } else {
        format!("{}:{digest}", fallback_prefix())
    };
    (payload_out, cmd_id)
}

fn translation_usage_command_id(
    owner_id: i64,
    task_id: &str,
    ts_ms: i64,
    payload: Map<String, Value>,
) -> (Map<String, Value>, String) {
    let candidate_prefix = format!("translation-usage:{task_id}:{ts_ms}");
    content_addressed_record_put_command_id(
        owner_id,
        &candidate_prefix,
        || {
            format!(
                "translation-usage:{owner_id}:{ts_ms}:{}",
                sha256_hex(task_id.as_bytes())
            )
        },
        payload,
    )
}

fn translate_task_command_id(
    owner_user_id: i64,
    task_id: &str,
    now_ms: i64,
    payload: Map<String, Value>,
) -> (Map<String, Value>, String) {
    let candidate_prefix = format!("translate-task:{owner_user_id}:{task_id}:{now_ms}");
    content_addressed_record_put_command_id(
        owner_user_id,
        &candidate_prefix,
        || {
            format!(
                "translate-task:{owner_user_id}:{now_ms}:{}",
                sha256_hex(task_id.as_bytes())
            )
        },
        payload,
    )
}

// ── `<notranslate>` / `<nt>` placeholder extraction & restoration ───────

fn find_ascii_ci(haystack: &str, needle_ascii: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle_ascii.as_bytes();
    if n.is_empty() {
        return Some(0);
    }
    if n.len() > h.len() {
        return None;
    }
    h.windows(n.len()).position(|w| w.eq_ignore_ascii_case(n))
}

fn starts_with_ascii_ci(haystack: &str, prefix_ascii: &str) -> bool {
    haystack.len() >= prefix_ascii.len()
        && haystack.as_bytes()[..prefix_ascii.len()].eq_ignore_ascii_case(prefix_ascii.as_bytes())
}

/// Replace `<notranslate>...</notranslate>` and `<nt>...</nt>` segments with
/// `__TOFU_NT_{i}__` placeholders. Returns `(masked, segments, has_translatable)`.
fn extract_notranslate_segments(input: &str) -> (String, Vec<String>, bool) {
    let mut masked = String::with_capacity(input.len());
    let mut segments = Vec::new();
    let mut has_translatable = false;
    let bytes = input.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            let rem = &input[i..];
            let open_close = if starts_with_ascii_ci(rem, "<notranslate>") {
                Some(("<notranslate>".len(), "</notranslate>"))
            } else if starts_with_ascii_ci(rem, "<nt>") {
                Some(("<nt>".len(), "</nt>"))
            } else {
                None
            };
            if let Some((open_len, close_tag)) = open_close {
                let after_open = i + open_len;
                if let Some(rel_close) = find_ascii_ci(&input[after_open..], close_tag) {
                    let inner = &input[after_open..after_open + rel_close];
                    let idx = segments.len();
                    segments.push(inner.to_owned());
                    masked.push_str(&format!("__TOFU_NT_{idx}__"));
                    i = after_open + rel_close + close_tag.len();
                    continue;
                }
            }
            if starts_with_ascii_ci(rem, "</notranslate>") {
                i += "</notranslate>".len();
                continue;
            }
            if starts_with_ascii_ci(rem, "</nt>") {
                i += "</nt>".len();
                continue;
            }
        }
        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        if !ch.is_whitespace() {
            has_translatable = true;
        }
        masked.push(ch);
        i += ch.len_utf8();
    }

    (masked, segments, has_translatable)
}

/// Restore `__TOFU_NT_{i}__` placeholders in a single UTF-8-safe pass.
fn restore_notranslate_segments(text: &str, segments: &[String]) -> String {
    if segments.is_empty() {
        return text.to_owned();
    }
    const PREFIX: &str = "__tofu_nt_";
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'_' && starts_with_ascii_ci(&text[i..], PREFIX) {
            let digits_start = i + PREFIX.len();
            let mut digits_end = digits_start;
            while digits_end < bytes.len() && bytes[digits_end].is_ascii_digit() {
                digits_end += 1;
            }
            if digits_end > digits_start
                && digits_end + 2 <= bytes.len()
                && &bytes[digits_end..digits_end + 2] == b"__"
            {
                if let Ok(idx) = text[digits_start..digits_end].parse::<usize>() {
                    if let Some(seg) = segments.get(idx) {
                        out.push_str(seg);
                        i = digits_end + 2;
                        continue;
                    }
                }
            }
        }
        let Some(ch) = text[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

/// Split long text into chunks of at most `max_chars` characters along paragraph
/// (`\n\n`), line (`\n`), and UTF-8 char boundaries, returning `(chunk, sep_before)`.
fn chunk_text_for_translation(text: &str, max_chars: usize) -> Vec<(String, &'static str)> {
    let limit = max_chars.max(1);
    if text.chars().count() <= limit {
        return vec![(text.to_owned(), "")];
    }

    let mut chunks: Vec<(String, &'static str)> = Vec::new();
    let mut current = String::new();
    let mut current_chars = 0usize;
    let mut current_sep: &'static str = "";

    let push_piece = |chunks: &mut Vec<(String, &'static str)>,
                      current: &mut String,
                      current_chars: &mut usize,
                      current_sep: &mut &'static str,
                      piece: &str,
                      sep: &'static str| {
        let piece_chars = piece.chars().count();
        if piece_chars > limit {
            if !current.is_empty() {
                chunks.push((std::mem::take(current), *current_sep));
                *current_chars = 0;
                *current_sep = "";
            }
            let mut start_byte = 0usize;
            let mut count = 0usize;
            let mut first = true;
            for (byte_idx, _) in piece.char_indices() {
                if count == limit {
                    let s = if first { sep } else { "" };
                    chunks.push((piece[start_byte..byte_idx].to_owned(), s));
                    start_byte = byte_idx;
                    count = 0;
                    first = false;
                }
                count += 1;
            }
            if start_byte < piece.len() {
                let s = if first { sep } else { "" };
                chunks.push((piece[start_byte..].to_owned(), s));
            }
            return;
        }

        if !current.is_empty() && *current_chars + sep.len() + piece_chars > limit {
            chunks.push((std::mem::take(current), *current_sep));
            *current = piece.to_owned();
            *current_chars = piece_chars;
            *current_sep = sep;
        } else {
            if current.is_empty() && current_sep.is_empty() {
                *current_sep = sep;
            } else {
                current.push_str(sep);
                *current_chars += sep.len();
            }
            current.push_str(piece);
            *current_chars += piece_chars;
        }
    };

    for (p_idx, para) in text.split("\n\n").enumerate() {
        let para_sep = if p_idx == 0 { "" } else { "\n\n" };
        if para.chars().count() > limit {
            for (l_idx, line) in para.split('\n').enumerate() {
                let line_sep = if l_idx == 0 { para_sep } else { "\n" };
                push_piece(
                    &mut chunks,
                    &mut current,
                    &mut current_chars,
                    &mut current_sep,
                    line,
                    line_sep,
                );
            }
        } else {
            push_piece(
                &mut chunks,
                &mut current,
                &mut current_chars,
                &mut current_sep,
                para,
                para_sep,
            );
        }
    }

    if !current.is_empty() || chunks.is_empty() {
        chunks.push((current, current_sep));
    }

    chunks
}

use tofu_bytes_util::truncate_chars;

// ── NiuTrans v1 / v2 MT client & config loader ──────────────────────────

#[derive(Clone, Debug)]
struct MtProviderConfig {
    provider: String,
    api_url: String,
    api_key: String,
    app_id: String,
}

async fn load_mt_provider_config(config_dir: &Path) -> Option<MtProviderConfig> {
    let cfg_path = config_dir.join("server_config.json");
    let raw = crate::spawn_blocking(move || {
        read_regular_nofollow_bounded(&cfg_path, crate::MAX_NATIVE_JSON_BODY_BYTES)
    })
    .await
    .ok()?
    .ok()?;
    let root: Value = serde_json::from_slice(&raw).ok()?;
    let mt = root.get("mt_provider")?.as_object()?;
    let enabled = mt.get("enabled").and_then(Value::as_bool).unwrap_or(false);
    let api_key = mt
        .get("api_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if !enabled || api_key.is_empty() {
        return None;
    }
    let provider = mt
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("niutrans")
        .to_owned();
    let api_url = mt
        .get("api_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let app_id = mt
        .get("app_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    Some(MtProviderConfig {
        provider,
        api_url,
        api_key: api_key.to_owned(),
        app_id,
    })
}

fn normalize_niutrans_lang(lang: &str, default_code: &str) -> String {
    let trimmed = lang.trim();
    if trimmed.is_empty() {
        return default_code.to_owned();
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "en" | "english" | "en-us" | "en-gb" | "en_us" | "en_gb" => "en".to_owned(),
        "zh" | "zh-cn" | "zh_cn" | "zh-hans" | "chinese" | "simplified chinese" => "zh".to_owned(),
        "zh-tw" | "zh_tw" | "zh-hk" | "zh-hant" | "cht" | "traditional chinese" => "cht".to_owned(),
        "ja" | "jp" | "japanese" => "ja".to_owned(),
        "ko" | "kr" | "korean" => "ko".to_owned(),
        "fr" | "french" => "fr".to_owned(),
        "de" | "german" => "de".to_owned(),
        "es" | "spanish" => "es".to_owned(),
        "ru" | "russian" => "ru".to_owned(),
        "pt" | "portuguese" => "pt".to_owned(),
        "it" | "italian" => "it".to_owned(),
        "ar" | "arabic" => "ar".to_owned(),
        "vi" | "vietnamese" => "vi".to_owned(),
        "th" | "thai" => "th".to_owned(),
        "auto" => "auto".to_owned(),
        _ => match trimmed {
            "英语" | "英文" => "en".to_owned(),
            "中文" | "简体中文" | "汉语" => "zh".to_owned(),
            "繁体中文" | "繁體中文" => "cht".to_owned(),
            "日语" | "日文" => "ja".to_owned(),
            "韩语" | "韩文" => "ko".to_owned(),
            "法语" => "fr".to_owned(),
            "德语" => "de".to_owned(),
            "西班牙语" => "es".to_owned(),
            "俄语" => "ru".to_owned(),
            "葡萄牙语" => "pt".to_owned(),
            "意大利语" => "it".to_owned(),
            "阿拉伯语" => "ar".to_owned(),
            "越南语" => "vi".to_owned(),
            "泰语" => "th".to_owned(),
            "自动" => "auto".to_owned(),
            other => other.to_ascii_lowercase(),
        },
    }
}

fn niutrans_v2_sign(
    app_id: &str,
    api_key: &str,
    from: &str,
    to: &str,
    src_text: &str,
    timestamp: &str,
) -> String {
    let mut params = BTreeMap::new();
    params.insert("appId", app_id);
    params.insert("apikey", api_key);
    params.insert("from", from);
    params.insert("srcText", src_text);
    params.insert("timestamp", timestamp);
    params.insert("to", to);
    let canonical: String = params
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");
    md5_hex(canonical.as_bytes())
}

/// Shared NiuTrans v1 / v2 translation client used by `/api/v4/translate`,
/// `/api/v4/translate/start`, and `/api/v4/translate/mt-test`.
/// Returns `Ok(translated)` or `Err((timed_out, detail))`.
async fn niutrans_translate(
    api_url: &str,
    api_key: &str,
    app_id: &str,
    text: &str,
    source_lang: &str,
    target_lang: &str,
) -> Result<String, (bool, String)> {
    let custom_url = api_url.trim();
    if !custom_url.is_empty() {
        validate_public_fetch_url_async(custom_url, None)
            .await
            .map_err(|e| (false, e))?;
    }

    let from = normalize_niutrans_lang(source_lang, "auto");
    let to = normalize_niutrans_lang(target_lang, "zh");
    let key = api_key.trim();
    let app = app_id.trim();

    let (endpoint, headers, body) = if !app.is_empty() {
        let url = if custom_url.is_empty() {
            NIUTRANS_V2_DEFAULT_URL
        } else {
            custom_url
        };
        let timestamp = (now_millis() / 1000).to_string();
        let auth_str = niutrans_v2_sign(app, key, &from, &to, text, &timestamp);
        let payload = json!({
            "from": from,
            "to": to,
            "appId": app,
            "timestamp": timestamp,
            "srcText": text,
            "authStr": auth_str,
        });
        let hdrs = vec![
            ("Content-Type".to_owned(), "application/json".to_owned()),
            ("Accept".to_owned(), "application/json".to_owned()),
        ];
        let bytes = serde_json::to_vec(&payload).unwrap_or_else(|_| b"{}".to_vec());
        (url, hdrs, bytes)
    } else {
        let url = if custom_url.is_empty() {
            NIUTRANS_V1_DEFAULT_URL
        } else {
            custom_url
        };
        let form = format!(
            "from={}&to={}&apikey={}&src_text={}",
            percent_encode_component(&from),
            percent_encode_component(&to),
            percent_encode_component(key),
            percent_encode_component(text),
        );
        let hdrs = vec![
            (
                "Content-Type".to_owned(),
                "application/x-www-form-urlencoded".to_owned(),
            ),
            ("Accept".to_owned(), "application/json".to_owned()),
        ];
        (url, hdrs, form.into_bytes())
    };

    let resp = request_bytes(
        "POST",
        endpoint,
        &headers,
        Some(body),
        30,
        false,
        4 * 1024 * 1024,
    )
    .await
    .map_err(|e| (e.timed_out, e.detail))?;

    let parsed: Value = serde_json::from_slice(&resp.body).unwrap_or(Value::Null);
    if let Some(tgt) = parsed
        .get("tgt_text")
        .or_else(|| parsed.get("tgtText"))
        .and_then(Value::as_str)
    {
        return Ok(tgt.to_owned());
    }

    let err_msg = parsed
        .get("error_msg")
        .or_else(|| parsed.get("errorMsg"))
        .or_else(|| parsed.get("msg"))
        .or_else(|| parsed.get("message"))
        .or_else(|| parsed.get("error"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let err_code = parsed
        .get("error_code")
        .or_else(|| parsed.get("errorCode"))
        .or_else(|| parsed.get("code"))
        .and_then(|v| match v {
            Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        });

    let detail = match (err_msg, err_code) {
        (Some(msg), Some(code)) => format!("{msg} (code {code})"),
        (Some(msg), None) => msg.to_owned(),
        (None, Some(code)) => format!("NiuTrans error code {code}"),
        (None, None) => {
            let raw_preview: String = String::from_utf8_lossy(&resp.body)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(180)
                .collect();
            if !(200..300).contains(&resp.status) {
                if raw_preview.is_empty() {
                    format!("MT provider HTTP {}", resp.status)
                } else {
                    format!("MT provider HTTP {}: {raw_preview}", resp.status)
                }
            } else if parsed.is_null() && !raw_preview.is_empty() {
                format!("MT provider returned non-JSON response: {raw_preview}")
            } else {
                "MT provider returned no translation".to_owned()
            }
        }
    };
    Err((false, detail))
}

// ── Unified translation helper (MT or LLM provider) ─────────────────────

#[derive(Debug)]
enum TranslateError {
    NoSlot(String),
    Timeout(String),
    Upstream(String),
    /// Upstream explicitly rejected the configured provider credential
    /// (invalid/expired API key or grant). Non-retryable: the provider is
    /// marked unhealthy and route resolution moves to the next candidate.
    ProviderUnavailable(String),
}

impl TranslateError {
    fn message(&self) -> &str {
        match self {
            Self::NoSlot(s)
            | Self::Timeout(s)
            | Self::Upstream(s)
            | Self::ProviderUnavailable(s) => s,
        }
    }
}

/// Translate-scoped provider rejection key inside the shared owner health
/// table. It uses its own scope (never the canonical `credential` scope queried
/// by model-routing traversal with real `credential_id`s), so a provider name
/// can neither collide with a credential id nor influence other routes.
const TRANSLATE_PROVIDER_HEALTH_SCOPE: &str = "translate_provider_credential";

fn translate_credential_health_target(
    provider_id: &str,
) -> tofu_model_routing::health::HealthTarget {
    tofu_model_routing::health::HealthTarget::new(TRANSLATE_PROVIDER_HEALTH_SCOPE, provider_id, "")
}

fn translate_credential_rejected_detail(provider_id: &str) -> String {
    format!(
        "Translate provider `{provider_id}` rejected its configured credential; update the provider API key or re-authorize its OAuth grant, then retry."
    )
}

fn translate_error_response(
    method: &Method,
    err: &TranslateError,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    match err {
        TranslateError::NoSlot(msg) => v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "no_slot",
            msg,
            path,
            request_id,
        ),
        TranslateError::Timeout(msg) => {
            v4_status_problem(method, StatusCode::GATEWAY_TIMEOUT, msg, path, request_id)
        }
        TranslateError::Upstream(msg) => {
            v4_status_problem(method, StatusCode::BAD_GATEWAY, msg, path, request_id)
        }
        TranslateError::ProviderUnavailable(msg) => v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "provider_unavailable",
            msg,
            path,
            request_id,
        ),
    }
}

fn translation_system_prompt(source_lang: &str, target_lang: &str) -> String {
    let src = source_lang.trim();
    if src.is_empty() || src.eq_ignore_ascii_case("auto") {
        format!(
            "You are a precise professional translator. Translate the user's text into {target_lang}. \
             Preserve all Markdown formatting, code blocks, inline code, URLs, LaTeX math, and any \
             __TOFU_NT_*__ placeholders verbatim. Output ONLY the translated text with no commentary."
        )
    } else {
        format!(
            "You are a precise professional translator. Translate the user's text from {src} into {target_lang}. \
             Preserve all Markdown formatting, code blocks, inline code, URLs, LaTeX math, and any \
             __TOFU_NT_*__ placeholders verbatim. Output ONLY the translated text with no commentary."
        )
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct TranslationUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
}

impl TranslationUsage {
    #[cfg(test)]
    fn from_value(usage: &Value) -> Self {
        let prompt_tokens = usage
            .get("prompt_tokens")
            .or_else(|| usage.get("input_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let completion_tokens = usage
            .get("completion_tokens")
            .or_else(|| usage.get("output_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        Self {
            prompt_tokens,
            completion_tokens,
        }
    }

    fn accumulate(&mut self, other: &Self) {
        self.prompt_tokens = self.prompt_tokens.saturating_add(other.prompt_tokens);
        self.completion_tokens = self
            .completion_tokens
            .saturating_add(other.completion_tokens);
    }

    fn is_non_zero(&self) -> bool {
        self.prompt_tokens > 0 || self.completion_tokens > 0
    }

    fn to_json(&self) -> Value {
        json!({
            "prompt_tokens": self.prompt_tokens,
            "completion_tokens": self.completion_tokens,
            "total_tokens": self.prompt_tokens.saturating_add(self.completion_tokens),
        })
    }
}

async fn persist_translation_usage(
    routes: &NativeRoutes,
    owner_id: i64,
    task_id: &str,
    model: &str,
    usage: &TranslationUsage,
) {
    if !usage.is_non_zero() {
        return;
    }
    let ts_ms = now_millis();
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String("translation_usage_v1".to_owned()),
    );
    payload.insert(
        "key".to_owned(),
        Value::String(format!("u{owner_id}:{task_id}:{ts_ms}")),
    );
    payload.insert(
        "value".to_owned(),
        json!({
            "ownerUserId": owner_id,
            "taskId": task_id,
            "model": model,
            "promptTokens": usage.prompt_tokens,
            "completionTokens": usage.completion_tokens,
            "totalTokens": usage.prompt_tokens.saturating_add(usage.completion_tokens),
            "recordedAtMs": ts_ms,
        }),
    );
    let (payload, cmd_id) = translation_usage_command_id(owner_id, task_id, ts_ms, payload);
    let _ = routes.command("record.put", payload, Some(cmd_id)).await;
}

fn translation_headers(
    target: &ResolvedProviderTarget,
    owner_id: i64,
    tenant: &str,
) -> Vec<(String, String)> {
    let mut headers = target.extra_headers.clone();
    // Headless translations bypass the compatibility chat request builder.
    crate::routes::llm_live::apply_session_affinity_headers(
        &mut headers,
        target,
        None,
        None,
        Some(&format!("translate:{owner_id}:{tenant}")),
    );
    headers
}

async fn execute_llm_translation_target(
    port: &dyn TaskExecutionPort,
    owner_id: i64,
    tenant: &str,
    target: &ResolvedProviderTarget,
    sys_prompt: &str,
    chunk: &str,
) -> Result<(String, String, TranslationUsage), TranslateError> {
    let req = HeadlessTextRequest {
        tenant_id: tenant.to_owned(),
        lineage: "translate_chunk".to_owned(),
        target: HeadlessTextTarget {
            model_id: target.model_id.clone(),
            wire_model: target.wire_model.clone(),
            provider_id: target.provider_id.clone(),
            base_url: target.base_url.clone(),
            protocol: target.protocol.clone(),
            api_key: target.api_key.clone(),
            extra_headers: translation_headers(target, owner_id, tenant),
        },
        system_prompt: Some(sys_prompt.to_owned()),
        messages: vec![json!({ "role": "user", "content": chunk })],
        temperature: Some(0.1),
        max_output_tokens: Some(4096),
        cancel: None,
    };
    let resp = port
        .execute_headless_text(owner_id, req)
        .await
        .map_err(|e| {
            if e.code == "headless_text_credential_rejected" {
                TranslateError::ProviderUnavailable(translate_credential_rejected_detail(
                    &target.provider_id,
                ))
            } else if e.status == StatusCode::GATEWAY_TIMEOUT || e.code == "headless_text_dropped" {
                TranslateError::Timeout(e.detail)
            } else {
                TranslateError::Upstream(e.detail)
            }
        })?
        .ok_or_else(|| TranslateError::Upstream("Translation cancelled".to_owned()))?;
    let usage = TranslationUsage {
        prompt_tokens: resp.input_tokens.max(0) as u64,
        completion_tokens: resp.output_tokens.max(0) as u64,
    };
    Ok((resp.text.trim().to_owned(), resp.model, usage))
}

fn targets_differ(a: &ResolvedProviderTarget, b: &ResolvedProviderTarget) -> bool {
    a.provider_id != b.provider_id || a.wire_model != b.wire_model || a.base_url != b.base_url
}

async fn translate_chunk(
    routes: &NativeRoutes,
    owner_id: i64,
    tenant: &str,
    chunk: &str,
    target_lang: &str,
    source_lang: &str,
    mt_cfg: Option<&MtProviderConfig>,
) -> Result<(String, String, TranslationUsage), TranslateError> {
    let mut mt_error: Option<TranslateError> = None;
    if let Some(mt) = mt_cfg {
        match niutrans_translate(
            &mt.api_url,
            &mt.api_key,
            &mt.app_id,
            chunk,
            source_lang,
            target_lang,
        )
        .await
        {
            Ok(translated) => {
                return Ok((
                    translated,
                    format!("mt:{}", mt.provider),
                    TranslationUsage::default(),
                ));
            }
            Err((true, msg)) => {
                eprintln!(
                    "[translate] MT provider={} timed out ({}); falling back to LLM translation route",
                    mt.provider, msg
                );
                mt_error = Some(TranslateError::Timeout(msg));
            }
            Err((false, msg)) => {
                eprintln!(
                    "[translate] MT provider={} upstream failed ({}); falling back to LLM translation route",
                    mt.provider, msg
                );
                mt_error = Some(TranslateError::Upstream(msg));
            }
        }
    }

    // Prefer the owner's configured healthy "cheap" chat candidates for
    // translation when no explicit model was requested, falling through to
    // healthy general "text" chat candidates on resolution or upstream failure.
    // Using `resolve_owner_chat_candidates` honors `SupplyHealthLedger`, skips
    // non-chat offerings (e.g. `image_gen`), and skips unresolvable credentials.
    let cheap_targets = crate::routes::http_client::resolve_owner_chat_candidates(
        routes, owner_id, tenant, None, None, "cheap",
    )
    .await
    .unwrap_or_default();
    let chat_targets_res = crate::routes::http_client::resolve_owner_chat_candidates(
        routes, owner_id, tenant, None, None, "chat",
    )
    .await;
    let mut candidates: Vec<ResolvedProviderTarget> = Vec::with_capacity(cheap_targets.len() + 2);
    for target in cheap_targets {
        if !candidates
            .iter()
            .any(|existing| !targets_differ(existing, &target))
        {
            candidates.push(target);
        }
    }
    match chat_targets_res {
        Ok(chat_targets) => {
            for target in chat_targets {
                if !candidates
                    .iter()
                    .any(|existing| !targets_differ(existing, &target))
                {
                    candidates.push(target);
                }
            }
        }
        Err(err) if candidates.is_empty() => {
            return Err(mt_error.unwrap_or(TranslateError::NoSlot(err)));
        }
        Err(_) => {}
    }
    if candidates.is_empty() {
        return Err(mt_error.unwrap_or_else(|| {
            TranslateError::NoSlot("No healthy chat route is available for translation".to_owned())
        }));
    }
    let Some(port) = routes.task_execution() else {
        return Err(mt_error.unwrap_or_else(|| {
            TranslateError::NoSlot("Headless execution host is unavailable".to_owned())
        }));
    };
    let sys_prompt = translation_system_prompt(source_lang, target_lang);
    execute_translate_candidates(
        routes,
        owner_id,
        tenant,
        port.as_ref(),
        &candidates,
        &sys_prompt,
        chunk,
        mt_error,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn execute_translate_candidates(
    routes: &NativeRoutes,
    owner_id: i64,
    tenant: &str,
    port: &dyn TaskExecutionPort,
    candidates: &[ResolvedProviderTarget],
    sys_prompt: &str,
    chunk: &str,
    mt_error: Option<TranslateError>,
) -> Result<(String, String, TranslationUsage), TranslateError> {
    let mut last_err: Option<TranslateError> = mt_error;
    let now_s = now_seconds();
    let mut health = routes.route_health_for_owner(owner_id, tenant).await;
    for (idx, target) in candidates.iter().enumerate() {
        let credential_target = translate_credential_health_target(&target.provider_id);
        if health.target_unavailable(&credential_target, now_s) {
            eprintln!(
                "[translate] tier provider={} model={} skipped: credential already marked rejected; trying next tier",
                target.provider_id, target.model_id
            );
            last_err = Some(TranslateError::ProviderUnavailable(
                translate_credential_rejected_detail(&target.provider_id),
            ));
            continue;
        }
        match execute_llm_translation_target(port, owner_id, tenant, target, sys_prompt, chunk)
            .await
        {
            Ok(ok) => return Ok(ok),
            Err(err @ TranslateError::ProviderUnavailable(_)) => {
                eprintln!(
                    "[translate] tier provider={} model={} rejected its credential; marking provider unhealthy and trying next tier",
                    target.provider_id, target.model_id
                );
                routes.record_route_failure(
                    tenant,
                    owner_id,
                    credential_target.clone(),
                    "credential_rejected",
                    None,
                    now_s,
                );
                health.record_failure(credential_target, "credential_rejected", None, now_s);
                last_err = Some(err);
            }
            Err(err) => {
                if idx + 1 < candidates.len() {
                    eprintln!(
                        "[translate] tier provider={} model={} failed upstream; retrying fallback chat tier",
                        target.provider_id, target.model_id
                    );
                }
                last_err = Some(err);
            }
        }
    }
    Err(last_err
        .unwrap_or_else(|| TranslateError::NoSlot("No translation route available".to_owned())))
}

// ── Owner-scoped Durable TranslateTaskStore (zero volatile RAM registry) ──

#[derive(Clone, Debug, Serialize, Deserialize)]
struct TranslateTaskRecord {
    task_id: String,
    owner_user_id: i64,
    tenant_id: String,
    status: String,
    translated: String,
    partial: String,
    model: String,
    status_message: String,
    error: Option<String>,
    usage: TranslationUsage,
    updated_at_ms: i64,
}

impl TranslateTaskRecord {
    fn is_owned_by(&self, owner_user_id: i64, tenant_id: &str) -> bool {
        self.owner_user_id == owner_user_id && self.tenant_id == tenant_id
    }

    fn to_poll_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("taskId".to_owned(), Value::String(self.task_id.clone()));
        obj.insert("task_id".to_owned(), Value::String(self.task_id.clone()));
        obj.insert("status".to_owned(), Value::String(self.status.clone()));
        if !self.translated.is_empty() || self.status == "done" {
            obj.insert(
                "translated".to_owned(),
                Value::String(self.translated.clone()),
            );
        }
        if !self.partial.is_empty() || self.status == "running" {
            obj.insert("partial".to_owned(), Value::String(self.partial.clone()));
        }
        if !self.model.is_empty() {
            obj.insert("model".to_owned(), Value::String(self.model.clone()));
        }
        if !self.status_message.is_empty() {
            obj.insert(
                "statusMessage".to_owned(),
                Value::String(self.status_message.clone()),
            );
        }
        if let Some(err) = &self.error {
            obj.insert("error".to_owned(), Value::String(err.clone()));
        }
        if self.usage.is_non_zero() {
            obj.insert("usage".to_owned(), self.usage.to_json());
        }
        Value::Object(obj)
    }
}

/// Process-local live abort channels ONLY (removed as soon as a worker finishes).
/// Durable task state lives in Storage V2 (`translate.task.v1`).
fn active_translate_aborts(
) -> &'static Mutex<HashMap<(i64, String), tokio::sync::watch::Sender<bool>>> {
    static ABORTS: OnceLock<Mutex<HashMap<(i64, String), tokio::sync::watch::Sender<bool>>>> =
        OnceLock::new();
    ABORTS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn translate_task_key(owner_user_id: i64, task_id: &str) -> String {
    format!("{owner_user_id}:{task_id}")
}

async fn persist_translate_task(routes: &NativeRoutes, rec: &TranslateTaskRecord) {
    let Ok(value) = serde_json::to_value(rec) else {
        return;
    };
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(TRANSLATE_TASK_NAMESPACE.to_owned()),
    );
    payload.insert(
        "key".to_owned(),
        Value::String(translate_task_key(rec.owner_user_id, &rec.task_id)),
    );
    payload.insert("user_id".to_owned(), Value::from(rec.owner_user_id));
    payload.insert("value".to_owned(), value);
    let (payload, cmd_id) =
        translate_task_command_id(rec.owner_user_id, &rec.task_id, now_millis(), payload);
    let _ = routes.command("record.put", payload, Some(cmd_id)).await;
}

async fn load_translate_task_record(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    task_id: &str,
) -> Option<TranslateTaskRecord> {
    if task_id.is_empty() {
        return None;
    }
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(TRANSLATE_TASK_NAMESPACE.to_owned()),
    );
    payload.insert(
        "key".to_owned(),
        Value::String(translate_task_key(owner_user_id, task_id)),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_user_id));
    let row = routes.query("record.get", payload).await.ok()?;
    let value = row.get("value")?.clone();
    if value.is_null() {
        return None;
    }
    let rec: TranslateTaskRecord = serde_json::from_value(value).ok()?;
    rec.is_owned_by(owner_user_id, tenant_id).then_some(rec)
}

async fn register_translate_task(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: String,
    task_id: String,
) -> tokio::sync::watch::Receiver<bool> {
    let (abort_tx, abort_rx) = tokio::sync::watch::channel(false);
    active_translate_aborts()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert((owner_user_id, task_id.clone()), abort_tx);
    let now = now_millis();
    let rec = TranslateTaskRecord {
        task_id,
        owner_user_id,
        tenant_id,
        status: "running".to_owned(),
        translated: String::new(),
        partial: String::new(),
        model: String::new(),
        status_message: "Translating…".to_owned(),
        error: None,
        usage: TranslationUsage::default(),
        updated_at_ms: now,
    };
    persist_translate_task(routes, &rec).await;
    abort_rx
}

async fn get_translate_task(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    task_id: &str,
) -> Option<Value> {
    load_translate_task_record(routes, owner_user_id, tenant_id, task_id)
        .await
        .map(|rec| rec.to_poll_json())
}

async fn poll_translate_batch(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    task_ids: &[Value],
) -> Vec<Value> {
    let mut items = Vec::with_capacity(task_ids.len());
    for tid in task_ids {
        if let Some(id_str) = tid.as_str() {
            if let Some(rec) =
                load_translate_task_record(routes, owner_user_id, tenant_id, id_str).await
            {
                items.push(rec.to_poll_json());
                continue;
            }
        }
        items.push(json!({ "taskId": tid, "status": "not_found" }));
    }
    items
}

async fn abort_translate_task(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    task_id: &str,
) -> bool {
    let Some(mut rec) = load_translate_task_record(routes, owner_user_id, tenant_id, task_id).await
    else {
        return false;
    };
    if let Some(abort_tx) = active_translate_aborts()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(owner_user_id, task_id.to_owned()))
        .cloned()
    {
        let _ = abort_tx.send(true);
    }
    if rec.status == "running" {
        rec.status = "aborted".to_owned();
        rec.status_message = "Aborted".to_owned();
        rec.updated_at_ms = now_millis();
        persist_translate_task(routes, &rec).await;
    }
    true
}

async fn update_translate_task_partial(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    task_id: &str,
    partial: String,
    model: String,
    status_message: String,
) {
    let Some(mut rec) = load_translate_task_record(routes, owner_user_id, tenant_id, task_id).await
    else {
        return;
    };
    if rec.status != "running" {
        return;
    }
    rec.partial = partial;
    if !model.is_empty() {
        rec.model = model;
    }
    rec.status_message = status_message;
    rec.updated_at_ms = now_millis();
    persist_translate_task(routes, &rec).await;
}

enum TranslateTaskOutcome {
    Done {
        translated: String,
        model: String,
        usage: TranslationUsage,
    },
    Error(String),
    Aborted,
}

async fn finish_translate_task(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    task_id: &str,
    outcome: TranslateTaskOutcome,
) {
    active_translate_aborts()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&(owner_user_id, task_id.to_owned()));
    let Some(mut rec) = load_translate_task_record(routes, owner_user_id, tenant_id, task_id).await
    else {
        return;
    };
    if rec.status == "aborted" {
        return;
    }
    rec.updated_at_ms = now_millis();
    match outcome {
        TranslateTaskOutcome::Done {
            translated,
            model,
            usage,
        } => {
            rec.status = "done".to_owned();
            rec.translated = translated.clone();
            rec.partial = translated;
            rec.model = model;
            rec.usage = usage;
            rec.status_message.clear();
            rec.error = None;
        }
        TranslateTaskOutcome::Error(msg) => {
            rec.status = "error".to_owned();
            rec.error = Some(msg);
            rec.status_message.clear();
        }
        TranslateTaskOutcome::Aborted => {
            rec.status = "aborted".to_owned();
            rec.status_message = "Aborted".to_owned();
        }
    }
    persist_translate_task(routes, &rec).await;
}

fn push_channel_event(
    hub: Option<&Arc<PushHub>>,
    owner_id: i64,
    channel: &str,
    task_id: &str,
    payload: Value,
) {
    let Some(hub) = hub else {
        return;
    };
    let mut obj = payload.as_object().cloned().unwrap_or_default();
    obj.entry("channel".to_owned())
        .or_insert_with(|| Value::String(channel.to_owned()));
    obj.entry("taskId".to_owned())
        .or_insert_with(|| Value::String(task_id.to_owned()));
    if let Ok(text) = serde_json::to_string(&Value::Object(obj)) {
        hub.deliver(
            channel,
            task_id,
            &owner_id.to_string(),
            None,
            Arc::from(text),
        );
    }
}

struct ConvTranslateBinding {
    conv_id: String,
    turn_id: String,
    field: String,
    msg_id: Option<String>,
    expected_projection_revision: i64,
    initial_projection: Map<String, Value>,
}

async fn persist_turn_translation(
    routes: &NativeRoutes,
    owner_id: i64,
    task_id: &str,
    binding: &ConvTranslateBinding,
    translated: &str,
    target_lang: &str,
    model: &str,
) {
    let mut expected_rev = binding.expected_projection_revision;
    let mut current_proj = binding.initial_projection.clone();

    for attempt in 0..5 {
        if attempt > 0 {
            let mut tq = Map::new();
            tq.insert(
                "conversation_id".to_owned(),
                Value::String(binding.conv_id.clone()),
            );
            tq.insert("turn_id".to_owned(), Value::String(binding.turn_id.clone()));
            tq.insert("user_id".to_owned(), Value::from(owner_id));
            match routes.query("turn.get", tq).await {
                Ok(Value::Object(turn_obj)) => {
                    expected_rev = turn_obj
                        .get("projectionRevision")
                        .or_else(|| turn_obj.get("projection_revision"))
                        .and_then(is_strict_int)
                        .unwrap_or(expected_rev);
                    current_proj = turn_obj
                        .get("projection")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                }
                _ => break,
            }
        }

        let mut patched = current_proj.clone();
        patched.insert(binding.field.clone(), Value::String(translated.to_owned()));
        patched.insert(
            "translation".to_owned(),
            json!({
                "status": "done",
                "targetLanguage": target_lang,
                "model": model,
            }),
        );

        let mut upd = Map::new();
        upd.insert(
            "conversation_id".to_owned(),
            Value::String(binding.conv_id.clone()),
        );
        upd.insert("user_id".to_owned(), Value::from(owner_id));
        upd.insert("turn_id".to_owned(), Value::String(binding.turn_id.clone()));
        upd.insert("projection".to_owned(), Value::Object(patched));
        upd.insert(
            "expected_projection_revision".to_owned(),
            Value::from(expected_rev),
        );
        upd.insert("preserve_activity".to_owned(), Value::Bool(false));
        let cmd_id = format!("translate:{task_id}:{expected_rev}");
        match routes
            .command("turn.projection.update", upd, Some(cmd_id))
            .await
        {
            Ok(_) => {
                routes.notify_conv_changed(owner_id, &binding.conv_id, None, false);
                break;
            }
            Err(err) if err.code == "database_conflict" || err.code == "turn_projection_stale" => {
                continue;
            }
            Err(_) => break,
        }
    }
}

fn push_translate_frame(
    hub: Option<&Arc<PushHub>>,
    owner_id: i64,
    task_id: &str,
    binding: Option<&ConvTranslateBinding>,
    mut frame: Value,
) {
    if let Some(cb) = binding {
        if let Some(obj) = frame.as_object_mut() {
            obj.insert("convId".to_owned(), Value::String(cb.conv_id.clone()));
            obj.insert("turnId".to_owned(), Value::String(cb.turn_id.clone()));
            obj.insert("field".to_owned(), Value::String(cb.field.clone()));
            if let Some(mid) = &cb.msg_id {
                obj.insert("msgId".to_owned(), Value::String(mid.clone()));
            }
        }
    }
    push_channel_event(hub, owner_id, "translate", task_id, frame);
}

async fn spawn_translate_background_task(
    routes: &NativeRoutes,
    owner_id: i64,
    tenant: String,
    source_text: String,
    target_lang: String,
    source_lang: String,
    conv_binding: Option<ConvTranslateBinding>,
) -> String {
    let task_id = format!(
        "tr_{}",
        random_hex(8).unwrap_or_else(|_| format!("{}", now_millis()))
    );
    let mut abort_rx =
        register_translate_task(routes, owner_id, tenant.clone(), task_id.clone()).await;
    let bg_routes = routes.clone_for_background(
        routes.store_arc(),
        routes.data_dir(),
        routes.task_execution().cloned(),
    );
    let hub = routes.push_hub().cloned();
    let tid = task_id.clone();

    crate::spawn_task(async move {
        let (masked_full, segments, has_translatable) = extract_notranslate_segments(&source_text);

        if !has_translatable {
            let final_text = restore_notranslate_segments(&masked_full, &segments);
            let model = "passthrough".to_owned();
            if let Some(ref binding) = conv_binding {
                persist_turn_translation(
                    &bg_routes,
                    owner_id,
                    &tid,
                    binding,
                    &final_text,
                    &target_lang,
                    &model,
                )
                .await;
            }
            finish_translate_task(
                &bg_routes,
                owner_id,
                &tenant,
                &tid,
                TranslateTaskOutcome::Done {
                    translated: final_text,
                    model: model.clone(),
                    usage: TranslationUsage::default(),
                },
            )
            .await;
            push_translate_frame(
                hub.as_ref(),
                owner_id,
                &tid,
                conv_binding.as_ref(),
                json!({
                    "type": "done",
                    "status": "done",
                    "model": model,
                }),
            );
            return;
        }

        let mt_cfg = load_mt_provider_config(&bg_routes.config_dir()).await;
        let chunks = chunk_text_for_translation(&masked_full, TRANSLATE_CHUNK_MAX_CHARS);
        let total_chunks = chunks.len();
        let mut accumulated_masked = String::new();
        let mut used_model = String::new();
        let mut total_usage = TranslationUsage::default();

        for (idx, (chunk, sep_before)) in chunks.into_iter().enumerate() {
            if *abort_rx.borrow() {
                finish_translate_task(
                    &bg_routes,
                    owner_id,
                    &tenant,
                    &tid,
                    TranslateTaskOutcome::Aborted,
                )
                .await;
                push_translate_frame(
                    hub.as_ref(),
                    owner_id,
                    &tid,
                    conv_binding.as_ref(),
                    json!({ "type": "aborted", "status": "aborted" }),
                );
                return;
            }

            let step = tokio::select! {
                biased;
                _ = abort_rx.wait_for(|v| *v) => None,
                res = translate_chunk(
                    &bg_routes,
                    owner_id,
                    &tenant,
                    &chunk,
                    &target_lang,
                    &source_lang,
                    mt_cfg.as_ref(),
                ) => Some(res),
            };

            let Some(res) = step else {
                finish_translate_task(
                    &bg_routes,
                    owner_id,
                    &tenant,
                    &tid,
                    TranslateTaskOutcome::Aborted,
                )
                .await;
                push_translate_frame(
                    hub.as_ref(),
                    owner_id,
                    &tid,
                    conv_binding.as_ref(),
                    json!({ "type": "aborted", "status": "aborted" }),
                );
                return;
            };

            match res {
                Ok((translated_chunk, model, chunk_usage)) => {
                    accumulated_masked.push_str(sep_before);
                    accumulated_masked.push_str(&translated_chunk);
                    used_model = model;
                    total_usage.accumulate(&chunk_usage);
                    let partial_restored =
                        restore_notranslate_segments(&accumulated_masked, &segments);
                    let status_msg = if total_chunks > 1 {
                        format!("Translating ({}/{total_chunks})…", idx + 1)
                    } else {
                        "Translating…".to_owned()
                    };
                    update_translate_task_partial(
                        &bg_routes,
                        owner_id,
                        &tenant,
                        &tid,
                        partial_restored.clone(),
                        used_model.clone(),
                        status_msg.clone(),
                    )
                    .await;
                    if idx + 1 < total_chunks {
                        push_translate_frame(
                            hub.as_ref(),
                            owner_id,
                            &tid,
                            conv_binding.as_ref(),
                            json!({
                                "type": "running",
                                "status": "running",
                                "partial": partial_restored,
                                "statusMessage": status_msg,
                            }),
                        );
                    }
                }
                Err(err) => {
                    let msg = err.message().to_owned();
                    finish_translate_task(
                        &bg_routes,
                        owner_id,
                        &tenant,
                        &tid,
                        TranslateTaskOutcome::Error(msg.clone()),
                    )
                    .await;
                    push_translate_frame(
                        hub.as_ref(),
                        owner_id,
                        &tid,
                        conv_binding.as_ref(),
                        json!({
                            "type": "error",
                            "status": "error",
                            "error": msg,
                        }),
                    );
                    return;
                }
            }
        }

        if *abort_rx.borrow() {
            finish_translate_task(
                &bg_routes,
                owner_id,
                &tenant,
                &tid,
                TranslateTaskOutcome::Aborted,
            )
            .await;
            push_translate_frame(
                hub.as_ref(),
                owner_id,
                &tid,
                conv_binding.as_ref(),
                json!({ "type": "aborted", "status": "aborted" }),
            );
            return;
        }

        persist_translation_usage(&bg_routes, owner_id, &tid, &used_model, &total_usage).await;
        let final_text = restore_notranslate_segments(&accumulated_masked, &segments);
        if let Some(ref binding) = conv_binding {
            persist_turn_translation(
                &bg_routes,
                owner_id,
                &tid,
                binding,
                &final_text,
                &target_lang,
                &used_model,
            )
            .await;
        }
        finish_translate_task(
            &bg_routes,
            owner_id,
            &tenant,
            &tid,
            TranslateTaskOutcome::Done {
                translated: final_text,
                model: used_model.clone(),
                usage: total_usage.clone(),
            },
        )
        .await;
        let mut done_frame = json!({
            "type": "done",
            "status": "done",
            "model": used_model,
        });
        if total_usage.is_non_zero() {
            if let Some(obj) = done_frame.as_object_mut() {
                obj.insert("usage".to_owned(), total_usage.to_json());
            }
        }
        push_translate_frame(
            hub.as_ref(),
            owner_id,
            &tid,
            conv_binding.as_ref(),
            done_frame,
        );
    });

    task_id
}

// ── Native search helpers (`tofu_search_native`) ────────────────────────

async fn load_search_runtime_config(
    routes: &NativeRoutes,
    max_chars_per_page: Option<usize>,
) -> Result<RuntimeConfig, String> {
    let mut cfg = RuntimeConfig::from_env();
    // Always enforce SSRF / private-address blocking for agent search routes.
    cfg.safety.block_private_addresses = true;
    if let Some(mc) = max_chars_per_page {
        cfg.max_chars = mc;
    }

    let cfg_path = routes.config_dir().join("server_config.json");
    match crate::spawn_blocking(move || {
        read_regular_nofollow_to_string_bounded(&cfg_path, crate::MAX_NATIVE_JSON_BODY_BYTES)
    })
    .await
    .map_err(|err| format!("Failed to read server_config.json: {err}"))?
    {
        Ok(raw) if !raw.trim().is_empty() => {
            let parsed =
                json_lite::parse(&raw).map_err(|e| format!("Invalid server_config.json: {e}"))?;
            cfg.safety.skip_domains = strict_saved_skip_domains(&parsed)?;
            cfg.safety.fetch_skip_domains = saved_fetch_skip_domains(parsed.get("search"));
        }
        Ok(_) | Err(BoundedReadError::NotFound) => {}
        Err(err) => {
            return Err(format!("Failed to read server_config.json: {err}"));
        }
    }

    Ok(cfg)
}

fn search_candidate_to_json(c: &SearchCandidate) -> Value {
    let mut obj = Map::new();
    obj.insert("title".to_owned(), Value::String(c.title.clone()));
    obj.insert("url".to_owned(), Value::String(c.url.clone()));
    obj.insert("snippet".to_owned(), Value::String(c.snippet.clone()));
    obj.insert("source".to_owned(), Value::String(c.source.clone()));
    if !c.sources.is_empty() {
        obj.insert("sources".to_owned(), json!(c.sources));
    }
    if !c.full_content.is_empty() {
        obj.insert("content".to_owned(), Value::String(c.full_content.clone()));
        obj.insert(
            "full_content".to_owned(),
            Value::String(c.full_content.clone()),
        );
    }
    if !c.published_date.is_empty() {
        obj.insert(
            "published_date".to_owned(),
            Value::String(c.published_date.clone()),
        );
    } else if !c.publish_date.is_empty() {
        obj.insert(
            "published_date".to_owned(),
            Value::String(c.publish_date.clone()),
        );
    }
    if !c.fetch_status.is_empty() {
        obj.insert(
            "fetch_status".to_owned(),
            Value::String(c.fetch_status.clone()),
        );
    }
    if !c.relevance.is_empty() {
        obj.insert("relevance".to_owned(), Value::String(c.relevance.clone()));
    }
    obj.insert("engine_count".to_owned(), Value::from(c.engine_count));
    obj.insert("rrf_score".to_owned(), Value::from(c.rrf_score));
    Value::Object(obj)
}

fn search_diagnostics_to_json(d: &SearchDiagnostics) -> Value {
    json!({
        "reason": d.reason,
        "reason_detail": d.reason_detail,
        "engine_ok": d.engine_ok,
        "engine_empty": d.engine_empty,
        "engine_errors": d.engine_errors,
        "engine_unavailable": d.engine_unavailable,
        "engine_warnings": d.engine_warnings,
        "constraint_rejected": d.constraint_rejected,
        "weak_match_count": d.weak_match_count,
        "fallback_attempts": d.fallback_attempts,
        "unverified_count": d.unverified_count,
        "deadline_hit": d.deadline_hit,
    })
}

// ── Route matching & HTTP handlers ──────────────────────────────────────

enum TranslateAgentsRoute {
    TranslateSync,
    TranslateStart,
    TranslatePoll(String),
    TranslatePollBatch,
    TranslateAbort(String),
    TranslateMtTest,
    AgentsTranslateStart,
    AgentsTranslatePoll(String),
    AgentsTranslatePollBatch,
    AgentsBrowserFetch,
    AgentsImageGen,
    AgentsSearch,
    AgentsSearchAsync,
    AgentsPaperReport,
    AgentsPaperTranslate,
}

fn match_route(method: &Method, path: &str) -> Option<TranslateAgentsRoute> {
    match (method, path) {
        (&Method::POST, "/api/v4/translate") => Some(TranslateAgentsRoute::TranslateSync),
        (&Method::POST, "/api/v4/translate/start") => Some(TranslateAgentsRoute::TranslateStart),
        (&Method::POST, "/api/v4/translate/poll-batch") => {
            Some(TranslateAgentsRoute::TranslatePollBatch)
        }
        (&Method::POST, "/api/v4/translate/mt-test") => Some(TranslateAgentsRoute::TranslateMtTest),
        (&Method::POST, "/api/v4/agents/translate") => {
            Some(TranslateAgentsRoute::AgentsTranslateStart)
        }
        (&Method::POST, "/api/v4/agents/translate/poll/batch") => {
            Some(TranslateAgentsRoute::AgentsTranslatePollBatch)
        }
        (&Method::POST, "/api/v4/agents/browser/fetch") => {
            Some(TranslateAgentsRoute::AgentsBrowserFetch)
        }
        (&Method::POST, "/api/v4/agents/image-gen") => Some(TranslateAgentsRoute::AgentsImageGen),
        (&Method::POST, "/api/v4/agents/search") => Some(TranslateAgentsRoute::AgentsSearch),
        (&Method::POST, "/api/v4/agents/search/async") => {
            Some(TranslateAgentsRoute::AgentsSearchAsync)
        }
        (&Method::POST, "/api/v4/agents/paper/report") => {
            Some(TranslateAgentsRoute::AgentsPaperReport)
        }
        (&Method::POST, "/api/v4/agents/paper/translate") => {
            Some(TranslateAgentsRoute::AgentsPaperTranslate)
        }
        (&Method::GET | &Method::HEAD, _) => {
            if let Some(raw_id) = path.strip_prefix("/api/v4/translate/poll/") {
                if !raw_id.is_empty() && !raw_id.contains('/') {
                    let task_id = percent_decode_segment(raw_id)?;
                    return Some(TranslateAgentsRoute::TranslatePoll(task_id));
                }
            }
            if let Some(raw_id) = path.strip_prefix("/api/v4/agents/translate/poll/") {
                if !raw_id.is_empty() && !raw_id.contains('/') {
                    let task_id = percent_decode_segment(raw_id)?;
                    return Some(TranslateAgentsRoute::AgentsTranslatePoll(task_id));
                }
            }
            None
        }
        (&Method::POST, _) => {
            if let Some(raw_id) = path.strip_prefix("/api/v4/translate/abort/") {
                if !raw_id.is_empty() && !raw_id.contains('/') {
                    let task_id = percent_decode_segment(raw_id)?;
                    return Some(TranslateAgentsRoute::TranslateAbort(task_id));
                }
            }
            None
        }
        _ => None,
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    !matches!(method, &Method::GET | &Method::HEAD) && match_route(method, path).is_some()
}

fn require_scope_opt(
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    scope: Option<&str>,
    request_id: &str,
) -> Result<i64, Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Err(v4_unauthorized(method, path, request_id));
    };
    if let Some(sc) = scope {
        if !principal.is_some_and(|p| p.has_scope(sc)) {
            return Err(v4_forbidden(
                method,
                &format!("Missing required scope: {sc}"),
                path,
                request_id,
            ));
        }
    }
    Ok(owner)
}

fn raw_json_status(
    method: &Method,
    status: StatusCode,
    payload: &Value,
    _request_id: &str,
) -> Response<BoxBody> {
    let bytes = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    json_bytes_response(method, status, bytes, Some("no-store"), &[])
}

#[allow(clippy::too_many_arguments)]
async fn handle_poll_batch_inner(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let parsed = match parse_json_body(body, headers, false, false, Some(&["taskIds"])) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let task_ids = match parsed.get("taskIds") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => arr.clone(),
        _ => {
            return Some(v4_bad_request(
                method,
                "taskIds must be an array",
                path,
                request_id,
            ));
        }
    };
    let items = poll_translate_batch(routes, owner, tenant, &task_ids).await;
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({ "items": items }),
        request_id,
    ))
}

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let route = match_route(method, path)?;
    match route {
        TranslateAgentsRoute::TranslatePoll(task_id) => {
            let owner = match require_scope_opt(method, path, principal, None, request_id) {
                Ok(o) => o,
                Err(r) => return Some(r),
            };
            let tenant = tenant_id_str(principal);
            match get_translate_task(routes, owner, &tenant, &task_id).await {
                Some(payload) => Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &payload,
                    request_id,
                )),
                None => Some(raw_json_status(
                    method,
                    StatusCode::NOT_FOUND,
                    &json!({ "error": "Task not found", "status": "not_found" }),
                    request_id,
                )),
            }
        }
        TranslateAgentsRoute::AgentsTranslatePoll(task_id) => {
            let owner = match require_scope_opt(
                method,
                path,
                principal,
                Some("agents:translate"),
                request_id,
            ) {
                Ok(o) => o,
                Err(r) => return Some(r),
            };
            let tenant = tenant_id_str(principal);
            match get_translate_task(routes, owner, &tenant, &task_id).await {
                Some(payload) => Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &payload,
                    request_id,
                )),
                None => Some(raw_json_status(
                    method,
                    StatusCode::NOT_FOUND,
                    &json!({ "error": "Task not found", "status": "not_found" }),
                    request_id,
                )),
            }
        }
        TranslateAgentsRoute::TranslatePollBatch => {
            let owner = match require_scope_opt(method, path, principal, None, request_id) {
                Ok(o) => o,
                Err(r) => return Some(r),
            };
            let tenant = tenant_id_str(principal);
            handle_poll_batch_inner(
                routes, owner, &tenant, method, path, headers, body, request_id,
            )
            .await
        }
        TranslateAgentsRoute::AgentsTranslatePollBatch => {
            let owner = match require_scope_opt(
                method,
                path,
                principal,
                Some("agents:translate"),
                request_id,
            ) {
                Ok(o) => o,
                Err(r) => return Some(r),
            };
            let tenant = tenant_id_str(principal);
            handle_poll_batch_inner(
                routes, owner, &tenant, method, path, headers, body, request_id,
            )
            .await
        }
        TranslateAgentsRoute::TranslateAbort(task_id) => {
            let owner = match require_scope_opt(method, path, principal, None, request_id) {
                Ok(o) => o,
                Err(r) => return Some(r),
            };
            let tenant = tenant_id_str(principal);
            if abort_translate_task(routes, owner, &tenant, &task_id).await {
                Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "aborted": true,
                        "taskId": task_id,
                        "status": "aborted",
                    }),
                    request_id,
                ))
            } else {
                Some(v4_not_found(method, "Task not found", path, request_id))
            }
        }
        TranslateAgentsRoute::TranslateSync => {
            let owner = match require_scope_opt(method, path, principal, None, request_id) {
                Ok(o) => o,
                Err(r) => return Some(r),
            };
            let parsed = match parse_json_body(body, headers, false, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let text = parsed
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if text.is_empty() {
                return Some(v4_bad_request(method, "No text", path, request_id));
            }
            let char_len = text.chars().count();
            if char_len > SYNC_TRANSLATE_MAX_CHARS {
                return Some(v4_json_response(
                    method,
                    StatusCode::PAYLOAD_TOO_LARGE,
                    &json!({
                        "error": format!("Text too long for sync ({char_len} > {SYNC_TRANSLATE_MAX_CHARS}). Use /api/v4/translate/start."),
                        "useAsync": true,
                    }),
                    request_id,
                ));
            }
            let target_lang = parsed
                .get("targetLang")
                .or_else(|| parsed.get("target_lang"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("English");
            let source_lang = parsed
                .get("sourceLang")
                .or_else(|| parsed.get("source_lang"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");

            let (masked, segments, has_translatable) = extract_notranslate_segments(text);
            if !has_translatable {
                let restored = restore_notranslate_segments(&masked, &segments);
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({ "translated": restored, "model": "passthrough" }),
                    request_id,
                ));
            }

            let tenant = tenant_id_str(principal);
            let mt_cfg = load_mt_provider_config(&routes.config_dir()).await;
            match translate_chunk(
                routes,
                owner,
                &tenant,
                &masked,
                target_lang,
                source_lang,
                mt_cfg.as_ref(),
            )
            .await
            {
                Ok((translated_masked, model_name, usage)) => {
                    persist_translation_usage(routes, owner, request_id, &model_name, &usage).await;
                    let out = restore_notranslate_segments(&translated_masked, &segments);
                    let mut resp_body = json!({ "translated": out, "model": model_name });
                    if usage.is_non_zero() {
                        if let Some(obj) = resp_body.as_object_mut() {
                            obj.insert("usage".to_owned(), usage.to_json());
                        }
                    }
                    Some(v4_json_response(
                        method,
                        StatusCode::OK,
                        &resp_body,
                        request_id,
                    ))
                }
                Err(err) => Some(translate_error_response(method, &err, path, request_id)),
            }
        }
        TranslateAgentsRoute::TranslateStart => {
            let owner = match require_scope_opt(method, path, principal, None, request_id) {
                Ok(o) => o,
                Err(r) => return Some(r),
            };
            let parsed = match parse_json_body(body, headers, false, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let conv_id = parsed
                .get("convId")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let turn_id = parsed
                .get("turnId")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let field = parsed
                .get("field")
                .and_then(Value::as_str)
                .unwrap_or("translatedContent");
            if conv_id.is_empty() != turn_id.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "Conversation-bound translation requires convId and turnId",
                    path,
                    request_id,
                ));
            }
            if !matches!(field, "translatedContent" | "content") {
                return Some(v4_bad_request(
                    method,
                    "Unsupported translation field",
                    path,
                    request_id,
                ));
            }
            let target_lang = parsed
                .get("targetLang")
                .or_else(|| parsed.get("target_lang"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("English")
                .to_owned();
            let source_lang = parsed
                .get("sourceLang")
                .or_else(|| parsed.get("source_lang"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_owned();
            let msg_id = parsed
                .get("msgId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let provided_text = parsed
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");

            let (source_text, conv_binding) = if !conv_id.is_empty() {
                let mut tq = Map::new();
                tq.insert(
                    "conversation_id".to_owned(),
                    Value::String(conv_id.to_owned()),
                );
                tq.insert("turn_id".to_owned(), Value::String(turn_id.to_owned()));
                tq.insert("user_id".to_owned(), Value::from(owner));
                let turn_val = match routes.query("turn.get", tq).await {
                    Ok(Value::Null) => {
                        return Some(v4_not_found(method, "Turn not found", path, request_id));
                    }
                    Ok(v) => v,
                    Err(err) => {
                        return Some(v4_storage_problem(method, &err, path, request_id, false));
                    }
                };
                let turn_obj = turn_val.as_object();
                let projection = turn_obj
                    .and_then(|o| o.get("projection"))
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let expected_rev = turn_obj
                    .and_then(|o| {
                        o.get("projectionRevision")
                            .or_else(|| o.get("projection_revision"))
                    })
                    .and_then(is_strict_int)
                    .unwrap_or(0);
                let resolved_text = if !provided_text.is_empty() {
                    provided_text.to_owned()
                } else {
                    projection
                        .get("content")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("")
                        .to_owned()
                };
                if resolved_text.is_empty() {
                    return Some(v4_bad_request(method, "No text", path, request_id));
                }
                (
                    resolved_text,
                    Some(ConvTranslateBinding {
                        conv_id: conv_id.to_owned(),
                        turn_id: turn_id.to_owned(),
                        field: field.to_owned(),
                        msg_id,
                        expected_projection_revision: expected_rev,
                        initial_projection: projection,
                    }),
                )
            } else {
                if provided_text.is_empty() {
                    return Some(v4_bad_request(method, "No text", path, request_id));
                }
                (provided_text.to_owned(), None)
            };

            let tenant = tenant_id_str(principal);
            let task_id = spawn_translate_background_task(
                routes,
                owner,
                tenant,
                source_text,
                target_lang,
                source_lang,
                conv_binding,
            )
            .await;
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({ "taskId": task_id, "status": "running" }),
                request_id,
            ))
        }
        TranslateAgentsRoute::TranslateMtTest => {
            if let Err(r) = require_scope_opt(method, path, principal, None, request_id) {
                return Some(r);
            }
            let parsed = match parse_json_body(
                body,
                headers,
                false,
                false,
                Some(&["mt_config", "source", "target", "text"]),
            ) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let mt_cfg = match parsed.get("mt_config") {
                None | Some(Value::Null) => Map::new(),
                Some(Value::Object(o)) => o.clone(),
                _ => {
                    return Some(v4_bad_request(
                        method,
                        "mt_config must be an object",
                        path,
                        request_id,
                    ));
                }
            };
            let api_key = mt_cfg
                .get("api_key")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if api_key.is_empty() {
                return Some(raw_json_status(
                    method,
                    StatusCode::OK,
                    &json!({ "ok": false, "error": "API Key 未填写" }),
                    request_id,
                ));
            }
            let app_id = mt_cfg
                .get("app_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let api_url = mt_cfg
                .get("api_url")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let source = parsed
                .get("source")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("en");
            let target = parsed
                .get("target")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("zh");
            let text = parsed
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Hello, world!");

            match niutrans_translate(api_url, api_key, app_id, text, source, target).await {
                Ok(translated) => Some(raw_json_status(
                    method,
                    StatusCode::OK,
                    &json!({ "ok": true, "translated": translated }),
                    request_id,
                )),
                Err((_, msg)) => Some(raw_json_status(
                    method,
                    StatusCode::OK,
                    &json!({ "ok": false, "error": msg }),
                    request_id,
                )),
            }
        }
        TranslateAgentsRoute::AgentsTranslateStart => {
            let owner = match require_scope_opt(
                method,
                path,
                principal,
                Some("agents:translate"),
                request_id,
            ) {
                Ok(o) => o,
                Err(r) => return Some(r),
            };
            let parsed = match parse_json_body(
                body,
                headers,
                false,
                false,
                Some(&["text", "source_lang", "target_lang", "model"]),
            ) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            if parsed.contains_key("model") {
                return Some(v4_bad_request(
                    method,
                    "Per-request model overrides are not supported; translation uses the configured provider policy",
                    path,
                    request_id,
                ));
            }
            let text = parsed
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if text.is_empty() {
                return Some(v4_bad_request(method, "text is required", path, request_id));
            }
            let source_lang = parsed
                .get("source_lang")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_owned();
            let target_lang = parsed
                .get("target_lang")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("English")
                .to_owned();
            let tenant = tenant_id_str(principal);
            let task_id = spawn_translate_background_task(
                routes,
                owner,
                tenant,
                text.to_owned(),
                target_lang,
                source_lang,
                None,
            )
            .await;
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "task_id": task_id,
                    "taskId": task_id,
                    "status": "running",
                }),
                request_id,
            ))
        }
        TranslateAgentsRoute::AgentsBrowserFetch => {
            if let Err(r) =
                require_scope_opt(method, path, principal, Some("agents:browser"), request_id)
            {
                return Some(r);
            }
            let parsed = match parse_json_body(body, headers, false, false, Some(&["url"])) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let url = parsed
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if url.is_empty() || url.chars().count() > 2000 {
                return Some(v4_bad_request(method, "url is required", path, request_id));
            }
            if let Err(err) = validate_public_fetch_url_async(url, None).await {
                return Some(v4_bad_request(method, &err, path, request_id));
            }
            let fetch_headers = vec![
                (
                    "User-Agent".to_owned(),
                    "Mozilla/5.0 (compatible; TofuAgent/1.0)".to_owned(),
                ),
                (
                    "Accept".to_owned(),
                    "text/html,application/xhtml+xml,text/plain,application/json;q=0.9,*/*;q=0.5"
                        .to_owned(),
                ),
            ];
            let resp = match request_bytes(
                "GET",
                url,
                &fetch_headers,
                None,
                30,
                true,
                MAX_BROWSER_FETCH_BYTES,
            )
            .await
            {
                Ok(r) => r,
                Err(e) => {
                    let status = if e.timed_out {
                        StatusCode::GATEWAY_TIMEOUT
                    } else {
                        StatusCode::BAD_GATEWAY
                    };
                    return Some(v4_status_problem(
                        method, status, &e.detail, path, request_id,
                    ));
                }
            };
            if !(200..300).contains(&resp.status) {
                return Some(v4_status_problem(
                    method,
                    StatusCode::BAD_GATEWAY,
                    &format!("Upstream fetch returned HTTP {}", resp.status),
                    path,
                    request_id,
                ));
            }
            let content_type = resp
                .headers
                .get("content-type")
                .map(|s| {
                    s.split(';')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase()
                })
                .unwrap_or_default();
            let raw_str = String::from_utf8_lossy(&resp.body);
            let extracted = if content_type == "text/plain"
                || content_type == "application/json"
                || content_type.ends_with("+json")
            {
                raw_str.into_owned()
            } else {
                let parsed_html = tofu_browser::content::parse_html(&raw_str);
                tofu_browser::content::clean_text(&parsed_html.parts)
            };
            let text = truncate_chars(&extracted, MAX_BROWSER_FETCH_CHARS);
            let length = text.chars().count();
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "url": url,
                    "text": text,
                    "length": length,
                }),
                request_id,
            ))
        }
        TranslateAgentsRoute::AgentsImageGen => {
            let owner = match require_scope_opt(
                method,
                path,
                principal,
                Some("agents:image"),
                request_id,
            ) {
                Ok(o) => o,
                Err(r) => return Some(r),
            };
            let parsed = match parse_json_body(
                body,
                headers,
                false,
                false,
                Some(&[
                    "aspect_ratio",
                    "model",
                    "prompt",
                    "provider_id",
                    "resolution",
                    "size",
                ]),
            ) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let prompt = parsed
                .get("prompt")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if prompt.is_empty() || prompt.chars().count() > 4000 {
                return Some(v4_bad_request(
                    method,
                    "prompt is required",
                    path,
                    request_id,
                ));
            }
            let tenant = tenant_id_str(principal);
            Some(
                generate_image_for_owner(routes, owner, &tenant, &parsed, method, path, request_id)
                    .await,
            )
        }
        TranslateAgentsRoute::AgentsSearch | TranslateAgentsRoute::AgentsSearchAsync => {
            let is_async = matches!(route, TranslateAgentsRoute::AgentsSearchAsync);
            let owner =
                match require_scope_opt(method, path, principal, Some("agents:search"), request_id)
                {
                    Ok(o) => o,
                    Err(r) => return Some(r),
                };
            let parsed = match parse_json_body(
                body,
                headers,
                false,
                false,
                Some(&[
                    "engines",
                    "fetch_pages",
                    "filter",
                    "freshness",
                    "max_chars_per_page",
                    "max_results",
                    "query",
                    "rerank",
                    "user_question",
                ]),
            ) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let q = parsed
                .get("query")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if q.is_empty() || q.chars().count() > 500 {
                return Some(v4_bad_request(
                    method,
                    "query is required",
                    path,
                    request_id,
                ));
            }
            let max_results = match parsed.get("max_results").filter(|v| !v.is_null()) {
                None => 6usize,
                Some(mr) => match is_strict_int(mr).filter(|v| (1..=50).contains(v)) {
                    Some(v) => v as usize,
                    None => {
                        return Some(v4_bad_request(
                            method,
                            "max_results must be between 1 and 50",
                            path,
                            request_id,
                        ));
                    }
                },
            };
            let max_chars_per_page = match parsed.get("max_chars_per_page").filter(|v| !v.is_null())
            {
                None => None,
                Some(mc) => match is_strict_int(mc).filter(|v| (1000..=200_000).contains(v)) {
                    Some(v) => Some(v as usize),
                    None => {
                        return Some(v4_bad_request(
                            method,
                            "max_chars_per_page must be between 1000 and 200000",
                            path,
                            request_id,
                        ));
                    }
                },
            };
            let freshness = parsed
                .get("freshness")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_owned();
            let fetch_pages = parsed
                .get("fetch_pages")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let engines = match parsed.get("engines").filter(|v| !v.is_null()) {
                None => Vec::new(),
                Some(Value::Array(arr)) => {
                    let mut out = Vec::with_capacity(arr.len());
                    for item in arr {
                        let Some(s) = item.as_str() else {
                            return Some(v4_bad_request(
                                method,
                                "engines must be an array of strings",
                                path,
                                request_id,
                            ));
                        };
                        let trimmed = s.trim();
                        if !trimmed.is_empty() {
                            out.push(trimmed.to_owned());
                        }
                    }
                    out
                }
                _ => {
                    return Some(v4_bad_request(
                        method,
                        "engines must be an array of strings",
                        path,
                        request_id,
                    ));
                }
            };

            let cfg = match load_search_runtime_config(routes, max_chars_per_page).await {
                Ok(c) => c,
                Err(msg) => return Some(v4_internal_error(method, &msg, path, request_id)),
            };
            let runtime = match SearchRuntime::new(cfg) {
                Ok(rt) => rt,
                Err(msg) => return Some(v4_internal_error(method, &msg, path, request_id)),
            };
            let search_req = SearchRequest {
                query: q.to_owned(),
                max_results,
                freshness,
                fetch_pages,
                content_budget_chars: Some(max_chars_per_page.unwrap_or(18_000)),
                fetch_tool_name: "fetch_page".to_owned(),
                engines,
            };

            if !is_async {
                let resp = runtime.web_search(&search_req).await;
                let results: Vec<Value> =
                    resp.results.iter().map(search_candidate_to_json).collect();
                let count = results.len();
                let diagnostics = search_diagnostics_to_json(&resp.diagnostics);
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "query": q,
                        "results": results,
                        "count": count,
                        "diagnostics": diagnostics,
                        "formatted": resp.formatted,
                    }),
                    request_id,
                ));
            }

            let task_id = format!(
                "search_{}",
                random_hex(8).unwrap_or_else(|_| format!("{}", now_millis()))
            );
            let mut journal = TaskJournal::new(
                routes.store_arc(),
                owner,
                &task_id,
                None,
                "tofu-search-native",
                &[json!({ "role": "user", "content": q })],
            );
            journal.set_metadata("kind", json!("search"));
            journal.set_metadata("query", json!(q));
            let journal_active = journal
                .checkpoint("running", json!({ "kind": "search", "query": q }))
                .await
                .is_ok();
            let hub = routes.push_hub().cloned();
            let tid = task_id.clone();
            let query_owned = q.to_owned();

            crate::spawn_task(async move {
                push_channel_event(
                    hub.as_ref(),
                    owner,
                    "search",
                    &tid,
                    json!({
                        "type": "progress",
                        "status": "running",
                        "query": query_owned,
                    }),
                );
                let resp = runtime.web_search(&search_req).await;
                let results: Vec<Value> =
                    resp.results.iter().map(search_candidate_to_json).collect();
                let count = results.len();
                let diagnostics = search_diagnostics_to_json(&resp.diagnostics);
                let all_engines_failed = results.is_empty()
                    && resp.diagnostics.engine_ok.is_empty()
                    && !resp.diagnostics.engine_errors.is_empty();
                if all_engines_failed {
                    let err_detail = if !resp.diagnostics.reason_detail.is_empty() {
                        resp.diagnostics.reason_detail.clone()
                    } else if !resp.diagnostics.reason.is_empty() {
                        resp.diagnostics.reason.clone()
                    } else {
                        "All search engines failed".to_owned()
                    };
                    if journal_active {
                        let _ = journal
                            .checkpoint(
                                "error",
                                json!({
                                    "error": err_detail,
                                    "query": query_owned,
                                    "diagnostics": diagnostics,
                                }),
                            )
                            .await;
                    }
                    push_channel_event(
                        hub.as_ref(),
                        owner,
                        "search",
                        &tid,
                        json!({
                            "type": "error",
                            "status": "error",
                            "error": err_detail,
                            "query": query_owned,
                            "diagnostics": diagnostics,
                        }),
                    );
                } else {
                    let payload = json!({
                        "query": query_owned,
                        "results": results,
                        "count": count,
                        "diagnostics": diagnostics,
                        "formatted": resp.formatted,
                    });
                    if journal_active {
                        let content_str = serde_json::to_string(&payload).unwrap_or_default();
                        let _ = journal
                            .checkpoint(
                                "done",
                                json!({
                                    "content": content_str,
                                    "query": query_owned,
                                    "count": count,
                                    "diagnostics": diagnostics,
                                }),
                            )
                            .await;
                    }
                    push_channel_event(
                        hub.as_ref(),
                        owner,
                        "search",
                        &tid,
                        json!({
                            "type": "done",
                            "status": "done",
                            "query": query_owned,
                            "results": results,
                            "count": count,
                            "diagnostics": diagnostics,
                        }),
                    );
                }
            });

            Some(v4_json_response(
                method,
                StatusCode::ACCEPTED,
                &json!({ "task_id": task_id, "status": "running" }),
                request_id,
            ))
        }
        TranslateAgentsRoute::AgentsPaperReport | TranslateAgentsRoute::AgentsPaperTranslate => {
            let is_report = matches!(route, TranslateAgentsRoute::AgentsPaperReport);
            let owner = match require_scope_opt(
                method,
                path,
                principal,
                Some("agents:paper"),
                request_id,
            ) {
                Ok(o) => o,
                Err(r) => return Some(r),
            };
            let parsed = match parse_json_body(body, headers, false, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            if parsed.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "paper identifier or source is required",
                    path,
                    request_id,
                ));
            }
            let tenant = tenant_id_str(principal);
            if is_report {
                Some(
                    start_paper_report_task(
                        routes, owner, tenant, &parsed, method, path, request_id,
                    )
                    .await,
                )
            } else {
                Some(
                    start_paper_translate_task(
                        routes, owner, tenant, &parsed, method, path, request_id,
                    )
                    .await,
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use http::header::CONTENT_TYPE;
    use http_body_util::BodyExt;

    struct DummyStore {
        records: Mutex<BTreeMap<(String, String), Value>>,
        routing_doc: Mutex<Option<Value>>,
    }

    impl DummyStore {
        fn new() -> Self {
            Self {
                records: Mutex::new(BTreeMap::new()),
                routing_doc: Mutex::new(None),
            }
        }
    }

    impl ApiStoragePort for DummyStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            let guard = self.records.lock().unwrap();
            match operation {
                "record.get" => {
                    let ns = payload["namespace"].as_str().unwrap_or_default().to_owned();
                    let key = payload["key"].as_str().unwrap_or_default().to_owned();
                    Ok(guard
                        .get(&(ns, key))
                        .map(|v| json!({ "value": v, "version": 1 }))
                        .unwrap_or(Value::Null))
                }
                "model_routing.get" => Ok(self
                    .routing_doc
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|doc| json!({ "document": doc, "revision": 1 }))
                    .unwrap_or(Value::Null)),
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            let mut guard = self.records.lock().unwrap();
            match operation {
                "record.put" => {
                    let ns = payload["namespace"].as_str().unwrap_or_default().to_owned();
                    let key = payload["key"].as_str().unwrap_or_default().to_owned();
                    guard.insert((ns, key), payload["value"].clone());
                    Ok(json!({ "ok": true, "version": 1 }))
                }
                "record.delete" => {
                    let ns = payload["namespace"].as_str().unwrap_or_default().to_owned();
                    let key = payload["key"].as_str().unwrap_or_default().to_owned();
                    guard.remove(&(ns, key));
                    Ok(json!({ "ok": true }))
                }
                _ => Ok(json!({ "ok": true })),
            }
        }
    }

    fn test_principal(owner: i64, tenant: &str, scopes: &[&str]) -> AuthContext {
        AuthContext {
            key_id: format!("test-key-{owner}"),
            name: "test".to_owned(),
            scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner),
            account_user_id: owner.to_string(),
            tenant_id: Some(tenant.to_owned()),
        }
    }

    #[test]
    fn md5_matches_rfc1321_test_vectors() {
        let vectors: &[(&[u8], &str)] = &[
            (b"", "d41d8cd98f00b204e9800998ecf8427e"),
            (b"a", "0cc175b9c0f1b6a831c399e269772661"),
            (b"abc", "900150983cd24fb0d6963f7d28e17f72"),
            (b"message digest", "f96b697d7cb7938d525a2f31aaf161d0"),
            (
                b"abcdefghijklmnopqrstuvwxyz",
                "c3fcd3d76192e4007dfb496cca67e13b",
            ),
            (
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789",
                "d174ab98d277d9f5a5611c2c9f419d9f",
            ),
            (
                b"12345678901234567890123456789012345678901234567890123456789012345678901234567890",
                "57edf4a22be3c955ac49da2e2107b67a",
            ),
        ];
        for (input, expected) in vectors {
            assert_eq!(md5_hex(input), *expected);
        }
        // Verify NiuTrans v2 sorted-key signing determinism.
        let sig = niutrans_v2_sign(
            "app123",
            "secret456",
            "en",
            "zh",
            "Hello 世界",
            "1700000000",
        );
        let expected = md5_hex(
            "apikey=secret456&appId=app123&from=en&srcText=Hello 世界&timestamp=1700000000&to=zh"
                .as_bytes(),
        );
        assert_eq!(sig, expected);
        assert_eq!(sig.len(), 32);
    }

    #[test]
    fn notranslate_placeholder_roundtrip_handles_chinese_and_passthrough() {
        let src = "Please translate this: <notranslate>保留这段中文测试</notranslate> and <nt>API_KEY_42</nt> plus <NoTranslate>混合UTF-8文本</NoTranslate>.";
        let (masked, segments, has_translatable) = extract_notranslate_segments(src);
        assert!(has_translatable);
        assert_eq!(segments.len(), 3);
        assert_eq!(segments[0], "保留这段中文测试");
        assert_eq!(segments[1], "API_KEY_42");
        assert_eq!(segments[2], "混合UTF-8文本");
        assert!(masked.contains("__TOFU_NT_0__"));
        assert!(masked.contains("__TOFU_NT_1__"));
        assert!(masked.contains("__TOFU_NT_2__"));
        assert!(!masked.contains("保留这段中文测试"));

        // Simulated translation with mixed-case placeholder normalization.
        let simulated = "请翻译这个：__TOFU_NT_0__ 和 __tofu_nt_1__ 以及 __TOFU_NT_2__。";
        let restored = restore_notranslate_segments(simulated, &segments);
        assert_eq!(
            restored,
            "请翻译这个：保留这段中文测试 和 API_KEY_42 以及 混合UTF-8文本。"
        );

        // Passthrough when nothing outside <notranslate>/<nt> remains.
        let only_nt = "  <notranslate>无需翻译的中文</notranslate>\n<nt>12345</nt>  ";
        let (m2, segs2, has_t2) = extract_notranslate_segments(only_nt);
        assert!(!has_t2);
        assert_eq!(
            restore_notranslate_segments(&m2, &segs2),
            "  无需翻译的中文\n12345  "
        );

        // Multibyte Chinese paragraph chunking is lossless.
        let long_zh = "第一段中文内容\n\n第二段中文内容\n\n第三段很长的中文内容测试切分";
        let chunks = chunk_text_for_translation(long_zh, 8);
        assert!(chunks.len() >= 3);
        let mut rebuilt = String::new();
        for (chunk, sep) in chunks {
            rebuilt.push_str(sep);
            rebuilt.push_str(&chunk);
        }
        assert_eq!(rebuilt, long_zh);
    }

    struct ScriptedTranslatePort {
        calls: Mutex<Vec<String>>,
        reject_provider: Option<String>,
        ordinary_bad_request: bool,
    }

    impl ScriptedTranslatePort {
        fn new(reject_provider: Option<&str>, ordinary_bad_request: bool) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                reject_provider: reject_provider.map(str::to_owned),
                ordinary_bad_request,
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl crate::routes::execution::TaskExecutionPort for ScriptedTranslatePort {
        fn start_task(
            &self,
            _owner_user_id: i64,
            _body: &Value,
        ) -> Result<Value, crate::routes::execution::TaskExecutionFailure> {
            Ok(Value::Null)
        }

        fn abort_task(
            &self,
            _owner_user_id: i64,
            _task_id: &str,
        ) -> Result<Value, crate::routes::execution::TaskExecutionFailure> {
            Ok(Value::Null)
        }

        fn execute_headless_text(
            &self,
            _owner_user_id: i64,
            request: HeadlessTextRequest,
        ) -> crate::routes::execution::HeadlessTextFuture<'_> {
            let provider_id = request.target.provider_id.clone();
            self.calls.lock().unwrap().push(provider_id.clone());
            let reject = self.reject_provider.as_deref() == Some(provider_id.as_str());
            let ordinary_bad_request = self.ordinary_bad_request;
            let model = request.target.model_id.clone();
            Box::pin(async move {
                if reject {
                    return Err(crate::routes::execution::TaskExecutionFailure::new(
                        StatusCode::PRECONDITION_FAILED,
                        "headless_text_credential_rejected",
                        "Provider credential rejected",
                        "Upstream provider rejected the configured credential (HTTP 400)",
                    ));
                }
                if ordinary_bad_request {
                    return Err(crate::routes::execution::TaskExecutionFailure::new(
                        StatusCode::BAD_GATEWAY,
                        "headless_text_upstream_error",
                        "Upstream provider error",
                        "Upstream provider HTTP 400: {\"error\":{\"code\":400,\"message\":\"Invalid field\",\"status\":\"INVALID_ARGUMENT\"}}",
                    ));
                }
                Ok(Some(crate::routes::execution::HeadlessTextResponse {
                    text: "translated".to_owned(),
                    model,
                    input_tokens: 3,
                    output_tokens: 2,
                }))
            })
        }
    }

    fn translate_test_candidate(provider_id: &str, model: &str) -> ResolvedProviderTarget {
        ResolvedProviderTarget {
            model_id: model.to_owned(),
            wire_model: model.to_owned(),
            provider_id: provider_id.to_owned(),
            base_url: "http://127.0.0.1:9/v1".to_owned(),
            protocol: "openai".to_owned(),
            api_key: "sk-test-not-a-real-key".to_owned(),
            extra_headers: Vec::new(),
            paid_chat: None,
        }
    }

    #[test]
    fn translation_session_is_stable_scoped_and_preserves_explicit_headers() {
        let mut target = translate_test_candidate("opencode_go", "kimi-k3.2-flash");
        let headers = translation_headers(&target, 1, "a");
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].0, "x-opencode-session");
        assert!(!headers[0].1.is_empty());
        assert_eq!(headers, translation_headers(&target, 1, "a"));
        assert_ne!(headers, translation_headers(&target, 2, "a"));
        assert_ne!(headers, translation_headers(&target, 1, "b"));
        target.extra_headers = vec![("X-OpenCode-Session".into(), "explicit".into())];
        assert_eq!(translation_headers(&target, 1, "a"), target.extra_headers);
        let other = translate_test_candidate("other", "model");
        assert!(translation_headers(&other, 1, "a").is_empty());
    }

    #[tokio::test]
    async fn rejected_provider_credential_routes_to_healthy_candidate_and_is_not_retried() {
        let routes = NativeRoutes::with_store(Arc::new(DummyStore::new()));
        let owner = 9501;
        let tenant = "tenant-translate-cred";
        let bad = translate_test_candidate("sub_credit_antigravity", "gemini-3.6-flash");
        let good = translate_test_candidate("healthy_provider", "healthy-model");
        let port = ScriptedTranslatePort::new(Some("sub_credit_antigravity"), false);

        let ok = execute_translate_candidates(
            &routes,
            owner,
            tenant,
            &port,
            &[bad.clone(), good],
            "sys",
            "hello",
            None,
        )
        .await
        .expect("healthy fallback candidate must succeed");
        assert_eq!(ok.1, "healthy-model");
        assert_eq!(
            port.calls(),
            vec![
                "sub_credit_antigravity".to_owned(),
                "healthy_provider".to_owned()
            ]
        );
        let health = routes.route_health_for_owner(owner, tenant).await;
        assert!(health.target_unavailable(
            &translate_credential_health_target("sub_credit_antigravity"),
            now_seconds()
        ));
        // The translate rejection is provider-scoped in its own namespace and
        // must not masquerade as canonical credential/deployment health used by
        // other routes (even when a real credential id equals the provider id).
        for other in [
            tofu_model_routing::health::HealthTarget::new(
                "credential",
                "sub_credit_antigravity",
                "",
            ),
            tofu_model_routing::health::HealthTarget::new("deployment", "dep_bad", ""),
            tofu_model_routing::health::HealthTarget::new("connection", "conn_bad", ""),
        ] {
            assert!(
                !health.target_unavailable(&other, now_seconds()),
                "translate rejection polluted canonical health target {other:?}"
            );
        }
        let mut routing_health = health.clone();
        let (unavailable, _, reasons) = routing_health.candidate_state(
            "sub_credit_antigravity",
            "dep_bad",
            "conn_bad",
            "sub_credit_antigravity",
            "",
            now_seconds(),
        );
        assert!(
            !unavailable,
            "canonical routing must not consume the translate pseudo-key: {reasons:?}"
        );

        let calls_before = port.calls().len();
        let err = execute_translate_candidates(
            &routes,
            owner,
            tenant,
            &port,
            &[bad],
            "sys",
            "hello again",
            None,
        )
        .await
        .expect_err("marked credential must fail with structured provider_unavailable");
        assert!(
            matches!(err, TranslateError::ProviderUnavailable(_)),
            "{err:?}"
        );
        assert_eq!(
            port.calls().len(),
            calls_before,
            "unhealthy provider must not be called again"
        );
    }

    #[tokio::test]
    async fn ordinary_400_request_error_does_not_mark_provider_unhealthy() {
        let routes = NativeRoutes::with_store(Arc::new(DummyStore::new()));
        let owner = 9502;
        let tenant = "tenant-translate-400";
        let candidate = translate_test_candidate("provider_ok", "model-ok");
        let port = ScriptedTranslatePort::new(None, true);
        for expected_calls in [1usize, 2] {
            let err = execute_translate_candidates(
                &routes,
                owner,
                tenant,
                &port,
                std::slice::from_ref(&candidate),
                "sys",
                "hello",
                None,
            )
            .await
            .expect_err("ordinary upstream 400 remains an upstream error");
            assert!(matches!(err, TranslateError::Upstream(_)), "{err:?}");
            assert_eq!(port.calls().len(), expected_calls);
        }
        let health = routes.route_health_for_owner(owner, tenant).await;
        assert!(!health.target_unavailable(
            &translate_credential_health_target("provider_ok"),
            now_seconds()
        ));
    }

    #[test]
    fn provider_unavailable_translate_error_is_structured_problem_not_bare_502() {
        let err = TranslateError::ProviderUnavailable(translate_credential_rejected_detail(
            "sub_credit_antigravity",
        ));
        let response =
            translate_error_response(&Method::POST, &err, "/api/v4/translate", "req-cred");
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let bytes = rt
            .block_on(response.into_body().collect())
            .expect("body")
            .to_bytes();
        let value: Value = serde_json::from_slice(&bytes).expect("json body");
        assert_eq!(value["code"], "provider_unavailable");
        let detail = value["detail"].as_str().unwrap_or("");
        assert!(detail.contains("sub_credit_antigravity"), "{detail}");
        assert!(!detail.contains("sk-test"), "{detail}");
    }

    fn translate_routing_doc() -> Value {
        json!({
            "contract_version": "tofu.model-routing/v2",
            "revision": 1,
            "providers": [
                {"provider_id": "healthy_provider", "name": "Healthy", "scope": "owner"},
                {"provider_id": "sub_credit_antigravity", "name": "Bad", "scope": "owner"}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa_healthy", "provider_id": "healthy_provider", "enabled": true, "quota_policy": {}},
                {"provider_access_id": "pa_bad", "provider_id": "sub_credit_antigravity", "enabled": true, "quota_policy": {}}
            ],
            "connections": [
                {"connection_id": "conn_healthy", "provider_access_id": "pa_healthy", "provider_id": "healthy_provider", "base_url": "http://127.0.0.1:9/v1", "protocol": "openai", "enabled": true, "priority": 1},
                {"connection_id": "conn_bad", "provider_access_id": "pa_bad", "provider_id": "sub_credit_antigravity", "base_url": "http://127.0.0.1:10/v1", "protocol": "openai", "enabled": true, "priority": 1}
            ],
            "credentials": [],
            "offerings": [
                {"offering_id": "off_healthy", "provider_access_id": "pa_healthy", "enabled": true, "identity_state": "confirmed",
                 "model": {"creator_id": "local", "model_id": "healthy-model"}, "capabilities": ["text"], "priority": 1,
                 "actual_pricing": {"currency": "USD", "unit": "per_million_tokens", "input": 0, "output": 0, "cache_read": 0, "cache_write": 0}},
                {"offering_id": "off_bad", "provider_access_id": "pa_bad", "enabled": true, "identity_state": "confirmed",
                 "model": {"creator_id": "google", "model_id": "gemini-3.6-flash"}, "capabilities": ["text", "cheap"], "priority": 2,
                 "actual_pricing": {"currency": "USD", "unit": "per_million_tokens", "input": 0, "output": 0, "cache_read": 0, "cache_write": 0}}
            ],
            "deployments": [
                {"deployment_id": "dep_healthy", "offering_id": "off_healthy", "connection_id": "conn_healthy", "wire_model_id": "healthy-model", "priority": 1, "enabled": true},
                {"deployment_id": "dep_bad", "offering_id": "off_bad", "connection_id": "conn_bad", "wire_model_id": "gemini-3.6-flash", "priority": 1, "enabled": true}
            ]
        })
    }

    #[tokio::test]
    async fn background_translate_credential_rejection_is_shared_with_sync_requests() {
        let store = Arc::new(DummyStore::new());
        *store.routing_doc.lock().unwrap() = Some(translate_routing_doc());
        let port = Arc::new(ScriptedTranslatePort::new(
            Some("sub_credit_antigravity"),
            false,
        ));
        let routes = NativeRoutes::with_store(store.clone() as Arc<dyn ApiStoragePort>)
            .with_task_execution(port.clone());
        let owner = 9601;
        let tenant = "tenant-translate-bg-health";
        let principal = test_principal(owner, tenant, &["agents:translate"]);
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());

        let start_body = serde_json::to_vec(&json!({
            "text": "hello from background translation",
            "targetLang": "English",
        }))
        .unwrap();
        let started = handle(
            &routes,
            &Method::POST,
            "/api/v4/translate/start",
            &headers,
            &start_body,
            Some(&principal),
            "req-translate-bg-start",
        )
        .await
        .unwrap();
        assert_eq!(started.status(), StatusCode::OK);
        let started: Value =
            serde_json::from_slice(&started.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        let task_id = started["data"]["taskId"].as_str().unwrap().to_owned();

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Some(record) = load_translate_task_record(&routes, owner, tenant, &task_id).await
            {
                if record.status == "done" {
                    break;
                }
                assert_ne!(record.status, "error", "{:?}", record.error);
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "background translate task did not finish"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        // Background cheap tier was rejected, its route health was recorded in
        // the shared owner table, and the healthy chat candidate succeeded.
        assert_eq!(
            port.calls(),
            vec![
                "sub_credit_antigravity".to_owned(),
                "healthy_provider".to_owned()
            ]
        );
        let health = routes.route_health_for_owner(owner, tenant).await;
        assert!(health.target_unavailable(
            &translate_credential_health_target("sub_credit_antigravity"),
            now_seconds()
        ));

        // A foreground sync request resolves the same cheap tier, skips the
        // background-marked provider without touching the port, and succeeds
        // on the healthy candidate.
        let sync_body = serde_json::to_vec(&json!({
            "text": "hello from foreground translation",
            "targetLang": "English",
        }))
        .unwrap();
        let synced = handle(
            &routes,
            &Method::POST,
            "/api/v4/translate",
            &headers,
            &sync_body,
            Some(&principal),
            "req-translate-sync-after-bg",
        )
        .await
        .unwrap();
        assert_eq!(synced.status(), StatusCode::OK);
        let synced: Value =
            serde_json::from_slice(&synced.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(synced["data"]["model"], "healthy-model");
        assert_eq!(
            port.calls(),
            vec![
                "sub_credit_antigravity".to_owned(),
                "healthy_provider".to_owned(),
                "healthy_provider".to_owned()
            ],
            "foreground request must not call the provider marked rejected by background work"
        );
    }

    #[tokio::test]
    async fn translate_registry_start_poll_batch_and_abort_lifecycle() {
        let store = Arc::new(DummyStore::new());
        let routes = NativeRoutes::with_store(store.clone());
        let owner_a = 9101;
        let owner_b = 9102;
        let tenant = "tenant-reg-test";
        let task_id = format!("tr_unit_lifecycle_{}", now_millis());
        let abort_rx =
            register_translate_task(&routes, owner_a, tenant.to_owned(), task_id.clone()).await;
        assert!(!*abort_rx.borrow());

        // Owner + tenant isolation on single poll.
        let polled = get_translate_task(&routes, owner_a, tenant, &task_id)
            .await
            .expect("owner can poll");
        assert_eq!(polled["status"], json!("running"));
        assert_eq!(polled["taskId"], json!(task_id));
        assert!(get_translate_task(&routes, owner_b, tenant, &task_id)
            .await
            .is_none());
        assert!(
            get_translate_task(&routes, owner_a, "other-tenant", &task_id)
                .await
                .is_none()
        );

        // Partial update surfaces on poll and poll-batch.
        update_translate_task_partial(
            &routes,
            owner_a,
            tenant,
            &task_id,
            "阶段译文".to_owned(),
            "test-model".to_owned(),
            "Translating (1/2)…".to_owned(),
        )
        .await;
        let batch = poll_translate_batch(
            &routes,
            owner_a,
            tenant,
            &[json!(task_id.clone()), json!("tr_missing_task")],
        )
        .await;
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0]["status"], json!("running"));
        assert_eq!(batch[0]["partial"], json!("阶段译文"));
        assert_eq!(batch[0]["model"], json!("test-model"));
        assert_eq!(batch[1]["taskId"], json!("tr_missing_task"));
        assert_eq!(batch[1]["status"], json!("not_found"));

        // Foreign owner cannot abort; owning user aborts cleanly and signals watch channel.
        assert!(!abort_translate_task(&routes, owner_b, tenant, &task_id).await);
        assert!(!*abort_rx.borrow());
        assert!(abort_translate_task(&routes, owner_a, tenant, &task_id).await);
        assert!(*abort_rx.borrow());

        let after_abort = get_translate_task(&routes, owner_a, tenant, &task_id)
            .await
            .expect("record retained");
        assert_eq!(after_abort["status"], json!("aborted"));

        // Terminal abort cannot be overwritten by late completion.
        finish_translate_task(
            &routes,
            owner_a,
            tenant,
            &task_id,
            TranslateTaskOutcome::Done {
                translated: "should not overwrite".to_owned(),
                model: "test-model".to_owned(),
                usage: TranslationUsage::default(),
            },
        )
        .await;
        let still_aborted = get_translate_task(&routes, owner_a, tenant, &task_id)
            .await
            .expect("record still aborted");
        assert_eq!(still_aborted["status"], json!("aborted"));

        // Simulate restart: a fresh NativeRoutes backed by the same durable store still polls the record.
        let restarted_routes = NativeRoutes::with_store(store.clone());
        let principal_a = test_principal(owner_a, tenant, &["agents:translate"]);
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());

        let poll_resp = handle(
            &restarted_routes,
            &Method::GET,
            &format!("/api/v4/translate/poll/{task_id}"),
            &headers,
            b"",
            Some(&principal_a),
            "req-poll",
        )
        .await
        .unwrap();
        assert_eq!(poll_resp.status(), StatusCode::OK);
        let poll_bytes = poll_resp.into_body().collect().await.unwrap().to_bytes();
        let poll_json: Value = serde_json::from_slice(&poll_bytes).unwrap();
        assert_eq!(poll_json["data"]["status"], json!("aborted"));

        let missing_resp = handle(
            &routes,
            &Method::GET,
            "/api/v4/translate/poll/nonexistent-id",
            &headers,
            b"",
            Some(&principal_a),
            "req-miss",
        )
        .await
        .unwrap();
        assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);
        let miss_bytes = missing_resp.into_body().collect().await.unwrap().to_bytes();
        let miss_json: Value = serde_json::from_slice(&miss_bytes).unwrap();
        assert_eq!(miss_json["status"], json!("not_found"));

        // Verify HTTP poll-batch and HTTP abort endpoints.
        let task_id_2 = format!("tr_unit_http_abort_{}", now_millis());
        let abort_rx_2 =
            register_translate_task(&routes, owner_a, tenant.to_owned(), task_id_2.clone()).await;
        let batch_body = serde_json::to_vec(&json!({
            "taskIds": [task_id_2, "nonexistent-batch-id"],
        }))
        .unwrap();
        let batch_resp = handle(
            &routes,
            &Method::POST,
            "/api/v4/translate/poll-batch",
            &headers,
            &batch_body,
            Some(&principal_a),
            "req-batch",
        )
        .await
        .unwrap();
        assert_eq!(batch_resp.status(), StatusCode::OK);
        let batch_bytes = batch_resp.into_body().collect().await.unwrap().to_bytes();
        let batch_json: Value = serde_json::from_slice(&batch_bytes).unwrap();
        assert_eq!(batch_json["data"]["items"][0]["status"], json!("running"));
        assert_eq!(batch_json["data"]["items"][1]["status"], json!("not_found"));

        let abort_resp = handle(
            &routes,
            &Method::POST,
            &format!("/api/v4/translate/abort/{task_id_2}"),
            &headers,
            b"",
            Some(&principal_a),
            "req-abort",
        )
        .await
        .unwrap();
        assert_eq!(abort_resp.status(), StatusCode::OK);
        assert!(*abort_rx_2.borrow());
        let abort_missing = handle(
            &routes,
            &Method::POST,
            "/api/v4/translate/abort/nonexistent-abort-id",
            &headers,
            b"",
            Some(&principal_a),
            "req-abort-miss",
        )
        .await
        .unwrap();
        assert_eq!(abort_missing.status(), StatusCode::NOT_FOUND);

        // Verify sync translate passthrough for <notranslate>-only text needs no provider.
        let sync_body = serde_json::to_vec(&json!({
            "text": "<notranslate>纯不翻译中文内容</notranslate>",
            "targetLang": "English",
        }))
        .unwrap();
        let sync_resp = handle(
            &routes,
            &Method::POST,
            "/api/v4/translate",
            &headers,
            &sync_body,
            Some(&principal_a),
            "req-sync-nt",
        )
        .await
        .unwrap();
        assert_eq!(sync_resp.status(), StatusCode::OK);
        let sync_bytes = sync_resp.into_body().collect().await.unwrap().to_bytes();
        let sync_json: Value = serde_json::from_slice(&sync_bytes).unwrap();
        assert_eq!(sync_json["data"]["translated"], json!("纯不翻译中文内容"));
        assert_eq!(sync_json["data"]["model"], json!("passthrough"));

        // Verify targets_differ distinguishes distinct fallback tiers.
        let cheap = ResolvedProviderTarget {
            model_id: "cheap-m".into(),
            wire_model: "cheap-m".into(),
            provider_id: "p1".into(),
            base_url: "https://a.invalid".into(),
            protocol: "openai".into(),
            api_key: String::new(),
            extra_headers: Vec::new(),
            paid_chat: None,
        };
        let chat_same = cheap.clone();
        let mut chat_other = cheap.clone();
        chat_other.wire_model = "chat-m".into();
        assert!(!targets_differ(&cheap, &chat_same));
        assert!(targets_differ(&cheap, &chat_other));
    }

    #[tokio::test]
    async fn agents_browser_fetch_refuses_ssrf_private_and_loopback_urls() {
        let routes = NativeRoutes::with_store(Arc::new(DummyStore::new()));
        let principal = test_principal(77, "tenant-ssrf", &["agents:browser"]);
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());

        for blocked_url in [
            "http://127.0.0.1:8080/secret",
            "http://localhost/admin",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1/internal",
            "http://[::1]/private",
            "file:///etc/passwd",
        ] {
            let body = serde_json::to_vec(&json!({ "url": blocked_url })).unwrap();
            let resp = handle(
                &routes,
                &Method::POST,
                "/api/v4/agents/browser/fetch",
                &headers,
                &body,
                Some(&principal),
                "req-ssrf",
            )
            .await
            .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "expected 400 SSRF refusal for {blocked_url}"
            );
        }
    }

    #[tokio::test]
    async fn translate_registry_never_evicts_running_tasks_and_tracks_usage() {
        let routes = NativeRoutes::with_store(Arc::new(DummyStore::new()));
        let prefix = format!("tr_no_cap_{}_", now_millis());
        let mut ids = Vec::with_capacity(520);
        for idx in 0..520 {
            let id = format!("{prefix}{idx}");
            let _rx = register_translate_task(&routes, 999, "t-cap".into(), id.clone()).await;
            ids.push(id);
        }
        // Every single registered running task must remain present (no 512 cap).
        for id in &ids {
            assert!(
                get_translate_task(&routes, 999, "t-cap", id)
                    .await
                    .is_some(),
                "live translate task {id} must never be evicted"
            );
        }
        let usage = TranslationUsage::from_value(&json!({
            "prompt_tokens": 120,
            "completion_tokens": 45,
        }));
        finish_translate_task(
            &routes,
            999,
            "t-cap",
            &ids[0],
            TranslateTaskOutcome::Done {
                translated: "ok".into(),
                model: "cheap-1".into(),
                usage,
            },
        )
        .await;
        let polled = get_translate_task(&routes, 999, "t-cap", &ids[0])
            .await
            .unwrap();
        assert_eq!(polled["usage"]["prompt_tokens"], json!(120));
        assert_eq!(polled["usage"]["completion_tokens"], json!(45));
        assert_eq!(polled["usage"]["total_tokens"], json!(165));

        // Clean up live abort senders.
        let mut guard = active_translate_aborts().lock().unwrap();
        for id in &ids {
            guard.remove(&(999, id.clone()));
        }
    }

    #[test]
    fn translate_record_put_command_id_is_content_addressed_and_bounded() {
        let p1 = Map::from_iter([
            ("namespace".into(), json!("translation_usage_v1")),
            ("key".into(), json!("u7:task-1:1000")),
            (
                "value".into(),
                json!({
                    "ownerUserId": 7,
                    "taskId": "task-1",
                    "promptTokens": 10,
                    "nested": {"a": 1, "b": 2},
                }),
            ),
        ]);
        let p2 = Map::from_iter([
            (
                "value".into(),
                json!({
                    "nested": {"b": 2, "a": 1},
                    "promptTokens": 10,
                    "taskId": "task-1",
                    "ownerUserId": 7,
                }),
            ),
            ("key".into(), json!("u7:task-1:1000")),
            ("namespace".into(), json!("translation_usage_v1")),
        ]);
        let mut p_diff = p1.clone();
        p_diff["value"]["promptTokens"] = json!(11);
        let expected_digest = sorted_json_sha256_hex(&json!({
            "operation": "record.put",
            "owner_user_id": 7,
            "payload": Value::Object(p1.clone()),
        }));

        // 1. translation-usage site.
        let (ret, u1) = translation_usage_command_id(7, "task-1", 1000, p1.clone());
        let (_, u2) = translation_usage_command_id(7, "task-1", 1000, p2.clone());
        let (_, u_diff) = translation_usage_command_id(7, "task-1", 1000, p_diff.clone());
        let (_, u_owner) = translation_usage_command_id(8, "task-1", 1000, p1.clone());
        assert_eq!(ret, p1);
        assert_eq!(u1, u2);
        assert_eq!(
            u1,
            format!("translation-usage:task-1:1000:{}", &expected_digest[..16])
        );
        assert_ne!(u1, u_diff);
        assert_ne!(u1, u_owner);

        let exact_u = "t".repeat(160);
        let (_, u_200) = translation_usage_command_id(7, &exact_u, 1000, p1.clone());
        assert_eq!(u_200.len(), MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(u_200.starts_with(&format!("translation-usage:{exact_u}:1000:")));
        let over_u = "t".repeat(161);
        let (_, u_201) = translation_usage_command_id(7, &over_u, 1000, p1.clone());
        assert!(u_201.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(u_201.ends_with(&format!(":{expected_digest}")));

        // 2. translate-task site.
        let (ret, t1) = translate_task_command_id(7, "task-1", 1000, p1.clone());
        let (_, t2) = translate_task_command_id(7, "task-1", 1000, p2);
        let (_, t_diff) = translate_task_command_id(7, "task-1", 1000, p_diff.clone());
        let (_, t_owner) = translate_task_command_id(8, "task-1", 1000, p1.clone());
        assert_eq!(ret, p1);
        assert_eq!(t1, t2);
        assert_eq!(
            t1,
            format!("translate-task:7:task-1:1000:{}", &expected_digest[..16])
        );
        assert_ne!(t1, t_diff);
        assert_ne!(t1, t_owner);

        let exact_t = "t".repeat(161);
        let (_, t_200) = translate_task_command_id(7, &exact_t, 1000, p1.clone());
        assert_eq!(t_200.len(), MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(t_200.starts_with(&format!("translate-task:7:{exact_t}:1000:")));
        let over_t = "t".repeat(162);
        let (_, t_201) = translate_task_command_id(7, &over_t, 1000, p1.clone());
        assert!(t_201.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(t_201.ends_with(&format!(":{expected_digest}")));

        for bad in [
            "t".repeat(250),
            "译".repeat(100),
            "task\0nul".to_owned(),
            "task\r\n".to_owned(),
            "task\x7fdel".to_owned(),
        ] {
            let bad_hex = sha256_hex(bad.as_bytes());
            for (prefix, fb1, fb2, fb_diff) in [
                (
                    "translation-usage:7:1000:",
                    translation_usage_command_id(7, &bad, 1000, p1.clone()).1,
                    translation_usage_command_id(7, &format!("{bad}x"), 1000, p1.clone()).1,
                    translation_usage_command_id(7, &bad, 1000, p_diff.clone()).1,
                ),
                (
                    "translate-task:7:1000:",
                    translate_task_command_id(7, &bad, 1000, p1.clone()).1,
                    translate_task_command_id(7, &format!("{bad}x"), 1000, p1.clone()).1,
                    translate_task_command_id(7, &bad, 1000, p_diff.clone()).1,
                ),
            ] {
                assert!(fb1.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
                assert!(fb1.chars().count() <= MAX_RECEIPT_COMMAND_ID_BYTES);
                assert!(!fb1.bytes().any(|b| b.is_ascii_control()));
                let rest = fb1.strip_prefix(prefix).unwrap();
                let (task_hex, body_hex) = rest.split_once(':').unwrap();
                assert_eq!(task_hex, bad_hex);
                assert_eq!(body_hex, expected_digest);
                assert_ne!(fb1, fb2);
                assert_ne!(fb1, fb_diff);
            }
        }

        let (_, u_extreme) =
            translation_usage_command_id(i64::MIN, &"t".repeat(250), i64::MIN, p1.clone());
        let (_, t_extreme) = translate_task_command_id(i64::MIN, &"t".repeat(250), i64::MIN, p1);
        assert!(u_extreme.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(t_extreme.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
    }

    #[cfg(unix)]
    fn make_fifo(path: &Path) {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed");
    }

    #[cfg(unix)]
    async fn run_async_without_blocking<T, F>(fifo: &Path, label: &str, fut: F) -> T
    where
        F: std::future::Future<Output = T>,
    {
        match tokio::time::timeout(std::time::Duration::from_secs(2), fut).await {
            Ok(val) => val,
            Err(_) => {
                let _ = rustix::fs::open(
                    fifo,
                    rustix::fs::OFlags::WRONLY
                        | rustix::fs::OFlags::NONBLOCK
                        | rustix::fs::OFlags::CLOEXEC,
                    rustix::fs::Mode::empty(),
                );
                panic!("{label} blocked on FIFO");
            }
        }
    }

    #[tokio::test]
    async fn bounded_nofollow_translate_server_config_reads_reject_oversize_symlink_and_fifo() {
        let tmp = tempfile::tempdir().unwrap();
        let make_routes = |data_dir: &Path| {
            NativeRoutes::with_store(Arc::new(DummyStore::new()))
                .with_data_dir(data_dir.to_path_buf())
        };

        // Missing file preserves None for MT config and Ok(_) for search config.
        let empty = tmp.path().join("empty");
        assert!(load_mt_provider_config(&empty.join("config"))
            .await
            .is_none());
        assert!(load_search_runtime_config(&make_routes(&empty), None)
            .await
            .is_ok());

        // Normal regular file loads cleanly.
        let ok_data = tmp.path().join("ok");
        let ok_cfg = ok_data.join("config");
        std::fs::create_dir_all(&ok_cfg).unwrap();
        let ok_file = ok_cfg.join("server_config.json");
        std::fs::write(
            &ok_file,
            r#"{"mt_provider":{"enabled":true,"api_key":"mt-key","provider":"niutrans"},"search":{"skip_domains":["example.test"]}}"#,
        )
        .unwrap();
        assert_eq!(
            load_mt_provider_config(&ok_cfg).await.unwrap().api_key,
            "mt-key"
        );
        let search_cfg = load_search_runtime_config(&make_routes(&ok_data), None)
            .await
            .unwrap();
        assert!(search_cfg
            .safety
            .skip_domains
            .iter()
            .any(|d| d == "example.test"));

        // Oversized (> MAX_NATIVE_JSON_BODY_BYTES) is rejected.
        let big_data = tmp.path().join("big");
        let big_cfg = big_data.join("config");
        std::fs::create_dir_all(&big_cfg).unwrap();
        let prefix = r#"{"mt_provider":{"enabled":true,"api_key":"mt-key"},"search":{"skip_domains":["example.test"]},"pad":""#;
        let suffix = r#""}"#;
        let pad = "a".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1 - prefix.len() - suffix.len());
        std::fs::write(
            big_cfg.join("server_config.json"),
            format!("{prefix}{pad}{suffix}"),
        )
        .unwrap();
        assert!(load_mt_provider_config(&big_cfg).await.is_none());
        assert!(load_search_runtime_config(&make_routes(&big_data), None)
            .await
            .is_err());

        #[cfg(unix)]
        {
            let link_data = tmp.path().join("link");
            let link_cfg = link_data.join("config");
            std::fs::create_dir_all(&link_cfg).unwrap();
            std::os::unix::fs::symlink(&ok_file, link_cfg.join("server_config.json")).unwrap();
            assert!(load_mt_provider_config(&link_cfg).await.is_none());
            assert!(load_search_runtime_config(&make_routes(&link_data), None)
                .await
                .is_err());

            let fifo_data = tmp.path().join("fifo");
            let fifo_cfg = fifo_data.join("config");
            std::fs::create_dir_all(&fifo_cfg).unwrap();
            let fifo_file = fifo_cfg.join("server_config.json");
            make_fifo(&fifo_file);
            assert!(run_async_without_blocking(
                &fifo_file,
                "load_mt_provider_config",
                load_mt_provider_config(&fifo_cfg),
            )
            .await
            .is_none());
            let fifo_routes = make_routes(&fifo_data);
            assert!(run_async_without_blocking(
                &fifo_file,
                "load_search_runtime_config",
                load_search_runtime_config(&fifo_routes, None),
            )
            .await
            .is_err());
        }
    }
}
