//! Pure-Rust owner-scoped round-robin fair work lane scheduler & lifecycle counters.
//!
//! Mirrors `lib/agent_core/fair_work_lane.py`.
//! Strictly Design Principle 3 compliant: `idle_reuse_workers` (`max_workers`) only
//! bounds idle thread reuse, NEVER active execution admission.

use std::collections::{HashMap, HashSet, VecDeque};

use serde_json::{json, Value};

use crate::CoreError;

#[derive(Debug, Clone)]
struct QueuedJob {
    job_id: String,
    owner_key: String,
    queued_at: f64,
    started: bool,
    cancel_claimed: bool,
}

#[derive(Debug)]
pub struct FairLaneState {
    pub idle_reuse_workers: usize,
    pub queue_capacity: usize,
    pub idle_seconds: f64,
    pending_by_owner: HashMap<String, VecDeque<String>>,
    owner_cycle: VecDeque<String>,
    pending_count: usize,
    jobs_by_id: HashMap<String, QueuedJob>,
    running_ids: HashSet<String>,
    active: usize,
    accepted: u64,
    rejected: u64,
    cancelled: u64,
    retired: u64,
    peak_pending: usize,
    shutdown: bool,
}

impl FairLaneState {
    pub fn new(
        max_workers: i64,
        queue_capacity: i64,
        idle_seconds: f64,
    ) -> Result<Self, CoreError> {
        if max_workers <= 0 {
            return Err(CoreError::value("max_workers must be positive"));
        }
        if queue_capacity < 0 {
            return Err(CoreError::value("queue_capacity cannot be negative"));
        }
        if !idle_seconds.is_finite() || idle_seconds < 0.0 {
            return Err(CoreError::value("idle_seconds cannot be negative"));
        }
        Ok(Self {
            idle_reuse_workers: max_workers as usize,
            queue_capacity: 0, // Legacy argument cannot limit admission.
            idle_seconds,
            pending_by_owner: HashMap::new(),
            owner_cycle: VecDeque::new(),
            pending_count: 0,
            jobs_by_id: HashMap::new(),
            running_ids: HashSet::new(),
            active: 0,
            accepted: 0,
            rejected: 0,
            cancelled: 0,
            retired: 0,
            peak_pending: 0,
            shutdown: false,
        })
    }

    pub fn submit(
        &mut self,
        job_id: &str,
        owner_key: &str,
        front_of_owner_queue: bool,
        queued_at: f64,
    ) -> Result<Value, CoreError> {
        if job_id.is_empty() {
            return Err(CoreError::value("job_id must be non-empty"));
        }
        if self.shutdown {
            return Ok(json!({
                "ok": false,
                "reason": "shutdown",
                "error": "cannot submit after lane shutdown",
            }));
        }
        if self.jobs_by_id.contains_key(job_id) {
            return Ok(json!({
                "ok": false,
                "reason": "duplicate",
                "error": format!("work lane job already scheduled: {job_id}"),
            }));
        }
        let owner_q = self
            .pending_by_owner
            .entry(owner_key.to_owned())
            .or_insert_with(|| {
                self.owner_cycle.push_back(owner_key.to_owned());
                VecDeque::new()
            });
        if front_of_owner_queue {
            owner_q.push_front(job_id.to_owned());
        } else {
            owner_q.push_back(job_id.to_owned());
        }
        self.pending_count += 1;
        self.jobs_by_id.insert(
            job_id.to_owned(),
            QueuedJob {
                job_id: job_id.to_owned(),
                owner_key: owner_key.to_owned(),
                queued_at,
                started: false,
                cancel_claimed: false,
            },
        );
        self.accepted += 1;
        if self.pending_count > self.peak_pending {
            self.peak_pending = self.pending_count;
        }
        Ok(json!({
            "ok": true,
            "desired_workers": self.desired_workers(),
            "publish": self.publish_state(0),
        }))
    }

    pub fn rollback_submit(&mut self, job_id: &str) -> Value {
        let removed = self.remove_pending(job_id);
        self.jobs_by_id.remove(job_id);
        self.accepted = self.accepted.saturating_sub(1);
        self.rejected += 1;
        json!({
            "removed": removed,
            "desired_workers": self.desired_workers(),
            "publish": self.publish_state(0),
        })
    }

    fn remove_pending(&mut self, job_id: &str) -> bool {
        let owner_key = match self.jobs_by_id.get(job_id) {
            Some(j) => j.owner_key.clone(),
            None => return false,
        };
        let Some(owner_q) = self.pending_by_owner.get_mut(&owner_key) else {
            return false;
        };
        let Some(pos) = owner_q.iter().position(|id| id == job_id) else {
            return false;
        };
        owner_q.remove(pos);
        self.pending_count = self.pending_count.saturating_sub(1);
        if owner_q.is_empty() {
            self.pending_by_owner.remove(&owner_key);
            if let Some(cpos) = self.owner_cycle.iter().position(|o| o == &owner_key) {
                self.owner_cycle.remove(cpos);
            }
        }
        true
    }

    pub fn cancel_task(&mut self, job_id: &str) -> Value {
        let can_cancel = self.jobs_by_id.get(job_id).is_some_and(|j| !j.started);
        if !can_cancel || !self.remove_pending(job_id) {
            return json!({ "cancelled": false });
        }
        self.jobs_by_id.remove(job_id);
        self.cancelled += 1;
        json!({
            "cancelled": true,
            "publish": self.publish_state(0),
        })
    }

    pub fn forget_cancelled(&mut self, job_id: &str) -> Value {
        let Some(job) = self.jobs_by_id.get_mut(job_id) else {
            return json!({ "removed": false });
        };
        if job.started || job.cancel_claimed {
            return json!({ "removed": false });
        }
        job.cancel_claimed = true;
        if self.remove_pending(job_id) {
            self.jobs_by_id.remove(job_id);
            self.cancelled += 1;
            return json!({
                "removed": true,
                "publish": self.publish_state(0),
            });
        }
        json!({ "removed": false })
    }

    /// Pop next job in strict round-robin order across owners.
    pub fn pop_next(&mut self) -> Value {
        let Some(owner_key) = self.owner_cycle.pop_front() else {
            return json!({ "job_id": Value::Null });
        };
        let job_id = {
            let owner_q = self.pending_by_owner.get_mut(&owner_key).unwrap();
            let id = owner_q.pop_front().unwrap();
            if owner_q.is_empty() {
                self.pending_by_owner.remove(&owner_key);
            } else {
                self.owner_cycle.push_back(owner_key);
            }
            id
        };
        self.pending_count = self.pending_count.saturating_sub(1);
        let queued_at = self
            .jobs_by_id
            .get(&job_id)
            .map(|j| j.queued_at)
            .unwrap_or(0.0);
        json!({
            "job_id": job_id,
            "queued_at": queued_at,
        })
    }

    pub fn mark_started(&mut self, job_id: &str, accepted: bool) -> Value {
        if !accepted {
            if let Some(j) = self.jobs_by_id.get_mut(job_id) {
                j.cancel_claimed = true;
            }
            self.jobs_by_id.remove(job_id);
            self.cancelled += 1;
        } else {
            if let Some(j) = self.jobs_by_id.get_mut(job_id) {
                j.started = true;
            }
            self.running_ids.insert(job_id.to_owned());
            self.active += 1;
        }
        json!({
            "desired_workers": self.desired_workers(),
            "publish": self.publish_state(0),
        })
    }

    pub fn mark_finished(&mut self, job_id: &str) -> Value {
        self.running_ids.remove(job_id);
        self.jobs_by_id.remove(job_id);
        self.active = self.active.saturating_sub(1);
        json!({
            "desired_workers": self.desired_workers(),
            "publish": self.publish_state(0),
        })
    }

    pub fn record_retirement(&mut self) -> Value {
        self.retired += 1;
        json!({
            "desired_workers": self.desired_workers(),
            "publish": self.publish_state(0),
        })
    }

    pub fn shutdown(&mut self, cancel_pending: bool) -> Value {
        self.shutdown = true;
        let mut cancelled_ids = Vec::new();
        if cancel_pending {
            let candidates: Vec<String> = self
                .jobs_by_id
                .values()
                .filter(|j| !j.started)
                .map(|j| j.job_id.clone())
                .collect();
            for jid in candidates {
                if self.remove_pending(&jid) {
                    self.jobs_by_id.remove(&jid);
                    self.cancelled += 1;
                    cancelled_ids.push(jid);
                }
            }
        }
        json!({
            "cancelled_ids": cancelled_ids,
            "publish": self.publish_state(0),
        })
    }

    pub fn desired_workers(&self) -> usize {
        if self.shutdown {
            0
        } else {
            self.active + self.pending_count
        }
    }

    pub fn should_retire_idle(&self, resident_threads: usize) -> bool {
        resident_threads.saturating_sub(self.active) > self.idle_reuse_workers
    }

    pub fn publish_state(&self, resident_threads: usize) -> Value {
        json!({
            "workers": self.idle_reuse_workers.max(self.active + self.pending_count),
            "queued": self.pending_count,
            "active": self.active,
            "resident_threads": resident_threads,
        })
    }

    pub fn snapshot(&self, resident_threads: usize) -> Value {
        json!({
            "workers": self.idle_reuse_workers.max(self.active + self.pending_count),
            "idleReuseWorkers": self.idle_reuse_workers,
            "queueCapacity": self.queue_capacity,
            "idleSeconds": self.idle_seconds,
            "active": self.active,
            "queued": self.pending_count,
            "queuedOwners": self.pending_by_owner.len(),
            "residentThreads": resident_threads,
            "accepted": self.accepted,
            "rejected": self.rejected,
            "cancelled": self.cancelled,
            "retiredThreads": self.retired,
            "peakQueued": self.peak_pending,
            "shutdown": self.shutdown,
        })
    }

    pub fn pending_count(&self) -> usize {
        self.pending_count
    }

    pub fn is_shutdown(&self) -> bool {
        self.shutdown
    }

    /// Compound worker poll: returns `pop` (atomically popping next job),
    /// `retire`, `exit`, or `wait` with optional idle timeout.
    pub fn worker_poll(&mut self, resident_threads: usize, after_timeout: bool) -> Value {
        if self.pending_count > 0 {
            let popped = self.pop_next();
            return json!({
                "action": "pop",
                "job_id": popped["job_id"],
                "queued_at": popped["queued_at"],
            });
        }
        if self.should_retire_idle(resident_threads) || after_timeout {
            return json!({ "action": "retire" });
        }
        if self.shutdown {
            return json!({ "action": "exit" });
        }
        json!({
            "action": "wait",
            "timeout": if self.idle_seconds <= 0.0 { Value::Null } else { json!(self.idle_seconds) },
        })
    }

    pub fn attach_publish_and_desired(&self, mut val: Value, resident_threads: usize) -> Value {
        if let Some(obj) = val.as_object_mut() {
            obj.insert(
                "desired_workers".into(),
                Value::from(self.desired_workers()),
            );
            obj.insert("publish".into(), self.publish_state(resident_threads));
            obj.insert("shutdown".into(), Value::Bool(self.shutdown));
        }
        val
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_robin_across_owners_and_front_priority() {
        let mut lane = FairLaneState::new(2, 0, 5.0).unwrap();
        lane.submit("a1", "ownerA", false, 1.0).unwrap();
        lane.submit("a2", "ownerA", true, 2.0).unwrap(); // front of ownerA
        lane.submit("b1", "ownerB", false, 3.0).unwrap();

        assert_eq!(lane.pop_next()["job_id"], json!("a2"));
        assert_eq!(lane.pop_next()["job_id"], json!("b1"));
        assert_eq!(lane.pop_next()["job_id"], json!("a1"));
        assert_eq!(lane.pop_next()["job_id"], Value::Null);
    }

    #[test]
    fn cancel_and_shutdown_bookkeeping() {
        let mut lane = FairLaneState::new(1, 0, 0.0).unwrap();
        lane.submit("j1", "u1", false, 1.0).unwrap();
        lane.submit("j2", "u1", false, 2.0).unwrap();
        assert_eq!(lane.cancel_task("j1")["cancelled"], json!(true));
        let sd = lane.shutdown(true);
        assert_eq!(sd["cancelled_ids"], json!(["j2"]));
        let snap = lane.snapshot(0);
        assert_eq!(snap["cancelled"], json!(2));
        assert_eq!(snap["shutdown"], json!(true));
    }
}
