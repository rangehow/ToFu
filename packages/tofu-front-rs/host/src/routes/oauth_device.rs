//! Owner-scoped Codex device authorization for the API host.
//!
//! Only the display code reaches the browser. The active flight authorizes a
//! credential replacement once, behind the existing refresh and file locks.

use super::execution::{CodexDeviceRequest, SharedTaskExecutionPort, CODEX_CLIENT_ID};
use super::storage_port::RouteStore;
use super::{now_seconds, oauth_codex_store, oauth_flow, NativeRoutes};
use crate::auth_mode::{AuthMode, AuthModeState};
use crate::push::hub::PushHub;
use http::StatusCode;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tofu_oauth::providers::{
    build_codex_token_data, codex_parse_device_poll, codex_parse_device_usercode,
    CODEX_DEVICE_FLOW_TIMEOUT, CODEX_DEVICE_REDIRECT_URI, CODEX_DEVICE_VERIFICATION_URL,
};
use tofu_oauth::token_store::{
    codex_snapshot_expiry, owned_codex_snapshot, read_codex_login_witness,
};
use tokio::{sync::oneshot, time::Instant};

type Mode = Arc<dyn Fn() -> AuthModeState + Send + Sync>;
type StartResult = Result<Value, Failure>;

#[derive(Clone, Copy)]
pub(super) struct Failure {
    pub status: StatusCode,
    pub message: &'static str,
    pub reason: &'static str,
}

const TRANSPORT: Failure = Failure {
    status: StatusCode::SERVICE_UNAVAILABLE,
    message: "Could not reach the Codex authorization service.",
    reason: "egress_network",
};
const REJECTED: Failure = Failure {
    status: StatusCode::BAD_GATEWAY,
    message: "The Codex authorization service rejected the request.",
    reason: "authorization_rejected",
};
const EGRESS_BLOCKED: Failure = Failure {
    status: StatusCode::SERVICE_UNAVAILABLE,
    message: "The Codex authorization service rejected this network route.",
    reason: "egress_blocked",
};
const SUPERSEDED: Failure = Failure {
    status: StatusCode::CONFLICT,
    message: "The device login was replaced or cancelled.",
    reason: "login_replaced",
};
const CREDENTIAL: Failure = Failure {
    status: StatusCode::CONFLICT,
    message:
        "The saved Codex credential could not be updated securely. Check it and sign in again.",
    reason: "credential_changed",
};

#[derive(Clone, Default)]
pub(super) struct Flights(Arc<Mutex<Option<Flight>>>);

struct Flight {
    generation: Arc<()>,
    cancel: Option<oneshot::Sender<()>>,
    projection: Value,
}

impl Flights {
    pub(super) fn projection(&self) -> Option<Value> {
        let guard = self.0.lock().unwrap_or_else(|p| p.into_inner());
        guard.as_ref().map(|flight| flight.projection.clone())
    }

    fn update(&self, generation: &Arc<()>, projection: Value) -> bool {
        let mut current = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let Some(flight) = current.as_mut().filter(|flight| {
            Arc::ptr_eq(&flight.generation, generation) && flight.projection["active"] == true
        }) else {
            return false;
        };
        if projection["active"] == false {
            flight.cancel.take();
        }
        flight.projection = projection;
        true
    }

    pub(super) fn cancel(&self) {
        let mut current = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(mut flight) = current.take() {
            if let Some(cancel) = flight.cancel.take() {
                let _ = cancel.send(());
            }
        }
    }
}

fn public_projection(status: &str, active: bool, device: Value, error: Option<&str>) -> Value {
    json!({"provider":"codex","status":status,"active":active,"device":device,"error":error})
}

fn allowed_mode(mode: &Mode) -> bool {
    matches!(mode().mode, AuthMode::Open | AuthMode::Private)
}

pub(super) async fn start(routes: &NativeRoutes, owner: i64) -> StartResult {
    let execution = routes.task_execution().cloned().ok_or(TRANSPORT)?;
    let flights = routes.oauth_device.clone();
    let (cancel, cancelled) = oneshot::channel();
    let generation = Arc::new(());
    let prev = {
        let mut guard = flights.0.lock().unwrap_or_else(|p| p.into_inner());
        guard.replace(Flight {
            generation: generation.clone(),
            cancel: Some(cancel),
            projection: public_projection("started", true, Value::Null, None),
        })
    };
    if let Some(mut prev_flight) = prev {
        if let Some(prev_cancel) = prev_flight.cancel.take() {
            let _ = prev_cancel.send(());
        }
    }
    let (ready, response) = oneshot::channel();
    let config = routes.config_dir();
    let mode = routes.auth_mode_provider.clone();
    let store = routes.store.clone();
    let push_hub = routes.push_hub.clone();
    crate::spawn_task(async move {
        let mut ready = Some(ready);
        let attempt = DeviceAttempt {
            flights,
            generation,
            mode,
            owner,
            execution,
            config,
            store,
            push_hub,
        };
        tokio::select! {
            biased;
            _ = cancelled => {}
            result = attempt.run(&mut ready) => {
                let terminal = match result {
                    Ok(()) => public_projection("success", false, Value::Null, None),
                    Err(failure) => public_projection("error", false, Value::Null, Some(failure.message)),
                };
                attempt.flights.update(&attempt.generation, terminal);
                if let Some(ready) = ready {
                    let _ = ready.send(result.map(|()| Value::Null));
                }
            }
        }
    });
    response.await.unwrap_or(Err(SUPERSEDED))
}

struct DeviceAttempt {
    flights: Flights,
    generation: Arc<()>,
    mode: Mode,
    owner: i64,
    execution: SharedTaskExecutionPort,
    config: PathBuf,
    store: RouteStore,
    push_hub: Option<Arc<PushHub>>,
}

impl DeviceAttempt {
    async fn run(&self, ready: &mut Option<oneshot::Sender<StartResult>>) -> Result<(), Failure> {
        let config = self.config.clone();
        let owner = self.owner;
        let original = crate::spawn_blocking(move || load_owned_witness(&config, owner))
            .await
            .map_err(|_| CREDENTIAL)??;
        if !allowed_mode(&self.mode) {
            return Err(SUPERSEDED);
        }
        let (status, data) = self
            .execution
            .codex_device_request(owner, CodexDeviceRequest::Start)
            .await
            .map_err(|_| TRANSPORT)?;
        let device = codex_parse_device_usercode(i64::from(status.as_u16()), &data.to_string())
            .map_err(|_| provider_failure(&data))?;
        let device_auth_id = device["device_auth_id"].as_str().ok_or(REJECTED)?;
        let user_code = device["user_code"].as_str().ok_or(REJECTED)?;
        let interval = device["interval"]
            .as_u64()
            .filter(|value| *value > 0)
            .ok_or(REJECTED)?;
        let configured_lifetime =
            u64::try_from(CODEX_DEVICE_FLOW_TIMEOUT).expect("positive Codex lifetime");
        let expires_in = data["expires_in"]
            .as_u64()
            .filter(|value| *value > 0)
            .map_or(configured_lifetime, |value| value.min(configured_lifetime));
        let deadline = Instant::now() + Duration::from_secs(expires_in);
        let projection = public_projection(
            "waiting_callback",
            true,
            json!({
                "user_code":user_code,"verification_url":CODEX_DEVICE_VERIFICATION_URL,
            }),
            None,
        );
        if !self.flights.update(&self.generation, projection) {
            return Err(SUPERSEDED);
        }
        if let Some(ready) = ready.take() {
            let _ = ready.send(Ok(json!({
                "provider":"codex","status":"started","user_code":user_code,
                "verification_url":CODEX_DEVICE_VERIFICATION_URL,
                "interval":interval,"expires_in":expires_in,
            })));
        }

        const EXPIRED: Failure = Failure {
            status: StatusCode::CONFLICT,
            message: "The Codex device code expired. Start sign-in again.",
            reason: "device_code_expired",
        };
        tokio::time::timeout_at(deadline, async {
            let authorization = loop {
                tokio::time::sleep(Duration::from_secs(interval.min(expires_in))).await;
                if !allowed_mode(&self.mode) {
                    return Err(SUPERSEDED);
                }
                let (status, data) = self
                    .execution
                    .codex_device_request(
                        owner,
                        CodexDeviceRequest::Poll {
                            device_auth_id: device_auth_id.into(),
                            user_code: user_code.into(),
                        },
                    )
                    .await
                    .map_err(|_| TRANSPORT)?;
                let poll = codex_parse_device_poll(i64::from(status.as_u16()), &data.to_string())
                    .map_err(|_| provider_failure(&data))?;
                if poll["pending"] != true {
                    break poll;
                }
            };
            let form = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("grant_type", "authorization_code")
                .append_pair(
                    "code",
                    authorization["authorization_code"]
                        .as_str()
                        .ok_or(REJECTED)?,
                )
                .append_pair("redirect_uri", CODEX_DEVICE_REDIRECT_URI)
                .append_pair("client_id", CODEX_CLIENT_ID)
                .append_pair(
                    "code_verifier",
                    authorization["code_verifier"].as_str().ok_or(REJECTED)?,
                )
                .finish()
                .into_bytes();
            if !allowed_mode(&self.mode) {
                return Err(SUPERSEDED);
            }
            let (status, data) = self
                .execution
                .codex_device_request(owner, CodexDeviceRequest::Exchange { form })
                .await
                .map_err(|_| TRANSPORT)?;
            if !status.is_success() {
                return Err(provider_failure(&data));
            }
            let now = now_seconds();
            let mut record = build_codex_token_data(&data, now, false, i64::from(status.as_u16()))
                .map_err(|_| REJECTED)?;
            record["owner_user_id"] = json!(owner);
            let proof = owned_codex_snapshot(&record, owner, "", Some(owner)).ok_or(REJECTED)?;
            if codex_snapshot_expiry(&record, &proof).is_none_or(|expiry| expiry <= now) {
                return Err(REJECTED);
            }
            let config = self.config.clone();
            let flights = self.flights.clone();
            let generation = self.generation.clone();
            let mode = self.mode.clone();
            let record_for_sync = record.clone();
            crate::spawn_blocking(move || {
                let directory = config.join("oauth");
                std::fs::create_dir_all(&directory).map_err(|_| CREDENTIAL)?;
                if !std::fs::symlink_metadata(&directory)
                    .map_err(|_| CREDENTIAL)?
                    .is_dir()
                {
                    return Err(CREDENTIAL);
                }
                let _refresh =
                    oauth_codex_store::lock_file(&directory.join("codex.json.refresh.lock"))
                        .ok_or(CREDENTIAL)?;
                let _record = oauth_codex_store::lock_file(&directory.join("codex.json.lock"))
                    .ok_or(CREDENTIAL)?;
                let mut current = flights.0.lock().map_err(|_| SUPERSEDED)?;
                let flight = current
                    .as_mut()
                    .filter(|flight| {
                        Arc::ptr_eq(&flight.generation, &generation)
                            && flight.projection["active"] == true
                    })
                    .ok_or(SUPERSEDED)?;
                if Instant::now() >= deadline {
                    return Err(EXPIRED);
                }
                if !allowed_mode(&mode) {
                    return Err(SUPERSEDED);
                }
                if load_owned_witness(&config, owner)? != original {
                    return Err(CREDENTIAL);
                }
                oauth_codex_store::write_record(&directory, &record, now).ok_or(CREDENTIAL)?;
                flight.projection = public_projection("success", false, Value::Null, None);
                Ok(())
            })
            .await
            .map_err(|_| CREDENTIAL)??;
            // Sync the newly authorized Codex login into owner `model_routing`
            // so composer controls and engine execution immediately pick it up.
            let _ = oauth_flow::sync_oauth_provider_with_store(
                &self.store,
                &self.config,
                self.push_hub.as_deref(),
                owner,
                "",
                "codex",
                &record_for_sync,
                "tofu",
                "device",
                None,
                false,
            )
            .await;
            Ok(())
        })
        .await
        .map_err(|_| EXPIRED)?
    }
}

pub(super) async fn logout(routes: &NativeRoutes, owner: i64) -> Result<(), Failure> {
    routes.oauth_device.cancel();
    routes.oauth_flows.cancel(owner, "codex");
    routes.oauth_live_quota.invalidate(owner, "codex");
    let config = routes.config_dir();
    let mode = routes.auth_mode_provider.clone();
    crate::spawn_blocking(move || {
        let directory = config.join("oauth");
        match std::fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.is_dir() => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            _ => return Err(CREDENTIAL),
        }
        let _refresh = oauth_codex_store::lock_file(&directory.join("codex.json.refresh.lock"))
            .ok_or(CREDENTIAL)?;
        let _record =
            oauth_codex_store::lock_file(&directory.join("codex.json.lock")).ok_or(CREDENTIAL)?;
        if !allowed_mode(&mode) {
            return Err(SUPERSEDED);
        }
        if load_owned_witness(&config, owner)?.is_some() {
            std::fs::remove_file(directory.join("codex.json")).map_err(|_| CREDENTIAL)?;
            #[cfg(unix)]
            std::fs::File::open(&directory)
                .and_then(|directory| directory.sync_all())
                .map_err(|_| CREDENTIAL)?;
        }
        Ok(())
    })
    .await
    .map_err(|_| CREDENTIAL)??;
    oauth_flow::delete_legacy_oauth_secret(routes, owner, "", "codex").await;
    routes.notify_model_routing_changed(owner);
    Ok(())
}

fn load_owned_witness(config: &Path, owner: i64) -> Result<Option<Vec<u8>>, Failure> {
    let bytes = read_codex_login_witness(config).map_err(|_| CREDENTIAL)?;
    if let Some(bytes) = &bytes {
        let record: Value = serde_json::from_slice(bytes).map_err(|_| CREDENTIAL)?;
        if owned_codex_snapshot(&record, owner, "", Some(owner)).is_none()
            && !oauth_flow::is_owned_shared_codex_record(&record, owner)
        {
            return Err(CREDENTIAL);
        }
    }
    Ok(bytes)
}

fn provider_failure(data: &Value) -> Failure {
    if data["error"]["code"] == "unsupported_country_region_territory"
        || data["code"] == "unsupported_country_region_territory"
    {
        EGRESS_BLOCKED
    } else {
        REJECTED
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_generation_cannot_publish_device_details_or_replace_terminal_status() {
        let flights = Flights::default();
        let retired = Arc::new(());
        let current = Arc::new(());
        let (cancel, mut cancelled) = oneshot::channel();
        *flights.0.lock().unwrap() = Some(Flight {
            generation: current.clone(),
            cancel: Some(cancel),
            projection: public_projection("started", true, Value::Null, None),
        });
        assert!(!flights.update(
            &retired,
            public_projection("waiting_callback", true, json!({"user_code":"old"}), None),
        ));
        assert!(flights.update(
            &current,
            public_projection("success", false, Value::Null, None)
        ));
        assert!(!flights.update(
            &current,
            public_projection("error", false, Value::Null, Some("late timeout")),
        ));
        assert!(matches!(
            cancelled.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        assert_eq!(flights.projection().unwrap()["status"], "success");
        flights.cancel();
        assert!(flights.projection().is_none());
    }
}
