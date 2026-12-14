//! Strict dispatch argument translation, error envelopes, and client routing (`packages/tofu-browser/src`).

use regex::Regex;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashSet};
use std::sync::LazyLock;

use crate::error::BrowserError;
use crate::url_util::{py_json_dumps_pretty, val_to_str};

pub const SNAKE_TO_WIRE: &[(&str, &str)] = &[
    ("tab_id", "tabId"),
    ("tab_ids", "tabIds"),
    ("max_chars", "maxChars"),
    ("max_results", "maxResults"),
    ("max_elements", "maxElements"),
    ("max_scrolls", "maxScrolls"),
    ("max_pages", "maxPages"),
    ("observe_ms", "observeMs"),
    ("max_depth", "maxDepth"),
    ("session_ttl_ms", "sessionTtlMs"),
    ("await_promise", "awaitPromise"),
    ("context_id", "contextId"),
    ("source_url", "sourceUrl"),
    ("line_number", "lineNumber"),
    ("column_number", "columnNumber"),
    ("breakpoint_id", "breakpointId"),
    ("call_frame_id", "callFrameId"),
    ("script_id", "scriptId"),
    ("session_id", "sessionId"),
    ("full_page", "fullPage"),
    ("right_click", "rightClick"),
    ("scroll_to", "scrollTo"),
    ("wait_for_load", "waitForLoad"),
    ("wait_ms", "waitMs"),
    ("timeout_ms", "timeoutMs"),
    ("new_tab", "newTab"),
    ("clear_first", "clearFirst"),
];

static FETCH_SLASH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)\bfetch\s*\(\s*['"`]/"#).expect("fetch slash regex"));

pub fn normalize_browser_args(fn_args: &Value) -> Result<Value, BrowserError> {
    let Some(map) = fn_args.as_object() else {
        return Err(BrowserError::value_error(
            "Browser tool arguments must be an object",
        ));
    };
    let mut wire_keys = BTreeSet::new();
    for (_, wire) in SNAKE_TO_WIRE {
        if map.contains_key(*wire) {
            wire_keys.insert(*wire);
        }
    }
    if !wire_keys.is_empty() {
        let joined: Vec<&str> = wire_keys.into_iter().collect();
        return Err(BrowserError::value_error(format!(
            "Browser tool arguments must use snake_case: {}",
            joined.join(", ")
        )));
    }
    let mut out = map.clone();
    for (snake, wire) in SNAKE_TO_WIRE {
        if let Some(val) = out.shift_remove(*snake) {
            out.insert((*wire).to_owned(), val);
        }
    }
    Ok(Value::Object(out))
}

pub fn origin_relative_js_requires_explicit_tab(fn_name: &str, fn_args: &Value) -> bool {
    if fn_name != "browser_execute_js" {
        return false;
    }
    let Some(map) = fn_args.as_object() else {
        return false;
    };
    if map.get("tabId").is_some_and(|v| !v.is_null()) {
        return false;
    }
    let code = val_to_str(map.get("code").or_else(|| map.get("expression")));
    for m in FETCH_SLASH_RE.find_iter(&code) {
        // Negative lookahead `(?!/)`: next byte after matched `/` must NOT be `/`
        if code.as_bytes().get(m.end()) != Some(&b'/') {
            return true;
        }
    }
    false
}

pub fn terminal_access_error_spec(
    code: &str,
    exc_message: &str,
    domain: &str,
    fn_name: &str,
    fn_args: Option<&Value>,
) -> Value {
    let dom = if domain.is_empty() {
        "unknown-domain"
    } else {
        domain
    };
    let tab_id = fn_args
        .and_then(Value::as_object)
        .and_then(|m| m.get("tabId").or_else(|| m.get("tab_id")))
        .filter(|v| !v.is_null());
    let target = match tab_id {
        Some(tid) => format!("tab #{} on {dom}", val_to_str(Some(tid))),
        None => dom.to_owned(),
    };
    let (message, next_action) = if code == "browser_write_authorization_required" {
        let msg = if fn_name == "browser_execute_js" {
            format!(
                "browser_execute_js is treated as a browser write because arbitrary JavaScript can mutate the page. Write authorization is missing for {target}."
            )
        } else {
            exc_message.to_owned()
        };
        let next = format!(
            "Check that {target} is intended. If wrong, call browser_list_tabs and retry with explicit tab_id. If correct, ask the user to grant browser access. For read-only work use browser_read_page or browser_research_page."
        );
        (msg, next)
    } else {
        (
            exc_message.to_owned(),
            format!(
                "Stop this browser action and verify the owner, device, and access policy for {target} before retrying."
            ),
        )
    };
    json!({
        "code": code,
        "retryable": false,
        "message": message,
        "next_action": next_action,
    })
}

pub fn route_unpinned_client(owned: &[Value], default_client: Option<&str>) -> Value {
    if owned.len() == 1 {
        let cid = val_to_str(owned[0].get("client_id"));
        return json!({"client_id": cid, "refusal": null});
    }
    let mut name_list: Vec<String> = owned
        .iter()
        .map(|row| {
            let cid = val_to_str(row.get("client_id"));
            let name = val_to_str(row.get("name"));
            let display = if name.is_empty() { &cid } else { &name };
            format!("{display} ({cid})")
        })
        .collect();
    name_list.sort();
    let names = name_list.join(", ");
    if let Some(def) = default_client {
        if !def.is_empty() {
            if owned
                .iter()
                .any(|row| val_to_str(row.get("client_id")) == def)
            {
                return json!({"client_id": def, "refusal": null});
            }
            return json!({
                "client_id": null,
                "refusal": {
                    "code": "device_offline",
                    "retryable": true,
                    "message": format!("Your default browser {def} is not connected; it is not replaced by another one. Connected browsers: {names}."),
                    "next_action": "Report this connection blocker, or ask the owner to change the default browser on the Devices page.",
                }
            });
        }
    }
    json!({
        "client_id": null,
        "refusal": {
            "code": "device_ambiguous",
            "retryable": false,
            "message": format!("{} of your browsers are connected ({names}), the conversation pins none and no default browser is marked, so nothing was sent.", owned.len()),
            "next_action": "Ask the owner to mark a default browser on the Devices page (PUT /api/v4/devices/defaults) or to pin one browser for this conversation.",
        }
    })
}

pub fn format_advanced_result(fn_name: &str, result: &Value, receipt: &str) -> String {
    let Some(map) = result.as_object() else {
        return format!("{}{receipt}", val_to_str(Some(result)));
    };
    if map.get("success").and_then(Value::as_bool).unwrap_or(false) {
        let steps = map
            .get("steps_completed")
            .filter(|v| !v.is_null())
            .map(|v| val_to_str(Some(v)))
            .unwrap_or_else(|| "?".to_owned());
        let mut parts = vec![format!("{fn_name} succeeded ({steps} steps)")];
        if let Some(details) = map.get("details") {
            let non_empty = match details {
                Value::Object(m) => !m.is_empty(),
                Value::Array(a) => !a.is_empty(),
                Value::String(s) => !s.is_empty(),
                Value::Null | Value::Bool(false) => false,
                _ => true,
            };
            if non_empty {
                parts.push(py_json_dumps_pretty(details));
            }
        }
        return format!("{}{receipt}", parts.join("\n"));
    }
    let err = map
        .get("error")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown error");
    let steps = map
        .get("steps_completed")
        .filter(|v| !v.is_null())
        .map(|v| val_to_str(Some(v)))
        .unwrap_or_else(|| "0".to_owned());
    format!("{fn_name} failed: {err} (completed {steps} steps){receipt}")
}

pub fn pick_most_recent_client(owned: &[Value]) -> String {
    owned
        .iter()
        .max_by(|a, b| {
            let la = a.get("last_poll").and_then(Value::as_f64).unwrap_or(0.0);
            let lb = b.get("last_poll").and_then(Value::as_f64).unwrap_or(0.0);
            la.total_cmp(&lb)
        })
        .map(|row| val_to_str(row.get("client_id")))
        .unwrap_or_default()
}

/// Normalize a route-key payload for consistent validation across dispatch/resolve.
pub fn validate_dispatch_owner(owner_user_id: &str) -> bool {
    crate::url_util::is_valid_positive_owner(owner_user_id)
}

const WORKING_TAB_TOOLS: &[&str] = &[
    "browser_read_page",
    "browser_execute_js",
    "browser_devtools",
    "browser_click",
    "browser_type",
    "browser_press_key",
    "browser_menu_click",
    "browser_fill_form",
    "browser_check",
    "browser_select_option",
    "browser_scroll",
    "browser_screenshot",
];

pub fn is_working_tab_tool(fn_name: &str) -> bool {
    WORKING_TAB_TOOLS.contains(&fn_name)
}

#[derive(Default)]
pub struct StickyClientCache {
    entries: Vec<(String, String)>,
}

impl StickyClientCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn pick(&mut self, owner_user_id: &str, owned: &[Value], capacity: usize) -> String {
        let owned_ids: HashSet<String> = owned
            .iter()
            .filter_map(|row| row.get("client_id").and_then(Value::as_str))
            .map(ToOwned::to_owned)
            .collect();
        if let Some(pos) = self.entries.iter().position(|(k, _)| k == owner_user_id) {
            let (k, cid) = self.entries.remove(pos);
            if !cid.is_empty() && owned_ids.contains(&cid) {
                self.entries.push((k, cid.clone()));
                return cid;
            }
        }
        let chosen = pick_most_recent_client(owned);
        if !chosen.is_empty() {
            self.entries
                .push((owner_user_id.to_owned(), chosen.clone()));
            let cap = capacity.max(1);
            while self.entries.len() > cap {
                self.entries.remove(0);
            }
        }
        chosen
    }

    pub fn clear(&mut self) -> usize {
        let n = self.entries.len();
        self.entries.clear();
        n
    }
}

pub fn dispatch_error_spec(kind: &str) -> Value {
    match kind {
        "owner_required" => json!({
            "code": "browser_owner_required", "retryable": false,
            "message": "Browser tool requires an authenticated owner.",
            "next_action": "Restore the authenticated task owner before using browser tools.",
        }),
        "explicit_tab_required" => json!({
            "code": "browser_explicit_tab_required", "retryable": true,
            "message": "browser_execute_js contains an origin-relative fetch, but tab_id was omitted. The server will not guess which page origin to use.",
            "next_action": "Call browser_list_tabs, choose the intended site, and retry with explicit tab_id. For read-only extraction, use browser_research_page with the full URL.",
        }),
        "client_disconnected" => json!({
            "code": "browser_client_disconnected", "retryable": true,
            "message": "The selected browser client is not connected for this user at execution time.",
            "next_action": "Report this connection blocker. Reconnect the selected device to this Tofu server with the same owner, then retry. An earlier connected snapshot is not current connection evidence; do not repeat calls until the connection changes or switch devices implicitly.",
        }),
        _ => json!({
            "code": "browser_extension_disconnected", "retryable": true,
            "message": "No browser extension is connected for this user at execution time.",
            "next_action": "Report this connection blocker. Check the extension server URL and authentication, reconnect, then retry. An earlier connected snapshot is not current connection evidence; do not repeat calls until the connection changes.",
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_args_translates_snake_case_and_rejects_camel_case_or_non_object() {
        let out = normalize_browser_args(&json!({
            "tab_id": 7,
            "full_page": false,
            "max_elements": 120,
            "custom_flag": "keep",
        }))
        .unwrap();
        assert_eq!(out["tabId"], 7);
        assert_eq!(out["fullPage"], false);
        assert_eq!(out["maxElements"], 120);
        assert_eq!(out["custom_flag"], "keep");
        assert!(out.get("tab_id").is_none());

        let camel_err = normalize_browser_args(&json!({"tabId": 7, "fullPage": true})).unwrap_err();
        assert_eq!(camel_err.error_type, "ValueError");
        assert_eq!(
            camel_err.message,
            "Browser tool arguments must use snake_case: fullPage, tabId"
        );

        let non_obj = normalize_browser_args(&json!(["bad"])).unwrap_err();
        assert_eq!(non_obj.error_type, "ValueError");
        assert_eq!(non_obj.message, "Browser tool arguments must be an object");
    }

    #[test]
    fn origin_relative_fetch_detection_handles_quotes_protocol_relative_and_explicit_tab() {
        for code in [
            "fetch('/api/items')",
            "FETCH(\"/v2/user\")",
            "await fetch( `/graphql` )",
        ] {
            assert!(
                origin_relative_js_requires_explicit_tab(
                    "browser_execute_js",
                    &json!({"code": code})
                ),
                "expected explicit tab requirement for {code}"
            );
            assert!(origin_relative_js_requires_explicit_tab(
                "browser_execute_js",
                &json!({"tabId": null, "code": code})
            ));
        }
        assert!(!origin_relative_js_requires_explicit_tab(
            "browser_execute_js",
            &json!({"code": "fetch('//cdn.example/a.js')"})
        ));
        assert!(!origin_relative_js_requires_explicit_tab(
            "browser_execute_js",
            &json!({"code": "fetch('https://api.example.test/items')"})
        ));
        assert!(!origin_relative_js_requires_explicit_tab(
            "browser_execute_js",
            &json!({"tabId": 1, "code": "fetch('/api/items')"})
        ));
        assert!(!origin_relative_js_requires_explicit_tab(
            "browser_read_page",
            &json!({"code": "fetch('/api/items')"})
        ));
    }

    #[test]
    fn sticky_client_cache_picks_highest_last_poll_preserves_sticky_and_evicts_lru() {
        let mut cache = StickyClientCache::new();
        // Put the more recently polled client FIRST to prove selection uses `last_poll` rather than slice order.
        let owned = vec![
            json!({"client_id": "c-recent", "last_poll": 200.0}),
            json!({"client_id": "c-older", "last_poll": 100.0}),
        ];
        assert_eq!(cache.pick("u1", &owned, 2), "c-recent");

        // Sticky preference survives even if another client later polls more recently.
        let updated = vec![
            json!({"client_id": "c-recent", "last_poll": 200.0}),
            json!({"client_id": "c-older", "last_poll": 300.0}),
        ];
        assert_eq!(cache.pick("u1", &updated, 2), "c-recent");

        // When the sticky client disconnects, cache falls back to the most recent remaining client.
        assert_eq!(cache.pick("u1", &updated[1..], 2), "c-older");

        // Capacity cap evicts least-recently-used owner.
        assert_eq!(cache.pick("u2", &owned, 2), "c-recent");
        assert_eq!(cache.pick("u3", &owned, 2), "c-recent");
        assert_eq!(cache.clear(), 2);
        assert_eq!(cache.clear(), 0);
    }

    #[test]
    fn route_unpinned_client_enforces_single_default_offline_and_ambiguous_policies() {
        let single = vec![json!({"client_id": "dev-1", "name": "Laptop"})];
        assert_eq!(
            route_unpinned_client(&single, None),
            json!({"client_id": "dev-1", "refusal": null})
        );

        let two = vec![
            json!({"client_id": "dev-b", "name": "Work"}),
            json!({"client_id": "dev-a", "name": ""}),
        ];
        assert_eq!(
            route_unpinned_client(&two, Some("dev-b")),
            json!({"client_id": "dev-b", "refusal": null})
        );

        let offline = route_unpinned_client(&two, Some("dev-missing"));
        assert!(offline["client_id"].is_null());
        assert_eq!(offline["refusal"]["code"], "device_offline");
        assert_eq!(offline["refusal"]["retryable"], true);
        let msg = offline["refusal"]["message"].as_str().unwrap();
        assert!(msg.contains("dev-missing"), "{msg}");
        assert!(msg.contains("Work (dev-b), dev-a (dev-a)"), "{msg}");

        let ambiguous = route_unpinned_client(&two, None);
        assert!(ambiguous["client_id"].is_null());
        assert_eq!(ambiguous["refusal"]["code"], "device_ambiguous");
        assert_eq!(ambiguous["refusal"]["retryable"], false);
        assert!(ambiguous["refusal"]["message"]
            .as_str()
            .unwrap()
            .contains("2 of your browsers are connected"));
    }

    #[test]
    fn terminal_access_and_dispatch_error_specs_and_result_formatting() {
        let js_write = terminal_access_error_spec(
            "browser_write_authorization_required",
            "ignored",
            "app.test",
            "browser_execute_js",
            Some(&json!({"tabId": 12})),
        );
        assert_eq!(js_write["code"], "browser_write_authorization_required");
        assert_eq!(js_write["retryable"], false);
        assert!(js_write["message"]
            .as_str()
            .unwrap()
            .contains("tab #12 on app.test"));

        let generic_deny = terminal_access_error_spec(
            "browser_access_denied",
            "denied by policy",
            "",
            "browser_click",
            None,
        );
        assert_eq!(generic_deny["message"], "denied by policy");
        assert!(generic_deny["next_action"]
            .as_str()
            .unwrap()
            .contains("unknown-domain"));

        assert_eq!(
            dispatch_error_spec("owner_required")["code"],
            "browser_owner_required"
        );
        assert_eq!(dispatch_error_spec("owner_required")["retryable"], false);
        assert_eq!(
            dispatch_error_spec("explicit_tab_required")["code"],
            "browser_explicit_tab_required"
        );
        assert_eq!(
            dispatch_error_spec("client_disconnected")["code"],
            "browser_client_disconnected"
        );
        assert_eq!(
            dispatch_error_spec("other")["code"],
            "browser_extension_disconnected"
        );

        assert!(is_working_tab_tool("browser_click"));
        assert!(!is_working_tab_tool("browser_list_tabs"));
        assert!(validate_dispatch_owner("42"));
        assert!(!validate_dispatch_owner("0"));

        let ok_fmt = format_advanced_result(
            "browser_fill_form",
            &json!({"success": true, "steps_completed": 3, "details": {"filled": 2}}),
            "\n[receipt]",
        );
        assert!(ok_fmt.starts_with("browser_fill_form succeeded (3 steps)\n"));
        assert!(ok_fmt.contains("\"filled\": 2"));
        assert!(ok_fmt.ends_with("\n[receipt]"));

        let fail_fmt = format_advanced_result(
            "browser_fill_form",
            &json!({"success": false, "error": "selector missing", "steps_completed": 1}),
            "",
        );
        assert_eq!(
            fail_fmt,
            "browser_fill_form failed: selector missing (completed 1 steps)"
        );
    }
}
