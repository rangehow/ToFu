//! Paper podcast script/audio/status, translation/report caches, and report export handlers.

use super::*;
use crate::routes::database_panel::{
    open_regular_nofollow, read_regular_nofollow_bounded, read_regular_nofollow_to_string_bounded,
};

pub(super) async fn handle_podcast_script(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let phash = query_param(query, "paper_hash")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    let mode = query_param(query, "mode")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "short".to_owned());
    let lang = query_param(query, "lang")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "zh".to_owned());
    let voice = query_param(query, "voice")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    if phash.is_empty() || !is_safe_hash_dir(&phash) {
        return Some(v4_bad_request(
            method,
            "paper_hash required",
            path,
            request_id,
        ));
    }
    if !valid_podcast_variant(&mode, &lang) {
        return Some(v4_bad_request(
            method,
            "Unsupported podcast mode or language",
            path,
            request_id,
        ));
    }
    let eff_voice = if voice.is_empty() {
        podcast_default_voice(routes)
    } else {
        voice
    };

    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("paper_hash".to_owned(), Value::String(phash.clone()));
    payload.insert("mode".to_owned(), Value::String(mode.clone()));
    payload.insert("lang".to_owned(), Value::String(lang.clone()));
    payload.insert("voice".to_owned(), Value::String(eff_voice.clone()));

    let raw = match routes.query("paper.podcast.get", payload).await {
        Ok(val) => val,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let Some(row) = raw.as_object() else {
        return Some(v4_not_found(method, "Podcast not found", path, request_id));
    };
    if !matches!(
        row.get("status").and_then(Value::as_str),
        Some("done" | "script_only")
    ) {
        return Some(v4_not_found(method, "Podcast not found", path, request_id));
    }
    let data = cached_podcast_view(routes, owner_id, &phash, &mode, &lang, &eff_voice, row);
    Some(v4_conditional_read_response(
        method, headers, &data, request_id,
    ))
}

pub(in crate::routes) fn podcast_default_voice(routes: &NativeRoutes) -> String {
    read_regular_nofollow_to_string_bounded(
        &routes.config_dir().join("tts.json"),
        crate::MAX_NATIVE_JSON_BODY_BYTES,
    )
    .ok()
    .and_then(|body| serde_json::from_str::<Value>(&body).ok())
    .and_then(|config| {
        config["default_voice"]
            .as_str()
            .map(str::trim)
            .filter(|voice| !voice.is_empty())
            .map(str::to_owned)
    })
    .unwrap_or_else(|| "alloy".to_owned())
}

pub(in crate::routes) fn valid_podcast_variant(mode: &str, lang: &str) -> bool {
    matches!(mode, "short" | "full") && matches!(lang, "en" | "zh")
}

fn podcast_audio_file(
    routes: &NativeRoutes,
    owner_id: i64,
    paper_hash: &str,
    row: &Map<String, Value>,
) -> Option<PathBuf> {
    if row.get("status").and_then(Value::as_str) != Some("done") {
        return None;
    }
    let root = routes
        .uploads_dir()
        .canonicalize()
        .ok()?
        .join("papers")
        .join("podcast")
        .join(owner_id.to_string())
        .join(paper_hash);
    if root.canonicalize().ok()? != root {
        return None;
    }
    let saved = row.get("file_path")?.as_str()?;
    let file = std::fs::canonicalize(saved).ok()?;
    (file.starts_with(&root) && file.is_file()).then_some(file)
}

pub(in crate::routes) fn cached_podcast_view(
    routes: &NativeRoutes,
    owner_id: i64,
    paper_hash: &str,
    mode: &str,
    lang: &str,
    voice: &str,
    row: &Map<String, Value>,
) -> Value {
    let audio_url =
        podcast_audio_file(routes, owner_id, paper_hash, row).map_or_else(String::new, |_| {
            let voice = if voice.is_empty() {
                "-".to_owned()
            } else {
                percent_encode_component(voice)
            };
            format!("/api/v4/paper/podcast/audio/{paper_hash}/{mode}/{lang}/{voice}")
        });
    let parse_document = |value: Option<&Value>| match value {
        Some(value @ Value::Object(_)) => value.clone(),
        Some(Value::String(text)) => serde_json::from_str::<Value>(text)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({})),
        _ => json!({}),
    };
    json!({
        "script": parse_document(row.get("script_json").or_else(|| row.get("script"))),
        "meta": parse_document(row.get("meta").or_else(|| row.get("meta_json"))),
        "scriptOnly": audio_url.is_empty(),
        "audioUrl": audio_url,
        "durationSec": row.get("duration_sec").and_then(Value::as_f64).unwrap_or(0.0),
    })
}

pub(super) async fn handle_podcast_audio(
    routes: &NativeRoutes,
    paper_hash: &str,
    mode: &str,
    lang: &str,
    raw_voice: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !is_safe_hash_dir(paper_hash) {
        return v4_bad_request(method, "invalid paper_hash", path, request_id);
    }
    if !valid_podcast_variant(mode, lang) {
        return v4_bad_request(
            method,
            "Unsupported podcast mode or language",
            path,
            request_id,
        );
    }
    let voice = if raw_voice == "-" { "" } else { raw_voice };
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert(
        "paper_hash".to_owned(),
        Value::String(paper_hash.to_owned()),
    );
    payload.insert("mode".to_owned(), Value::String(mode.to_owned()));
    payload.insert("lang".to_owned(), Value::String(lang.to_owned()));
    payload.insert("voice".to_owned(), Value::String(voice.to_owned()));

    let raw = match routes.query("paper.podcast.get", payload).await {
        Ok(val) => val,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some(row) = raw.as_object() else {
        return v4_not_found(method, "Podcast audio not found", path, request_id);
    };
    let Some(real) = podcast_audio_file(routes, owner_id, paper_hash, row) else {
        return v4_not_found(method, "Podcast audio not found", path, request_id);
    };
    let mime = match real
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        _ => "application/octet-stream",
    };
    serve_conditional_file(
        method,
        headers,
        &real,
        mime,
        "private, no-cache",
        &[],
        "Podcast audio file missing",
        path,
        request_id,
    )
    .await
}

pub(super) async fn handle_translate_cache(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["lang", "paper_hash", "paper_text"]),
    ) {
        Ok(map) => map,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let mut phash = parsed
        .get("paper_hash")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let lang = parsed
        .get("lang")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if phash.is_empty() {
        let paper_text = parsed
            .get("paper_text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if paper_text.is_empty() {
            return v4_bad_request(
                method,
                "paper_hash or paper_text required",
                path,
                request_id,
            );
        }
        phash = paper_text_hash(paper_text);
    }
    if lang.is_empty() {
        return v4_bad_request(method, "lang required", path, request_id);
    }

    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("paper_hash".to_owned(), Value::String(phash.clone()));
    payload.insert("lang".to_owned(), Value::String(lang));

    if let Ok(Value::Object(row)) = routes.query("paper.translation.get", payload).await {
        if let Some(text) = row.get("text").and_then(Value::as_str) {
            if !text.is_empty() {
                return v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"text": text, "paper_hash": phash}),
                    request_id,
                );
            }
        }
    }
    v4_json_response(method, StatusCode::OK, &json!({"ok": false}), request_id)
}

pub(super) async fn handle_report_cache(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["lang", "paper_hash", "paper_text"]),
    ) {
        Ok(map) => map,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let mut phash = parsed
        .get("paper_hash")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let lang = parsed
        .get("lang")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("en")
        .to_owned();
    if phash.is_empty() {
        let paper_text = parsed
            .get("paper_text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if paper_text.is_empty() {
            return Some(v4_bad_request(
                method,
                "No paper_hash or paper_text",
                path,
                request_id,
            ));
        }
        phash = paper_text_hash(paper_text);
    }

    let cache = reopen_paper_report(routes, owner_id, &phash, &lang, None).await;
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &cache.unwrap_or_else(|| json!({"ok": false})),
        request_id,
    ))
}

pub(super) async fn reopen_paper_report(
    routes: &NativeRoutes,
    owner_id: i64,
    phash: &str,
    preferred_lang: &str,
    fallback_lang: Option<&str>,
) -> Option<Value> {
    use tofu_paper::{prompts_and_report::report_reopen_sibling_langs, review::parse_report_lang};

    let groups = std::iter::once(preferred_lang)
        .chain(fallback_lang)
        .filter(|lang| !is_review_family(lang))
        .map(|lang| {
            let parsed = parse_report_lang(lang, None);
            let ui_lang = parsed["ui_lang"].as_str().unwrap_or("en");
            (lang.to_owned(), json!(report_reopen_sibling_langs(ui_lang)))
        })
        .collect();
    let request = Map::from_iter([
        ("user_id".into(), json!(owner_id)),
        ("paper_hash".into(), json!(phash)),
        ("preferred_lang".into(), json!(preferred_lang)),
        ("fallback_lang".into(), json!(fallback_lang)),
        ("sibling_langs_by_base".into(), Value::Object(groups)),
    ]);
    let bundle = routes.query("paper.report.reopen", request).await.ok()?;
    let row = &bundle["report"];
    let markdown = row["report"].as_str().filter(|report| !report.is_empty())?;
    let lang = row["lang"].as_str()?;
    if lang != preferred_lang && Some(lang) != fallback_lang {
        return None;
    }
    let review = is_review_family(lang);
    let parsed = parse_report_lang(lang, None);
    let ui_lang = parsed["ui_lang"].as_str().unwrap_or("en");
    let sibling_languages = report_reopen_sibling_langs(ui_lang);

    let images = if review {
        Vec::new()
    } else {
        cached_report_images(routes, phash)
    };
    let projected = tofu_paper::prompts_and_report::inject_images_into_report(
        markdown, &images, ui_lang, !review, !review,
    );
    let mut fallback_title = String::new();
    if is_safe_hash_dir(phash)
        && tofu_paper::prompts_and_report::extract_title_from_report(&projected).is_empty()
    {
        let request = Map::from_iter([
            ("user_id".into(), json!(owner_id)),
            ("paper_hash".into(), json!(phash)),
            ("max_text_chars".into(), json!(0)),
        ]);
        if let Ok(row) = routes.query("paper.library.identity", request).await {
            let title = row["title"].as_str().unwrap_or("").trim();
            let arxiv = row["arxiv_id"]
                .as_str()
                .or_else(|| row["arxivId"].as_str())
                .unwrap_or("")
                .trim();
            fallback_title = if !title.is_empty() {
                title.to_owned()
            } else if !arxiv.is_empty() {
                format!("arXiv:{arxiv}")
            } else {
                String::new()
            };
        }
    }

    let mut report = tofu_paper::prompts_and_report::ensure_title_heading_with_fallback(
        &projected,
        &fallback_title,
    );
    let mut meta = row["meta"]
        .as_object()
        .cloned()
        .map_or(Value::Null, Value::Object);
    let mut response = Map::new();
    if let Some(siblings) = bundle["siblings"].as_array().filter(|_| !review) {
        let find = |lang: &str| siblings.iter().find(|row| row["lang"] == lang);
        let [insight_lang, termfill_lang, checkpoints_lang] = &sibling_languages;
        if let Some(insight) = find(insight_lang) {
            let section = insight["report"].as_str().unwrap_or("");
            if !section.is_empty() && insight["meta"]["items"].is_object() {
                response.insert(
                    "insight".into(),
                    json!({
                        "items": insight["meta"]["items"],
                        "baseline": insight["meta"]["baseline"],
                        "usage": insight["meta"]["usage"],
                        "markdown": section,
                        "lang": ui_lang,
                    }),
                );
            } else {
                append_cached_report_section(&mut report, section);
            }
        }
        if let Some(section) = find(termfill_lang)
            .and_then(|termfill| termfill["report"].as_str())
            .filter(|section| !section.trim().is_empty())
        {
            append_cached_report_section(&mut report, section);
            if let Some(audit) = meta.get_mut("terminologyAudit") {
                *audit = Value::Null;
            }
        }
        if let Some(checkpoints) = find(checkpoints_lang)
            .map(|row| &row["meta"]["items"])
            .filter(|items| items.is_array())
        {
            response.insert(
                "checkpoints".into(),
                json!({"items":checkpoints,"lang":ui_lang}),
            );
        }
    }

    response.extend([
        ("cached".into(), json!(true)),
        ("report".into(), json!(report)),
        ("paper_hash".into(), json!(phash)),
        ("lang".into(), json!(lang)),
        ("meta".into(), meta),
    ]);
    Some(Value::Object(response))
}

fn append_cached_report_section(report: &mut String, section: &str) {
    let section = section.trim();
    if let Some(heading) = section.lines().next() {
        if !report.contains(heading.trim()) {
            report.truncate(report.trim_end().len());
            report.push_str("\n\n");
            report.push_str(section);
            report.push('\n');
        }
    }
}

pub(in crate::routes) fn cached_report_images(routes: &NativeRoutes, phash: &str) -> Vec<Value> {
    let Some((directory, images)) = cached_report_image_manifest(routes, phash) else {
        return Vec::new();
    };
    let prefix = format!("/api/paper/images/{phash}/");
    images
        .into_iter()
        .filter(|image| {
            image["url"]
                .as_str()
                .and_then(|url| url.strip_prefix(&prefix))
                .and_then(|name| cached_report_image(&directory, name))
                .is_some()
        })
        .collect()
}

pub(crate) fn legacy_cached_report_image(
    routes: &NativeRoutes,
    phash: &str,
    name: &str,
) -> Option<PathBuf> {
    let (directory, images) = cached_report_image_manifest(routes, phash)?;
    let expected = format!("/api/paper/images/{phash}/{name}");
    images
        .iter()
        .any(|image| image["url"] == expected)
        .then_some(())?;
    cached_report_image(&directory, name)
}

fn cached_report_image_manifest(
    routes: &NativeRoutes,
    phash: &str,
) -> Option<(PathBuf, Vec<Value>)> {
    let directory = cached_report_image_dir(routes, phash)?;
    let path = directory.join("manifest.json");
    let raw = read_regular_nofollow_bounded(&path, crate::MAX_NATIVE_JSON_BODY_BYTES).ok()?;
    let mut manifest: Value = serde_json::from_slice(&raw).ok()?;
    if manifest["version"] != 8
        || manifest["complete"] != true
        || manifest["selection"].get("max_images") != Some(&Value::Null)
    {
        return None;
    }
    match manifest.get_mut("images")?.take() {
        Value::Array(images) => Some((directory, images)),
        _ => None,
    }
}

fn cached_report_image_dir(routes: &NativeRoutes, phash: &str) -> Option<PathBuf> {
    if !is_safe_hash_dir(phash) {
        return None;
    }
    let directory = routes
        .uploads_dir()
        .canonicalize()
        .ok()?
        .join("papers")
        .join("images")
        .join(phash);
    (directory.canonicalize().ok()? == directory).then_some(directory)
}

fn cached_report_image(directory: &Path, name: &str) -> Option<PathBuf> {
    let (stem, extension) = name.rsplit_once('.')?;
    let (number, page) = stem.strip_prefix("fig_")?.split_once("_p")?;
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    if !digits(number) || !digits(page) {
        return None;
    }
    let file = directory.join(name);
    let signature: &[u8] = match extension {
        "png" => b"\x89PNG\r\n\x1a\n",
        "jpg" | "jpeg" => b"\xff\xd8\xff",
        _ => return None,
    };
    let mut prefix = [0; 8];
    let prefix = &mut prefix[..signature.len()];
    open_regular_nofollow(&file).ok()?.read_exact(prefix).ok()?;
    (prefix == signature).then_some(file)
}

pub(super) async fn handle_podcast_status(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let tenant = crate::routes::tenant_id_str(principal);
    let models = match podcast_tts_models(routes, owner_id, &tenant).await {
        Ok(models) => models,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    let default_voice = if models.is_empty() {
        String::new()
    } else {
        podcast_default_voice(routes)
    };
    let data = json!({
        "tts_available": !models.is_empty(),
        "models": models,
        "default_voice": default_voice,
        "modes": {
            "short": {"target":300,"min":240,"max":360},
            "full": {"target":900,"min":720,"max":1080},
        }
    });
    Some(v4_conditional_read_response(
        method, headers, &data, request_id,
    ))
}

pub(in crate::routes) async fn podcast_tts_models(
    routes: &NativeRoutes,
    owner_id: i64,
    tenant: &str,
) -> Result<Vec<Value>, RouteStorageError> {
    use tofu_model_routing::{
        native_route::capability_routes_for_authority, selection::CompiledAuthority,
    };

    let row = routes
        .query(
            "model_routing.get",
            Map::from_iter([
                ("owner_user_id".into(), json!(owner_id)),
                ("tenant_id".into(), json!(tenant)),
            ]),
        )
        .await?;
    if row.is_null() {
        return Ok(Vec::new());
    }
    let invalid = |_| {
        RouteStorageError::new(
            "database_protocol_error",
            "Invalid Podcast routing catalog",
            false,
            None,
            None,
        )
    };
    let authority = CompiledAuthority::from_normalized(row["document"].clone()).map_err(invalid)?;
    capability_routes_for_authority(&authority, "tts", &[], now_seconds())
        .map(|candidates| {
            candidates
                .into_iter()
                .map(|route| {
                    json!({
                        "model":route["model_id"],"provider_id":route["provider_id"],
                    })
                })
                .collect()
        })
        .map_err(invalid)
}

fn is_review_family(lang_key: &str) -> bool {
    let low = lang_key.trim().to_ascii_lowercase();
    low.starts_with("review:") || low.starts_with("rebuttal:")
}

fn percent_unquote_once(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                out.push(((hi << 4) | lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn has_valid_image_manifest(uploads_dir: &Path, phash: &str) -> bool {
    let manifest_path = uploads_dir
        .join("papers")
        .join("images")
        .join(phash)
        .join("manifest.json");
    let Ok(raw) =
        read_regular_nofollow_to_string_bounded(&manifest_path, crate::MAX_NATIVE_JSON_BODY_BYTES)
    else {
        return false;
    };
    let Ok(Value::Object(data)) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    if data.get("version").and_then(Value::as_i64) != Some(8)
        || data.get("complete") != Some(&Value::Bool(true))
    {
        return false;
    }
    let max_images_is_none = data
        .get("selection")
        .and_then(Value::as_object)
        .map(|sel| matches!(sel.get("max_images"), Some(Value::Null)))
        .unwrap_or(false);
    if !max_images_is_none {
        return false;
    }
    data.get("images")
        .and_then(Value::as_array)
        .is_some_and(|imgs| {
            imgs.iter().any(|im| {
                im.as_object()
                    .and_then(|o| o.get("url"))
                    .and_then(Value::as_str)
                    .is_some_and(|u| !u.is_empty())
            })
        })
}

fn is_placeholder_paper_title(title: &str) -> bool {
    let t = title.trim();
    if t.is_empty() {
        return true;
    }
    let low = t.to_ascii_lowercase();
    if let Some(rest) = low.strip_prefix("arxiv") {
        if rest.starts_with(':') || rest.starts_with(|c: char| c.is_whitespace()) {
            return true;
        }
    }
    false
}

fn strip_markdown_links(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '[' {
            if let Some(close_br) = chars[i + 1..].iter().position(|&c| c == ']') {
                let close_br_idx = i + 1 + close_br;
                if close_br_idx + 1 < chars.len() && chars[close_br_idx + 1] == '(' {
                    if let Some(close_par) =
                        chars[close_br_idx + 2..].iter().position(|&c| c == ')')
                    {
                        for &ch in &chars[i + 1..close_br_idx] {
                            out.push(ch);
                        }
                        i = close_br_idx + 2 + close_par + 1;
                        continue;
                    }
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn extract_title_from_report_md(report_md: &str) -> String {
    for line in report_md.lines() {
        let Some(after_bar) = line.strip_prefix('|') else {
            continue;
        };
        let mut parts = after_bar.splitn(3, '|');
        let Some(col1) = parts.next() else {
            continue;
        };
        let Some(col2) = parts.next() else {
            continue;
        };
        if parts.next().is_none() {
            continue;
        }
        let label = col1.trim().trim_matches('*').trim();
        if !label.eq_ignore_ascii_case("title") && label != "标题" {
            continue;
        }
        let cleaned = strip_markdown_links(col2.trim())
            .chars()
            .filter(|c| !matches!(c, '*' | '`' | '_'))
            .collect::<String>();
        let trimmed = cleaned.trim();
        let low = trimmed.to_lowercase();
        let is_ph = trimmed.is_empty()
            || matches!(
                low.as_str(),
                "(full title)"
                    | "（完整标题）"
                    | "(完整标题)"
                    | "full title"
                    | "完整标题"
                    | "n/a"
                    | "na"
                    | "-"
                    | "—"
                    | "title"
            )
            || is_placeholder_paper_title(trimmed);
        if is_ph {
            return String::new();
        }
        let collapsed: String = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
        return collapsed.chars().take(500).collect();
    }
    String::new()
}

pub(super) fn ensure_title_heading_md(report_md: &str, fallback_title: &str) -> String {
    if report_md.is_empty() {
        return String::new();
    }
    let card_title = extract_title_from_report_md(report_md);
    let title = if !card_title.is_empty() {
        card_title
    } else {
        fallback_title.to_owned()
    };

    // Match `re.match(r'^\s*#\s+(.+?)\s*$', report_md, re.MULTILINE)` on start of string.
    let trimmed_start = report_md.trim_start();
    if let Some(after_hash) = trimmed_start.strip_prefix('#') {
        let has_space_then_nonspace = after_hash
            .chars()
            .next()
            .is_some_and(|c| c.is_whitespace() && c != '\n' && c != '\r');
        if has_space_then_nonspace {
            let first_line_end = report_md.find('\n').unwrap_or(report_md.len());
            let first_line = &report_md[..first_line_end];
            let first_h1 = first_line
                .trim_start()
                .strip_prefix('#')
                .unwrap_or("")
                .trim();
            if !first_h1.is_empty() {
                if is_placeholder_paper_title(first_h1)
                    && !title.is_empty()
                    && !is_placeholder_paper_title(&title)
                {
                    let rest = &report_md[first_line_end..];
                    return format!("# {title}{rest}");
                }
                return report_md.to_owned();
            }
        }
    }

    if title.is_empty() {
        return report_md.to_owned();
    }
    format!("# {title}\n\n{}", report_md.trim_start())
}

pub(super) fn safe_report_export_slug(title: &str) -> String {
    let mut out = String::new();
    let mut prev_underscore = false;
    for ch in title.chars() {
        if ch.is_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
            prev_underscore = false;
        } else if !prev_underscore {
            out.push('_');
            prev_underscore = true;
        }
    }
    let truncated: String = out.chars().take(80).collect();
    if truncated.is_empty() {
        "paper".to_owned()
    } else {
        truncated
    }
}

pub(super) async fn handle_report_export(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let phash = query_param(query, "paper_hash")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    let mut lang = query_param(query, "lang")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "en".to_owned());
    if lang.contains('%') {
        let decoded = percent_unquote_once(&lang);
        if decoded != lang {
            lang = decoded;
        }
    }
    let fmt = query_param(query, "format")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "md".to_owned());
    if !matches!(fmt.as_str(), "md" | "html" | "pdf") {
        return Some(v4_bad_request(
            method,
            "format must be md, html, or pdf",
            path,
            request_id,
        ));
    }
    if !is_safe_hash_dir(&phash) {
        return Some(v4_bad_request(
            method,
            "invalid paper_hash",
            path,
            request_id,
        ));
    }

    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("paper_hash".to_owned(), Value::String(phash.clone()));
    payload.insert("lang".to_owned(), Value::String(lang.clone()));
    let row = match routes.query("paper.report.get", payload).await {
        Ok(val) => val,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let report = row
        .as_object()
        .and_then(|o| o.get("report"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if report.is_empty() {
        return Some(v4_not_found(method, "report not found", path, request_id));
    }

    let _ = (
        &lang,
        has_valid_image_manifest(&routes.uploads_dir(), &phash),
    );
    let mut id_payload = Map::new();
    id_payload.insert("user_id".to_owned(), Value::from(owner_id));
    id_payload.insert("paper_hash".to_owned(), Value::String(phash.clone()));
    id_payload.insert("max_text_chars".to_owned(), Value::from(0));
    let mut lookup_title = String::new();
    let mut export_title = "Paper Report".to_owned();
    if let Ok(Value::Object(trow)) = routes.query("paper.library.identity", id_payload).await {
        let t = trow
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let arxiv = trow
            .get("arxiv_id")
            .or_else(|| trow.get("arxivId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if !t.is_empty() {
            lookup_title = t.to_owned();
            export_title = t.to_owned();
        } else if !arxiv.is_empty() {
            lookup_title = format!("arXiv:{arxiv}");
            export_title = format!("arXiv:{arxiv}");
        }
    }

    let body_md = ensure_title_heading_md(report, &lookup_title);
    let safe_slug = safe_report_export_slug(&export_title);
    if fmt == "pdf" {
        return Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "pdf_export_unavailable",
            "PDF report export needs the native document renderer",
            path,
            request_id,
        ));
    }
    if fmt == "html" {
        let escaped = body_md
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        let html = format!(
            "<!doctype html><meta charset=\"utf-8\"><title>{}</title>\
             <style>body{{font:16px/1.6 system-ui,sans-serif;max-width:52em;margin:2em auto;padding:0 1em}}\
             pre{{white-space:pre-wrap;word-wrap:break-word}}</style><pre>{escaped}</pre>",
            export_title
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
        );
        let len = html.len();
        let body = if *method == Method::HEAD {
            full_body(Bytes::new())
        } else {
            full_body(Bytes::from(html))
        };
        let mut response = Response::new(body);
        *response.status_mut() = StatusCode::OK;
        response.headers_mut().insert(
            CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        );
        response
            .headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
        response.headers_mut().insert(
            http::header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        response.headers_mut().insert(
            CONTENT_LENGTH,
            HeaderValue::from_str(&len.to_string()).unwrap_or(HeaderValue::from_static("0")),
        );
        if let Ok(disp) = HeaderValue::from_str(&format!(
            "attachment; filename=\"paper_report_{safe_slug}.html\""
        )) {
            response.headers_mut().insert(CONTENT_DISPOSITION, disp);
        }
        return Some(response);
    }
    let content_bytes = body_md.into_bytes();
    let content_len = content_bytes.len();
    let body_stream = if *method == Method::HEAD {
        Full::new(Bytes::new())
            .map_err(|never| match never {})
            .boxed()
    } else {
        Full::new(Bytes::from(content_bytes))
            .map_err(|never| match never {})
            .boxed()
    };
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "text/markdown; charset=utf-8")
        .header(CONTENT_LENGTH, content_len.to_string())
        .header(CACHE_CONTROL, "private, no-store")
        .header(http::header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header("X-Request-Id", request_id);
    if let Ok(disp) = HeaderValue::from_str(&format!(
        "attachment; filename=\"paper_report_{safe_slug}.md\""
    )) {
        builder = builder.header(CONTENT_DISPOSITION, disp);
    }
    Some(
        builder
            .body(body_stream)
            .unwrap_or_else(|_| v4_internal_error(method, "response error", path, request_id)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::ApiStoragePort;
    use std::collections::BTreeSet;
    use std::sync::Arc;

    struct ReportExportStore;

    impl ApiStoragePort for ReportExportStore {
        fn query(
            &self,
            operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "paper.report.get" => Ok(json!({ "report": "Summary body a & b < c > d" })),
                "paper.library.identity" => Ok(json!({ "title": "a & b < c > d" })),
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
    }

    fn test_principal() -> AuthContext {
        AuthContext {
            key_id: "k-1".to_owned(),
            name: "user-1".to_owned(),
            scopes: BTreeSet::from(["paper".to_owned()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: "1".to_owned(),
            tenant_id: Some("default".to_owned()),
        }
    }

    #[tokio::test]
    async fn report_export_html_sets_no_store_nosniff_and_escapes_title() {
        let routes = NativeRoutes::with_store(Arc::new(ReportExportStore));
        let auth = test_principal();
        let resp = handle_report_export(
            &routes,
            &Method::GET,
            "/api/v4/paper/report/export",
            Some("paper_hash=0123456789abcdef&lang=en&format=html"),
            Some(&auth),
            "req-report-html",
        )
        .await
        .expect("report export handled");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/html; charset=utf-8")
        );
        assert_eq!(
            resp.headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
        assert_eq!(
            resp.headers()
                .get(http::header::X_CONTENT_TYPE_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body = std::str::from_utf8(&bytes).expect("utf-8 html");
        assert!(
            body.contains("<title>a &amp; b &lt; c &gt; d</title>"),
            "unexpected escaped title in html: {body}"
        );
    }

    #[tokio::test]
    async fn report_export_markdown_sets_no_store_and_nosniff() {
        let routes = NativeRoutes::with_store(Arc::new(ReportExportStore));
        let auth = test_principal();
        let resp = handle_report_export(
            &routes,
            &Method::GET,
            "/api/v4/paper/report/export",
            Some("paper_hash=0123456789abcdef&lang=en&format=md"),
            Some(&auth),
            "req-report-md",
        )
        .await
        .expect("report export handled");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/markdown; charset=utf-8")
        );
        assert_eq!(
            resp.headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
        assert_eq!(
            resp.headers()
                .get(http::header::X_CONTENT_TYPE_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
    }

    #[test]
    fn media_caches_reads_reject_symlink_fifo_and_oversize() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let cfg_dir = data_dir.join("config");
        let uploads_dir = tmp.path().join("uploads");
        let phash = "abcdef0123456789";
        let img_dir = uploads_dir.join("papers/images").join(phash);
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::create_dir_all(&img_dir).unwrap();
        let routes = NativeRoutes::with_store(Arc::new(ReportExportStore))
            .with_data_dir(&data_dir)
            .with_uploads_dir(&uploads_dir);
        let limit = crate::MAX_NATIVE_JSON_BODY_BYTES;

        // 1. tts.json
        assert_eq!(podcast_default_voice(&routes), "alloy");
        let tts = cfg_dir.join("tts.json");
        std::fs::write(&tts, r#"{"default_voice":"nova"}"#).unwrap();
        assert_eq!(podcast_default_voice(&routes), "nova");
        let prefix = r#"{"default_voice":"nova","pad":""#;
        let suffix = r#""}"#;
        std::fs::write(
            &tts,
            format!(
                "{prefix}{}{suffix}",
                "a".repeat(limit + 1 - prefix.len() - suffix.len())
            ),
        )
        .unwrap();
        assert_eq!(podcast_default_voice(&routes), "alloy");

        // 2. manifest.json (both cached_report_image_manifest and has_valid_image_manifest)
        let manifest_path = img_dir.join("manifest.json");
        let valid_manifest = r#"{"version":8,"complete":true,"selection":{"max_images":null},"images":[{"url":"/api/paper/images/abcdef0123456789/fig_001_p1.png"}]}"#;
        std::fs::write(&manifest_path, valid_manifest).unwrap();
        assert!(cached_report_image_manifest(&routes, phash).is_some());
        assert!(has_valid_image_manifest(&uploads_dir, phash));

        let m_prefix = r#"{"version":8,"complete":true,"selection":{"max_images":null},"images":[{"url":"/api/paper/images/abcdef0123456789/fig_001_p1.png"}],"pad":""#;
        std::fs::write(
            &manifest_path,
            format!(
                "{m_prefix}{}{suffix}",
                "a".repeat(limit + 1 - m_prefix.len() - suffix.len())
            ),
        )
        .unwrap();
        assert!(cached_report_image_manifest(&routes, phash).is_none());
        assert!(!has_valid_image_manifest(&uploads_dir, phash));

        // 3. cached_report_image magic bytes
        let ok_png = img_dir.join("fig_001_p1.png");
        std::fs::write(&ok_png, b"\x89PNG\r\n\x1a\nrest").unwrap();
        assert!(cached_report_image(&img_dir, "fig_001_p1.png").is_some());

        #[cfg(unix)]
        {
            let outside_tts = tmp.path().join("outside_tts.json");
            std::fs::write(&outside_tts, r#"{"default_voice":"echo"}"#).unwrap();
            std::fs::remove_file(&tts).unwrap();
            std::os::unix::fs::symlink(&outside_tts, &tts).unwrap();
            assert_eq!(podcast_default_voice(&routes), "alloy");
            std::fs::remove_file(&tts).unwrap();
            crate::test_fs_helpers::make_fifo(&tts);
            let r = Arc::clone(&routes);
            let v = crate::test_fs_helpers::run_sync_no_fifo_block(
                &tts,
                false,
                "podcast_default_voice FIFO",
                move || podcast_default_voice(&r),
            );
            assert_eq!(v, "alloy");

            let outside_manifest = tmp.path().join("outside_manifest.json");
            std::fs::write(&outside_manifest, valid_manifest).unwrap();
            std::fs::remove_file(&manifest_path).unwrap();
            std::os::unix::fs::symlink(&outside_manifest, &manifest_path).unwrap();
            assert!(cached_report_image_manifest(&routes, phash).is_none());
            assert!(!has_valid_image_manifest(&uploads_dir, phash));
            std::fs::remove_file(&manifest_path).unwrap();
            crate::test_fs_helpers::make_fifo(&manifest_path);
            let r = Arc::clone(&routes);
            let got = crate::test_fs_helpers::run_sync_no_fifo_block(
                &manifest_path,
                false,
                "cached_report_image_manifest FIFO",
                move || cached_report_image_manifest(&r, phash).is_some(),
            );
            assert!(!got);
            let u = uploads_dir.clone();
            let got2 = crate::test_fs_helpers::run_sync_no_fifo_block(
                &manifest_path,
                false,
                "has_valid_image_manifest FIFO",
                move || has_valid_image_manifest(&u, phash),
            );
            assert!(!got2);

            let link_png = img_dir.join("fig_002_p1.png");
            std::os::unix::fs::symlink(&ok_png, &link_png).unwrap();
            assert!(cached_report_image(&img_dir, "fig_002_p1.png").is_none());
            let fifo_png = img_dir.join("fig_003_p1.png");
            crate::test_fs_helpers::make_fifo(&fifo_png);
            let d = img_dir.clone();
            let got3 = crate::test_fs_helpers::run_sync_no_fifo_block(
                &fifo_png,
                false,
                "cached_report_image FIFO",
                move || cached_report_image(&d, "fig_003_p1.png").is_some(),
            );
            assert!(!got3);
        }
    }
}
