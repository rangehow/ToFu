//! Native Rust handler for `POST /api/v4/audio/transcribe`
//! (mirrors `packages/tofu-front-rs/host/src/routes` + `packages/tofu-core-utils/src`).

use crate::auth::AuthContext;
use crate::routes::http_client::{request_bytes, resolve_owner_provider_target};
use crate::routes::multipart::parse_multipart;
use crate::routes::{
    guess_mime_type, random_hex, require_owner_id, tenant_id_str, v4_bad_request, v4_forbidden,
    v4_json_response, v4_service_unavailable, v4_status_problem, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::header::CONTENT_LENGTH;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Value};
use std::path::Path;

const DEFAULT_AUDIO_MAX_BYTES: usize = 25 * 1024 * 1024;
const ALLOWED_AUDIO_EXTS: &[&str] = &[
    ".webm", ".ogg", ".opus", ".wav", ".mp3", ".mpeg", ".mpga", ".m4a", ".mp4", ".flac", ".aac",
];

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST && path == "/api/v4/audio/transcribe"
}

fn audio_byte_cap() -> usize {
    std::env::var("TOFU_AUDIO_MAX_BYTES")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_AUDIO_MAX_BYTES)
}

fn build_upstream_multipart(
    boundary: &str,
    filename: &str,
    content_type: &str,
    audio_bytes: &[u8],
    model: &str,
    language: Option<&str>,
    prompt: Option<&str>,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(audio_bytes.len() + 1024);
    let safe_name = filename.replace(['"', '\r', '\n'], "_");
    let safe_ct = if content_type.trim().is_empty() {
        "application/octet-stream"
    } else {
        content_type.trim()
    };

    out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    out.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"file\"; filename=\"{safe_name}\"\r\nContent-Type: {safe_ct}\r\n\r\n"
        )
        .as_bytes(),
    );
    out.extend_from_slice(audio_bytes);
    out.extend_from_slice(b"\r\n");

    let mut add_field = |k: &str, v: &str| {
        out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        out.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n").as_bytes(),
        );
    };
    add_field("model", model);
    if let Some(lang) = language {
        add_field("language", lang);
    }
    if let Some(p) = prompt {
        add_field("prompt", p);
    }
    out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    out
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
    if !claims_mutation(method, path) {
        return None;
    }
    let Some(ctx) = principal else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let Some(owner_id) = require_owner_id(Some(ctx)) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if !ctx.has_scope("chat") {
        return Some(v4_forbidden(
            method,
            "Insufficient scope: 'chat' required",
            path,
            request_id,
        ));
    }

    let cap = audio_byte_cap();
    if let Some(cl) = headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<usize>().ok())
    {
        if cl > cap {
            return Some(v4_bad_request(
                method,
                &format!("Audio too large (max {} MB)", cap / (1024 * 1024)),
                path,
                request_id,
            ));
        }
    }

    let parts = match parse_multipart(headers, body) {
        Ok(p) => p,
        Err(_) => return Some(v4_bad_request(method, "No file provided", path, request_id)),
    };

    let Some(file_part) = parts.iter().find(|p| p.name == "file") else {
        return Some(v4_bad_request(method, "No file provided", path, request_id));
    };
    let filename = file_part.filename.as_deref().map(str::trim).unwrap_or("");
    if filename.is_empty() {
        return Some(v4_bad_request(method, "No filename", path, request_id));
    }
    if file_part.data.is_empty() {
        return Some(v4_bad_request(
            method,
            "Empty audio upload",
            path,
            request_id,
        ));
    }
    if file_part.data.len() > cap {
        return Some(v4_bad_request(
            method,
            &format!("Audio too large (max {} MB)", cap / (1024 * 1024)),
            path,
            request_id,
        ));
    }

    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_ascii_lowercase()))
        .unwrap_or_default();
    if !ALLOWED_AUDIO_EXTS.contains(&ext.as_str()) {
        return Some(v4_bad_request(
            method,
            &format!("Unsupported audio format '{ext}'"),
            path,
            request_id,
        ));
    }

    let field_text = |name: &str| -> Option<String> {
        parts
            .iter()
            .find(|p| p.name == name)
            .map(|p| String::from_utf8_lossy(&p.data).trim().to_owned())
            .filter(|s| !s.is_empty())
    };
    let language = field_text("language");
    let prompt = field_text("prompt");
    let requested_model = field_text("model");

    let tenant = tenant_id_str(Some(ctx));
    let target = match resolve_owner_provider_target(
        routes,
        owner_id,
        &tenant,
        requested_model.as_deref(),
        None,
        "transcription",
    )
    .await
    {
        Ok(t) => t,
        Err(msg) => return Some(v4_service_unavailable(method, &msg, path, request_id)),
    };

    let boundary = format!(
        "----ToFuAudio{}",
        random_hex(12).unwrap_or_else(|_| "0123456789ab".to_owned())
    );
    let body_bytes = build_upstream_multipart(
        &boundary,
        filename,
        guess_mime_type(filename),
        &file_part.data,
        &target.wire_model,
        language.as_deref(),
        prompt.as_deref(),
    );
    let mut hdrs = vec![(
        "Content-Type".to_owned(),
        format!("multipart/form-data; boundary={boundary}"),
    )];
    if !target.api_key.is_empty() {
        hdrs.push((
            "Authorization".to_owned(),
            format!("Bearer {}", target.api_key),
        ));
    }
    for (k, v) in &target.extra_headers {
        hdrs.push((k.clone(), v.clone()));
    }

    let url = if target.base_url.ends_with("/audio/transcriptions") {
        target.base_url.clone()
    } else {
        format!("{}/audio/transcriptions", target.base_url)
    };

    let resp = match request_bytes(
        "POST",
        &url,
        &hdrs,
        Some(body_bytes),
        120,
        false,
        4 * 1024 * 1024,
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
        let preview: String = String::from_utf8_lossy(&resp.body)
            .chars()
            .take(300)
            .collect();
        return Some(v4_status_problem(
            method,
            StatusCode::BAD_GATEWAY,
            &format!(
                "Transcription provider HTTP {}: {}",
                resp.status,
                preview.trim()
            ),
            path,
            request_id,
        ));
    }

    let parsed: Value = serde_json::from_slice(&resp.body)
        .unwrap_or_else(|_| json!({"text": String::from_utf8_lossy(&resp.body).trim()}));
    let text = parsed
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let duration_s = parsed.get("duration").and_then(Value::as_f64);

    let mut out = serde_json::Map::new();
    out.insert("text".to_owned(), Value::String(text));
    out.insert("model".to_owned(), Value::String(target.model_id));
    out.insert("provider_id".to_owned(), Value::String(target.provider_id));
    if let Some(d) = duration_s {
        out.insert("durationS".to_owned(), Value::from(d));
    }
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &Value::Object(out),
        request_id,
    ))
}
