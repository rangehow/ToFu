//! Transport ports, failure classification, response decoding, and synchronous WireProvider.

use super::*;

/// The transport must retain bytes received before a failure and must observe
/// cancellation while blocked. It owns policy, deadlines and response framing;
/// ambiguous delivery/read failures must never cause a blind resend.
pub trait TransportPort: Send + Sync {
    fn exchange(
        &self,
        request: &SealedRequest,
        trace_id: &str,
        cancel: &CancelToken,
    ) -> TransportResponse;
}

/// Typed pre-dispatch outbound route availability failure.
///
/// Produced before any request byte is written, so it is distinct from
/// delivery-unknown transport failures and safe to retry without replaying a
/// delivered body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteAvailabilityFailure {
    /// No route is configured for this destination/scope.
    NotConfigured,
    /// Configured routes exist, but every candidate is currently unhealthy or
    /// quota-exhausted.
    AllUnhealthy,
    /// The route policy could not be evaluated.
    PolicyFailed(String),
}

impl RouteAvailabilityFailure {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::NotConfigured => "not_configured",
            Self::AllUnhealthy => "all_unhealthy",
            Self::PolicyFailed(_) => "policy_failed",
        }
    }

    pub fn retryable(&self) -> bool {
        true
    }

    pub fn detail(&self) -> String {
        match self {
            Self::NotConfigured => "No outbound network route is configured".into(),
            Self::AllUnhealthy => "All configured outbound network routes are unhealthy".into(),
            Self::PolicyFailed(detail) => {
                format!("Outbound network route policy could not be evaluated: {detail}")
            }
        }
    }
}

pub(in crate::engine) fn route_unavailable(reason: RouteAvailabilityFailure) -> TransportFailure {
    TransportFailure::RouteUnavailable(reason)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportFailure {
    /// The request was provably not delivered to the provider (no request bytes
    /// were sent, or the request body/END_STREAM was not completed). Safe to
    /// replay on a fresh connection because the upstream cannot have a complete
    /// request to process or bill.
    NotDelivered(String),
    /// The full request body was sent but no response head/output was observed.
    /// Delivery is unknown: the upstream may have received and charged the
    /// request. Automatic replay is forbidden; callers must surface the
    /// ambiguity instead of double-sending.
    DeliveryUnknown(String),
    /// HTTP response headers arrived (delivery is known), then reading the
    /// response stream failed mid-flight (for example HTTP/2
    /// `RST_STREAM(INTERNAL_ERROR)`, TLS unexpected EOF, or chunked body drop).
    /// Distinct from `DeliveryUnknown`: non-metered pre-first-token stream
    /// aborts can retry cleanly, while mid-output drops enter `Session`'s
    /// continuation-prefix / `premature_close` recovery without ever replaying
    /// inside `ResilientStreamingProvider`.
    StreamAborted(String),
    Cancelled,
    Internal(String),
    RouteUnavailable(RouteAvailabilityFailure),
}

impl TransportFailure {
    /// A request body was fully written but the response head was lost before
    /// any provider response bytes arrived. Delivery is unknown, so automatic
    /// replay is not safe (the upstream may have already processed/billed it).
    pub(in crate::engine) fn response_head_lost(detail: String) -> Self {
        Self::DeliveryUnknown(detail)
    }

    /// A request was provably not delivered (connect/proxy/TLS setup failed
    /// before any HTTP request body was sent, or the request body was not
    /// completed). Safe to replay on a fresh connection.
    pub(in crate::engine) fn not_delivered(detail: String) -> Self {
        Self::NotDelivered(detail)
    }

    /// Whether this failure is safe to replay automatically without risking a
    /// duplicate upstream execution/charge. Only provably-not-delivered
    /// transport failures qualify; unknown delivery never does.
    pub fn safe_to_replay_without_delivery(&self) -> bool {
        matches!(self, Self::NotDelivered(_))
    }

    pub fn detail(&self) -> &str {
        match self {
            Self::NotDelivered(detail)
            | Self::DeliveryUnknown(detail)
            | Self::StreamAborted(detail)
            | Self::Internal(detail) => detail,
            Self::Cancelled => "cancelled",
            Self::RouteUnavailable(reason) => match reason {
                RouteAvailabilityFailure::NotConfigured => {
                    "No outbound network route is configured"
                }
                RouteAvailabilityFailure::AllUnhealthy => {
                    "All configured outbound network routes are unhealthy"
                }
                RouteAvailabilityFailure::PolicyFailed(_) => {
                    "Outbound network route policy could not be evaluated"
                }
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TransportResponse {
    /// None means no response headers arrived.
    pub status: Option<u16>,
    pub body: Vec<u8>,
    pub failure: Option<TransportFailure>,
}

/// Single-pass streaming evidence captured without buffering HTTP-200 raw SSE bodies.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::engine) struct StreamEvidence {
    pub(in crate::engine) response_id: Option<String>,
    pub(in crate::engine) verified_openai_usage: Option<Value>,
    pub(in crate::engine) verified_anthropic_billing: Option<stream::VerifiedAnthropicBilling>,
}

/// Full evidence for hosts needing usage on failed/refused responses or exact
/// raised attributes (including learned limits). Not a credential-bearing request.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderReport {
    pub outcome: ProviderOutcome,
    pub parsed: Option<canonical::Result<StreamOutcome>>,
    pub response: TransportResponse,
    pub(in crate::engine) stream_evidence: Option<StreamEvidence>,
}

/// Rebuild the structured thinking state the stream parser recorded on the
/// finished message (Anthropic `thinking_signature`, Responses `encrypted_content`).
// The existing opaque reasoning sidecar survives checkpoint/recovery. A
// distinct tag prevents this ordered output from becoming an encrypted blob
// on other Responses accounts or a redacted_thinking block on Anthropic.
pub(in crate::engine) const PERSISTENT_OUTPUT: &str = "persistent-output:";
pub(in crate::engine) const TOOL_CALL_EXTRA: &str = "tool-call-extra:";
pub(in crate::engine) const GEMINI_SIGNATURE: &str = "gemini";

pub(in crate::engine) fn reasoning_from_finished(
    done: &stream::Finished,
    protocol: Protocol,
    responses_account_hint: Option<&str>,
) -> Vec<ReasoningBlock> {
    if let Some(output) = &done.responses_persistent_output {
        let account = responses_account_hint
            .filter(|s| !s.is_empty())
            .unwrap_or("responses");
        return vec![ReasoningBlock {
            provider_hint: Some(format!("{PERSISTENT_OUTPUT}{account}")),
            redacted_data: Some(output.to_string()),
            ..Default::default()
        }];
    }
    if !done.responses_reasoning_items.is_empty() {
        let hint = responses_account_hint
            .filter(|s| !s.is_empty())
            .unwrap_or("responses")
            .to_owned();
        let mut blocks = Vec::with_capacity(done.responses_reasoning_items.len());
        for item in &done.responses_reasoning_items {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let encrypted = obj
                .get("encrypted_content")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let Some(redacted_data) = encrypted else {
                continue;
            };
            let signature = obj
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let summary_text = obj
                .get("summary")
                .and_then(Value::as_array)
                .map(|parts| {
                    parts
                        .iter()
                        .filter_map(|p| p.get("text").and_then(Value::as_str))
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .filter(|s| !s.is_empty());
            blocks.push(ReasoningBlock {
                text: summary_text,
                signature,
                redacted_data: Some(redacted_data),
                provider_hint: Some(hint.clone()),
            });
        }
        if !blocks.is_empty() {
            return blocks;
        }
    }
    reasoning_from_finished_message(&done.message, protocol)
}

pub(in crate::engine) fn reasoning_from_finished_message(
    message: &serde_json::Map<String, Value>,
    protocol: Protocol,
) -> Vec<ReasoningBlock> {
    let text = message
        .get("reasoning_content")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    let message_signature = message
        .get("thinking_signature")
        .and_then(Value::as_str)
        .filter(|signature| !signature.is_empty())
        .map(str::to_owned);
    let redacted_data = message
        .get("redacted_thinking")
        .and_then(Value::as_str)
        .filter(|data| !data.is_empty())
        .map(str::to_owned);
    // Gemini thought signatures ride on individual tool calls
    // (`extra_content.google.thought_signature`). Tag the folded block with
    // `GEMINI_SIGNATURE` when the signature came from `extra_content` so
    // Anthropic failover never replays a Gemini signature as a Claude thinking
    // signature, and preserve per-call extras when multiple calls carry
    // `extra_content` so every call replays its own signature on Gemini /
    // Gemini-over-OpenAI.
    let mut extra_calls: Vec<(&str, &Value)> = Vec::new();
    let mut gemini_signature: Option<String> = None;
    let mut first_call_has_extra = false;
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        for (call_idx, call) in calls.iter().enumerate() {
            let Some(call_obj) = call.as_object() else {
                continue;
            };
            let Some(extra) = call_obj
                .get("extra_content")
                .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()))
            else {
                continue;
            };
            if call_idx == 0 {
                first_call_has_extra = true;
            }
            if gemini_signature.is_none() {
                gemini_signature = extra
                    .get("google")
                    .and_then(|g| g.get("thought_signature"))
                    .and_then(Value::as_str)
                    .filter(|sig| !sig.is_empty())
                    .map(str::to_owned);
            }
            if let Some(call_id) = call_obj
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                extra_calls.push((call_id, extra));
            }
        }
    }
    let from_gemini_extra = message_signature.is_none() && gemini_signature.is_some();
    let single_extra_matches_folded = extra_calls.len() == 1
        && first_call_has_extra
        && gemini_signature.is_some()
        && message_signature
            .as_deref()
            .is_none_or(|m| Some(m) == gemini_signature.as_deref())
        && extra_calls[0].1.as_object().is_some_and(|m| m.len() == 1);
    let signature = message_signature.or(gemini_signature);
    let is_gemini_signature =
        signature.is_some() && (from_gemini_extra || protocol == Protocol::Gemini);
    let mut blocks = Vec::new();
    if text.is_some() || signature.is_some() || redacted_data.is_some() {
        blocks.push(ReasoningBlock {
            text,
            signature,
            redacted_data,
            provider_hint: is_gemini_signature.then(|| GEMINI_SIGNATURE.to_owned()),
        });
    }
    if !extra_calls.is_empty() && !single_extra_matches_folded {
        for (call_id, extra) in extra_calls {
            blocks.push(ReasoningBlock {
                text: None,
                signature: None,
                redacted_data: Some(extra.to_string()),
                provider_hint: Some(format!("{TOOL_CALL_EXTRA}{call_id}")),
            });
        }
    }
    blocks
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::engine) enum FinishReasonAction {
    /// Normal completion mapped to canonical engine finish reason (`"stop"`,
    /// `"tool_calls"`, or `"length"`).
    Complete(&'static str),
    /// Provider halted because the request/response exceeded context capacity.
    ContextOverflow,
    /// Provider refused or safety-filtered the output.
    ContentFilter,
    /// Provider closed the stream with an abnormal/interrupted upstream status
    /// (e.g. DeepSeek `insufficient_system_resource`, gateway `error`/`abort`,
    /// or vLLM repetition-detection `repetition`).
    AbnormalDrop,
    /// Unrecognized finish reason outside the engine contract.
    Unsupported,
}

pub(in crate::engine) fn classify_finish_reason(raw: &str) -> FinishReasonAction {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return FinishReasonAction::Unsupported;
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "stop" | "end_turn" | "stop_sequence" | "pause_turn" | "eos" | "completed" => {
            FinishReasonAction::Complete("stop")
        }
        "tool_calls" | "tool_use" | "function_call" => FinishReasonAction::Complete("tool_calls"),
        "length" | "max_tokens" | "max_output_tokens" => FinishReasonAction::Complete("length"),
        "model_context_window_exceeded" | "context_length_exceeded" | "context_limit" => {
            FinishReasonAction::ContextOverflow
        }
        "content_filter"
        | "refusal"
        | "sensitive"
        | "safety"
        | "recitation"
        | "blocklist"
        | "prohibited_content"
        | "spii"
        | "image_safety"
        | "image_prohibited_content"
        | "image_recitation" => FinishReasonAction::ContentFilter,
        "insufficient_system_resource"
        | "error"
        | "network_error"
        | "server_error"
        | "internal_error"
        | "upstream_error"
        | "overloaded"
        | "timeout"
        | "timed_out"
        | "abort"
        | "aborted"
        | "cancelled"
        | "canceled"
        | "failed"
        | "incomplete"
        | "unknown"
        | "other"
        | "malformed_function_call"
        | "unexpected_tool_call"
        | "too_many_tool_calls"
        | "language"
        | "no_image"
        | "image_other"
        | "repetition" => FinishReasonAction::AbnormalDrop,
        _ => FinishReasonAction::Unsupported,
    }
}

/// Bounded, key-only description of a finished message the engine cannot
/// replay losslessly. Names the offending finish reason, message keys and
/// per-call keys so the settlement log identifies the drifted field instead
/// of repeating one opaque string for three distinct gates.
pub(in crate::engine) fn replay_refusal_detail(done: &stream::Finished) -> String {
    let finish_reason: String = done
        .finish_reason()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(64)
        .collect();
    let mut detail = format!("unsupported engine replay metadata: finish_reason={finish_reason}");
    let message_keys: Vec<&str> = done.message.keys().map(String::as_str).collect();
    detail.push_str(&format!(" message_keys=[{}]", message_keys.join(",")));
    if let Some(calls) = done.message.get("tool_calls").and_then(Value::as_array) {
        let mut call_keys: Vec<&str> = Vec::new();
        for call in calls {
            if let Some(map) = call.as_object() {
                let bad: Vec<&str> = map
                    .keys()
                    .map(String::as_str)
                    .filter(|key| {
                        !matches!(
                            *key,
                            "id" | "type" | "function" | "extra_content" | "caller"
                        )
                    })
                    .collect();
                if !bad.is_empty() {
                    call_keys.extend(bad);
                    break;
                }
            }
        }
        if !call_keys.is_empty() {
            detail.push_str(&format!(" tool_call_keys=[{}]", call_keys.join(",")));
        }
    }
    detail
}

pub(in crate::engine) fn classify_http_error_outcome(
    status: u16,
    detail: String,
) -> ProviderOutcome {
    if status == 413 || (status == 400 && stream::errors::is_prompt_too_long_message(&detail)) {
        return ProviderOutcome::ContextOverflow { detail };
    }
    ProviderOutcome::HttpError {
        status,
        partial_text: String::new(),
        detail,
    }
}

pub(in crate::engine) fn map_parsed_outcome(
    parsed: &canonical::Result<StreamOutcome>,
    partial_text: String,
    allow_thinking_projection: bool,
    protocol: Protocol,
    claude_tool_name_map: &HashMap<String, String>,
    responses_account_hint: Option<&str>,
) -> ProviderOutcome {
    match parsed {
        Err(error) => ProviderOutcome::Internal {
            detail: error.to_string(),
        },
        Ok(StreamOutcome::Raised(raised)) => {
            let raised_json = raised.to_json();
            let detail = raised_json.to_string();
            if raised.class == "PromptTooLongError" {
                return ProviderOutcome::ContextOverflow { detail };
            }
            if raised.class == "ContentFilterError" {
                return ProviderOutcome::HttpError {
                    status: 450,
                    partial_text,
                    detail,
                };
            }
            if raised.class == "ModelRefusalError" {
                return ProviderOutcome::ContentFilter {
                    partial_text,
                    detail,
                };
            }
            let explicit_status = raised
                .status_code
                .and_then(|status| u16::try_from(status).ok())
                .filter(|&s| s >= 400);
            if let Some(status) = explicit_status {
                return ProviderOutcome::HttpError {
                    status,
                    detail,
                    partial_text,
                };
            }
            // SSE error frames that carry `status_code: None` or `Some(0)` (e.g.
            // `RateLimitError`, `ProviderStreamError`, `ModelRouteMissingError`)
            // must flow through the single supply classifier rather than dropping
            // into `ProviderOutcome::Internal` and aborting failover.
            let route = tofu_model_routing::resilience::RouteIdentity::default();
            let verdict = tofu_model_routing::resilience::classify_supply_signal(
                &tofu_model_routing::resilience::RawFailureSignal {
                    source: tofu_model_routing::resilience::ObservationSource::LiveSse,
                    http_status: None,
                    headers: &[],
                    error_code: Some(raised.class),
                    body_or_detail: &detail,
                    route: &route,
                    now_ms: current_unix_ms(),
                    oauth_refresh_exhausted: false,
                },
            );
            match verdict.class {
                tofu_model_routing::resilience::FailureClass::ContextOverflow => {
                    ProviderOutcome::ContextOverflow { detail }
                }
                tofu_model_routing::resilience::FailureClass::ContentPolicy => {
                    ProviderOutcome::ContentFilter {
                        partial_text,
                        detail,
                    }
                }
                _ if matches!(
                    raised.class,
                    "RateLimitError"
                        | "ModelRouteUnavailableError"
                        | "ModelRouteMissingError"
                        | "RetryableAPIError"
                        | "PermissionError_"
                        | "BadRequestError"
                        | "ProviderStreamError"
                ) || verdict.class.marks_supply_unhealthy() =>
                {
                    ProviderOutcome::HttpError {
                        status: verdict.synthesized_http_status(None),
                        detail,
                        partial_text,
                    }
                }
                _ => ProviderOutcome::Internal { detail },
            }
        }
        Ok(StreamOutcome::Finished(done)) if done.state != "provider_finished" => {
            ProviderOutcome::Dropped {
                partial_text,
                detail: format!(
                    "{} (malformed frames: {})",
                    done.state, done.malformed_frame_count
                ),
            }
        }
        Ok(StreamOutcome::Finished(done)) if done.is_model_refusal() => {
            ProviderOutcome::ContentFilter {
                partial_text,
                detail: done
                    .model_refusal
                    .as_ref()
                    .map(Value::to_string)
                    .unwrap_or_else(|| "content_filter".into()),
            }
        }
        Ok(StreamOutcome::Finished(done)) => {
            let raw_finish = done.finish_reason();
            let finish_action = classify_finish_reason(raw_finish);
            match finish_action {
                FinishReasonAction::ContextOverflow => {
                    return ProviderOutcome::ContextOverflow {
                        detail: format!("provider stopped with finish_reason={raw_finish}"),
                    };
                }
                FinishReasonAction::ContentFilter => {
                    return ProviderOutcome::ContentFilter {
                        partial_text,
                        detail: done
                            .model_refusal
                            .as_ref()
                            .map(Value::to_string)
                            .unwrap_or_else(|| raw_finish.to_owned()),
                    };
                }
                FinishReasonAction::AbnormalDrop => {
                    return ProviderOutcome::Dropped {
                        partial_text,
                        detail: format!(
                            "provider stream terminated abnormally (finish_reason={raw_finish})"
                        ),
                    };
                }
                FinishReasonAction::Complete(_) | FinishReasonAction::Unsupported => {}
            }
            let calls = done.message.get("tool_calls").and_then(Value::as_array);
            let tool_calls: Vec<ToolCall> = calls
                .into_iter()
                .flatten()
                .map(|call| {
                    let wire_name = call["function"]["name"].as_str().unwrap_or("");
                    let name = claude_tool_name_map
                        .get(wire_name)
                        .map(String::as_str)
                        .unwrap_or(wire_name)
                        .to_owned();
                    ToolCall {
                        id: call["id"].as_str().unwrap_or("").to_owned(),
                        name,
                        arguments: call["function"]["arguments"]
                            .as_str()
                            .unwrap_or("")
                            .to_owned(),
                    }
                })
                .collect();
            // Buffered `decode` rejects provider-private reasoning metadata because
            // engine `Message` does not replay it; incremental `stream_decode`
            // projects thinking live through `StreamItem::Thinking` so reasoning
            // models (Anthropic thinking, OpenAI Responses reasoning, Chat reasoning)
            // complete cleanly. Per-call wire fields the parser already converges
            // (`extra_content` thought signatures, `caller`) are replayable by
            // construction: every protocol encoder projects `id`/`name`/
            // `arguments` and drops or re-reads them, so they never refuse.
            let key_allowed = |key: &str| {
                matches!(key, "role" | "content" | "tool_calls")
                    || (allow_thinking_projection
                        && matches!(
                            key,
                            "reasoning_content" | "thinking_signature" | "redacted_thinking"
                        ))
            };
            if matches!(finish_action, FinishReasonAction::Unsupported)
                || done.message.keys().any(|key| !key_allowed(key.as_str()))
                || calls.into_iter().flatten().any(|call| {
                    call.as_object().is_some_and(|map| {
                        map.keys().any(|key| {
                            !matches!(
                                key.as_str(),
                                "id" | "type" | "function" | "extra_content" | "caller"
                            )
                        })
                    })
                })
            {
                ProviderOutcome::Internal {
                    detail: replay_refusal_detail(done),
                }
            } else {
                let FinishReasonAction::Complete(canonical_finish) = finish_action else {
                    return ProviderOutcome::Internal {
                        detail: replay_refusal_detail(done),
                    };
                };
                if canonical_finish == "tool_calls" && tool_calls.is_empty() {
                    return ProviderOutcome::Dropped {
                        partial_text,
                        detail: format!("tool_payload_missing (finish_reason={raw_finish})"),
                    };
                }
                ProviderOutcome::Completed {
                    text: partial_text,
                    tool_calls,
                    finish_reason: canonical_finish.to_owned(),
                    usage: Value::Object(done.usage.clone()),
                    reasoning_blocks: reasoning_from_finished(
                        done,
                        protocol,
                        responses_account_hint,
                    ),
                }
            }
        }
    }
}

pub fn decode(
    request: &PreparedRequest,
    response: TransportResponse,
    trace_id: &str,
) -> ProviderReport {
    let parsed = (response.status == Some(200)).then(|| {
        stream::parse_request(
            request.protocol,
            &request.model,
            Some(request.max_tokens),
            trace_id,
            &response.body,
        )
    });
    let partial_text = match &parsed {
        Some(Ok(StreamOutcome::Finished(done))) => done
            .message
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        _ => String::new(),
    };
    let outcome = match &response.failure {
        Some(TransportFailure::Cancelled) => ProviderOutcome::Cancelled { partial_text },
        Some(TransportFailure::NotDelivered(detail)) => ProviderOutcome::Dropped {
            partial_text,
            detail: detail.clone(),
        },
        Some(TransportFailure::DeliveryUnknown(detail)) => {
            crate::engine::delivery_fence::dropped_outcome_delivery_unknown(
                partial_text,
                detail.clone(),
            )
        }
        Some(TransportFailure::StreamAborted(detail)) => ProviderOutcome::Dropped {
            partial_text,
            detail: detail.clone(),
        },
        Some(TransportFailure::Internal(detail)) => ProviderOutcome::Internal {
            detail: detail.clone(),
        },
        Some(TransportFailure::RouteUnavailable(reason)) => ProviderOutcome::RouteUnavailable {
            reason: reason.clone(),
        },
        None => match response.status {
            Some(status) if status != 200 => classify_http_error_outcome(
                status,
                String::from_utf8_lossy(&response.body).into_owned(),
            ),
            None => ProviderOutcome::Internal {
                detail: "transport returned neither status nor failure".into(),
            },
            Some(_) => map_parsed_outcome(
                parsed.as_ref().expect("200 response parsed"),
                partial_text,
                false,
                request.protocol,
                &request.claude_tool_name_map,
                request.responses_account_hint.as_deref(),
            ),
        },
    };
    ProviderReport {
        outcome,
        parsed,
        response,
        stream_evidence: None,
    }
}

/// Buffered adapter; the host supplies a request-scoped trace identity.
/// Use `exchange` when the full parser report is needed, not just engine policy.
pub struct WireProvider<'a, T> {
    /// The exact model admitted for this fixed route; no cross-provider fallback.
    pub model: &'a str,
    pub transport: T,
    pub options: RequestOptions<'a>,
    pub trace_id: String,
}

impl<T: TransportPort> WireProvider<'_, T> {
    pub fn exchange(
        &self,
        request: &ProviderRequest,
        cancel: &CancelToken,
    ) -> canonical::Result<ProviderReport> {
        if request.model != self.model {
            return Err(canonical::Error::Unsupported(
                "fixed-route provider cannot dispatch another model".into(),
            ));
        }
        let prepared = prepare(request, &self.options)?;
        let response = if cancel.is_cancelled() {
            TransportResponse {
                status: None,
                body: Vec::new(),
                failure: Some(TransportFailure::Cancelled),
            }
        } else {
            self.transport
                .exchange(&prepared.sealed, &self.trace_id, cancel)
        };
        let mut report = decode(&prepared, response, &self.trace_id);
        if cancel.is_cancelled() {
            let partial_text = match &report.parsed {
                Some(Ok(StreamOutcome::Finished(done))) => done
                    .message
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                _ => String::new(),
            };
            report.outcome = ProviderOutcome::Cancelled { partial_text };
        }
        Ok(report)
    }
}

impl<T: TransportPort> ProviderPort for WireProvider<'_, T> {
    fn stream(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        let report = match self.exchange(request, cancel) {
            Ok(report) => report,
            Err(error) => {
                return ProviderOutcome::Internal {
                    detail: error.to_string(),
                }
            }
        };
        if let ProviderOutcome::Completed {
            text, tool_calls, ..
        } = &report.outcome
        {
            if !text.is_empty() {
                on_item(StreamItem::Text(text.clone()));
            }
            for call in tool_calls {
                if cancel.is_cancelled() {
                    return ProviderOutcome::Cancelled {
                        partial_text: text.clone(),
                    };
                }
                on_item(StreamItem::ToolCall(call.clone()));
            }
            if cancel.is_cancelled() {
                return ProviderOutcome::Cancelled {
                    partial_text: text.clone(),
                };
            }
        }
        report.outcome
    }
}
