//! First-party subscription meters over the existing exact outbound route.

use crate::resource_network::ResourceNetwork;
use http::StatusCode;
use reqwest::Url;
use std::time::Duration;
use tofu_front_host::routes::plan_quota_network::{
    PlanQuotaEndpoint, PlanQuotaFailure, PlanQuotaNetwork, PlanQuotaResult, ReadPlanKey,
};
use tofu_mcp::network::NetworkError;
use tofu_oauth::cloaking::{resolve_codex_client_identity_from_env, CLAUDE_USER_AGENT};
use tofu_oauth::providers::kimi_identity_headers;

const PLAN_QUOTA_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_PLAN_QUOTA_RESPONSE_BYTES: usize = 1024 * 1024;
const CREDENTIAL_UNAVAILABLE: &str = "plan quota credential unavailable";
const TOFU_VERSION: &str = include_str!("../../../VERSION");

enum QuotaAuthHeader {
    Bearer,
    Raw,
}

fn endpoint_url(endpoint: &PlanQuotaEndpoint<'_>) -> Url {
    let (base, query) = match endpoint {
        PlanQuotaEndpoint::OpenCodeGo => ("https://opencode.ai/inference/go/v1/usage", None),
        PlanQuotaEndpoint::CommandCodeIdentity => (
            "https://api.commandcode.ai/alpha/whoami",
            Some(("limits", "1")),
        ),
        PlanQuotaEndpoint::CommandCodeCredits { organization } => (
            "https://api.commandcode.ai/alpha/billing/credits",
            organization.map(|organization| ("orgId", organization)),
        ),
        PlanQuotaEndpoint::CodexUsage { .. } => {
            ("https://chatgpt.com/backend-api/wham/usage", None)
        }
        PlanQuotaEndpoint::ClaudeUsage => ("https://api.anthropic.com/api/oauth/usage", None),
        PlanQuotaEndpoint::KimiUsage => ("https://api.kimi.com/coding/v1/usages", None),
        PlanQuotaEndpoint::GlmCodingUsage => (
            "https://open.bigmodel.cn/api/monitor/usage/quota/limit",
            None,
        ),
    };
    let mut url = Url::parse(base).expect("first-party quota endpoint is a static URL");
    if let Some((key, value)) = query {
        url.query_pairs_mut().append_pair(key, value);
    }
    url
}

fn endpoint_request_spec(
    endpoint: &PlanQuotaEndpoint<'_>,
) -> (QuotaAuthHeader, Vec<(String, String)>) {
    match endpoint {
        PlanQuotaEndpoint::CodexUsage { account_id } => {
            let (_, user_agent) = resolve_codex_client_identity_from_env();
            let mut headers = vec![("User-Agent".to_owned(), user_agent)];
            if let Some(account_id) = account_id.map(str::trim).filter(|id| !id.is_empty()) {
                headers.push(("ChatGPT-Account-Id".to_owned(), account_id.to_owned()));
            }
            (QuotaAuthHeader::Bearer, headers)
        }
        PlanQuotaEndpoint::ClaudeUsage => (
            QuotaAuthHeader::Bearer,
            vec![
                ("anthropic-beta".to_owned(), "oauth-2025-04-20".to_owned()),
                ("User-Agent".to_owned(), CLAUDE_USER_AGENT.to_owned()),
            ],
        ),
        PlanQuotaEndpoint::KimiUsage => {
            let headers = kimi_identity_headers(TOFU_VERSION.trim(), "", "", "", "")
                .into_iter()
                .filter(|(k, _)| matches!(k.as_str(), "User-Agent" | "X-Msh-Platform"))
                .filter_map(|(k, v)| Some((k, v.as_str()?.to_owned())))
                .collect();
            (QuotaAuthHeader::Bearer, headers)
        }
        PlanQuotaEndpoint::GlmCodingUsage => (QuotaAuthHeader::Raw, Vec::new()),
        PlanQuotaEndpoint::OpenCodeGo
        | PlanQuotaEndpoint::CommandCodeIdentity
        | PlanQuotaEndpoint::CommandCodeCredits { .. } => (QuotaAuthHeader::Bearer, Vec::new()),
    }
}

impl PlanQuotaNetwork for ResourceNetwork {
    fn fetch<'a, 'key: 'a>(
        &'a self,
        owner: u64,
        endpoint: PlanQuotaEndpoint<'a>,
        authorize: &'a ReadPlanKey<'key>,
    ) -> PlanQuotaResult<'a> {
        Box::pin(async move {
            let client = self
                .subscription_client(owner)
                .ok_or(PlanQuotaFailure::NetworkFailed)?;
            let url = endpoint_url(&endpoint);
            let (auth_mode, extra_headers) = endpoint_request_spec(&endpoint);
            let mut response = client
                .send_authorized(
                    url.as_str(),
                    || async {
                        authorize()
                            .await
                            .ok_or_else(|| NetworkError::Authority(CREDENTIAL_UNAVAILABLE.into()))
                    },
                    |client, key| {
                        let mut req = client
                            .get(url.clone())
                            .timeout(PLAN_QUOTA_REQUEST_TIMEOUT)
                            .header("Accept", "application/json");
                        req = match auth_mode {
                            QuotaAuthHeader::Bearer => req.bearer_auth(key),
                            QuotaAuthHeader::Raw => req.header("Authorization", key),
                        };
                        for (name, value) in &extra_headers {
                            req = req.header(name.as_str(), value.as_str());
                        }
                        req
                    },
                )
                .await
                .map_err(|error| match error {
                    NetworkError::Authority(reason) if reason == CREDENTIAL_UNAVAILABLE => {
                        PlanQuotaFailure::CredentialUnavailable
                    }
                    _ => PlanQuotaFailure::NetworkFailed,
                })?;
            if response.status() != StatusCode::OK {
                return Err(PlanQuotaFailure::Http(response.status()));
            }
            let mut bytes = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|_| PlanQuotaFailure::NetworkFailed)?
            {
                if bytes.len().saturating_add(chunk.len()) > MAX_PLAN_QUOTA_RESPONSE_BYTES {
                    return Err(PlanQuotaFailure::ResponseTooLarge);
                }
                bytes.extend_from_slice(&chunk);
            }
            serde_json::from_slice(&bytes).map_err(|_| PlanQuotaFailure::InvalidResponse)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_code_organization_remains_a_query_value_on_the_first_party_url() {
        let url = endpoint_url(&PlanQuotaEndpoint::CommandCodeCredits {
            organization: Some("example?x=1&next=https://other.invalid/"),
        });
        assert_eq!(url.scheme(), "https");
        assert_eq!(url.host_str(), Some("api.commandcode.ai"));
        assert_eq!(url.path(), "/alpha/billing/credits");
        assert_eq!(url.query_pairs().count(), 1);
        assert_eq!(
            url.query_pairs().next().unwrap().1,
            "example?x=1&next=https://other.invalid/"
        );
    }

    #[test]
    fn first_party_quota_urls_and_headers_match_provider_contracts() {
        assert_eq!(
            endpoint_url(&PlanQuotaEndpoint::CodexUsage {
                account_id: Some("acct_1")
            })
            .as_str(),
            "https://chatgpt.com/backend-api/wham/usage"
        );
        let (_, codex_headers) = endpoint_request_spec(&PlanQuotaEndpoint::CodexUsage {
            account_id: Some("acct_1"),
        });
        assert!(codex_headers
            .iter()
            .any(|(k, v)| k == "ChatGPT-Account-Id" && v == "acct_1"));
        assert!(codex_headers.iter().any(|(k, _)| k == "User-Agent"));

        assert_eq!(
            endpoint_url(&PlanQuotaEndpoint::ClaudeUsage).as_str(),
            "https://api.anthropic.com/api/oauth/usage"
        );
        assert_eq!(
            endpoint_url(&PlanQuotaEndpoint::KimiUsage).as_str(),
            "https://api.kimi.com/coding/v1/usages"
        );
        assert_eq!(
            endpoint_url(&PlanQuotaEndpoint::GlmCodingUsage).as_str(),
            "https://open.bigmodel.cn/api/monitor/usage/quota/limit"
        );
    }
}
