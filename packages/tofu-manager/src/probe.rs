//! Loopback readiness probe (`probe_application_readiness`).
//!
//! `/api/ready` carries the worker PID in current generations; `/api/health`
//! is the identity-liveness fallback. A worker served over TLS
//! (`.last_serve_mode == https`, `TOFU_TLS=1`) is probed over HTTPS with its
//! certificate unverified, exactly like Python's
//! `ssl._create_unverified_context()`: the peer is this host's own loopback
//! worker with a self-signed development certificate, and identity comes from
//! the PID in the payload, not from the certificate.

use crate::json::Object;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use serde_json::{json, Value};
use std::fmt;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

pub const HTTP_PROBE_RESPONSE_LIMIT: usize = 64 * 1024;
/// The SPA shell is HTML and can exceed the JSON envelope bound (the index is
/// roughly 300 KiB). Read a bounded prefix large enough to contain its head.
pub const HTTP_PROBE_TEXT_LIMIT: usize = 1024 * 1024;
/// Distinct `User-Agent` sent by loopback readiness probes so `tofu-front-host`
/// can quiet expected unauthenticated surface-existence `401`s without ever
/// bypassing authn/authz or hiding real unauthorized client requests.
pub const MANAGER_PROBE_USER_AGENT: &str = "tofu-manager-probe";

/// Why a loopback probe produced no answer.
///
/// The two arms are different facts and a gate must not merge them: a refused
/// connection is *positive proof* that nothing listens on the port (no request
/// can be accepted there), while a timeout, a reset or an unparseable answer
/// proves nothing at all about what the peer is doing. Collapsing them into one
/// `Err(String)` is how "could not measure" becomes "measured zero".
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProbeFailure {
    /// The connect was refused (`ECONNREFUSED`): nothing is listening.
    Refused { detail: String },
    /// No proof either way: timeout, reset, TLS failure, or a body that is not a
    /// JSON object.
    Unreached { detail: String },
}

impl ProbeFailure {
    /// The peer refused the connection, so nothing can be accepted on that port.
    pub fn is_refused(&self) -> bool {
        matches!(self, Self::Refused { .. })
    }

    fn unreached(detail: impl Into<String>) -> Self {
        Self::Unreached {
            detail: detail.into(),
        }
    }
}

impl fmt::Display for ProbeFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused { detail } | Self::Unreached { detail } => formatter.write_str(detail),
        }
    }
}

/// Turn a loopback socket I/O error into a probe failure. On Linux a receive or
/// send timeout arrives as `EAGAIN`/`WouldBlock` (`Resource temporarily
/// unavailable (os error 11)`); surfacing that raw OS text reads as a program
/// bug instead of what it is: the peer did not answer within the probe budget.
fn io_failure(error: &std::io::Error, timeout: Duration) -> ProbeFailure {
    let timed_out = matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    ) || matches!(error.raw_os_error(), Some(11 | 110 | 10060));
    if timed_out {
        return ProbeFailure::unreached(format!(
            "probe timed out after {:.2}s without an answer from the loopback peer",
            timeout.as_secs_f64()
        ));
    }
    ProbeFailure::unreached(error.to_string())
}

#[derive(Debug)]
struct UnverifiedLoopbackCertificate(Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for UnverifiedLoopbackCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn tls_config() -> Result<Arc<rustls::ClientConfig>, String> {
    static CONFIG: OnceLock<Result<Arc<rustls::ClientConfig>, String>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let config = rustls::ClientConfig::builder_with_provider(provider.clone())
                .with_safe_default_protocol_versions()
                .map_err(|e| e.to_string())?
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(UnverifiedLoopbackCertificate(provider)))
                .with_no_client_auth();
            Ok(Arc::new(config))
        })
        .clone()
}

/// One bounded GET on loopback over plain HTTP; `(status, JSON object)`.
pub fn get_json(port: u16, path: &str, timeout: f64) -> Result<(u16, Object), String> {
    get_json_over(port, path, timeout, "http")
}

/// [`get_json`], keeping the difference between "nothing listens" and "no
/// answer": the restart gate releases a boot hold on the first and must never
/// read the second as a measurement (see `http::FrontDoorProof`).
pub fn get_json_proof(port: u16, path: &str, timeout: f64) -> Result<(u16, Object), ProbeFailure> {
    get_json_over_proof(port, path, timeout, "http")
}

/// One bounded GET on loopback over `scheme` (`http` or `https`).
pub fn get_json_over(
    port: u16,
    path: &str,
    timeout: f64,
    scheme: &str,
) -> Result<(u16, Object), String> {
    get_json_over_proof(port, path, timeout, scheme).map_err(|error| error.to_string())
}

/// [`get_json_over`], with the failure's kind preserved.
pub fn get_json_over_proof(
    port: u16,
    path: &str,
    timeout: f64,
    scheme: &str,
) -> Result<(u16, Object), ProbeFailure> {
    let (status, body) = get_body_over(
        port,
        path,
        timeout,
        scheme,
        "application/json",
        HTTP_PROBE_RESPONSE_LIMIT,
    )?;
    let text = String::from_utf8(body).map_err(|e| ProbeFailure::unreached(e.to_string()))?;
    let text = if text.trim().is_empty() {
        "{}".to_owned()
    } else {
        text
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(map)) => Ok((status, map)),
        Ok(_) => Err(ProbeFailure::unreached(
            "probe response must be a JSON object",
        )),
        Err(error) => Err(ProbeFailure::unreached(error.to_string())),
    }
}

/// One bounded GET on loopback returning the response body as text.
///
/// Readiness checks use this for the SPA shell, which is HTML rather than the
/// JSON envelopes [`get_json_over`] accepts.
pub fn get_text_over(
    port: u16,
    path: &str,
    timeout: f64,
    scheme: &str,
) -> Result<(u16, String), String> {
    let (status, body) = get_body_over(
        port,
        path,
        timeout,
        scheme,
        "text/html,application/json;q=0.9,*/*;q=0.8",
        HTTP_PROBE_TEXT_LIMIT,
    )
    .map_err(|error| error.to_string())?;
    Ok((status, String::from_utf8(body).map_err(|e| e.to_string())?))
}

/// One bounded GET on loopback returning only the HTTP status. Surface checks
/// must not depend on an error body's media type or size: a proxy or edge may
/// answer an existing route with a large HTML or JSON body. Read only through
/// the header terminator and drop the connection.
fn get_status_over(port: u16, path: &str, timeout: f64, scheme: &str) -> Result<u16, String> {
    get_status_over_proof(port, path, timeout, scheme).map_err(|error| error.to_string())
}

fn get_status_over_proof(
    port: u16,
    path: &str,
    timeout: f64,
    scheme: &str,
) -> Result<u16, ProbeFailure> {
    let mut stream = connect_stream(port, timeout, scheme)?;
    let duration = Duration::from_secs_f64(timeout.max(0.05));
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUser-Agent: {MANAGER_PROBE_USER_AGENT}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| io_failure(&e, duration))?;
    let mut raw = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof && !raw.is_empty() => {
                break
            }
            Ok(read) => {
                raw.extend_from_slice(&buffer[..read]);
                if let Some(header_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&raw[..header_end]);
                    return head
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .and_then(|code| code.parse().ok())
                        .ok_or_else(|| {
                            ProbeFailure::unreached("probe response has no status line")
                        });
                }
                if raw.len() > HTTP_PROBE_RESPONSE_LIMIT {
                    return Err(ProbeFailure::unreached(format!(
                        "probe response headers exceed {HTTP_PROBE_RESPONSE_LIMIT} bytes"
                    )));
                }
            }
            Err(error) => return Err(io_failure(&error, duration)),
        }
    }
    Err(ProbeFailure::unreached(
        "probe response has no header terminator",
    ))
}

trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

fn connect_stream(
    port: u16,
    timeout: f64,
    scheme: &str,
) -> Result<Box<dyn ReadWrite>, ProbeFailure> {
    let address: SocketAddr = ([127, 0, 0, 1], port).into();
    let duration = Duration::from_secs_f64(timeout.max(0.05));
    let stream = TcpStream::connect_timeout(&address, duration).map_err(|error| {
        // Only `ECONNREFUSED` is proof that no peer exists on the port. A
        // timeout or an unreachable route proves nothing: the peer may be up
        // and simply not answering.
        if error.kind() == std::io::ErrorKind::ConnectionRefused {
            ProbeFailure::Refused {
                detail: error.to_string(),
            }
        } else {
            io_failure(&error, duration)
        }
    })?;
    let _ = stream.set_nodelay(true);
    stream
        .set_read_timeout(Some(duration))
        .map_err(|e| io_failure(&e, duration))?;
    stream
        .set_write_timeout(Some(duration))
        .map_err(|e| io_failure(&e, duration))?;
    if scheme == "https" {
        let connection = rustls::ClientConnection::new(
            tls_config().map_err(ProbeFailure::unreached)?,
            ServerName::IpAddress(std::net::Ipv4Addr::LOCALHOST.into()),
        )
        .map_err(|e| ProbeFailure::unreached(e.to_string()))?;
        return Ok(Box::new(rustls::StreamOwned::new(connection, stream)));
    }
    Ok(Box::new(stream))
}

fn get_body_over(
    port: u16,
    path: &str,
    timeout: f64,
    scheme: &str,
    accept: &str,
    limit: usize,
) -> Result<(u16, Vec<u8>), ProbeFailure> {
    let mut stream = connect_stream(port, timeout, scheme)?;
    read_response(&mut *stream, port, path, accept, limit, timeout)
}

fn read_response(
    stream: &mut dyn ReadWrite,
    port: u16,
    path: &str,
    accept: &str,
    limit: usize,
    timeout: f64,
) -> Result<(u16, Vec<u8>), ProbeFailure> {
    let duration = Duration::from_secs_f64(timeout.max(0.05));
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUser-Agent: {MANAGER_PROBE_USER_AGENT}\r\nAccept: {accept}\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| io_failure(&e, duration))?;
    let mut reader = std::io::BufReader::new(stream);
    let head = tofu_bytes_util::http1::read_http1_response_head(
        &mut reader,
        tofu_bytes_util::http1::MAX_HTTP1_HEADER_BYTES,
    )
    .map_err(|e| io_failure(&e, duration))?;
    let body_reader = tofu_bytes_util::http1::Http1BodyReader::from_head(reader, &head);
    let body = tofu_bytes_util::http1::read_http1_body_bounded(body_reader, Some(limit), true)
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::InvalidData {
                ProbeFailure::unreached(format!("probe response exceeds {limit} bytes: {e}"))
            } else {
                io_failure(&e, duration)
            }
        })?;
    Ok((head.status, body))
}

fn readiness_failure_detail(status: u16, payload: &Object) -> String {
    let (mut code, mut message) = (String::new(), String::new());
    match payload.get("error") {
        Some(Value::Object(error)) => {
            code = error
                .get("code")
                .map(value_text)
                .unwrap_or_default()
                .trim()
                .to_owned();
            message = error
                .get("message")
                .map(value_text)
                .unwrap_or_default()
                .trim()
                .to_owned();
        }
        Some(value) if crate::json::truthy(Some(value)) => {
            message = value_text(value).trim().to_owned()
        }
        _ => {}
    }
    let top = payload
        .get("message")
        .filter(|v| crate::json::truthy(Some(v)))
        .map(value_text);
    let message = top.unwrap_or(message).trim().to_owned();
    let state = payload
        .get("state")
        .filter(|v| crate::json::truthy(Some(v)))
        .map(value_text)
        .unwrap_or_else(|| "unknown".into());
    let storage_state = match payload.get("storage") {
        Some(Value::Object(storage)) => storage
            .get("state")
            .filter(|v| crate::json::truthy(Some(v)))
            .map(value_text)
            .unwrap_or_else(|| "unknown".into()),
        _ => "unknown".into(),
    };
    let reason = [code, message]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(": ");
    let checks = payload
        .get("checks")
        .filter(|value| value.is_object())
        .map(value_text)
        .unwrap_or_default();
    let suffix = if checks.is_empty() {
        format!(
            "lifecycle={}, storage={}, HTTP {status}",
            state.trim(),
            storage_state.trim()
        )
    } else {
        format!(
            "lifecycle={}, storage={}, checks={}, HTTP {status}",
            state.trim(),
            storage_state.trim(),
            checks.trim()
        )
    };
    if reason.is_empty() {
        suffix
    } else {
        format!("{reason}; {suffix}")
    }
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn auth_mode_from_body(body: &str) -> Option<String> {
    let parsed = serde_json::from_str::<Value>(body).ok()?;
    parsed
        .get("data")
        .and_then(|d| d.get("mode"))
        .or_else(|| parsed.get("mode"))
        .and_then(Value::as_str)
        .map(|mode| mode.trim().to_ascii_lowercase())
        .filter(|mode| !mode.is_empty())
}

/// Verify the application surface behind a ready lifecycle, not just the
/// process. A worker can answer `/api/ready` while `/` returns the sign-in
/// page in open mode, the Vite entry is missing, or a Settings route is
/// absent; every one of those states makes the product unusable even though
/// the process is live. In `private` / `multi-user` auth modes, `/` must
/// challenge unauthenticated callers (401/302/303) while `/admin` carries
/// the built Vite shell.
fn probe_application_surface(port: u16, scheme: &str, timeout: f64) -> Result<(), String> {
    let mut failures = Vec::new();
    let root_probe = get_text_over(port, "/", timeout, scheme);
    for route in ["/api/v4/server-config", "/api/v4/model-routing"] {
        match get_status_over(port, route, timeout, scheme) {
            // 401/403 mean the route exists and authorization is doing its
            // job; 404/405 mean the serving binary does not own the surface.
            Ok(status) if status != 404 && status != 405 && status < 500 => {}
            Ok(status) => failures.push(format!("{route} -> HTTP {status}")),
            Err(error) => failures.push(format!("{route} probe failed: {error}")),
        }
    }
    let auth_mode: Option<String> = match get_body_over(
        port,
        "/api/v4/auth/mode",
        timeout,
        scheme,
        "application/json",
        HTTP_PROBE_RESPONSE_LIMIT,
    ) {
        Ok((status, body)) if (200..300).contains(&status) => {
            let parsed = auth_mode_from_body(&String::from_utf8_lossy(&body));
            if parsed.is_none() {
                failures.push("/api/v4/auth/mode did not return a valid mode".to_owned());
            }
            parsed
        }
        Ok((status, _)) => {
            failures.push(format!("/api/v4/auth/mode -> HTTP {status}"));
            None
        }
        Err(error) => {
            failures.push(format!("/api/v4/auth/mode probe failed: {error}"));
            None
        }
    };
    match auth_mode.as_deref() {
        Some(mode) if matches!(mode, "private" | "multi-user") => {
            match root_probe {
                Ok((401 | 302 | 303, _)) => {}
                Ok((status, _)) => failures.push(format!(
                    "/ -> HTTP {status} (expected 401/302/303 auth challenge in {mode} mode)"
                )),
                Err(error) => failures.push(format!("/ probe failed: {error}")),
            }
            match get_text_over(port, "/admin", timeout, scheme) {
                Ok((status, body)) => {
                    if !(200..300).contains(&status) {
                        failures.push(format!("/admin -> HTTP {status}"));
                    } else if !body.contains("<script type=\"module\"")
                        || !body.contains("static/vite/")
                    {
                        failures
                            .push("/admin did not include the Vite application entry".to_owned());
                    }
                }
                Err(error) => failures.push(format!("/admin probe failed: {error}")),
            }
        }
        Some(_) => match root_probe {
            Ok((status, body)) => {
                if !(200..300).contains(&status) {
                    failures.push(format!("/ -> HTTP {status}"));
                } else if body.contains("Sign in required")
                    || body.contains("requires a credential")
                {
                    failures.push("/ returned the sign-in page".to_owned());
                } else if !body.contains("<script type=\"module\"")
                    || !body.contains("static/vite/")
                {
                    failures.push("/ did not include the Vite application entry".to_owned());
                }
            }
            Err(error) => failures.push(format!("/ probe failed: {error}")),
        },
        None => {
            // `/api/v4/auth/mode` failure is already recorded above; do not
            // assume open mode and falsely flag a normal 302/303/401 on `/`.
            if let Err(error) = root_probe {
                failures.push(format!("/ probe failed: {error}"));
            }
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

fn project_storage_health(result: &mut Object, payload: &Object) {
    let Some(storage) = payload.get("storage").and_then(Value::as_object) else {
        return;
    };
    result.insert(
        "storageReady".into(),
        json!(storage.get("ready").and_then(Value::as_bool)),
    );
    result.insert(
        "storageState".into(),
        json!(storage.get("state").and_then(Value::as_str)),
    );
    result.insert(
        "storageError".into(),
        json!(storage.get("last_error").and_then(Value::as_str)),
    );
}

fn settle(
    result: &mut Object,
    scheme: &str,
    port: u16,
    status: u16,
    payload: &Object,
    timeout: f64,
    verify_surface: bool,
) {
    let ready = (200..300).contains(&status)
        && payload.get("ok") == Some(&json!(true))
        && payload.get("ready") == Some(&json!(true));
    result.insert("ready".into(), json!(ready));
    result.insert(
        "readinessState".into(),
        payload.get("state").cloned().unwrap_or(Value::Null),
    );
    project_storage_health(result, payload);
    if ready {
        if !verify_surface {
            result.insert("url".into(), json!(format!("{scheme}://localhost:{port}")));
            return;
        }
        match probe_application_surface(port, scheme, timeout) {
            Ok(()) => {
                result.insert("url".into(), json!(format!("{scheme}://localhost:{port}")));
            }
            Err(error) => {
                let detail = format!("application surface failed: {error}");
                result.insert("ready".into(), json!(false));
                result.insert("readinessError".into(), json!(detail));
                result.insert("error".into(), json!(detail));
            }
        }
        return;
    }
    let detail = format!(
        "application readiness failed: {}",
        readiness_failure_detail(status, payload)
    );
    result.insert("readinessError".into(), json!(detail));
    result.insert("error".into(), json!(detail));
}

pub fn probe_application_readiness(
    port: u16,
    expected_pid: Option<i64>,
    preferred_scheme: &str,
    timeout: f64,
) -> Object {
    probe_application_readiness_with_surface(port, expected_pid, preferred_scheme, timeout, true)
}

/// Probe loopback worker liveness/readiness via `/api/ready` (with `/api/health`
/// identity fallback). When `verify_surface` is `true`, also runs the full
/// route/HTML surface verification (`probe_application_surface`); steady-state
/// monitor ticks pass `false` after certifying each worker generation once,
/// preventing periodic unauthenticated HTTP 401 WARN noise on auth-gated routes.
pub fn probe_application_readiness_with_surface(
    port: u16,
    expected_pid: Option<i64>,
    preferred_scheme: &str,
    timeout: f64,
    verify_surface: bool,
) -> Object {
    let mut result = Object::new();
    result.insert("health".into(), Value::Bool(false));
    result.insert("liveness".into(), Value::Bool(false));
    result.insert("ready".into(), Value::Bool(false));
    result.insert("scheme".into(), Value::Null);
    result.insert("url".into(), Value::Null);
    result.insert("liveUrl".into(), Value::Null);
    result.insert("payloadPid".into(), Value::Null);
    result.insert("pidMatches".into(), Value::Bool(false));
    result.insert("livenessError".into(), Value::String(String::new()));
    result.insert("readinessError".into(), Value::String(String::new()));
    result.insert("readinessState".into(), Value::Null);
    result.insert("storageReady".into(), Value::Null);
    result.insert("storageState".into(), Value::Null);
    result.insert("storageError".into(), Value::Null);
    let Some(expected_pid) = expected_pid else {
        result.insert(
            "livenessError".into(),
            json!("locked worker PID is unavailable"),
        );
        result.insert("error".into(), json!("locked worker PID is unavailable"));
        return result;
    };
    let mut schemes = Vec::new();
    if preferred_scheme == "http" || preferred_scheme == "https" {
        schemes.push(preferred_scheme);
    }
    for scheme in ["http", "https"] {
        if !schemes.contains(&scheme) {
            schemes.push(scheme);
        }
    }
    let mut last_error = String::new();
    for scheme in schemes {
        let (ready_reply, ready_error) =
            match get_json_over_proof(port, "/api/ready", timeout, scheme) {
                Ok(reply) => (Some(reply), String::new()),
                Err(ProbeFailure::Refused { detail }) => {
                    // `ECONNREFUSED` / `WSAECONNREFUSED` is positive OS proof
                    // nothing is listening on `port`. Short-circuit immediately
                    // instead of repeating 3 more connects (which stall ~8s on
                    // Windows due to loopback SYN retries).
                    last_error = format!("{scheme} readiness probe failed: {detail}");
                    break;
                }
                Err(error) => (None, format!("{scheme} readiness probe failed: {error}")),
            };
        let live = |result: &mut Object, pid: &Value| {
            result.insert("health".into(), json!(true));
            result.insert("liveness".into(), json!(true));
            result.insert("scheme".into(), json!(scheme));
            result.insert(
                "liveUrl".into(),
                json!(format!("{scheme}://localhost:{port}")),
            );
            result.insert("payloadPid".into(), pid.clone());
            result.insert("pidMatches".into(), json!(true));
            result.insert("livenessError".into(), json!(""));
        };
        if let Some((status, payload)) = &ready_reply {
            if let Some(pid) = payload.get("pid").filter(|pid| !pid.is_null()) {
                if pid.as_i64() != Some(expected_pid) {
                    last_error = format!(
                        "readiness response PID does not match the locked worker (expected {expected_pid}, got {pid})"
                    );
                    continue;
                }
                live(&mut result, pid);
                settle(
                    &mut result,
                    scheme,
                    port,
                    *status,
                    payload,
                    timeout,
                    verify_surface,
                );
                return result;
            }
        }
        let (health_status, health) =
            match get_json_over_proof(port, "/api/health", timeout, scheme) {
                Ok(reply) => reply,
                Err(ProbeFailure::Refused { detail }) => {
                    last_error = format!("{scheme} identity liveness probe failed: {detail}");
                    break;
                }
                Err(error) => {
                    last_error = format!("{scheme} identity liveness probe failed: {error}");
                    continue;
                }
            };
        let payload_pid = health.get("pid").cloned().unwrap_or(Value::Null);
        let pid_matches = payload_pid.as_i64() == Some(expected_pid);
        if !((200..300).contains(&health_status)
            && health.get("ok") == Some(&json!(true))
            && pid_matches)
        {
            last_error = if !pid_matches {
                format!(
                    "identity liveness response PID does not match the locked worker (expected {expected_pid}, got {})",
                    if payload_pid.is_null() { "None".to_owned() } else { payload_pid.to_string() }
                )
            } else {
                format!("identity liveness probe returned HTTP {health_status} without ok=true")
            };
            continue;
        }
        live(&mut result, &payload_pid);
        match &ready_reply {
            None => {
                let detail = if ready_error.is_empty() {
                    format!("{scheme} readiness probe failed")
                } else {
                    ready_error
                };
                result.insert("readinessError".into(), json!(detail));
                result.insert("error".into(), json!(detail));
            }
            Some((status, payload)) => settle(
                &mut result,
                scheme,
                port,
                *status,
                payload,
                timeout,
                verify_surface,
            ),
        }
        project_storage_health(&mut result, &health);
        return result;
    }
    let error = if last_error.is_empty() {
        "identity liveness probe failed".to_owned()
    } else {
        last_error
    };
    result.insert("livenessError".into(), json!(error));
    result.insert("error".into(), json!(error));
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn serve_once(listener: TcpListener, responses: Vec<String>) {
        std::thread::spawn(move || {
            for response in responses {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buffer = [0u8; 1024];
                    let _ = stream.read(&mut buffer);
                    let _ = stream.write_all(response.as_bytes());
                }
            }
        });
    }

    fn reply(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    fn reply_status(status: u16, body: &str) -> String {
        format!(
            "HTTP/1.1 {status} Status\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    fn ready_surface(shell: &str, server_config: String) -> Vec<String> {
        vec![
            reply("{\"ok\":true,\"ready\":true,\"pid\":42,\"state\":\"ready\"}"),
            reply(shell),
            server_config,
            reply("{\"data\":{\"model_routing\":{}}}"),
            reply("{\"mode\":\"open\"}"),
        ]
    }

    #[test]
    fn ready_payload_with_pid_is_one_probe() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        serve_once(
            listener,
            ready_surface(
                "<script type=\"module\" src=\"static/vite/assets/main-abc.js\"></script>",
                reply("{\"data\":{\"presets\":{}}}"),
            ),
        );
        let result = probe_application_readiness(port, Some(42), "http", 2.0);
        assert_eq!(result["liveness"], json!(true));
        assert_eq!(result["ready"], json!(true));
        assert_eq!(result["url"], json!(format!("http://localhost:{port}")));
    }

    #[test]
    fn native_health_reports_storage_separately_from_application_readiness() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut responses = ready_surface(
            "<script type=\"module\" src=\"static/vite/assets/main-abc.js\"></script>",
            reply("{\"data\":{\"presets\":{}}}"),
        );
        responses[0] = reply(r#"{"ok":true,"ready":true}"#);
        responses.insert(
            1,
            reply(
                r#"{"ok":true,"pid":42,"storage":{"ready":false,"state":"unavailable","last_error":"authority is still starting"}}"#,
            ),
        );
        serve_once(listener, responses);
        let result = probe_application_readiness(port, Some(42), "http", 2.0);
        assert_eq!(result["liveness"], true);
        assert_eq!(result["ready"], true);
        assert_eq!(result["storageReady"], false);
        assert_eq!(result["storageState"], "unavailable");
        assert_eq!(result["storageError"], "authority is still starting");
    }

    #[test]
    fn storage_gated_readiness_names_the_storage_wait_without_probing_the_surface() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        serve_once(
            listener,
            vec![reply_status(
                503,
                r#"{"ok":false,"ready":false,"status":"starting","state":"starting","pid":42,"message":"storage authority is starting","storage":{"ready":false,"state":"starting","last_error":"database_unavailable: storage.v2 transport closed before dispatch"},"checks":{}}"#,
            )],
        );
        let result = probe_application_readiness(port, Some(42), "http", 2.0);
        assert_eq!(result["liveness"], json!(true));
        assert_eq!(result["ready"], json!(false));
        assert_eq!(result["readinessState"], json!("starting"));
        assert_eq!(result["storageReady"], json!(false));
        assert_eq!(result["storageState"], json!("starting"));
        assert_eq!(
            result["storageError"],
            json!("database_unavailable: storage.v2 transport closed before dispatch")
        );
        let detail = result["readinessError"].as_str().unwrap_or_default();
        assert!(detail.contains("storage authority is starting"), "{detail}");
        assert!(detail.contains("HTTP 503"), "{detail}");
        assert!(
            !detail.contains("application surface failed"),
            "storage-gated readiness must not be reported as a surface failure: {detail}"
        );
    }

    #[test]
    fn large_shell_and_settings_body_are_ready() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let shell = format!(
            "<script type=\"module\" src=\"static/vite/assets/main-abc.js\"></script>{}",
            "x".repeat(200_000)
        );
        let config = reply(&format!("{{\"data\":\"{}\"}}", "x".repeat(200_000)));
        serve_once(listener, ready_surface(&shell, config));
        let result = probe_application_readiness(port, Some(42), "http", 2.0);
        assert_eq!(result["ready"], json!(true));
    }

    #[test]
    fn sign_in_shell_is_not_application_ready() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        serve_once(
            listener,
            ready_surface(
                "<h1>Sign in required</h1>",
                reply("{\"data\":{\"presets\":{}}}"),
            ),
        );
        let result = probe_application_readiness(port, Some(42), "http", 2.0);
        assert_eq!(result["liveness"], json!(true));
        assert_eq!(result["ready"], json!(false));
        assert!(result["readinessError"]
            .as_str()
            .unwrap_or_default()
            .contains("returned the sign-in page"));
    }

    #[test]
    fn private_and_multi_user_modes_accept_root_auth_challenge_and_verify_admin_shell() {
        for (mode, root_status) in [
            ("private", 401u16),
            ("private", 303u16),
            ("multi-user", 302u16),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            serve_once(
                listener,
                vec![
                    reply("{\"ok\":true,\"ready\":true,\"pid\":42,\"state\":\"ready\"}"),
                    reply_status(root_status, "<h1>Sign in required</h1>"),
                    reply_status(401, "{\"code\":\"unauthorized\"}"),
                    reply_status(401, "{\"code\":\"unauthorized\"}"),
                    reply(&format!("{{\"data\":{{\"mode\":\"{mode}\"}}}}")),
                    reply("<script type=\"module\" src=\"/static/vite/assets/admin-xyz.js\"></script>"),
                ],
            );
            let result = probe_application_readiness(port, Some(42), "http", 2.0);
            assert_eq!(
                result["liveness"],
                json!(true),
                "mode={mode} status={root_status}"
            );
            assert_eq!(
                result["ready"],
                json!(true),
                "mode={mode} status={root_status} err={}",
                result["readinessError"]
            );
        }
    }

    #[test]
    fn private_mode_rejects_unauthenticated_root_200_or_missing_admin_shell() {
        // Unauthenticated 200 on `/` in private mode must fail readiness.
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            serve_once(
                listener,
                vec![
                    reply("{\"ok\":true,\"ready\":true,\"pid\":42,\"state\":\"ready\"}"),
                    reply("<script type=\"module\" src=\"static/vite/assets/main-abc.js\"></script>"),
                    reply_status(401, "{\"code\":\"unauthorized\"}"),
                    reply_status(401, "{\"code\":\"unauthorized\"}"),
                    reply("{\"data\":{\"mode\":\"private\"}}"),
                    reply("<script type=\"module\" src=\"/static/vite/assets/admin-xyz.js\"></script>"),
                ],
            );
            let result = probe_application_readiness(port, Some(42), "http", 2.0);
            assert_eq!(result["ready"], json!(false));
            assert!(result["readinessError"]
                .as_str()
                .unwrap_or_default()
                .contains("expected 401/302/303 auth challenge in private mode"));
        }

        // Missing Vite entry on `/admin` in private mode must fail readiness.
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            serve_once(
                listener,
                vec![
                    reply("{\"ok\":true,\"ready\":true,\"pid\":42,\"state\":\"ready\"}"),
                    reply_status(401, "<h1>Sign in required</h1>"),
                    reply_status(401, "{\"code\":\"unauthorized\"}"),
                    reply_status(401, "{\"code\":\"unauthorized\"}"),
                    reply("{\"data\":{\"mode\":\"private\"}}"),
                    reply("<html><body>Admin without vite</body></html>"),
                ],
            );
            let result = probe_application_readiness(port, Some(42), "http", 2.0);
            assert_eq!(result["ready"], json!(false));
            assert!(result["readinessError"]
                .as_str()
                .unwrap_or_default()
                .contains("/admin did not include the Vite application entry"));
        }
    }

    #[test]
    fn missing_settings_route_is_not_application_ready() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        serve_once(
            listener,
            ready_surface(
                "<script type=\"module\" src=\"static/vite/assets/main-abc.js\"></script>",
                reply_status(404, "{\"code\":\"not_found\"}"),
            ),
        );
        let result = probe_application_readiness(port, Some(42), "http", 2.0);
        assert_eq!(result["liveness"], json!(true));
        assert_eq!(result["ready"], json!(false));
        assert!(result["readinessError"]
            .as_str()
            .unwrap_or_default()
            .contains("/api/v4/server-config -> HTTP 404"));
    }

    #[test]
    fn unready_worker_is_live_with_a_readiness_error() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        serve_once(
            listener,
            vec![reply("{\"ok\":false,\"ready\":false,\"state\":\"booting\",\"storage\":{\"state\":\"opening\"}}"), reply("{\"ok\":true,\"pid\":7}")],
        );
        let result = probe_application_readiness(port, Some(7), "http", 2.0);
        assert_eq!(result["liveness"], json!(true));
        assert_eq!(result["ready"], json!(false));
        assert_eq!(
            result["readinessError"],
            json!("application readiness failed: lifecycle=booting, storage=opening, HTTP 200")
        );
    }

    #[test]
    fn would_block_io_error_is_classified_as_a_timeout_not_raw_os_error() {
        let error = std::io::Error::from(std::io::ErrorKind::WouldBlock);
        let failure = io_failure(&error, Duration::from_secs(2));
        assert!(matches!(failure, ProbeFailure::Unreached { .. }));
        assert!(!failure.is_refused());
        let detail = failure.to_string();
        assert!(detail.contains("timed out"), "{detail}");
        assert!(!detail.contains("os error"), "{detail}");
        assert!(
            !detail.contains("Resource temporarily unavailable"),
            "{detail}"
        );
        let timed_out = io_failure(
            &std::io::Error::from(std::io::ErrorKind::TimedOut),
            Duration::from_secs(2),
        );
        assert!(timed_out.to_string().contains("timed out"), "{timed_out}");
    }

    #[test]
    fn real_read_timeout_is_classified_as_a_timeout_not_raw_os_error() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hold = std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                std::thread::sleep(Duration::from_millis(400));
                drop(stream);
            }
        });
        let failure = get_json_proof(port, "/api/ready", 0.05).unwrap_err();
        let detail = failure.to_string();
        assert!(
            matches!(failure, ProbeFailure::Unreached { .. }),
            "{detail}"
        );
        assert!(!failure.is_refused(), "{detail}");
        assert!(detail.contains("timed out"), "{detail}");
        assert!(!detail.contains("os error"), "{detail}");
        assert!(
            !detail.contains("Resource temporarily unavailable"),
            "{detail}"
        );
        hold.join().unwrap();
    }

    #[test]
    fn lightweight_readiness_probe_skips_auth_gated_surface_routes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen_paths = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_for_server = Arc::clone(&seen_paths);
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buffer = [0u8; 1024];
                let n = stream.read(&mut buffer).unwrap_or(0);
                let first_line = String::from_utf8_lossy(&buffer[..n])
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_owned();
                seen_for_server
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(first_line);
                let body = r#"{"ok":true,"ready":true,"pid":42,"state":"ready"}"#;
                let _ = stream.write_all(reply(body).as_bytes());
            }
        });
        let result = probe_application_readiness_with_surface(port, Some(42), "http", 2.0, false);
        server.join().unwrap();
        assert_eq!(result["liveness"], json!(true));
        assert_eq!(result["ready"], json!(true));
        assert_eq!(result["url"], json!(format!("http://localhost:{port}")));
        let paths = seen_paths.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            paths.len(),
            1,
            "expected only /api/ready request: {paths:?}"
        );
        assert!(
            paths[0].starts_with("GET /api/ready "),
            "unexpected probe request: {:?}",
            paths[0]
        );
    }

    #[test]
    fn auth_mode_timeout_with_root_303_does_not_report_spurious_root_failure() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let immediate = [
                reply("{\"ok\":true,\"ready\":true,\"pid\":42,\"state\":\"ready\"}"),
                reply_status(303, ""),
                reply_status(401, "{\"code\":\"unauthorized\"}"),
                reply_status(401, "{\"code\":\"unauthorized\"}"),
            ];
            for response in immediate {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buffer = [0u8; 1024];
                    let _ = stream.read(&mut buffer);
                    let _ = stream.write_all(response.as_bytes());
                }
            }
            // Hold `/api/v4/auth/mode` past the 0.1s probe timeout.
            if let Ok((stream, _)) = listener.accept() {
                std::thread::sleep(Duration::from_millis(350));
                drop(stream);
            }
        });
        let result = probe_application_readiness(port, Some(42), "http", 0.1);
        server.join().unwrap();
        assert_eq!(result["liveness"], json!(true));
        assert_eq!(result["ready"], json!(false));
        let detail = result["readinessError"].as_str().unwrap_or_default();
        assert!(
            detail.contains("/api/v4/auth/mode probe failed"),
            "expected auth/mode timeout in readinessError: {detail}"
        );
        assert!(
            !detail.contains("/ -> HTTP 303"),
            "must not emit spurious / -> HTTP 303 when auth/mode failed: {detail}"
        );
    }

    #[test]
    fn auth_mode_http_error_with_root_303_does_not_report_spurious_root_failure() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        serve_once(
            listener,
            vec![
                reply("{\"ok\":true,\"ready\":true,\"pid\":42,\"state\":\"ready\"}"),
                reply_status(303, ""),
                reply_status(401, "{\"code\":\"unauthorized\"}"),
                reply_status(401, "{\"code\":\"unauthorized\"}"),
                reply_status(500, "{\"error\":\"unavailable\"}"),
            ],
        );
        let result = probe_application_readiness(port, Some(42), "http", 2.0);
        assert_eq!(result["ready"], json!(false));
        let detail = result["readinessError"].as_str().unwrap_or_default();
        assert!(detail.contains("/api/v4/auth/mode -> HTTP 500"), "{detail}");
        assert!(
            !detail.contains("/ -> HTTP 303"),
            "must not emit spurious / -> HTTP 303 when auth/mode returned 500: {detail}"
        );
    }

    #[test]
    fn surface_probes_send_manager_probe_user_agent() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let captured_clone = std::sync::Arc::clone(&captured);
        let responses = ready_surface(
            "<script type=\"module\" src=\"static/vite/assets/main-abc.js\"></script>",
            reply_status(401, "{\"code\":\"unauthorized\"}"),
        );
        let server = std::thread::spawn(move || {
            for response in responses {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buffer = [0u8; 2048];
                    let n = stream.read(&mut buffer).unwrap_or(0);
                    captured_clone
                        .lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&buffer[..n]).into_owned());
                    let _ = stream.write_all(response.as_bytes());
                }
            }
        });
        let result = probe_application_readiness(port, Some(42), "http", 2.0);
        server.join().unwrap();
        assert_eq!(result["ready"], json!(true));
        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 5);
        for req in reqs.iter() {
            assert!(
                req.contains(&format!("User-Agent: {MANAGER_PROBE_USER_AGENT}\r\n")),
                "expected manager probe User-Agent in request:\n{req}"
            );
        }
    }
}
