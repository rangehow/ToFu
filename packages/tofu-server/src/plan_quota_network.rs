//! First-party subscription meters over the existing exact outbound route.

use crate::resource_network::ResourceNetwork;
use http::StatusCode;
use reqwest::Url;
use std::time::Duration;
use tofu_front_host::routes::plan_quota_network::{
    PlanQuotaEndpoint, PlanQuotaFailure, PlanQuotaNetwork, PlanQuotaResult, ReadPlanKey,
};
use tofu_mcp::network::NetworkError;

const PLAN_QUOTA_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_PLAN_QUOTA_RESPONSE_BYTES: usize = 1024 * 1024;
const CREDENTIAL_UNAVAILABLE: &str = "plan quota credential unavailable";

fn endpoint_url(endpoint: PlanQuotaEndpoint<'_>) -> Url {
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
    };
    let mut url = Url::parse(base).expect("first-party quota endpoint is a static URL");
    if let Some((key, value)) = query {
        url.query_pairs_mut().append_pair(key, value);
    }
    url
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
            let endpoint = endpoint_url(endpoint);
            let mut response = client
                .send_authorized(
                    endpoint.as_str(),
                    || async {
                        authorize()
                            .await
                            .ok_or_else(|| NetworkError::Authority(CREDENTIAL_UNAVAILABLE.into()))
                    },
                    |client, key| {
                        client
                            .get(endpoint.clone())
                            .timeout(PLAN_QUOTA_REQUEST_TIMEOUT)
                            .bearer_auth(key)
                            .header("Accept", "application/json")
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
        let url = endpoint_url(PlanQuotaEndpoint::CommandCodeCredits {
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
}
