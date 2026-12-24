//! Authorized stock, generated image, and configured text-to-video inputs.

#[path = "stock_media.rs"]
mod stock_media;
#[path = "t2v_media.rs"]
mod t2v_media;

use crate::routes::database_panel::{read_regular_nofollow_in_dir_bounded, BoundedReadError};
use crate::routes::http_client::{
    request_bytes, resolve_owner_provider_target, validate_public_fetch_url_async, OutboundResponse,
};
use crate::routes::{llm_live::decode_base64_std, NativeRoutes};
use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;

const TASK_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const IMAGE_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
const T2V_CLIP_BYTES: usize = 48 * 1024 * 1024;
const REPLACEMENT_VIDEO_FILE: &str = "output.mp4";

pub struct ReplacementMedia {
    pub bytes: Vec<u8>,
    pub suffix: String,
    pub attribution: Value,
}

pub async fn resolve_replacement_media(
    routes: Option<&NativeRoutes>,
    owner: i64,
    tenant: &str,
    query: &str,
    kind: &str,
    video: bool,
) -> Option<ReplacementMedia> {
    resolve_replacement_media_for_aspect(routes, owner, tenant, query, kind, video, 0, 0).await
}

/// Aspect-aware replacement media resolver: derives Pexels orientation (`landscape`,
/// `portrait`, `square`) from the film's frame dimensions and prefers owner-scoped
/// `video_gen` (`media_providers::generate_video_owned`) over legacy `TOFU_T2V_*` env vars.
pub async fn resolve_replacement_media_for_aspect(
    routes: Option<&NativeRoutes>,
    owner: i64,
    tenant: &str,
    query: &str,
    kind: &str,
    video: bool,
    width: i64,
    height: i64,
) -> Option<ReplacementMedia> {
    let orientation = if width > 0 && height > 0 {
        super::media_providers::stock_orientation_for_aspect(width, height)
    } else {
        "portrait"
    };
    match kind {
        "stock" => match stock(query, video, orientation).await {
            None if video => match owned_video_fallback(routes, owner, tenant, query).await {
                Some(m) => Some(m),
                None => generated_video(query).await,
            },
            media => media,
        },
        "generate" if !video => generate(routes?, owner, tenant, query).await,
        "t2v" if video => match owned_video_fallback(routes, owner, tenant, query).await {
            Some(m) => Some(m),
            None => generated_video(query).await,
        },
        _ => None,
    }
}

fn create_replacement_video_dir() -> std::io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("tofu-replacement-video-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder.tempdir()
}

fn read_replacement_video_bytes(dir: &Path) -> Result<Vec<u8>, BoundedReadError> {
    read_regular_nofollow_in_dir_bounded(dir, REPLACEMENT_VIDEO_FILE, T2V_CLIP_BYTES)
}

async fn owned_video_fallback(
    routes: Option<&NativeRoutes>,
    owner: i64,
    tenant: &str,
    query: &str,
) -> Option<ReplacementMedia> {
    let routes = routes?;
    let dir = crate::spawn_blocking(create_replacement_video_dir)
        .await
        .ok()?
        .ok()?;
    let tmp_path = dir.path().join(REPLACEMENT_VIDEO_FILE);
    let output_path = tmp_path.to_str()?;
    let res = super::media_providers::generate_video_owned(
        routes,
        owner,
        tenant,
        &json!({
            "prompt": query,
            "output_path": output_path,
            "duration_s": 5,
        }),
    )
    .await
    .ok()?;
    let bytes = crate::spawn_blocking(move || {
        let result = read_replacement_video_bytes(dir.path());
        drop(dir);
        result
    })
    .await
    .ok()?
    .ok()?;
    if bytes.is_empty() {
        return None;
    }
    Some(ReplacementMedia {
        bytes,
        suffix: ".mp4".to_string(),
        attribution: json!({
            "provider": res["provider"],
            "model": res["model"],
            "query": query,
            "mode": res["mode"],
        }),
    })
}

async fn stock(query: &str, video: bool, orientation: &str) -> Option<ReplacementMedia> {
    let authorization = std::env::var("PEXELS_API_KEY").ok()?;
    let plan = stock_media::dispatch(
        "production.stock_media.prepare_search",
        &json!({
            "has_key":!authorization.trim().is_empty(),
            "request":{"query":query,"kind":if video { "video" } else { "image" }},
            "orientation":orientation,
        }),
    )
    .ok()?;
    let mut endpoint = url::Url::parse(plan["endpoint"].as_str()?).ok()?;
    for (key, value) in plan["params"].as_object()? {
        endpoint.query_pairs_mut().append_pair(
            key,
            &value
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| value.to_string()),
        );
    }
    let answer = fetch(
        "GET",
        endpoint.as_str(),
        &[("Authorization".into(), authorization)],
        None,
        20,
        TASK_RESPONSE_BYTES,
    )
    .await?;
    let result = stock_media::dispatch("production.stock_media.parse_search", &json!({
        "search_kind":plan["search_kind"],"raw_len":answer.body.len(),"raw_text":String::from_utf8(answer.body).ok()?,
    })).ok()?;
    let url = stock_media::dispatch(
        "production.stock_media.trusted_media_url",
        &json!({"url":result["remote_url"]}),
    )
    .ok()?;
    let answer = fetch(
        "GET",
        url.as_str()?,
        &[],
        None,
        30,
        usize::try_from(plan["maximum"].as_u64()?).ok()?,
    )
    .await?;
    let attribution = stock_media::dispatch("production.stock_media.validate_download_headers", &json!({
        "maximum":plan["maximum"],"expected_prefix":plan["expected_prefix"],"search_kind":plan["search_kind"],
        "requested_kind":plan["requested_kind"],"query":plan["query"],"page_url":result["page_url"],
        "creator":result["creator"],"creator_url":result["creator_url"],
        "content_type":answer.headers.get("content-type"),"content_length":answer.body.len(),
    })).ok()?;
    Some(ReplacementMedia {
        suffix: attribution["suffix"].as_str()?.to_owned(),
        bytes: answer.body,
        attribution,
    })
}

async fn generate(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    query: &str,
) -> Option<ReplacementMedia> {
    let target = resolve_owner_provider_target(routes, owner, tenant, None, None, "image")
        .await
        .ok()?;
    let mut headers = bearer_headers(&target.api_key);
    headers.extend(target.extra_headers);
    let base = target.base_url.trim_end_matches('/');
    let endpoint = if base.ends_with("/images/generations") {
        base.to_owned()
    } else {
        format!("{base}/images/generations")
    };
    let answer = fetch(
        "POST",
        &endpoint,
        &headers,
        Some(json!({
            "model":target.wire_model,"prompt":query,"n":1,"response_format":"b64_json",
        })),
        180,
        IMAGE_RESPONSE_BYTES,
    )
    .await?;
    let data: Value = serde_json::from_slice(&answer.body).ok()?;
    let image = data["data"].as_array()?.first()?;
    let bytes = if let Some(encoded) = image["b64_json"].as_str() {
        decode_base64_std(encoded).ok()?
    } else {
        let url = image["url"].as_str()?;
        validate_public_fetch_url_async(url, None).await.ok()?;
        fetch("GET", url, &[], None, 30, IMAGE_RESPONSE_BYTES)
            .await?
            .body
    };
    let suffix = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        ".png"
    } else if bytes.starts_with(&[255, 216, 255]) {
        ".jpg"
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        ".webp"
    } else {
        return None;
    };
    Some(ReplacementMedia {
        bytes,
        suffix: suffix.to_owned(),
        attribution: json!({"provider":target.provider_id,"model":target.wire_model,"query":query}),
    })
}

async fn generated_video(query: &str) -> Option<ReplacementMedia> {
    let key = std::env::var("TOFU_T2V_API_KEY").ok()?;
    let mut environment = serde_json::Map::new();
    for field in [
        "TOFU_T2V_BASE_URL",
        "TOFU_T2V_MODEL",
        "TOFU_T2V_DURATION_S",
        "TOFU_T2V_TIMEOUT_S",
        "TOFU_T2V_POLL_S",
    ] {
        if let Ok(value) = std::env::var(field) {
            environment.insert(field.to_owned(), json!(value));
        }
    }
    environment.insert("TOFU_T2V_API_KEY".into(), json!(!key.trim().is_empty()));
    let prepared = t2v_media::dispatch(
        "production.t2v_media.prepare_request",
        &json!({"query":query,"kind":"video","env":environment}),
    )
    .ok()?;
    let headers = bearer_headers(&key);
    let answer = fetch(
        "POST",
        prepared["submit_url"].as_str()?,
        &headers,
        Some(prepared["submit_body"].clone()),
        60,
        TASK_RESPONSE_BYTES,
    )
    .await?;
    let submit = t2v_media::dispatch("production.t2v_media.parse_submit", &json!({
        "raw_len":answer.body.len(),"raw_text":String::from_utf8(answer.body).ok()?,"base":prepared["base"],
    })).ok()?;
    let timeout = Duration::try_from_secs_f64(prepared["timeout_s"].as_f64()?).ok()?;
    let period = Duration::try_from_secs_f64(prepared["poll_s"].as_f64()?).ok()?;
    let poll_url = submit["poll_url"].as_str()?;
    let video = tokio::time::timeout(timeout, async {
        loop {
            tokio::time::sleep(period).await;
            let answer = fetch("GET", poll_url, &headers, None, 30, TASK_RESPONSE_BYTES).await?;
            let poll = t2v_media::dispatch(
                "production.t2v_media.parse_poll",
                &json!({
                    "raw_len":answer.body.len(),"raw_text":String::from_utf8(answer.body).ok()?,
                }),
            )
            .ok()?;
            if poll["done"] == true {
                return poll["video_url"].as_str().map(str::to_owned);
            }
        }
    })
    .await
    .ok()??;
    validate_public_fetch_url_async(&video, None).await.ok()?;
    let answer = fetch("GET", &video, &[], None, 120, T2V_CLIP_BYTES).await?;
    let attribution = t2v_media::dispatch(
        "production.t2v_media.validate_download",
        &json!({
            "content_type":answer.headers.get("content-type"),"byte_len":answer.body.len(),
            "model":prepared["model"],"query":query,"duration_s":prepared["duration_s"],
        }),
    )
    .ok()?;
    Some(ReplacementMedia {
        bytes: answer.body,
        suffix: attribution["suffix"].as_str()?.to_owned(),
        attribution,
    })
}

fn bearer_headers(key: &str) -> Vec<(String, String)> {
    let mut headers = vec![("Content-Type".into(), "application/json".into())];
    if !key.is_empty() {
        headers.push(("Authorization".into(), format!("Bearer {key}")));
    }
    headers
}

async fn fetch(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<Value>,
    timeout: u64,
    maximum: usize,
) -> Option<OutboundResponse> {
    let body = body
        .map(|value| serde_json::to_vec(&value))
        .transpose()
        .ok()?;
    let response = request_bytes(method, url, headers, body, timeout, false, maximum)
        .await
        .ok()?;
    (response.status / 100 == 2 && !response.body.is_empty()).then_some(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_media_tempdir_is_private_0700_and_cleaned_on_drop() {
        let dir = create_replacement_video_dir().expect("create replacement video tempdir");
        let path = dir.path().to_path_buf();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .expect("utf-8 tempdir name");
        assert!(
            name.starts_with("tofu-replacement-video-"),
            "unexpected tempdir prefix: {name}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::symlink_metadata(&path)
                .expect("stat tempdir")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700, "replacement video tempdir must be 0o700");
        }
        drop(dir);
        assert!(
            !path.exists(),
            "replacement video tempdir must be removed on drop"
        );
    }

    #[test]
    fn replacement_media_read_rejects_symlink_and_oversized() {
        let dir = tempfile::tempdir().expect("tempdir");
        let output = dir.path().join(REPLACEMENT_VIDEO_FILE);
        std::fs::write(&output, b"ftypmp42").expect("write regular mp4");
        assert_eq!(
            read_replacement_video_bytes(dir.path()).expect("read regular mp4"),
            b"ftypmp42"
        );

        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().expect("outside tempdir");
            let secret = outside.path().join("secret.mp4");
            std::fs::write(&secret, b"secret").expect("write outside target");
            let link_dir = tempfile::tempdir().expect("link tempdir");
            std::os::unix::fs::symlink(&secret, link_dir.path().join(REPLACEMENT_VIDEO_FILE))
                .expect("create symlink");
            assert!(
                matches!(
                    read_replacement_video_bytes(link_dir.path()),
                    Err(BoundedReadError::Symlink)
                ),
                "symlinked output.mp4 must be rejected"
            );
        }

        let big_dir = tempfile::tempdir().expect("big tempdir");
        let big_file = std::fs::File::create(big_dir.path().join(REPLACEMENT_VIDEO_FILE))
            .expect("create oversized mp4");
        big_file
            .set_len(T2V_CLIP_BYTES as u64 + 1)
            .expect("set oversized sparse length");
        assert!(
            matches!(
                read_replacement_video_bytes(big_dir.path()),
                Err(BoundedReadError::TooLarge {
                    limit: T2V_CLIP_BYTES
                })
            ),
            "output.mp4 exceeding T2V_CLIP_BYTES must be rejected"
        );
    }
}
