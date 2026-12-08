//! Route-scope decisions from the generated `api_v1` operation table.
//!
//! The host must not maintain a second scope table. `OPERATIONS` is generated
//! from `contracts/api_v1.yaml`; this module only matches a request to one
//! operation and evaluates its `public` / `required_scopes` metadata against
//! the resolved [`AuthContext`](crate::auth::AuthContext).

use crate::auth::AuthContext;
use tofu_contracts::generated_api_v1::{Operation, Transport, OPERATIONS};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AuthDecision {
    Allow,
    Unauthorized,
    Forbidden { missing_scope: String },
    NotFound,
}

/// Decide one HTTP request. Unpublished/static routes are not in this table;
/// callers handle them before the auth boundary.
pub fn decide(method: &str, path: &str, context: Option<&AuthContext>) -> AuthDecision {
    let Some(operation) = operation_for(method, path) else {
        return AuthDecision::NotFound;
    };
    if operation.public == Some(true) {
        return AuthDecision::Allow;
    }
    let Some(context) = context else {
        return AuthDecision::Unauthorized;
    };
    let required = operation.required_scopes.unwrap_or(&[]);
    for scope in required {
        if !context.has_scope(scope) {
            return AuthDecision::Forbidden {
                missing_scope: (*scope).to_string(),
            };
        }
    }
    AuthDecision::Allow
}

/// Find the published operation for one method/path. Exact OpenAPI paths win;
/// dynamic Flask rules are matched second. `HEAD` falls back to `GET`,
/// matching Flask/Quart's automatic HEAD registration.
pub fn operation_for(method: &str, path: &str) -> Option<&'static Operation> {
    let method = method.to_ascii_uppercase();
    find_operation(&method, path).or_else(|| {
        if method == "HEAD" {
            find_operation("GET", path)
        } else {
            None
        }
    })
}

fn find_operation(method: &str, path: &str) -> Option<&'static Operation> {
    OPERATIONS
        .iter()
        .filter(|operation| operation.path.is_some())
        .filter(|operation| operation.transport == Transport::Http)
        .filter(|operation| operation.method.eq_ignore_ascii_case(method))
        .find(|operation| operation.path == Some(path))
        .or_else(|| {
            OPERATIONS.iter().find(|operation| {
                operation.path.is_some()
                    && operation.transport == Transport::Http
                    && operation.method.eq_ignore_ascii_case(method)
                    && rule_matches(operation.rule, path)
            })
        })
}

/// Whether `path` matches any published HTTP operation regardless of method
/// (used to distinguish `405 Method Not Allowed` from `404 Not Found`).
pub fn path_has_any_operation(path: &str) -> bool {
    OPERATIONS.iter().any(|operation| {
        operation.path.is_some()
            && operation.transport == Transport::Http
            && (operation.path == Some(path) || rule_matches(operation.rule, path))
    })
}

/// Match a single segment that may combine literal prefix/suffix with a
/// Flask placeholder (e.g. `<int:n>.png`, `<id>`, `prefix-<slug>-suffix`).
fn segment_matches_placeholder(rule_segment: &str, path_segment: &str) -> bool {
    let Some(open) = rule_segment.find('<') else {
        return rule_segment == path_segment;
    };
    let Some(close_rel) = rule_segment[open + 1..].find('>') else {
        return rule_segment == path_segment;
    };
    let close = open + 1 + close_rel;
    let prefix = &rule_segment[..open];
    let converter = &rule_segment[open + 1..close];
    let suffix = &rule_segment[close + 1..];
    let Some(after_prefix) = path_segment.strip_prefix(prefix) else {
        return false;
    };
    let Some(inner) = after_prefix.strip_suffix(suffix) else {
        return false;
    };
    if inner.is_empty() {
        return false;
    }
    if converter.starts_with("int:") {
        return inner.bytes().all(|b| b.is_ascii_digit());
    }
    true
}

/// Match a Flask rule (`/a/<int:id>`, `/a/<path:rest>`, `/a/<int:n>.png`) against a request path.
pub fn rule_matches(rule: &str, path: &str) -> bool {
    let rule_segments: Vec<&str> = rule.trim_matches('/').split('/').collect();
    let path_segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    let mut index = 0;
    while index < rule_segments.len() {
        let rule_segment = rule_segments[index];
        if rule_segment.starts_with('<') && rule_segment.ends_with('>') {
            let converter = &rule_segment[1..rule_segment.len() - 1];
            if converter.starts_with("path:") {
                return index < path_segments.len()
                    && path_segments[index..]
                        .iter()
                        .all(|segment| !segment.is_empty());
            }
            if index >= path_segments.len() || path_segments[index].is_empty() {
                return false;
            }
            index += 1;
            continue;
        }
        if index >= path_segments.len()
            || !segment_matches_placeholder(rule_segment, path_segments[index])
        {
            return false;
        }
        index += 1;
    }
    index == path_segments.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{local_admin_context, AuthContext};

    fn context(scopes: &[&str]) -> AuthContext {
        AuthContext {
            key_id: "key".to_string(),
            name: "key".to_string(),
            scopes: scopes.iter().map(|scope| (*scope).to_string()).collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(7),
            account_user_id: String::new(),
            tenant_id: None,
        }
        .validate()
        .unwrap()
    }

    #[test]
    fn unknown_and_unpublished_paths_are_not_proxied_by_decision() {
        assert_eq!(
            decide("GET", "/api/v4/no-such-route", None),
            AuthDecision::NotFound
        );
        assert_eq!(
            decide("GET", "/static/app.js", None),
            AuthDecision::NotFound
        );
    }

    #[test]
    fn public_route_allows_without_a_credential() {
        assert_eq!(decide("GET", "/api/health", None), AuthDecision::Allow);
    }

    #[test]
    fn health_meta_and_pairing_are_public_from_the_generated_table() {
        for (method, path) in [
            ("GET", "/api/health"),
            ("GET", "/health/live"),
            ("GET", "/health/ready"),
            ("GET", "/health/startup"),
            ("GET", "/api/v4/meta"),
            ("GET", "/api/v4/openapi.json"),
            ("POST", "/api/desktop/pair"),
        ] {
            assert_eq!(decide(method, path, None), AuthDecision::Allow, "{path}");
        }
    }

    #[test]
    fn v1_and_metrics_are_not_public() {
        assert_eq!(
            decide("POST", "/v1/chat/completions", None),
            AuthDecision::Unauthorized
        );
        assert_eq!(decide("GET", "/metrics", None), AuthDecision::Unauthorized);
        assert_eq!(
            decide("GET", "/metrics", Some(&context(&["chat"]))),
            AuthDecision::Forbidden {
                missing_scope: "admin".to_string()
            }
        );
    }

    #[test]
    fn usage_route_requires_authentication_then_the_usage_scope() {
        assert_eq!(
            decide("GET", "/api/v4/usage", None),
            AuthDecision::Unauthorized
        );
        assert_eq!(
            decide("GET", "/api/v4/usage", Some(&context(&["chat"]))),
            AuthDecision::Forbidden {
                missing_scope: "usage".to_string()
            }
        );
        assert_eq!(
            decide("GET", "/api/v4/usage", Some(&context(&["usage"]))),
            AuthDecision::Allow
        );
        assert_eq!(
            decide("GET", "/api/v4/usage", Some(&context(&["admin"]))),
            AuthDecision::Allow
        );
        assert_eq!(
            decide("GET", "/api/v4/usage", Some(&local_admin_context())),
            AuthDecision::Allow
        );
    }

    #[test]
    fn subscription_directory_requires_admin_from_the_generated_table() {
        assert_eq!(
            decide(
                "GET",
                "/api/v4/oauth/subscriptions",
                Some(&context(&["usage"]))
            ),
            AuthDecision::Forbidden {
                missing_scope: "admin".to_string()
            }
        );
        assert_eq!(
            decide(
                "GET",
                "/api/v4/oauth/subscriptions",
                Some(&context(&["admin"]))
            ),
            AuthDecision::Allow
        );
    }

    #[test]
    fn flask_converters_match_without_hand_written_routes() {
        assert!(rule_matches(
            "/api/v4/conversations/<conversationId>/turns/<turnId>",
            "/api/v4/conversations/abc/turns/def"
        ));
        assert!(rule_matches("/files/<path:rest>", "/files/a/b/c"));
        assert!(rule_matches("/files/<path:rest>", "/files/single.bin"));
        assert!(!rule_matches("/files/<path:rest>", "/files"));
        assert!(rule_matches(
            "/api/v4/desktop/download/<path:filename>",
            "/api/v4/desktop/download/tofu-desktop-linux.AppImage"
        ));
        assert!(!rule_matches("/a/<int:id>", "/a/1/b"));
        assert!(!rule_matches("/a/<int:id>", "/a/"));
        assert!(rule_matches(
            "/api/v4/slides/<task_id>/pages/<int:n>.png",
            "/api/v4/slides/sld_1/pages/1.png"
        ));
        assert!(!rule_matches(
            "/api/v4/slides/<task_id>/pages/<int:n>.png",
            "/api/v4/slides/sld_1/pages/abc.png"
        ));
    }

    #[test]
    fn capability_scopes_are_not_mistaken_for_route_scopes() {
        // These vocabulary entries are enforced below the HTTP route layer or
        // reserved for capability grants; none is a generated CORE-method
        // required_scopes entry. Keep that split explicit so a future generator
        // change cannot silently turn a capability into a route gate.
        for scope in [
            "files",
            "agents:mcp",
            "agents:trading",
            "conversation.execute",
            "skills:read",
            "skills:install",
        ] {
            assert!(
                !OPERATIONS.iter().any(|operation| operation
                    .required_scopes
                    .is_some_and(|required| required.contains(&scope))),
                "{scope} unexpectedly became a route scope"
            );
        }
    }

    #[test]
    fn explicit_bridge_scope_is_reserved_for_paired_resource_operations() {
        let mut scoped_routes = OPERATIONS
            .iter()
            .filter(|operation| {
                operation
                    .required_scopes
                    .is_some_and(|scopes| scopes.contains(&"agents:bridge"))
            })
            .map(|operation| (operation.method, operation.rule, operation.bridge))
            .collect::<Vec<_>>();
        scoped_routes.sort_unstable();
        assert_eq!(
            scoped_routes,
            [
                ("GET", "/api/browser/ws", true),
                ("GET", "/api/desktop/workspace-stream/<transfer_id>", true),
                ("POST", "/api/desktop/public-page", true),
                ("POST", "/api/desktop/tcp-forward", true),
                ("PUT", "/api/desktop/workspace-stream/<transfer_id>", true),
            ]
        );
    }

    #[test]
    fn resource_listing_requires_capabilities_scope() {
        let path = "/api/v4/resources";
        assert_eq!(
            decide("GET", path, Some(&context(&["usage"]))),
            AuthDecision::Forbidden {
                missing_scope: "capabilities".to_owned(),
            }
        );
        assert_eq!(
            decide("GET", path, Some(&context(&["capabilities"]))),
            AuthDecision::Allow
        );
    }

    #[test]
    fn scopes_are_all_required() {
        let decision = decide("GET", "/api/v4/usage", Some(&context(&["chat", "tasks"])));
        assert_eq!(
            decision,
            AuthDecision::Forbidden {
                missing_scope: "usage".to_string()
            }
        );
    }
}
