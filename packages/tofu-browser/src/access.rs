//! Per-user browser domain access policy, write grants, site scope, and audit parameter summary
//! (`packages/tofu-browser/src`, `packages/tofu-browser/src`).

use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

use crate::error::BrowserError;
use crate::url_util::{
    char_len, char_slice, domain_matches, matches_site_domain, normalize_domain, val_to_str,
};

const SENSITIVE_KEYS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "cookie",
    "authorization",
    "credential",
    "body",
    "content",
    "html",
    "text",
    "data",
    "upload",
    "code",
    "expression",
    "condition",
];

const BROWSER_DOMAIN_WRITE_TOOLS: &[&str] = &[
    "browser_click",
    "browser_devtools",
    "browser_execute_js",
    "browser_fill_form",
    "browser_menu_click",
    "browser_press_key",
    "browser_type",
];

const DEVTOOLS_READ_OR_LIFECYCLE_ACTIONS: &[&str] = &[
    "breakpoint_remove",
    "console_clear",
    "console_read",
    "context_list",
    "debug_start",
    "debug_state",
    "debug_stop",
    "network_clear",
    "network_requests",
    "script_source",
];

pub fn user_key(user_id: &str) -> String {
    if user_id.is_empty() {
        "_local".to_owned()
    } else {
        user_id.to_owned()
    }
}

fn empty_user_obj() -> Value {
    json!({
        "read_denied_domains": [],
        "write_grants": [],
    })
}

fn as_f64_or_zero(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

pub fn extract_access_policy(store_data: &Value, user_id: &str) -> Value {
    let key = user_key(user_id);
    let row = store_data
        .as_object()
        .and_then(|d| d.get("users"))
        .and_then(Value::as_object)
        .and_then(|u| u.get(&key))
        .and_then(Value::as_object);

    let mut denies = BTreeSet::new();
    let mut grants = Vec::new();
    if let Some(r) = row {
        if let Some(arr) = r.get("read_denied_domains").and_then(Value::as_array) {
            for v in arr {
                let norm = normalize_domain(&val_to_str(Some(v)));
                if !norm.is_empty() {
                    denies.insert(norm);
                }
            }
        }
        if let Some(arr) = r.get("write_grants").and_then(Value::as_array) {
            for grant in arr {
                let Some(g) = grant.as_object() else { continue };
                let dom = normalize_domain(&val_to_str(g.get("domain")));
                if dom.is_empty() {
                    continue;
                }
                let granted_by = val_to_str(g.get("granted_by"));
                let gb = if granted_by.is_empty() {
                    user_id.to_owned()
                } else {
                    granted_by
                };
                grants.push(json!({
                    "domain": dom,
                    "client_id": val_to_str(g.get("client_id")),
                    "profile": val_to_str(g.get("profile")),
                    "granted_by": gb,
                    "granted_at": as_f64_or_zero(g.get("granted_at")),
                    "last_used_at": as_f64_or_zero(g.get("last_used_at")),
                }));
            }
        }
    }
    json!({
        "read_denied_domains": denies.into_iter().collect::<Vec<_>>(),
        "write_grants": grants,
    })
}

pub fn is_read_allowed_against(policy: &Value, url_or_domain: &str) -> bool {
    let host = normalize_domain(url_or_domain);
    if host.is_empty() {
        return false;
    }
    let denies = policy.get("read_denied_domains").and_then(Value::as_array);
    let Some(arr) = denies else { return true };
    !arr.iter().any(|r| {
        let rule = r.as_str().unwrap_or("");
        domain_matches(&host, rule)
    })
}

pub fn grant_matches(grant: &Value, host: &str, client_id: &str, profile: &str) -> bool {
    let Some(obj) = grant.as_object() else {
        return false;
    };
    obj.get("domain").and_then(Value::as_str) == Some(host)
        && val_to_str(obj.get("client_id")) == client_id
        && val_to_str(obj.get("profile")) == profile
}

pub fn has_write_grant_against(
    policy: &Value,
    url_or_domain: &str,
    client_id: &str,
    profile: &str,
) -> bool {
    let host = normalize_domain(url_or_domain);
    if host.is_empty() || !is_read_allowed_against(policy, &host) {
        return false;
    }
    policy
        .get("write_grants")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .any(|g| grant_matches(g, &host, client_id, profile))
        })
        .unwrap_or(false)
}

pub fn mutate_touch_write_grant(
    store_data: &Value,
    user_id: &str,
    host: &str,
    client_id: &str,
    profile: &str,
    now: f64,
) -> Value {
    let mut doc = if store_data.is_object() {
        store_data.clone()
    } else {
        json!({})
    };
    let users = doc
        .as_object_mut()
        .unwrap()
        .entry("users")
        .or_insert_with(|| json!({}));
    if !users.is_object() {
        *users = json!({});
    }
    let key = user_key(user_id);
    let row = users
        .as_object_mut()
        .unwrap()
        .entry(key)
        .or_insert_with(empty_user_obj);
    if !row.is_object() {
        *row = empty_user_obj();
    }
    let grants = row
        .as_object_mut()
        .unwrap()
        .entry("write_grants")
        .or_insert_with(|| json!([]));
    if let Some(arr) = grants.as_array_mut() {
        for g in arr.iter_mut() {
            if grant_matches(g, host, client_id, profile) {
                if let Some(m) = g.as_object_mut() {
                    m.insert("last_used_at".into(), json!(now));
                }
            }
        }
    }
    doc
}

pub fn mutate_replace_read_denials(
    store_data: &Value,
    user_id: &str,
    domains: &[String],
) -> (Value, usize) {
    let mut normalized = BTreeSet::new();
    for d in domains {
        let norm = normalize_domain(d);
        if !norm.is_empty() {
            normalized.insert(norm);
        }
    }
    let count = normalized.len();
    let mut doc = if store_data.is_object() {
        store_data.clone()
    } else {
        json!({})
    };
    let users = doc
        .as_object_mut()
        .unwrap()
        .entry("users")
        .or_insert_with(|| json!({}));
    if !users.is_object() {
        *users = json!({});
    }
    let row = users
        .as_object_mut()
        .unwrap()
        .entry(user_key(user_id))
        .or_insert_with(empty_user_obj);
    if !row.is_object() {
        *row = empty_user_obj();
    }
    row.as_object_mut().unwrap().insert(
        "read_denied_domains".into(),
        Value::Array(normalized.into_iter().map(Value::String).collect()),
    );
    (doc, count)
}

pub fn mutate_grant_write(
    store_data: &Value,
    user_id: &str,
    domain: &str,
    client_id: &str,
    profile: &str,
    granted_by: &str,
    now: f64,
) -> Result<(Value, String), BrowserError> {
    let host = normalize_domain(domain);
    if host.is_empty() {
        return Err(BrowserError::bad_request(
            "valid domain is required",
            "domain",
        ));
    }
    if client_id.is_empty() {
        return Err(BrowserError::bad_request(
            "browser client_id is required",
            "client_id",
        ));
    }
    let mut doc = if store_data.is_object() {
        store_data.clone()
    } else {
        json!({})
    };
    let users = doc
        .as_object_mut()
        .unwrap()
        .entry("users")
        .or_insert_with(|| json!({}));
    if !users.is_object() {
        *users = json!({});
    }
    let row = users
        .as_object_mut()
        .unwrap()
        .entry(user_key(user_id))
        .or_insert_with(empty_user_obj);
    if !row.is_object() {
        *row = empty_user_obj();
    }
    let grants = row
        .as_object_mut()
        .unwrap()
        .entry("write_grants")
        .or_insert_with(|| json!([]));
    if !grants.is_array() {
        *grants = json!([]);
    }
    let arr = grants.as_array_mut().unwrap();
    arr.retain(|g| !grant_matches(g, &host, client_id, profile));
    let gb = if granted_by.is_empty() {
        user_id
    } else {
        granted_by
    };
    arr.push(json!({
        "domain": host,
        "client_id": client_id,
        "profile": profile,
        "granted_by": gb,
        "granted_at": now,
        "last_used_at": now,
    }));
    Ok((doc, host))
}

pub fn mutate_revoke_write(
    store_data: &Value,
    user_id: &str,
    domain: &str,
    client_id: &str,
    profile: &str,
) -> (Value, String) {
    let host = normalize_domain(domain);
    let mut doc = if store_data.is_object() {
        store_data.clone()
    } else {
        json!({})
    };
    let users = doc
        .as_object_mut()
        .unwrap()
        .entry("users")
        .or_insert_with(|| json!({}));
    if !users.is_object() {
        *users = json!({});
    }
    let row = users
        .as_object_mut()
        .unwrap()
        .entry(user_key(user_id))
        .or_insert_with(empty_user_obj);
    if !row.is_object() {
        *row = empty_user_obj();
    }
    let grants = row
        .as_object_mut()
        .unwrap()
        .entry("write_grants")
        .or_insert_with(|| json!([]));
    if let Some(arr) = grants.as_array_mut() {
        arr.retain(|g| {
            let Some(m) = g.as_object() else { return true };
            let matches = m.get("domain").and_then(Value::as_str) == Some(host.as_str())
                && (client_id.is_empty() || val_to_str(m.get("client_id")) == client_id)
                && (profile.is_empty() || val_to_str(m.get("profile")) == profile);
            !matches
        });
    }
    (doc, host)
}

pub fn mutate_replace_write_grants(
    store_data: &Value,
    user_id: &str,
    grants_val: &Value,
    granted_by: &str,
    now: f64,
) -> Result<(Value, usize), BrowserError> {
    let Some(arr) = grants_val.as_array() else {
        return Err(BrowserError::bad_request(
            "write_grants must be an array",
            "write_grants",
        ));
    };
    let mut normalized = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(m) = item.as_object() else {
            return Err(BrowserError::bad_request(
                "each write grant must be an object",
                "write_grants",
            ));
        };
        let domain = normalize_domain(&val_to_str(m.get("domain")));
        let cid_a = val_to_str(m.get("client_id"));
        let client_id = if !cid_a.is_empty() {
            cid_a
        } else {
            val_to_str(m.get("clientId"))
        };
        if domain.is_empty() || client_id.is_empty() {
            return Err(BrowserError::bad_request(
                "each write grant requires domain and client_id",
                "write_grants",
            ));
        }
        let gb_raw = val_to_str(m.get("granted_by"));
        let gb = if !gb_raw.is_empty() {
            gb_raw
        } else if !granted_by.is_empty() {
            granted_by.to_owned()
        } else {
            user_id.to_owned()
        };
        let ga = as_f64_or_zero(m.get("granted_at"));
        let lua = as_f64_or_zero(m.get("last_used_at"));
        normalized.push(json!({
            "domain": domain,
            "client_id": client_id,
            "profile": val_to_str(m.get("profile")),
            "granted_by": gb,
            "granted_at": if ga != 0.0 { ga } else { now },
            "last_used_at": if lua != 0.0 { lua } else { now },
        }));
    }
    let count = normalized.len();
    let mut doc = if store_data.is_object() {
        store_data.clone()
    } else {
        json!({})
    };
    let users = doc
        .as_object_mut()
        .unwrap()
        .entry("users")
        .or_insert_with(|| json!({}));
    if !users.is_object() {
        *users = json!({});
    }
    let row = users
        .as_object_mut()
        .unwrap()
        .entry(user_key(user_id))
        .or_insert_with(empty_user_obj);
    if !row.is_object() {
        *row = empty_user_obj();
    }
    row.as_object_mut()
        .unwrap()
        .insert("write_grants".into(), Value::Array(normalized));
    Ok((doc, count))
}

pub fn summarize_parameters(params: Option<&Value>) -> Value {
    let mut out = Map::new();
    let Some(map) = params.and_then(Value::as_object) else {
        return Value::Object(out);
    };
    for (key, value) in map {
        let lowered = key.to_ascii_lowercase();
        if SENSITIVE_KEYS.iter().any(|part| lowered.contains(part)) {
            out.insert(key.clone(), Value::String("[redacted]".to_owned()));
        } else {
            let summarized = match value {
                Value::String(s) => {
                    if char_len(s) > 160 {
                        Value::String(format!("{}…", char_slice(s, 160)))
                    } else {
                        Value::String(s.clone())
                    }
                }
                Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
                Value::Array(arr) => Value::String(format!("[{} items]", arr.len())),
                Value::Object(m) => {
                    if let Some(t) = m.get("__nonjson__").and_then(Value::as_str) {
                        Value::String(t.to_owned())
                    } else {
                        Value::String(format!("{{{} fields}}", m.len()))
                    }
                }
            };
            out.insert(key.clone(), summarized);
        }
    }
    Value::Object(out)
}

pub fn browser_tool_requires_write(fn_name: &str, fn_args: Option<&Value>) -> bool {
    if fn_name != "browser_devtools" {
        return BROWSER_DOMAIN_WRITE_TOOLS.binary_search(&fn_name).is_ok();
    }
    let action = fn_args
        .and_then(Value::as_object)
        .and_then(|m| m.get("action"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("console_read")
        .to_ascii_lowercase();
    DEVTOOLS_READ_OR_LIFECYCLE_ACTIONS
        .binary_search(&action.as_str())
        .is_err()
}

pub fn browser_tool_domain_direct(fn_name: &str, fn_args: Option<&Value>) -> Option<String> {
    let args = fn_args.and_then(Value::as_object)?;
    if matches!(fn_name, "browser_navigate" | "browser_research_page") {
        let url = val_to_str(args.get("url"));
        if !url.is_empty() {
            return Some(normalize_domain(&url));
        }
    }
    if fn_name == "browser_get_cookies" {
        let u = val_to_str(args.get("url"));
        let target = if !u.is_empty() {
            u
        } else {
            val_to_str(args.get("domain"))
        };
        if !target.is_empty() {
            return Some(normalize_domain(&target));
        }
    }
    None
}

pub fn browser_tool_domain_from_tabs(tabs: &Value, tab_id: Option<&Value>) -> String {
    let Some(arr) = tabs.as_array() else {
        return String::new();
    };
    let wanted = tab_id.and_then(|v| {
        if v.is_null() {
            None
        } else {
            Some(val_to_str(Some(v)))
        }
    });
    let mut selected: Option<&Map<String, Value>> = None;
    if let Some(ref w) = wanted {
        for item in arr {
            if let Some(m) = item.as_object() {
                if val_to_str(m.get("id")) == *w {
                    selected = Some(m);
                    break;
                }
            }
        }
    }
    if selected.is_none() {
        for item in arr {
            if let Some(m) = item.as_object() {
                if m.get("active").and_then(Value::as_bool).unwrap_or(false) {
                    selected = Some(m);
                    break;
                }
            }
        }
    }
    selected
        .map(|m| normalize_domain(&val_to_str(m.get("url"))))
        .unwrap_or_default()
}

pub fn devtools_source_url(fn_name: &str, fn_args: Option<&Value>) -> Option<String> {
    if fn_name != "browser_devtools" {
        return None;
    }
    let m = fn_args.and_then(Value::as_object)?;
    let raw = val_to_str(m.get("source_url").or_else(|| m.get("sourceUrl")));
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = crate::url_util::PyUrlSplit::parse(trimmed).ok()?;
    if matches!(parsed.scheme.as_str(), "http" | "https") {
        Some(trimmed.to_owned())
    } else {
        None
    }
}

/// SiteScope check (`packages/tofu-browser/src`).
pub fn check_site_scope(
    url: &str,
    domains: &[String],
    site: &str,
    login_url: &str,
    redirect: bool,
) -> Result<(), BrowserError> {
    if matches_site_domain(url, domains) {
        return Ok(());
    }
    let host = normalize_domain(url);
    if redirect && !login_url.is_empty() {
        return Err(BrowserError::adapter_execution(
            "login_required",
            format!("{site} redirected outside its adapter domain; finish sign-in in the browser"),
            true,
            Some(json!({
                "login_url": login_url,
                "redirect_domain": host,
            })),
        ));
    }
    let shown = if host.is_empty() {
        "invalid URL"
    } else {
        host.as_str()
    };
    Err(BrowserError::adapter_execution(
        "access_denied",
        format!("URL is outside adapter domains: {shown}"),
        false,
        Some(json!({ "domain": host })),
    ))
}

pub fn plan_tool_access_precheck(
    fn_name: &str,
    fn_args: Option<&Value>,
    owner_user_id: &str,
    resolved_client: &str,
    client_owner: &str,
) -> Result<Value, BrowserError> {
    let owner = owner_user_id.trim();
    if !crate::dispatch::validate_dispatch_owner(owner) {
        return Err(BrowserError::access_denied(
            "Browser tool requires an authenticated owner",
        ));
    }
    if !resolved_client.is_empty() && client_owner != owner {
        return Err(BrowserError::access_denied(
            "Browser client is not connected for this user",
        ));
    }
    if matches!(
        fn_name,
        "browser_list_tabs" | "browser_close_tab" | "browser_site"
    ) {
        return Ok(json!({"action": "skip"}));
    }
    let requires_write = browser_tool_requires_write(fn_name, fn_args);
    if resolved_client.is_empty() {
        if requires_write {
            return Err(BrowserError::write_auth_required("unknown-domain", "", ""));
        }
        return Ok(json!({"action": "skip"}));
    }
    Ok(json!({
        "action": "check",
        "requires_write": requires_write,
        "source_url": devtools_source_url(fn_name, fn_args),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_policy_enforces_read_denial_precedence_subdomain_and_ip_boundaries() {
        let (doc, cnt) = mutate_replace_read_denials(
            &json!({}),
            "41",
            &[
                "WWW.Denied.Test.".into(),
                "denied.test".into(),
                "127.0.0.1:8080".into(),
                "[::1]:8443".into(),
                "".into(),
            ],
        );
        assert_eq!(cnt, 3);
        let pol = extract_access_policy(&doc, "41");
        assert!(!is_read_allowed_against(&pol, "https://denied.test/"));
        assert!(!is_read_allowed_against(&pol, "https://www.denied.test/p"));
        assert!(!is_read_allowed_against(&pol, "https://a.b.denied.test/x"));
        assert!(!is_read_allowed_against(
            &pol,
            "http://127.0.0.1:9000/admin"
        ));
        assert!(!is_read_allowed_against(&pol, "http://[::1]/local"));
        assert!(!is_read_allowed_against(&pol, ""));
        // Suffix lookalikes and sibling domains must NOT be denied.
        assert!(is_read_allowed_against(&pol, "https://notdenied.test/x"));
        assert!(is_read_allowed_against(
            &pol,
            "https://denied.test.evil.test/x"
        ));
        assert!(is_read_allowed_against(&pol, "https://allowed.test/x"));

        // Grant write on exact host; subdomains do NOT inherit write grants.
        let (doc2, host) =
            mutate_grant_write(&doc, "41", "https://a.test/p", "dev-1", "p1", "41", 100.0).unwrap();
        assert_eq!(host, "a.test");
        let pol2 = extract_access_policy(&doc2, "41");
        assert!(has_write_grant_against(
            &pol2,
            "https://a.test/q",
            "dev-1",
            "p1"
        ));
        assert!(!has_write_grant_against(
            &pol2,
            "https://sub.a.test/q",
            "dev-1",
            "p1"
        ));
        assert!(!has_write_grant_against(
            &pol2,
            "https://a.test/q",
            "dev-2",
            "p1"
        ));
        assert!(!has_write_grant_against(
            &pol2,
            "https://a.test/q",
            "dev-1",
            "p2"
        ));

        // Read denial ALWAYS overrides an existing write grant on the same or child host.
        let (doc_denied_write, _) = mutate_replace_read_denials(&doc2, "41", &["a.test".into()]);
        let pol_denied_write = extract_access_policy(&doc_denied_write, "41");
        assert!(!has_write_grant_against(
            &pol_denied_write,
            "https://a.test/q",
            "dev-1",
            "p1"
        ));

        // Grant touch updates last_used_at only for matching grant; revoke supports scoped & wildcard removal.
        let (doc3, _) =
            mutate_grant_write(&doc2, "41", "a.test", "dev-2", "p2", "41", 110.0).unwrap();
        let doc4 = mutate_touch_write_grant(&doc3, "41", "a.test", "dev-1", "p1", 250.0);
        let grants = extract_access_policy(&doc4, "41")["write_grants"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(grants.len(), 2);
        assert_eq!(
            grants.iter().find(|g| g["client_id"] == "dev-1").unwrap()["last_used_at"],
            250.0
        );
        assert_eq!(
            grants.iter().find(|g| g["client_id"] == "dev-2").unwrap()["last_used_at"],
            110.0
        );

        let (doc5, _) = mutate_revoke_write(&doc4, "41", "a.test", "dev-1", "p1");
        let pol5 = extract_access_policy(&doc5, "41");
        assert!(!has_write_grant_against(&pol5, "a.test", "dev-1", "p1"));
        assert!(has_write_grant_against(&pol5, "a.test", "dev-2", "p2"));

        let (doc6, _) = mutate_revoke_write(&doc5, "41", "a.test", "", "");
        assert!(extract_access_policy(&doc6, "41")["write_grants"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn write_grant_mutations_validate_fields_and_replace_supports_client_id_alias() {
        let bad_dom =
            mutate_grant_write(&json!({}), "41", "   ", "dev-1", "p1", "", 1.0).unwrap_err();
        assert_eq!(bad_dom.error_type, "BadRequest");
        assert_eq!(
            bad_dom.extra.as_ref().unwrap().field.as_deref(),
            Some("domain")
        );

        let bad_cid =
            mutate_grant_write(&json!({}), "41", "a.test", "", "p1", "", 1.0).unwrap_err();
        assert_eq!(bad_cid.error_type, "BadRequest");
        assert_eq!(
            bad_cid.extra.as_ref().unwrap().field.as_deref(),
            Some("client_id")
        );

        let (replaced, count) = mutate_replace_write_grants(
            &json!({}),
            "41",
            &json!([{"domain": "WWW.App.Test", "clientId": "dev-9", "profile": "Work"}]),
            "admin-1",
            500.0,
        )
        .unwrap();
        assert_eq!(count, 1);
        let pol = extract_access_policy(&replaced, "41");
        assert_eq!(pol["write_grants"][0]["domain"], "app.test");
        assert_eq!(pol["write_grants"][0]["client_id"], "dev-9");
        assert_eq!(pol["write_grants"][0]["granted_by"], "admin-1");
        assert_eq!(pol["write_grants"][0]["granted_at"], 500.0);

        for invalid in [
            json!("not-array"),
            json!(["not-obj"]),
            json!([{"domain": "a.test"}]),
        ] {
            let err = mutate_replace_write_grants(&json!({}), "41", &invalid, "", 1.0).unwrap_err();
            assert_eq!(err.error_type, "BadRequest");
            assert_eq!(
                err.extra.as_ref().unwrap().field.as_deref(),
                Some("write_grants")
            );
        }
    }

    #[test]
    fn devtools_classification_precheck_site_scope_and_param_redaction() {
        assert!(BROWSER_DOMAIN_WRITE_TOOLS.windows(2).all(|w| w[0] < w[1]));
        assert!(DEVTOOLS_READ_OR_LIFECYCLE_ACTIONS
            .windows(2)
            .all(|w| w[0] < w[1]));

        assert!(!browser_tool_requires_write("browser_devtools", None));
        assert!(!browser_tool_requires_write(
            "browser_devtools",
            Some(&json!({"action": "console_read"}))
        ));
        assert!(browser_tool_requires_write(
            "browser_devtools",
            Some(&json!({"action": "evaluate"}))
        ));
        assert!(browser_tool_requires_write("browser_click", None));
        assert!(!browser_tool_requires_write("browser_read_page", None));

        assert_eq!(
            plan_tool_access_precheck("browser_list_tabs", None, "41", "c1", "41").unwrap()
                ["action"],
            "skip"
        );
        let wrong_owner =
            plan_tool_access_precheck("browser_click", None, "41", "c1", "99").unwrap_err();
        assert_eq!(wrong_owner.error_type, "BrowserAccessDenied");
        assert_eq!(
            wrong_owner.message,
            "Browser client is not connected for this user"
        );

        let no_owner =
            plan_tool_access_precheck("browser_read_page", None, "0", "c1", "0").unwrap_err();
        assert_eq!(no_owner.error_type, "BrowserAccessDenied");
        assert_eq!(
            no_owner.message,
            "Browser tool requires an authenticated owner"
        );

        let disconnected_write =
            plan_tool_access_precheck("browser_click", None, "41", "", "").unwrap_err();
        assert_eq!(
            disconnected_write.error_type,
            "BrowserWriteAuthorizationRequired"
        );
        assert_eq!(
            disconnected_write.extra.as_ref().unwrap().domain.as_deref(),
            Some("unknown-domain")
        );

        assert_eq!(
            plan_tool_access_precheck("browser_read_page", None, "41", "", "").unwrap()["action"],
            "skip"
        );

        let chk = plan_tool_access_precheck(
            "browser_devtools",
            Some(&json!({"action": "evaluate", "sourceUrl": "https://a.test/app.js"})),
            "41",
            "c1",
            "41",
        )
        .unwrap();
        assert_eq!(chk["requires_write"], true);
        assert_eq!(chk["source_url"], "https://a.test/app.js");
        assert_eq!(
            devtools_source_url(
                "browser_devtools",
                Some(&json!({"source_url": "chrome-extension://abc/bg.js"}))
            ),
            None
        );

        assert_eq!(
            browser_tool_domain_direct(
                "browser_get_cookies",
                Some(&json!({"domain": "WWW.Docs.Test"}))
            )
            .as_deref(),
            Some("docs.test")
        );
        assert_eq!(
            browser_tool_domain_from_tabs(
                &json!([
                    {"id": 1, "active": true, "url": "https://active.test/a"},
                    {"id": 2, "active": false, "url": "https://explicit.test/b"}
                ]),
                Some(&json!(2))
            ),
            "explicit.test"
        );

        let domains = vec!["example.test".to_owned()];
        assert_eq!(
            check_site_scope("https://sub.example.test/x", &domains, "ex", "", false).unwrap(),
            ()
        );
        let login_redirect = check_site_scope(
            "https://sso.other.test/auth",
            &domains,
            "ex",
            "https://example.test/login",
            true,
        )
        .unwrap_err();
        assert_eq!(login_redirect.error_type, "AdapterExecutionError");
        assert_eq!(
            login_redirect.extra.as_ref().unwrap().code.as_deref(),
            Some("login_required")
        );
        assert_eq!(login_redirect.extra.as_ref().unwrap().retryable, Some(true));

        let outside = check_site_scope(
            "https://evil.test/",
            &domains,
            "ex",
            "https://example.test/login",
            false,
        )
        .unwrap_err();
        assert_eq!(outside.error_type, "AdapterExecutionError");
        assert_eq!(
            outside.extra.as_ref().unwrap().code.as_deref(),
            Some("access_denied")
        );
        assert_eq!(outside.extra.as_ref().unwrap().retryable, Some(false));

        let summary = summarize_parameters(Some(&json!({
            "api_password": "s3cr3t",
            "cookieHeader": "sid=1",
            "long_label": "a".repeat(200),
            "items": [1, 2, 3],
            "nested": {"a": 1, "b": 2},
            "opaque": {"__nonjson__": "<bytes>"},
            "tab_id": 7,
        })));
        assert_eq!(summary["api_password"], "[redacted]");
        assert_eq!(summary["cookieHeader"], "[redacted]");
        assert_eq!(summary["long_label"].as_str().unwrap().chars().count(), 161);
        assert!(summary["long_label"].as_str().unwrap().ends_with('…'));
        assert_eq!(summary["items"], "[3 items]");
        assert_eq!(summary["nested"], "{2 fields}");
        assert_eq!(summary["opaque"], "<bytes>");
        assert_eq!(summary["tab_id"], 7);
    }
}
