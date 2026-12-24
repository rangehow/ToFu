#![forbid(unsafe_code)]
//! Shared sans-IO HTTP retry policy, RFC 9110 §10.2.3 `Retry-After` parser,
//! and cancellation-aware async external job polling driver.
//!
//! Zero tuning hyperparameters: every retry delay comes strictly from upstream
//! protocol `Retry-After` headers or the existing shared ToFu backoff ladder
//! (`SHARED_BACKOFF_LADDER_MS` / caller's contract schedule).

use std::collections::HashMap;
use std::future::Future;
use std::time::Duration;

use tofu_bytes_util::redact::redact_text;

/// Shared ToFu failure cooldown ladder (`docs/modules/remote_execution.md`,
/// `packages/tofu-model-routing/src/resilience/mod.rs`), reused whenever an
/// upstream omits an explicit `Retry-After` header.
pub const SHARED_BACKOFF_LADDER_MS: [u64; 5] = [5_000, 15_000, 30_000, 60_000, 120_000];

/// True for HTTP status codes representing transient upstream pressure or
/// infrastructure errors eligible for automatic retry.
pub const fn is_retryable_http_status(status: u16) -> bool {
    matches!(status, 408 | 425 | 429 | 500 | 502 | 503 | 504 | 529)
}

pub use tofu_bytes_util::civil::{parse_http_date_unix_ms, parse_retry_after_header};

/// Case-insensitive `Retry-After` lookup over a response header map, returning
/// the exact wait [`Duration`] relative to `now_secs`.
pub fn parse_retry_after_from_map(
    headers: &HashMap<String, String>,
    now_secs: i64,
) -> Option<Duration> {
    let raw = headers.get("retry-after").or_else(|| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))
            .map(|(_, v)| v)
    })?;
    let now_ms = u64::try_from(now_secs).unwrap_or(0).saturating_mul(1000);
    let (secs, at_ms) = parse_retry_after_header(raw, now_ms);
    at_ms
        .filter(|&ms| ms < u64::MAX)
        .map(|ms| Duration::from_millis(ms.saturating_sub(now_ms)))
        .or_else(|| secs.map(Duration::from_secs))
}

/// Compute the next retry delay for a 0-based `attempt` index over `schedule_ms`,
/// preferring an explicit protocol `retry_after` and applying an optional ceiling.
pub fn next_retry_delay_ms(
    attempt: u32,
    status: u16,
    retry_after: Option<Duration>,
    schedule_ms: &[u64],
    cap: Option<Duration>,
) -> Option<Duration> {
    if !is_retryable_http_status(status) {
        return None;
    }
    let default_ms = *schedule_ms.get(attempt as usize)?;
    let chosen = retry_after.unwrap_or_else(|| Duration::from_millis(default_ms));
    Some(match cap {
        Some(limit) => chosen.min(limit),
        None => chosen,
    })
}

/// One step outcome returned by an asynchronous external job poll callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalPollStep<T> {
    Pending { delay_override: Option<Duration> },
    Completed(T),
    Failed(String),
}

/// Terminal outcome of [`poll_external_job_async`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalPollOutcome<T> {
    Completed(T),
    Cancelled,
    Failed(String),
}

/// Runtime-agnostic, cancellation-aware async external job poll driver.
///
/// Honors explicit upstream `Retry-After` overrides (`delay_override`) when
/// provided, otherwise walks `SHARED_BACKOFF_LADDER_MS` (clamping at the top
/// rung), and redacts failure details through `tofu_bytes_util::redact_text`.
pub async fn poll_external_job_async<T, PollFn, PollFut, SleepFn, SleepFut, CancelFn>(
    mut poll_once: PollFn,
    mut sleep_fn: SleepFn,
    is_cancelled: CancelFn,
) -> ExternalPollOutcome<T>
where
    PollFn: FnMut(u32) -> PollFut,
    PollFut: Future<Output = ExternalPollStep<T>>,
    SleepFn: FnMut(Duration) -> SleepFut,
    SleepFut: Future<Output = ()>,
    CancelFn: Fn() -> bool,
{
    let mut step: u32 = 0;
    loop {
        if is_cancelled() {
            return ExternalPollOutcome::Cancelled;
        }
        match poll_once(step).await {
            ExternalPollStep::Completed(val) => return ExternalPollOutcome::Completed(val),
            ExternalPollStep::Failed(err) => {
                return ExternalPollOutcome::Failed(redact_text(&err));
            }
            ExternalPollStep::Pending { delay_override } => {
                if is_cancelled() {
                    return ExternalPollOutcome::Cancelled;
                }
                let rung_idx = (step as usize).min(SHARED_BACKOFF_LADDER_MS.len() - 1);
                let delay = delay_override
                    .unwrap_or_else(|| Duration::from_millis(SHARED_BACKOFF_LADDER_MS[rung_idx]));
                step = step.saturating_add(1);
                sleep_fn(delay).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::task::{Context, Poll, Waker};

    fn block_on_ready<F: Future>(fut: F) -> F::Output {
        let mut cx = Context::from_waker(Waker::noop());
        let mut fut = std::pin::pin!(fut);
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(v) => v,
            Poll::Pending => panic!("test future must resolve synchronously"),
        }
    }

    #[test]
    fn retry_after_parser_handles_integers_floats_dates_and_case_insensitive_map() {
        let now_ms = 100_000u64;
        assert_eq!(
            parse_retry_after_header("12", now_ms),
            (Some(12), Some(112_000))
        );
        assert_eq!(
            parse_retry_after_header("0.5", now_ms),
            (Some(1), Some(100_500))
        );
        assert_eq!(parse_retry_after_header("bogus", now_ms), (None, None));

        let mut hdrs = HashMap::new();
        hdrs.insert("Retry-After".to_owned(), "7".to_owned());
        assert_eq!(
            parse_retry_after_from_map(&hdrs, 100),
            Some(Duration::from_secs(7))
        );

        let base_ms = parse_http_date_unix_ms("Sun, 06 Nov 1994 08:49:37 GMT").unwrap();
        assert_eq!(
            parse_retry_after_header("Sun, 06 Nov 1994 08:50:22 GMT", base_ms).0,
            Some(45)
        );
    }

    #[test]
    fn next_retry_delay_gates_status_and_applies_cap() {
        assert_eq!(
            next_retry_delay_ms(0, 404, None, &SHARED_BACKOFF_LADDER_MS, None),
            None
        );
        assert_eq!(
            next_retry_delay_ms(
                0,
                429,
                Some(Duration::from_secs(90)),
                &SHARED_BACKOFF_LADDER_MS,
                Some(Duration::from_secs(30))
            ),
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            next_retry_delay_ms(1, 503, None, &SHARED_BACKOFF_LADDER_MS, None),
            Some(Duration::from_millis(SHARED_BACKOFF_LADDER_MS[1]))
        );
    }

    #[test]
    fn poll_external_job_async_honors_override_ladder_and_redacts_errors() {
        let sleeps = RefCell::new(Vec::new());
        let outcome = block_on_ready(poll_external_job_async(
            |step| async move {
                match step {
                    0 => ExternalPollStep::Pending {
                        delay_override: Some(Duration::from_secs(2)),
                    },
                    1 => ExternalPollStep::Pending {
                        delay_override: None,
                    },
                    _ => ExternalPollStep::Completed("done"),
                }
            },
            |dur| {
                sleeps.borrow_mut().push(dur);
                async {}
            },
            || false,
        ));
        assert_eq!(outcome, ExternalPollOutcome::Completed("done"));
        assert_eq!(
            *sleeps.borrow(),
            vec![
                Duration::from_secs(2),
                Duration::from_millis(SHARED_BACKOFF_LADDER_MS[1]),
            ]
        );

        let err_outcome: ExternalPollOutcome<()> = block_on_ready(poll_external_job_async(
            |_| async {
                ExternalPollStep::Failed(
                    "upstream failed Authorization: Bearer sk-live-secret1234567890abcdef".into(),
                )
            },
            |_| async {},
            || false,
        ));
        match err_outcome {
            ExternalPollOutcome::Failed(msg) => {
                assert!(!msg.contains("sk-live-secret"));
                assert!(msg.contains("<redacted>"));
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }
}
