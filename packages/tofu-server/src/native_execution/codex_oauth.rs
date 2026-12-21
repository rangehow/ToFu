use std::sync::Arc;

use http::StatusCode;
use serde_json::{json, Value};
use tofu_front_host::routes::execution::TaskExecutionFailure;

use super::personal_timer::*;
use super::*;

impl NativeExecution {
    pub(super) async fn post_codex_authorization(
        &self,
        owner: i64,
        endpoint: &'static str,
        content_type: &'static str,
        body: Vec<u8>,
    ) -> Result<(StatusCode, Value), StatusCode> {
        use tofu_front_host::routes::execution::MAX_AUXILIARY_RESPONSE_BYTES;

        let (storage, _) = self
            .compaction_storage
            .as_ref()
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        if u64::try_from(owner).ok() != Some(storage.owner_id()) {
            return Err(StatusCode::FORBIDDEN);
        }
        let client = self
            .outbound_network()
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
            .exact_client(Some("subscription".into()));
        // The Codex authorization endpoints use the existing 30-second request deadline.
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let mut response = client
                .send(endpoint, |client| {
                    client
                        .post(endpoint)
                        .header("Content-Type", content_type)
                        .header("Accept", "application/json")
                        .body(body.clone())
                })
                .await
                .map_err(|_| StatusCode::BAD_GATEWAY)?;
            let status = response.status();
            let mut bytes = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|_| StatusCode::BAD_GATEWAY)?
            {
                if bytes.len().saturating_add(chunk.len()) > MAX_AUXILIARY_RESPONSE_BYTES {
                    return Err(StatusCode::BAD_GATEWAY);
                }
                bytes.extend_from_slice(&chunk);
            }
            let payload = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            Ok((status, payload))
        })
        .await
        .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
    }

    pub(super) fn admit_direct_chat_impl(
        &self,
        request: tofu_front_host::routes::execution::DirectChatAdmission,
    ) -> Result<
        Box<dyn tofu_front_host::routes::execution::DirectChatSettlement>,
        TaskExecutionFailure,
    > {
        crate::direct_chat_billing::admit(
            self.compaction_storage
                .as_ref()
                .map(|(storage, _)| Arc::clone(storage)),
            request,
        )
    }

    pub(super) fn check_paid_timer_impl(
        &self,
        request: tofu_front_host::routes::execution::PaidTimerCheckRequest,
    ) -> Result<Value, TaskExecutionFailure> {
        let unavailable = || {
            TaskExecutionFailure::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "timer_readiness_unavailable",
                "Timer readiness unavailable",
                "The owned model transport is unavailable.",
            )
        };
        let (storage, config_dir) = self.compaction_storage.as_ref().ok_or_else(unavailable)?;
        let transport = self.compaction_transport().ok_or_else(unavailable)?;
        let circuit_breaker = Some(self.circuit_breaker());
        let oauth_manager = self.oauth_manager();
        if request.billing.wallet.is_empty() {
            return check_unbilled_personal_timer(
                storage,
                config_dir,
                request,
                transport,
                circuit_breaker,
                oauth_manager,
            );
        }
        crate::timer_model_check::check_with_resilience(
            storage,
            config_dir,
            request,
            transport,
            circuit_breaker,
            oauth_manager,
        )
    }

    pub(super) fn refresh_codex_token_impl(
        &self,
        owner: i64,
        form: Vec<u8>,
    ) -> tofu_front_host::routes::execution::CodexRefreshFuture<'_> {
        use tofu_oauth::providers::CODEX_TOKEN_URL;

        Box::pin(self.post_codex_authorization(
            owner,
            CODEX_TOKEN_URL,
            "application/x-www-form-urlencoded",
            form,
        ))
    }

    pub(super) fn codex_device_request_impl(
        &self,
        owner: i64,
        request: tofu_front_host::routes::execution::CodexDeviceRequest,
    ) -> tofu_front_host::routes::execution::CodexRefreshFuture<'_> {
        use tofu_front_host::routes::execution::CodexDeviceRequest;
        use tofu_oauth::providers::{
            CODEX_CLIENT_ID, CODEX_DEVICE_TOKEN_URL, CODEX_DEVICE_USERCODE_URL, CODEX_TOKEN_URL,
        };

        let (endpoint, content_type, body) = match request {
            CodexDeviceRequest::Start => (
                CODEX_DEVICE_USERCODE_URL,
                "application/json",
                json!({"client_id":CODEX_CLIENT_ID})
                    .to_string()
                    .into_bytes(),
            ),
            CodexDeviceRequest::Poll {
                device_auth_id,
                user_code,
            } => (
                CODEX_DEVICE_TOKEN_URL,
                "application/json",
                json!({"device_auth_id":device_auth_id,"user_code":user_code})
                    .to_string()
                    .into_bytes(),
            ),
            CodexDeviceRequest::Exchange { form } => {
                (CODEX_TOKEN_URL, "application/x-www-form-urlencoded", form)
            }
        };
        Box::pin(self.post_codex_authorization(owner, endpoint, content_type, body))
    }

    pub(super) fn oauth_token_exchange_impl(
        &self,
        owner: i64,
        request: tofu_front_host::routes::execution::OAuthTokenExchangeRequest,
    ) -> tofu_front_host::routes::execution::CodexRefreshFuture<'_> {
        use tofu_front_host::routes::execution::OAuthTokenExchangeRequest;
        use tofu_oauth::providers::{CLAUDE_TOKEN_URL, CODEX_TOKEN_URL};

        let (endpoint, content_type, body) = match request {
            OAuthTokenExchangeRequest::CodexForm { form } => {
                (CODEX_TOKEN_URL, "application/x-www-form-urlencoded", form)
            }
            OAuthTokenExchangeRequest::ClaudeJson { body } => {
                (CLAUDE_TOKEN_URL, "application/json", body)
            }
        };
        Box::pin(self.post_codex_authorization(owner, endpoint, content_type, body))
    }

    pub(super) fn send_codex_text_impl(
        &self,
        request: tofu_front_host::routes::execution::CodexTextRequest,
    ) -> tofu_front_host::routes::execution::CodexTextFuture<'_> {
        use tofu_front_host::routes::execution::{
            AUXILIARY_TIMEOUT_SECS, MAX_AUXILIARY_RESPONSE_BYTES,
        };
        use tofu_mcp::network::NetworkError;

        Box::pin(async move {
            let (storage, _) = self
                .compaction_storage
                .as_ref()
                .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
            if u64::try_from(request.owner).ok() != Some(storage.owner_id()) {
                return Err(StatusCode::FORBIDDEN);
            }
            let client = self
                .outbound_network()
                .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
                .exact_client(Some("subscription".into()));
            tokio::time::timeout(
                std::time::Duration::from_secs(AUXILIARY_TIMEOUT_SECS),
                async {
                    let mut response = client
                        .send_authorized(
                            &request.endpoint,
                            || async {
                                (request.authorize)().await.ok_or_else(|| {
                                    NetworkError::Authority(
                                        "Codex account authorization changed".into(),
                                    )
                                })
                            },
                            |client, headers| {
                                client
                                    .post(&request.endpoint)
                                    .headers(headers)
                                    .body(request.payload.clone())
                            },
                        )
                        .await
                        .map_err(|error| match error {
                            NetworkError::Authority(_) => StatusCode::SERVICE_UNAVAILABLE,
                            _ => StatusCode::BAD_GATEWAY,
                        })?;
                    match response.status().as_u16() {
                        200..=299 => {}
                        401 => return Err(StatusCode::UNAUTHORIZED),
                        402 => return Err(StatusCode::PAYMENT_REQUIRED),
                        429 => return Err(StatusCode::TOO_MANY_REQUESTS),
                        _ => return Err(StatusCode::BAD_GATEWAY),
                    }
                    let mut bytes = Vec::new();
                    while let Some(chunk) = response
                        .chunk()
                        .await
                        .map_err(|_| StatusCode::BAD_GATEWAY)?
                    {
                        if bytes.len().saturating_add(chunk.len()) > MAX_AUXILIARY_RESPONSE_BYTES {
                            return Err(StatusCode::BAD_GATEWAY);
                        }
                        bytes.extend_from_slice(&chunk);
                    }
                    Ok(bytes)
                },
            )
            .await
            .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
        })
    }
}
