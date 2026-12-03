//! Stateful pure-Rust `PushBusState` backoff, health, and reconnect policy.
//!
//! Mirrors `lib/agent_core/push_bus.py::RedisPushBus` and `make_push_bus`.

use serde_json::{json, Value};

#[derive(Debug, Clone)]
pub struct PushBusState {
    retry_min: f64,
    retry_max: f64,
    available: bool,
    subscriber_available: bool,
    next_retry_at: f64,
    retry_delay: f64,
    last_error: String,
    last_warn_at: f64,
}

impl PushBusState {
    pub fn new(available: bool, retry_min: f64, retry_max: f64) -> Self {
        let rmin = if retry_min.is_finite() && retry_min > 0.0 {
            retry_min
        } else {
            0.5
        };
        let rmax = if retry_max.is_finite() && retry_max >= rmin {
            retry_max
        } else {
            30.0_f64.max(rmin)
        };
        Self {
            retry_min: rmin,
            retry_max: rmax,
            available,
            subscriber_available: false,
            next_retry_at: 0.0,
            retry_delay: rmin,
            last_error: String::new(),
            last_warn_at: 0.0,
        }
    }

    pub fn mark_failed(
        &mut self,
        operation: &str,
        error_str: &str,
        now: f64,
        jitter_factor: f64,
    ) -> Value {
        self.available = false;
        self.subscriber_available = false;
        let factor = if jitter_factor.is_finite() && jitter_factor > 0.0 {
            jitter_factor
        } else {
            1.0
        };
        let delay = self.retry_delay * factor;
        self.next_retry_at = now + delay.max(0.05);
        self.retry_delay = (self.retry_delay * 2.0)
            .max(self.retry_min)
            .min(self.retry_max);
        self.last_error = format!("{operation}: {error_str}");
        let should_warn = (now - self.last_warn_at) >= 30.0;
        if should_warn {
            self.last_warn_at = now;
        }
        json!({
            "should_warn": should_warn,
            "reconnect_in_s": (self.next_retry_at - now).max(0.0),
            "next_retry_at": self.next_retry_at,
            "retry_delay": self.retry_delay,
            "last_error": self.last_error,
        })
    }

    pub fn can_dial(&self, stopped: bool, now: f64) -> bool {
        !stopped && now >= self.next_retry_at
    }

    pub fn mark_connected(&mut self) -> Value {
        let recovered = !self.last_error.is_empty();
        self.available = true;
        self.next_retry_at = 0.0;
        self.retry_delay = self.retry_min;
        self.last_error.clear();
        json!({ "recovered": recovered })
    }

    pub fn mark_subscribed(&mut self) -> bool {
        self.subscriber_available = true;
        self.available = true;
        self.retry_delay = self.retry_min;
        true
    }

    pub fn mark_unsubscribed(&mut self, clear_available: bool) -> bool {
        self.subscriber_available = false;
        if clear_available {
            self.available = false;
        }
        true
    }

    pub fn health(&self, has_client: bool, now: f64) -> Value {
        json!({
            "backend": "redis",
            "publisher_available": has_client && self.available,
            "subscriber_available": self.subscriber_available,
            "reconnect_in_s": (self.next_retry_at - now).max(0.0),
            "last_error": self.last_error,
        })
    }

    pub fn wait_seconds(&self, now: f64) -> f64 {
        (self.next_retry_at - now).max(0.05).min(self.retry_max)
    }

    pub fn get_retry_delay(&self) -> f64 {
        self.retry_delay
    }

    pub fn set_retry_delay(&mut self, delay: f64, next_retry_at: Option<f64>) {
        if delay.is_finite() && delay >= 0.0 {
            self.retry_delay = delay;
        }
        if let Some(at) = next_retry_at {
            if at.is_finite() {
                self.next_retry_at = at;
            }
        }
    }
}

pub fn select_push_bus_backend(raw_env: Option<&str>) -> &'static str {
    match raw_env.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("redis") => "redis",
        _ => "inproc",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bus_backoff_recovery_and_health() {
        let mut bus = PushBusState::new(false, 0.5, 30.0);
        let f1 = bus.mark_failed("connect", "refused", 100.0, 1.0);
        assert_eq!(f1["should_warn"], json!(true));
        assert!(!bus.can_dial(false, 100.2));
        assert!(bus.can_dial(false, 100.6));
        assert_eq!(bus.get_retry_delay(), 1.0);

        let f2 = bus.mark_failed("connect", "still down", 101.0, 1.0);
        assert_eq!(f2["should_warn"], json!(false));
        assert_eq!(bus.get_retry_delay(), 2.0);

        let conn = bus.mark_connected();
        assert_eq!(conn["recovered"], json!(true));
        assert_eq!(bus.get_retry_delay(), 0.5);
        bus.mark_subscribed();
        let h = bus.health(true, 102.0);
        assert_eq!(h["publisher_available"], json!(true));
        assert_eq!(h["subscriber_available"], json!(true));
        assert_eq!(h["reconnect_in_s"], json!(0.0));
        assert_eq!(select_push_bus_backend(Some(" REDIS ")), "redis");
        assert_eq!(select_push_bus_backend(None), "inproc");
    }
}
