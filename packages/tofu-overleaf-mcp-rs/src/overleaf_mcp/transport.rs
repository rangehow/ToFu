#![forbid(unsafe_code)]
//! Overleaf HTTP transport origin validation, CSRF extraction, output URL rewriting, and compile response parsing.

use crate::error::RpcResult;
use crate::overleaf_mcp::contract::{export_err, paper_limit};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::OnceLock;
use url::{form_urlencoded, Url};

fn id_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-zA-Z0-9_-]{1,128}$").expect("valid id regex"))
}

fn artifact_name_for_output(remote_name: &str) -> Option<&'static str> {
    match remote_name {
        "output.pdf" => Some("document.pdf"),
        "output.synctex.gz" => Some("document.synctex.gz"),
        "output.log" => Some("build.log"),
        _ => None,
    }
}

fn parse_origin(raw: &str) -> RpcResult<(String, String, u16)> {
    let parsed = Url::parse(raw).map_err(|_| export_err("export_origin"))?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    if scheme != "https" && scheme != "http" {
        return Err(export_err("export_origin"));
    }
    let Some(host_raw) = parsed.host_str() else {
        return Err(export_err("export_origin"));
    };
    if host_raw.is_empty()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some_and(|f| !f.is_empty())
    {
        return Err(export_err("export_origin"));
    }
    let host = host_raw
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    let port = parsed
        .port()
        .unwrap_or(if scheme == "https" { 443 } else { 80 });
    Ok((scheme, host, port))
}

fn origin_from_value(v: &Value) -> Option<(String, String, u16)> {
    let arr = v.as_array()?;
    if arr.len() != 3 {
        return None;
    }
    let port = u16::try_from(arr[2].as_u64()?).ok()?;
    Some((
        arr[0].as_str()?.to_string(),
        arr[1].as_str()?.to_string(),
        port,
    ))
}

fn origin_to_value(o: &(String, String, u16)) -> Value {
    json!([o.0, o.1, o.2])
}

pub fn transport_validate_origins(payload: &Value) -> RpcResult<Value> {
    let raw_base = payload
        .get("base_url")
        .and_then(Value::as_str)
        .unwrap_or("");
    let base_url = raw_base.trim_end_matches('/');
    let base_origin = parse_origin(base_url)?;
    let parsed_base = Url::parse(base_url).map_err(|_| export_err("export_origin"))?;
    if !matches!(parsed_base.path(), "" | "/") || parsed_base.query().is_some_and(|q| !q.is_empty())
    {
        return Err(export_err("export_origin"));
    }

    let empty = Vec::new();
    let extra_origins = payload
        .get("output_origins")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    if extra_origins.len() > 8 {
        return Err(export_err("export_origin"));
    }

    let mut allowed: Vec<(String, String, u16)> = vec![base_origin.clone()];
    let mut seen: HashSet<(String, String, u16)> = HashSet::new();
    seen.insert(base_origin.clone());

    for item in extra_origins {
        let s = item.as_str().ok_or_else(|| export_err("export_origin"))?;
        let origin = parse_origin(s)?;
        if seen.insert(origin.clone()) {
            allowed.push(origin);
        }
    }

    Ok(json!({
        "base_url": base_url,
        "origin": origin_to_value(&base_origin),
        "output_origins": allowed.iter().map(origin_to_value).collect::<Vec<Value>>()
    }))
}

fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while let Some(ch) = input[i..].chars().next() {
        if bytes[i] == b'&' {
            if let Some(semi_rel) = input[i + 1..].find(';') {
                let entity = &input[i + 1..i + 1 + semi_rel];
                let decoded = match entity {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                        u32::from_str_radix(&entity[2..], 16)
                            .ok()
                            .and_then(char::from_u32)
                    }
                    _ if entity.starts_with('#') => {
                        entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                    }
                    _ => None,
                };
                if let Some(ch) = decoded {
                    out.push(ch);
                    i += semi_rel + 2;
                    continue;
                }
            }
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn extract_meta_csrf(html: &str) -> String {
    let mut token = String::new();
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        if html[i..].starts_with("<!--") {
            if let Some(end) = html[i + 4..].find("-->") {
                i += 4 + end + 3;
                continue;
            } else {
                break;
            }
        }
        let tag_start = i + 1;
        let mut j = tag_start;
        while j < len && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'-') {
            j += 1;
        }
        let tag_name = &html[tag_start..j];
        if !tag_name.eq_ignore_ascii_case("meta")
            || (j < len && !bytes[j].is_ascii_whitespace() && bytes[j] != b'/' && bytes[j] != b'>')
        {
            i = j.max(i + 1);
            continue;
        }

        // Parse attributes inside <meta ...>
        let mut name_attr: Option<String> = None;
        let mut content_attr: Option<String> = None;
        while j < len {
            while j < len && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j >= len || bytes[j] == b'>' {
                if j < len {
                    j += 1;
                }
                break;
            }
            if bytes[j] == b'/' {
                j += 1;
                continue;
            }
            let attr_start = j;
            while j < len
                && !bytes[j].is_ascii_whitespace()
                && !matches!(bytes[j], b'=' | b'>' | b'/')
            {
                j += 1;
            }
            let attr_name = &html[attr_start..j];
            while j < len && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let attr_val = if j < len && bytes[j] == b'=' {
                j += 1;
                while j < len && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < len && (bytes[j] == b'"' || bytes[j] == b'\'') {
                    let quote = bytes[j];
                    j += 1;
                    let val_start = j;
                    while j < len && bytes[j] != quote {
                        j += 1;
                    }
                    let val = &html[val_start..j];
                    if j < len {
                        j += 1;
                    }
                    decode_html_entities(val)
                } else {
                    let val_start = j;
                    while j < len && !bytes[j].is_ascii_whitespace() && bytes[j] != b'>' {
                        j += 1;
                    }
                    decode_html_entities(&html[val_start..j])
                }
            } else {
                String::new()
            };

            if attr_name.eq_ignore_ascii_case("name") {
                name_attr = Some(attr_val);
            } else if attr_name.eq_ignore_ascii_case("content") {
                content_attr = Some(attr_val);
            }
        }
        if name_attr.as_deref() == Some("ol-csrfToken") {
            token = content_attr.unwrap_or_default();
        }
        i = j;
    }
    token
}

pub fn transport_extract_csrf_token(payload: &Value) -> RpcResult<Value> {
    let html = payload.get("html").and_then(Value::as_str).unwrap_or("");
    let token = extract_meta_csrf(html);
    let len = token.chars().count();
    if len == 0 || len > 1024 {
        return Err(export_err("overleaf_authentication"));
    }
    Ok(Value::String(token))
}

struct OutputUrlCtx<'a> {
    join_base: &'a str,
    base_origin: &'a (String, String, u16),
    output_origins: &'a [(String, String, u16)],
    project_id: &'a str,
    clsi_server_id: Option<&'a str>,
}

fn resolve_output_url_inner(
    ctx: &OutputUrlCtx<'_>,
    raw: &str,
    build_id: &str,
    name: &str,
) -> RpcResult<(String, bool)> {
    if raw.chars().count() > 4096 {
        return Err(export_err("export_output_identity"));
    }
    let base = Url::parse(ctx.join_base).map_err(|_| export_err("export_output_identity"))?;
    let mut joined = base
        .join(raw)
        .map_err(|_| export_err("export_output_identity"))?;
    let origin = parse_origin(joined.as_str())?;
    if !ctx.output_origins.contains(&origin) {
        return Err(export_err("export_output_identity"));
    }

    let path_pattern = format!(
        r"^/project/{}(?:/user/[0-9a-f]{{24}})?/build/{}/output/{}$",
        regex::escape(ctx.project_id),
        regex::escape(build_id),
        regex::escape(name)
    );
    let path_re = Regex::new(&path_pattern).map_err(|_| export_err("export_output_identity"))?;
    if !path_re.is_match(joined.path()) {
        return Err(export_err("export_output_identity"));
    }

    // Rewrite query matching urllib.parse.parse_qsl (drops blank values) + clsiserverid.
    let mut pairs: Vec<(String, String)> = Vec::new();
    if let Some(q) = joined.query() {
        for (k, v) in form_urlencoded::parse(q.as_bytes()) {
            if !v.is_empty() && k != "clsiserverid" {
                pairs.push((k.into_owned(), v.into_owned()));
            }
        }
    }
    if let Some(clsi) = ctx.clsi_server_id {
        if !clsi.is_empty() {
            pairs.push(("clsiserverid".to_string(), clsi.to_string()));
        }
    }

    if pairs.is_empty() {
        joined.set_query(None);
    } else {
        let mut ser = form_urlencoded::Serializer::new(String::new());
        for (k, v) in &pairs {
            ser.append_pair(k, v);
        }
        let encoded = ser.finish();
        joined.set_query(Some(&encoded));
    }
    joined.set_fragment(None);
    let same_origin = &origin == ctx.base_origin;
    Ok((joined.into(), same_origin))
}

pub fn transport_output_url(payload: &Value) -> RpcResult<Value> {
    let raw = payload
        .get("raw")
        .and_then(Value::as_str)
        .ok_or_else(|| export_err("export_output_identity"))?;
    let base_url = payload
        .get("base_url")
        .and_then(Value::as_str)
        .unwrap_or("");
    let join_base = payload
        .get("join_base")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("{base_url}/"));
    let base_origin = payload
        .get("origin")
        .and_then(origin_from_value)
        .ok_or_else(|| export_err("export_origin"))?;
    let output_origins: Vec<(String, String, u16)> = payload
        .get("output_origins")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(origin_from_value).collect())
        .unwrap_or_default();
    let project_id = payload
        .get("project_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let build_id = payload
        .get("build_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    let clsi = payload.get("clsi_server_id").and_then(Value::as_str);

    let ctx = OutputUrlCtx {
        join_base: &join_base,
        base_origin: &base_origin,
        output_origins: &output_origins,
        project_id,
        clsi_server_id: clsi,
    };
    let (url, same_origin) = resolve_output_url_inner(&ctx, raw, build_id, name)?;
    Ok(json!({ "url": url, "same_origin": same_origin }))
}

pub fn transport_parse_compile_response(payload: &Value) -> RpcResult<Value> {
    let raw_json = payload
        .get("raw_json")
        .and_then(Value::as_str)
        .unwrap_or("");
    let base_url = payload
        .get("base_url")
        .and_then(Value::as_str)
        .unwrap_or("");
    let base_origin = payload
        .get("origin")
        .and_then(origin_from_value)
        .ok_or_else(|| export_err("export_origin"))?;
    let output_origins: Vec<(String, String, u16)> = payload
        .get("output_origins")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(origin_from_value).collect())
        .unwrap_or_default();
    let project_id = payload
        .get("project_id")
        .and_then(Value::as_str)
        .unwrap_or("");

    let info: Value =
        serde_json::from_str(raw_json).map_err(|_| export_err("overleaf_compile_result"))?;
    let Some(info_obj) = info.as_object() else {
        return Err(export_err("overleaf_compile_result"));
    };
    let raw_status = info_obj.get("status").and_then(Value::as_str).unwrap_or("");
    if raw_status != "success" && raw_status != "failure" {
        return Err(export_err("overleaf_compile_result"));
    }
    let max_files = paper_limit("mcp_export_output_files") as usize;
    let Some(rows) = info_obj.get("outputFiles").and_then(Value::as_array) else {
        return Err(export_err("overleaf_compile_outputs"));
    };
    if rows.is_empty() || rows.len() > max_files {
        return Err(export_err("overleaf_compile_outputs"));
    }
    let clsi: Option<&str> = match info_obj.get("clsiServerId") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if id_token_re().is_match(s) => Some(s.as_str()),
        Some(_) => return Err(export_err("overleaf_compile_result")),
    };

    let join_base = format!("{base_url}/");
    let ctx = OutputUrlCtx {
        join_base: &join_base,
        base_origin: &base_origin,
        output_origins: &output_origins,
        project_id,
        clsi_server_id: clsi,
    };
    let mut selected: Vec<(String, String, String, bool)> = Vec::new();
    let mut seen_names: HashSet<String> = HashSet::new();
    let mut build_id: Option<String> = None;

    for row in rows {
        let Some(row_obj) = row.as_object() else {
            return Err(export_err("overleaf_compile_outputs"));
        };
        let Some(name) = row_obj.get("path").and_then(Value::as_str) else {
            continue;
        };
        let Some(artifact_name) = artifact_name_for_output(name) else {
            continue;
        };
        let Some(current_build) = row_obj
            .get("build")
            .and_then(Value::as_str)
            .filter(|b| id_token_re().is_match(b))
        else {
            return Err(export_err("export_output_identity"));
        };
        if seen_names.contains(name) || build_id.as_deref().is_some_and(|b| b != current_build) {
            return Err(export_err("export_output_identity"));
        }
        let b_id = current_build.to_string();
        build_id = Some(b_id.clone());
        let raw_url = row_obj
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| export_err("export_output_identity"))?;
        let (resolved_url, same_origin) = resolve_output_url_inner(&ctx, raw_url, &b_id, name)?;
        seen_names.insert(name.to_string());
        selected.push((
            name.to_string(),
            artifact_name.to_string(),
            resolved_url,
            same_origin,
        ));
    }

    let status = if raw_status == "success" {
        "success"
    } else {
        "failed"
    };
    let Some(final_build_id) = build_id else {
        return Err(export_err("overleaf_compile_outputs"));
    };
    if status == "success" && !seen_names.contains("output.pdf") {
        return Err(export_err("overleaf_compile_outputs"));
    }
    if status != "success" {
        selected.retain(|(remote, _, _, _)| remote != "output.pdf");
    }
    if selected.is_empty() {
        return Err(export_err("overleaf_compile_outputs"));
    }

    let downloads: Vec<Value> = selected
        .into_iter()
        .map(|(remote_name, artifact_name, url, same_origin)| {
            json!({
                "remote_name": remote_name,
                "artifact_name": artifact_name,
                "url": url,
                "same_origin": same_origin
            })
        })
        .collect();

    Ok(json!({
        "build_id": final_build_id,
        "status": status,
        "clsi_server_id": clsi,
        "downloads": downloads
    }))
}

pub fn transport_check_same_origin(payload: &Value) -> RpcResult<Value> {
    let url = payload.get("url").and_then(Value::as_str).unwrap_or("");
    let base_origin = payload
        .get("origin")
        .and_then(origin_from_value)
        .ok_or_else(|| export_err("export_origin"))?;
    let target = parse_origin(url)?;
    Ok(Value::Bool(target == base_origin))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_csrf_from_meta_variants_and_rejects_missing_or_oversized() {
        let html = r#"<html><head><meta name="ol-csrfToken" content="abc&amp;123"></head></html>"#;
        assert_eq!(
            transport_extract_csrf_token(&json!({"html": html})).unwrap(),
            "abc&123"
        );

        // Skips commented-out fake meta, handles uppercase tags, single quotes, unquoted attrs, and hex/dec entities.
        let complex = concat!(
            "<!-- <meta name=\"ol-csrfToken\" content=\"commented\"> -->",
            "<META CONTENT='tok&#x2D;&#65;&quot;z&apos;' NAME=ol-csrfToken />"
        );
        assert_eq!(
            transport_extract_csrf_token(&json!({"html": complex})).unwrap(),
            "tok-A\"z'"
        );

        // Missing or oversized (>1024 chars) token rejected with overleaf_authentication.
        let missing = transport_extract_csrf_token(&json!({"html": "<html></html>"})).unwrap_err();
        assert_eq!(missing.error_type, "ExportError");
        assert_eq!(missing.message, "overleaf_authentication");

        let huge_html = format!(
            "<meta name=\"ol-csrfToken\" content=\"{}\">",
            "x".repeat(1025)
        );
        let huge = transport_extract_csrf_token(&json!({"html": huge_html})).unwrap_err();
        assert_eq!(huge.error_type, "ExportError");
        assert_eq!(huge.message, "overleaf_authentication");
    }

    #[test]
    fn validates_origins_and_refuses_cross_origin_or_tampered_download_urls() {
        let origins = transport_validate_origins(&json!({
            "base_url": "https://Overleaf.Test/",
            "output_origins": ["https://cdn.test:443", "https://overleaf.test"]
        }))
        .unwrap();
        assert_eq!(origins["base_url"], "https://Overleaf.Test");
        assert_eq!(origins["origin"], json!(["https", "overleaf.test", 443]));
        // Deduplicates base_origin from output_origins.
        assert_eq!(
            origins["output_origins"],
            json!([["https", "overleaf.test", 443], ["https", "cdn.test", 443]])
        );

        // Rejects non-http scheme, credentials, path/query on base_url, and >8 extra origins.
        for bad in [
            json!({"base_url": "ftp://overleaf.test"}),
            json!({"base_url": "https://user:pass@overleaf.test"}),
            json!({"base_url": "https://overleaf.test/sub"}),
            json!({"base_url": "https://overleaf.test?a=1"}),
            json!({"base_url": "https://overleaf.test", "output_origins": (0..9).map(|i| format!("https://c{i}.test")).collect::<Vec<_>>()}),
        ] {
            let err = transport_validate_origins(&bad).unwrap_err();
            assert_eq!(err.error_type, "ExportError", "case {bad}");
            assert_eq!(err.message, "export_origin", "case {bad}");
        }

        let proj = "a".repeat(24);
        // Untrusted cross-origin download URL refused.
        let cross_origin = transport_output_url(&json!({
            "raw": format!("https://evil.test/project/{proj}/build/b1/output/output.pdf"),
            "base_url": origins["base_url"],
            "origin": origins["origin"],
            "output_origins": origins["output_origins"],
            "project_id": proj,
            "build_id": "b1",
            "name": "output.pdf",
        }))
        .unwrap_err();
        assert_eq!(cross_origin.message, "export_output_identity");

        // Wrong project/build path refused.
        let wrong_path = transport_output_url(&json!({
            "raw": format!("/project/{}/build/b1/output/output.pdf", "b".repeat(24)),
            "base_url": origins["base_url"],
            "origin": origins["origin"],
            "output_origins": origins["output_origins"],
            "project_id": proj,
            "build_id": "b1",
            "name": "output.pdf",
        }))
        .unwrap_err();
        assert_eq!(wrong_path.message, "export_output_identity");

        // Same-origin check distinguishes scheme, host, and port.
        assert_eq!(
            transport_check_same_origin(&json!({
                "url": "https://overleaf.test/project/x",
                "origin": origins["origin"]
            }))
            .unwrap(),
            json!(true)
        );
        assert_eq!(
            transport_check_same_origin(&json!({
                "url": "https://cdn.test/project/x",
                "origin": origins["origin"]
            }))
            .unwrap(),
            json!(false)
        );
    }

    #[test]
    fn validates_compile_response_edge_cases_and_drops_pdf_on_failure() {
        let origins = transport_validate_origins(&json!({
            "base_url": "https://overleaf.test/",
            "output_origins": ["https://cdn.test"]
        }))
        .unwrap();
        let proj = "a".repeat(24);
        let raw = json!({
            "status": "failure",
            "clsiServerId": "clsi-1",
            "outputFiles": [
                {"path": "output.pdf", "build": "b1", "url": format!("/project/{proj}/build/b1/output/output.pdf")},
                {"path": "output.log", "build": "b1", "url": format!("https://cdn.test/project/{proj}/build/b1/output/output.log?clsiserverid=old&keep=1&blank=")}
            ]
        })
        .to_string();
        let parsed = transport_parse_compile_response(&json!({
            "raw_json": raw,
            "base_url": origins["base_url"],
            "origin": origins["origin"],
            "output_origins": origins["output_origins"],
            "project_id": proj
        }))
        .unwrap();
        assert_eq!(parsed["status"], "failed");
        let dls = parsed["downloads"].as_array().unwrap();
        assert_eq!(dls.len(), 1);
        assert_eq!(dls[0]["artifact_name"], "build.log");
        assert_eq!(dls[0]["same_origin"], false);
        assert!(dls[0]["url"]
            .as_str()
            .unwrap()
            .ends_with("?keep=1&clsiserverid=clsi-1"));

        // Edge cases: invalid JSON, bad status, missing PDF on success, mismatched build IDs, duplicate paths, invalid clsiServerId.
        let bad_cases = [
            ("{not-json", "overleaf_compile_result"),
            (r#"{"status":"running","outputFiles":[]}"#, "overleaf_compile_result"),
            (r#"{"status":"success","outputFiles":[]}"#, "overleaf_compile_outputs"),
            (
                &json!({
                    "status": "success",
                    "clsiServerId": "bad/clsi",
                    "outputFiles": [{"path": "output.pdf", "build": "b1", "url": format!("/project/{proj}/build/b1/output/output.pdf")}]
                }).to_string(),
                "overleaf_compile_result",
            ),
            (
                &json!({
                    "status": "success",
                    "outputFiles": [{"path": "output.log", "build": "b1", "url": format!("/project/{proj}/build/b1/output/output.log")}]
                }).to_string(),
                "overleaf_compile_outputs",
            ),
            (
                &json!({
                    "status": "success",
                    "outputFiles": [
                        {"path": "output.pdf", "build": "b1", "url": format!("/project/{proj}/build/b1/output/output.pdf")},
                        {"path": "output.log", "build": "b2", "url": format!("/project/{proj}/build/b2/output/output.log")}
                    ]
                }).to_string(),
                "export_output_identity",
            ),
            (
                &json!({
                    "status": "failure",
                    "outputFiles": [
                        {"path": "output.pdf", "build": "b1", "url": format!("/project/{proj}/build/b1/output/output.pdf")}
                    ]
                }).to_string(),
                "overleaf_compile_outputs",
            ),
        ];
        for (raw_json, expected_err) in bad_cases {
            let err = transport_parse_compile_response(&json!({
                "raw_json": raw_json,
                "base_url": origins["base_url"],
                "origin": origins["origin"],
                "output_origins": origins["output_origins"],
                "project_id": proj
            }))
            .unwrap_err();
            assert_eq!(err.error_type, "ExportError");
            assert_eq!(err.message, expected_err, "case {raw_json}");
        }
    }

    #[test]
    fn origin_from_value_rejects_u16_wrapping_ports() {
        assert_eq!(
            origin_from_value(&json!(["https", "overleaf.com", 443])),
            Some(("https".into(), "overleaf.com".into(), 443))
        );
        // 65536 + 443 = 65979 must NOT wrap to 443!
        assert_eq!(
            origin_from_value(&json!(["https", "overleaf.com", 65_979])),
            None
        );
        assert_eq!(
            origin_from_value(&json!(["https", "overleaf.com", 65_536])),
            None
        );
        assert_eq!(
            origin_from_value(&json!(["https", "overleaf.com", -1])),
            None
        );
    }
}
