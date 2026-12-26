//! Incremental SSE/stream decoding, OpenAI billing observer, and StreamingWireProvider.

use super::*;

pub(in crate::engine) fn dispatch_delta(
    delta: IncrementalDelta,
    claude_tool_name_map: &HashMap<String, String>,
    on_item: &mut dyn FnMut(StreamItem),
    cancel: &CancelToken,
) {
    if cancel.is_cancelled() {
        return;
    }
    match delta {
        IncrementalDelta::Text(text) => {
            if !text.is_empty() {
                on_item(StreamItem::Text(text));
            }
        }
        IncrementalDelta::Thinking(thinking) => {
            if !thinking.is_empty() {
                on_item(StreamItem::Thinking(thinking));
            }
        }
        IncrementalDelta::ToolCall {
            id,
            name,
            arguments,
        } => {
            let restored_name = claude_tool_name_map.get(&name).cloned().unwrap_or(name);
            on_item(StreamItem::ToolCall(ToolCall {
                id,
                name: restored_name,
                arguments,
            }));
        }
    }
}

/// Incremental OpenAI Chat billing observer that feeds each `\n`/`\r\n`/`\r`-delimited
/// line directly into `tofu_contracts::direct_model_pricing::OpenAiChatUsage`
/// without buffering HTTP-200 raw SSE response bytes, bounded by `MAX_SSE_EVENT_BYTES`.
#[derive(Default)]
pub(in crate::engine) struct OpenAiBillingStreamObserver {
    pub(in crate::engine) utf8_pending: Vec<u8>,
    pub(in crate::engine) line_buf: String,
    pub(in crate::engine) pending_cr: bool,
    pub(in crate::engine) invalidated: bool,
    pub(in crate::engine) inner: tofu_contracts::direct_model_pricing::OpenAiChatUsage,
}

impl OpenAiBillingStreamObserver {
    pub(in crate::engine) fn feed_bytes(&mut self, bytes: &[u8]) {
        if self.invalidated || bytes.is_empty() {
            return;
        }
        let mut combined;
        let slice = if self.utf8_pending.is_empty() {
            bytes
        } else {
            combined = std::mem::take(&mut self.utf8_pending);
            combined.extend_from_slice(bytes);
            &combined
        };
        let mut cursor = slice;
        while !cursor.is_empty() {
            match std::str::from_utf8(cursor) {
                Ok(text) => {
                    self.feed_str(text);
                    cursor = &[];
                }
                Err(error) => {
                    let valid_len = error.valid_up_to();
                    if valid_len > 0 {
                        if let Ok(valid) = std::str::from_utf8(&cursor[..valid_len]) {
                            self.feed_str(valid);
                        }
                    }
                    match error.error_len() {
                        Some(_) => {
                            self.invalidated = true;
                            self.line_buf.clear();
                            return;
                        }
                        None => {
                            self.utf8_pending.extend_from_slice(&cursor[valid_len..]);
                            return;
                        }
                    }
                }
            }
        }
    }

    pub(in crate::engine) fn feed_str(&mut self, text: &str) {
        if self.invalidated || text.is_empty() {
            return;
        }
        let bytes = text.as_bytes();
        let mut pos = 0usize;
        if self.pending_cr {
            self.pending_cr = false;
            if bytes[0] == b'\n' {
                pos = 1;
            }
        }
        while pos < bytes.len() {
            match memchr::memchr2(b'\n', b'\r', &bytes[pos..]) {
                Some(rel) => {
                    let idx = pos + rel;
                    let seg = &text[pos..idx];
                    if self.line_buf.len().saturating_add(seg.len())
                        > crate::stream::MAX_SSE_EVENT_BYTES
                    {
                        self.invalidated = true;
                        self.line_buf.clear();
                        return;
                    }
                    if self.line_buf.is_empty() {
                        self.inner.observe(seg);
                    } else {
                        self.line_buf.push_str(seg);
                        self.inner.observe(self.line_buf.as_str());
                        self.line_buf.clear();
                    }
                    if bytes[idx] == b'\r' {
                        if idx + 1 < bytes.len() {
                            if bytes[idx + 1] == b'\n' {
                                pos = idx + 2;
                            } else {
                                pos = idx + 1;
                            }
                        } else {
                            self.pending_cr = true;
                            pos = idx + 1;
                        }
                    } else {
                        pos = idx + 1;
                    }
                }
                None => {
                    let rem = &text[pos..];
                    if self.line_buf.len().saturating_add(rem.len())
                        > crate::stream::MAX_SSE_EVENT_BYTES
                    {
                        self.invalidated = true;
                        self.line_buf.clear();
                        return;
                    }
                    self.line_buf.push_str(rem);
                    break;
                }
            }
        }
    }

    pub(in crate::engine) fn finish(mut self, terminal_reason: &str) -> Option<Value> {
        if self.invalidated || !self.utf8_pending.is_empty() {
            return None;
        }
        if !self.line_buf.is_empty() {
            self.inner.observe(self.line_buf.as_str());
            self.line_buf.clear();
        }
        self.inner.finish(terminal_reason)
    }
}

/// Incrementally read a streaming HTTP body, feeding arrived bytes directly into
/// the P4 [`StreamParser`] and emitting `StreamItem` deltas before upstream EOF.
///
/// HTTP 200 streaming responses do NOT buffer raw SSE bytes; verified billing
/// usage and `response_id` are captured incrementally during the single pass.
/// Non-200 error responses retain at most [`MAX_ERROR_BODY_BYTES`] bytes for
/// classification and stop reading immediately once the cap is reached.
pub fn stream_decode(
    request: &PreparedRequest,
    mut stream: StreamingHttpBody,
    trace_id: &str,
    on_item: &mut dyn FnMut(StreamItem),
    cancel: &CancelToken,
) -> ProviderReport {
    let status = stream.status;
    let mut buf = [0u8; 4096];

    if status != 200 {
        let mut body = Vec::new();
        let mut body_read_err: Option<String> = None;
        loop {
            if cancel.is_cancelled() {
                return ProviderReport {
                    outcome: ProviderOutcome::Cancelled {
                        partial_text: String::new(),
                    },
                    parsed: None,
                    response: TransportResponse {
                        status: Some(status),
                        body,
                        failure: Some(TransportFailure::Cancelled),
                    },
                    stream_evidence: None,
                };
            }
            let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(body.len());
            if remaining == 0 {
                break;
            }
            let max_read = buf.len().min(remaining);
            match stream.reader.read(&mut buf[..max_read]) {
                Ok(0) => break,
                Ok(n) => body.extend_from_slice(&buf[..n.min(max_read)]),
                Err(err) => {
                    if cancel.is_cancelled() {
                        return ProviderReport {
                            outcome: ProviderOutcome::Cancelled {
                                partial_text: String::new(),
                            },
                            parsed: None,
                            response: TransportResponse {
                                status: Some(status),
                                body,
                                failure: Some(TransportFailure::Cancelled),
                            },
                            stream_evidence: None,
                        };
                    }
                    // The provider already sent a non-200 HTTP status head
                    // (e.g. 502/503/429/400): delivery is known, not unknown.
                    // Classify the received HTTP status with whatever error
                    // body arrived instead of failing as `delivery_unknown`.
                    body_read_err = Some(err.to_string());
                    break;
                }
            }
        }
        drop(stream);
        let detail = if body.is_empty() {
            body_read_err.unwrap_or_default()
        } else {
            String::from_utf8_lossy(&body).into_owned()
        };
        return ProviderReport {
            outcome: classify_http_error_outcome(status, detail),
            parsed: None,
            response: TransportResponse {
                status: Some(status),
                body,
                failure: None,
            },
            stream_evidence: None,
        };
    }

    let mut parser = StreamParser::new(
        request.protocol,
        &request.model,
        Some(request.max_tokens),
        trace_id,
    );
    let mut openai_billing =
        (request.protocol == Protocol::OpenAi).then(OpenAiBillingStreamObserver::default);
    let mut stream_done = false;
    let mut feed_error: Option<canonical::Error> = None;

    let mut pending_text = String::new();
    let mut pending_thinking = String::new();
    let mut text_rep_detector = StreamingSuffixRepetitionDetector::new();
    let mut thinking_rep_detector = StreamingSuffixRepetitionDetector::new();
    let mut repetition_abort: Option<(&'static str, SuffixRepetitionHit)> = None;
    let flush_pending = |pending_text: &mut String,
                         pending_thinking: &mut String,
                         on_item: &mut dyn FnMut(StreamItem),
                         cancel: &CancelToken| {
        if !pending_thinking.is_empty() {
            let chunk = std::mem::take(pending_thinking);
            if !cancel.is_cancelled() {
                on_item(StreamItem::Thinking(chunk));
            }
        }
        if !pending_text.is_empty() {
            let chunk = std::mem::take(pending_text);
            if !cancel.is_cancelled() {
                on_item(StreamItem::Text(chunk));
            }
        }
    };

    loop {
        if cancel.is_cancelled() {
            let partial_text = parser.partial_text().to_owned();
            let response_id = parser.response_id().map(str::to_owned);
            if let Some(usage) = parser.partial_usage() {
                on_item(StreamItem::Usage(usage));
            }
            return ProviderReport {
                outcome: ProviderOutcome::Cancelled { partial_text },
                parsed: None,
                response: TransportResponse {
                    status: Some(status),
                    body: Vec::new(),
                    failure: Some(TransportFailure::Cancelled),
                },
                stream_evidence: Some(StreamEvidence {
                    response_id,
                    verified_openai_usage: None,
                    verified_anthropic_billing: None,
                }),
            };
        }
        match stream.reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if let Some(observer) = openai_billing.as_mut() {
                    observer.feed_bytes(&buf[..n]);
                }
                if stream_done {
                    parser.feed_trailing(&buf[..n]);
                    continue;
                }
                let feed_outcome = parser.feed(&buf[..n], &mut |delta| {
                    if cancel.is_cancelled() || repetition_abort.is_some() {
                        return;
                    }
                    match delta {
                        IncrementalDelta::Text(text) => {
                            if text.is_empty() {
                                return;
                            }
                            if let Some(hit) = text_rep_detector.feed(text.as_bytes()) {
                                repetition_abort = Some(("text", hit));
                                return;
                            }
                            if !pending_thinking.is_empty() {
                                let chunk = std::mem::take(&mut pending_thinking);
                                on_item(StreamItem::Thinking(chunk));
                            }
                            pending_text.push_str(&text);
                        }
                        IncrementalDelta::Thinking(thinking) => {
                            if thinking.is_empty() {
                                return;
                            }
                            if let Some(hit) = thinking_rep_detector.feed(thinking.as_bytes()) {
                                repetition_abort = Some(("thinking", hit));
                                return;
                            }
                            if !pending_text.is_empty() {
                                let chunk = std::mem::take(&mut pending_text);
                                on_item(StreamItem::Text(chunk));
                            }
                            pending_thinking.push_str(&thinking);
                        }
                        other => {
                            if matches!(other, IncrementalDelta::ToolCall { .. }) {
                                text_rep_detector.reset();
                                thinking_rep_detector.reset();
                            }
                            flush_pending(
                                &mut pending_text,
                                &mut pending_thinking,
                                on_item,
                                cancel,
                            );
                            dispatch_delta(other, &request.claude_tool_name_map, on_item, cancel);
                        }
                    }
                });
                if let Some((channel, hit)) = repetition_abort.take() {
                    let partial_text = parser.partial_text().to_owned();
                    let response_id = parser.response_id().map(str::to_owned);
                    if let Some(usage) = parser.partial_usage() {
                        on_item(StreamItem::Usage(usage));
                    }
                    drop(stream);
                    let detail = format!(
                        "{DEGENERATE_REPETITION_PREFIX}: channel={channel} period_bytes={} repetitions={} span_bytes={}",
                        hit.period_bytes, hit.repetitions, hit.span_bytes
                    );
                    return ProviderReport {
                        outcome: ProviderOutcome::Dropped {
                            partial_text,
                            detail: detail.clone(),
                        },
                        parsed: None,
                        response: TransportResponse {
                            status: Some(status),
                            body: Vec::new(),
                            failure: Some(TransportFailure::StreamAborted(detail)),
                        },
                        stream_evidence: Some(StreamEvidence {
                            response_id,
                            verified_openai_usage: None,
                            verified_anthropic_billing: None,
                        }),
                    };
                }
                flush_pending(&mut pending_text, &mut pending_thinking, on_item, cancel);
                match feed_outcome {
                    Ok(FeedResult::Continue) => {}
                    Ok(FeedResult::Done) => {
                        stream_done = true;
                    }
                    Ok(FeedResult::Raised(_)) => {
                        break;
                    }
                    Err(error) => {
                        feed_error = Some(error);
                        break;
                    }
                }
            }
            Err(err) => {
                if cancel.is_cancelled() {
                    let partial_text = parser.partial_text().to_owned();
                    let response_id = parser.response_id().map(str::to_owned);
                    if let Some(usage) = parser.partial_usage() {
                        on_item(StreamItem::Usage(usage));
                    }
                    return ProviderReport {
                        outcome: ProviderOutcome::Cancelled { partial_text },
                        parsed: None,
                        response: TransportResponse {
                            status: Some(status),
                            body: Vec::new(),
                            failure: Some(TransportFailure::Cancelled),
                        },
                        stream_evidence: Some(StreamEvidence {
                            response_id,
                            verified_openai_usage: None,
                            verified_anthropic_billing: None,
                        }),
                    };
                }
                if stream_done {
                    // The SSE stream already delivered its explicit completion
                    // frame (`[DONE]`, `response.completed`, or `message_stop`);
                    // a trailing transport close/EOF (e.g. peer closing without
                    // TLS close_notify) must not discard the completed reply.
                    break;
                }
                let partial_text = parser.partial_text().to_owned();
                let response_id = parser.response_id().map(str::to_owned);
                if let Some(usage) = parser.partial_usage() {
                    on_item(StreamItem::Usage(usage));
                }
                // HTTP 200 response headers already arrived: delivery is known,
                // and the stream aborted mid-flight (e.g., H2
                // `RST_STREAM(INTERNAL_ERROR)` or TLS/TCP reset). Emit a plain
                // `StreamAborted` drop (never `provider_delivery_unknown`) so
                // non-metered zero-output drops retry cleanly and partial-output
                // drops enter `Session` continuation/`premature_close` recovery.
                let detail = err.to_string();
                return ProviderReport {
                    outcome: ProviderOutcome::Dropped {
                        partial_text,
                        detail: detail.clone(),
                    },
                    parsed: None,
                    response: TransportResponse {
                        status: Some(status),
                        body: Vec::new(),
                        failure: Some(TransportFailure::StreamAborted(detail)),
                    },
                    stream_evidence: Some(StreamEvidence {
                        response_id,
                        verified_openai_usage: None,
                        verified_anthropic_billing: None,
                    }),
                };
            }
        }
    }

    if let Some(error) = feed_error {
        let detail = error.to_string();
        let response_id = parser.response_id().map(str::to_owned);
        return ProviderReport {
            outcome: ProviderOutcome::Internal { detail },
            parsed: Some(Err(error)),
            response: TransportResponse {
                status: Some(status),
                body: Vec::new(),
                failure: None,
            },
            stream_evidence: Some(StreamEvidence {
                response_id,
                verified_openai_usage: None,
                verified_anthropic_billing: None,
            }),
        };
    }
    if cancel.is_cancelled() {
        let partial_text = parser.partial_text().to_owned();
        let response_id = parser.response_id().map(str::to_owned);
        if let Some(usage) = parser.partial_usage() {
            on_item(StreamItem::Usage(usage));
        }
        return ProviderReport {
            outcome: ProviderOutcome::Cancelled { partial_text },
            parsed: None,
            response: TransportResponse {
                status: Some(status),
                body: Vec::new(),
                failure: Some(TransportFailure::Cancelled),
            },
            stream_evidence: Some(StreamEvidence {
                response_id,
                verified_openai_usage: None,
                verified_anthropic_billing: None,
            }),
        };
    }

    let (parsed, meta) = match parser.finish_with_meta(&mut |delta| {
        dispatch_delta(delta, &request.claude_tool_name_map, on_item, cancel)
    }) {
        Ok((outcome, meta)) => (Ok(outcome), meta),
        Err(err) => (Err(err), stream::StreamFinishMeta::default()),
    };
    let (partial_text, finished_usage) = match &parsed {
        Ok(StreamOutcome::Finished(done)) => (
            done.message
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            (!done.usage.is_empty()).then(|| Value::Object(done.usage.clone())),
        ),
        _ => (String::new(), None),
    };
    let outcome = if cancel.is_cancelled() {
        if let Some(usage) = finished_usage {
            on_item(StreamItem::Usage(usage));
        }
        ProviderOutcome::Cancelled { partial_text }
    } else {
        map_parsed_outcome(
            &parsed,
            partial_text,
            true,
            request.protocol,
            &request.claude_tool_name_map,
            request.responses_account_hint.as_deref(),
        )
    };
    let verified_openai_usage = match (&outcome, openai_billing) {
        (ProviderOutcome::Completed { finish_reason, .. }, Some(observer)) => {
            observer.finish(finish_reason)
        }
        _ => None,
    };
    ProviderReport {
        outcome,
        parsed: Some(parsed),
        response: TransportResponse {
            status: Some(status),
            body: Vec::new(),
            failure: None,
        },
        stream_evidence: Some(StreamEvidence {
            response_id: meta.response_id,
            verified_openai_usage,
            verified_anthropic_billing: meta.verified_anthropic_billing,
        }),
    }
}

/// True incremental streaming adapter implementing [`ProviderPort`].
/// Emits text and tool-call deltas to `on_item` as bytes arrive over the
/// transport, before upstream closes or pauses subsequent chunks.
pub struct StreamingWireProvider<'a, T> {
    /// The exact model admitted for this fixed route; no cross-provider fallback.
    pub model: &'a str,
    pub transport: T,
    pub options: RequestOptions<'a>,
    pub trace_id: String,
}

impl<T: StreamingTransportPort> StreamingWireProvider<'_, T> {
    pub fn exchange_streaming(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> canonical::Result<ProviderReport> {
        if request.model != self.model {
            return Err(canonical::Error::Unsupported(
                "fixed-route provider cannot dispatch another model".into(),
            ));
        }
        let prepared = prepare(request, &self.options)?;
        if cancel.is_cancelled() {
            return Ok(ProviderReport {
                outcome: ProviderOutcome::Cancelled {
                    partial_text: String::new(),
                },
                parsed: None,
                response: TransportResponse {
                    status: None,
                    body: Vec::new(),
                    failure: Some(TransportFailure::Cancelled),
                },
                stream_evidence: None,
            });
        }
        match self
            .transport
            .open_stream(&prepared.sealed, &self.trace_id, cancel)
        {
            Ok(stream) => Ok(stream_decode(
                &prepared,
                stream,
                &self.trace_id,
                on_item,
                cancel,
            )),
            Err(failure) => {
                let outcome = match &failure {
                    TransportFailure::Cancelled => ProviderOutcome::Cancelled {
                        partial_text: String::new(),
                    },
                    TransportFailure::NotDelivered(detail) => ProviderOutcome::Dropped {
                        partial_text: String::new(),
                        detail: detail.clone(),
                    },
                    TransportFailure::DeliveryUnknown(detail) => {
                        crate::engine::delivery_fence::dropped_outcome_delivery_unknown(
                            String::new(),
                            detail.clone(),
                        )
                    }
                    TransportFailure::StreamAborted(detail) => ProviderOutcome::Dropped {
                        partial_text: String::new(),
                        detail: detail.clone(),
                    },
                    TransportFailure::Internal(detail) => ProviderOutcome::Internal {
                        detail: detail.clone(),
                    },
                    TransportFailure::RouteUnavailable(reason) => {
                        ProviderOutcome::RouteUnavailable {
                            reason: reason.clone(),
                        }
                    }
                };
                Ok(ProviderReport {
                    outcome,
                    parsed: None,
                    response: TransportResponse {
                        status: None,
                        body: Vec::new(),
                        failure: Some(failure),
                    },
                    stream_evidence: None,
                })
            }
        }
    }
}

impl<T: StreamingTransportPort> ProviderPort for StreamingWireProvider<'_, T> {
    fn stream(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        match self.exchange_streaming(request, on_item, cancel) {
            Ok(report) => report.outcome,
            Err(error) => ProviderOutcome::Internal {
                detail: error.to_string(),
            },
        }
    }
}

impl<T: StreamingTransportPort + ?Sized> StreamingTransportPort for Arc<T> {
    fn allows_response_retry(&self) -> bool {
        (**self).allows_response_retry()
    }

    fn heal_geo_blocked(&self, url: &str) -> bool {
        (**self).heal_geo_blocked(url)
    }

    fn open_stream(
        &self,
        request: &SealedRequest,
        trace_id: &str,
        cancel: &CancelToken,
    ) -> Result<StreamingHttpBody, TransportFailure> {
        (**self).open_stream(request, trace_id, cancel)
    }
}
