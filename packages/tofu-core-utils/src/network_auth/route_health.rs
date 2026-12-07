//! Process-local probe admission and outcome state for the shared outbound authority.
//! The host owns execution, time and cancellation. This module opens no sockets.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use url::Url;

use super::route_specs::RouteSpec;
use super::{is_subscription_host, origin_key, rank_route_ids};

// Existing network_routes.py recovery policy. Cache bounds apply only to
// observations. Probe admission has no hardware-based concurrency limits.
const HEALTH_CACHE_ORIGINS: usize = 64;
const HEALTH_CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const HEALTH_REFRESH: Duration = Duration::from_secs(60);
const NETWORK_BACKOFF_SECONDS: &[u64] = &[5, 15, 30, 60, 120];
const POLICY_BACKOFF: Duration = Duration::from_secs(300);
const EWMA_ALPHA: f64 = 0.3;

/// Bounds the first usable-route race for a cold origin. The host may return a
/// healthy cached route immediately and keep due probes running in the background.
pub const COLD_PROBE_TIMEOUT: Duration = Duration::from_millis(5500);
pub const PROBE_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
pub const PROBE_READ_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteFailure {
    Network,
    PolicyBlocked,
    ProxyAuthentication,
    Midstream,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RouteObservation {
    Reachable {
        latency_ms: Option<f64>,
        quality: u32,
    },
    Failed(RouteFailure),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeMethod {
    Head,
    SubscriptionPost,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdmissionError {
    InvalidOrigin,
    StaleTopology,
}

pub struct RouteAdmission<'a> {
    /// Only routes the transport can attempt, in shared rank order.
    pub routes: Vec<AdmittedRoute<'a>>,
    /// The host starts every returned probe, or calls cancel_probe on submission failure.
    pub probes: Vec<ScheduledProbe<'a>>,
    /// Includes probes from this call and probes already running for these routes.
    pub probes_pending: bool,
    /// Earliest circuit reopening, if every route is currently unavailable.
    pub retry_at: Option<Instant>,
}

pub struct ScheduledProbe<'a> {
    pub route: &'a RouteSpec,
    /// Credential-free destination. Probe transports apply no origin auth and follow no redirects.
    pub url: Url,
    pub method: ProbeMethod,
    pub ticket: ProbeTicket,
}

impl ScheduledProbe<'_> {
    pub fn response(&self, status: u16, latency_ms: Option<f64>) -> RouteObservation {
        self.method.response(status, latency_ms)
    }
}

impl ProbeMethod {
    pub(super) fn response(self, status: u16, latency_ms: Option<f64>) -> RouteObservation {
        match status {
            403 if self == Self::SubscriptionPost => {
                RouteObservation::Failed(RouteFailure::PolicyBlocked)
            }
            407 => RouteObservation::Failed(RouteFailure::ProxyAuthentication),
            100..=599 => RouteObservation::Reachable {
                latency_ms,
                quality: 0,
            },
            _ => RouteObservation::Failed(RouteFailure::Network),
        }
    }
}

pub struct AdmittedRoute<'a> {
    pub route: &'a RouteSpec,
    pub ticket: RequestTicket,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct RequestTicket {
    pub(super) origin: String,
    pub(super) id: String,
    identity: [u8; 32],
    generation: u64,
    binding_epoch: u64,
    sequence: u64,
}

impl RequestTicket {
    pub(super) fn matches_proxy_url(&self, proxy_url: Option<&str>) -> bool {
        self.identity == proxy_identity(proxy_url)
    }
}

pub struct ProbeTicket {
    route: RequestTicket,
    probe_id: u64,
    request_revision: u64,
}

#[derive(Default)]
struct Health {
    identity: [u8; 32],
    binding_epoch: u64,
    last_report_sequence: u64,
    reachable: bool,
    quality: u32,
    ewma_ms: Option<f64>,
    last_observation: Option<Instant>,
    circuit_until: Option<Instant>,
    backoff_step: usize,
    request_revision: u64,
    inflight: Option<u64>,
}

impl Health {
    fn circuit_open(&self, now: Instant) -> bool {
        self.circuit_until.is_some_and(|at| at > now)
    }

    fn observe(
        &mut self,
        observation: RouteObservation,
        from_probe: bool,
        now: Instant,
        jitter: fn(Duration) -> Duration,
    ) {
        self.last_observation = Some(now);
        match observation {
            RouteObservation::Reachable {
                latency_ms,
                quality,
            } => {
                self.reachable = true;
                self.circuit_until = None;
                if !from_probe {
                    self.backoff_step = 0;
                }
                self.quality = if from_probe {
                    quality
                } else {
                    self.quality.max(quality)
                };
                if let Some(latency) =
                    latency_ms.filter(|latency| latency.is_finite() && *latency > 0.0)
                {
                    self.ewma_ms = Some(self.ewma_ms.map_or(latency, |prior| {
                        EWMA_ALPHA * latency + (1.0 - EWMA_ALPHA) * prior
                    }));
                }
            }
            RouteObservation::Failed(failure) => {
                self.reachable = false;
                self.circuit_until = match failure {
                    RouteFailure::Midstream if !from_probe => None,
                    RouteFailure::PolicyBlocked | RouteFailure::ProxyAuthentication => {
                        now.checked_add(POLICY_BACKOFF)
                    }
                    _ => {
                        let current_step = self.backoff_step;
                        self.backoff_step =
                            (current_step + 1).min(NETWORK_BACKOFF_SECONDS.len() - 1);
                        now.checked_add(jitter(Duration::from_secs(
                            NETWORK_BACKOFF_SECONDS[current_step],
                        )))
                    }
                };
            }
        }
    }
}

struct OriginHealth {
    routes: HashMap<String, Health>,
    preferred: String,
    touched: Instant,
}

/// One instance is shared across all native consumers in a process. Callers
/// synchronize admission and reports at the authority boundary.
pub struct RouteHealth {
    origins: HashMap<String, OriginHealth>,
    generation: u64,
    next_sequence: u64,
    jitter: fn(Duration) -> Duration,
}

impl RouteHealth {
    /// The host supplies its existing network-backoff jitter. Tests use a fixed clock and identity jitter.
    pub fn new(generation: u64, jitter: fn(Duration) -> Duration) -> Self {
        Self {
            origins: HashMap::new(),
            generation,
            next_sequence: 0,
            jitter,
        }
    }

    /// A repeat observation of the same configuration leaves measurements intact.
    pub fn advance_generation(&mut self, generation: u64) {
        if generation > self.generation {
            self.origins.clear();
            self.generation = generation;
        }
    }

    pub fn admit<'a>(
        &mut self,
        destination: &Url,
        routes: &'a [RouteSpec],
        generation: u64,
        now: Instant,
        force_probe: bool,
    ) -> Result<RouteAdmission<'a>, AdmissionError> {
        if generation != self.generation {
            return Err(AdmissionError::StaleTopology);
        }
        let origin = origin_key(destination.as_str());
        let mut probe_url = Url::parse(&origin).map_err(|_| AdmissionError::InvalidOrigin)?;
        let method = if destination.host_str().is_some_and(is_subscription_host) {
            probe_url.set_path(destination.path());
            ProbeMethod::SubscriptionPost
        } else {
            ProbeMethod::Head
        };

        self.evict_idle(&origin, now);
        let entry = self
            .origins
            .entry(origin.clone())
            .or_insert_with(|| OriginHealth {
                routes: HashMap::new(),
                preferred: String::new(),
                touched: now,
            });
        entry.touched = now;
        let mut admission = RouteAdmission {
            routes: Vec::new(),
            probes: Vec::new(),
            probes_pending: false,
            retry_at: None,
        };
        let mut distinct = HashSet::new();
        let mut ranked = Vec::new();
        let mut evidence = Map::new();

        // An explicitly pinned route or a direct-only policy has already made
        // its route decision and does not participate in the adaptive race.
        let fixed =
            matches!(routes, [route] if route.proxy_url().is_none() || route.id == "explicit");
        for route in routes
            .iter()
            .filter(|route| distinct.insert(route.id.as_str()))
        {
            let mut ticket = RequestTicket {
                origin: origin.clone(),
                id: route.id.clone(),
                identity: route_identity(route),
                generation,
                binding_epoch: 0,
                sequence: 0,
            };
            let state = entry.routes.entry(route.id.clone()).or_default();
            if state.identity != ticket.identity || state.binding_epoch == 0 {
                self.next_sequence = self.next_sequence.checked_add(1).expect("route sequence");
                *state = Health {
                    identity: ticket.identity,
                    binding_epoch: self.next_sequence,
                    ..Health::default()
                };
                if entry.preferred == route.id {
                    entry.preferred.clear();
                }
            }
            ticket.binding_epoch = state.binding_epoch;
            if fixed || (state.reachable && !state.circuit_open(now)) {
                self.next_sequence = self.next_sequence.checked_add(1).expect("route sequence");
                ticket.sequence = self.next_sequence;
            }
            if fixed {
                admission.routes.push(AdmittedRoute { route, ticket });
                continue;
            }
            if state.reachable && !state.circuit_open(now) {
                ranked.push(json!({"route_id": route.id, "priority": route.priority}));
                evidence.insert(
                    route.id.clone(),
                    json!({"quality": state.quality, "ewma_ms": state.ewma_ms}),
                );
                admission.routes.push(AdmittedRoute {
                    route,
                    ticket: ticket.clone(),
                });
            }
            let due = force_probe
                || (!state.circuit_open(now)
                    && (!state.reachable
                        || state.last_observation.is_none_or(|last| {
                            now.saturating_duration_since(last) >= HEALTH_REFRESH
                        })));
            if due && state.inflight.is_none() {
                self.next_sequence = self
                    .next_sequence
                    .checked_add(1)
                    .expect("route probe ticket identity");
                let probe_id = self.next_sequence;
                state.inflight = Some(probe_id);
                admission.probes.push(ScheduledProbe {
                    route,
                    url: probe_url.clone(),
                    method,
                    ticket: ProbeTicket {
                        route: ticket,
                        probe_id,
                        request_revision: state.request_revision,
                    },
                });
            }
            admission.probes_pending |= state.inflight.is_some();
            if let Some(at) = state.circuit_until.filter(|at| *at > now) {
                admission.retry_at = Some(admission.retry_at.map_or(at, |other| at.min(other)));
            }
        }
        if !ranked.is_empty() {
            let ranking = rank_route_ids(
                &Value::Array(ranked),
                &Value::Object(evidence),
                &entry.preferred,
            );
            if let Some(preferred) = ranking["preferred"].as_str() {
                entry.preferred = preferred.into();
            }
            let order: HashMap<&str, usize> = ranking["ordered"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .enumerate()
                .map(|(position, id)| (id, position))
                .collect();
            admission
                .routes
                .sort_by_key(|candidate| order[candidate.route.id.as_str()]);
        }
        if !admission.routes.is_empty() {
            admission.retry_at = None;
        }
        Ok(admission)
    }

    /// Read the earliest current network circuit reopening without starting probes.
    pub fn retry_delay(
        &self,
        destination: &Url,
        routes: &[RouteSpec],
        now: Instant,
    ) -> Option<Duration> {
        let state = self.origins.get(&origin_key(destination.as_str()))?;
        routes
            .iter()
            .filter_map(|route| {
                let health = state.routes.get(&route.id)?;
                if health.identity != route_identity(route) {
                    return None;
                }
                let when = health.circuit_until?;
                (when > now).then(|| when.saturating_duration_since(now))
            })
            .min()
    }

    pub fn report_request(
        &mut self,
        ticket: RequestTicket,
        observation: RouteObservation,
        now: Instant,
    ) -> bool {
        let jitter = self.jitter;
        let Some((entry, state)) = self.report_target(&ticket) else {
            return false;
        };
        if ticket.sequence <= state.last_report_sequence {
            return false;
        }
        state.last_report_sequence = ticket.sequence;
        state.request_revision = state.request_revision.saturating_add(1);
        state.observe(observation, false, now, jitter);
        if !state.reachable && *entry == ticket.id {
            entry.clear();
        }
        true
    }

    pub fn report_probe(
        &mut self,
        ticket: ProbeTicket,
        observation: RouteObservation,
        now: Instant,
    ) -> bool {
        let jitter = self.jitter;
        let Some((preferred, state)) = self.report_target(&ticket.route) else {
            return false;
        };
        if state.inflight != Some(ticket.probe_id) {
            return false;
        }
        state.inflight = None;
        if state.request_revision != ticket.request_revision {
            return false;
        }
        state.observe(observation, true, now, jitter);
        if !state.reachable && *preferred == ticket.route.id {
            preferred.clear();
        }
        true
    }

    pub fn cancel_probe(&mut self, ticket: ProbeTicket) {
        if let Some((_, state)) = self.report_target(&ticket.route) {
            if state.inflight == Some(ticket.probe_id) {
                state.inflight = None;
            }
        }
    }

    fn report_target(&mut self, ticket: &RequestTicket) -> Option<(&mut String, &mut Health)> {
        if ticket.generation != self.generation {
            return None;
        }
        let origin = self.origins.get_mut(&ticket.origin)?;
        let route = origin.routes.get_mut(&ticket.id)?;
        (route.identity == ticket.identity && route.binding_epoch == ticket.binding_epoch)
            .then_some((&mut origin.preferred, route))
    }

    fn evict_idle(&mut self, current: &str, now: Instant) {
        let retained =
            |entry: &OriginHealth| entry.routes.values().any(|route| route.inflight.is_some());
        self.origins.retain(|origin, entry| {
            origin == current
                || retained(entry)
                || now.saturating_duration_since(entry.touched) < HEALTH_CACHE_TTL
        });
        let target_size = HEALTH_CACHE_ORIGINS - usize::from(!self.origins.contains_key(current));
        while self.origins.len() > target_size {
            let oldest = self
                .origins
                .iter()
                .filter(|(origin, entry)| origin.as_str() != current && !retained(entry))
                .min_by_key(|(_, entry)| entry.touched)
                .map(|(origin, _)| origin.clone());
            let Some(oldest) = oldest else { break };
            self.origins.remove(&oldest);
        }
    }
}

fn route_identity(route: &RouteSpec) -> [u8; 32] {
    proxy_identity(route.proxy_url().map(Url::as_str))
}

fn proxy_identity(proxy_url: Option<&str>) -> [u8; 32] {
    Sha256::digest(proxy_url.unwrap_or_default()).into()
}
