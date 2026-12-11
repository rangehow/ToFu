//! Derive the next timer deadline from the selected authority's active index.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tofu_core_rs::engine::serve::{ACTION_WAIT_MS, FAILURE_BACKOFF_MS, HORIZON_REANCHOR_MS};
use tofu_front_host::routes::{scheduler::advance_due_timers, NativeRoutes};
use tofu_storage_client::{Cancellation, StorageError, StorageV2Client};
use tokio::sync::Notify;

use crate::logging::Logger;

/// Deduplicates repeated storage-unavailable / recovery error codes until a
/// healthy pass resets the state, preventing log spam while preserving every
/// state transition.
#[derive(Default)]
struct WarningDeduper {
    last_code: Option<String>,
}

impl WarningDeduper {
    fn should_warn(&mut self, code: &str) -> bool {
        if self.last_code.as_deref() == Some(code) {
            false
        } else {
            self.last_code = Some(code.to_owned());
            true
        }
    }

    fn reset(&mut self) {
        self.last_code = None;
    }
}

#[derive(Default)]
pub(crate) struct Stop {
    token: Cancellation,
    changed: Notify,
}

impl Stop {
    pub(crate) fn cancel(&self) {
        self.token.cancel();
        self.changed.notify_one();
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.token.is_cancelled()
    }

    pub(crate) async fn cancelled(&self) {
        if !self.is_cancelled() {
            self.changed.notified().await;
        }
    }
}

pub(crate) async fn run(
    routes: &NativeRoutes,
    owner: u64,
    storage: &Arc<StorageV2Client>,
    stop: Arc<Stop>,
    logger: &Logger,
) {
    let deduper = Mutex::new(WarningDeduper::default());
    let pass_had_error = AtomicBool::new(false);
    let report_error = |code: &str| {
        pass_had_error.store(true, Ordering::Relaxed);
        let should_log = deduper
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .should_warn(code);
        if should_log {
            logger.warn("server.timer_recovery", &[("code", code.to_owned())]);
        }
    };
    let reset_warnings = || {
        deduper.lock().unwrap_or_else(|e| e.into_inner()).reset();
    };
    // Capture the commit cursor before reading the index so a creation
    // concurrent with our first pass cannot leave the service asleep.
    let mut cursor = watch(
        storage,
        &stop,
        Value::Null,
        now_ms().saturating_add(ACTION_WAIT_MS),
    )
    .await
    .unwrap_or(Value::Null);
    let mut first = true;
    while !stop.is_cancelled() {
        pass_had_error.store(false, Ordering::Relaxed);
        let horizon =
            match advance_due_timers(routes, owner, || stop.is_cancelled(), report_error).await {
                Ok(horizon) => {
                    if !pass_had_error.load(Ordering::Relaxed) {
                        reset_warnings();
                    }
                    if first && !stop.is_cancelled() {
                        first = false;
                        logger.info("server.timer_recovery.completed", &[]);
                    }
                    horizon
                }
                Err(error) => {
                    report_error(&error.code);
                    Some(now_ms().saturating_add(FAILURE_BACKOFF_MS))
                }
            };
        if stop.is_cancelled() {
            return;
        }
        let limit = now_ms().saturating_add(HORIZON_REANCHOR_MS);
        let deadline = horizon.map_or(limit, |when| when.min(limit));
        match watch(storage, &stop, cursor.clone(), deadline).await {
            Ok(next) => {
                cursor = next;
                reset_warnings();
            }
            Err(_) if stop.is_cancelled() => return,
            Err(error) if error.code == "database_timeout" => {}
            Err(error) => {
                report_error(&error.code);
                let backoff = if error.code == "database_unsupported" {
                    deadline.saturating_sub(now_ms())
                } else {
                    FAILURE_BACKOFF_MS
                };
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(backoff)) => {}
                    _ = stop.changed.notified() => return,
                }
            }
        }
    }
}

async fn watch(
    storage: &Arc<StorageV2Client>,
    stop: &Arc<Stop>,
    cursor: Value,
    deadline: u64,
) -> Result<Value, StorageError> {
    let storage = Arc::clone(storage);
    let stop = Arc::clone(stop);
    tokio::task::spawn_blocking(move || storage.timer_schedule_watch(cursor, deadline, &stop.token))
        .await
        .map_err(|_| StorageError::new("database_unavailable", "Timer watch ended unexpectedly"))?
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::WarningDeduper;

    #[test]
    fn warning_deduper_suppresses_repeats_until_code_changes_or_resets() {
        let mut deduper = WarningDeduper::default();
        assert!(deduper.should_warn("database_unavailable"));
        assert!(!deduper.should_warn("database_unavailable"));
        assert!(!deduper.should_warn("database_unavailable"));
        // A different code logs once, then suppresses repeats.
        assert!(deduper.should_warn("database_timeout"));
        assert!(!deduper.should_warn("database_timeout"));
        // Resetting on a healthy pass allows the same code to warn again later.
        deduper.reset();
        assert!(deduper.should_warn("database_timeout"));
        assert!(!deduper.should_warn("database_timeout"));
    }
}
