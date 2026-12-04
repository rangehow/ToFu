//! Provider verification for native GitHub Settings. Only read requests leave the host.

use std::collections::HashSet;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tofu_channels_router::channels::github;

use super::NetworkClient;

pub(crate) async fn prepare(
    network: &NetworkClient,
    params: &Value,
) -> Result<Value, &'static str> {
    let mut plan = params.get("plan").cloned().ok_or("invalid_update")?;
    let api_base =
        github::normalize_api_base_url(plan.get("api_base")).map_err(|_| "invalid_update")?;
    let base = reqwest::Url::parse(&api_base).map_err(|_| "invalid_update")?;
    let token = params["token"]
        .as_str()
        .filter(|token| {
            !token.is_empty()
                && token.chars().count() <= 255
                && !token.contains(char::is_whitespace)
        })
        .ok_or("invalid_update")?;
    let timeout = Duration::from_millis(github::account_probe_request_timeout_ms());
    let verified = tokio::time::timeout(timeout * 2, async {
        let identity = get(network, &base, "/user", token, timeout, "github_unavailable").await?;
        let identity_date = date_ms(&identity);
        let body: Value = identity.json().await.map_err(|_| "identity_unavailable")?;
        let uid = body["id"].as_u64().filter(|uid| *uid != 0).ok_or("identity_unavailable")?;
        let login = body["login"].as_str().filter(|login| !login.is_empty()).ok_or("identity_unavailable")?;
        let notifications = get(network, &base, "/notifications?per_page=1", token, timeout, "token_unsupported").await?;
        let interval = notifications.headers().get("x-poll-interval").and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<i64>().ok()).filter(|interval| *interval > 0);
        Ok::<_, &'static str>(json!({
            "identity": {"uid": uid.to_string(), "mis": login, "name": body["name"].as_str().unwrap_or("")},
            "pollIntervalS": interval,
            "serverNowMs": date_ms(&notifications).or(identity_date),
        }))
    }).await.map_err(|_| "github_unavailable")??;
    plan["api_base"] = json!(api_base);
    plan["probed"] = verified;
    let credential = plan["credential"].as_object_mut().ok_or("invalid_update")?;
    credential.insert(
        "verifiedFingerprint".into(),
        json!(github::token_fingerprint(token)),
    );
    github::apply_github_account_update(&plan).map_err(|_| "invalid_update")
}

async fn get(
    network: &NetworkClient,
    base: &reqwest::Url,
    path: &str,
    token: &str,
    timeout: Duration,
    failure: &'static str,
) -> Result<reqwest::Response, &'static str> {
    let url = format!("{}{path}", base.as_str().trim_end_matches('/'));
    let mut url = reqwest::Url::parse(&url).map_err(|_| "invalid_update")?;
    let mut seen = HashSet::new();
    while seen.insert(url.clone()) {
        if url.origin() != base.origin() || !url.username().is_empty() || url.password().is_some() {
            return Err("github_unavailable");
        }
        let response = network
            .send(url.as_str(), |client| {
                client
                    .get(url.clone())
                    .timeout(timeout)
                    .header("Accept", "application/vnd.github+json")
                    .header("X-GitHub-Api-Version", github::api_version())
                    .header("User-Agent", "ToFu")
                    .bearer_auth(token)
            })
            .await
            .map_err(|_| "github_unavailable")?;
        let status = response.status().as_u16();
        match status {
            200 | 201 | 204 | 304 => return Ok(response),
            301 | 302 | 303 | 307 | 308 => {
                let location = response
                    .headers()
                    .get("location")
                    .and_then(|value| value.to_str().ok())
                    .filter(|value| !value.is_empty())
                    .ok_or("github_unavailable")?;
                url = url.join(location).map_err(|_| "github_unavailable")?;
            }
            401 => return Err("auth_failed"),
            403 | 429 => {
                let header = |name| {
                    response
                        .headers()
                        .get(name)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("")
                };
                let retry = header("retry-after").to_owned();
                let remaining = header("x-ratelimit-remaining").to_owned();
                let reset = header("x-ratelimit-reset").to_owned();
                let date = date_ms(&response);
                let payload: Value = response.json().await.unwrap_or(Value::Null);
                let message = payload["message"].as_str().unwrap_or("");
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as i64;
                if github::rate_limit_resume_ms(
                    status.into(),
                    &retry,
                    &remaining,
                    &reset,
                    date,
                    message,
                    now,
                )
                .is_some()
                {
                    return Err("rate_limited");
                }
                return Err(failure);
            }
            _ => return Err(failure),
        }
    }
    Err("github_unavailable")
}

fn date_ms(response: &reqwest::Response) -> Option<i64> {
    github::http_date_ms(response.headers().get("date")?.to_str().ok()?)
}
