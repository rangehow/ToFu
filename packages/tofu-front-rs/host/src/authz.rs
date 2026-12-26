//! Route-scope decisions from the generated `api_v1` operation table.
//!
//! The host must not maintain a second scope table. `OPERATIONS` is generated
//! from `contracts/api_v1.yaml`; this module only matches a request to one
//! operation and evaluates its `public` / `required_scopes` metadata against
//! the resolved [`AuthContext`](crate::auth::AuthContext).

use crate::auth::{AuthContext, ADMIN_SCOPE};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use tofu_api_contracts::generated_api_v1::{Operation, Transport, OPERATIONS};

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
    decide_for_operation(operation, context)
}

/// Decide one HTTP request whose operation the caller already resolved, so
/// the gate does not repeat the operation-table lookup per request.
pub fn decide_for_operation(operation: &Operation, context: Option<&AuthContext>) -> AuthDecision {
    if operation.public == Some(true) {
        return AuthDecision::Allow;
    }
    let Some(context) = context else {
        return AuthDecision::Unauthorized;
    };
    let required = match operation.required_scopes {
        Some(scopes) if !scopes.is_empty() => scopes,
        // Fail closed: any non-public operation without explicit non-empty
        // required_scopes demands `admin` rather than admitting empty-scope tokens.
        _ => &[ADMIN_SCOPE],
    };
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
    let index = operation_index();
    if let Some(canonical) = index.canonical_method(method) {
        if let Some(operation) = index.find(canonical, path) {
            return Some(operation);
        }
    }
    if method.eq_ignore_ascii_case("HEAD") {
        let get = index.canonical_method("GET")?;
        index.find(get, path)
    } else {
        None
    }
}

/// Find the registered WebSocket `GET` operation for one exact path so
/// upgrade doors share the same single-authority operation/scope gate.
pub fn websocket_operation_for(path: &str) -> Option<&'static Operation> {
    tofu_api_contracts::generated_api_v1::operation("GET", path)
        .filter(|operation| operation.transport == Transport::Websocket)
}

/// Whether `path` matches any published HTTP operation regardless of method
/// (used to distinguish `405 Method Not Allowed` from `404 Not Found`).
pub fn path_has_any_operation(path: &str) -> bool {
    let index = operation_index();
    if index.exact_paths.contains(path) {
        return true;
    }
    index.any_trie.matches_any(path)
}

/// Canonical HTTP methods published for `path` (used to populate the RFC 9110
/// `Allow` header on `405 Method Not Allowed`).
pub fn allowed_methods_for_path(path: &str) -> Vec<&'static str> {
    let index = operation_index();
    let mut methods: Vec<&'static str> = Vec::new();
    for &method in &["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"] {
        let supported = if method == "HEAD" {
            index
                .canonical_method("HEAD")
                .is_some_and(|m| index.find(m, path).is_some())
                || index
                    .canonical_method("GET")
                    .is_some_and(|m| index.find(m, path).is_some())
        } else {
            index
                .canonical_method(method)
                .is_some_and(|m| index.find(m, path).is_some())
        };
        if supported {
            methods.push(method);
        }
    }
    methods
}

/// Pre-parsed Flask rule segment for O(path_depth) trie dispatch.
#[derive(Clone, Copy, Eq, PartialEq)]
enum DynamicSegment {
    /// `<name>` or `<string:name>` / `<int:name>` / `<uuid:name>` as the full segment.
    /// Note: mirrors `rule_matches` lines 247-261 which accepts any non-empty segment
    /// whenever the entire segment is `<...>` (and not `<path:...>`).
    FullPlaceholder,
    /// `prefix<converter>suffix` with non-empty prefix and/or suffix.
    Affixed {
        prefix: &'static str,
        suffix: &'static str,
        is_int: bool,
    },
}

impl DynamicSegment {
    fn matches(self, path_segment: &str) -> bool {
        match self {
            Self::FullPlaceholder => !path_segment.is_empty(),
            Self::Affixed {
                prefix,
                suffix,
                is_int,
            } => {
                let Some(after_prefix) = path_segment.strip_prefix(prefix) else {
                    return false;
                };
                let Some(inner) = after_prefix.strip_suffix(suffix) else {
                    return false;
                };
                if inner.is_empty() {
                    return false;
                }
                if is_int {
                    inner.bytes().all(|b| b.is_ascii_digit())
                } else {
                    true
                }
            }
        }
    }
}

enum ParsedSegment {
    Literal(&'static str),
    Dynamic(DynamicSegment),
    PathRest,
}

fn parse_rule_segment(rule_segment: &'static str) -> ParsedSegment {
    if rule_segment.starts_with('<') && rule_segment.ends_with('>') && rule_segment.len() >= 2 {
        let converter = &rule_segment[1..rule_segment.len() - 1];
        if converter.starts_with("path:") {
            return ParsedSegment::PathRest;
        }
        return ParsedSegment::Dynamic(DynamicSegment::FullPlaceholder);
    }
    if let Some(open) = rule_segment.find('<') {
        if let Some(close_rel) = rule_segment[open + 1..].find('>') {
            let close = open + 1 + close_rel;
            let prefix = &rule_segment[..open];
            let converter = &rule_segment[open + 1..close];
            let suffix = &rule_segment[close + 1..];
            return ParsedSegment::Dynamic(DynamicSegment::Affixed {
                prefix,
                suffix,
                is_int: converter.starts_with("int:"),
            });
        }
    }
    ParsedSegment::Literal(rule_segment)
}

#[derive(Default)]
struct TrieNode {
    literals: HashMap<&'static str, TrieNode>,
    dynamics: Vec<(DynamicSegment, TrieNode)>,
    path_rest: Option<(usize, &'static Operation)>,
    terminal: Option<(usize, &'static Operation)>,
}

impl TrieNode {
    fn insert(&mut self, rule: &'static str, order: usize, operation: &'static Operation) {
        let mut node = self;
        for segment in rule.trim_matches('/').split('/') {
            match parse_rule_segment(segment) {
                ParsedSegment::PathRest => {
                    if node.path_rest.is_none_or(|(prev, _)| order < prev) {
                        node.path_rest = Some((order, operation));
                    }
                    return;
                }
                ParsedSegment::Literal(lit) => {
                    node = node.literals.entry(lit).or_default();
                }
                ParsedSegment::Dynamic(dyn_seg) => {
                    if let Some(pos) = node.dynamics.iter().position(|(k, _)| *k == dyn_seg) {
                        node = &mut node.dynamics[pos].1;
                    } else {
                        node.dynamics.push((dyn_seg, TrieNode::default()));
                        let last = node.dynamics.len() - 1;
                        node = &mut node.dynamics[last].1;
                    }
                }
            }
        }
        if node.terminal.is_none_or(|(prev, _)| order < prev) {
            node.terminal = Some((order, operation));
        }
    }

    fn find_best(&self, path: &str) -> Option<&'static Operation> {
        // Rank matches by specificity before registration order so literal
        // sub-routes (e.g. `/turns/history`, `/turns/rounds`) always beat
        // dynamic captures (`/turns/<turn_id>`) and `<path:...>` catch-alls.
        let mut best: Option<(bool, u16, usize, &'static Operation)> = None;
        let mut iter = path.trim_matches('/').split('/');
        self.search_iter(&mut iter, 0, &mut best);
        best.map(|(_, _, _, op)| op)
    }

    fn better_match(
        cand: (bool, u16, usize),
        best: Option<(bool, u16, usize, &'static Operation)>,
    ) -> bool {
        match best {
            None => true,
            Some((best_exact, best_lits, best_order, _)) => {
                (cand.0, cand.1, std::cmp::Reverse(cand.2))
                    > (best_exact, best_lits, std::cmp::Reverse(best_order))
            }
        }
    }

    fn search_iter<'a>(
        &self,
        segments: &mut std::str::Split<'a, char>,
        literal_count: u16,
        best: &mut Option<(bool, u16, usize, &'static Operation)>,
    ) {
        let remaining = segments.clone();
        let Some(seg) = segments.next() else {
            if let Some((order, op)) = self.terminal {
                if Self::better_match((true, literal_count, order), *best) {
                    *best = Some((true, literal_count, order, op));
                }
            }
            return;
        };
        if let Some((order, op)) = self.path_rest {
            if Self::better_match((false, literal_count, order), *best)
                && !seg.is_empty()
                && segments.clone().all(|s| !s.is_empty())
            {
                *best = Some((false, literal_count, order, op));
            }
        }
        if let Some(child) = self.literals.get(seg) {
            let mut next_iter = segments.clone();
            child.search_iter(&mut next_iter, literal_count.saturating_add(1), best);
        }
        for (matcher, child) in &self.dynamics {
            if matcher.matches(seg) {
                let mut next_iter = remaining.clone();
                let _ = next_iter.next();
                child.search_iter(&mut next_iter, literal_count, best);
            }
        }
    }

    fn matches_any(&self, path: &str) -> bool {
        let mut iter = path.trim_matches('/').split('/');
        self.matches_any_iter(&mut iter)
    }

    fn matches_any_iter<'a>(&self, segments: &mut std::str::Split<'a, char>) -> bool {
        let Some(seg) = segments.next() else {
            return self.terminal.is_some();
        };
        if self.path_rest.is_some() && !seg.is_empty() && segments.clone().all(|s| !s.is_empty()) {
            return true;
        }
        if let Some(child) = self.literals.get(seg) {
            let mut next_iter = segments.clone();
            if child.matches_any_iter(&mut next_iter) {
                return true;
            }
        }
        for (matcher, child) in &self.dynamics {
            if matcher.matches(seg) {
                let mut next_iter = segments.clone();
                if child.matches_any_iter(&mut next_iter) {
                    return true;
                }
            }
        }
        false
    }
}

/// Lookup index derived once from the generated `OPERATIONS` table. This is
/// not a second scope table: entries borrow the generated operations, preserve
/// exact-before-dynamic precedence, and resolve dynamic rules in O(path_depth)
/// via a pre-parsed segment trie while keeping exact table declaration order.
struct OperationIndex {
    methods: Vec<&'static str>,
    exact: HashMap<&'static str, HashMap<&'static str, &'static Operation>>,
    trie_by_method: HashMap<&'static str, TrieNode>,
    exact_paths: HashSet<&'static str>,
    any_trie: TrieNode,
}

impl OperationIndex {
    fn canonical_method(&self, method: &str) -> Option<&'static str> {
        self.methods
            .iter()
            .copied()
            .find(|candidate| candidate.eq_ignore_ascii_case(method))
    }

    fn find(&self, method: &'static str, path: &str) -> Option<&'static Operation> {
        if let Some(by_path) = self.exact.get(method) {
            if let Some(operation) = by_path.get(path) {
                return Some(operation);
            }
        }
        self.trie_by_method
            .get(method)
            .and_then(|trie| trie.find_best(path))
    }
}

fn operation_index() -> &'static OperationIndex {
    static INDEX: OnceLock<OperationIndex> = OnceLock::new();
    INDEX.get_or_init(|| {
        let mut index = OperationIndex {
            methods: Vec::new(),
            exact: HashMap::new(),
            trie_by_method: HashMap::new(),
            exact_paths: HashSet::new(),
            any_trie: TrieNode::default(),
        };
        for (order, operation) in OPERATIONS.iter().enumerate() {
            let Some(path) = operation.path else {
                continue;
            };
            if operation.transport != Transport::Http {
                continue;
            }
            if !index.methods.contains(&operation.method) {
                index.methods.push(operation.method);
            }
            index.exact_paths.insert(path);
            index
                .exact
                .entry(operation.method)
                .or_default()
                .entry(path)
                .or_insert(operation);
            index.any_trie.insert(operation.rule, order, operation);
            index
                .trie_by_method
                .entry(operation.method)
                .or_default()
                .insert(operation.rule, order, operation);
        }
        index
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
/// Iterates both segment streams in lockstep without materializing them.
pub fn rule_matches(rule: &str, path: &str) -> bool {
    let mut rule_segments = rule.trim_matches('/').split('/');
    let mut path_segments = path.trim_matches('/').split('/');
    loop {
        let Some(rule_segment) = rule_segments.next() else {
            return path_segments.next().is_none();
        };
        if rule_segment.starts_with('<') && rule_segment.ends_with('>') && rule_segment.len() >= 2 {
            let converter = &rule_segment[1..rule_segment.len() - 1];
            if converter.starts_with("path:") {
                let Some(first) = path_segments.next() else {
                    return false;
                };
                return !first.is_empty() && path_segments.all(|segment| !segment.is_empty());
            }
            let Some(path_segment) = path_segments.next() else {
                return false;
            };
            if path_segment.is_empty() {
                return false;
            }
            continue;
        }
        let Some(path_segment) = path_segments.next() else {
            return false;
        };
        if !segment_matches_placeholder(rule_segment, path_segment) {
            return false;
        }
    }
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

    /// Specificity-aware linear scan specification: exact static path wins,
    /// then among matching Flask rules non-catchall beats `<path:...>`, more
    /// literal segments beat fewer literal segments, and ties break by
    /// registration order.
    fn brute_force_operation_for(method: &str, path: &str) -> Option<&'static Operation> {
        fn rule_specificity(rule: &'static str) -> (bool, u16) {
            let mut exact = true;
            let mut literals = 0u16;
            for seg in rule.trim_matches('/').split('/') {
                match parse_rule_segment(seg) {
                    ParsedSegment::Literal(_) => literals = literals.saturating_add(1),
                    ParsedSegment::PathRest => exact = false,
                    ParsedSegment::Dynamic(_) => {}
                }
            }
            (exact, literals)
        }
        fn find(method: &str, path: &str) -> Option<&'static Operation> {
            OPERATIONS
                .iter()
                .filter(|operation| operation.path.is_some())
                .filter(|operation| operation.transport == Transport::Http)
                .filter(|operation| operation.method.eq_ignore_ascii_case(method))
                .find(|operation| operation.path == Some(path))
                .or_else(|| {
                    OPERATIONS
                        .iter()
                        .enumerate()
                        .filter(|(_, operation)| {
                            operation.path.is_some()
                                && operation.transport == Transport::Http
                                && operation.method.eq_ignore_ascii_case(method)
                                && rule_matches(operation.rule, path)
                        })
                        .max_by_key(|(order, operation)| {
                            let (exact, lits) = rule_specificity(operation.rule);
                            (exact, lits, std::cmp::Reverse(*order))
                        })
                        .map(|(_, operation)| operation)
                })
        }
        let upper = method.to_ascii_uppercase();
        find(&upper, path).or_else(|| {
            if upper == "HEAD" {
                find("GET", path)
            } else {
                None
            }
        })
    }

    fn brute_force_path_has_any_operation(path: &str) -> bool {
        OPERATIONS.iter().any(|operation| {
            operation.path.is_some()
                && operation.transport == Transport::Http
                && (operation.path == Some(path) || rule_matches(operation.rule, path))
        })
    }

    fn sample_path_for_rule(rule: &str) -> String {
        let mut out = String::new();
        for segment in rule.trim_matches('/').split('/') {
            out.push('/');
            let placeholder = segment.find('<').and_then(|open| {
                segment[open + 1..]
                    .find('>')
                    .map(|close| (open, open + 1 + close))
            });
            if let Some((open, close)) = placeholder {
                let converter = &segment[open + 1..close];
                let inner = if converter.starts_with("int:") {
                    "7"
                } else if converter.starts_with("path:") {
                    "a/b"
                } else {
                    "x"
                };
                out.push_str(&segment[..open]);
                out.push_str(inner);
                out.push_str(&segment[close + 1..]);
                continue;
            }
            out.push_str(segment);
        }
        if out.is_empty() {
            out.push('/');
        }
        out
    }

    #[test]
    fn generated_methods_are_canonical_uppercase() {
        // The indexed lookup resolves a request method to one canonical
        // bucket by case-insensitive comparison; if the generator ever emits
        // mixed-case methods this pin fails instead of silently misrouting.
        for operation in OPERATIONS {
            assert!(
                operation.method.bytes().all(|b| !b.is_ascii_lowercase()),
                "method {} is not canonical uppercase",
                operation.method
            );
        }
    }

    #[test]
    fn indexed_lookup_matches_linear_scan_for_every_operation() {
        for operation in OPERATIONS
            .iter()
            .filter(|operation| operation.path.is_some() && operation.transport == Transport::Http)
        {
            let sample = sample_path_for_rule(operation.rule);
            let mut paths = vec![
                sample.clone(),
                format!("{sample}/extra"),
                "/no/such/route".to_string(),
            ];
            if let Some(published) = operation.path {
                paths.push(published.to_string());
            }
            for path in &paths {
                for method in [operation.method, &operation.method.to_lowercase()] {
                    assert_eq!(
                        operation_for(method, path),
                        brute_force_operation_for(method, path),
                        "{method} {path}"
                    );
                }
                assert_eq!(
                    path_has_any_operation(path),
                    brute_force_path_has_any_operation(path),
                    "{path}"
                );
            }
            if operation.method == "GET" {
                for method in ["HEAD", "head"] {
                    assert_eq!(
                        operation_for(method, &sample),
                        brute_force_operation_for(method, &sample),
                        "{method} {sample}"
                    );
                }
            }
        }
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
                ("DELETE", "/api/browser/file-transfers/<transfer_id>", true),
                ("GET", "/api/browser/ws", true),
                ("GET", "/api/desktop/workspace-stream/<transfer_id>", true),
                ("GET", "/api/desktop/ws", true),
                (
                    "POST",
                    "/api/browser/file-transfers/<transfer_id>/complete",
                    true,
                ),
                (
                    "POST",
                    "/api/browser/file-transfers/<transfer_id>/start",
                    true,
                ),
                ("POST", "/api/browser/poll", true),
                ("POST", "/api/desktop/poll", true),
                ("POST", "/api/desktop/public-page", true),
                ("POST", "/api/desktop/tcp-forward", true),
                (
                    "PUT",
                    "/api/browser/file-transfers/<transfer_id>/chunks/<int:sequence>",
                    true,
                ),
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

    #[test]
    fn decide_for_operation_fails_closed_when_required_scopes_missing_or_empty() {
        let base = Operation {
            method: "GET",
            path: Some("/synthetic/private"),
            rule: "/synthetic/private",
            operation_id: Some("synthetic"),
            transport: Transport::Http,
            response_contract: Some("tofu.api/v4"),
            raw_success: false,
            scope: Some(""),
            public: Some(false),
            required_scopes: None,
            bridge: false,
            documented: true,
            owner: "packages/tofu-front-rs/host/src/routes/meta.rs",
            handler: "synthetic",
        };
        let variants = [
            base,
            Operation {
                required_scopes: Some(&[]),
                ..base
            },
            Operation {
                public: None,
                required_scopes: None,
                ..base
            },
        ];
        for op in variants {
            assert_eq!(decide_for_operation(&op, None), AuthDecision::Unauthorized);
            for scopes in [&[][..], &["chat"][..], &["usage"][..], &["mobile:apk"][..]] {
                assert_eq!(
                    decide_for_operation(&op, Some(&context(scopes))),
                    AuthDecision::Forbidden {
                        missing_scope: "admin".to_string()
                    },
                    "expected fail-closed admin requirement for scopes={scopes:?}"
                );
            }
            assert_eq!(
                decide_for_operation(&op, Some(&context(&["admin"]))),
                AuthDecision::Allow
            );
            assert_eq!(
                decide_for_operation(&op, Some(&local_admin_context())),
                AuthDecision::Allow
            );
        }
    }

    #[test]
    fn default_deny_and_mobile_apk_scope_boundary() {
        let restricted = [
            ("POST", "/api/v4/credentials/x/reveal"),
            ("POST", "/api/v4/mcp/servers"),
            ("GET", "/api/v4/skills/s/env"),
            ("POST", "/api/v4/auth-sources"),
            ("GET", "/api/v4/conversations/search"),
            ("POST", "/api/v4/media/generations"),
            ("POST", "/api/v4/desktop/token"),
            ("PUT", "/api/v4/browser/access"),
            ("POST", "/api/v4/dispatch/key-override"),
            ("POST", "/api/v4/private-hosts"),
        ];
        for (label, scopes) in [
            ("empty", &[][..]),
            ("mobile:apk", &["mobile:apk"][..]),
            ("usage", &["usage"][..]),
        ] {
            let ctx = context(scopes);
            for (method, path) in restricted {
                assert!(
                    matches!(
                        decide(method, path, Some(&ctx)),
                        AuthDecision::Forbidden { .. }
                    ),
                    "{label} must be forbidden on {method} {path}, got {:?}",
                    decide(method, path, Some(&ctx))
                );
            }
        }

        let apk_ctx = context(&["mobile:apk"]);
        assert_eq!(
            decide("GET", "/api/v4/mobile/android/apk", Some(&apk_ctx)),
            AuthDecision::Allow
        );
        assert_eq!(
            decide("GET", "/api/v4/mobile/android/link", Some(&apk_ctx)),
            AuthDecision::Forbidden {
                missing_scope: "admin".to_string()
            }
        );
        assert_eq!(
            decide(
                "GET",
                "/api/v4/mobile/android/link",
                Some(&context(&["chat", "conversations", "capabilities"]))
            ),
            AuthDecision::Forbidden {
                missing_scope: "admin".to_string()
            }
        );
        assert_eq!(
            decide(
                "GET",
                "/api/v4/mobile/android/link",
                Some(&context(&["admin"]))
            ),
            AuthDecision::Allow
        );
        assert_eq!(
            decide(
                "GET",
                "/api/v4/mobile/android/apk",
                Some(&context(&["admin"]))
            ),
            AuthDecision::Allow
        );
        for op in OPERATIONS {
            if op.public == Some(true) || op.transport != Transport::Http || op.path.is_none() {
                continue;
            }
            let expected_allow = op.method == "GET" && op.rule == "/api/v4/mobile/android/apk";
            let decision = decide_for_operation(op, Some(&apk_ctx));
            assert_eq!(
                decision == AuthDecision::Allow,
                expected_allow,
                "mobile:apk decision mismatch on {} {}: {decision:?}",
                op.method,
                op.rule
            );
        }
    }

    #[test]
    fn literal_subroutes_beat_dynamic_captures_regardless_of_order() {
        // `/api/v4/conversations/<cid>/turns/history` and `/turns/rounds` must
        // resolve to their literal operations, never shadowed by `/turns/<turn_id>`.
        if let Some(op) = operation_for("GET", "/api/v4/conversations/c1/turns/history") {
            assert!(
                op.rule.ends_with("/turns/history"),
                "expected literal /turns/history rule, got {}",
                op.rule
            );
        }
        if let Some(op) = operation_for("GET", "/api/v4/conversations/c1/turns/rounds") {
            assert!(
                op.rule.ends_with("/turns/rounds"),
                "expected literal /turns/rounds rule, got {}",
                op.rule
            );
        }
        let allowed = allowed_methods_for_path("/api/v4/conversations");
        assert!(allowed.contains(&"GET"));
    }
}
