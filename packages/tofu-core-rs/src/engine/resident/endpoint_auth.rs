//! Control endpoint metadata, bearer-token authentication, and resident health.

use super::*;
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_core_utils::json_store::read_regular_nofollow_to_string_bounded;

pub(in crate::engine) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Constant-time byte-slice comparison for bearer token verification.
pub use tofu_bytes_util::constant_time_eq;

pub(super) fn generate_bearer_token() -> io::Result<String> {
    let mut bytes = [0u8; 32];
    #[cfg(unix)]
    {
        let mut urandom = std::fs::File::open("/dev/urandom")?;
        urandom.read_exact(&mut bytes)?;
    }
    #[cfg(not(unix))]
    {
        use sha2::{Digest, Sha256};
        let seed = format!(
            "{}-{}-{}",
            std::process::id(),
            now_unix_ms(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        bytes.copy_from_slice(&Sha256::digest(seed.as_bytes()));
    }
    let mut hex = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        // Infallible: `fmt::Write` for `String` never returns an error.
        let _ = write!(hex, "{b:02x}");
    }
    Ok(hex)
}

/// Private endpoint descriptor published in the execution incarnation's record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlEndpoint {
    pub format: String,
    pub service_id: String,
    pub token: String,
    pub host: String,
    pub port: u16,
}

#[derive(Clone)]
struct ParsedServiceState {
    endpoint: ControlEndpoint,
    pid: Option<u32>,
    #[cfg(target_os = "linux")]
    process_start_time: Option<u64>,
    capabilities: Vec<String>,
}

impl ControlEndpoint {
    pub fn to_json(&self) -> Value {
        json!({
            "format": self.format,
            "serviceId": self.service_id,
            "token": self.token,
            "host": self.host,
            "port": self.port,
        })
    }

    pub fn from_json(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "control endpoint must be a JSON object".to_owned())?;
        let format = obj
            .get("format")
            .or_else(|| obj.get("protocol"))
            .and_then(Value::as_str)
            .filter(|f| *f == FORMAT)
            .ok_or_else(|| format!("control endpoint format/protocol must be {FORMAT:?}"))?;
        let service_id = obj
            .get("serviceId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "control endpoint missing non-empty serviceId".to_owned())?;
        let token = obj
            .get("token")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| "control endpoint missing non-empty token".to_owned())?;
        let host = obj
            .get("host")
            .and_then(Value::as_str)
            .filter(|h| *h == "127.0.0.1")
            .ok_or_else(|| "control endpoint host must be 127.0.0.1".to_owned())?;
        let port = obj
            .get("port")
            .and_then(Value::as_u64)
            .and_then(|p| u16::try_from(p).ok())
            .filter(|&p| p > 0)
            .ok_or_else(|| "control endpoint requires positive port".to_owned())?;
        Ok(Self {
            format: format.to_owned(),
            service_id: service_id.to_owned(),
            token: token.to_owned(),
            host: host.to_owned(),
            port,
        })
    }

    pub fn from_file(path: &Path) -> Result<Self, String> {
        let raw = read_regular_nofollow_to_string_bounded(path, MAX_FRAME_BODY_BYTES)
            .map_err(|err| format!("failed reading control file {}: {err}", path.display()))?;
        let parsed: Value = serde_json::from_str(&raw)
            .map_err(|err| format!("invalid control file JSON {}: {err}", path.display()))?;
        Self::from_json(&parsed)
    }

    /// Extract the authenticated control endpoint from a `tofu.execution-service/v1`
    /// state file (`--state-file`), matching `packages/tofu-tasks/src`.
    pub fn from_service_state_file(path: &Path) -> Result<Self, String> {
        Self::read_service_state(path, false, None)?
            .map(|(endpoint, _)| endpoint)
            .ok_or_else(|| "execution incarnation is no longer current".into())
    }

    /// Select the manager's current incarnation before sending owner input.
    pub fn from_current_service_state(path: &Path) -> Result<Self, String> {
        Self::probe_current_service_state(path)?
            .ok_or_else(|| "execution incarnation is no longer current".into())
    }

    /// Return an absent endpoint only when the published incarnation is proven gone.
    pub fn probe_current_service_state(path: &Path) -> Result<Option<Self>, String> {
        Self::read_service_state(path, true, None).map(|state| state.map(|(endpoint, _)| endpoint))
    }

    /// Locate the current ready incarnation only when it declares the requested capability.
    pub fn current_service_with_capability(path: &Path, capability: &str) -> Option<Self> {
        Self::read_service_state(path, true, Some(capability))
            .ok()
            .flatten()
            .map(|(endpoint, _)| endpoint)
    }

    /// Return the verified PID of the manager's current ready execution process.
    #[cfg(target_os = "linux")]
    pub fn current_service_pid(path: &Path) -> Result<u32, String> {
        Self::read_service_state(path, true, None)?
            .and_then(|(_, pid)| pid)
            .ok_or_else(|| "execution incarnation is no longer current".into())
    }

    fn read_service_state(
        path: &Path,
        // Incarnation liveness verification relies on Linux `/proc/{pid}/stat`
        // start ticks (`processStartTime`), which are only published on Linux.
        #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] verify_incarnation: bool,
        required_capability: Option<&str>,
    ) -> Result<Option<(Self, Option<u32>)>, String> {
        type StateCache =
            std::collections::HashMap<std::path::PathBuf, (String, ParsedServiceState)>;
        static CACHE: std::sync::OnceLock<Mutex<StateCache>> = std::sync::OnceLock::new();
        let cache = CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));

        // Read the small state file and key memoization on exact file contents
        // rather than coarse mtime/size stamps (which collide on same-tick
        // same-length in-place rewrites on Linux tmpfs/ext4/FUSE).
        let raw = read_regular_nofollow_to_string_bounded(path, MAX_FRAME_BODY_BYTES)
            .map_err(|err| format!("failed reading state file {}: {err}", path.display()))?;
        let hit = cache.lock().ok().and_then(|guard| {
            guard
                .get(path)
                .filter(|(cached_raw, _)| *cached_raw == raw)
                .map(|(_, parsed)| parsed.clone())
        });
        let state = if let Some(parsed) = hit {
            parsed
        } else {
            let parsed = Self::parse_service_state_str(path, &raw)?;
            if let Ok(mut guard) = cache.lock() {
                guard.insert(path.to_path_buf(), (raw, parsed.clone()));
            }
            parsed
        };

        if required_capability
            .is_some_and(|capability| !state.capabilities.iter().any(|c| c == capability))
        {
            return Ok(None);
        }
        #[cfg(target_os = "linux")]
        if verify_incarnation {
            let pid = state
                .pid
                .ok_or_else(|| "state file requires a positive execution PID".to_owned())?;
            let expected = state
                .process_start_time
                .ok_or_else(|| "state file requires an execution start time".to_owned())?;
            let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                Ok(stat) => stat,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => {
                    return Err(format!("execution process identity unavailable: {error}"))
                }
            };
            let actual = super::super::serve::proc_start_ticks(&stat)
                .ok_or_else(|| "execution process identity is malformed".to_owned())?;
            if actual != expected {
                return Ok(None);
            }
        }
        Ok(Some((state.endpoint, state.pid)))
    }

    fn parse_service_state_str(path: &Path, raw: &str) -> Result<ParsedServiceState, String> {
        let parsed: Value = serde_json::from_str(raw)
            .map_err(|err| format!("invalid state file JSON {}: {err}", path.display()))?;
        let obj = parsed
            .as_object()
            .ok_or_else(|| "state file must be a JSON object".to_owned())?;
        if obj.get("format").and_then(Value::as_str) != Some("tofu.execution-service/v1") {
            return Err("state file format must be tofu.execution-service/v1".into());
        }
        if obj.get("state").and_then(Value::as_str) != Some("ready") {
            return Err("execution service state is not ready".into());
        }
        let capabilities = obj
            .get("nativeCapabilities")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let service_id = obj
            .get("serviceId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "state file missing non-empty serviceId".to_owned())?;
        let cc = obj
            .get("commandControl")
            .ok_or_else(|| "state file missing commandControl".to_owned())?;
        let endpoint = Self::from_json(cc)?;
        if endpoint.service_id != service_id {
            return Err("commandControl.serviceId does not match state file serviceId".into());
        }
        let pid = obj
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok())
            .filter(|&pid| pid > 0);
        #[cfg(target_os = "linux")]
        let process_start_time = obj
            .get("processStartTime")
            .and_then(Value::as_u64)
            .filter(|ticks| *ticks > 0);
        Ok(ParsedServiceState {
            endpoint,
            pid,
            #[cfg(target_os = "linux")]
            process_start_time,
            capabilities,
        })
    }
}

/// Snapshot of the resident control server's health and live workload counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResidentHealth {
    pub state: &'static str,
    pub service_id: String,
    pub host: String,
    pub port: u16,
    pub active_turns: usize,
    pub active_connections: usize,
    pub started_at_ms: u64,
}

impl ResidentHealth {
    pub fn to_json(&self) -> Value {
        json!({
            "state": self.state,
            "serviceId": self.service_id,
            "host": self.host,
            "port": self.port,
            "activeTurns": self.active_turns,
            "activeConnections": self.active_connections,
            "startedAtMs": self.started_at_ms,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::{symlink, OpenOptionsExt};
    #[cfg(unix)]
    use std::sync::mpsc;

    #[cfg(unix)]
    fn run_nonblocking<T: Send + 'static>(
        fifo: &Path,
        label: &str,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(f());
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(v) => v,
            Err(_) => {
                let _ = std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(fifo);
                panic!("{label} blocked on FIFO");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn w32_endpoint_and_state_reads_reject_symlink_fifo_and_oversize() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ep = ControlEndpoint {
            format: FORMAT.to_owned(),
            service_id: "svc-1".into(),
            token: "tok-1".into(),
            host: "127.0.0.1".into(),
            port: 4321,
        };
        let ep_target = dir.path().join("ep-target.json");
        std::fs::write(&ep_target, ep.to_json().to_string()).unwrap();
        let state_target = dir.path().join("state-target.json");
        std::fs::write(
            &state_target,
            json!({
                "format": "tofu.execution-service/v1",
                "state": "ready",
                "serviceId": "svc-1",
                "commandControl": ep.to_json(),
            })
            .to_string(),
        )
        .unwrap();

        let ep_link = dir.path().join("ep-link.json");
        symlink(&ep_target, &ep_link).unwrap();
        let err = ControlEndpoint::from_file(&ep_link).expect_err("endpoint symlink must fail");
        assert!(err.contains("failed reading control file"), "{err}");

        let state_link = dir.path().join("state-link.json");
        symlink(&state_target, &state_link).unwrap();
        let err = ControlEndpoint::from_service_state_file(&state_link).expect_err("state symlink");
        assert!(err.contains("failed reading state file"), "{err}");

        let fifo = dir.path().join("pipe.json");
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        let f1 = fifo.clone();
        let err = run_nonblocking(&fifo, "ControlEndpoint::from_file", move || {
            ControlEndpoint::from_file(&f1)
        })
        .expect_err("endpoint fifo must fail");
        assert!(err.contains("failed reading control file"), "{err}");
        let f2 = fifo.clone();
        let err = run_nonblocking(
            &fifo,
            "ControlEndpoint::from_service_state_file",
            move || ControlEndpoint::from_service_state_file(&f2),
        )
        .expect_err("state fifo must fail");
        assert!(err.contains("failed reading state file"), "{err}");

        let big = dir.path().join("big.json");
        std::fs::File::create(&big)
            .unwrap()
            .set_len((MAX_FRAME_BODY_BYTES + 1) as u64)
            .unwrap();
        let err = ControlEndpoint::from_file(&big).expect_err("oversize endpoint must fail");
        assert!(err.contains("exceeds maximum size"), "{err}");
        let err =
            ControlEndpoint::from_service_state_file(&big).expect_err("oversize state must fail");
        assert!(err.contains("exceeds maximum size"), "{err}");
    }
}
