//! Fixed first-party endpoints for the authenticated OAuth reachability diagnostic.

use std::{future::Future, pin::Pin};

use serde_json::{json, Value};

#[derive(Clone, Copy)]
pub enum OAuthEndpoint {
    ClaudeToken,
    ClaudeAuth,
    CodexToken,
    CodexAuth,
}

impl OAuthEndpoint {
    pub fn url(self) -> &'static str {
        match self {
            Self::ClaudeToken => "https://platform.claude.com/v1/oauth/token",
            Self::ClaudeAuth => "https://claude.ai/",
            Self::CodexToken => "https://auth.openai.com/oauth/token",
            Self::CodexAuth => "https://auth.openai.com/",
        }
    }
}

pub struct OAuthProbeReply {
    pub status: u16,
    pub location: Option<String>,
    pub body: Vec<u8>,
}

pub type OAuthProbeResult<'a> = Pin<Box<dyn Future<Output = Option<OAuthProbeReply>> + Send + 'a>>;

pub trait OAuthReachability: Send + Sync {
    fn probe(&self, owner: u64, endpoint: OAuthEndpoint) -> OAuthProbeResult<'_>;
}

pub(super) async fn probe(
    network: Option<&dyn OAuthReachability>,
    owner: u64,
    endpoint: OAuthEndpoint,
) -> Value {
    let reply = match network {
        Some(network) => network.probe(owner, endpoint).await,
        None => None,
    };
    let url = endpoint.url();
    let Some(reply) = reply else {
        return json!({
            "url": url,
            "status": null,
            "reachable": false,
            "blocked": false,
            "error": "OAuth endpoint is unreachable via the configured network",
        });
    };
    let location = reply.location.as_deref().unwrap_or_default();
    let body_prefix: String = String::from_utf8_lossy(&reply.body)
        .chars()
        .take(500)
        .collect();
    let blocked = (reply.status == 302 && location.contains("unavailable-in-region"))
        || body_prefix.contains("unsupported_country_region_territory");
    let detail: String = if reply.status == 302 {
        location
    } else {
        &body_prefix
    }
    .chars()
    .take(200)
    .collect();
    json!({
        "url": url,
        "status": reply.status,
        "reachable": !blocked,
        "blocked": blocked,
        "detail": detail,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture;

    impl OAuthReachability for Fixture {
        fn probe(&self, owner: u64, endpoint: OAuthEndpoint) -> OAuthProbeResult<'_> {
            assert_eq!(owner, 17);
            Box::pin(async move {
                let (status, location, body) = match endpoint {
                    OAuthEndpoint::ClaudeToken => (
                        302,
                        Some("https://claude.ai/unavailable-in-region".to_owned()),
                        Vec::new(),
                    ),
                    OAuthEndpoint::ClaudeAuth => (405, None, b"Method not allowed".to_vec()),
                    OAuthEndpoint::CodexToken => {
                        (403, None, b"unsupported_country_region_territory".to_vec())
                    }
                    OAuthEndpoint::CodexAuth => return None,
                };
                Some(OAuthProbeReply {
                    status,
                    location,
                    body,
                })
            })
        }
    }

    #[tokio::test]
    async fn separates_geo_blocks_from_normal_http_refusals_and_transport_failures() {
        let region = probe(Some(&Fixture), 17, OAuthEndpoint::ClaudeToken).await;
        assert_eq!(region["status"], 302);
        assert_eq!(region["blocked"], true);
        assert_eq!(region["reachable"], false);
        let normal = probe(Some(&Fixture), 17, OAuthEndpoint::ClaudeAuth).await;
        assert_eq!(normal["status"], 405);
        assert_eq!(normal["blocked"], false);
        assert_eq!(normal["reachable"], true);
        let country = probe(Some(&Fixture), 17, OAuthEndpoint::CodexToken).await;
        assert_eq!(country["status"], 403);
        assert_eq!(country["blocked"], true);
        let failed = probe(Some(&Fixture), 17, OAuthEndpoint::CodexAuth).await;
        assert_eq!(failed["status"], Value::Null);
        assert_eq!(failed["reachable"], false);
        assert!(failed["error"].is_string());
    }
}
