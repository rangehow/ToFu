//! Pure channel outbound attachment classification, record building, Markdown link extraction, and degraded notes.

use std::collections::HashSet;
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::channels::contracts::channels_contract;
use crate::error::RpcError;
use crate::util::py_str_or_empty;

const MIB: i64 = 1024 * 1024;

static ARTIFACT_FILE_URL: OnceLock<Regex> = OnceLock::new();
static ARTIFACT_IMAGE_URL: OnceLock<Regex> = OnceLock::new();
static SLIDES_FILE_URL: OnceLock<Regex> = OnceLock::new();
static LINK_RE: OnceLock<Regex> = OnceLock::new();
static SCHEME_RE: OnceLock<Regex> = OnceLock::new();

fn artifact_file_re() -> &'static Regex {
    ARTIFACT_FILE_URL.get_or_init(|| {
        Regex::new(r"^/api/artifacts/([A-Za-z0-9_-]{1,64})/(?:download|raw|view)(?:\?[^#]*)?$")
            .expect("valid regex")
    })
}

fn artifact_image_re() -> &'static Regex {
    ARTIFACT_IMAGE_URL.get_or_init(|| {
        Regex::new(r"^/api/response-assets/([A-Za-z0-9_-]{1,64})(?:\?[^#]*)?$")
            .expect("valid regex")
    })
}

fn slides_file_re() -> &'static Regex {
    SLIDES_FILE_URL.get_or_init(|| {
        Regex::new(r"^/api/(?:v[14]/)?slides/([A-Za-z0-9_-]{1,64})/file(?:\?[^#]*)?$")
            .expect("valid regex")
    })
}

fn link_re() -> &'static Regex {
    LINK_RE.get_or_init(|| {
        Regex::new(
            r#"!?\[(?:[^\[\]\n]|\[[^\[\]\n]*\])*\]\(\s*(<[^<>\n]+>|[^\s()<>]+)(?:\s+(?:"[^"\n]*"|'[^'\n]*'|\([^()\n]*\)))?\s*\)"#,
        )
        .expect("valid link regex")
    })
}

fn scheme_re() -> &'static Regex {
    SCHEME_RE.get_or_init(|| Regex::new(r"^([A-Za-z][A-Za-z0-9+.-]*):").expect("valid scheme"))
}

pub fn size_below_bytes() -> i64 {
    channels_contract()["x-dxAttachments"]["sizeBelowBytes"]
        .as_i64()
        .unwrap_or(100 * MIB)
}

pub fn dx_types() -> &'static Map<String, Value> {
    channels_contract()["x-dxAttachments"]["types"]
        .as_object()
        .expect("x-dxAttachments.types")
}

pub fn limits_text() -> String {
    let types = dx_types();
    let mut images: Vec<&str> = Vec::new();
    let mut files: Vec<&str> = Vec::new();
    for (suffix, spec) in types {
        if let Some(kind) = spec
            .as_array()
            .and_then(|a| a.first())
            .and_then(Value::as_str)
        {
            if kind == "image" {
                images.push(suffix.as_str());
            } else if kind == "file" {
                files.push(suffix.as_str());
            }
        }
    }
    images.sort_unstable();
    files.sort_unstable();
    format!(
        "大象 accepts images ({}) and files ({}) under {} MiB each",
        images.join(", "),
        files.join(", "),
        size_below_bytes() / MIB
    )
}

fn file_suffix(name: &str) -> String {
    // Match Python `Path(name).suffix.lower().lstrip('.')`.
    // In Python, Path(".bashrc").suffix == "" and Path("a.b.txt").suffix == ".txt".
    let base = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(name);
    let trimmed = base.trim_start_matches('.');
    match trimmed.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => ext.to_ascii_lowercase(),
        _ => String::new(),
    }
}

pub fn classify(name: &str) -> Result<(String, String), RpcError> {
    let suffix = file_suffix(name);
    let types = dx_types();
    let Some(arr) = types.get(&suffix).and_then(Value::as_array) else {
        return Err(RpcError::channel(
            "attachment_type_unsupported",
            format!(
                "{name}: {} (documented upload types); zip other files or convert them to PDF",
                limits_text()
            ),
        ));
    };
    let kind = arr
        .first()
        .and_then(Value::as_str)
        .unwrap_or("file")
        .to_string();
    let mime = arr
        .get(1)
        .and_then(Value::as_str)
        .unwrap_or("application/octet-stream")
        .to_string();
    Ok((kind, mime))
}

pub fn named_kind(name: &str, guessed_mime: Option<&str>) -> (String, String) {
    let suffix = file_suffix(name);
    if let Some(arr) = dx_types().get(&suffix).and_then(Value::as_array) {
        let kind = arr
            .first()
            .and_then(Value::as_str)
            .unwrap_or("file")
            .to_string();
        let mime = arr
            .get(1)
            .and_then(Value::as_str)
            .unwrap_or("application/octet-stream")
            .to_string();
        return (kind, mime);
    }
    let mime = guessed_mime
        .filter(|s| !s.is_empty())
        .unwrap_or("application/octet-stream")
        .to_string();
    ("file".to_string(), mime)
}

/// Validate an outbound attachment path (forbids empty, NUL, control chars,
/// `..` parent traversal segments, and sensitive credential dotfiles such as
/// `.env`, `.ssh`, `.aws/credentials`, or private keys).
pub fn validate_attachment_path(raw: &str) -> Result<(), RpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') || trimmed.chars().any(char::is_control) {
        return Err(RpcError::channel(
            "attachment_path_invalid",
            "Attachment path must be non-empty without NUL or control characters",
        ));
    }
    for seg in trimmed.split(['/', '\\']) {
        if seg == ".." {
            return Err(RpcError::channel(
                "attachment_path_invalid",
                format!("{raw}: a path may not contain \"..\""),
            ));
        }
        let lower = seg.to_ascii_lowercase();
        if lower == ".env"
            || lower.starts_with(".env.")
            || lower == ".ssh"
            || lower == "id_rsa"
            || lower == "id_ed25519"
            || lower == "id_ecdsa"
            || lower == ".npmrc"
            || lower == ".netrc"
            || lower.ends_with(".pem")
            || lower.ends_with(".key")
            || lower.ends_with(".p12")
            || lower.ends_with(".pfx")
        {
            return Err(RpcError::channel(
                "attachment_secret",
                format!("{raw}: refusing to attach sensitive credential file '{seg}'"),
            ));
        }
    }
    Ok(())
}

/// Scan outbound attachment text/bytes for raw secret material (`no_credentials`
/// policy) and return an `attachment_secret` refusal if credentials are detected.
pub fn scan_attachment_bytes_for_secrets(name: &str, bytes: &[u8]) -> Result<(), RpcError> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Ok(());
    };
    const PEM_MARKERS: &[&str] = &[
        "BEGIN PRIVATE KEY",
        "BEGIN RSA PRIVATE KEY",
        "BEGIN OPENSSH PRIVATE KEY",
        "BEGIN EC PRIVATE KEY",
        "BEGIN PGP PRIVATE KEY BLOCK",
    ];
    for marker in PEM_MARKERS {
        if text.contains(marker) {
            return Err(RpcError::channel(
                "attachment_secret",
                format!("{name}: attachment contains private key material ({marker})"),
            ));
        }
    }
    const PREFIX_MARKERS: &[&str] = &[
        "sk-ant-",
        "sk-proj-",
        "sk-live-",
        "ghp_",
        "gho_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
        "AKIA",
        "AIza",
    ];
    let raw_bytes = text.as_bytes();
    for marker in PREFIX_MARKERS {
        for (pos, _) in text.match_indices(marker) {
            let boundary_ok = pos == 0
                || !(raw_bytes[pos - 1].is_ascii_alphanumeric()
                    || raw_bytes[pos - 1] == b'_'
                    || raw_bytes[pos - 1] == b'-');
            let after = pos + marker.len();
            if boundary_ok && raw_bytes.get(after).is_some_and(u8::is_ascii_alphanumeric) {
                return Err(RpcError::channel(
                    "attachment_secret",
                    format!("{name}: attachment contains credential token prefix '{marker}'"),
                ));
            }
        }
    }
    Ok(())
}

pub fn build_record(
    name: &str,
    data_size: i64,
    sha256: &str,
    source: Value,
    carried: bool,
    guessed_mime: Option<&str>,
) -> Result<Value, RpcError> {
    let (kind, mime) = if carried {
        let km = classify(name)?;
        if data_size >= size_below_bytes() {
            return Err(RpcError::channel(
                "attachment_too_large",
                format!(
                    "{name} is {:.1} MiB; {}",
                    (data_size as f64) / (MIB as f64),
                    limits_text()
                ),
            ));
        }
        km
    } else {
        named_kind(name, guessed_mime)
    };
    Ok(json!({
        "name": name,
        "type": mime,
        "size": data_size,
        "sha256": sha256,
        "kind": kind,
        "renditionOf": Value::Null,
        "source": source,
        "state": "pending",
        "error": Value::Null,
    }))
}

pub fn degraded_note(record: &Value, platform: &str) -> String {
    let source = record.get("source").and_then(Value::as_object);
    let store = source
        .and_then(|s| s.get("store"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let artifact = py_str_or_empty(source.and_then(|s| s.get("artifact")));
    let link = match store {
        "file" => Some(format!("/api/artifacts/{artifact}/download")),
        "asset" => Some(format!("/api/response-assets/{artifact}")),
        _ => None,
    };
    let where_str = match link {
        Some(l) => format!("；在 Tofu 中打开：{l}"),
        None => String::new(),
    };
    let name = record.get("name").and_then(Value::as_str).unwrap_or("");
    format!("（未附上 {name}：{platform} 不支持发送文件{where_str}。）")
}

pub fn artifact_source(reference: &str, conversation_id: &str) -> Option<Value> {
    if let Some(cap) = artifact_file_re().captures(reference) {
        return Some(json!({
            "artifact": cap.get(1).map(|m| m.as_str()).unwrap_or(""),
            "store": "file",
            "conversationId": conversation_id,
        }));
    }
    if let Some(cap) = artifact_image_re().captures(reference) {
        return Some(json!({
            "artifact": cap.get(1).map(|m| m.as_str()).unwrap_or(""),
            "store": "asset",
            "conversationId": conversation_id,
        }));
    }
    None
}

pub fn slides_task_id(reference: &str) -> Option<String> {
    slides_file_re()
        .captures(reference)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
}

/// Strip fenced code blocks matching Python `^ {0,3}(`{3,}|~{3,})[^\n]*\n.*?^ {0,3}\1[ \t]*$` (MULTILINE|DOTALL).
fn strip_fenced_blocks(markdown: &str) -> String {
    // Split preserving line boundaries with byte offsets.
    let bytes = markdown.as_bytes();
    let mut lines: Vec<(usize, usize, &str)> = Vec::new();
    let mut pos = 0;
    while pos < bytes.len() {
        let start = pos;
        while pos < bytes.len() && bytes[pos] != b'\n' {
            pos += 1;
        }
        let line_no_nl = &markdown[start..pos];
        if pos < bytes.len() && bytes[pos] == b'\n' {
            pos += 1;
        }
        lines.push((start, pos, line_no_nl));
    }

    let mut out = String::with_capacity(markdown.len());
    let mut i = 0;
    while i < lines.len() {
        let (start, end, line) = lines[i];
        if let Some(fence) = parse_opening_fence(line) {
            // Only matches if there was a trailing newline after opening line.
            if end > start && markdown[start..end].ends_with('\n') {
                // Find the earliest closing line matching `^ {0,3}<fence>[ \t]*$`.
                let mut close_idx = None;
                for (j, &(_, _, cand)) in lines.iter().enumerate().skip(i + 1) {
                    if is_closing_fence(cand, fence) {
                        close_idx = Some(j);
                        break;
                    }
                }
                if let Some(cidx) = close_idx {
                    out.push('\n');
                    // Note: Python regex `$` matches BEFORE the trailing `\n` of the closing line,
                    // so the `\n` after the closing fence line remains in the output!
                    let (cstart, cend, _) = lines[cidx];
                    if cend > cstart && markdown[cstart..cend].ends_with('\n') {
                        out.push('\n');
                    }
                    i = cidx + 1;
                    continue;
                }
            }
        }
        out.push_str(&markdown[start..end]);
        i += 1;
    }
    out
}

fn parse_opening_fence(line: &str) -> Option<&str> {
    let spaces = line.bytes().take_while(|&b| b == b' ').count();
    if spaces > 3 {
        return None;
    }
    let rest = &line[spaces..];
    let first = *rest.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let count = rest.bytes().take_while(|&b| b == first).count();
    if count < 3 {
        return None;
    }
    Some(&rest[..count])
}

fn is_closing_fence(line: &str, fence: &str) -> bool {
    let spaces = line.bytes().take_while(|&b| b == b' ').count();
    if spaces > 3 {
        return false;
    }
    let rest = &line[spaces..];
    if let Some(after) = rest.strip_prefix(fence) {
        after.bytes().all(|b| b == b' ' || b == b'\t')
    } else {
        false
    }
}

/// Strip inline code spans matching Python `(`+)[^`].*?\1` (DOTALL), replacing each with `" "`.
fn strip_inline_code(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while let Some(ch) = text[i..].chars().next() {
        if ch == '`' {
            let run_start = i;
            let mut k = 0;
            while i < bytes.len() && bytes[i] == b'`' {
                i += 1;
                k += 1;
            }
            // Now `i` is the first byte after the opening backtick run (which is not '`', or EOF).
            if let Some(first_after) = text[i..].chars().next() {
                // Advance past the one `[^`]` character (handle multi-byte UTF-8 char).
                let search_from = i + first_after.len_utf8();
                let needle = "`".repeat(k);
                if let Some(rel_pos) = text[search_from..].find(&needle) {
                    out.push(' ');
                    i = search_from + rel_pos + k;
                    continue;
                }
            }
            // No closing match: emit the opening backticks literally and continue from `i`.
            out.push_str(&text[run_start..i]);
        } else {
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

pub fn linked_references(markdown: &str) -> Vec<String> {
    let stripped = strip_inline_code(&strip_fenced_blocks(markdown));
    let mut targets: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for cap in link_re().captures_iter(&stripped) {
        let mut target = cap.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
        if target.starts_with('<') && target.ends_with('>') && target.len() >= 2 {
            target = target[1..target.len() - 1].trim().to_string();
        }
        if !target.is_empty() && !target.starts_with('#') && seen.insert(target.clone()) {
            targets.push(target);
        }
    }
    targets
}

pub fn identities(records: &[Value]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for r in records {
        if let Some(obj) = r.as_object() {
            if obj.get("renditionOf").map(Value::is_null).unwrap_or(true) {
                let name = obj
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let sha = obj
                    .get("sha256")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                out.push((name, sha));
            }
        }
    }
    out
}

pub fn scheme_of(reference: &str) -> Option<String> {
    scheme_re()
        .captures(reference)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_ascii_lowercase())
}

pub fn dispatch(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "channels.attachments.limits_text" => Ok(json!({ "text": limits_text() })),
        "channels.attachments.classify" => {
            let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
            let (kind, mime) = classify(name)?;
            Ok(json!({ "kind": kind, "mime": mime }))
        }
        "channels.attachments.build_record" => {
            let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
            let data_size = payload
                .get("data_size")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let sha256 = payload.get("sha256").and_then(Value::as_str).unwrap_or("");
            let source = payload.get("source").cloned().unwrap_or_else(|| json!({}));
            let carried = payload
                .get("carried")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let guessed_mime = payload.get("guessed_mime").and_then(Value::as_str);
            Ok(json!({
                "record": build_record(name, data_size, sha256, source, carried, guessed_mime)?
            }))
        }
        "channels.attachments.degraded_note" => {
            let record = payload
                .get("record")
                .ok_or_else(|| RpcError::value("record required"))?;
            let platform = payload
                .get("platform")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(json!({ "note": degraded_note(record, platform) }))
        }
        "channels.attachments.artifact_source" => {
            let reference = payload
                .get("reference")
                .and_then(Value::as_str)
                .unwrap_or("");
            let conv_id = payload
                .get("conversation_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(json!({
                "source": artifact_source(reference, conv_id).unwrap_or(Value::Null),
                "slides_task_id": slides_task_id(reference).map(Value::String).unwrap_or(Value::Null),
            }))
        }
        "channels.attachments.linked_references" => {
            let md = payload
                .get("markdown")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(json!({ "references": linked_references(md) }))
        }
        "channels.attachments.identities" => {
            let arr = payload
                .get("records")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let ids: Vec<Value> = identities(arr)
                .into_iter()
                .map(|(n, s)| json!([n, s]))
                .collect();
            Ok(json!({ "identities": ids }))
        }
        "channels.attachments.scheme" => {
            let reference = payload
                .get("reference")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(json!({ "scheme": scheme_of(reference) }))
        }
        "channels.attachments.snapshot_error" => {
            let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
            let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
            let where_str = payload.get("where").and_then(Value::as_str).unwrap_or("");
            let msg = payload.get("message").and_then(Value::as_str).unwrap_or("");
            let roots: Vec<String> = payload
                .get("roots")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            match kind {
                "permission" => Err(RpcError::channel(
                    "attachment_outside_workspace",
                    format!("{path} is outside {where_str}; attach a file inside one of its roots ({})", roots.join(", ")),
                )),
                "os_symlink" => Err(RpcError::channel(
                    "attachment_symlink",
                    format!("{path} is, or passes through, a symbolic link; attach the real file inside {where_str}"),
                )),
                "os_not_found" => Err(RpcError::channel(
                    "attachment_not_found",
                    format!("{path} does not exist in {where_str}"),
                )),
                "os_other" => Err(RpcError::channel(
                    "attachment_unreadable",
                    format!("{path} cannot be read ({msg})"),
                )),
                "value" => {
                    if msg == "Invalid project path" {
                        Err(RpcError::channel(
                            "attachment_path_invalid",
                            format!("{path}: a path may not contain \"..\" or NUL; give the file's path inside {where_str}"),
                        ))
                    } else if msg.contains("regular file") {
                        Err(RpcError::channel(
                            "attachment_not_a_file",
                            format!("{path} is not a non-empty regular file"),
                        ))
                    } else {
                        Err(RpcError::channel(
                            "attachment_changed",
                            format!("{path} changed while it was read; try again"),
                        ))
                    }
                }
                _ => Err(RpcError::channel("attachment_unreadable", msg)),
            }
        }
        "channels.attachments.check_size" => {
            let size = payload.get("size").and_then(Value::as_i64).unwrap_or(0);
            let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
            if size >= size_below_bytes() {
                let mib = (size as f64) / (1024.0 * 1024.0);
                return Err(RpcError::channel(
                    "attachment_too_large",
                    format!("{name} is {mib:.1} MiB; {}", limits_text()),
                ));
            }
            Ok(json!({ "ok": true }))
        }
        "channels.attachments.validate_entries" => {
            let Some(entries) = payload.get("entries").and_then(Value::as_array) else {
                return Err(RpcError::channel(
                    "invalid_attachments",
                    "attachments must be a non-empty list of {path} or {path, project} objects",
                ));
            };
            if entries.is_empty() || !entries.iter().all(Value::is_object) {
                return Err(RpcError::channel(
                    "invalid_attachments",
                    "attachments must be a non-empty list of {path} or {path, project} objects",
                ));
            }
            let mut parsed = Vec::with_capacity(entries.len());
            for entry in entries {
                let Some(obj) = entry.as_object() else {
                    return Err(RpcError::channel(
                        "invalid_attachments",
                        "Each attachment must be an object",
                    ));
                };
                let has_path = obj.contains_key("path");
                let valid = (obj.len() == 1 && has_path)
                    || (obj.len() == 2
                        && has_path
                        && (obj.contains_key("project") || obj.contains_key("worker")));
                if !valid {
                    return Err(RpcError::channel(
                        "invalid_attachments",
                        "Each attachment is {path}, {path, project} or {path, worker}",
                    ));
                }
                let raw_path = obj
                    .get("path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                validate_attachment_path(raw_path)?;
                if obj.contains_key("project") {
                    let p = obj
                        .get("project")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    if p.is_empty() || raw_path.is_empty() {
                        return Err(RpcError::channel(
                            "invalid_attachments",
                            "A project attachment is {path, project} with both non-empty",
                        ));
                    }
                    parsed.push(json!({ "mode": "project", "project": p, "path": obj["path"] }));
                } else if obj.contains_key("worker") {
                    let w = obj
                        .get("worker")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    if w.is_empty() || raw_path.is_empty() {
                        return Err(RpcError::channel(
                            "invalid_attachments",
                            "A Worker attachment is {path, worker} with both non-empty",
                        ));
                    }
                    parsed.push(json!({ "mode": "worker", "worker": w, "path": obj["path"] }));
                } else {
                    parsed.push(json!({ "mode": "path", "path": obj["path"] }));
                }
            }
            Ok(json!({ "entries": parsed }))
        }
        "channels.attachments.image_filename" => {
            let art = payload
                .get("artifact")
                .and_then(Value::as_str)
                .unwrap_or("");
            let mime = payload.get("mime").and_then(Value::as_str).unwrap_or("");
            let suffix = match mime {
                "image/png" => "png",
                "image/jpeg" => "jpg",
                "image/gif" => "gif",
                "image/bmp" => "bmp",
                other => other.rsplit('/').next().unwrap_or(""),
            };
            let prefix: String = art.chars().take(8).collect();
            Ok(json!({ "name": format!("image-{prefix}.{suffix}") }))
        }
        "channels.attachments.error_suffix" => {
            let supported = crate::channels::contracts::protocol_contract()
                .pointer("/x-attachmentSources/supportedPath")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(json!({
                "suffix": format!(
                    "A file of one of the owner's registered projects is attached as {{\"path\": <its path in the project>, \"project\": <the project root, as get_router_projects lists it>}}. {supported}"
                )
            }))
        }
        _ => Err(RpcError::unknown_op(op)),
    }
}
