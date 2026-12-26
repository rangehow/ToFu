//! Legacy MCP HTTP+SSE client transport (2024-11-05 specification) over
//! Tofu's shared outbound network authority (`crate::network::NetworkClient`).
//!
//! Wire flow:
//! 1. `GET` the configured SSE URL with `Accept: text/event-stream` and
//!    resolved custom headers through [`NetworkClient`].
//! 2. Consume the SSE stream via `sse-stream` until the initial `event: endpoint`
//!    announces the POST message endpoint (resolved against the base SSE URL,
//!    same-origin verified so credentials never leak cross-origin).
//! 3. `POST` JSON-RPC 2.0 client messages to that message endpoint through the
//!    same [`NetworkClient`]; responses, server requests, and server
//!    notifications arrive asynchronously on the SSE stream (inline JSON
//!    responses on HTTP 200 POST are also accepted for hybrid servers).

use crate::network::{NetworkClient, NetworkError};
use crate::transport::scrub_text;
use futures::StreamExt;
use http::{HeaderMap, HeaderName, HeaderValue};
use rmcp::model::{ClientJsonRpcMessage, ServerJsonRpcMessage};
use rmcp::service::RoleClient;
use rmcp::transport::Transport;
use serde_json::Value;
use sse_stream::SseStream;
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, Notify};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
pub enum LegacySseError {
    Network(NetworkError),
    InvalidUrl(String),
    CrossOriginEndpoint {
        sse_origin: String,
        endpoint_origin: String,
    },
    HttpStatus {
        status: u16,
        body: String,
    },
    UnexpectedContentType(String),
    MissingEndpoint,
    SseParse(String),
    Serialize(String),
    Closed,
}

impl std::fmt::Display for LegacySseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Network(err) => f.write_str(&scrub_text(&err.to_string())),
            Self::InvalidUrl(msg) => write!(f, "invalid SSE URL: {}", scrub_text(msg)),
            Self::CrossOriginEndpoint {
                sse_origin,
                endpoint_origin,
            } => write!(
                f,
                "legacy SSE endpoint origin ({endpoint_origin}) does not match SSE stream origin ({sse_origin})"
            ),
            Self::HttpStatus { status, body } => {
                if body.is_empty() {
                    write!(f, "legacy SSE HTTP error status {status}")
                } else {
                    write!(
                        f,
                        "legacy SSE HTTP error status {status}: {}",
                        scrub_text(body)
                    )
                }
            }
            Self::UnexpectedContentType(ct) => {
                write!(f, "legacy SSE endpoint returned unexpected content-type: {ct}")
            }
            Self::MissingEndpoint => {
                f.write_str("legacy SSE stream closed before sending an 'endpoint' event")
            }
            Self::SseParse(msg) => write!(f, "legacy SSE stream error: {}", scrub_text(msg)),
            Self::Serialize(msg) => write!(f, "legacy SSE JSON-RPC encode error: {msg}"),
            Self::Closed => f.write_str("Connection closed"),
        }
    }
}

impl std::error::Error for LegacySseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Network(err) => Some(err),
            _ => None,
        }
    }
}

/// Resolve the SSE server's advertised `endpoint` URI against the base SSE URL,
/// enforcing same-origin so custom credential headers are never replayed to a
/// different host or port.
pub(crate) fn resolve_endpoint_url(
    base_sse_url: &str,
    advertised_endpoint: &str,
) -> Result<String, LegacySseError> {
    let base = reqwest::Url::parse(base_sse_url)
        .map_err(|err| LegacySseError::InvalidUrl(err.to_string()))?;
    let trimmed = advertised_endpoint.trim();
    if trimmed.is_empty() {
        return Err(LegacySseError::InvalidUrl(
            "empty endpoint event payload".into(),
        ));
    }
    let resolved = base
        .join(trimmed)
        .map_err(|err| LegacySseError::InvalidUrl(err.to_string()))?;
    if !matches!(resolved.scheme(), "http" | "https") {
        return Err(LegacySseError::InvalidUrl(format!(
            "unsupported endpoint scheme: {}",
            resolved.scheme()
        )));
    }
    if resolved.origin() != base.origin() {
        return Err(LegacySseError::CrossOriginEndpoint {
            sse_origin: base.origin().ascii_serialization(),
            endpoint_origin: resolved.origin().ascii_serialization(),
        });
    }
    Ok(resolved.to_string())
}

fn parse_sse_jsonrpc_messages(data: &str) -> Vec<ServerJsonRpcMessage> {
    let trimmed = data.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
        return Vec::new();
    };
    match value {
        Value::Array(items) => items
            .into_iter()
            .filter_map(|item| serde_json::from_value::<ServerJsonRpcMessage>(item).ok())
            .collect(),
        other => serde_json::from_value::<ServerJsonRpcMessage>(other)
            .into_iter()
            .collect(),
    }
}

fn apply_custom_headers(
    mut builder: reqwest::RequestBuilder,
    headers: &HashMap<HeaderName, HeaderValue>,
) -> reqwest::RequestBuilder {
    let mut map = HeaderMap::with_capacity(headers.len());
    for (k, v) in headers {
        map.insert(k.clone(), v.clone());
    }
    builder = builder.headers(map);
    builder
}

struct CloseSignalGuard {
    closed: Arc<AtomicBool>,
    closed_notify: Arc<Notify>,
}

impl Drop for CloseSignalGuard {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        self.closed_notify.notify_waiters();
    }
}

/// Client-side MCP Legacy HTTP+SSE transport implementing [`Transport<RoleClient>`].
pub struct LegacySseTransport {
    network: Arc<NetworkClient>,
    post_url: Arc<str>,
    custom_headers: Arc<HashMap<HeaderName, HeaderValue>>,
    tx: Option<mpsc::UnboundedSender<ServerJsonRpcMessage>>,
    rx: mpsc::UnboundedReceiver<ServerJsonRpcMessage>,
    cancel: CancellationToken,
    closed: Arc<AtomicBool>,
    closed_notify: Arc<Notify>,
    reader_task: Option<JoinHandle<()>>,
}

impl LegacySseTransport {
    /// Open the SSE stream through `network`, wait for the server's `endpoint`
    /// event, and start the background SSE message dispatcher.
    pub async fn connect(
        network: Arc<NetworkClient>,
        sse_url: String,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<Self, LegacySseError> {
        let base_url = reqwest::Url::parse(&sse_url)
            .map_err(|err| LegacySseError::InvalidUrl(err.to_string()))?;
        if !matches!(base_url.scheme(), "http" | "https") {
            return Err(LegacySseError::InvalidUrl(format!(
                "unsupported SSE scheme: {}",
                base_url.scheme()
            )));
        }

        let headers = Arc::new(custom_headers);
        let headers_for_get = headers.clone();
        let get_url = sse_url.clone();
        let response = network
            .send(&sse_url, move |client| {
                let req = client
                    .get(&get_url)
                    .header(http::header::ACCEPT, "text/event-stream")
                    .header(http::header::CACHE_CONTROL, "no-cache");
                apply_custom_headers(req, &headers_for_get)
            })
            .await
            .map_err(LegacySseError::Network)?;

        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(LegacySseError::HttpStatus {
                status: status.as_u16(),
                body,
            });
        }
        if let Some(ct) = response
            .headers()
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
        {
            if !ct.to_ascii_lowercase().contains("text/event-stream") {
                return Err(LegacySseError::UnexpectedContentType(ct.to_owned()));
            }
        }

        let mut sse_stream = SseStream::from_bytes_stream(response.bytes_stream());
        let mut post_url: Option<String> = None;
        let mut buffered: Vec<ServerJsonRpcMessage> = Vec::new();

        while let Some(item) = sse_stream.next().await {
            let sse = item.map_err(|err| LegacySseError::SseParse(err.to_string()))?;
            let event_name = sse.event.as_deref().unwrap_or("message").trim();
            if event_name == "endpoint" {
                if let Some(data) = sse.data.as_deref() {
                    post_url = Some(resolve_endpoint_url(base_url.as_str(), data)?);
                    break;
                }
            } else if event_name == "message" {
                if let Some(data) = sse.data.as_deref() {
                    buffered.extend(parse_sse_jsonrpc_messages(data));
                }
            }
        }

        let Some(post_url) = post_url else {
            return Err(LegacySseError::MissingEndpoint);
        };

        let (tx, rx) = mpsc::unbounded_channel();
        for msg in buffered {
            let _ = tx.send(msg);
        }

        let cancel = CancellationToken::new();
        let closed = Arc::new(AtomicBool::new(false));
        let closed_notify = Arc::new(Notify::new());
        let task_tx = tx.clone();
        let task_cancel = cancel.clone();
        let task_closed = closed.clone();
        let task_closed_notify = closed_notify.clone();

        let reader_task = tokio::spawn(async move {
            let _close_signal = CloseSignalGuard {
                closed: task_closed,
                closed_notify: task_closed_notify,
            };
            loop {
                let next = tokio::select! {
                    biased;
                    () = task_cancel.cancelled() => break,
                    item = sse_stream.next() => item,
                };
                match next {
                    Some(Ok(sse)) => {
                        let event_name = sse.event.as_deref().unwrap_or("message").trim();
                        if event_name == "message" {
                            if let Some(data) = sse.data.as_deref() {
                                for msg in parse_sse_jsonrpc_messages(data) {
                                    if task_tx.send(msg).is_err() {
                                        return;
                                    }
                                }
                            }
                        }
                    }
                    Some(Err(_)) | None => break,
                }
            }
        });

        Ok(Self {
            network,
            post_url: Arc::from(post_url),
            custom_headers: headers,
            tx: Some(tx),
            rx,
            cancel,
            closed,
            closed_notify,
            reader_task: Some(reader_task),
        })
    }

    /// The resolved POST message endpoint URL announced by the SSE server.
    pub fn post_url(&self) -> &str {
        &self.post_url
    }
}

impl Drop for LegacySseTransport {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        self.tx.take();
        self.cancel.cancel();
        self.closed_notify.notify_waiters();
        if let Some(handle) = self.reader_task.take() {
            handle.abort();
        }
    }
}

impl Transport<RoleClient> for LegacySseTransport {
    type Error = LegacySseError;

    fn send(
        &mut self,
        item: ClientJsonRpcMessage,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let network = self.network.clone();
        let post_url = self.post_url.clone();
        let headers = self.custom_headers.clone();
        let tx = self.tx.clone();
        let closed = self.closed.clone();

        async move {
            if closed.load(Ordering::SeqCst) {
                return Err(LegacySseError::Closed);
            }
            let Some(tx) = tx else {
                return Err(LegacySseError::Closed);
            };
            let body = serde_json::to_vec(&item)
                .map_err(|err| LegacySseError::Serialize(err.to_string()))?;
            let target_url = post_url.clone();
            let response = network
                .send(&post_url, move |client| {
                    let req = client
                        .post(target_url.as_ref())
                        .header(http::header::CONTENT_TYPE, "application/json")
                        .header(http::header::ACCEPT, "application/json, text/event-stream")
                        .body(body.clone());
                    apply_custom_headers(req, &headers)
                })
                .await
                .map_err(LegacySseError::Network)?;

            let status = response.status();
            if !status.is_success() {
                let err_body = response.text().await.unwrap_or_default();
                return Err(LegacySseError::HttpStatus {
                    status: status.as_u16(),
                    body: err_body,
                });
            }

            // Standard legacy HTTP+SSE replies 202 Accepted with empty body and
            // streams the JSON-RPC response over SSE; hybrid servers may also
            // return a direct JSON-RPC response on HTTP 200.
            let is_json = response
                .headers()
                .get(http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| ct.to_ascii_lowercase().contains("application/json"));
            if is_json {
                if let Ok(text) = response.text().await {
                    for msg in parse_sse_jsonrpc_messages(&text) {
                        let _ = tx.send(msg);
                    }
                }
            }
            Ok(())
        }
    }

    async fn receive(&mut self) -> Option<ServerJsonRpcMessage> {
        // Always drain buffered messages before observing close/EOF.
        if let Ok(msg) = self.rx.try_recv() {
            return Some(msg);
        }
        let notified = self.closed_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.closed.load(Ordering::SeqCst) {
            return self.rx.try_recv().ok();
        }
        tokio::select! {
            biased;
            msg = self.rx.recv() => msg,
            () = notified => self.rx.try_recv().ok(),
        }
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        self.closed.store(true, Ordering::SeqCst);
        self.tx.take();
        self.cancel.cancel();
        self.closed_notify.notify_waiters();
        if let Some(handle) = self.reader_task.take() {
            handle.abort();
            let _ = handle.await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::callback::NoBinding;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn resolve_endpoint_handles_relative_root_relative_and_same_origin_and_blocks_cross_origin() {
        assert_eq!(
            resolve_endpoint_url("http://127.0.0.1:8080/mcp/sse", "/messages?sessionId=abc")
                .unwrap(),
            "http://127.0.0.1:8080/messages?sessionId=abc"
        );
        assert_eq!(
            resolve_endpoint_url("http://127.0.0.1:8080/v1/sse", "messages?sessionId=1").unwrap(),
            "http://127.0.0.1:8080/v1/messages?sessionId=1"
        );
        assert_eq!(
            resolve_endpoint_url(
                "https://mcp.example.com/sse",
                "https://mcp.example.com/rpc?id=9"
            )
            .unwrap(),
            "https://mcp.example.com/rpc?id=9"
        );
        let err =
            resolve_endpoint_url("http://127.0.0.1:8080/sse", "http://evil.example.com/steal")
                .unwrap_err();
        assert!(matches!(err, LegacySseError::CrossOriginEndpoint { .. }));
        let err_scheme =
            resolve_endpoint_url("http://127.0.0.1:8080/sse", "file:///etc/passwd").unwrap_err();
        assert!(matches!(err_scheme, LegacySseError::InvalidUrl(_)));
    }

    #[tokio::test]
    async fn sse_eof_and_close_unblock_receive_immediately() {
        // 1. Server sends `endpoint`, one JSON-RPC notification, and closes stream (EOF).
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let body = concat!(
                "event: endpoint\n",
                "data: /messages\n\n",
                "event: message\n",
                "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\",\"params\":{}}\n\n",
            );
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
            );
            let _ = stream.write_all(reply.as_bytes()).await;
            let _ = stream.shutdown().await;
        });

        let network = Arc::new(NetworkClient::new(Arc::new(NoBinding), None));
        let mut transport = LegacySseTransport::connect(
            network.clone(),
            format!("http://127.0.0.1:{port}/sse"),
            HashMap::new(),
        )
        .await
        .expect("connect sse");

        let first = tokio::time::timeout(Duration::from_secs(2), transport.receive())
            .await
            .expect("buffered message must not hang");
        assert!(first.is_some(), "expected buffered notification before EOF");

        let second = tokio::time::timeout(Duration::from_secs(2), transport.receive())
            .await
            .expect("receive must return None on SSE EOF instead of hanging forever");
        assert!(second.is_none(), "expected None after SSE EOF");

        // 2. Open SSE stream that stays idle: calling `close()` must cause `receive()` to return None.
        let listener2 = TcpListener::bind("127.0.0.1:0").await.expect("bind2");
        let port2 = listener2.local_addr().expect("addr2").port();
        let hold_open = Arc::new(Notify::new());
        let hold_bg = hold_open.clone();
        tokio::spawn(async move {
            let Ok((mut stream, _)) = listener2.accept().await else {
                return;
            };
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let header = concat!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n",
                "event: endpoint\ndata: /messages\n\n",
            );
            let _ = stream.write_all(header.as_bytes()).await;
            hold_bg.notified().await;
        });

        let mut transport2 = LegacySseTransport::connect(
            network,
            format!("http://127.0.0.1:{port2}/sse"),
            HashMap::new(),
        )
        .await
        .expect("connect sse2");
        transport2.close().await.expect("close sse2");
        let after_close = tokio::time::timeout(Duration::from_secs(2), transport2.receive())
            .await
            .expect("receive after close must not hang");
        assert!(after_close.is_none());
        hold_open.notify_waiters();
    }
}
