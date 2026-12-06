//! Derive the next timer deadline from the selected authority's active index.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tofu_core_rs::engine::serve::{ACTION_WAIT_MS, FAILURE_BACKOFF_MS, HORIZON_REANCHOR_MS};
use tofu_front_host::routes::{scheduler::advance_due_timers, NativeRoutes};
use tofu_storage_client::{Cancellation, StorageError, StorageV2Client};
use tokio::sync::Notify;

use crate::logging::Logger;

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

    pub(crate) async fn wait(&self, delay: Duration) {
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = self.changed.notified() => {}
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
    let report_error =
        |code: &str| logger.warn("server.timer_recovery", &[("code", code.to_owned())]);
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
        let horizon =
            match advance_due_timers(routes, owner, || stop.is_cancelled(), report_error).await {
                Ok(horizon) => {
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
            Ok(next) => cursor = next,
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
