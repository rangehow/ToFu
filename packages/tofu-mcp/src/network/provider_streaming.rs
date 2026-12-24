//! Connect the synchronous provider wire port to the owner's exact outbound client.

use std::io::{self, Cursor, Read};
use std::sync::{mpsc, Arc};

use http::header::{HeaderMap, HeaderName, HeaderValue, RETRY_AFTER};
use tofu_core_rs::engine::cancel::{CancelGuard, CancelToken};
use tofu_core_rs::engine::provider_wire::{
    StreamingHttpBody, StreamingTransportPort, TransportFailure,
};
use tofu_core_rs::wire::SealedRequest;
use tokio::runtime::Handle;
use tokio::sync::mpsc as async_mpsc;
use tokio_util::sync::CancellationToken;

use super::{native::NativeNetworkBinding, NetworkClient};

/// A shared, exact network client for the synchronous provider wire port.
/// Call the port from a blocking worker while the supplied runtime drives I/O.
pub struct NativeProviderTransport {
    network: Arc<NetworkClient>,
    runtime: Handle,
}

impl NativeNetworkBinding {
    pub fn provider_transport(
        self: &Arc<Self>,
        runtime: Handle,
        scope: Option<String>,
    ) -> NativeProviderTransport {
        NativeProviderTransport {
            network: Arc::new(self.exact_client(scope)),
            runtime,
        }
    }
}

impl StreamingTransportPort for NativeProviderTransport {
    fn allows_response_retry(&self) -> bool {
        false
    }

    fn open_stream(
        &self,
        request: &SealedRequest,
        trace_id: &str,
        cancel: &CancelToken,
    ) -> Result<StreamingHttpBody, TransportFailure> {
        if cancel.is_cancelled() {
            return Err(TransportFailure::Cancelled);
        }
        let headers = provider_headers(&request.headers, trace_id)?;
        let cancellation = CancellationToken::new();
        let cancel_io = cancellation.clone();
        let guard = cancel.on_cancel(move || cancel_io.cancel());
        let (head_tx, head_rx) = mpsc::channel();
        let (demand, demand_rx) = async_mpsc::unbounded_channel();
        self.runtime.spawn(relay_response(
            Arc::clone(&self.network),
            request.url.clone(),
            headers,
            request.payload.clone(),
            cancellation.clone(),
            head_tx,
            demand_rx,
        ));
        let (status, retry_after_secs) = head_rx.recv().unwrap_or_else(|_| {
            Err(TransportFailure::Internal(
                "Provider network worker stopped".into(),
            ))
        })?;
        if cancellation.is_cancelled() {
            return Err(TransportFailure::Cancelled);
        }
        Ok(StreamingHttpBody {
            status,
            retry_after_secs,
            response_meta: Default::default(),
            reader: Box::new(ResponseReader {
                demand,
                cancellation,
                _guard: guard,
                pending: Cursor::new(Vec::new()),
                eof: false,
            }),
        })
    }
}

fn provider_headers(
    headers: &[(String, String)],
    trace_id: &str,
) -> Result<HeaderMap, TransportFailure> {
    let invalid = || TransportFailure::Internal("Invalid provider request header".into());
    let mut result = HeaderMap::new();
    for (name, value) in headers {
        let key = HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid())?;
        // URL, framing, and proxy authentication are owned by the transport.
        if matches!(
            key.as_str(),
            "host"
                | "content-length"
                | "connection"
                | "transfer-encoding"
                | "proxy-authorization"
                | "proxy-connection"
                | "upgrade"
        ) {
            continue;
        }
        result.append(key, HeaderValue::from_str(value).map_err(|_| invalid())?);
    }
    if !trace_id.is_empty() && !result.contains_key("x-request-id") {
        result.insert(
            "x-request-id",
            HeaderValue::from_str(trace_id).map_err(|_| invalid())?,
        );
    }
    Ok(result)
}

type Head = Result<(u16, Option<u64>), TransportFailure>;
type Chunk = io::Result<Option<Vec<u8>>>;

async fn relay_response(
    network: Arc<NetworkClient>,
    url: String,
    headers: HeaderMap,
    payload: Vec<u8>,
    cancellation: CancellationToken,
    head: mpsc::Sender<Head>,
    mut demand: async_mpsc::UnboundedReceiver<mpsc::Sender<Chunk>>,
) {
    let request = network.send(&url, |client| {
        client
            .post(&url)
            .headers(headers.clone())
            .body(payload.clone())
    });
    let opened = tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(TransportFailure::Cancelled),
        response = request => response.map_err(|_| {
            // The shared client already exhausted permissible pre-ingress routing.
            // Its terminal failure may also follow a sent POST. Never use Dropped,
            // which the provider loop interprets as permission to repeat ingress.
            TransportFailure::Internal("Provider request failed through the network authority".into())
        }),
    };
    let mut response = match opened {
        Ok(response) => response,
        Err(error) => {
            let _ = head.send(Err(error));
            return;
        }
    };
    let retry_after = response
        .headers()
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok());
    if head
        .send(Ok((response.status().as_u16(), retry_after)))
        .is_err()
    {
        return;
    }
    while let Some(reply) = tokio::select! {
        biased;
        _ = cancellation.cancelled() => None,
        demand = demand.recv() => demand,
    } {
        let item = tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(cancelled_read()),
            next = response.chunk() => next
                .map(|bytes| bytes.map(|bytes| bytes.to_vec()))
                .map_err(|_| io::Error::other("Provider response stream failed")),
        };
        let finished = !matches!(&item, Ok(Some(_)));
        if reply.send(item).is_err() || finished {
            break;
        }
    }
}

struct ResponseReader {
    demand: async_mpsc::UnboundedSender<mpsc::Sender<Chunk>>,
    cancellation: CancellationToken,
    _guard: CancelGuard,
    pending: Cursor<Vec<u8>>,
    eof: bool,
}

fn cancelled_read() -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionAborted,
        "Provider response cancelled",
    )
}

impl Read for ResponseReader {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() || self.eof {
            return Ok(0);
        }
        loop {
            if self.cancellation.is_cancelled() {
                return Err(cancelled_read());
            }
            let count = self.pending.read(output)?;
            if count != 0 {
                return Ok(count);
            }
            let (request, reply) = mpsc::channel();
            let stopped = || {
                if self.cancellation.is_cancelled() {
                    cancelled_read()
                } else {
                    io::Error::other("Provider response worker stopped")
                }
            };
            self.demand.send(request).map_err(|_| stopped())?;
            match reply.recv().map_err(|_| stopped())?? {
                Some(bytes) => self.pending = Cursor::new(bytes),
                None => {
                    self.eof = true;
                    return Ok(0);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::native::NativeNetworkOptions;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread;
    use std::time::Duration;
    use tofu_core_rs::engine::ports::ProviderRequest;
    use tofu_core_rs::engine::provider_wire::{
        ResilientStreamingProvider, RetryBackoffConfig, WireEndpointTarget,
    };
    use tofu_core_rs::engine::types::{Message, ProviderOutcome, Role};
    use tofu_core_rs::wire::Protocol;
    use tofu_core_utils::network_auth::route_specs::ProxyEnvironment;

    const WAIT: Duration = Duration::from_secs(5);

    fn native_binding(dir: &std::path::Path) -> Arc<NativeNetworkBinding> {
        NativeNetworkBinding::new(
            NativeNetworkOptions {
                owner_id: 7,
                config_dir: dir.to_path_buf(),
                environment: ProxyEnvironment::default(),
                direct_hosts: Vec::new(),
                report_key: [31; 32],
                backoff_jitter: |delay| delay,
            },
            Handle::current(),
            None,
        )
    }

    fn read_request(listener: &TcpListener) -> (BufReader<TcpStream>, String, Vec<u8>) {
        let (socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(WAIT)).unwrap();
        let mut socket = BufReader::new(socket);
        let mut headers = String::new();
        loop {
            let bytes = socket.read_line(&mut headers).unwrap();
            assert_ne!(bytes, 0);
            if headers.ends_with("\r\n\r\n") {
                break;
            }
        }
        let length = headers
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .map(|(_, value)| value.trim().parse().unwrap())
            .unwrap_or(0);
        let mut payload = vec![0; length];
        socket.read_exact(&mut payload).unwrap();
        (socket, headers, payload)
    }

    #[tokio::test]
    async fn provider_streaming_progresses_before_eof_and_stop_unblocks_the_socket() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("server_config.json"), "{}").unwrap();
        let binding = native_binding(dir.path());
        let transport = binding.provider_transport(Handle::current(), None);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/stream", listener.local_addr().unwrap());
        let fixture = thread::spawn(move || {
            let (mut socket, headers, payload) = read_request(&listener);
            assert!(headers.starts_with("POST /stream HTTP/1.1"));
            assert!(headers.contains("x-request-id: stream-job"));
            assert!(!headers.contains("proxy-authorization"));
            assert_eq!(payload, br#"{"model":"mock"}"#);
            let bytes = b"data: first\n\n";
            write!(socket.get_mut(),
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n",
                bytes.len()).unwrap();
            socket.get_mut().write_all(bytes).unwrap();
            socket.get_mut().write_all(b"\r\n").unwrap();
            // The response remains incomplete until cancellation closes the request.
            assert_eq!(socket.get_mut().read(&mut [0; 1]).unwrap(), 0);
        });
        let (observed_tx, mut observed) = async_mpsc::unbounded_channel();
        let token = CancelToken::new();
        let worker_token = token.clone();
        let work = tokio::task::spawn_blocking(move || {
            let request = SealedRequest {
                url,
                headers: vec![("Proxy-Authorization".into(), "do-not-forward".into())],
                payload: br#"{"model":"mock"}"#.to_vec(),
                tool_names: Vec::new(),
            };
            let mut response = transport
                .open_stream(&request, "stream-job", &worker_token)
                .unwrap();
            assert_eq!(response.status, 200);
            let mut first = [0; 13];
            response.reader.read_exact(&mut first).unwrap();
            assert_eq!(&first, b"data: first\n\n");
            observed_tx.send(()).unwrap();
            assert_eq!(
                response.reader.read(&mut [0; 1]).unwrap_err().kind(),
                io::ErrorKind::ConnectionAborted
            );
        });
        tokio::time::timeout(WAIT, observed.recv())
            .await
            .unwrap()
            .unwrap();
        token.cancel("user_stop");
        tokio::time::timeout(WAIT, work).await.unwrap().unwrap();
        fixture.join().unwrap();
    }

    #[tokio::test]
    async fn provider_streaming_refuses_missing_policy_and_does_not_replay_a_response() {
        let dir = tempfile::tempdir().unwrap();
        let binding = native_binding(dir.path());
        let transport = binding.provider_transport(Handle::current(), None);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let (transport, url) = tokio::task::spawn_blocking(move || {
            let request = SealedRequest {
                url: url.clone(),
                headers: Vec::new(),
                payload: b"{}".to_vec(),
                tool_names: Vec::new(),
            };
            assert!(matches!(
                transport.open_stream(&request, "no-policy", &CancelToken::new()),
                Err(TransportFailure::Internal(_))
            ));
            (transport, url)
        })
        .await
        .unwrap();
        assert!(
            matches!(listener.accept(), Err(ref error) if error.kind() == io::ErrorKind::WouldBlock)
        );

        std::fs::write(dir.path().join("server_config.json"), "{}").unwrap();
        listener.set_nonblocking(false).unwrap();
        let fixture = thread::spawn(move || {
            let (mut socket, headers, _) = read_request(&listener);
            assert!(headers.starts_with("POST /v1/chat/completions HTTP/1.1"));
            socket.get_mut().write_all(b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            listener
        });
        let provider = ResilientStreamingProvider {
            routes: [(
                "mock".into(),
                vec![WireEndpointTarget {
                    wire_model_id: "mock-wire".into(),
                    base_url: url,
                    api_key: String::new(),
                    protocol: Protocol::OpenAi,
                    extra_headers: Vec::new(),
                    inference_profile: None,
                    max_tokens: 32,
                    ..WireEndpointTarget::default()
                }],
            )]
            .into(),
            transport: Arc::new(transport),
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: "mock".into(),
            working_dir: String::new(),
            trace_id: "overload".into(),
            sleep_fn: None,
            circuit_breaker: None,
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 0,
            lazy_fallback_routes: None,
        };
        let work = tokio::task::spawn_blocking(move || {
            provider.stream_with_stats(
                &ProviderRequest {
                    allow_tools: true,
                    model: "mock".into(),
                    round: 1,
                    messages: vec![Arc::new(Message::text(Role::User, "fixture"))],
                },
                &mut |_| {},
                &CancelToken::new(),
            )
        });
        let (outcome, attempts) = tokio::time::timeout(WAIT, work).await.unwrap().unwrap();
        assert!(matches!(
            outcome,
            ProviderOutcome::HttpError { status: 503, .. }
        ));
        assert_eq!(attempts, 1);
        let listener = fixture.join().unwrap();
        listener.set_nonblocking(true).unwrap();
        assert!(
            matches!(listener.accept(), Err(ref error) if error.kind() == io::ErrorKind::WouldBlock)
        );
    }
    #[tokio::test]
    async fn provider_streaming_does_not_replay_a_post_when_the_response_is_lost() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("server_config.json"), "{}").unwrap();
        let transport = native_binding(dir.path()).provider_transport(Handle::current(), None);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let fixture = thread::spawn(move || {
            let (socket, _, body) = read_request(&listener);
            assert!(!body.is_empty());
            drop(socket);
            listener
        });
        let provider = ResilientStreamingProvider {
            routes: [(
                "mock".into(),
                vec![WireEndpointTarget {
                    wire_model_id: "mock-wire".into(),
                    base_url: url,
                    api_key: String::new(),
                    protocol: Protocol::OpenAi,
                    extra_headers: Vec::new(),
                    inference_profile: None,
                    max_tokens: 32,
                    ..WireEndpointTarget::default()
                }],
            )]
            .into(),
            transport,
            retry: RetryBackoffConfig::default(),
            temperature: None,
            tools: None,
            reasoning: None,
            lineage: "mock".into(),
            working_dir: String::new(),
            trace_id: "lost-response".into(),
            sleep_fn: None,
            circuit_breaker: None,
            wire_extras: None,
            oauth_manager: None,
            owner_user_id: 0,
            lazy_fallback_routes: None,
        };
        let work = tokio::task::spawn_blocking(move || {
            provider.stream_with_stats(
                &ProviderRequest {
                    allow_tools: true,
                    model: "mock".into(),
                    round: 1,
                    messages: vec![Arc::new(Message::text(Role::User, "fixture"))],
                },
                &mut |_| {},
                &CancelToken::new(),
            )
        });
        let (outcome, attempts) = tokio::time::timeout(WAIT, work).await.unwrap().unwrap();
        assert!(matches!(outcome, ProviderOutcome::Internal { .. }));
        assert_eq!(attempts, 1);
        let listener = fixture.join().unwrap();
        listener.set_nonblocking(true).unwrap();
        assert!(
            matches!(listener.accept(), Err(ref error) if error.kind() == io::ErrorKind::WouldBlock)
        );
    }

    #[tokio::test]
    async fn provider_streaming_uses_the_admitted_proxy_and_reports_its_exact_ticket() {
        use crate::callback::BindingCalls;
        use crate::errors::CallError;
        use serde_json::{json, Value};
        use std::sync::Mutex;

        struct ProxyBinding {
            proxy: String,
            reports: Mutex<Vec<Value>>,
        }
        #[async_trait::async_trait]
        impl BindingCalls for ProxyBinding {
            async fn ask(&self, method: &str, payload: Value) -> Result<Value, CallError> {
                match method {
                    "network.route_candidates" => {
                        assert_eq!(payload["url"], "http://provider.invalid/v1");
                        Ok(json!([{"mode":"proxy", "route_id":"pool:fixture:g1",
                        "proxy_url":self.proxy, "report_token":"fixture-ticket"}]))
                    }
                    "network.report" => {
                        self.reports.lock().unwrap().push(payload);
                        Ok(json!({"accepted":true}))
                    }
                    _ => panic!("Unexpected network operation"),
                }
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let binding = Arc::new(ProxyBinding {
            proxy: format!("http://owned:fixture@{}", listener.local_addr().unwrap()),
            reports: Mutex::new(Vec::new()),
        });
        let transport = NativeProviderTransport {
            network: Arc::new(NetworkClient::exact(binding.clone(), None)),
            runtime: Handle::current(),
        };
        let fixture = thread::spawn(move || {
            let (mut socket, headers, payload) = read_request(&listener);
            assert!(headers.starts_with("POST http://provider.invalid/v1 HTTP/1.1"));
            assert!(headers
                .to_ascii_lowercase()
                .contains("\r\nproxy-authorization: basic b3duzwq6zml4dhvyzq==\r\n"));
            assert_eq!(payload, b"{}");
            socket.get_mut().write_all(b"HTTP/1.1 307 Temporary Redirect\r\nLocation: http://provider.invalid/retry\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            listener
        });
        let work = tokio::task::spawn_blocking(move || {
            let request = SealedRequest {
                url: "http://provider.invalid/v1".into(),
                headers: Vec::new(),
                payload: b"{}".to_vec(),
                tool_names: Vec::new(),
            };
            transport
                .open_stream(&request, "proxy-proof", &CancelToken::new())
                .unwrap()
                .status
        });
        assert_eq!(
            tokio::time::timeout(WAIT, work).await.unwrap().unwrap(),
            307
        );
        let listener = fixture.join().unwrap();
        listener.set_nonblocking(true).unwrap();
        assert!(
            matches!(listener.accept(), Err(ref error) if error.kind() == io::ErrorKind::WouldBlock)
        );
        let reports = binding.reports.lock().unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0]["route_id"], "pool:fixture:g1");
        assert_eq!(reports[0]["route"]["report_token"], "fixture-ticket");
        assert_eq!(reports[0]["ok"], true);
    }
}
