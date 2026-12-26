//! Shared session-affinity header builder for direct and headless LLM routes.
//!
//! OpenCode Go requires a non-empty `x-opencode-session` header on every
//! request for routing and prompt caching (`HTTP 400: Request is missing
//! x-opencode-session and cannot be routed efficiently`). All front-host
//! chat, compatibility, translation, paper-pipeline, and headless-text callers
//! seal session affinity through [`apply_session_affinity_headers`].

use crate::routes::http_client::ResolvedProviderTarget;
use crate::routes::sha256_hex;

fn format_compat_session_uuid(seed: &str) -> String {
    let hex = sha256_hex(format!("tofu-compat-session:{seed}").as_bytes());
    let b = u8::from_str_radix(&hex[16..18], 16).unwrap_or(0);
    let variant = format!("{:02x}", (b & 0x3f) | 0x80);
    format!(
        "{}-{}-5{}-{}{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[13..16],
        variant,
        &hex[18..20],
        &hex[20..32]
    )
}

fn path_has_segment_prefix(path: &str, prefix: &str) -> bool {
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// True when `target` addresses OpenCode Go — either by provider ID
/// (`opencode_go`, `opencode-go`) or by an `opencode.ai` Go endpoint URL
/// (`/inference/go`, `/zen/go`, `/go`).
pub(crate) fn is_opencode_go_target(target: &ResolvedProviderTarget) -> bool {
    if target.provider_id.eq_ignore_ascii_case("opencode_go")
        || target.provider_id.eq_ignore_ascii_case("opencode-go")
    {
        return true;
    }
    let Ok(parsed) = url::Url::parse(target.base_url.trim()) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if !host.eq_ignore_ascii_case("opencode.ai") {
        return false;
    }
    let path = parsed.path().to_ascii_lowercase();
    path_has_segment_prefix(&path, "/inference/go")
        || path_has_segment_prefix(&path, "/zen/go")
        || path_has_segment_prefix(&path, "/go")
}

pub(crate) fn apply_session_affinity_headers(
    hdrs: &mut Vec<(String, String)>,
    target: &ResolvedProviderTarget,
    opencode_session: Option<&str>,
    mt_session_id: Option<&str>,
    user: Option<&str>,
) {
    // Drop blank/whitespace-only pre-existing session headers so they can never
    // mask synthesis or reach OpenCode Go empty.
    hdrs.retain(|(name, value)| {
        let is_session_hdr = name.eq_ignore_ascii_case("x-opencode-session")
            || name.eq_ignore_ascii_case("mt-session-id");
        !is_session_hdr || !value.trim().is_empty()
    });

    if let Some(session) = opencode_session.map(str::trim).filter(|s| !s.is_empty()) {
        if !hdrs
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("x-opencode-session"))
        {
            hdrs.push(("x-opencode-session".to_owned(), session.to_owned()));
        }
    }
    if let Some(session) = mt_session_id.map(str::trim).filter(|s| !s.is_empty()) {
        if !hdrs
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("mt-session-id"))
        {
            hdrs.push(("Mt-Session-Id".to_owned(), session.to_owned()));
        }
    }
    if is_opencode_go_target(target)
        && !hdrs
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("x-opencode-session"))
    {
        let fallback_seed = user
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{}:{}", target.provider_id, target.wire_model));
        hdrs.push((
            "x-opencode-session".to_owned(),
            format_compat_session_uuid(&fallback_seed),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(provider_id: &str, base_url: &str) -> ResolvedProviderTarget {
        ResolvedProviderTarget {
            model_id: "kimi-k3.2-flash".to_owned(),
            wire_model: "kimi-k3.2-flash".to_owned(),
            provider_id: provider_id.to_owned(),
            base_url: base_url.to_owned(),
            protocol: "openai".to_owned(),
            api_key: "sk-test".to_owned(),
            extra_headers: Vec::new(),
            paid_chat: None,
        }
    }

    #[test]
    fn seals_opencode_go_across_provider_ids_and_legacy_urls() {
        for (provider_id, base_url) in [
            ("opencode_go", "http://127.0.0.1:9/v1"),
            ("opencode-go", "http://127.0.0.1:9/v1"),
            ("custom_go", "https://opencode.ai/inference/go/openai/v1"),
            ("custom_go", "https://opencode.ai/zen/go/v1"),
            ("custom_go", "https://opencode.ai/go/v1"),
            ("custom_go", "https://OPENCODE.AI/inference/go/openai/v1"),
        ] {
            let t = target(provider_id, base_url);
            let mut hdrs = Vec::new();
            apply_session_affinity_headers(&mut hdrs, &t, None, None, Some("translate:1:default"));
            assert_eq!(
                hdrs.len(),
                1,
                "expected synthesized x-opencode-session for provider={provider_id} url={base_url}"
            );
            assert_eq!(hdrs[0].0, "x-opencode-session");
            assert_eq!(hdrs[0].1.len(), 36, "expected UUIDv5 format: {}", hdrs[0].1);
        }
    }

    #[test]
    fn replaces_blank_existing_header_and_preserves_explicit_header() {
        let t = target("opencode_go", "https://opencode.ai/inference/go/openai/v1");
        let mut hdrs = vec![
            ("X-OpenCode-Session".to_owned(), "   ".to_owned()),
            ("X-Custom".to_owned(), "keep".to_owned()),
        ];
        apply_session_affinity_headers(&mut hdrs, &t, None, None, Some("translate:1:t"));
        assert_eq!(hdrs.len(), 2);
        assert_eq!(hdrs[0], ("X-Custom".to_owned(), "keep".to_owned()));
        assert_eq!(hdrs[1].0, "x-opencode-session");
        assert!(!hdrs[1].1.trim().is_empty());

        let mut explicit = vec![("X-OpenCode-Session".to_owned(), "explicit-42".to_owned())];
        apply_session_affinity_headers(&mut explicit, &t, Some("ignored"), None, Some("seed"));
        assert_eq!(
            explicit,
            vec![("X-OpenCode-Session".to_owned(), "explicit-42".to_owned())]
        );
    }

    #[test]
    fn does_not_falsely_tag_unrelated_providers_or_paths() {
        for (provider_id, base_url) in [
            ("openai", "https://api.openai.com/v1"),
            ("custom", "https://opencode.ai/google/v1"),
            ("custom", "https://opencode.ai/v1"),
            ("custom", "https://not-opencode.ai/inference/go/openai/v1"),
        ] {
            let t = target(provider_id, base_url);
            let mut hdrs = Vec::new();
            apply_session_affinity_headers(&mut hdrs, &t, None, None, Some("translate:1:default"));
            assert!(
                hdrs.is_empty(),
                "must not synthesize x-opencode-session for provider={provider_id} url={base_url}"
            );
        }
    }
}
