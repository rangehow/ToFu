//! Response-file contract, safe filename normalization, binary/office/ZIP
//! verification, base64 envelope codec, publication receipt validation, and
//! download header metadata derivation.

use std::io::Read;
use std::sync::OnceLock;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use flate2::read::DeflateDecoder;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::{CoreUtilsError, CoreUtilsResult};

use super::core::sanitize_public_meta;
use super::{
    is_lower_hex_sha256, is_valid_id, opt_bool, opt_str, parse_positive_user_id, pathlib_suffix,
};

const RESPONSE_FILE_CONTRACT_JSON: &str =
    include_str!("../../../../contracts/response_file_v1.schema.json");

pub const WARNING: &str =
    "Original HTML/SVG may execute scripts when opened locally. Download only if you trust it.";

const OLE_MAGIC: &[u8] = &[0xd0, 0xcf, 0x11, 0xe0, 0xa1, 0xb1, 0x1a, 0xe1];

fn contract_value() -> &'static Value {
    static CONTRACT: OnceLock<Value> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        serde_json::from_str(RESPONSE_FILE_CONTRACT_JSON)
            .expect("embedded response_file_v1.schema.json must be valid JSON")
    })
}

fn extension_spec(ext_lower: &str) -> Option<(&'static str, &'static str)> {
    match ext_lower {
        ".html" | ".htm" => Some(("html", "text/html")),
        ".md" | ".markdown" => Some(("markdown", "text/markdown")),
        ".svg" => Some(("svg", "image/svg+xml")),
        ".txt" => Some(("markdown", "text/plain")),
        ".pdf" => Some(("file", "application/pdf")),
        ".zip" => Some(("file", "application/zip")),
        ".doc" => Some(("file", "application/msword")),
        ".xls" => Some(("file", "application/vnd.ms-excel")),
        ".ppt" => Some(("file", "application/vnd.ms-powerpoint")),
        ".docx" => Some((
            "file",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        )),
        ".xlsx" => Some((
            "file",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        )),
        ".pptx" => Some((
            "file",
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        )),
        ".odt" => Some(("file", "application/vnd.oasis.opendocument.text")),
        ".ods" => Some(("file", "application/vnd.oasis.opendocument.spreadsheet")),
        ".odp" => Some(("file", "application/vnd.oasis.opendocument.presentation")),
        _ => None,
    }
}

fn is_python_printable(ch: char) -> bool {
    if ch == ' ' {
        return true;
    }
    if ch.is_control() || ch.is_whitespace() {
        return false;
    }
    let u = ch as u32;
    if matches!(
        u,
        0x00AD
            | 0x061C
            | 0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0xFDD0..=0xFDEF
            | 0xE000..=0xF8FF
            | 0xF0000..=0xFFFFD
            | 0x100000..=0x10FFFD
    ) {
        return false;
    }
    (u & 0xFFFE) != 0xFFFE
}

pub(crate) fn safe_filename(name: &str) -> String {
    let filtered: String = name
        .chars()
        .filter(|&c| is_python_printable(c) && !matches!(c, '/' | '\\' | '"' | ';'))
        .collect();
    let trimmed = filtered.trim_matches(|c| c == ' ' || c == '.');
    let mut out = trimmed.to_owned();
    if out.chars().count() > 200 {
        let suffix: String = pathlib_suffix(&out).chars().take(20).collect();
        let prefix_len = 200 - suffix.chars().count();
        let prefix: String = out.chars().take(prefix_len).collect();
        out = format!("{prefix}{suffix}");
    }
    if out.is_empty() {
        "response-file".to_owned()
    } else {
        out
    }
}

fn find_last_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    let mut i = haystack.len() - needle.len();
    loop {
        if &haystack[i..i + needle.len()] == needle {
            return Some(i);
        }
        if i == 0 {
            return None;
        }
        i -= 1;
    }
}

struct OdfMimetypeEntry {
    method: u16,
    crc32: u32,
    comp_size: usize,
    uncomp_size: usize,
    local_offset: usize,
}

fn verify_zip_and_office(data: &[u8], extension: &str, mime: &str) -> CoreUtilsResult<()> {
    if !(data.starts_with(b"PK\x03\x04") || data.starts_with(b"PK\x05\x06")) {
        return Err(CoreUtilsError::value_error("Invalid ZIP signature"));
    }
    let search_start = data.len().saturating_sub(65557);
    let end = find_last_subslice(&data[search_start..], b"PK\x05\x06")
        .map(|rel| search_start + rel)
        .ok_or_else(|| CoreUtilsError::value_error("Missing ZIP central directory"))?;
    if end + 22 > data.len() {
        return Err(CoreUtilsError::value_error("Missing ZIP central directory"));
    }

    let disk = u16::from_le_bytes([data[end + 4], data[end + 5]]);
    let cd_disk = u16::from_le_bytes([data[end + 6], data[end + 7]]);
    let disk_entries = u16::from_le_bytes([data[end + 8], data[end + 9]]);
    let entries = u16::from_le_bytes([data[end + 10], data[end + 11]]);
    let cd_size = u32::from_le_bytes([
        data[end + 12],
        data[end + 13],
        data[end + 14],
        data[end + 15],
    ]) as usize;
    let cd_offset = u32::from_le_bytes([
        data[end + 16],
        data[end + 17],
        data[end + 18],
        data[end + 19],
    ]) as usize;
    let comment_size = u16::from_le_bytes([data[end + 20], data[end + 21]]) as usize;

    let file_end = end
        .checked_add(22)
        .and_then(|v| v.checked_add(comment_size));
    let Some(cd_end) = cd_offset.checked_add(cd_size).filter(|&ce| ce <= end) else {
        return Err(CoreUtilsError::value_error(
            "Invalid ZIP central directory extent",
        ));
    };
    if disk != 0 || cd_disk != 0 || entries != disk_entries || file_end != Some(data.len()) {
        return Err(CoreUtilsError::value_error(
            "Invalid ZIP central directory extent",
        ));
    }

    // Pass 1: verify complete central directory structure with zero allocation.
    let mut cursor = cd_offset;
    let mut count = 0usize;
    while cursor < cd_end {
        if cursor + 46 > cd_end || &data[cursor..cursor + 4] != b"PK\x01\x02" {
            return Err(CoreUtilsError::value_error(
                "Invalid ZIP central directory member",
            ));
        }
        let name_len = u16::from_le_bytes([data[cursor + 28], data[cursor + 29]]) as usize;
        let extra_len = u16::from_le_bytes([data[cursor + 30], data[cursor + 31]]) as usize;
        let comment_len = u16::from_le_bytes([data[cursor + 32], data[cursor + 33]]) as usize;
        let next = cursor
            .checked_add(46)
            .and_then(|v| v.checked_add(name_len))
            .and_then(|v| v.checked_add(extra_len))
            .and_then(|v| v.checked_add(comment_len));
        match next {
            Some(n) if n <= cd_end => cursor = n,
            _ => {
                return Err(CoreUtilsError::value_error(
                    "ZIP member extends beyond central directory",
                ));
            }
        }
        count += 1;
    }
    if count != entries as usize {
        return Err(CoreUtilsError::value_error("ZIP member count mismatch"));
    }

    // Pass 2: inspect member names & verify office / OpenDocument requirements.
    let required_member: Option<&[u8]> = match extension {
        ".docx" => Some(b"word/document.xml"),
        ".xlsx" => Some(b"xl/workbook.xml"),
        ".pptx" => Some(b"ppt/presentation.xml"),
        ".odt" | ".ods" | ".odp" => Some(b"content.xml"),
        _ => None,
    };
    let needs_content_types = matches!(extension, ".docx" | ".xlsx" | ".pptx");
    let is_odf = matches!(extension, ".odt" | ".ods" | ".odp");

    let mut has_required_member = required_member.is_none();
    let mut has_content_types = !needs_content_types;
    let mut mimetype_entry: Option<OdfMimetypeEntry> = None;

    cursor = cd_offset;
    while cursor < cd_end {
        let flags = u16::from_le_bytes([data[cursor + 8], data[cursor + 9]]);
        let method = u16::from_le_bytes([data[cursor + 10], data[cursor + 11]]);
        let crc32 = u32::from_le_bytes([
            data[cursor + 16],
            data[cursor + 17],
            data[cursor + 18],
            data[cursor + 19],
        ]);
        let comp_size = u32::from_le_bytes([
            data[cursor + 20],
            data[cursor + 21],
            data[cursor + 22],
            data[cursor + 23],
        ]) as usize;
        let uncomp_size = u32::from_le_bytes([
            data[cursor + 24],
            data[cursor + 25],
            data[cursor + 26],
            data[cursor + 27],
        ]) as usize;
        let name_len = u16::from_le_bytes([data[cursor + 28], data[cursor + 29]]) as usize;
        let extra_len = u16::from_le_bytes([data[cursor + 30], data[cursor + 31]]) as usize;
        let comment_len = u16::from_le_bytes([data[cursor + 32], data[cursor + 33]]) as usize;
        let local_offset = u32::from_le_bytes([
            data[cursor + 42],
            data[cursor + 43],
            data[cursor + 44],
            data[cursor + 45],
        ]) as usize;

        let name_bytes = &data[cursor + 46..cursor + 46 + name_len];
        if (flags & 0x0800) != 0 && std::str::from_utf8(name_bytes).is_err() {
            return Err(CoreUtilsError::value_error("Invalid ZIP/office package"));
        }
        if required_member == Some(name_bytes) {
            has_required_member = true;
        }
        if needs_content_types && name_bytes == b"[Content_Types].xml" {
            has_content_types = true;
        }
        if is_odf && name_bytes == b"mimetype" {
            mimetype_entry = Some(OdfMimetypeEntry {
                method,
                crc32,
                comp_size,
                uncomp_size,
                local_offset,
            });
        }
        cursor += 46 + name_len + extra_len + comment_len;
    }

    if !has_required_member {
        return Err(CoreUtilsError::value_error("Office package type mismatch"));
    }
    if !has_content_types {
        return Err(CoreUtilsError::value_error("Missing office content types"));
    }
    if is_odf {
        let mt = mimetype_entry
            .ok_or_else(|| CoreUtilsError::value_error("Invalid ZIP/office package"))?;
        if mt.uncomp_size != mime.len() {
            return Err(CoreUtilsError::value_error("OpenDocument type mismatch"));
        }
        if mt.local_offset + 30 > data.len()
            || &data[mt.local_offset..mt.local_offset + 4] != b"PK\x03\x04"
        {
            return Err(CoreUtilsError::value_error("Invalid ZIP/office package"));
        }
        let l_name_len =
            u16::from_le_bytes([data[mt.local_offset + 26], data[mt.local_offset + 27]]) as usize;
        let l_extra_len =
            u16::from_le_bytes([data[mt.local_offset + 28], data[mt.local_offset + 29]]) as usize;
        let data_start = mt
            .local_offset
            .checked_add(30)
            .and_then(|v| v.checked_add(l_name_len))
            .and_then(|v| v.checked_add(l_extra_len))
            .ok_or_else(|| CoreUtilsError::value_error("Invalid ZIP/office package"))?;
        let data_end = data_start
            .checked_add(mt.comp_size)
            .ok_or_else(|| CoreUtilsError::value_error("Invalid ZIP/office package"))?;
        if data_end > data.len() {
            return Err(CoreUtilsError::value_error("Invalid ZIP/office package"));
        }
        let compressed = &data[data_start..data_end];
        let mut content = Vec::with_capacity(mime.len() + 1);
        match mt.method {
            0 => {
                let take = compressed.len().min(mime.len() + 1);
                content.extend_from_slice(&compressed[..take]);
            }
            8 => {
                let mut decoder = DeflateDecoder::new(compressed).take((mime.len() + 1) as u64);
                decoder
                    .read_to_end(&mut content)
                    .map_err(|_| CoreUtilsError::value_error("Invalid ZIP/office package"))?;
            }
            _ => return Err(CoreUtilsError::value_error("Invalid ZIP/office package")),
        }
        if crc32fast::hash(&content) != mt.crc32 {
            return Err(CoreUtilsError::value_error("Invalid ZIP/office package"));
        }
        if content != mime.as_bytes() {
            return Err(CoreUtilsError::value_error("OpenDocument type mismatch"));
        }
    }
    Ok(())
}

pub fn compute_file_info(
    data: &[u8],
    filename: &str,
) -> CoreUtilsResult<(&'static str, Map<String, Value>)> {
    let ext_lower = pathlib_suffix(filename).to_lowercase();
    let Some((fmt, mime)) = extension_spec(&ext_lower) else {
        return Err(CoreUtilsError::value_error(
            "Unsupported or empty response file",
        ));
    };
    if data.is_empty() {
        return Err(CoreUtilsError::value_error(
            "Unsupported or empty response file",
        ));
    }
    if fmt != "file" {
        if std::str::from_utf8(data).is_err() {
            return Err(CoreUtilsError::value_error(
                "Invalid UTF-8 text in response file",
            ));
        }
    } else if ext_lower == ".pdf" {
        if !data.starts_with(b"%PDF-") {
            return Err(CoreUtilsError::value_error("Invalid PDF signature"));
        }
    } else if matches!(ext_lower.as_str(), ".doc" | ".xls" | ".ppt") {
        if !data.starts_with(OLE_MAGIC) {
            return Err(CoreUtilsError::value_error("Invalid office signature"));
        }
    } else {
        verify_zip_and_office(data, &ext_lower, mime)?;
    }

    let sha256 = hex::encode(Sha256::digest(data));
    let mut info = Map::new();
    info.insert("version".into(), Value::from(1));
    info.insert(
        "kind".into(),
        Value::String(
            if fmt == "file" {
                "attachment"
            } else {
                "document"
            }
            .into(),
        ),
    );
    info.insert("filename".into(), Value::String(safe_filename(filename)));
    info.insert("mime".into(), Value::String(mime.into()));
    info.insert("sizeBytes".into(), Value::from(data.len() as u64));
    info.insert("sha256".into(), Value::String(sha256));
    info.insert(
        "scriptRisk".into(),
        Value::Bool(matches!(fmt, "html" | "svg")),
    );
    Ok((fmt, info))
}

pub(crate) fn validate_public_file_info(
    info: &Map<String, Value>,
) -> CoreUtilsResult<Map<String, Value>> {
    let version = info
        .get("version")
        .and_then(Value::as_i64)
        .filter(|&v| v == 1)
        .ok_or_else(|| CoreUtilsError::value_error("Invalid response file metadata"))?;
    let kind = info
        .get("kind")
        .and_then(Value::as_str)
        .filter(|&k| k == "document" || k == "attachment")
        .ok_or_else(|| CoreUtilsError::value_error("Invalid response file metadata"))?;
    let filename = info
        .get("filename")
        .and_then(Value::as_str)
        .filter(|s| {
            let len = s.chars().count();
            (1..=200).contains(&len)
        })
        .ok_or_else(|| CoreUtilsError::value_error("Invalid response file metadata"))?;
    let mime = info
        .get("mime")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::value_error("Invalid response file metadata"))?;
    let size_bytes = info
        .get("sizeBytes")
        .and_then(Value::as_i64)
        .filter(|&n| n >= 1)
        .ok_or_else(|| CoreUtilsError::value_error("Invalid response file metadata"))?;
    let sha256 = info
        .get("sha256")
        .and_then(Value::as_str)
        .filter(|s| is_lower_hex_sha256(s))
        .ok_or_else(|| CoreUtilsError::value_error("Invalid response file metadata"))?;
    let script_risk = info
        .get("scriptRisk")
        .and_then(Value::as_bool)
        .ok_or_else(|| CoreUtilsError::value_error("Invalid response file metadata"))?;

    if filename != safe_filename(filename) {
        return Err(CoreUtilsError::value_error("Unsafe response file filename"));
    }
    let ext_lower = pathlib_suffix(filename).to_lowercase();
    let Some((spec_fmt, spec_mime)) = extension_spec(&ext_lower) else {
        return Err(CoreUtilsError::value_error(
            "Contradictory response file presentation",
        ));
    };
    if mime != spec_mime
        || (kind == "attachment") != (spec_fmt == "file")
        || script_risk != matches!(spec_fmt, "html" | "svg")
    {
        return Err(CoreUtilsError::value_error(
            "Contradictory response file presentation",
        ));
    }

    let mut out = Map::new();
    out.insert("version".into(), Value::from(version));
    out.insert("kind".into(), Value::String(kind.into()));
    out.insert("filename".into(), Value::String(filename.into()));
    out.insert("mime".into(), Value::String(mime.into()));
    out.insert("sizeBytes".into(), Value::from(size_bytes));
    out.insert("sha256".into(), Value::String(sha256.into()));
    out.insert("scriptRisk".into(), Value::Bool(script_risk));
    Ok(out)
}

fn validate_receipt_contract(receipt: &Map<String, Value>) -> CoreUtilsResult<()> {
    let id = receipt
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| is_valid_id(s))
        .ok_or_else(|| CoreUtilsError::value_error("Invalid response file receipt id"))?;
    let artifact_id = receipt
        .get("artifactId")
        .and_then(Value::as_str)
        .filter(|s| is_valid_id(s))
        .ok_or_else(|| CoreUtilsError::value_error("Invalid response file receipt artifactId"))?;
    if id != artifact_id {
        return Err(CoreUtilsError::value_error(
            "Response file receipt id mismatch",
        ));
    }
    let fmt = receipt
        .get("format")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "html" | "markdown" | "svg" | "file"))
        .ok_or_else(|| CoreUtilsError::value_error("Invalid response file receipt format"))?;
    let artifact = receipt
        .get("artifact")
        .and_then(Value::as_object)
        .ok_or_else(|| CoreUtilsError::value_error("Invalid response file receipt artifact"))?;
    if artifact.get("source").and_then(Value::as_str) != Some("response_file")
        || artifact.get("format").and_then(Value::as_str) != Some(fmt)
        || !artifact
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(is_valid_id)
        || !artifact
            .get("conv_id")
            .and_then(Value::as_str)
            .is_some_and(is_valid_id)
    {
        return Err(CoreUtilsError::value_error(
            "Invalid response file receipt artifact payload",
        ));
    }
    if artifact
        .get("source_ref")
        .is_some_and(|sr| !sr.as_object().is_some_and(Map::is_empty))
    {
        return Err(CoreUtilsError::value_error(
            "Response file artifact must have empty source_ref",
        ));
    }
    Ok(())
}

pub fn op_contract(_payload: &Value) -> CoreUtilsResult<Value> {
    Ok(contract_value().clone())
}

pub fn op_safe_filename(payload: &Value) -> CoreUtilsResult<Value> {
    let name = opt_str(payload, "name").unwrap_or("");
    Ok(Value::String(safe_filename(name)))
}

pub fn op_file_info(payload: &Value) -> CoreUtilsResult<Value> {
    let filename = opt_str(payload, "filename").unwrap_or("");
    let data_b64 = opt_str(payload, "data_b64").unwrap_or("");
    let data = STANDARD
        .decode(data_b64)
        .map_err(|_| CoreUtilsError::value_error("Invalid base64 payload"))?;
    let (fmt, info) = compute_file_info(&data, filename)?;
    Ok(json!({
        "format": fmt,
        "info": info,
    }))
}

pub fn op_public_file_info(payload: &Value) -> CoreUtilsResult<Value> {
    let info = payload
        .get("info")
        .and_then(Value::as_object)
        .ok_or_else(|| CoreUtilsError::value_error("Invalid response file metadata"))?;
    Ok(Value::Object(validate_public_file_info(info)?))
}

pub fn op_envelope(payload: &Value) -> CoreUtilsResult<Value> {
    let data_b64 = opt_str(payload, "data_b64").unwrap_or("");
    // Canonical compact sorted-keys JSON matching json.dumps(..., separators=(',', ':'), sort_keys=True).
    let mut map = Map::new();
    map.insert("data".into(), Value::String(data_b64.to_owned()));
    map.insert("encoding".into(), Value::String("base64".into()));
    map.insert("kind".into(), Value::String("response_file".into()));
    map.insert("version".into(), Value::from(1));
    let encoded = serde_json::to_string(&Value::Object(map))
        .map_err(|e| CoreUtilsError::runtime_error(e.to_string()))?;
    Ok(Value::String(encoded))
}

pub fn op_validate_publish_title(payload: &Value) -> CoreUtilsResult<Value> {
    let Some(title) = payload.get("title").and_then(Value::as_str) else {
        return Err(CoreUtilsError::value_error(
            "title must be text of at most 300 characters",
        ));
    };
    if title.chars().count() > 300 {
        return Err(CoreUtilsError::value_error(
            "title must be text of at most 300 characters",
        ));
    }
    Ok(Value::Bool(true))
}

pub fn op_build_publish_receipt(payload: &Value) -> CoreUtilsResult<Value> {
    let row = payload
        .get("row")
        .and_then(Value::as_object)
        .ok_or_else(|| CoreUtilsError::value_error("row object is required"))?;
    let expected_fmt = opt_str(payload, "format").unwrap_or("");
    let expected_info = payload
        .get("info")
        .and_then(Value::as_object)
        .ok_or_else(|| CoreUtilsError::value_error("info object is required"))?;
    let user_id = payload.get("user_id");

    let persisted = row
        .get("meta")
        .and_then(Value::as_object)
        .and_then(|m| m.get("responseFile"))
        .and_then(Value::as_object);
    let check_fields = ["kind", "mime", "sizeBytes", "sha256", "scriptRisk"];
    let compatible = row.get("source").and_then(Value::as_str) == Some("response_file")
        && row.get("format").and_then(Value::as_str) == Some(expected_fmt)
        && persisted.and_then(|p| p.get("ownerUserId")) == user_id
        && check_fields
            .iter()
            .all(|k| persisted.and_then(|p| p.get(*k)) == expected_info.get(*k));
    if !compatible {
        return Err(CoreUtilsError::value_error(
            "File publication collided with incompatible artifact evidence",
        ));
    }

    let Some(persisted_obj) = persisted else {
        return Err(CoreUtilsError::value_error(
            "File publication collided with incompatible artifact evidence",
        ));
    };
    let pub_info = validate_public_file_info(persisted_obj)?;
    let (pub_artifact, _) = sanitize_public_meta(row, false)?;

    let aid = row
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::value_error("Missing artifact id"))?;
    let download = format!("/api/artifacts/{aid}/download");
    let raw = format!("/api/artifacts/{aid}/raw");
    let url = if expected_fmt == "file" {
        download.clone()
    } else {
        raw.clone()
    };

    let mut receipt = Map::new();
    for key in ["filename", "mime", "sizeBytes", "sha256"] {
        receipt.insert(key.into(), pub_info[key].clone());
    }
    receipt.insert("id".into(), Value::String(aid.to_owned()));
    receipt.insert("artifactId".into(), Value::String(aid.to_owned()));
    receipt.insert("format".into(), Value::String(expected_fmt.to_owned()));
    receipt.insert("url".into(), Value::String(url));
    receipt.insert("downloadUrl".into(), Value::String(download.clone()));
    receipt.insert(
        "meta".into(),
        json!({ "responseFile": Value::Object(pub_info.clone()) }),
    );
    receipt.insert("artifact".into(), Value::Object(pub_artifact));
    if expected_fmt != "file" {
        receipt.insert("rawUrl".into(), Value::String(raw));
    }
    if pub_info
        .get("scriptRisk")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        receipt.insert(
            "interactiveDownloadUrl".into(),
            Value::String(format!("{download}?interactive=1")),
        );
        receipt.insert("warning".into(), Value::String(WARNING.to_owned()));
    }
    validate_receipt_contract(&receipt)?;
    Ok(Value::Object(receipt))
}

pub fn op_check_delivery_args(payload: &Value) -> CoreUtilsResult<Value> {
    if parse_positive_user_id(payload.get("user_id")).is_none() {
        return Err(CoreUtilsError::new("ArtifactNotFoundError", "Unavailable"));
    }
    let Some(artifact_id) = opt_str(payload, "artifact_id") else {
        return Err(CoreUtilsError::new("ArtifactNotFoundError", "Unavailable"));
    };
    if !is_valid_id(artifact_id) {
        return Err(CoreUtilsError::new("ArtifactNotFoundError", "Unavailable"));
    }
    Ok(Value::Bool(true))
}

pub struct DecodedResponseFile {
    pub info: Map<String, Value>,
    pub bytes: Vec<u8>,
}

pub fn decode_response_file_row(payload: &Value) -> CoreUtilsResult<DecodedResponseFile> {
    let fail = || CoreUtilsError::new("ArtifactNotFoundError", "Response file unavailable");
    if opt_str(payload, "expected_conv_id")
        .is_some_and(|exp| opt_str(payload, "conv_id") != Some(exp))
    {
        return Err(CoreUtilsError::new("ArtifactNotFoundError", "Unavailable"));
    }
    let source = opt_str(payload, "source").unwrap_or("");
    if source != "response_file" {
        return Err(fail());
    }
    let format = opt_str(payload, "format").unwrap_or("");
    let content = opt_str(payload, "content").ok_or_else(fail)?;
    let info_obj = payload
        .get("meta")
        .and_then(Value::as_object)
        .and_then(|m| m.get("responseFile"))
        .and_then(Value::as_object)
        .ok_or_else(fail)?;
    if payload
        .get("expected_user_id")
        .filter(|v| !v.is_null())
        .is_some_and(|exp| info_obj.get("ownerUserId") != Some(exp))
    {
        return Err(CoreUtilsError::new("ArtifactNotFoundError", "Unavailable"));
    }
    let public = validate_public_file_info(info_obj).map_err(|_| fail())?;
    let kind = public.get("kind").and_then(Value::as_str).unwrap_or("");
    let filename = public.get("filename").and_then(Value::as_str).unwrap_or("");

    let data_bytes = if kind == "attachment" {
        let env_val: Value = serde_json::from_str(content).map_err(|_| fail())?;
        let env_obj = env_val.as_object().ok_or_else(fail)?;
        if env_obj.len() != 4
            || env_obj.get("version").and_then(Value::as_i64) != Some(1)
            || env_obj.get("kind").and_then(Value::as_str) != Some("response_file")
            || env_obj.get("encoding").and_then(Value::as_str) != Some("base64")
        {
            return Err(fail());
        }
        let b64 = env_obj
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(fail)?;
        STANDARD.decode(b64).map_err(|_| fail())?
    } else {
        content.as_bytes().to_vec()
    };

    let (actual_fmt, actual_info) = compute_file_info(&data_bytes, filename).map_err(|_| fail())?;
    // Native attachment rows use the text store's Markdown format for the envelope.
    let physical_attachment = kind == "attachment" && format == "markdown" && actual_fmt == "file";
    if actual_info != public || (actual_fmt != format && !physical_attachment) {
        return Err(fail());
    }

    Ok(DecodedResponseFile {
        info: public,
        bytes: data_bytes,
    })
}

pub fn op_decode_file_row(payload: &Value) -> CoreUtilsResult<Value> {
    let decoded = decode_response_file_row(payload)?;
    let raw_b64 = (decoded.info["kind"] == "attachment").then(|| STANDARD.encode(&decoded.bytes));
    Ok(json!({"info":decoded.info,"raw_b64":raw_b64}))
}

pub fn op_download_metadata(payload: &Value) -> CoreUtilsResult<Value> {
    let source = opt_str(payload, "source").unwrap_or("");
    let format = opt_str(payload, "format").unwrap_or("");
    let title = opt_str(payload, "title").unwrap_or("");
    let artifact_id = opt_str(payload, "artifact_id").unwrap_or("");
    let interactive = opt_bool(payload, "interactive").unwrap_or(false);

    let (mut filename, mut mime, risk) = if source == "response_file" {
        let info = payload
            .get("info")
            .and_then(Value::as_object)
            .ok_or_else(|| CoreUtilsError::value_error("Missing response file info"))?;
        (
            info.get("filename")
                .and_then(Value::as_str)
                .unwrap_or("response-file")
                .to_owned(),
            info.get("mime")
                .and_then(Value::as_str)
                .unwrap_or("application/octet-stream")
                .to_owned(),
            info.get("scriptRisk")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        )
    } else {
        let mime = match format {
            "html" => "text/html",
            "svg" => "image/svg+xml",
            "markdown" => "text/markdown",
            "rich" => "application/json",
            _ => "text/plain",
        };
        let ext = match format {
            "html" => ".html",
            "svg" => ".svg",
            "markdown" => ".md",
            "rich" => ".json",
            _ => ".txt",
        };
        let raw_name = if !title.is_empty() {
            title.to_owned()
        } else {
            format!("artifact-{artifact_id}{ext}")
        };
        (
            safe_filename(&raw_name),
            mime.to_owned(),
            matches!(format, "html" | "svg"),
        )
    };

    if risk && !interactive {
        filename.push_str(".txt");
        mime = "text/plain".to_owned();
    }
    let warning = if risk && interactive { WARNING } else { "" };

    Ok(json!({
        "filename": filename,
        "mime": mime,
        "warning": warning,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for &(name, body) in entries {
            let offset = out.len() as u32;
            let crc = crc32fast::hash(body);
            let name_bytes = name.as_bytes();
            let size = body.len() as u32;
            // Local file header
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(body);
            // Central directory header
            cd.extend_from_slice(b"PK\x01\x02");
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&size.to_le_bytes());
            cd.extend_from_slice(&size.to_le_bytes());
            cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&offset.to_le_bytes());
            cd.extend_from_slice(name_bytes);
        }
        let cd_offset = out.len() as u32;
        let cd_size = cd.len() as u32;
        out.extend_from_slice(&cd);
        // EOCD
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn validates_zip_office_and_odf_packages() {
        let zip = build_stored_zip(&[("hello.txt", b"hello")]);
        let (fmt, info) = compute_file_info(&zip, "ok.zip").unwrap();
        assert_eq!(fmt, "file");
        assert_eq!(info["mime"], "application/zip");

        let docx = build_stored_zip(&[
            ("[Content_Types].xml", b"<Types/>"),
            ("word/document.xml", b"<doc/>"),
        ]);
        assert!(compute_file_info(&docx, "report.docx").is_ok());
        assert!(compute_file_info(&zip, "bad.docx").is_err());

        let odt = build_stored_zip(&[
            ("mimetype", b"application/vnd.oasis.opendocument.text"),
            ("content.xml", b"<c/>"),
        ]);
        assert!(compute_file_info(&odt, "doc.odt").is_ok());

        let bad_odt = build_stored_zip(&[
            ("mimetype", b"application/vnd.oasis.opendocument.textX"),
            ("content.xml", b"<c/>"),
        ]);
        assert!(compute_file_info(&bad_odt, "bad.odt")
            .unwrap_err()
            .message
            .contains("type mismatch"));
    }

    #[test]
    fn safe_filename_strips_disallowed_and_truncates() {
        assert_eq!(safe_filename("交付.html"), "交付.html");
        assert_eq!(safe_filename("a/b\\c\"d;e.md"), "abcde.md");
        assert_eq!(safe_filename("..."), "response-file");
        let long = format!("{}.html", "a".repeat(250));
        let safe = safe_filename(&long);
        assert_eq!(safe.chars().count(), 200);
        assert!(safe.ends_with(".html"));
    }

    #[test]
    fn download_metadata_downgrades_risky_non_interactive() {
        let inert = op_download_metadata(&json!({
            "source": "response_file",
            "format": "html",
            "info": {"filename": "demo.html", "mime": "text/html", "scriptRisk": true},
            "interactive": false
        }))
        .unwrap();
        assert_eq!(inert["filename"], "demo.html.txt");
        assert_eq!(inert["mime"], "text/plain");
        assert_eq!(inert["warning"], "");

        let active = op_download_metadata(&json!({
            "source": "response_file",
            "format": "html",
            "info": {"filename": "demo.html", "mime": "text/html", "scriptRisk": true},
            "interactive": true
        }))
        .unwrap();
        assert_eq!(active["filename"], "demo.html");
        assert_eq!(active["mime"], "text/html");
        assert_eq!(active["warning"], WARNING);
    }
}
