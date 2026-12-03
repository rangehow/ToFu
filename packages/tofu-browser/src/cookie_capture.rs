//! Login-wall detection and cookie-capture helpers (`lib/browser/cookie_capture.py`).

use serde_json::Value;

use crate::url_util::{char_len, domain_matches, val_to_str, PyUrlSplit};

const SSO_HOST_MARKERS: &[&str] = &["sso", "passport", "login", "cas", "auth"];
const SSO_PATH_PREFIXES: &[&str] = &["/sso", "/login", "/signin", "/passport", "/auth"];
const LOGIN_TITLE_MARKERS: &[&str] = &["登录", "登陆", "log in", "login", "sign in"];

/// True when a fetch of `target_url` ended on a login/SSO page.
pub fn looks_like_login_wall(target_url: &str, final_url: &str, title: &str) -> bool {
    let (Ok(tp), Ok(fp)) = (PyUrlSplit::parse(target_url), PyUrlSplit::parse(final_url)) else {
        return false;
    };
    let t_host = tp
        .netloc
        .to_ascii_lowercase()
        .split(':')
        .next()
        .unwrap_or("")
        .to_owned();
    let f_host = fp
        .netloc
        .to_ascii_lowercase()
        .split(':')
        .next()
        .unwrap_or("")
        .to_owned();
    let f_path = fp.path.to_ascii_lowercase();
    if t_host.is_empty() || f_host.is_empty() {
        return false;
    }
    let title_l = title.to_lowercase();
    let login_surface = SSO_HOST_MARKERS.iter().any(|m| f_host.contains(m))
        || SSO_PATH_PREFIXES.iter().any(|p| f_path.starts_with(p))
        || LOGIN_TITLE_MARKERS.iter().any(|m| title_l.contains(m));
    if !login_surface {
        return false;
    }
    let left_family = !(domain_matches(&f_host, &t_host) || domain_matches(&t_host, &f_host));
    let same_host_login =
        f_host == t_host && SSO_PATH_PREFIXES.iter().any(|p| f_path.starts_with(p));
    left_family || same_host_login
}

pub fn evaluate_probe_result(url: &str, result: &Value) -> bool {
    let Some(map) = result.as_object() else {
        return false;
    };
    let final_url = val_to_str(map.get("url"));
    let title = val_to_str(map.get("title"));
    let walled = looks_like_login_wall(url, &final_url, &title);
    let text = val_to_str(map.get("text"));
    let html = val_to_str(map.get("html"));
    let body = if !text.is_empty() { text } else { html };
    !walled && char_len(&body) > 200
}

pub fn filter_cookie_rows(result: &Value) -> Vec<Value> {
    let Some(arr) = result.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .filter(|c| {
            c.as_object()
                .and_then(|m| m.get("name"))
                .is_some_and(|v| !val_to_str(Some(v)).is_empty())
        })
        .cloned()
        .collect()
}

pub fn is_cooldown_active(last_attempt: Option<f64>, now: f64, cooldown_s: f64) -> bool {
    match last_attempt {
        Some(ts) => now >= ts && now - ts < cooldown_s,
        None => false,
    }
}

pub fn is_auth_source_fresh(updated_at: Option<f64>, now: f64) -> bool {
    match updated_at {
        Some(ts) => now - ts < 3600.0,
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cooldown_and_freshness() {
        assert!(is_cooldown_active(Some(100.0), 500.0, 900.0));
        assert!(!is_cooldown_active(Some(100.0), 1000.0, 900.0));
        assert!(!is_cooldown_active(Some(500.0), 100.0, 900.0));
        assert!(is_auth_source_fresh(Some(1000.0), 2000.0));
        assert!(!is_auth_source_fresh(Some(1000.0), 5000.0));
    }

    #[test]
    fn test_login_wall_detection() {
        assert!(looks_like_login_wall(
            "https://wiki.company.test/doc/1",
            "https://sso.auth.test/login?next=wiki",
            "Sign In"
        ));
        assert!(!looks_like_login_wall(
            "https://docs.company.test/guide",
            "https://docs.company.test/guide",
            "How to log in"
        ));
        assert!(looks_like_login_wall(
            "https://app.company.test/home",
            "https://app.company.test/login",
            ""
        ));
    }
}
