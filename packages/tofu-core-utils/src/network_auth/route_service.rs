//! Trusted host adapter for the shared network.route_candidates/report callbacks.
//! It runs probe I/O outside the authority lock and exposes only admitted routes.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant, SystemTime};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use url::Url;

use super::origin_key;
use super::route_health::{
    ProbeMethod, ProbeTicket, RequestTicket, RouteFailure, RouteHealth, RouteObservation,
    ScheduledProbe, COLD_PROBE_TIMEOUT, PROBE_CONNECT_TIMEOUT, PROBE_READ_TIMEOUT,
};
use super::route_specs::{
    read_settings, NetworkRoutePolicy, ProxyEnvironment, RequestRoute, RoutePolicyError, RouteScope,
};

/// Why route admission produced no attemptable candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteUnavailableReason {
    /// No applicable route exists for the destination/scope (unconfigured).
    NotConfigured,
    /// Policy resolved candidates, but every one is currently unhealthy or
    /// quota-exhausted.
    AllUnhealthy,
}

impl RouteUnavailableReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotConfigured => "not_configured",
            Self::AllUnhealthy => "all_unhealthy",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::NotConfigured => "No outbound network route is configured",
            Self::AllUnhealthy => "All configured outbound network routes are unhealthy",
        }
    }

    pub fn retryable(self) -> bool {
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteServiceError {
    Forbidden,
    InvalidRequest,
    InvalidReport,
    Unavailable,
    Policy(RoutePolicyError),
    RouteUnavailable(RouteUnavailableReason),
}

impl RouteServiceError {
    /// Wire shape for the existing host binding's error reply. A policy
    /// failure is a handled callback error, distinct from an absent binding.
    pub fn binding_error(self) -> Value {
        let (kind, message) = match self {
            Self::Forbidden => ("error", "Network callback owner is not authorized"),
            Self::InvalidRequest => ("invalid", "Invalid network route query"),
            Self::InvalidReport => ("invalid", "Invalid network route observation"),
            Self::Unavailable => ("error", "Network route authority is stopped"),
            Self::Policy(_) => ("error", "Network route policy could not be evaluated"),
            Self::RouteUnavailable(reason) => ("error", reason.message()),
        };
        json!({"kind": kind, "message": message})
    }
}

pub struct ProbeRequest {
    pub url: Url,
    pub proxy_url: Option<Url>,
    pub method: ProbeMethod,
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
    stopping: Arc<AtomicBool>,
}

impl ProbeRequest {
    pub fn cancelled(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }
}

/// Probes use exactly the supplied route, no origin authentication and no
/// redirect/retry. Implementations honor both deadlines and shutdown.
pub trait RouteProbe: Send + Sync {
    fn probe(&self, request: ProbeRequest) -> Option<u16>;
}

pub trait ProxyVault: Send + Sync {
    /// Reads one access-authorized existing credential, without logging it.
    fn resolve(&self, name: &str) -> Option<String>;
}

/// Optional background auto-heal callback invoked when an origin exhausts all
/// healthy routes (e.g., to trigger Mihomo/Clash controller rotation or
/// in-memory `tofu-egress` bypass).
pub type ExhaustionHealHook = Arc<dyn Fn(&str) + Send + Sync>;

const EXHAUSTION_HEAL_COOLDOWN: Duration = Duration::from_secs(60);

struct CachedSettings {
    stamp: Option<(SystemTime, u64)>,
    value: Value,
}

struct State {
    topology: Option<[u8; 32]>,
    generation: u64,
    health: RouteHealth,
    cached_settings: Option<CachedSettings>,
    last_heal_by_origin: HashMap<String, Instant>,
}

pub struct OutboundRouteService {
    owner_id: u64,
    config_dir: PathBuf,
    environment: ProxyEnvironment,
    direct_hosts: Vec<String>,
    vault: Arc<dyn ProxyVault>,
    probe: Arc<dyn RouteProbe>,
    signing_key: [u8; 32],
    state: Mutex<State>,
    changed: Condvar,
    stopping: Arc<AtomicBool>,
    exhaustion_hook: Mutex<Option<ExhaustionHealHook>>,
}

impl OutboundRouteService {
    /// Owns one host tenant's route policy. The callback transport authenticates
    /// the owner before invoking dispatch. Supply a fresh signing key for this
    /// service instance so reports cannot cross process epochs.
    pub fn new(
        owner_id: u64,
        config_dir: PathBuf,
        environment: ProxyEnvironment,
        direct_hosts: Vec<String>,
        vault: Arc<dyn ProxyVault>,
        probe: Arc<dyn RouteProbe>,
        signing_key: [u8; 32],
        jitter: fn(Duration) -> Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            owner_id,
            config_dir,
            environment,
            direct_hosts,
            vault,
            probe,
            signing_key,
            state: Mutex::new(State {
                topology: None,
                generation: 0,
                health: RouteHealth::new(0, jitter),
                cached_settings: None,
                last_heal_by_origin: HashMap::new(),
            }),
            changed: Condvar::new(),
            stopping: Arc::new(AtomicBool::new(false)),
            exhaustion_hook: Mutex::new(None),
        })
    }

    /// Install an origin-coalesced callback triggered on route exhaustion
    /// (cooldown 60s per origin) so local proxy controllers can self-heal in
    /// the background without stalling concurrent traffic.
    pub fn set_exhaustion_hook(&self, hook: ExhaustionHealHook) {
        let mut slot = self
            .exhaustion_hook
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *slot = Some(hook);
    }

    fn maybe_trigger_exhaustion_heal(&self, state: &mut State, destination: &Url) {
        let hook = self
            .exhaustion_hook
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let Some(hook) = hook else {
            return;
        };
        let origin = origin_key(destination.as_str());
        if origin.is_empty() {
            return;
        }
        let now = Instant::now();
        if state
            .last_heal_by_origin
            .get(&origin)
            .is_some_and(|last| now.saturating_duration_since(*last) < EXHAUSTION_HEAL_COOLDOWN)
        {
            return;
        }
        state.last_heal_by_origin.insert(origin, now);
        let url_str = destination.as_str().to_owned();
        let _ = std::thread::Builder::new()
            .name("tofu-mihomo-heal".into())
            .spawn(move || hook(&url_str));
    }

    /// The caller passes the authenticated owner from the callback session,
    /// never from request JSON. The returned proxy address stays on that host binding.
    pub fn dispatch(
        self: &Arc<Self>,
        authenticated_owner: u64,
        method: &str,
        payload: &Value,
    ) -> Result<Value, RouteServiceError> {
        if authenticated_owner == 0 || authenticated_owner != self.owner_id {
            return Err(RouteServiceError::Forbidden);
        }
        if self.stopping.load(Ordering::Acquire) {
            return Err(RouteServiceError::Unavailable);
        }
        match method {
            "network.route_candidates" => self.candidates(payload),
            "network.report" => self.report(payload),
            "network.recovery_delay" => self.recovery_delay(payload),
            _ => Err(RouteServiceError::InvalidRequest),
        }
    }

    pub fn close(&self) {
        // Update the predicate while holding the waiter's lock, so a cold
        // waiter cannot miss shutdown between checking and waiting.
        let _state = self.lock_state();
        self.stopping.store(true, Ordering::Release);
        self.changed.notify_all();
    }

    fn lock_state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn refresh(&self, state: &mut State) -> Result<NetworkRoutePolicy, RouteServiceError> {
        let settings_path = self.config_dir.join("server_config.json");
        let file_stamp = std::fs::metadata(&settings_path)
            .ok()
            .and_then(|meta| meta.modified().ok().map(|mtime| (mtime, meta.len())));
        let settings = if let (Some(stamp), Some(cached)) = (file_stamp, &state.cached_settings) {
            if cached.stamp == Some(stamp) {
                cached.value.clone()
            } else {
                let fresh = read_settings(&self.config_dir).map_err(RouteServiceError::Policy)?;
                state.cached_settings = Some(CachedSettings {
                    stamp: Some(stamp),
                    value: fresh.clone(),
                });
                fresh
            }
        } else {
            let fresh = read_settings(&self.config_dir).map_err(RouteServiceError::Policy)?;
            state.cached_settings = Some(CachedSettings {
                stamp: file_stamp,
                value: fresh.clone(),
            });
            fresh
        };
        let topology = json!({
            "proxy_config": settings["proxy_config"],
            "proxy_pool": settings["proxy_pool"],
            "proxy_bypass_domains": settings["proxy_bypass_domains"],
        });
        let fingerprint = Sha256::digest(topology.to_string()).into();
        let generation = if state.topology == Some(fingerprint) {
            state.generation
        } else {
            state
                .generation
                .checked_add(1)
                .ok_or(RouteServiceError::Unavailable)?
        };
        let policy = NetworkRoutePolicy::from_settings(
            &settings,
            self.environment.clone(),
            self.direct_hosts.iter().cloned(),
            generation,
        )
        .map_err(RouteServiceError::Policy)?;
        if generation != state.generation {
            state.generation = generation;
            state.health.advance_generation(generation);
            state.topology = Some(fingerprint);
            self.changed.notify_all();
        }
        Ok(policy)
    }

    fn candidates(self: &Arc<Self>, payload: &Value) -> Result<Value, RouteServiceError> {
        let (destination, scope) = parse_query(payload)?;
        let deadline = Instant::now() + COLD_PROBE_TIMEOUT;
        let mut state = self.lock_state();
        loop {
            if self.stopping.load(Ordering::Acquire) {
                return Err(RouteServiceError::Unavailable);
            }
            let policy = self.refresh(&mut state)?;
            let generation = state.generation;
            let routes = policy
                .specs(&destination, scope, RequestRoute::Managed, |name| {
                    self.vault.resolve(name)
                })
                .map_err(RouteServiceError::Policy)?;
            if routes.is_empty() {
                return Err(RouteServiceError::RouteUnavailable(
                    RouteUnavailableReason::NotConfigured,
                ));
            }
            let admission = state
                .health
                .admit(&destination, &routes, generation, Instant::now(), false)
                .map_err(|_| RouteServiceError::InvalidRequest)?;
            let mut probe_submission_failed = false;
            let within_deadline = Instant::now() < deadline;
            for probe in admission.probes {
                if within_deadline {
                    probe_submission_failed |= !self.start_probe(&mut state, probe);
                } else {
                    state.health.cancel_probe(probe.ticket);
                }
            }
            if !admission.routes.is_empty() {
                return Ok(Value::Array(admission.routes.into_iter().map(|entry| {
                    json!({
                        "route_id": entry.route.id,
                        "label": entry.route.pool_id.as_ref().map_or_else(
                            || if entry.route.proxy_url().is_some() {"environment proxy".into()} else {"direct".into()},
                            |id| format!("proxy {id}"),
                        ),
                        "mode": if entry.route.proxy_url().is_some() {"proxy"} else {"direct"},
                        "priority": entry.route.priority,
                        "pool_id": entry.route.pool_id,
                        "proxy_url": entry.route.proxy_url().map(Url::as_str),
                        "report_token": self.sign(&entry.ticket),
                    })
                }).collect()));
            }
            if !admission.probes_pending || Instant::now() >= deadline {
                self.maybe_trigger_exhaustion_heal(&mut state, &destination);
                return Err(RouteServiceError::RouteUnavailable(
                    RouteUnavailableReason::AllUnhealthy,
                ));
            }
            if probe_submission_failed {
                continue;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(RouteServiceError::RouteUnavailable(
                    RouteUnavailableReason::AllUnhealthy,
                ));
            }
            let (next, _) = self
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|error| error.into_inner());
            state = next;
        }
    }

    fn start_probe(self: &Arc<Self>, state: &mut State, probe: ScheduledProbe<'_>) -> bool {
        let (method, ticket) = (probe.method, probe.ticket);
        let request = ProbeRequest {
            url: probe.url,
            proxy_url: probe.route.proxy_url().cloned(),
            method,
            connect_timeout: PROBE_CONNECT_TIMEOUT,
            read_timeout: PROBE_READ_TIMEOUT,
            stopping: Arc::clone(&self.stopping),
        };
        let report_to = Arc::downgrade(self);
        let transport = Arc::clone(&self.probe);
        // Keep the ticket available for cancellation if thread submission itself fails.
        let ticket = Arc::new(Mutex::new(Some(ticket)));
        let worker_ticket = Arc::clone(&ticket);
        let started = std::thread::Builder::new()
            .name("tofu-outbound-probe".into())
            .spawn(move || {
                let mut completion = ProbeCompletion {
                    report_to,
                    ticket: worker_ticket,
                };
                let started = Instant::now();
                let observation = if request.cancelled() {
                    None
                } else {
                    let status = transport.probe(request);
                    let latency = started.elapsed().as_secs_f64() * 1000.0;
                    Some(
                        status.map_or(RouteObservation::Failed(RouteFailure::Network), |status| {
                            method.response(status, Some(latency))
                        }),
                    )
                };
                completion.finish(observation);
            })
            .is_ok();
        if !started {
            if let Some(ticket) = ticket
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take()
            {
                state.health.report_probe(
                    ticket,
                    RouteObservation::Failed(RouteFailure::Network),
                    Instant::now(),
                );
            }
            self.changed.notify_all();
        }
        started
    }

    fn recovery_delay(&self, payload: &Value) -> Result<Value, RouteServiceError> {
        let (destination, scope) = parse_query(payload)?;
        let mut state = self.lock_state();
        let policy = self.refresh(&mut state)?;
        let routes = policy
            .specs(&destination, scope, RequestRoute::Managed, |name| {
                self.vault.resolve(name)
            })
            .map_err(RouteServiceError::Policy)?;
        let duration = state
            .health
            .retry_delay(&destination, &routes, Instant::now())
            .map(|duration| {
                u64::try_from(duration.as_millis())
                    .unwrap_or(u64::MAX)
                    .max(1)
            });
        Ok(json!({"delay_ms": duration}))
    }

    fn report(&self, payload: &Value) -> Result<Value, RouteServiceError> {
        let token = payload["route"]["report_token"]
            .as_str()
            .ok_or(RouteServiceError::InvalidReport)?;
        let ticket = self.verify(token).ok_or(RouteServiceError::InvalidReport)?;
        let url = payload["url"]
            .as_str()
            .ok_or(RouteServiceError::InvalidReport)?;
        if ticket.origin != origin_key(url)
            || payload["route_id"].as_str() != Some(ticket.id.as_str())
            || payload["route"]["route_id"].as_str() != Some(ticket.id.as_str())
            || !ticket.matches_proxy_url(payload["route"]["proxy_url"].as_str())
        {
            return Err(RouteServiceError::InvalidReport);
        }
        let observation = match payload["ok"].as_bool() {
            Some(true) => RouteObservation::Reachable {
                latency_ms: payload["latency_ms"].as_f64(),
                quality: 0,
            },
            Some(false) => RouteObservation::Failed(match payload["failure"].as_str() {
                Some("proxy_authentication") => RouteFailure::ProxyAuthentication,
                Some("midstream") => RouteFailure::Midstream,
                _ => RouteFailure::Network,
            }),
            None => return Err(RouteServiceError::InvalidReport),
        };
        let mut state = self.lock_state();
        if self.stopping.load(Ordering::Acquire) {
            return Err(RouteServiceError::Unavailable);
        }
        self.refresh(&mut state)?;
        let accepted = state
            .health
            .report_request(ticket, observation, Instant::now());
        self.changed.notify_all();
        Ok(json!({"accepted": accepted}))
    }

    fn sign(&self, ticket: &RequestTicket) -> String {
        let ticket = serde_json::to_vec(ticket).expect("serializable route report ticket");
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.signing_key).expect("HMAC signing key");
        mac.update(&ticket);
        let authentication = mac.finalize().into_bytes();
        format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(ticket),
            URL_SAFE_NO_PAD.encode(authentication)
        )
    }

    fn verify(&self, token: &str) -> Option<RequestTicket> {
        let (ticket, signature) = token.split_once('.')?;
        let ticket = URL_SAFE_NO_PAD.decode(ticket).ok()?;
        let signature = URL_SAFE_NO_PAD.decode(signature).ok()?;
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.signing_key).ok()?;
        mac.update(&ticket);
        mac.verify_slice(&signature).ok()?;
        serde_json::from_slice(&ticket).ok()
    }
}

impl Drop for OutboundRouteService {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
    }
}

// A panicking transport or a cancelled probe must relinquish its exact claim.
struct ProbeCompletion {
    report_to: Weak<OutboundRouteService>,
    ticket: Arc<Mutex<Option<ProbeTicket>>>,
}

impl ProbeCompletion {
    fn finish(&mut self, observation: Option<RouteObservation>) {
        let Some(service) = self.report_to.upgrade() else {
            return;
        };
        let Some(ticket) = self
            .ticket
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        else {
            return;
        };
        let mut state = service.lock_state();
        match observation.filter(|_| !service.stopping.load(Ordering::Acquire)) {
            Some(observation) => {
                state
                    .health
                    .report_probe(ticket, observation, Instant::now());
            }
            None => state.health.cancel_probe(ticket),
        }
        service.changed.notify_all();
    }
}

impl Drop for ProbeCompletion {
    fn drop(&mut self) {
        self.finish(Some(RouteObservation::Failed(RouteFailure::Network)));
    }
}

fn parse_query(payload: &Value) -> Result<(Url, Option<RouteScope>), RouteServiceError> {
    let payload = payload
        .as_object()
        .ok_or(RouteServiceError::InvalidRequest)?;
    if payload
        .keys()
        .any(|key| !matches!(key.as_str(), "url" | "scope"))
    {
        return Err(RouteServiceError::InvalidRequest);
    }
    let destination = Url::parse(
        payload
            .get("url")
            .and_then(Value::as_str)
            .ok_or(RouteServiceError::InvalidRequest)?,
    )
    .map_err(|_| RouteServiceError::InvalidRequest)?;
    let scope = match payload.get("scope") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if value == "global" => Some(RouteScope::Global),
        Some(Value::String(value)) if value == "subscription" => Some(RouteScope::Subscription),
        _ => return Err(RouteServiceError::InvalidRequest),
    };
    Ok((destination, scope))
}
