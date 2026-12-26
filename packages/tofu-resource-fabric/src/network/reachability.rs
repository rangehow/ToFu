//! Directed node-to-target network reachability evidence (`tofu.network-observation/v1`).
//!
//! Fine-grained states distinguish `auth_required` (e.g. HTTP 401) and
//! `policy_denied` (e.g. HTTP 403 / data boundary) from `unavailable`.
//! Fresh real-request evidence always takes precedence over older or lower-trust
//! probe observations; expired observations evaluate to `stale`.

use crate::access::AccessKind;
use crate::error::{codes, FabricError, Result};
use crate::ids::NodeId;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReachabilityState {
    Unknown,
    Reachable,
    AuthRequired,
    Unavailable,
    PolicyDenied,
    Degraded,
    Stale,
}

impl ReachabilityState {
    pub fn is_usable(self) -> bool {
        matches!(self, Self::Reachable | Self::Degraded)
    }

    pub fn is_non_bypassable_denial(self) -> bool {
        matches!(self, Self::PolicyDenied | Self::AuthRequired)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Reachable => "reachable",
            Self::AuthRequired => "auth_required",
            Self::Unavailable => "unavailable",
            Self::PolicyDenied => "policy_denied",
            Self::Degraded => "degraded",
            Self::Stale => "stale",
        }
    }
}

/// Classify an HTTP status code into a fine-grained reachability state.
///
/// HTTP 401 means the service IS reachable but requires credentials (`auth_required`),
/// never `unavailable`. HTTP 403 maps to `policy_denied`.
pub fn classify_http_status(status: u16) -> ReachabilityState {
    match status {
        200..=399 => ReachabilityState::Reachable,
        401 => ReachabilityState::AuthRequired,
        403 | 451 => ReachabilityState::PolicyDenied,
        408 | 429 | 500..=599 => ReachabilityState::Degraded,
        // Other 4xx responses (e.g. 400/404/405) still prove transport reachability.
        400..=499 => ReachabilityState::Reachable,
        _ => ReachabilityState::Unknown,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceSource {
    Probe,
    RealRequest,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkObservation {
    pub source_node_id: NodeId,
    pub target: String,
    pub access_kind: AccessKind,
    pub protocol: String,
    pub state: ReachabilityState,
    pub evidence_source: EvidenceSource,
    pub observed_at: f64,
    pub ttl_seconds: f64,
    #[serde(default)]
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl NetworkObservation {
    pub fn validate(&self) -> Result<()> {
        if self.target.is_empty()
            || self.target.len() > 512
            || self.target.bytes().any(|b| b == 0 || b < 0x20)
        {
            return Err(FabricError::new(
                codes::INVALID,
                "network observation target must be 1..=512 printable bytes",
            ));
        }
        if self.protocol.is_empty() || self.protocol.len() > 64 {
            return Err(FabricError::new(
                codes::INVALID,
                "network observation protocol must be 1..=64 bytes",
            ));
        }
        if !self.observed_at.is_finite() || self.observed_at < 0.0 {
            return Err(FabricError::new(
                codes::INVALID,
                "observed_at must be finite and non-negative",
            ));
        }
        if !self.ttl_seconds.is_finite() || self.ttl_seconds < 1.0 {
            return Err(FabricError::new(
                codes::INVALID,
                "ttl_seconds must be finite and >= 1",
            ));
        }
        if let Some(status) = self.http_status {
            if !(100..=599).contains(&status) {
                return Err(FabricError::new(
                    codes::INVALID,
                    format!("invalid http_status {status}"),
                ));
            }
        }
        if let Some(latency) = self.latency_ms {
            if !latency.is_finite() || latency < 0.0 {
                return Err(FabricError::new(
                    codes::INVALID,
                    "latency_ms must be finite and non-negative",
                ));
            }
        }
        if let Some(detail) = &self.detail {
            if detail.len() > 512 {
                return Err(FabricError::new(
                    codes::INVALID,
                    "observation detail exceeds 512 bytes",
                ));
            }
        }
        Ok(())
    }

    pub fn is_expired(&self, now: f64) -> bool {
        if !now.is_finite() || !self.observed_at.is_finite() || !self.ttl_seconds.is_finite() {
            return true;
        }
        let expires_at = self.observed_at + self.ttl_seconds;
        !expires_at.is_finite() || now > expires_at
    }

    /// Evaluate the effective state at `now` and node liveness.
    ///
    /// An offline source node cannot provide live network access; an expired
    /// observation becomes `stale`.
    pub fn effective_state(&self, now: f64, source_online: bool) -> ReachabilityState {
        if !source_online {
            return ReachabilityState::Unavailable;
        }
        if self.is_expired(now) {
            return ReachabilityState::Stale;
        }
        self.state
    }
}

/// Whether `incoming` should replace `current` for the same `(source_node_id, target)`.
///
/// Rules:
/// 1. An observation that is already expired at `now` never replaces a non-expired one.
/// 2. A `Probe` never overwrites a live `RealRequest` whose timestamp is >= the probe's
///    (or whose `revision` is higher when timestamps tie), and an older probe never
///    overwrites newer real-request evidence.
/// 3. A `RealRequest` overwrites a `Probe` whenever its `observed_at` is at least as
///    recent (or when the probe is already stale).
/// 4. Within the same evidence source, strictly newer `observed_at` (or equal timestamp
///    with higher `revision`) wins.
pub fn should_replace(
    current: &NetworkObservation,
    incoming: &NetworkObservation,
    now: f64,
) -> bool {
    if !now.is_finite() || !incoming.observed_at.is_finite() || !incoming.ttl_seconds.is_finite() {
        return false;
    }
    if !current.observed_at.is_finite() || !current.ttl_seconds.is_finite() {
        return true;
    }
    let current_expired = current.is_expired(now);
    let incoming_expired = incoming.is_expired(now);
    if incoming_expired && !current_expired {
        return false;
    }
    if current_expired && !incoming_expired {
        return true;
    }
    match (current.evidence_source, incoming.evidence_source) {
        (EvidenceSource::RealRequest, EvidenceSource::Probe) => {
            // A probe can only replace real-request evidence if it is strictly newer
            // AND real-request evidence is older AND the probe wasn't captured earlier.
            // Even then, prefer strictly newer timestamp AND never regress revision.
            incoming.observed_at > current.observed_at && incoming.revision > current.revision
        }
        (EvidenceSource::Probe, EvidenceSource::RealRequest) => {
            incoming.observed_at >= current.observed_at
        }
        _ => {
            incoming.observed_at > current.observed_at
                || (incoming.observed_at == current.observed_at
                    && incoming.revision >= current.revision)
        }
    }
}

/// Directed `(source_node_id, target) -> NetworkObservation` table.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReachabilityTable {
    entries: BTreeMap<(NodeId, String), NetworkObservation>,
}

impl ReachabilityTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_observations(observations: &[NetworkObservation], now: f64) -> Result<Self> {
        let mut table = Self::new();
        for observation in observations {
            table.ingest(observation.clone(), now)?;
        }
        Ok(table)
    }

    /// Ingest one observation, returning `true` if it updated the table.
    pub fn ingest(&mut self, observation: NetworkObservation, now: f64) -> Result<bool> {
        observation.validate()?;
        let key = (
            observation.source_node_id.clone(),
            observation.target.clone(),
        );
        match self.entries.get(&key) {
            Some(existing) if !should_replace(existing, &observation, now) => Ok(false),
            _ => {
                self.entries.insert(key, observation);
                Ok(true)
            }
        }
    }

    pub fn get(&self, source: &NodeId, target: &str) -> Option<&NetworkObservation> {
        self.entries.get(&(source.clone(), target.to_string()))
    }

    pub fn state_at(
        &self,
        source: &NodeId,
        target: &str,
        now: f64,
        source_online: bool,
    ) -> ReachabilityState {
        if !source_online {
            return ReachabilityState::Unavailable;
        }
        match self.get(source, target) {
            Some(obs) => obs.effective_state(now, source_online),
            None => ReachabilityState::Unknown,
        }
    }

    pub fn targets(&self) -> BTreeSet<String> {
        self.entries
            .keys()
            .map(|(_, target)| target.clone())
            .collect()
    }

    pub fn observations_for_node(&self, node_id: &NodeId) -> Vec<&NetworkObservation> {
        self.entries
            .iter()
            .filter(|((source, _), _)| source == node_id)
            .map(|(_, obs)| obs)
            .collect()
    }

    pub fn all(&self) -> Vec<&NetworkObservation> {
        self.entries.values().collect()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReachabilityCell {
    pub target: String,
    pub state: ReachabilityState,
    pub evidence_source: EvidenceSource,
    pub observed_at: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReachabilityMatrixRow {
    pub node_id: NodeId,
    pub online: bool,
    pub cells: Vec<ReachabilityCell>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReachabilityMatrix {
    pub generated_at: f64,
    pub targets: Vec<String>,
    pub rows: Vec<ReachabilityMatrixRow>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs(
        node: &str,
        target: &str,
        state: ReachabilityState,
        source: EvidenceSource,
        observed_at: f64,
        ttl_seconds: f64,
        revision: u64,
    ) -> NetworkObservation {
        NetworkObservation {
            source_node_id: NodeId::parse(node).unwrap(),
            target: target.into(),
            access_kind: AccessKind::Native,
            protocol: "https".into(),
            state,
            evidence_source: source,
            observed_at,
            ttl_seconds,
            revision,
            http_status: None,
            latency_ms: Some(12.0),
            detail: None,
        }
    }

    #[test]
    fn http_401_is_auth_required_not_unavailable() {
        assert_eq!(classify_http_status(401), ReachabilityState::AuthRequired);
        assert_eq!(classify_http_status(403), ReachabilityState::PolicyDenied);
        assert_eq!(classify_http_status(200), ReachabilityState::Reachable);
        assert_eq!(classify_http_status(503), ReachabilityState::Degraded);
    }

    #[test]
    fn stale_probe_never_overwrites_fresh_real_request() {
        let mut table = ReachabilityTable::new();
        let real = obs(
            "overseas-b",
            "registered:github",
            ReachabilityState::Reachable,
            EvidenceSource::RealRequest,
            1000.0,
            300.0,
            5,
        );
        let stale_probe = obs(
            "overseas-b",
            "registered:github",
            ReachabilityState::Unavailable,
            EvidenceSource::Probe,
            950.0,
            60.0,
            1,
        );
        assert!(table.ingest(real, 1010.0).unwrap());
        assert!(!table.ingest(stale_probe, 1010.0).unwrap());
        assert_eq!(
            table.state_at(
                &NodeId::parse("overseas-b").unwrap(),
                "registered:github",
                1010.0,
                true
            ),
            ReachabilityState::Reachable
        );
    }

    #[test]
    fn offline_node_forces_unavailable_even_with_cached_reachable() {
        let mut table = ReachabilityTable::new();
        table
            .ingest(
                obs(
                    "overseas-b",
                    "registered:github",
                    ReachabilityState::Reachable,
                    EvidenceSource::RealRequest,
                    1000.0,
                    300.0,
                    1,
                ),
                1005.0,
            )
            .unwrap();
        assert_eq!(
            table.state_at(
                &NodeId::parse("overseas-b").unwrap(),
                "registered:github",
                1005.0,
                false
            ),
            ReachabilityState::Unavailable
        );
    }

    #[test]
    fn nan_timestamps_fail_closed_and_stale_real_request_does_not_overwrite_newer_probe() {
        let newer_probe = obs(
            "overseas-b",
            "registered:github",
            ReachabilityState::Unavailable,
            EvidenceSource::Probe,
            1020.0,
            300.0,
            1,
        );
        let older_real_higher_rev = obs(
            "overseas-b",
            "registered:github",
            ReachabilityState::Reachable,
            EvidenceSource::RealRequest,
            1000.0,
            300.0,
            99,
        );
        assert!(newer_probe.is_expired(f64::NAN));
        assert!(!should_replace(
            &newer_probe,
            &older_real_higher_rev,
            f64::NAN
        ));
        assert!(!should_replace(
            &newer_probe,
            &older_real_higher_rev,
            1025.0
        ));
    }
}
