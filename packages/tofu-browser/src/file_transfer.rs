//! Authenticated browser-to-server file transfer state machine, validation, filename sanitization,
//! streaming SHA-256 verification, and staging reclamation planner (`lib/browser/file_transfer.py`).

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::error::BrowserError;
use crate::log_safety::text_for_log;
use crate::url_util::{
    char_len, char_slice, parse_positive_owner_ascii, unquote_lossy, PyUrlSplit,
};

pub const TRANSFER_TTL_SECONDS: i64 = 180;
pub const MAX_TRANSFER_COMMAND_TIMEOUT_SECONDS: i64 = 120;
pub const MAX_TRANSFER_BYTES: i64 = 500 * 1024 * 1024;
pub const MAX_CHUNK_BYTES: i64 = 256 * 1024;
pub const MIN_TRANSFER_CHUNK_BYTES: i64 = 16 * 1024;
pub const MAX_STAGING_ARTIFACTS: usize = 2048;
pub const STAGING_HANDOFF_GRACE_SECONDS: f64 = 600.0;
pub const STAGING_FILENAME_PREFIX: &str = "browser-transfer-";
pub const STAGING_PART_PREFIX: &str = ".browser-transfer-";
pub const SERVER_DOWNLOAD_FILENAME_PREFIX: &str = "server-download-";
pub const SERVER_DOWNLOAD_PART_PREFIX: &str = ".server-download-";
const MAX_TRANSFER_URL_CHARS: usize = 8192;

static CD_UTF8_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)filename\*\s*=\s*UTF-8''([^;]+)").expect("cd utf8 regex"));
static CD_PLAIN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)filename\s*=\s*(?:"([^"]+)"|([^;]+))"#).expect("cd plain regex")
});
static ATTACHMENT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:^|;)\s*attachment(?:\s*;|$)").expect("attachment regex"));
static HEX64_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9a-f]{64}$").expect("hex64 regex"));
static STEM_CLEAN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^\w.-]+").expect("stem clean regex"));

pub fn positive_owner(raw: &str) -> Result<String, BrowserError> {
    parse_positive_owner_ascii(raw).ok_or_else(|| {
        BrowserError::file_transfer(
            "browser_file_transfer_invalid_owner",
            "owner_user_id must be a positive integer",
            400,
        )
    })
}

pub fn token_matches(expected: &str, candidate: &str) -> bool {
    if candidate.is_empty() || expected.is_empty() || !expected.is_ascii() {
        return false;
    }
    let a = candidate.as_bytes();
    let b = expected.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    bool::from(a.ct_eq(b))
}

pub fn validate_http_url(value: &str, field_name: &str) -> Result<String, BrowserError> {
    let raw = value.trim();
    if char_len(raw) > MAX_TRANSFER_URL_CHARS {
        return Err(BrowserError::file_transfer(
            "browser_file_transfer_invalid_url",
            format!("{field_name} exceeds the {MAX_TRANSFER_URL_CHARS}-character limit"),
            400,
        ));
    }
    let invalid = || {
        BrowserError::file_transfer(
            "browser_file_transfer_invalid_url",
            format!("{field_name} must be a valid HTTP(S) URL"),
            400,
        )
    };
    let parsed = PyUrlSplit::parse(raw).map_err(|_| invalid())?;
    parsed.port().map_err(|_| invalid())?;
    if !matches!(parsed.scheme.as_str(), "http" | "https")
        || parsed.hostname().is_none()
        || raw
            .chars()
            .any(|c| (c as u32) <= 0x20 || (c as u32) == 0x7f)
    {
        return Err(invalid());
    }
    Ok(raw.to_owned())
}

pub fn bounded_text(value: &str, limit: usize) -> String {
    char_slice(value.trim(), limit).to_owned()
}

pub fn content_disposition_filename(value: &str) -> String {
    let raw = bounded_text(value, 1024);
    if let Some(caps) = CD_UTF8_RE.captures(&raw) {
        let m = caps
            .get(1)
            .map(|x| x.as_str().trim().trim_matches('"'))
            .unwrap_or("");
        return char_slice(&unquote_lossy(m), 240).to_owned();
    }
    if let Some(caps) = CD_PLAIN_RE.captures(&raw) {
        let m = caps
            .get(1)
            .or_else(|| caps.get(2))
            .map(|x| x.as_str().trim())
            .unwrap_or("");
        return char_slice(m, 240).to_owned();
    }
    String::new()
}

fn guess_ext_from_mime(content_type: &str) -> &'static str {
    let ct = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match ct.as_str() {
        "application/pdf" => ".pdf",
        "image/jpeg" => ".jpg",
        "image/png" => ".png",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "image/svg+xml" => ".svg",
        "text/plain" => ".txt",
        "text/html" => ".html",
        "text/csv" => ".csv",
        "text/css" => ".css",
        "text/javascript" | "application/javascript" => ".js",
        "application/json" => ".json",
        "application/xml" | "text/xml" => ".xml",
        "application/zip" => ".zip",
        "application/gzip" => ".gz",
        "application/x-tar" => ".tar",
        "video/mp4" => ".mp4",
        "video/webm" => ".webm",
        "audio/mpeg" => ".mp3",
        "audio/ogg" => ".ogg",
        "audio/wav" => ".wav",
        "application/octet-stream" => ".bin",
        _ => "",
    }
}

fn posix_basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or("")
}

fn split_ext(filename: &str) -> (&str, &str) {
    // Matches os.path.splitext behavior
    let leading_dots = filename.bytes().take_while(|&b| b == b'.').count();
    let rest = &filename[leading_dots..];
    match rest.rfind('.') {
        Some(idx) if idx > 0 => (
            &filename[..leading_dots + idx],
            &filename[leading_dots + idx..],
        ),
        _ => (filename, ""),
    }
}

pub fn safe_filename_core(
    prefix: &str,
    id: &str,
    hint_primary: &str,
    fallback_url: &str,
    content_type: &str,
    default_stem: &str,
    guessed_ext_override: Option<&str>,
) -> String {
    let mut hint = hint_primary.to_owned();
    if hint.is_empty() {
        if let Ok(parsed) = PyUrlSplit::parse(fallback_url) {
            hint = posix_basename(&unquote_lossy(&parsed.path)).to_owned();
        }
    }
    let normalized = hint.replace('\\', "/");
    let base = posix_basename(&normalized);
    let (stem, raw_ext) = split_ext(base);
    let mut ext = raw_ext.to_owned();
    if ext.is_empty() {
        let g = match guessed_ext_override {
            Some(s) if !s.is_empty() => s,
            _ => guess_ext_from_mime(content_type),
        };
        ext = if g == ".jpe" {
            ".jpg".to_owned()
        } else {
            g.to_owned()
        };
    }
    let cleaned_stem = STEM_CLEAN_RE.replace_all(stem, "_");
    let trimmed_stem = cleaned_stem.trim_matches(|c| matches!(c, '.' | '_' | '-'));
    let clean_stem = if trimmed_stem.is_empty() {
        default_stem.to_owned()
    } else {
        char_slice(trimmed_stem, 72).to_owned()
    };
    let clean_ext_raw: String = ext
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.')
        .take(16)
        .collect();
    let clean_ext = if !clean_ext_raw.is_empty() && !clean_ext_raw.starts_with('.') {
        format!(".{clean_ext_raw}")
    } else {
        clean_ext_raw
    };
    format!("{prefix}{id}-{clean_stem}{clean_ext}")
}

#[derive(Clone)]
pub struct TransferRecord {
    pub transfer_id: String,
    pub token: String,
    pub owner_user_id: String,
    pub client_id: String,
    pub profile: String,
    pub source_url: String,
    pub max_bytes: i64,
    pub created_at: f64,
    pub last_activity_at: f64,
    pub part_path: String,
    pub phase: String,
    pub final_url: String,
    pub content_type: String,
    pub content_disposition: String,
    pub suggested_filename: String,
    pub declared_length: Option<i64>,
    pub received_bytes: i64,
    pub next_sequence: i64,
    pub chunk_receipts: HashMap<i64, (i64, String)>,
    pub hasher: Sha256,
    pub receipt: Option<Value>,
}

pub struct TransferStoreInstance {
    pub ttl_seconds: i64,
    pub transfers: HashMap<String, TransferRecord>,
}

impl TransferStoreInstance {
    pub fn new(ttl_seconds: i64) -> Self {
        Self {
            ttl_seconds: ttl_seconds.max(1),
            transfers: HashMap::new(),
        }
    }

    pub fn protected_paths(&self) -> Vec<String> {
        let mut out = Vec::new();
        for st in self.transfers.values() {
            if !st.part_path.is_empty() {
                out.push(st.part_path.clone());
            }
            if let Some(ref rec) = st.receipt {
                if let Some(p) = rec.get("path").and_then(Value::as_str) {
                    if !p.is_empty() {
                        out.push(p.to_owned());
                    }
                }
            }
        }
        out
    }

    pub fn sweep_expired(&mut self, now: f64) -> (usize, Vec<String>) {
        let expired_ids: Vec<String> = self
            .transfers
            .iter()
            .filter(|(_, st)| now - st.last_activity_at > self.ttl_seconds as f64)
            .map(|(id, _)| id.clone())
            .collect();
        let mut delete_paths = Vec::new();
        for id in &expired_ids {
            if let Some(st) = self.transfers.remove(id) {
                if st.phase != "completed" {
                    if !st.part_path.is_empty() {
                        delete_paths.push(st.part_path);
                    }
                    if let Some(ref rec) = st.receipt {
                        if let Some(p) = rec.get("path").and_then(Value::as_str) {
                            if !p.is_empty() {
                                delete_paths.push(p.to_owned());
                            }
                        }
                    }
                }
            }
        }
        (expired_ids.len(), delete_paths)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create(
        &mut self,
        owner_user_id: &str,
        client_id: &str,
        profile: &str,
        source_url: &str,
        max_bytes: &Value,
        now: f64,
        part_path_template: &str,
    ) -> Result<Value, BrowserError> {
        let owner = positive_owner(owner_user_id)?;
        let device = client_id.trim();
        if device.is_empty() || char_len(device) > 128 {
            return Err(BrowserError::file_transfer(
                "browser_file_transfer_invalid_device",
                "client_id must be a non-empty stable device ID",
                400,
            ));
        }
        let source = validate_http_url(source_url, "source_url")?;
        let bounded_max = parse_int_strict(max_bytes).ok_or_else(|| {
            BrowserError::file_transfer(
                "browser_file_transfer_invalid_limit",
                "max_bytes must be an integer",
                400,
            )
        })?;
        if !(1..=MAX_TRANSFER_BYTES).contains(&bounded_max) {
            return Err(BrowserError::file_transfer(
                "browser_file_transfer_invalid_limit",
                format!("max_bytes must be between 1 and {MAX_TRANSFER_BYTES}"),
                400,
            ));
        }
        let (_, expired_deletes) = self.sweep_expired(now);
        let transfer_id = Uuid::new_v4().simple().to_string();
        // 32 random bytes urlsafe base64 token (identical to secrets.token_urlsafe(32))
        let mut raw_token = [0u8; 32];
        let u1 = Uuid::new_v4();
        let u2 = Uuid::new_v4();
        raw_token[..16].copy_from_slice(u1.as_bytes());
        raw_token[16..].copy_from_slice(u2.as_bytes());
        let token = URL_SAFE_NO_PAD.encode(raw_token);
        let part_filename = format!("{STAGING_PART_PREFIX}{transfer_id}.part");
        let part_path = if part_path_template.contains("{name}") {
            part_path_template.replace("{name}", &part_filename)
        } else {
            part_filename.clone()
        };
        self.transfers.insert(
            transfer_id.clone(),
            TransferRecord {
                transfer_id: transfer_id.clone(),
                token: token.clone(),
                owner_user_id: owner,
                client_id: device.to_owned(),
                profile: bounded_text(profile, 80),
                source_url: source,
                max_bytes: bounded_max,
                created_at: now,
                last_activity_at: now,
                part_path,
                phase: "created".to_owned(),
                final_url: String::new(),
                content_type: String::new(),
                content_disposition: String::new(),
                suggested_filename: String::new(),
                declared_length: None,
                received_bytes: 0,
                next_sequence: 0,
                chunk_receipts: HashMap::new(),
                hasher: Sha256::new(),
                receipt: None,
            },
        );
        Ok(json!({
            "response": {
                "transferId": transfer_id,
                "transferToken": token,
                "maxBytes": bounded_max,
                "chunkBytes": MAX_CHUNK_BYTES,
                "expiresInSeconds": self.ttl_seconds,
            },
            "delete_paths": expired_deletes,
        }))
    }

    fn authorize_mut(
        &mut self,
        transfer_id: &str,
        owner_user_id: &str,
        client_id: &str,
        token: &str,
        now: f64,
    ) -> Result<&mut TransferRecord, (BrowserError, Vec<String>)> {
        let owner = positive_owner(owner_user_id).map_err(|e| (e, Vec::new()))?;
        let tid = transfer_id.trim();
        let expired = match self.transfers.get(tid) {
            None => {
                return Err((
                    BrowserError::file_transfer(
                        "browser_file_transfer_not_found",
                        "Browser file transfer was not found",
                        404,
                    ),
                    Vec::new(),
                ))
            }
            Some(st) => now - st.last_activity_at > self.ttl_seconds as f64,
        };
        if expired {
            let mut del = Vec::new();
            if let Some(st) = self.transfers.remove(tid) {
                if !st.part_path.is_empty() {
                    del.push(st.part_path);
                }
                if let Some(ref rec) = st.receipt {
                    if let Some(p) = rec.get("path").and_then(Value::as_str) {
                        if !p.is_empty() {
                            del.push(p.to_owned());
                        }
                    }
                }
            }
            return Err((
                BrowserError::file_transfer(
                    "browser_file_transfer_expired",
                    "Browser file transfer expired",
                    410,
                ),
                del,
            ));
        }
        let st = self.transfers.get_mut(tid).unwrap();
        let token_ok = token_matches(&st.token, token);
        if st.owner_user_id != owner || st.client_id != client_id.trim() || !token_ok {
            return Err((
                BrowserError::file_transfer(
                    "browser_file_transfer_forbidden",
                    "Browser file transfer does not belong to this owner/device",
                    403,
                ),
                Vec::new(),
            ));
        }
        st.last_activity_at = now;
        Ok(st)
    }

    pub fn authorize_info(
        &mut self,
        transfer_id: &str,
        owner_user_id: &str,
        client_id: &str,
        token: &str,
        now: f64,
    ) -> Result<Value, (BrowserError, Vec<String>)> {
        let st = self.authorize_mut(transfer_id, owner_user_id, client_id, token, now)?;
        Ok(json!({
            "transfer_id": st.transfer_id,
            "owner_user_id": st.owner_user_id,
            "client_id": st.client_id,
            "profile": st.profile,
            "source_url": st.source_url,
            "final_url": st.final_url,
            "phase": st.phase,
            "part_path": st.part_path,
            "max_bytes": st.max_bytes,
            "received_bytes": st.received_bytes,
            "next_sequence": st.next_sequence,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_prepare(
        &mut self,
        transfer_id: &str,
        owner_user_id: &str,
        client_id: &str,
        token: &str,
        final_url: &str,
        response_status: &Value,
        content_type: &str,
        content_disposition: &str,
        content_length: Option<&Value>,
        suggested_filename: &str,
        now: f64,
    ) -> Result<Value, (BrowserError, Vec<String>)> {
        let st = self.authorize_mut(transfer_id, owner_user_id, client_id, token, now)?;
        let final_u = validate_http_url(final_url, "final_url").map_err(|e| (e, Vec::new()))?;
        let status = parse_int_strict(response_status).ok_or_else(|| {
            (
                BrowserError::file_transfer(
                    "browser_file_transfer_invalid_response",
                    "response_status must be an integer",
                    400,
                ),
                Vec::new(),
            )
        })?;
        if !(200..300).contains(&status) {
            return Err((
                BrowserError::file_transfer(
                    "browser_file_transfer_upstream_status",
                    format!("Browser received upstream HTTP {status}"),
                    409,
                ),
                Vec::new(),
            ));
        }
        if status == 206 {
            return Err((
                BrowserError::file_transfer(
                    "browser_file_transfer_partial_response",
                    "Partial upstream responses require an explicit range contract",
                    409,
                ),
                Vec::new(),
            ));
        }
        let declared = match content_length {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if s.is_empty() => None,
            Some(v) => {
                let d = parse_int_strict(v).ok_or_else(|| {
                    (
                        BrowserError::file_transfer(
                            "browser_file_transfer_invalid_length",
                            "content_length must be an integer when present",
                            400,
                        ),
                        Vec::new(),
                    )
                })?;
                if d < 0 {
                    None
                } else if d > st.max_bytes {
                    return Err((
                        BrowserError::file_transfer(
                            "browser_file_transfer_too_large",
                            format!("Browser response exceeds the {}-byte limit", st.max_bytes),
                            413,
                        ),
                        Vec::new(),
                    ));
                } else {
                    Some(d)
                }
            }
        };
        let ct = bounded_text(content_type, 200);
        let cd = bounded_text(content_disposition, 1024);
        let sf = bounded_text(suggested_filename, 240);
        if st.phase != "created" {
            let same = st.phase == "started"
                && st.received_bytes == 0
                && st.final_url == final_u
                && st.content_type == ct
                && st.content_disposition == cd
                && st.suggested_filename == sf
                && st.declared_length == declared;
            if same {
                return Ok(json!({
                    "idempotent": true,
                    "response": {
                        "transferId": st.transfer_id,
                        "maxBytes": st.max_bytes,
                        "chunkBytes": MAX_CHUNK_BYTES,
                        "receivedBytes": 0,
                    },
                }));
            }
            return Err((
                BrowserError::file_transfer(
                    "browser_file_transfer_state_conflict",
                    format!("Browser file transfer is already {}", st.phase),
                    409,
                ),
                Vec::new(),
            ));
        }
        Ok(json!({
            "idempotent": false,
            "part_path": st.part_path,
            "metadata": {
                "final_url": final_u,
                "content_type": ct,
                "content_disposition": cd,
                "suggested_filename": sf,
                "declared_length": declared,
            },
            "response": {
                "transferId": st.transfer_id,
                "maxBytes": st.max_bytes,
                "chunkBytes": MAX_CHUNK_BYTES,
                "receivedBytes": 0,
            }
        }))
    }

    pub fn start_commit(
        &mut self,
        transfer_id: &str,
        metadata: &Value,
    ) -> Result<(), BrowserError> {
        let st = self.transfers.get_mut(transfer_id.trim()).ok_or_else(|| {
            BrowserError::file_transfer(
                "browser_file_transfer_not_found",
                "Browser file transfer was not found",
                404,
            )
        })?;
        st.final_url = metadata["final_url"].as_str().unwrap_or("").to_owned();
        st.content_type = metadata["content_type"].as_str().unwrap_or("").to_owned();
        st.content_disposition = metadata["content_disposition"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        st.suggested_filename = metadata["suggested_filename"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        st.declared_length = metadata["declared_length"].as_i64();
        st.phase = "started".to_owned();
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn append_validate(
        &mut self,
        transfer_id: &str,
        sequence: &Value,
        chunk_len: i64,
        chunk_sha256: &str,
        declared_sha256: &str,
        owner_user_id: &str,
        client_id: &str,
        token: &str,
        now: f64,
    ) -> Result<Value, (BrowserError, Vec<String>)> {
        if chunk_len <= 0 {
            return Err((
                BrowserError::file_transfer(
                    "browser_file_transfer_empty_chunk",
                    "Transfer chunks must not be empty",
                    400,
                ),
                Vec::new(),
            ));
        }
        if chunk_len > MAX_CHUNK_BYTES {
            return Err((
                BrowserError::file_transfer(
                    "browser_file_transfer_chunk_too_large",
                    format!("Transfer chunk exceeds the {MAX_CHUNK_BYTES}-byte limit"),
                    413,
                ),
                Vec::new(),
            ));
        }
        let seq = parse_int_strict(sequence).ok_or_else(|| {
            (
                BrowserError::file_transfer(
                    "browser_file_transfer_invalid_sequence",
                    "Chunk sequence must be an integer",
                    400,
                ),
                Vec::new(),
            )
        })?;
        if seq < 0 {
            return Err((
                BrowserError::file_transfer(
                    "browser_file_transfer_invalid_sequence",
                    "Chunk sequence must be non-negative",
                    400,
                ),
                Vec::new(),
            ));
        }
        let supplied = declared_sha256.trim().to_ascii_lowercase();
        if !supplied.is_empty()
            && (!HEX64_RE.is_match(&supplied) || !token_matches(chunk_sha256, &supplied))
        {
            return Err((
                BrowserError::file_transfer(
                    "browser_file_transfer_chunk_digest_mismatch",
                    "Transfer chunk digest did not match its body",
                    409,
                ),
                Vec::new(),
            ));
        }
        let st = self.authorize_mut(transfer_id, owner_user_id, client_id, token, now)?;
        if st.phase != "started" {
            return Err((
                BrowserError::file_transfer(
                    "browser_file_transfer_state_conflict",
                    format!("Cannot append to a transfer in phase {}", st.phase),
                    409,
                ),
                Vec::new(),
            ));
        }
        if seq < st.next_sequence {
            if let Some((prev_len, prev_dig)) = st.chunk_receipts.get(&seq) {
                if *prev_len == chunk_len && prev_dig == chunk_sha256 {
                    return Ok(json!({
                        "duplicate": true,
                        "response": {
                            "transferId": st.transfer_id,
                            "acceptedSequence": seq,
                            "nextSequence": st.next_sequence,
                            "receivedBytes": st.received_bytes,
                            "duplicate": true,
                        }
                    }));
                }
            }
            return Err((
                BrowserError::file_transfer(
                    "browser_file_transfer_chunk_conflict",
                    "A different body was already accepted for this sequence",
                    409,
                ),
                Vec::new(),
            ));
        }
        if seq != st.next_sequence {
            return Err((
                BrowserError::file_transfer(
                    "browser_file_transfer_out_of_order",
                    format!("Expected chunk {}, received {seq}", st.next_sequence),
                    409,
                ),
                Vec::new(),
            ));
        }
        if st.next_sequence > 0 {
            if let Some((prev_size, _)) = st.chunk_receipts.get(&(st.next_sequence - 1)) {
                if *prev_size < MIN_TRANSFER_CHUNK_BYTES {
                    return Err((
                        BrowserError::file_transfer(
                            "browser_file_transfer_short_chunk_not_final",
                            "A sub-minimum transfer chunk must be the final chunk",
                            409,
                        ),
                        Vec::new(),
                    ));
                }
            }
        }
        if let Some(declared) = st.declared_length {
            if st.received_bytes + chunk_len < declared && chunk_len < MIN_TRANSFER_CHUNK_BYTES {
                return Err((
                    BrowserError::file_transfer(
                        "browser_file_transfer_chunk_too_small",
                        "Non-final transfer chunks must meet the minimum size",
                        409,
                    ),
                    Vec::new(),
                ));
            }
        }
        let max_chunks =
            ((st.max_bytes + MIN_TRANSFER_CHUNK_BYTES - 1) / MIN_TRANSFER_CHUNK_BYTES).max(1);
        if seq >= max_chunks {
            return Err((
                BrowserError::file_transfer(
                    "browser_file_transfer_too_many_chunks",
                    "Transfer used more chunks than its bounded byte budget allows",
                    413,
                ),
                Vec::new(),
            ));
        }
        if st.received_bytes + chunk_len > st.max_bytes {
            return Err((
                BrowserError::file_transfer(
                    "browser_file_transfer_too_large",
                    format!("Browser response exceeds the {}-byte limit", st.max_bytes),
                    413,
                ),
                Vec::new(),
            ));
        }
        Ok(json!({
            "duplicate": false,
            "seq": seq,
            "part_path": st.part_path,
            "expected_received_bytes": st.received_bytes,
        }))
    }

    pub fn append_commit(
        &mut self,
        transfer_id: &str,
        seq: i64,
        chunk_len: i64,
        chunk_sha256: &str,
    ) -> Result<Value, BrowserError> {
        let st = self.transfers.get_mut(transfer_id.trim()).ok_or_else(|| {
            BrowserError::file_transfer(
                "browser_file_transfer_not_found",
                "Browser file transfer was not found",
                404,
            )
        })?;
        st.chunk_receipts
            .insert(seq, (chunk_len, chunk_sha256.to_owned()));
        st.received_bytes += chunk_len;
        st.next_sequence += 1;
        Ok(json!({
            "transferId": st.transfer_id,
            "acceptedSequence": seq,
            "nextSequence": st.next_sequence,
            "receivedBytes": st.received_bytes,
            "duplicate": false,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn complete_prepare(
        &mut self,
        transfer_id: &str,
        owner_user_id: &str,
        client_id: &str,
        token: &str,
        total_bytes: &Value,
        chunk_count: &Value,
        guessed_ext: Option<&str>,
        now: f64,
    ) -> Result<Value, (BrowserError, Vec<String>)> {
        let st = self.authorize_mut(transfer_id, owner_user_id, client_id, token, now)?;
        if st.phase == "completed" {
            if let Some(ref rec) = st.receipt {
                return Ok(json!({
                    "already_completed": true,
                    "response": public_receipt(rec),
                }));
            }
        }
        if st.phase != "started" {
            return Err((
                BrowserError::file_transfer(
                    "browser_file_transfer_state_conflict",
                    format!("Cannot complete a transfer in phase {}", st.phase),
                    409,
                ),
                Vec::new(),
            ));
        }
        let exp_bytes = parse_int_strict(total_bytes).ok_or_else(|| {
            (
                BrowserError::file_transfer(
                    "browser_file_transfer_invalid_completion",
                    "total_bytes and chunk_count must be integers",
                    400,
                ),
                Vec::new(),
            )
        })?;
        let exp_chunks = parse_int_strict(chunk_count).ok_or_else(|| {
            (
                BrowserError::file_transfer(
                    "browser_file_transfer_invalid_completion",
                    "total_bytes and chunk_count must be integers",
                    400,
                ),
                Vec::new(),
            )
        })?;
        if exp_bytes != st.received_bytes || exp_chunks != st.next_sequence {
            return Err((
                BrowserError::file_transfer(
                    "browser_file_transfer_incomplete",
                    "Transfer completion totals do not match accepted chunks",
                    409,
                ),
                Vec::new(),
            ));
        }
        if let Some(declared) = st.declared_length {
            if declared != st.received_bytes {
                return Err((
                    BrowserError::file_transfer(
                        "browser_file_transfer_length_mismatch",
                        "Received bytes do not match upstream Content-Length",
                        409,
                    ),
                    Vec::new(),
                ));
            }
        }
        let cd_name = content_disposition_filename(&st.content_disposition);
        let hint = if !cd_name.is_empty() {
            cd_name.as_str()
        } else {
            st.suggested_filename.as_str()
        };
        let filename = safe_filename_core(
            STAGING_FILENAME_PREFIX,
            &st.transfer_id,
            hint,
            &st.final_url,
            &st.content_type,
            "browser-file",
            guessed_ext,
        );
        Ok(json!({
            "already_completed": false,
            "owner_user_id": st.owner_user_id,
            "client_id": st.client_id,
            "profile": st.profile,
            "source_url": st.source_url,
            "final_url": st.final_url,
            "part_path": st.part_path,
            "received_bytes": st.received_bytes,
            "filename": filename,
        }))
    }

    pub fn complete_commit(
        &mut self,
        transfer_id: &str,
        final_path: &str,
        filename: &str,
        sha256_hex: &str,
        now: f64,
    ) -> Result<Value, BrowserError> {
        let st = self.transfers.get_mut(transfer_id.trim()).ok_or_else(|| {
            BrowserError::file_transfer(
                "browser_file_transfer_not_found",
                "Browser file transfer was not found",
                404,
            )
        })?;
        let cd_has_fn = !content_disposition_filename(&st.content_disposition).is_empty();
        let receipt = json!({
            "transferId": st.transfer_id,
            "location": "server_staging",
            "path": final_path,
            "filename": filename,
            "contentType": st.content_type,
            "isAttachment": ATTACHMENT_RE.is_match(&st.content_disposition),
            "hasFilename": cd_has_fn,
            "sizeBytes": st.received_bytes,
            "sha256": sha256_hex,
        });
        st.receipt = Some(receipt.clone());
        st.phase = "completed".to_owned();
        st.last_activity_at = now;
        let src_dom = PyUrlSplit::parse(&st.source_url)
            .ok()
            .and_then(|p| p.hostname())
            .unwrap_or_default();
        let fin_dom = PyUrlSplit::parse(&st.final_url)
            .ok()
            .and_then(|p| p.hostname())
            .unwrap_or_default();
        Ok(json!({
            "response": public_receipt(&receipt),
            "audit": {
                "owner_user_id": st.owner_user_id,
                "browser_client": st.client_id,
                "source_domain": src_dom,
                "final_domain": fin_dom,
                "size_bytes": st.received_bytes,
                "sha256": sha256_hex,
            }
        }))
    }

    pub fn consume_lookup(
        &self,
        transfer_id: &str,
        owner_user_id: &str,
        client_id: &str,
    ) -> Result<Value, BrowserError> {
        let owner = positive_owner(owner_user_id)?;
        let st = self.transfers.get(transfer_id).ok_or_else(|| {
            BrowserError::file_transfer(
                "browser_file_transfer_not_found",
                "Browser file transfer was not found",
                404,
            )
        })?;
        if st.owner_user_id != owner || st.client_id != client_id.trim() {
            return Err(BrowserError::file_transfer(
                "browser_file_transfer_forbidden",
                "Browser file transfer does not belong to this owner/device",
                403,
            ));
        }
        if st.phase != "completed" || st.receipt.is_none() {
            return Err(BrowserError::file_transfer(
                "browser_file_transfer_incomplete",
                "Browser file transfer did not complete",
                409,
            ));
        }
        Ok(json!({
            "transfer_id": st.transfer_id,
            "owner_user_id": st.owner_user_id,
            "client_id": st.client_id,
            "profile": st.profile,
            "source_url": st.source_url,
            "final_url": st.final_url,
            "part_path": st.part_path,
            "receipt": st.receipt.clone().unwrap(),
        }))
    }

    pub fn consume_finish(&mut self, transfer_id: &str, denied: bool) -> Vec<String> {
        let mut del = Vec::new();
        if let Some(st) = self.transfers.remove(transfer_id) {
            if denied {
                if !st.part_path.is_empty() {
                    del.push(st.part_path);
                }
                if let Some(ref rec) = st.receipt {
                    if let Some(p) = rec.get("path").and_then(Value::as_str) {
                        if !p.is_empty() {
                            del.push(p.to_owned());
                        }
                    }
                }
            }
        }
        del
    }

    pub fn abort(
        &mut self,
        transfer_id: &str,
        owner_user_id: &str,
        client_id: &str,
        token: Option<&str>,
        internal: bool,
    ) -> Result<(bool, Vec<String>), BrowserError> {
        let owner = positive_owner(owner_user_id)?;
        let Some(st) = self.transfers.get(transfer_id) else {
            return Ok((false, Vec::new()));
        };
        if st.owner_user_id != owner
            || st.client_id != client_id.trim()
            || (!internal && !token_matches(&st.token, token.unwrap_or("")))
        {
            return Err(BrowserError::file_transfer(
                "browser_file_transfer_forbidden",
                "Browser file transfer does not belong to this owner/device",
                403,
            ));
        }
        let st = self.transfers.remove(transfer_id).unwrap();
        let mut del = Vec::new();
        if !st.part_path.is_empty() {
            del.push(st.part_path);
        }
        if let Some(ref rec) = st.receipt {
            if let Some(p) = rec.get("path").and_then(Value::as_str) {
                if !p.is_empty() {
                    del.push(p.to_owned());
                }
            }
        }
        Ok((true, del))
    }

    pub fn clear_all(&mut self) -> Vec<String> {
        let mut del = Vec::new();
        for (_, st) in self.transfers.drain() {
            if !st.part_path.is_empty() {
                del.push(st.part_path);
            }
            if let Some(ref rec) = st.receipt {
                if let Some(p) = rec.get("path").and_then(Value::as_str) {
                    if !p.is_empty() {
                        del.push(p.to_owned());
                    }
                }
            }
        }
        del
    }
}

fn public_receipt(receipt: &Value) -> Value {
    let mut out = serde_json::Map::new();
    if let Some(m) = receipt.as_object() {
        for k in ["transferId", "location", "sizeBytes", "sha256"] {
            if let Some(v) = m.get(k) {
                out.insert(k.to_owned(), v.clone());
            }
        }
    }
    Value::Object(out)
}

pub fn build_server_stage_receipt(
    final_path: &str,
    filename: &str,
    content_type: &str,
    size_bytes: usize,
    digest: &str,
) -> Value {
    json!({
        "location": "server_staging",
        "path": final_path,
        "filename": filename,
        "contentType": content_type,
        "sizeBytes": size_bytes,
        "sha256": digest,
    })
}

fn parse_int_strict(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        Value::Bool(b) => Some(i64::from(*b)),
        _ => None,
    }
}

/// Plan staging cache reclamation given scanned directory entries:
/// returns `(expired_delete_paths, lru_evict_candidates_in_order)` where each candidate is `(path, size)`.
#[allow(clippy::too_many_arguments)]
pub fn plan_reclaim_staging(
    entries: &[Value],
    protected: &[String],
    now: f64,
    partial_ttl: f64,
    committed_ttl: f64,
    budget_bytes: i64,
    additional_bytes: i64,
    additional_files: i64,
) -> Value {
    let protected_set: HashSet<&str> = protected.iter().map(String::as_str).collect();
    let mut expired_deletes: Vec<String> = Vec::new();
    let mut survivors: Vec<(f64, i64, String)> = Vec::new();

    for entry in entries {
        let Some(m) = entry.as_object() else { continue };
        let name = m.get("name").and_then(Value::as_str).unwrap_or("");
        let path = m.get("path").and_then(Value::as_str).unwrap_or("");
        let mtime = m.get("mtime").and_then(Value::as_f64).unwrap_or(0.0);
        let size = m.get("size").and_then(Value::as_i64).unwrap_or(0);
        let is_committed = name.starts_with(STAGING_FILENAME_PREFIX)
            || name.starts_with(SERVER_DOWNLOAD_FILENAME_PREFIX);
        let is_partial = (name.starts_with(STAGING_PART_PREFIX)
            || name.starts_with(SERVER_DOWNLOAD_PART_PREFIX))
            && name.ends_with(".part");
        if !(is_committed || is_partial) {
            continue;
        }
        let is_prot = protected_set.contains(path);
        if is_partial && is_prot {
            continue;
        }
        let expiry = if is_partial {
            partial_ttl
        } else {
            committed_ttl
        };
        if !is_prot && now - mtime > expiry {
            expired_deletes.push(path.to_owned());
            // Note: Python includes failed deletions in survivors; Python will re-add if unlink fails.
        }
        survivors.push((mtime, size, path.to_owned()));
    }
    survivors.sort_by(|a, b| {
        a.0.total_cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });

    let expired_set: HashSet<&str> = expired_deletes.iter().map(String::as_str).collect();
    let mut remaining: Vec<(f64, i64, String)> = Vec::new();
    let mut lru_candidates: Vec<Value> = Vec::new();
    for (mtime, size, path) in survivors {
        if !expired_set.contains(path.as_str()) {
            remaining.push((mtime, size, path));
        }
    }
    let total_bytes: i64 = remaining.iter().map(|r| r.1).sum();
    let file_count = remaining.len() as i64;
    for (mtime, size, path) in remaining {
        let eligible = !protected_set.contains(path.as_str())
            && (now - mtime >= STAGING_HANDOFF_GRACE_SECONDS);
        if eligible {
            lru_candidates.push(json!({"path": path, "size": size}));
        }
    }
    json!({
        "expired_deletes": expired_deletes,
        "lru_candidates": lru_candidates,
        "surviving_bytes": total_bytes,
        "surviving_files": file_count,
        "budget_bytes": budget_bytes,
        "additional_bytes": additional_bytes,
        "additional_files": additional_files,
        "max_artifacts": MAX_STAGING_ARTIFACTS,
    })
}

pub fn classify_fetch_file_result(
    transfer_id: &str,
    max_bytes: i64,
    result: &Value,
    error: Option<&str>,
) -> Result<(), BrowserError> {
    if let Some(err) = error {
        if !err.is_empty() {
            let limit_message = format!("Browser response exceeds the {max_bytes}-byte limit");
            let prefixed = format!("browser_file_transfer_too_large: {limit_message}");
            if err == limit_message || err == prefixed {
                return Err(BrowserError::file_transfer(
                    "browser_file_transfer_too_large",
                    limit_message,
                    413,
                ));
            }
            if err.starts_with("browser_file_transfer_timeout: ") {
                return Err(BrowserError::file_transfer(
                    "browser_file_transfer_timeout",
                    text_for_log(err, 240),
                    504,
                ));
            }
            if err == "signal is aborted without reason" {
                return Err(BrowserError::file_transfer(
                    "browser_file_transfer_aborted",
                    "Browser file transfer was aborted; cause and stage are unknown (the browser extension returned no abort reason).",
                    502,
                ));
            }
            return Err(BrowserError::file_transfer(
                "browser_file_transfer_command_failed",
                format!("Browser file transfer failed: {}", text_for_log(err, 240)),
                502,
            ));
        }
    }
    let Some(map) = result.as_object() else {
        return Err(BrowserError::file_transfer(
            "browser_file_transfer_invalid_receipt",
            "Browser returned an invalid file-transfer receipt",
            502,
        ));
    };
    let got_id = map.get("transferId").and_then(Value::as_str).unwrap_or("");
    let loc = map.get("location").and_then(Value::as_str).unwrap_or("");
    if got_id != transfer_id || loc != "server_staging" {
        return Err(BrowserError::file_transfer(
            "browser_file_transfer_invalid_receipt",
            "Browser returned a mismatched file-transfer receipt",
            502,
        ));
    }
    Ok(())
}

pub fn prepare_server_stage(
    owner_user_id: &str,
    source_url: &str,
    size_bytes: i64,
    content_type: &str,
    suggested_filename: &str,
    guessed_ext_override: Option<&str>,
) -> Result<Value, BrowserError> {
    let owner = positive_owner(owner_user_id)?;
    let source = validate_http_url(source_url, "source_url")?;
    if size_bytes > MAX_TRANSFER_BYTES {
        return Err(BrowserError::file_transfer(
            "server_download_too_large",
            format!("Server download exceeds the {MAX_TRANSFER_BYTES}-byte hard limit"),
            413,
        ));
    }
    let id = Uuid::new_v4().simple().to_string();
    let part_id = Uuid::new_v4().simple().to_string();
    let filename = safe_filename_core(
        SERVER_DOWNLOAD_FILENAME_PREFIX,
        &id,
        suggested_filename,
        &source,
        content_type,
        "server-file",
        guessed_ext_override,
    );
    let partial_name = format!(".{filename}.{part_id}.part");
    let source_domain = PyUrlSplit::parse(&source)
        .ok()
        .and_then(|p| p.hostname())
        .unwrap_or_default();
    Ok(json!({
        "owner": owner,
        "source": source,
        "filename": filename,
        "partial_name": partial_name,
        "source_domain": source_domain,
        "content_type": bounded_text(content_type, 256),
    }))
}

pub fn prepare_fetch_file(
    owner_user_id: &str,
    client_id: &str,
    url: &str,
    timeout: i64,
) -> Result<Value, BrowserError> {
    let owner = positive_owner(owner_user_id)?;
    let device = client_id.trim().to_owned();
    let source = validate_http_url(url, "url")?;
    let command_timeout =
        (if timeout == 0 { 35 } else { timeout }).clamp(35, MAX_TRANSFER_COMMAND_TIMEOUT_SECONDS);
    let timeout_ms = (command_timeout - 10) * 1000;
    Ok(json!({
        "owner": owner,
        "device": device,
        "source": source,
        "command_timeout": command_timeout,
        "timeout_ms": timeout_ms,
    }))
}

pub fn build_fetch_file_params(source: &str, transfer: &Value, timeout_ms: i64) -> Value {
    json!({
        "url": source,
        "transferId": transfer.get("transferId").cloned().unwrap_or(Value::Null),
        "transferToken": transfer.get("transferToken").cloned().unwrap_or(Value::Null),
        "maxBytes": transfer.get("maxBytes").cloned().unwrap_or(Value::Null),
        "chunkBytes": transfer.get("chunkBytes").cloned().unwrap_or(Value::Null),
        "timeoutMs": timeout_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_prepare_server_stage_and_fetch_file() {
        let st = prepare_server_stage(
            "41",
            "https://files.example.test/doc.pdf",
            1024,
            "application/pdf",
            "report.pdf",
            None,
        )
        .unwrap();
        assert_eq!(st["owner"], "41");
        assert_eq!(st["source_domain"], "files.example.test");
        assert!(st["filename"]
            .as_str()
            .unwrap()
            .starts_with(SERVER_DOWNLOAD_FILENAME_PREFIX));
        assert!(prepare_server_stage(
            "41",
            "https://files.example.test/doc.pdf",
            MAX_TRANSFER_BYTES + 1,
            "",
            "",
            None,
        )
        .is_err());
        let ff = prepare_fetch_file("41", " dev1 ", "https://a.test/x.zip", 10).unwrap();
        assert_eq!(ff["device"], "dev1");
        assert_eq!(ff["command_timeout"], 35);
        assert_eq!(ff["timeout_ms"], 25_000);
        let p = build_fetch_file_params(
            "https://a.test/x.zip",
            &json!({"transferId": "t1", "transferToken": "tok", "maxBytes": 100, "chunkBytes": 16384}),
            25_000,
        );
        assert_eq!(p["transferId"], "t1");
        assert_eq!(p["timeoutMs"], 25_000);
        let rec = build_server_stage_receipt("/tmp/a.pdf", "a.pdf", "application/pdf", 12, "abc");
        assert_eq!(rec["location"], "server_staging");
        assert_eq!(rec["sizeBytes"], 12);
    }

    #[test]
    fn test_filename_and_disposition() {
        assert_eq!(
            content_disposition_filename("attachment; filename*=UTF-8''hello%20world.pdf"),
            "hello world.pdf"
        );
        let name = safe_filename_core(
            STAGING_FILENAME_PREFIX,
            "abc123",
            "../../etc/passwd.pdf",
            "https://a.test/x",
            "application/pdf",
            "browser-file",
            None,
        );
        assert_eq!(name, "browser-transfer-abc123-passwd.pdf");
    }

    #[test]
    fn test_transfer_lifecycle() {
        let mut store = TransferStoreInstance::new(180);
        let created = store
            .create(
                "41",
                "dev1",
                "p1",
                "https://a.test/f.pdf",
                &json!(100000),
                10.0,
                "/tmp/{name}",
            )
            .unwrap();
        let tid = created["response"]["transferId"]
            .as_str()
            .unwrap()
            .to_owned();
        let tok = created["response"]["transferToken"]
            .as_str()
            .unwrap()
            .to_owned();
        let prep = store
            .start_prepare(
                &tid,
                "41",
                "dev1",
                &tok,
                "https://a.test/f.pdf",
                &json!(200),
                "application/pdf",
                "attachment; filename=\"doc.pdf\"",
                Some(&json!(5)),
                "",
                11.0,
            )
            .unwrap();
        store.start_commit(&tid, &prep["metadata"]).unwrap();
        let dig = hex::encode(Sha256::digest(b"hello"));
        store
            .append_validate(&tid, &json!(0), 5, &dig, &dig, "41", "dev1", &tok, 12.0)
            .unwrap();
        let app = store.append_commit(&tid, 0, 5, &dig).unwrap();
        assert_eq!(app["receivedBytes"], 5);
        let cp = store
            .complete_prepare(&tid, "41", "dev1", &tok, &json!(5), &json!(1), None, 13.0)
            .unwrap();
        assert!(cp["filename"].as_str().unwrap().ends_with("-doc.pdf"));
    }
}
