//! Owner-scoped cooldown for directory grep scans proven too slow.
//!
//! Pure-Rust port of `lib/project_mod/grep_timeout_circuit.py`.

use serde::Serialize;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct CircuitDecision {
    pub remaining_seconds: f64,
    pub rejection_count: usize,
}

#[derive(Debug, Clone)]
struct CircuitEntry {
    key: String,
    blocked_until: f64,
    rejection_count: usize,
}

#[derive(Debug, Default)]
pub struct GrepTimeoutCircuit {
    entries: Vec<CircuitEntry>,
}

impl GrepTimeoutCircuit {
    pub fn new() -> Self {
        Self::default()
    }

    fn make_key(
        owner_user_id: Option<&str>,
        normalized_target: &str,
        include: Option<&str>,
    ) -> Option<String> {
        let owner = owner_user_id?;
        if owner.trim().is_empty() {
            return None;
        }
        let mut hasher = Sha256::new();
        hasher.update(owner.as_bytes());
        hasher.update(b"\0");
        hasher.update(normalized_target.as_bytes());
        hasher.update(b"\0");
        hasher.update(include.unwrap_or("").as_bytes());
        Some(hex::encode(hasher.finalize()))
    }

    fn prune(&mut self, now: f64, capacity: usize) {
        self.entries.retain(|e| e.blocked_until > now);
        if self.entries.len() > capacity {
            let excess = self.entries.len() - capacity;
            self.entries.drain(0..excess);
        }
    }

    pub fn check(
        &mut self,
        owner_user_id: Option<&str>,
        normalized_target: &str,
        include: Option<&str>,
        now: f64,
        cooldown_s: f64,
        capacity: usize,
    ) -> Option<CircuitDecision> {
        let key = Self::make_key(owner_user_id, normalized_target, include)?;
        if cooldown_s <= 0.0 {
            return None;
        }
        self.prune(now, capacity);
        let pos = self.entries.iter().position(|e| e.key == key)?;
        let mut entry = self.entries.remove(pos);
        entry.rejection_count += 1;
        let decision = CircuitDecision {
            remaining_seconds: (entry.blocked_until - now).max(0.0),
            rejection_count: entry.rejection_count,
        };
        self.entries.push(entry);
        Some(decision)
    }

    pub fn record_timeout(
        &mut self,
        owner_user_id: Option<&str>,
        normalized_target: &str,
        include: Option<&str>,
        now: f64,
        cooldown_s: f64,
        capacity: usize,
    ) {
        let Some(key) = Self::make_key(owner_user_id, normalized_target, include) else {
            return;
        };
        if cooldown_s <= 0.0 {
            return;
        }
        self.prune(now, capacity);
        if let Some(pos) = self.entries.iter().position(|e| e.key == key) {
            self.entries.remove(pos);
        }
        self.entries.push(CircuitEntry {
            key,
            blocked_until: now + cooldown_s,
            rejection_count: 0,
        });
        self.prune(now, capacity);
    }

    pub fn record_success(
        &mut self,
        owner_user_id: Option<&str>,
        normalized_target: &str,
        include: Option<&str>,
    ) {
        let Some(key) = Self::make_key(owner_user_id, normalized_target, include) else {
            return;
        };
        self.entries.retain(|e| e.key != key);
    }

    pub fn snapshot(&mut self, now: f64, cooldown_s: f64, capacity: usize) -> serde_json::Value {
        self.prune(now, capacity);
        let fast_rejections: usize = self.entries.iter().map(|e| e.rejection_count).sum();
        serde_json::json!({
            "activeEntries": self.entries.len(),
            "entryCapacity": capacity,
            "cooldownSeconds": cooldown_s,
            "fastRejections": fast_rejections,
        })
    }

    pub fn reset(&mut self) {
        self.entries.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn circuit_evicts_oldest_and_expires() {
        let mut c = GrepTimeoutCircuit::new();
        c.record_timeout(Some("u1"), "/a", None, 10.0, 300.0, 2);
        c.record_timeout(Some("u1"), "/b", None, 10.0, 300.0, 2);
        c.record_timeout(Some("u1"), "/c", None, 10.0, 300.0, 2);
        assert!(c.check(Some("u1"), "/a", None, 11.0, 300.0, 2).is_none());
        let hit = c.check(Some("u1"), "/b", None, 11.0, 300.0, 2).unwrap();
        assert_eq!(hit.rejection_count, 1);
        assert!(c.check(Some("u1"), "/b", None, 310.0, 300.0, 2).is_none());
    }
}
