//! Gzip-negotiated JSON response helper for large conversation sync and turn
//! history payloads (`GET /api/v4/conversations/{id}/sync`,
//! `/turns/history`, `/turns/{turnId}`).

use crate::routes::json_bytes_response;
use crate::static_http::{accepts_gzip, gzip_if_smaller};
use crate::BoxBody;
use bytes::Bytes;
use http::header::{HeaderName, HeaderValue, CONTENT_ENCODING, VARY};
use http::{HeaderMap, Method, Response, StatusCode};

/// Variant of [`json_bytes_response`] that negotiates gzip compression when the
/// caller's request carries `Accept-Encoding: gzip` and adds `Vary: Accept-Encoding`.
pub(crate) fn json_bytes_gzip_response(
    method: &Method,
    headers: &HeaderMap,
    status: StatusCode,
    bytes: Vec<u8>,
    cache_control: Option<&str>,
    extra_headers: &[(HeaderName, HeaderValue)],
) -> Response<BoxBody> {
    let mut extra = Vec::with_capacity(extra_headers.len() + 2);
    extra.extend(extra_headers.iter().cloned());
    if !extra.iter().any(|(name, _)| *name == VARY) {
        extra.push((VARY, HeaderValue::from_static("Accept-Encoding")));
    }
    let body: Bytes = if accepts_gzip(headers) {
        if let Some(gz) = gzip_if_smaller(&bytes) {
            extra.push((CONTENT_ENCODING, HeaderValue::from_static("gzip")));
            gz
        } else {
            Bytes::from(bytes)
        }
    } else {
        Bytes::from(bytes)
    };
    json_bytes_response(method, status, body, cache_control, &extra)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;
    use http::header::ACCEPT_ENCODING;
    use http_body_util::BodyExt;
    use std::io::Read;

    #[tokio::test]
    async fn json_bytes_gzip_response_compresses_only_when_client_accepts_gzip() {
        let payload = serde_json::json!({
            "ok": true,
            "data": "repeated text ".repeat(120),
        })
        .to_string();

        // Without Accept-Encoding -> raw uncompressed bytes with Vary: Accept-Encoding.
        let raw_resp = json_bytes_gzip_response(
            &Method::GET,
            &HeaderMap::new(),
            StatusCode::OK,
            payload.as_bytes().to_vec(),
            Some("private, no-cache"),
            &[],
        );
        assert!(raw_resp.headers().get(CONTENT_ENCODING).is_none());
        assert_eq!(
            raw_resp.headers().get(VARY).and_then(|v| v.to_str().ok()),
            Some("Accept-Encoding")
        );
        let raw_bytes = raw_resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(raw_bytes.as_ref(), payload.as_bytes());

        // With Accept-Encoding: gzip -> valid gzip body that is strictly smaller.
        let mut gzip_headers = HeaderMap::new();
        gzip_headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("br, gzip"));
        let gz_resp = json_bytes_gzip_response(
            &Method::GET,
            &gzip_headers,
            StatusCode::OK,
            payload.as_bytes().to_vec(),
            Some("private, no-cache"),
            &[],
        );
        assert_eq!(
            gz_resp
                .headers()
                .get(CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("gzip")
        );
        assert_eq!(
            gz_resp.headers().get(VARY).and_then(|v| v.to_str().ok()),
            Some("Accept-Encoding")
        );
        let gz_bytes = gz_resp.into_body().collect().await.unwrap().to_bytes();
        assert!(gz_bytes.len() < payload.len());
        let mut decoded = String::new();
        GzDecoder::new(gz_bytes.as_ref())
            .read_to_string(&mut decoded)
            .unwrap();
        assert_eq!(decoded, payload);

        // HEAD with Accept-Encoding: gzip -> empty body, Content-Encoding: gzip.
        let head_resp = json_bytes_gzip_response(
            &Method::HEAD,
            &gzip_headers,
            StatusCode::OK,
            payload.as_bytes().to_vec(),
            Some("private, no-cache"),
            &[],
        );
        assert_eq!(
            head_resp
                .headers()
                .get(CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("gzip")
        );
        let head_bytes = head_resp.into_body().collect().await.unwrap().to_bytes();
        assert!(head_bytes.is_empty());
    }
}
