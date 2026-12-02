//! Bounded overlapping-snapshot admission registry, ported from
//! `lib/conversation_sync/snapshot_admission.py`.

use std::collections::HashMap;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const MAX_ACTIVE_SNAPSHOTS: usize = 256;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdmissionLease {
    pub identity_hex: String,
    pub generation: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdmissionDecision {
    pub allowed: bool,
    pub reason: &'static str,
    pub lease: Option<AdmissionLease>,
    pub should_log: bool,
    pub rejection_count: u64,
    pub active_count: usize,
}

/// Reject only overlapping snapshots from the same authenticated page.
#[derive(Clone, Debug)]
pub struct SnapshotAdmissionRegistry {
    max_active: usize,
    active: HashMap<String, u64>,
    generation: u64,
    rejected: u64,
    capacity_bypassed: u64,
    peak_active: usize,
}

impl SnapshotAdmissionRegistry {
    pub fn new(max_active: usize) -> Self {
        Self {
            max_active: max_active.clamp(1, MAX_ACTIVE_SNAPSHOTS),
            active: HashMap::new(),
            generation: 0,
            rejected: 0,
            capacity_bypassed: 0,
            peak_active: 0,
        }
    }

    pub fn max_active(&self) -> usize {
        self.max_active
    }

    pub fn identity_digest(
        user_id: i64,
        conversation_id: &str,
        page_id: &str,
        representation: &str,
    ) -> [u8; 32] {
        let material = format!("{user_id}\0{conversation_id}\0{page_id}\0{representation}");
        let digest = Sha256::digest(material.as_bytes());
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        out
    }

    pub fn identity_hex(
        user_id: i64,
        conversation_id: &str,
        page_id: &str,
        representation: &str,
    ) -> String {
        let bytes = Self::identity_digest(user_id, conversation_id, page_id, representation);
        let mut hex = String::with_capacity(64);
        for b in bytes {
            hex.push_str(&format!("{b:02x}"));
        }
        hex
    }

    pub fn enter(
        &mut self,
        user_id: i64,
        conversation_id: &str,
        page_id: &str,
        representation: &str,
    ) -> AdmissionDecision {
        let identity = Self::identity_hex(user_id, conversation_id, page_id, representation);
        if self.active.contains_key(&identity) {
            self.rejected += 1;
            let count = self.rejected;
            let should_log = count <= 2 || (count & (count - 1)) == 0;
            return AdmissionDecision {
                allowed: false,
                reason: "snapshot_in_flight",
                lease: None,
                should_log,
                rejection_count: count,
                active_count: self.active.len(),
            };
        }
        if self.active.len() >= self.max_active {
            self.capacity_bypassed += 1;
            return AdmissionDecision {
                allowed: true,
                reason: "capacity_bypass",
                lease: None,
                should_log: false,
                rejection_count: 0,
                active_count: self.active.len(),
            };
        }
        self.generation += 1;
        let gen = self.generation;
        self.active.insert(identity.clone(), gen);
        if self.active.len() > self.peak_active {
            self.peak_active = self.active.len();
        }
        AdmissionDecision {
            allowed: true,
            reason: "admitted",
            lease: Some(AdmissionLease {
                identity_hex: identity,
                generation: gen,
            }),
            should_log: false,
            rejection_count: 0,
            active_count: self.active.len(),
        }
    }

    pub fn release(&mut self, identity_hex: &str, generation: u64) {
        if self.active.get(identity_hex).copied() == Some(generation) {
            self.active.remove(identity_hex);
        }
    }

    pub fn active_count(&self) -> usize {
        self.active.len()
    }

    pub fn snapshot(&self) -> Value {
        json!({
            "capacity": self.max_active,
            "active": self.active.len(),
            "peakActive": self.peak_active,
            "rejected": self.rejected,
            "capacityBypassed": self.capacity_bypassed,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_overlap_and_bypasses_when_full() {
        let mut reg = SnapshotAdmissionRegistry::new(1);
        let first = reg.enter(1, "c1", "p1", "full");
        assert!(first.allowed);
        assert_eq!(first.reason, "admitted");
        let lease = first.lease.unwrap();

        let dup = reg.enter(1, "c1", "p1", "full");
        assert!(!dup.allowed);
        assert_eq!(dup.reason, "snapshot_in_flight");
        assert!(dup.should_log);

        let bypass = reg.enter(2, "c2", "p2", "full");
        assert!(bypass.allowed);
        assert_eq!(bypass.reason, "capacity_bypass");
        assert!(bypass.lease.is_none());

        reg.release(&lease.identity_hex, lease.generation + 1); // wrong gen
        assert_eq!(reg.active_count(), 1);
        reg.release(&lease.identity_hex, lease.generation);
        assert_eq!(reg.active_count(), 0);
    }
}
