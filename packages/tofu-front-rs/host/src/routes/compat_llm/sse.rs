//! Relay provider events through the OpenAI and Anthropic compatibility routes.

use crate::llm_wire::sse_framer::{SseEvent, SseFramer, MAX_SSE_EVENT_BYTES};
use bytes::Bytes;
use http::StatusCode;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use super::{anthropic_error_body, openai_error_body};
use crate::routes::http_client::stream_post_lines;
use crate::routes::llm_live::provider_stream_failure;
use crate::routes::now_seconds;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Dialect {
    OpenAi,
    Anthropic,
}

impl Dialect {
    pub(super) fn from_provider(protocol: &str) -> Self {
        if protocol == "anthropic" {
            Self::Anthropic
        } else {
            Self::OpenAi
        }
    }
}

fn encode_event(event: &SseEvent) -> Bytes {
    let mut wire = String::new();
    if !event.event.is_empty() {
        wire.push_str(&format!("event: {}\n", event.event));
    }
    if !event.event_id.is_empty() {
        wire.push_str(&format!("id: {}\n", event.event_id));
    }
    if let Some(retry) = event.retry_ms {
        wire.push_str(&format!("retry: {retry}\n"));
    }
    for line in event.data.split('\n') {
        wire.push_str(&format!("data: {line}\n"));
    }
    wire.push('\n');
    Bytes::from(wire)
}

fn data_frame(event: Option<&str>, payload: &Value) -> Bytes {
    match event {
        Some(event) => Bytes::from(format!("event: {event}\ndata: {payload}\n\n")),
        None => Bytes::from(format!("data: {payload}\n\n")),
    }
}

fn stream_error(client: Dialect, detail: &str) -> Bytes {
    match client {
        Dialect::OpenAi => data_frame(
            None,
            &openai_error_body(StatusCode::BAD_GATEWAY, "upstream_error", detail),
        ),
        Dialect::Anthropic => data_frame(Some("error"), &anthropic_error_body("api_error", detail)),
    }
}

fn cross_protocol_delta(provider: Dialect, value: &Value, id: &str, model: &str) -> Option<Bytes> {
    match provider {
        Dialect::Anthropic => {
            let text = (value["type"] == "content_block_delta")
                .then(|| value["delta"]["text"].as_str())
                .flatten()?;
            Some(data_frame(
                None,
                &json!({
                    "id": id, "object": "chat.completion.chunk", "created": now_seconds() as i64,
                    "model": model, "choices": [{
                        "index": 0, "delta": {"content": text}, "finish_reason": null,
                    }],
                }),
            ))
        }
        Dialect::OpenAi => {
            let text = value["choices"][0]["delta"]["content"].as_str()?;
            Some(data_frame(
                Some("content_block_delta"),
                &json!({
                    "type": "content_block_delta", "index": 0,
                    "delta": {"type": "text_delta", "text": text},
                }),
            ))
        }
    }
}

pub(super) async fn relay(
    client: Dialect,
    provider: Dialect,
    id: String,
    model: String,
    request: (String, Vec<(String, String)>, Vec<u8>),
    sender: mpsc::Sender<Bytes>,
) {
    const MALFORMED: &str = "Provider returned an invalid streaming event.";
    const PROVIDER_ERROR: &str = "Provider returned a streaming error.";
    const DONE: &[u8] = b"data: [DONE]\n\n";
    if client == Dialect::Anthropic
        && provider == Dialect::OpenAi
        && sender.send(anthropic_start(&id, &model)).await.is_err()
    {
        return;
    }

    let (url, headers, body) = request;
    let mut framer =
        SseFramer::new(MAX_SSE_EVENT_BYTES).expect("the provider SSE event limit is positive");
    let (line_sender, mut lines) = mpsc::channel::<String>(64);
    let mut transport =
        tokio::spawn(
            async move { stream_post_lines(&url, &headers, body, 180, line_sender).await },
        );
    let mut completed = false;
    let mut terminal = None;
    let mut terminal_update = None;
    let mut error = None;

    'relay: while let Some(mut line) = tokio::select! {
        _ = sender.closed() => {
            transport.abort();
            return;
        }
        line = lines.recv() => line,
    } {
        line.push('\n');
        let Ok(events) = framer.feed(line.into_bytes()) else {
            error = Some(MALFORMED);
            break;
        };
        if framer.drain_issues().count != 0 {
            error = Some(MALFORMED);
            break;
        }
        for mut event in events {
            if event.event == "error" {
                error = Some(PROVIDER_ERROR);
                break 'relay;
            }
            let data = event.data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(&event.data) else {
                error = Some(MALFORMED);
                break 'relay;
            };
            let event_type = value["type"].as_str().unwrap_or_default();
            if !value["error"].is_null() || event_type == "error" {
                error = Some(PROVIDER_ERROR);
                break 'relay;
            }
            let finished = match provider {
                Dialect::OpenAi => value["choices"][0]["finish_reason"]
                    .as_str()
                    .is_some_and(|reason| !reason.trim().is_empty()),
                Dialect::Anthropic => event_type == "message_stop",
            };
            completed |= finished;

            let forward = if client == provider {
                if provider == Dialect::Anthropic && event.event.is_empty() {
                    event.event = event_type.to_owned();
                }
                let frame = encode_event(&event);
                if finished {
                    terminal = Some(frame);
                    continue;
                }
                if (provider == Dialect::Anthropic
                    && event_type == "message_delta"
                    && !value["delta"]["stop_reason"].is_null())
                    || (provider == Dialect::OpenAi && completed && value["usage"].is_object())
                {
                    terminal_update = Some(frame);
                    continue;
                }
                Some(frame)
            } else {
                cross_protocol_delta(provider, &value, &id, &model)
            };
            if let Some(frame) = forward {
                if sender.send(frame).await.is_err() {
                    transport.abort();
                    return;
                }
            }
        }
    }
    drop(lines);

    let failure = if let Some(error) = error {
        transport.abort();
        Some(error.to_owned())
    } else {
        framer.finalize();
        let framing_failed = framer.drain_issues().count != 0;
        let result = tokio::select! {
            _ = sender.closed() => {
                transport.abort();
                return;
            }
            result = &mut transport => result,
        };
        provider_stream_failure(result, completed && !framing_failed)
    };
    if let Some(failure) = failure {
        if sender.send(stream_error(client, &failure)).await.is_ok() && client == Dialect::OpenAi {
            let _ = sender.send(Bytes::from_static(DONE)).await;
        }
        return;
    }

    match (client, provider) {
        (Dialect::OpenAi, _) => {
            for frame in [terminal, terminal_update].into_iter().flatten() {
                if sender.send(frame).await.is_err() {
                    return;
                }
            }
            let _ = sender.send(Bytes::from_static(DONE)).await;
        }
        (Dialect::Anthropic, Dialect::Anthropic) => {
            for frame in [terminal_update, terminal].into_iter().flatten() {
                if sender.send(frame).await.is_err() {
                    return;
                }
            }
        }
        (Dialect::Anthropic, Dialect::OpenAi) => {
            let _ = sender
                .send(data_frame(
                    Some("message_stop"),
                    &json!({"type": "message_stop"}),
                ))
                .await;
        }
    }
}

fn anthropic_start(id: &str, model: &str) -> Bytes {
    data_frame(
        Some("message_start"),
        &json!({
            "type": "message_start",
            "message": {
                "id": id, "type": "message", "role": "assistant", "content": [],
                "model": model, "stop_reason": null, "usage": {"input_tokens": 0, "output_tokens": 0},
            },
        }),
    )
}
