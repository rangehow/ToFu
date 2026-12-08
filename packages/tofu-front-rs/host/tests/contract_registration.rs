//! Cross-checks every published HTTP operation against the authz matcher that
//! actually gates production requests. The registration audit calls the route
//! dispatcher directly, so a contract path that `authz::operation_for` cannot
//! resolve would still pass there and become a production 404.

use serde_json::Value;
use std::path::PathBuf;
use tofu_front_host::authz::{operation_for, path_has_any_operation};

fn repository() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn fill_path_params(template: &str) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('>') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let param = &rest[start + 1..start + end];
        if param.starts_with("int:") {
            if param.contains("year") {
                out.push_str("2026");
            } else if param.contains("month") {
                out.push_str("12");
            } else if param.contains("day") {
                out.push('8');
            } else {
                out.push('1');
            }
        } else if param.starts_with("path:") {
            out.push_str("nested/resource");
        } else if param.contains("date") {
            out.push_str("2026-12-08");
        } else if param.contains("domain") {
            out.push_str("example.com");
        } else if param.contains("filename") || param.contains("name") {
            out.push_str("sample.pdf");
        } else {
            out.push_str("test-id-1");
        }
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    out
}

#[test]
fn every_published_http_operation_resolves_through_the_authz_matcher() {
    let text = std::fs::read_to_string(repository().join("contracts/api_endpoint_index_v1.json"))
        .expect("endpoint index");
    let index: Value = serde_json::from_str(&text).expect("index json");
    let endpoints = index["endpoints"].as_array().expect("endpoints");
    let mut failures = Vec::new();
    for endpoint in endpoints {
        if endpoint["transport"].as_str() != Some("http") {
            continue;
        }
        let method = endpoint["method"].as_str().expect("method");
        let template = endpoint["path"].as_str().expect("path");
        let concrete = fill_path_params(template);
        // Static, docs and OpenAPI discovery routes are served before the
        // default-deny auth boundary; `authz` intentionally owns only the
        // product API surface.
        let pre_auth = matches!(concrete.as_str(), "/" | "/favicon.ico")
            || concrete.starts_with("/api/openapi")
            || matches!(concrete.as_str(), "/api/docs" | "/api/redoc");
        if pre_auth {
            continue;
        }
        if operation_for(method, &concrete).is_none() {
            failures.push(format!("{method} {template} -> {concrete} (no operation)"));
            continue;
        }
        if !path_has_any_operation(&concrete) {
            failures.push(format!("{method} {template} -> {concrete} (no path owner)"));
        }
        if method == "GET" && operation_for("HEAD", &concrete).is_none() {
            failures.push(format!("HEAD {template} -> {concrete} (no GET fallback)"));
        }
    }
    assert!(
        failures.is_empty(),
        "published operations must resolve through the production authz matcher:\n{}",
        failures.join("\n")
    );
}
