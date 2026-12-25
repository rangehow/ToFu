//! `operations_pkg/_conversation_portable_import`: atomic import of passive
//! portable chat transcripts and their staged/verified original attachments.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

use serde_json::{json, Map, Value};

use super::support::{load, now_ms, prefix_chars};
use crate::codec::{self, py_eq};
use crate::error::{fail, internal, OpResult};
use crate::json::{self, float_value, python_str, truthy};
use crate::ops::knowledge::{
    knowledge_document_create, knowledge_document_find_digest, safe_stored_name, validate_document,
};
use crate::ops::turns::append_conversation_change;
use crate::ops::turns::projection_with_stable_segments;
use crate::params;
use crate::payload::{integer, required_text, Payload};
use crate::session::{Session, SqlValue};

const PROVENANCE_KEY: &str = "_portableImport";
const REPLAY_KEYS: [&str; 4] = ["conversation_id", "source_id", "source_conversation_id", "content_hash"];
const CHAT_KEYS: [&str; 8] = [
    "conversation_id",
    "title",
    "source_id",
    "source_conversation_id",
    "source_revision",
    "content_hash",
    "project_label",
    "messages",
];
const MESSAGE_KEYS: [&str; 5] = ["role", "text", "turnId", "messageId", "originals"];

type PassiveMessage = (&'static str, Map<String, Value>, Vec<String>);

fn invalid<T>(field: &str) -> OpResult<T> {
    fail("database_protocol_error", format!("Invalid portable import {field}"))
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_identity(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn digest(value: Option<&Value>) -> OpResult<String> {
    match value {
        Some(Value::String(text)) if is_sha256(text) => Ok(text.clone()),
        _ => invalid("digest"),
    }
}

fn identity(raw: &Map<String, Value>, key: &str) -> OpResult<String> {
    match raw.get(key) {
        Some(Value::String(text)) if is_identity(text) => Ok(text.clone()),
        _ => invalid(key),
    }
}

fn objects<'a>(items: Option<&'a Value>, field: &str) -> OpResult<Vec<&'a Map<String, Value>>> {
    let Some(Value::Array(list)) = items else {
        return invalid(field);
    };
    let mut out = Vec::with_capacity(list.len());
    for item in list {
        let Value::Object(map) = item else {
            return invalid(field);
        };
        out.push(map);
    }
    Ok(out)
}

fn parse_message(raw: &Map<String, Value>) -> OpResult<PassiveMessage> {
    let role = raw.get("role").and_then(Value::as_str);
    let text = raw.get("text").and_then(Value::as_str);
    let actor = match role {
        Some("user") => "human",
        Some("assistant") => "assistant",
        _ => return invalid("message"),
    };
    if raw.keys().any(|key| !MESSAGE_KEYS.contains(&key.as_str())) {
        return invalid("message");
    }
    let Some(text) = text else {
        return invalid("message");
    };
    let originals = match raw.get("originals") {
        None => &[][..],
        Some(Value::Array(items)) => items.as_slice(),
        Some(_) => return invalid("originals"),
    };
    let mut ids = Map::new();
    for key in ["turnId", "messageId"] {
        if raw.contains_key(key) {
            ids.insert(key.into(), Value::String(identity(raw, key)?));
        }
    }
    let mut projection = Map::new();
    projection.insert("content".into(), Value::String(text.to_owned()));
    if !ids.is_empty() {
        projection.insert(PROVENANCE_KEY.into(), Value::Object(ids));
    }
    let mut digests = Vec::with_capacity(originals.len());
    for item in originals {
        digests.push(digest(Some(item))?);
    }
    Ok((actor, projection, digests))
}

fn provenance(conv_id: &str, chat: &Map<String, Value>) -> OpResult<Map<String, Value>> {
    let project_label = match chat.get("project_label") {
        None => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(_) => return invalid("project_label"),
    };
    let source_id = identity(chat, "source_id")?;
    let source_conversation_id = identity(chat, "source_conversation_id")?;
    let source_revision = integer(chat, "source_revision", None, Some(0), None)?;
    let content_hash = digest(chat.get("content_hash"))?;
    let mut map = Map::new();
    map.insert("conversation_id".into(), Value::String(conv_id.to_owned()));
    map.insert("source_id".into(), Value::String(source_id));
    map.insert("source_conversation_id".into(), Value::String(source_conversation_id));
    map.insert("source_revision".into(), Value::from(source_revision));
    map.insert("content_hash".into(), Value::String(content_hash));
    map.insert("project_label".into(), Value::String(project_label));
    Ok(map)
}

type StagedMap = HashMap<String, Map<String, Value>>;
type VerifiedMap = HashMap<String, (String, String)>;

fn candidates(payload: &Payload, user_id: i64) -> OpResult<(StagedMap, VerifiedMap)> {
    let mut staged: StagedMap = HashMap::new();
    let mut verified: VerifiedMap = HashMap::new();
    let mut ids: HashSet<String> = HashSet::new();
    let empty_docs = Value::Array(Vec::new());
    for entry in objects(Some(payload.get("documents").unwrap_or(&empty_docs)), "documents")? {
        let valid_keys = entry.len() == 3
            && entry.contains_key("user_id")
            && entry.contains_key("document_id")
            && entry.contains_key("document");
        let valid_owner = entry.get("user_id").and_then(json::as_strict_int) == Some(user_id);
        let document = entry.get("document").and_then(Value::as_object);
        let valid_doc = document.is_some_and(|doc| {
            doc.get("scope").and_then(Value::as_str) == Some("attachment")
                && doc.get("assets") == Some(&Value::Array(Vec::new()))
                && doc.get("chunks") == Some(&Value::Array(Vec::new()))
                && doc.get("chunk_count").and_then(json::as_strict_int) == Some(0)
        });
        if !valid_keys || !valid_owner || !valid_doc {
            return invalid("staged attachment");
        }
        let doc = document.expect("validated document object");
        let sha = digest(doc.get("sha256"))?;
        let doc_id = identity(entry, "document_id")?;
        if staged.contains_key(&sha) || ids.contains(&doc_id) || doc.get("id").and_then(Value::as_str) != Some(&doc_id)
        {
            return invalid("duplicate or mismatched staged attachment");
        }
        validate_document(entry)?;
        staged.insert(sha, entry.clone());
        ids.insert(doc_id);
    }
    let empty_witnesses = Value::Object(Map::new());
    let Some(Value::Object(witnesses)) = Some(payload.get("verified_originals").unwrap_or(&empty_witnesses)) else {
        return invalid("verified originals");
    };
    for (raw_digest, raw_witness) in witnesses {
        let sha = digest(Some(&Value::String(raw_digest.clone())))?;
        let Value::Object(witness) = raw_witness else {
            return invalid("verified original");
        };
        if staged.contains_key(&sha)
            || witness.len() != 2
            || !witness.contains_key("document_id")
            || !witness.contains_key("stored_name")
        {
            return invalid("verified original");
        }
        let doc_id = identity(witness, "document_id")?;
        if ids.contains(&doc_id) {
            return invalid("duplicate original document identity");
        }
        let stored_name = safe_stored_name(witness)?;
        if stored_name.contains('\0') {
            return invalid("verified original basename");
        }
        verified.insert(sha, (doc_id.clone(), stored_name));
        ids.insert(doc_id);
    }
    Ok((staged, verified))
}

/// `urllib.parse.quote(text, safe="")` for ASCII/UTF-8 percent encoding.
fn quote_all(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-' | b'~') {
            out.push(*byte as char);
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// `mimetypes.guess_type(name, strict=True)[0]` aligned with CPython on Linux.
fn guess_mime_type(name: &str) -> String {
    static TYPES: OnceLock<HashMap<String, String>> = OnceLock::new();
    let table = TYPES.get_or_init(|| {
        let mut map: HashMap<String, String> = [
            (".a", "application/octet-stream"),
            (".ai", "application/postscript"),
            (".aif", "audio/x-aiff"),
            (".aifc", "audio/x-aiff"),
            (".aiff", "audio/x-aiff"),
            (".au", "audio/basic"),
            (".avi", "video/x-msvideo"),
            (".bat", "text/plain"),
            (".bin", "application/octet-stream"),
            (".bmp", "image/bmp"),
            (".c", "text/plain"),
            (".cdf", "application/x-netcdf"),
            (".csh", "application/x-csh"),
            (".css", "text/css"),
            (".csv", "text/csv"),
            (".dll", "application/octet-stream"),
            (".doc", "application/msword"),
            (".dot", "application/msword"),
            (".dvi", "application/x-dvi"),
            (".eml", "message/rfc822"),
            (".eps", "application/postscript"),
            (".etx", "text/x-setext"),
            (".exe", "application/octet-stream"),
            (".gif", "image/gif"),
            (".gtar", "application/x-gtar"),
            (".h", "text/plain"),
            (".hdf", "application/x-hdf"),
            (".htm", "text/html"),
            (".html", "text/html"),
            (".ico", "image/vnd.microsoft.icon"),
            (".ief", "image/ief"),
            (".jpe", "image/jpeg"),
            (".jpeg", "image/jpeg"),
            (".jpg", "image/jpeg"),
            (".js", "text/javascript"),
            (".json", "application/json"),
            (".ksh", "text/plain"),
            (".latex", "application/x-latex"),
            (".m1v", "video/mpeg"),
            (".m3u", "application/vnd.apple.mpegurl"),
            (".m3u8", "application/vnd.apple.mpegurl"),
            (".man", "application/x-troff-man"),
            (".md", "text/markdown"),
            (".me", "application/x-troff-me"),
            (".mht", "message/rfc822"),
            (".mhtml", "message/rfc822"),
            (".mif", "application/x-mif"),
            (".mjs", "text/javascript"),
            (".mov", "video/quicktime"),
            (".movie", "video/x-sgi-movie"),
            (".mp2", "audio/mpeg"),
            (".mp3", "audio/mpeg"),
            (".mp4", "video/mp4"),
            (".mpa", "video/mpeg"),
            (".mpe", "video/mpeg"),
            (".mpeg", "video/mpeg"),
            (".mpg", "video/mpeg"),
            (".ms", "application/x-troff-ms"),
            (".nc", "application/x-netcdf"),
            (".nws", "message/rfc822"),
            (".o", "application/octet-stream"),
            (".obj", "application/octet-stream"),
            (".oda", "application/oda"),
            (".p12", "application/x-pkcs12"),
            (".p7c", "application/pkcs7-mime"),
            (".pbm", "image/x-portable-bitmap"),
            (".pdf", "application/pdf"),
            (".pfx", "application/x-pkcs12"),
            (".pgm", "image/x-portable-graymap"),
            (".pl", "text/plain"),
            (".png", "image/png"),
            (".pnm", "image/x-portable-anymap"),
            (".pot", "application/vnd.ms-powerpoint"),
            (".ppa", "application/vnd.ms-powerpoint"),
            (".ppm", "image/x-portable-pixmap"),
            (".pps", "application/vnd.ms-powerpoint"),
            (".ppt", "application/vnd.ms-powerpoint"),
            (".ps", "application/postscript"),
            (".pwz", "application/vnd.ms-powerpoint"),
            (".py", "text/x-python"),
            (".pyc", "application/x-python-code"),
            (".pyo", "application/x-python-code"),
            (".qt", "video/quicktime"),
            (".ra", "audio/x-pn-realaudio"),
            (".ram", "application/x-pn-realaudio"),
            (".ras", "image/x-cmu-raster"),
            (".rdf", "application/xml"),
            (".rgb", "image/x-rgb"),
            (".roff", "application/x-troff"),
            (".rtx", "text/richtext"),
            (".sgm", "text/x-sgml"),
            (".sgml", "text/x-sgml"),
            (".sh", "application/x-sh"),
            (".shar", "application/x-shar"),
            (".snd", "audio/basic"),
            (".so", "application/octet-stream"),
            (".src", "application/x-wais-source"),
            (".sv4cpio", "application/x-sv4cpio"),
            (".sv4crc", "application/x-sv4crc"),
            (".svg", "image/svg+xml"),
            (".swf", "application/x-shockwave-flash"),
            (".t", "application/x-troff"),
            (".tar", "application/x-tar"),
            (".tcl", "application/x-tcl"),
            (".tex", "application/x-tex"),
            (".texi", "application/x-texinfo"),
            (".texinfo", "application/x-texinfo"),
            (".tif", "image/tiff"),
            (".tiff", "image/tiff"),
            (".tr", "application/x-troff"),
            (".tsv", "text/tab-separated-values"),
            (".txt", "text/plain"),
            (".ustar", "application/x-ustar"),
            (".vcf", "text/x-vcard"),
            (".wasm", "application/wasm"),
            (".wav", "audio/x-wav"),
            (".webm", "video/webm"),
            (".webmanifest", "application/manifest+json"),
            (".webp", "image/webp"),
            (".wiz", "application/msword"),
            (".wsdl", "application/xml"),
            (".xbm", "image/x-xbitmap"),
            (".xlb", "application/vnd.ms-excel"),
            (".xls", "application/vnd.ms-excel"),
            (".xml", "text/xml"),
            (".xpdl", "application/xml"),
            (".xpm", "image/x-xpixmap"),
            (".xsl", "application/xml"),
            (".xwd", "image/x-xwindowdump"),
            (".zip", "application/zip"),
        ]
        .into_iter()
        .map(|(ext, mime)| (ext.to_owned(), mime.to_owned()))
        .collect();
        for path in [
            "/etc/mime.types",
            "/etc/httpd/mime.types",
            "/etc/httpd/conf/mime.types",
            "/etc/apache/mime.types",
            "/etc/apache2/mime.types",
            "/usr/local/etc/httpd/conf/mime.types",
            "/usr/local/lib/netscape/mime.types",
            "/usr/local/etc/httpd/conf/mime.types",
            "/usr/local/etc/mime.types",
        ] {
            let Ok(content) = std::fs::read_to_string(path) else {
                continue;
            };
            for line in content.lines() {
                let mut words = line.split_whitespace();
                let Some(mime) = words.next() else { continue };
                if mime.starts_with('#') {
                    continue;
                }
                for word in words {
                    if word.starts_with('#') {
                        break;
                    }
                    map.insert(format!(".{word}"), mime.to_owned());
                }
            }
        }
        map
    });

    fn splitext(path: &str) -> (&str, &str) {
        let filename_start = path.rfind('/').map_or(0, |index| index + 1);
        let filename = &path[filename_start..];
        let trimmed = filename.trim_start_matches('.');
        let leading_dots = filename.len() - trimmed.len();
        match trimmed.rfind('.') {
            Some(dot) => {
                let split_at = filename_start + leading_dots + dot;
                (&path[..split_at], &path[split_at..])
            }
            None => (path, ""),
        }
    }

    let mut current = name.to_owned();
    let (mut base, mut ext) = {
        let (b, e) = splitext(&current);
        (b.to_owned(), e.to_owned())
    };
    loop {
        let mapped = match ext.to_ascii_lowercase().as_str() {
            ".svgz" => Some(".svg.gz"),
            ".tgz" | ".taz" | ".tz" => Some(".tar.gz"),
            ".tbz2" => Some(".tar.bz2"),
            ".txz" => Some(".tar.xz"),
            _ => None,
        };
        let Some(replacement) = mapped else {
            break;
        };
        current = format!("{base}{replacement}");
        let (b, e) = splitext(&current);
        base = b.to_owned();
        ext = e.to_owned();
    }
    if matches!(ext.as_str(), ".gz" | ".Z" | ".bz2" | ".xz" | ".br") {
        let (_, e) = splitext(&base);
        ext = e.to_owned();
    }
    table.get(&ext.to_ascii_lowercase()).cloned().unwrap_or_default()
}

fn value_str_or(map: &Map<String, Value>, key: &str, default: &str) -> String {
    match map.get(key) {
        Some(value) if truthy(value) => python_str(value),
        _ => default.to_owned(),
    }
}

fn value_int_or_zero(map: &Map<String, Value>, key: &str) -> OpResult<i64> {
    let Some(value) = map.get(key) else {
        return Ok(0);
    };
    if !truthy(value) {
        return Ok(0);
    }
    match value {
        Value::Bool(flag) => Ok(*flag as i64),
        Value::Number(number) => {
            if let Some(i) = number.as_i64() {
                Ok(i)
            } else if let Some(f) = number.as_f64() {
                Ok(f.trunc() as i64)
            } else {
                internal("int() of metadata field")
            }
        }
        Value::String(text) => text.trim().parse::<i64>().or_else(|_| internal("int() of metadata field")),
        _ => internal("int() of metadata field"),
    }
}

fn value_float_or_zero(map: &Map<String, Value>, key: &str) -> OpResult<f64> {
    let Some(value) = map.get(key) else {
        return Ok(0.0);
    };
    if !truthy(value) {
        return Ok(0.0);
    }
    match value {
        Value::Bool(flag) => Ok((*flag as i64) as f64),
        Value::Number(number) => number.as_f64().ok_or_else(|| crate::error::Failure::Internal("float()".into())),
        Value::String(text) => text.trim().parse::<f64>().or_else(|_| internal("float() of metadata field")),
        _ => internal("float() of metadata field"),
    }
}

/// `packages/tofu-core-rs/src/engine/serve/attachment_input.rs`.
fn attachment_ref(document: &Map<String, Value>, raw_metadata: &Value) -> OpResult<Value> {
    let empty = Map::new();
    let metadata = raw_metadata.as_object().unwrap_or(&empty);
    let attachment_id = value_str_or(document, "id", "");
    let mut media_kind = value_str_or(metadata, "media_kind", "document");
    if !matches!(media_kind.as_str(), "document" | "video") {
        media_kind = "document".into();
    }
    let mut status = value_str_or(metadata, "status", "ready");
    if !matches!(status.as_str(), "processing" | "ready" | "failed" | "unavailable") {
        status = "unavailable".into();
    }
    let mut mime_type = value_str_or(metadata, "mime_type", "");
    if mime_type.is_empty() {
        mime_type = guess_mime_type(&value_str_or(document, "name", ""));
    }
    let source_url = format!("/api/v4/media/attachments/{}/source", quote_all(&attachment_id));
    let mut result = Map::new();
    result.insert("attachmentId".into(), Value::String(attachment_id));
    result.insert("kind".into(), Value::String(media_kind.clone()));
    result.insert("name".into(), Value::String(prefix_chars(&value_str_or(document, "name", "attachment"), 240)));
    result.insert("status".into(), Value::String(status));
    result.insert("mimeType".into(), Value::String(prefix_chars(&mime_type, 255)));
    result.insert("sizeBytes".into(), Value::from(value_int_or_zero(document, "size_bytes")?));
    result.insert("sourceUrl".into(), Value::String(source_url));
    if media_kind == "document" {
        result.insert("pages".into(), Value::from(value_int_or_zero(document, "pages")?));
        result.insert("textChars".into(), Value::from(value_int_or_zero(document, "text_chars")?));
        result.insert("method".into(), Value::String(prefix_chars(&value_str_or(document, "method", ""), 255)));
    } else {
        let poster_asset_id = value_str_or(metadata, "poster_asset_id", "");
        result.insert("durationSeconds".into(), float_value(value_float_or_zero(metadata, "duration_s")?));
        result.insert("width".into(), Value::from(value_int_or_zero(metadata, "width")?));
        result.insert("height".into(), Value::from(value_int_or_zero(metadata, "height")?));
        result.insert("frameCount".into(), Value::from(value_int_or_zero(metadata, "frame_count")?));
        result.insert("avgFrameBytes".into(), Value::from(value_int_or_zero(metadata, "avg_frame_bytes")?));
        result.insert(
            "transcriptStatus".into(),
            Value::String(prefix_chars(&value_str_or(metadata, "transcript_status", "none"), 32)),
        );
        if !poster_asset_id.is_empty() {
            result.insert(
                "previewUrl".into(),
                Value::String(format!("/api/v4/knowledge/assets/{poster_asset_id}?thumbnail=1")),
            );
        }
    }
    let error = prefix_chars(&value_str_or(metadata, "error", ""), 2000);
    if !error.is_empty() {
        result.insert("error".into(), Value::String(error));
    }
    Ok(Value::Object(result))
}

fn resolve_documents(
    session: &Session<'_>,
    user_id: i64,
    staged: &StagedMap,
    verified: &VerifiedMap,
    needed: &BTreeSet<String>,
) -> OpResult<(HashMap<String, Value>, Vec<String>)> {
    if needed.iter().any(|sha| !staged.contains_key(sha) && !verified.contains_key(sha)) {
        return invalid("unresolved original");
    }
    let mut refs = HashMap::new();
    let mut retained = Vec::new();
    for sha in needed {
        let document = if let Some(entry) = staged.get(sha) {
            let result = knowledge_document_create(session, entry)?;
            if result.get("created") != Some(&Value::Bool(true)) {
                return fail("database_conflict", "Portable original changed");
            }
            let Value::Object(doc) = result.get("document").cloned().unwrap_or(Value::Null) else {
                return internal("knowledge_document_create missing document");
            };
            let id = doc.get("id").and_then(Value::as_str).unwrap_or_default().to_owned();
            retained.push(id);
            doc
        } else {
            let (doc_id, stored_name) = &verified[sha];
            session.lock_key("knowledge.document", &format!("{user_id}:{doc_id}"))?;
            let mut query = Map::new();
            query.insert("user_id".into(), Value::from(user_id));
            query.insert("sha256".into(), Value::String(sha.clone()));
            let found = knowledge_document_find_digest(session, &query)?;
            let Value::Object(doc) = found else {
                return fail("database_conflict", "Portable original changed");
            };
            if doc.get("id").and_then(Value::as_str) != Some(doc_id.as_str())
                || doc.get("stored_name").and_then(Value::as_str) != Some(stored_name.as_str())
            {
                return fail("database_conflict", "Portable original changed");
            }
            doc
        };
        let raw_meta = document.get("media_metadata_json").and_then(Value::as_str).unwrap_or("{}");
        let metadata = load(&SqlValue::Text(raw_meta.to_owned()))?;
        refs.insert(sha.clone(), attachment_ref(&document, &metadata)?);
    }
    Ok((refs, retained))
}

fn insert_turns(
    session: &Session<'_>,
    conv_id: &str,
    user_id: i64,
    messages: &[PassiveMessage],
    refs: &HashMap<String, Value>,
    now: i64,
) -> OpResult<()> {
    let mut parent_id: Option<String> = None;
    let settlement = codec::dump_param(&json!({
        "outcome": "completed",
        "cause": "portable_import",
        "resumeOptions": [],
    }))?;
    for (ordinal, (actor, base_projection, digests)) in messages.iter().enumerate() {
        let mut projection = base_projection.clone();
        if !digests.is_empty() {
            projection.insert("attachments".into(), Value::Array(digests.iter().map(|d| refs[d].clone()).collect()));
        }
        let projection = projection_with_stable_segments(&Value::Object(projection), actor, "completed")?;
        let turn_id = uuid::Uuid::new_v4().to_string();
        session.execute(
            "INSERT INTO storage_conversation_turns(\
             turn_id,conversation_id,user_id,lane_id,parent_turn_id,ordinal,\
             actor,kind,status,projection_json,projection_revision,settlement_json,\
             created_at,updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,1,?,?,?)",
            &params![
                turn_id.as_str(),
                conv_id,
                user_id,
                "main",
                parent_id.as_deref(),
                ordinal as i64,
                *actor,
                "portable_import",
                "completed",
                codec::dump_param(&Value::Object(projection))?,
                settlement.clone(),
                now,
                now,
            ],
        )?;
        parent_id = Some(turn_id);
    }
    let count = messages.len() as i64;
    if count > 0 {
        session.execute(
            "UPDATE storage_conversations SET msg_count=?,rev=? WHERE id=? AND user_id=?",
            &params![count, count, conv_id, user_id],
        )?;
        let mut change = Map::new();
        change.insert("requiresSnapshot".into(), Value::Bool(true));
        change.insert("conversationRevision".into(), Value::from(count));
        append_conversation_change(session, conv_id, user_id, "conversation.activity", change, "", "", None)?;
        session.hint_conversation_change(user_id, conv_id);
    }
    Ok(())
}

/// `_conversation_portable_import`.
pub(super) fn conversation_portable_import(session: &Session<'_>, payload: &Payload) -> OpResult<Value> {
    if payload.keys().any(|key| !matches!(key.as_str(), "user_id" | "chats" | "documents" | "verified_originals"))
        || payload.get("user_id").and_then(json::as_strict_int).is_none()
    {
        return invalid("batch");
    }
    let user_id = integer(payload, "user_id", None, Some(1), None)?;
    let (staged, verified) = candidates(payload, user_id)?;

    struct ParsedChat {
        conv_id: String,
        title: String,
        provenance: Map<String, Value>,
        messages: Vec<PassiveMessage>,
    }

    let mut chats: Vec<ParsedChat> = Vec::new();
    let mut seen_conv_ids: HashSet<String> = HashSet::new();
    let mut lock_order: BTreeSet<String> = BTreeSet::new();
    for chat in objects(payload.get("chats"), "chats")? {
        if chat.keys().any(|key| !CHAT_KEYS.contains(&key.as_str())) {
            return invalid("chat");
        }
        let conv_id = identity(chat, "conversation_id")?;
        if !seen_conv_ids.insert(conv_id.clone()) {
            return invalid("duplicate destination");
        }
        lock_order.insert(conv_id.clone());
        let title = required_text(chat, "title", 500)?;
        let prov = provenance(&conv_id, chat)?;
        let raw_messages = objects(chat.get("messages"), "messages")?;
        let mut messages = Vec::with_capacity(raw_messages.len());
        for raw in raw_messages {
            messages.push(parse_message(raw)?);
        }
        chats.push(ParsedChat { conv_id, title, provenance: prov, messages });
    }
    for conv_id in &lock_order {
        session.lock_key("conversation", &format!("{user_id}:{conv_id}"))?;
    }
    let mut inserted_indices: Vec<usize> = Vec::new();
    let mut inserted: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut needed: BTreeSet<String> = BTreeSet::new();
    let now = now_ms();
    for (index, chat) in chats.iter().enumerate() {
        let row = session.fetch_one(
            "SELECT settings_json FROM storage_conversations WHERE id=? AND user_id=?",
            &params![chat.conv_id.as_str(), user_id],
        )?;
        if let Some(row) = row {
            let settings = load(row.get("settings_json"))?;
            let witness = settings.as_object().and_then(|s| s.get(PROVENANCE_KEY)).and_then(Value::as_object);
            let matches = witness.is_some_and(|witness| {
                REPLAY_KEYS.iter().all(|key| py_eq(witness.get(*key).unwrap_or(&Value::Null), &chat.provenance[*key]))
            });
            if !matches {
                return fail("database_conflict", "Conversation already exists");
            }
            skipped.push(chat.conv_id.clone());
            continue;
        }
        let mut settings = Map::new();
        settings.insert(PROVENANCE_KEY.into(), Value::Object(chat.provenance.clone()));
        let mut create_payload = Map::new();
        create_payload.insert("conv_id".into(), Value::String(chat.conv_id.clone()));
        create_payload.insert("user_id".into(), Value::from(user_id));
        create_payload.insert("title".into(), Value::String(chat.title.clone()));
        create_payload.insert("created_at".into(), Value::from(now));
        create_payload.insert("settings".into(), Value::Object(settings));
        super::conversation_create(session, &create_payload)?;
        inserted_indices.push(index);
        inserted.push(chat.conv_id.clone());
        for (_, _, digests) in &chat.messages {
            for sha in digests {
                needed.insert(sha.clone());
            }
        }
    }
    let (refs, retained) = resolve_documents(session, user_id, &staged, &verified, &needed)?;
    for index in inserted_indices {
        let chat = &chats[index];
        insert_turns(session, &chat.conv_id, user_id, &chat.messages, &refs, now)?;
    }
    Ok(json!({
        "inserted": inserted,
        "skipped": skipped,
        "retained_document_ids": retained,
    }))
}
