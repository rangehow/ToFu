//! Native binding of the shared outbound route authority to the existing reqwest transport.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tofu_core_utils::network_auth::route_health::ProbeMethod;
use tofu_core_utils::network_auth::route_service::{
    OutboundRouteService, ProbeRequest, ProxyVault, RouteProbe,
};
use tofu_core_utils::network_auth::route_specs::ProxyEnvironment;
use tofu_storage_client::CredentialFiles;
use tokio::runtime::Handle;

use crate::callback::BindingCalls;
use crate::errors::CallError;

use super::{client_builder, NetworkClient};

struct NativeProxyVault(CredentialFiles);

impl ProxyVault for NativeProxyVault {
    fn resolve(&self, name: &str) -> Option<String> {
        // Channel and skill credentials have separate use authorities. A proxy
        // entry can select a normal vault entry or the Settings-managed proxy key.
        let name = name.trim().to_ascii_lowercase();
        if name.starts_with("channel.") || name.starts_with("skill.") {
            return None;
        }
        self.0.read_vault_entry(&name).ok().flatten()
    }
}

struct HttpRouteProbe(Handle);

impl HttpRouteProbe {
    fn run_on_owner(
        &self,
        operation: impl std::future::Future<Output = Option<u16>> + Send + 'static,
    ) -> Option<u16> {
        // The route authority waits on a plain OS thread. Run reqwest I/O on
        // the owner's runtime so shutdown cancels it with other runtime tasks.
        self.0.block_on(self.0.spawn(operation)).ok().flatten()
    }
}

impl RouteProbe for HttpRouteProbe {
    fn probe(&self, request: ProbeRequest) -> Option<u16> {
        if request.cancelled() {
            return None;
        }
        self.run_on_owner(async move {
            if request.cancelled() {
                return None;
            }
            let status = probe_once(
                request.url.as_str(),
                request.proxy_url.as_ref().map(|url| url.as_str()),
                request.method,
                request.connect_timeout,
                request.read_timeout,
            )
            .await;
            status.filter(|_| !request.cancelled())
        })
    }
}

fn effective_probe_phase_timeouts(
    proxy: Option<&str>,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> (Duration, Duration) {
    // For proxied origins, local TCP connect to the proxy is sub-millisecond
    // while upstream HTTP CONNECT / SOCKS5 negotiation, remote DNS/TCP, and
    // end-to-end TLS handshake can sit inside a single `connect_timeout` OR
    // `read_timeout` wait. Keep `.timeout(connect_timeout + read_timeout)` as
    // the exact total probe ceiling without cutting off healthy overseas proxy
    // handshakes early on an individual sub-phase timer.
    if proxy.is_some() {
        let total = connect_timeout.saturating_add(read_timeout);
        (total, total)
    } else {
        (connect_timeout, read_timeout)
    }
}

async fn probe_once(
    url: &str,
    proxy: Option<&str>,
    method: ProbeMethod,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Option<u16> {
    let total_timeout = connect_timeout.saturating_add(read_timeout);
    let (phase_connect, phase_read) =
        effective_probe_phase_timeouts(proxy, connect_timeout, read_timeout);
    let client = client_builder(proxy)
        .ok()?
        .connect_timeout(phase_connect)
        .read_timeout(phase_read)
        .timeout(total_timeout)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .ok()?;
    let builder = match method {
        ProbeMethod::Head => client.head(url),
        ProbeMethod::SubscriptionPost => client.post(url).json(&serde_json::json!({})),
    };
    Some(builder.send().await.ok()?.status().as_u16())
}

/// A trusted host supplies its authenticated owner, configuration directory,
/// runtime and a process-unique report key. No per-call JSON can change these.
pub struct NativeNetworkOptions {
    pub owner_id: u64,
    pub config_dir: PathBuf,
    pub environment: ProxyEnvironment,
    pub direct_hosts: Vec<String>,
    pub report_key: [u8; 32],
    pub backoff_jitter: fn(Duration) -> Duration,
}

pub struct NativeNetworkBinding {
    owner_id: u64,
    service: Arc<OutboundRouteService>,
    other_callbacks: Option<Arc<dyn BindingCalls>>,
}

impl NativeNetworkBinding {
    /// Bind an owner and Settings directory using the current process's proxy
    /// environment, fresh report authentication key and shared backoff jitter.
    pub fn for_process(
        owner_id: u64,
        config_dir: PathBuf,
        runtime: Handle,
        other_callbacks: Option<Arc<dyn BindingCalls>>,
    ) -> io::Result<Arc<Self>> {
        if owner_id == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "missing native network owner",
            ));
        }
        let mut report_key = [0; 32];
        getrandom::fill(&mut report_key)
            .map_err(|_| io::Error::other("cannot create native network report key"))?;
        Ok(Self::new(
            NativeNetworkOptions {
                owner_id,
                config_dir,
                environment: ProxyEnvironment::capture(),
                direct_hosts: Vec::new(),
                report_key,
                backoff_jitter: native_backoff_jitter,
            },
            runtime,
            other_callbacks,
        ))
    }

    pub fn new(
        options: NativeNetworkOptions,
        runtime: Handle,
        other_callbacks: Option<Arc<dyn BindingCalls>>,
    ) -> Arc<Self> {
        let owner_id = options.owner_id;
        let vault = NativeProxyVault(CredentialFiles::in_config_dir(&options.config_dir));
        let service = OutboundRouteService::new(
            owner_id,
            options.config_dir,
            options.environment,
            options.direct_hosts,
            Arc::new(vault),
            Arc::new(HttpRouteProbe(runtime)),
            options.report_key,
            options.backoff_jitter,
        );
        service.set_exhaustion_hook(Arc::new(|url| {
            let outcome =
                tofu_core_utils::network_auth::mihomo_healer::heal_discovered_controller_for_url(
                    url,
                );
            if !matches!(
                outcome,
                tofu_core_utils::network_auth::mihomo_healer::HealOutcome::NoAction { .. }
            ) {
                eprintln!("tofu-mcp network auto-heal ({url}): {outcome:?}");
            }
        }));
        Arc::new(Self {
            owner_id,
            service,
            other_callbacks,
        })
    }

    pub fn exact_client(self: &Arc<Self>, scope: Option<String>) -> NetworkClient {
        NetworkClient::exact(self.clone(), scope)
    }

    pub fn close(&self) {
        self.service.close();
    }
}

impl Drop for NativeNetworkBinding {
    fn drop(&mut self) {
        self.service.close();
    }
}

#[async_trait]
impl BindingCalls for NativeNetworkBinding {
    async fn ask(&self, method: &str, params: Value) -> Result<Value, CallError> {
        if !matches!(
            method,
            "network.route_candidates" | "network.report" | "network.recovery_delay"
        ) {
            return match &self.other_callbacks {
                Some(binding) => binding.ask(method, params).await,
                None => Err(CallError::Unavailable(
                    "callback handler is not bound".into(),
                )),
            };
        }
        let owner = self.owner_id;
        let service = self.service.clone();
        let method = method.to_owned();
        tokio::task::spawn_blocking(move || service.dispatch(owner, &method, &params))
            .await
            .map_err(|_| CallError::Error("Network route callback terminated".into()))?
            .map_err(|error| {
                let reply = error.binding_error();
                CallError::from_kind(
                    reply["kind"].as_str().unwrap_or("error"),
                    reply["message"]
                        .as_str()
                        .unwrap_or("Network route callback failed"),
                )
            })
    }

    fn supports_elicitation(&self) -> bool {
        self.other_callbacks
            .as_ref()
            .is_some_and(|binding| binding.supports_elicitation())
    }
}

fn native_backoff_jitter(delay: std::time::Duration) -> std::time::Duration {
    // The shared network owner jitters circuit backoff by 0.8–1.2.
    let factor = getrandom::u64().map_or(1.0, |value| 0.8 + 0.4 * (value as f64 / u64::MAX as f64));
    delay.mul_f64(factor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_probe_cancels_when_its_owner_runtime_has_stopped() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let probe = HttpRouteProbe(runtime.handle().clone());
        drop(runtime);

        assert_eq!(
            probe.run_on_owner(async {
                tokio::time::sleep(Duration::ZERO).await;
                Some(200)
            }),
            None
        );
    }

    #[test]
    fn native_proxy_vault_opens_only_non_reserved_exact_entries() {
        // Fixed synthetic Fernet vector for "fixture:mock-secret".
        const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
        const FIXTURE: &str = "gAAAAABlU_EAAAECAwQFBgcICQoLDA0ODx6vuqqkaj_x9I2IATGWIzSDM3VvDaN4Z8rFvk1e88035RYleWoXsEvswbFsVzysnumE17sWPT1r6e0WOXLGIjc=";
        let dir = tempfile::tempdir().unwrap();
        let files = CredentialFiles::in_config_dir(dir.path());
        std::fs::write(&files.vault_key, KEY).unwrap();
        std::fs::write(
            &files.vault_store,
            serde_json::json!({"entries": {
                "proxy_local_auth": {"ct": FIXTURE},
                "channel.u7.github.token": {"ct": FIXTURE},
                "skill.private": {"ct": FIXTURE},
            }})
            .to_string(),
        )
        .unwrap();
        let vault = NativeProxyVault(files);
        assert_eq!(
            vault.resolve("proxy_local_auth").as_deref(),
            Some("fixture:mock-secret")
        );
        assert_eq!(vault.resolve(" CHANNEL.U7.GITHUB.TOKEN "), None);
        assert_eq!(vault.resolve("skill.private"), None);
        assert_eq!(vault.resolve("missing"), None);
    }

    #[tokio::test]
    async fn exact_http_probe_sends_only_head_and_does_not_follow_redirects() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let fixture = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut socket = BufReader::new(socket);
            let mut headers = String::new();
            loop {
                let mut line = String::new();
                assert_ne!(socket.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                headers.push_str(&line);
            }
            write!(
                socket.get_mut(),
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://127.0.0.1:9/changed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ).unwrap();
            headers
        });
        let status = probe_once(
            "http://destination.test/",
            Some(&format!("http://fixture:mock-secret@{address}")),
            ProbeMethod::Head,
            Duration::from_secs(2),
            Duration::from_secs(3),
        )
        .await;
        let headers = fixture.join().unwrap();
        assert_eq!(status, Some(307));
        assert!(headers.starts_with("HEAD http://destination.test/ HTTP/1.1"));
        assert!(headers
            .to_ascii_lowercase()
            .contains("proxy-authorization: basic "));
        assert!(!headers.to_ascii_lowercase().contains("\r\nauthorization:"));
    }

    #[test]
    fn proxied_probe_phase_budgets_use_total_probe_timeout() {
        assert_eq!(
            effective_probe_phase_timeouts(None, Duration::from_secs(2), Duration::from_secs(3)),
            (Duration::from_secs(2), Duration::from_secs(3))
        );
        assert_eq!(
            effective_probe_phase_timeouts(
                Some("http://127.0.0.1:17890"),
                Duration::from_secs(2),
                Duration::from_secs(3),
            ),
            (Duration::from_secs(5), Duration::from_secs(5))
        );
    }

    #[tokio::test]
    async fn proxied_probe_succeeds_when_response_exceeds_read_timeout_but_fits_total_budget() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let fixture = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut socket = BufReader::new(socket);
            loop {
                let mut line = String::new();
                if socket.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
            }
            // Exceeds both connect_timeout (200ms) and read_timeout (300ms),
            // while completing well inside total_timeout (500ms).
            std::thread::sleep(Duration::from_millis(360));
            let _ = write!(
                socket.get_mut(),
                "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        });

        let status = probe_once(
            "http://destination.test/",
            Some(&format!("http://{address}")),
            ProbeMethod::Head,
            Duration::from_millis(200),
            Duration::from_millis(300),
        )
        .await;
        fixture.join().unwrap();
        assert_eq!(status, Some(200));
    }

    #[tokio::test]
    async fn proxied_https_connect_probe_survives_past_direct_connect_timeout() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::time::Instant;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let delay = Duration::from_millis(220);
        let fixture = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut socket = BufReader::new(socket);
            let mut request_line = String::new();
            assert_ne!(socket.read_line(&mut request_line).unwrap(), 0);
            loop {
                let mut line = String::new();
                if socket.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
            }
            // Delay longer than `connect_timeout` (100ms) while staying well inside
            // `connect_timeout + read_timeout` (100ms + 800ms = 900ms).
            std::thread::sleep(delay);
            let _ = write!(
                socket.get_mut(),
                "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            request_line
        });

        let started = Instant::now();
        let _ = probe_once(
            "https://destination.test/",
            Some(&format!("http://{address}")),
            ProbeMethod::Head,
            Duration::from_millis(100),
            Duration::from_millis(800),
        )
        .await;
        let elapsed = started.elapsed();
        let request_line = fixture.join().unwrap();
        assert!(
            request_line.starts_with("CONNECT destination.test:443 HTTP/1.1"),
            "expected CONNECT request, got: {request_line:?}"
        );
        assert!(
            elapsed >= delay,
            "proxied CONNECT probe aborted early at {elapsed:?} before {delay:?}"
        );
    }
}
