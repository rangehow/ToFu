//! `GET /health/quiescence`: the engine's live attempts, or an honest `unknown`.
//!
//! This route used to serialize a constant `{"quiet":true,"quiescent":true,
//! "in_flight":0}`. The front host is not the owner of the attempts, so that
//! constant was a claim it could not make: the manager's deferred-restart gate
//! released a hold on it while the engine still ran eight attempts (manager
//! journal 16:13, `outcome=quiet-...`), and the Android kernel lifecycle read it
//! as "no work is running" and could stop the kernel under live work.
//!
//! The rule here is the manager's own (`packages/tofu-manager/src/http.rs`,
//! `FrontDoorProof`): a reader may only release on a count it *measured*. So the
//! route prints a verdict only when something that owns the attempts answered,
//! and says `state: "unknown"` with `quiet`/`quiescent`/`in_flight` null
//! otherwise. `quiet` is therefore never `true` for an unread engine, and a
//! consumer that only knows the old boolean cannot read `unknown` as "idle".
//!
//! What can answer is composed, not guessed: `tofu-server` attaches the engine's
//! own registry when the engine runs in this process, and the resident
//! command-control `health` reply (`activeTurns`) when it does not
//! (`packages/tofu-server/src/live_attempts.rs`). With no engine to ask, this
//! front door has no measurement and says so.

use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

/// The longest the route waits for an attached probe.
///
/// A probe bounds its own waiting too; this is the route's backstop so a hung
/// engine cannot make the liveness/decision surface hang with it.
pub const PROBE_DEADLINE: Duration = Duration::from_secs(2);

/// This front door has no engine live-attempt source attached.
pub const SOURCE_NONE: &str = "none";

/// One reading of the engine's live attempts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LiveAttempts {
    /// `<source>` answered with this many live attempts.
    Counted {
        /// The observation port that answered (`engine_registry`,
        /// `engine_control_health`, or a fixture).
        source: &'static str,
        count: u64,
    },
    /// `<source>` could not answer, and why. Never a count, never quiet.
    Unobservable {
        /// The observation port that was asked (or [`SOURCE_NONE`]).
        source: &'static str,
        reason: String,
    },
}

impl LiveAttempts {
    /// A measurement from `source`.
    pub fn counted(source: &'static str, count: u64) -> Self {
        Self::Counted { source, count }
    }

    /// "Could not look", with the reason a reader can act on.
    pub fn unobservable(source: &'static str, reason: impl Into<String>) -> Self {
        Self::Unobservable {
            source,
            reason: reason.into(),
        }
    }

    /// The measured count, when there was a measurement.
    pub fn count(&self) -> Option<u64> {
        match self {
            Self::Counted { count, .. } => Some(*count),
            Self::Unobservable { .. } => None,
        }
    }

    /// `measured` | `unknown`: how a reader must name what it got.
    pub fn state(&self) -> &'static str {
        match self {
            Self::Counted { .. } => "measured",
            Self::Unobservable { .. } => "unknown",
        }
    }

    /// The wire answer.
    ///
    /// `quiet`/`quiescent`/`in_flight` are `null` — not `false`, not `0` — when
    /// the attempts could not be counted: an unmeasured front door neither
    /// claims to be idle nor claims work. `state` is the discriminator, so an
    /// older reader that only knows the booleans sees no boolean at all.
    pub fn to_json(&self, ts: i64) -> Value {
        match self {
            Self::Counted { source, count } => json!({
                "ok": true,
                "state": self.state(),
                "source": source,
                "quiet": *count == 0,
                "quiescent": *count == 0,
                "in_flight": count,
                "ts": ts,
            }),
            Self::Unobservable { source, reason } => json!({
                "ok": true,
                "state": self.state(),
                "source": source,
                "quiet": Value::Null,
                "quiescent": Value::Null,
                "in_flight": Value::Null,
                "reason": reason,
                "ts": ts,
            }),
        }
    }
}

/// The engine's live attempt count, as only the composing process can observe
/// it.
///
/// Implementations must bound their own waiting (a socket probe sets connect and
/// reply budgets): the route waits at most [`PROBE_DEADLINE`], and a probe that
/// blocks past it leaves its thread behind.
pub trait LiveAttemptsProbe: Send + Sync {
    fn live_attempts(&self) -> LiveAttempts;
}

/// A shared observation port attached to [`NativeRoutes`].
pub type SharedLiveAttemptsProbe = Arc<dyn LiveAttemptsProbe>;

/// The one observation the route makes.
pub(crate) async fn observe(probe: Option<SharedLiveAttemptsProbe>) -> LiveAttempts {
    let Some(probe) = probe else {
        return LiveAttempts::unobservable(
            SOURCE_NONE,
            "no engine live-attempt source is attached to this front door",
        );
    };
    // The probe is a blocking loopback/filesystem read; keep it off the
    // request's runtime thread and bound it here as well as inside.
    let joined = tokio::time::timeout(
        PROBE_DEADLINE,
        tokio::task::spawn_blocking(move || probe.live_attempts()),
    );
    match joined.await {
        Ok(Ok(observed)) => observed,
        Ok(Err(_)) => LiveAttempts::unobservable("probe", "the live-attempt probe panicked"),
        Err(_) => LiveAttempts::unobservable(
            "probe",
            format!(
                "the live-attempt probe did not answer within {} ms",
                PROBE_DEADLINE.as_millis()
            ),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};
    use bytes::Bytes;
    use http::{HeaderMap, Method, StatusCode};
    use http_body_util::BodyExt;
    use serde_json::Map;
    use std::sync::Mutex;
    use std::time::Instant;

    /// `NativeRoutes` needs a storage port; this route never asks it anything.
    struct NoStorage;

    impl ApiStoragePort for NoStorage {
        fn query(
            &self,
            operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            Err(RouteStorageError::new(
                "unavailable",
                operation,
                false,
                None,
                None,
            ))
        }

        fn command(
            &self,
            operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            self.query(operation, &Map::new())
        }
    }

    struct Fixture {
        observed: LiveAttempts,
        /// Blocks the probe until the test releases it, to prove the route's own
        /// deadline answers without the probe.
        stall: Option<Mutex<std::sync::mpsc::Receiver<()>>>,
        asked: Mutex<usize>,
    }

    impl LiveAttemptsProbe for Fixture {
        fn live_attempts(&self) -> LiveAttempts {
            *self.asked.lock().unwrap_or_else(|error| error.into_inner()) += 1;
            if let Some(stall) = &self.stall {
                let _ = stall
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .recv();
            }
            self.observed.clone()
        }
    }

    async fn quiescence(routes: &Arc<NativeRoutes>) -> Value {
        let response = routes
            .handle(
                &Method::GET,
                "/health/quiescence",
                None,
                &HeaderMap::new(),
                Bytes::new(),
                None,
                "quiescence-fixture",
            )
            .await
            .expect("quiescence route");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice::<Value>(&body).unwrap()
    }

    #[tokio::test]
    async fn without_an_engine_source_it_says_unknown_and_never_quiet() {
        let routes = NativeRoutes::with_store(Arc::new(NoStorage));
        let body = quiescence(&routes).await;
        assert_eq!(body["ok"], true);
        assert_eq!(body["state"], "unknown");
        assert_eq!(body["source"], SOURCE_NONE);
        assert_eq!(body["quiet"], Value::Null);
        assert_eq!(body["quiescent"], Value::Null);
        assert_eq!(body["in_flight"], Value::Null);
        assert!(body["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("no engine live-attempt source"));
        // The old contract's booleans must not be readable as "idle".
        assert_ne!(body["quiet"].as_bool(), Some(true));
        assert_eq!(body["quiet"].as_bool(), None);
    }

    #[tokio::test]
    async fn a_counted_zero_is_the_only_quiet_answer() {
        let fixture = Arc::new(Fixture {
            observed: LiveAttempts::counted("fixture", 0),
            stall: None,
            asked: Mutex::new(0),
        });
        let routes =
            NativeRoutes::with_store(Arc::new(NoStorage)).with_live_attempts(fixture.clone());
        let body = quiescence(&routes).await;
        assert_eq!(body["state"], "measured");
        assert_eq!(body["quiet"], true);
        assert_eq!(body["quiescent"], true);
        assert_eq!(body["in_flight"], 0);
        assert_eq!(body["source"], "fixture");
        assert!(body.get("reason").is_none());
        assert_eq!(*fixture.asked.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn a_counted_non_zero_is_busy_and_is_not_read_as_quiet() {
        let fixture = Arc::new(Fixture {
            observed: LiveAttempts::counted("fixture", 3),
            stall: None,
            asked: Mutex::new(0),
        });
        let routes = NativeRoutes::with_store(Arc::new(NoStorage)).with_live_attempts(fixture);
        let body = quiescence(&routes).await;
        assert_eq!(body["state"], "measured");
        assert_eq!(body["quiet"], false);
        assert_eq!(body["quiescent"], false);
        assert_eq!(body["in_flight"], 3);
    }

    #[tokio::test]
    async fn a_probe_that_cannot_look_reports_its_reason_as_unknown() {
        let fixture = Arc::new(Fixture {
            observed: LiveAttempts::unobservable(
                "engine_control_health",
                "execution service state is not ready",
            ),
            stall: None,
            asked: Mutex::new(0),
        });
        let routes = NativeRoutes::with_store(Arc::new(NoStorage)).with_live_attempts(fixture);
        let body = quiescence(&routes).await;
        assert_eq!(body["state"], "unknown");
        assert_eq!(body["source"], "engine_control_health");
        assert_eq!(body["quiet"], Value::Null);
        assert_eq!(body["in_flight"], Value::Null);
        assert_eq!(body["reason"], "execution service state is not ready");
    }

    #[tokio::test]
    async fn a_probe_that_never_answers_becomes_unknown_at_the_route_deadline() {
        let (release, stalled) = std::sync::mpsc::channel::<()>();
        let fixture = Arc::new(Fixture {
            observed: LiveAttempts::counted("fixture", 0),
            stall: Some(Mutex::new(stalled)),
            asked: Mutex::new(0),
        });
        let routes = NativeRoutes::with_store(Arc::new(NoStorage)).with_live_attempts(fixture);
        let started = Instant::now();
        let body = quiescence(&routes).await;
        let elapsed = started.elapsed();
        drop(release);
        assert_eq!(body["state"], "unknown");
        assert_eq!(body["quiet"], Value::Null);
        assert!(body["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("did not answer within"));
        assert!(
            elapsed >= PROBE_DEADLINE && elapsed < PROBE_DEADLINE + Duration::from_secs(4),
            "the route must answer at its own {} ms deadline, not wait for the probe ({} ms)",
            PROBE_DEADLINE.as_millis(),
            elapsed.as_millis()
        );
    }
}
