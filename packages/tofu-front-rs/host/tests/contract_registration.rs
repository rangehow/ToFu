//! Cross-checks every published HTTP operation against the authz matcher that
//! actually gates production requests. The registration audit calls the route
//! dispatcher directly, so a contract path that `authz::operation_for` cannot
//! resolve would still pass there and become a production 404.

use bytes::Bytes;
use http::{HeaderMap, Method};
use regex::Regex;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tofu_front_host::authz::{operation_for, path_has_any_operation};
use tofu_front_host::routes::{
    registration_guard, ApiStoragePort, NativeRoutes, RouteStorageError,
};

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

#[tokio::test]
async fn registration_guard_refuses_unpublished_native_paths() {
    struct PermissiveStore;

    impl ApiStoragePort for PermissiveStore {
        fn query(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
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

    let routes = NativeRoutes::with_store(Arc::new(PermissiveStore));
    let _guard = registration_guard();
    let headers = HeaderMap::new();
    let unpublished = routes
        .handle(
            &Method::GET,
            "/api/v4/keys/k_1/extra",
            None,
            &headers,
            Bytes::new(),
            None,
            "registration-guard",
        )
        .await;
    assert!(
        unpublished.is_none(),
        "an unpublished native path must not dispatch under the registration guard"
    );
    let published = routes
        .handle(
            &Method::GET,
            "/api/v4/folders",
            None,
            &headers,
            Bytes::new(),
            None,
            "registration-guard",
        )
        .await;
    assert!(
        published.is_some(),
        "a published route must still dispatch under the registration guard"
    );
}

/// Compile one endpoint-index rule into a matcher. `<int:...>`, `<uuid:...>` and
/// plain captures match one segment; `<path:...>` matches the remainder.
fn rule_regex(rule: &str) -> Regex {
    let mut pattern = String::from("^");
    let mut rest = rule;
    while let Some(start) = rest.find('<') {
        pattern.push_str(&regex::escape(&rest[..start]));
        let Some(end) = rest[start..].find('>') else {
            pattern.push_str(&regex::escape(&rest[start..]));
            return Regex::new(&pattern).expect("rule regex");
        };
        let converter = &rest[start + 1..start + end];
        pattern.push_str(if converter.starts_with("path:") {
            ".+"
        } else {
            "[^/]+"
        });
        rest = &rest[start + end + 1..];
    }
    pattern.push_str(&regex::escape(rest));
    pattern.push('$');
    Regex::new(&pattern).expect("rule regex")
}

/// Replace source placeholders with concrete segments so a route literal and a
/// contract rule can be compared with the same matcher.
fn concretize(path: &str) -> String {
    let mut out = String::new();
    let mut rest = path;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('>') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let placeholder = &rest[start + 1..start + end];
        out.push_str(if placeholder.starts_with("path:") {
            "nested/resource"
        } else {
            "x"
        });
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    for part in out.clone().match_indices('{').rev() {
        let start = part.0;
        if let Some(end) = out[start..].find('}') {
            out.replace_range(start..start + end + 1, "x");
        }
    }
    out
}

fn route_source_files(directory: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            route_source_files(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn every_full_route_literal_is_published() {
    // Reverse audit: every complete `/api/...` literal in route source must
    // match a rule in the generated index. Prefix constants and
    // runtime-constructed URLs are covered by the forward registration audits;
    // this catches a new concrete handler that was never published.
    let root = repository();
    let text = std::fs::read_to_string(root.join("contracts/api_endpoint_index_v1.json"))
        .expect("endpoint index");
    let index: Value = serde_json::from_str(&text).expect("index json");
    let rules: Vec<Regex> = index["endpoints"]
        .as_array()
        .expect("endpoints")
        .iter()
        .filter_map(|endpoint| endpoint["path"].as_str())
        .map(rule_regex)
        .collect();
    // Literals that are deliberately not routes: wrong-method probes,
    // nonexistent-path probes, and compatibility path aliases used by the
    // auth/liveness boundary.
    let non_routes = [
        "/api/images/../secret.txt",
        "/api/images/sub/gen_42.png",
        "/api/v4",
        "/api/v4/conversations//events",
        "/api/v4/conversations/a/b/events",
        "/api/v4/desktop/poll",
        "/api/v4/keys/k_1/extra",
        "/api/v4/no-such-route",
        "/api/v4/nonexistent-domain/probe",
        "/api/v4/nonexistent/path",
        "/api/v4/nope",
    ];
    let literal = Regex::new(r#""(/api/[^"]*)""#).expect("literal regex");
    let mut files = Vec::new();
    route_source_files(&root.join("packages/tofu-front-rs/host/src"), &mut files);
    let mut failures = Vec::new();
    for file in files {
        let Ok(source) = std::fs::read_to_string(&file) else {
            continue;
        };
        for capture in literal.captures_iter(&source) {
            let raw = &capture[1];
            if raw.contains('\\') {
                continue;
            }
            let path = raw.split('?').next().unwrap_or(raw);
            if path.starts_with("/api/v1") || path.starts_with("/api/v3") {
                continue;
            }
            if path.ends_with('/') || path.contains(char::is_whitespace) {
                continue;
            }
            if non_routes.contains(&path) {
                continue;
            }
            let line_start = source[..capture.get(0).unwrap().start()]
                .rfind('\n')
                .map_or(0, |index| index + 1);
            if source[line_start..capture.get(0).unwrap().start()].contains("//") {
                continue;
            }
            let concrete = concretize(path);
            if !rules.iter().any(|rule| rule.is_match(&concrete)) {
                let relative = file.strip_prefix(&root).unwrap_or(&file);
                failures.push(format!("{}: {raw}", relative.display()));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "native route literals are missing from the generated endpoint index/route_registry.rs:\n{}",
        failures.join("\n")
    );
}
