//! Bearer credential selection, ported from `packages/tofu-front-rs/host/src/auth.rs`.
//!
//! Precedence is Bearer > `x-api-key` > `tofu_session` cookie > `token`
//! query. An explicit non-empty Bearer is definitive even when its token has
//! an unknown prefix: authentication must reject it rather than silently
//! selecting a weaker transport. Other transports accept only the existing
//! Tofu credential prefixes. This module only selects; it never validates.

use http::header::{AUTHORIZATION, COOKIE};
use http::HeaderMap;

pub const SESSION_COOKIE: &str = "tofu_session";
pub const TOKEN_PREFIXES: [&str; 2] = ["tofu_live_", "tofu_admin_"];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Source {
    Header,
    XApiKey,
    Cookie,
    Query,
    None,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Header => "header",
            Source::XApiKey => "x-api-key",
            Source::Cookie => "cookie",
            Source::Query => "query",
            Source::None => "none",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Candidate {
    pub token: String,
    pub source: Source,
}

impl Candidate {
    fn none() -> Self {
        Self {
            token: String::new(),
            source: Source::None,
        }
    }
}

/// Return `true` when `token` is safe to emit as a `Set-Cookie` cookie-value
/// (RFC 6265 §4.1.1 cookie-octet: visible ASCII excluding `;`, whitespace,
/// `,`, `"`, `\`, and CTLs).
pub fn is_valid_session_cookie_token(token: &str) -> bool {
    !token.is_empty()
        && token.bytes().all(|byte| {
            byte > 0x20
                && byte < 0x7f
                && byte != b';'
                && byte != b','
                && byte != b'"'
                && byte != b'\\'
        })
}

fn prefixed(token: &str) -> bool {
    TOKEN_PREFIXES
        .iter()
        .any(|prefix| token.starts_with(prefix))
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(COOKIE)?.to_str().ok()?;
    for part in raw.split(';') {
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        if key.trim() == name {
            return Some(value.trim().to_owned());
        }
    }
    None
}

/// Select one transport candidate. `query` is the raw query string, if any.
pub fn select_credential(headers: &HeaderMap, query: Option<&str>) -> Candidate {
    if let Some(value) = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    {
        if let Some((scheme, token)) = value.split_once(char::is_whitespace) {
            if scheme.eq_ignore_ascii_case("bearer") {
                let token = token.trim();
                if !token.is_empty() {
                    return Candidate {
                        token: token.to_owned(),
                        source: Source::Header,
                    };
                }
            }
        }
    }
    if let Some(value) = headers
        .get("x-api-key")
        .and_then(|value| value.to_str().ok())
    {
        let token = value.trim();
        if prefixed(token) {
            return Candidate {
                token: token.to_owned(),
                source: Source::XApiKey,
            };
        }
    }
    if let Some(token) = cookie_value(headers, SESSION_COOKIE) {
        if prefixed(&token) {
            return Candidate {
                token,
                source: Source::Cookie,
            };
        }
    }
    if let Some(query) = query {
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            if key == "token" {
                let token = value.trim().to_owned();
                if prefixed(&token) {
                    return Candidate {
                        token,
                        source: Source::Query,
                    };
                }
                break;
            }
        }
    }
    Candidate::none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::header::HeaderValue;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(
                http::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            );
        }
        map
    }

    #[test]
    fn bearer_wins_even_with_an_unknown_prefix() {
        let candidate = select_credential(
            &headers(&[
                ("authorization", "Bearer tofu_unknown"),
                ("x-api-key", "tofu_live_other"),
                ("cookie", "tofu_session=tofu_live_cookie"),
            ]),
            Some("token=tofu_live_query"),
        );
        assert_eq!(candidate.token, "tofu_unknown");
        assert_eq!(candidate.source, Source::Header);
    }

    #[test]
    fn empty_bearer_falls_through() {
        let candidate = select_credential(
            &headers(&[
                ("authorization", "Bearer   "),
                ("x-api-key", "tofu_admin_key"),
            ]),
            None,
        );
        assert_eq!(candidate.token, "tofu_admin_key");
        assert_eq!(candidate.source, Source::XApiKey);
    }

    #[test]
    fn cookie_then_query_only_accept_tofu_prefixes() {
        let cookie = select_credential(
            &headers(&[("cookie", "a=1; tofu_session=tofu_live_cookie; b=2")]),
            Some("token=tofu_live_query"),
        );
        assert_eq!(
            (cookie.token.as_str(), cookie.source),
            ("tofu_live_cookie", Source::Cookie)
        );
        let query = select_credential(&headers(&[]), Some("x=1&token=tofu_admin_query"));
        assert_eq!(
            (query.token.as_str(), query.source),
            ("tofu_admin_query", Source::Query)
        );
        assert_eq!(
            select_credential(&headers(&[]), Some("token=other")).source,
            Source::None
        );
        assert_eq!(
            select_credential(&headers(&[("cookie", "tofu_session=other")]), None).source,
            Source::None
        );
    }

    #[test]
    fn missing_transports_select_none() {
        assert_eq!(
            select_credential(&HeaderMap::new(), None),
            Candidate::none()
        );
    }

    #[test]
    fn session_cookie_token_validator_rejects_semicolons_whitespace_and_ctls() {
        assert!(is_valid_session_cookie_token("tofu_admin_0123456789abcdef"));
        assert!(is_valid_session_cookie_token("tofu_live_abc-123_XYZ.456"));
        for bad in [
            "",
            "tofu_admin_abc; Path=/evil",
            "tofu_admin_abc; Domain=evil.test",
            "tofu_admin_abc def",
            "tofu_admin_abc\r\nX-Injected: 1",
            "tofu_admin_abc\n",
            "tofu_admin_abc\0",
            "tofu_admin_\"quoted\"",
            "tofu_admin_back\\slash",
            "tofu_admin_comma,val",
            "tofu_admin_\x7f",
        ] {
            assert!(
                !is_valid_session_cookie_token(bad),
                "expected invalid cookie token: {bad:?}"
            );
        }
    }
}
