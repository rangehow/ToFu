//! The execution host's MCP relay owner, wire-compatible with
//! `packages/tofu-runtime/src` and `packages/tofu-mcp/src` (the Python
//! oracles): an unchanged Python `RelayedMCPBridge` in a shard reaches this
//! owner's bridges.
//!
//! Protocol: a network-order u32 length precedes one UTF-8 JSON object, both
//! directions. Request `{format, token, method, params[, keep]}`; response
//! `{format, result, error[, kept]}`. One call per connection, except session
//! verbs (`catalog`, `list_servers`) with `keep: true`, which read the next
//! request on the same connection until EOF. During a non-kept call any byte,
//! EOF or error from the caller cancels it (the caller's stop). A lost answer
//! is never replayed. Failures keep their category (`_error_kind`).

use crate::bridge::{Bridge, CallOptions};
use crate::errors::CallError;
use crate::pyjson;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

pub const FORMAT: &str = "tofu.mcp-bridge-relay/v1";
pub const RECORD_NAME: &str = "mcp-bridge-relay.json";
/// `ACKNOWLEDGEMENT_SECONDS` of the private execution-control contract.
pub const ACKNOWLEDGEMENT: Duration = Duration::from_secs(2);
const SESSION_METHODS: [&str; 2] = ["catalog", "list_servers"];
const METHODS: [&str; 3] = ["catalog", "list_servers", "call_tool"];

/// Owner bridges by owner id; a missing owner gets an empty bridge, like `get_bridge`.
pub type Bridges = Arc<dyn Fn(u64) -> Arc<Bridge> + Send + Sync>;

pub fn record_path(project: &Path) -> PathBuf {
    project.join("data").join(RECORD_NAME)
}

static TEMP_FILE_NONCE: AtomicU64 = AtomicU64::new(0);

#[cfg(unix)]
pub(crate) fn open_nofollow_read(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
}

#[cfg(not(unix))]
pub(crate) fn open_nofollow_read(path: &Path) -> std::io::Result<std::fs::File> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "symbolic link refused",
        ));
    }
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path is not a regular file",
        ));
    }
    std::fs::OpenOptions::new().read(true).open(path)
}

/// Open `path` without following a trailing symlink or blocking on FIFOs,
/// verify the opened descriptor is a regular file, and read at most `max_bytes`.
pub(crate) fn read_regular_nofollow_bounded(
    path: &Path,
    max_bytes: usize,
) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let file = open_nofollow_read(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path is not a regular file",
        ));
    }
    let limit = max_bytes as u64;
    if meta.len() > limit {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("file exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    let mut raw = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut raw)?;
    if raw.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("file exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    Ok(raw)
}

/// Read UTF-8 text from `path` via [`read_regular_nofollow_bounded`].
pub(crate) fn read_regular_nofollow_to_string_bounded(
    path: &Path,
    max_bytes: usize,
) -> std::io::Result<String> {
    let raw = read_regular_nofollow_bounded(path, max_bytes)?;
    String::from_utf8(raw).map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
}

struct TempFileGuard<'a> {
    path: &'a Path,
    armed: bool,
}

impl Drop for TempFileGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(self.path);
        }
    }
}

fn reject_symlink(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to replace symlink target",
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn temp_path_with_nonce(path: &Path, nonce: u64) -> std::io::Result<PathBuf> {
    let name = path.file_name().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no file name")
    })?;
    let mut temp_name = OsString::from(".");
    temp_name.push(name);
    temp_name.push(format!(".tmp-{}-{nonce}", std::process::id()));
    Ok(path.with_file_name(temp_name))
}

fn write_file_atomic_via_temp(
    path: &Path,
    temp: &Path,
    bytes: &[u8],
    unix_mode: Option<u32>,
) -> std::io::Result<()> {
    #[cfg(not(unix))]
    let _ = unix_mode;
    reject_symlink(path)?;
    #[cfg(not(unix))]
    if matches!(
        std::fs::symlink_metadata(temp),
        Ok(meta) if meta.file_type().is_symlink()
    ) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "refusing to follow symlink at temporary path",
        ));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        if let Some(mode) = unix_mode {
            opts.mode(mode);
        }
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let mut file = opts.open(temp)?;
    // Arm cleanup only after exclusive creation so a pre-existing file or
    // symlink at `temp` is never unlinked on error.
    let mut guard = TempFileGuard {
        path: temp,
        armed: true,
    };
    std::io::Write::write_all(&mut file, bytes)?;
    file.sync_all()?;
    drop(file);
    reject_symlink(path)?;
    std::fs::rename(temp, path)?;
    guard.armed = false;
    Ok(())
}

/// Atomically write `bytes` to `path` via a freshly created sibling temp file
/// (`O_NOFOLLOW | O_CLOEXEC` on Unix), rejecting symlinks at `path` or the temp
/// path and removing the temp file if any step fails before rename succeeds.
pub(crate) fn write_file_atomic(
    path: &Path,
    bytes: &[u8],
    unix_mode: Option<u32>,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let nonce = TEMP_FILE_NONCE.fetch_add(1, Ordering::Relaxed);
    let temp = temp_path_with_nonce(path, nonce)?;
    write_file_atomic_via_temp(path, &temp, bytes, unix_mode)
}

#[cfg(unix)]
fn random_token_from_path(path: &Path) -> std::io::Result<String> {
    let mut bytes = [0u8; 32];
    let mut file = std::fs::File::open(path)?;
    std::io::Read::read_exact(&mut file, &mut bytes)?;
    Ok(hex::encode(bytes))
}

fn random_token() -> std::io::Result<String> {
    #[cfg(unix)]
    {
        random_token_from_path(Path::new("/dev/urandom"))
    }
    #[cfg(all(not(unix), feature = "native-network"))]
    {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|err| {
            std::io::Error::other(format!("OS CSPRNG unavailable for relay token: {err}"))
        })?;
        Ok(hex::encode(bytes))
    }
    #[cfg(all(not(unix), not(feature = "native-network")))]
    {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "OS CSPRNG unavailable for relay token without native-network feature",
        ))
    }
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    tofu_bytes_util::constant_time_eq(a.as_bytes(), b.as_bytes())
}

fn encode(value: &Value) -> std::io::Result<Vec<u8>> {
    let body = pyjson::dumps(value, pyjson::COMPACT_ASCII).into_bytes();
    if body.len() > MAX_FRAME_BODY_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "relay frame body length {} exceeds limit {MAX_FRAME_BODY_BYTES}",
                body.len()
            ),
        ));
    }
    let len = u32::try_from(body.len()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "relay frame body length overflows u32",
        )
    })?;
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(&body);
    Ok(frame)
}

async fn read_frame<R>(stream: &mut R, deadline: Option<Duration>) -> std::io::Result<Option<Value>>
where
    R: AsyncRead + Unpin,
{
    let mut header = [0u8; 4];
    let first = async {
        let n = stream.read(&mut header[..1]).await?;
        if n == 0 {
            return Ok(None);
        }
        stream.read_exact(&mut header[1..]).await?;
        let len = usize::try_from(u32::from_be_bytes(header)).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "relay frame length exceeds addressable size",
            )
        })?;
        if len == 0 || len > MAX_FRAME_BODY_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("relay frame length {len} outside 1..={MAX_FRAME_BODY_BYTES}"),
            ));
        }
        let mut body = vec![0u8; len];
        stream.read_exact(&mut body).await?;
        serde_json::from_slice(&body)
            .map(Some)
            .map_err(std::io::Error::other)
    };
    match deadline {
        Some(limit) => tokio::time::timeout(limit, first)
            .await
            .map_err(|_| std::io::Error::other("deadline"))?,
        None => first.await,
    }
}

pub struct RelayServer {
    path: PathBuf,
    token: String,
    closing: CancellationToken,
    calls: Arc<Mutex<BTreeMap<u64, CancellationToken>>>,
    accept: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl RelayServer {
    /// Listen on loopback and publish the endpoint record (mode 0600, atomically replaced).
    pub async fn start(path: PathBuf, bridges: Bridges) -> std::io::Result<Arc<RelayServer>> {
        let token = random_token()?;
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();
        let server = Arc::new(RelayServer {
            path: path.clone(),
            token,
            closing: CancellationToken::new(),
            calls: Arc::new(Mutex::new(BTreeMap::new())),
            accept: Mutex::new(None),
        });
        let record = json!({"format": FORMAT, "host": "127.0.0.1", "port": port, "pid": std::process::id(), "token": server.token});
        write_file_atomic(
            &path,
            pyjson::dumps(&record, pyjson::SPACED).as_bytes(),
            Some(0o600),
        )?;
        let accept_server = server.clone();
        let handle = tokio::spawn(async move {
            let mut next_id = 0u64;
            loop {
                let accepted = tokio::select! {
                    () = accept_server.closing.cancelled() => return,
                    accepted = listener.accept() => accepted,
                };
                let Ok((stream, _)) = accepted else { continue };
                let _ = stream.set_nodelay(true);
                next_id += 1;
                let cancel = CancellationToken::new();
                accept_server
                    .calls
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(next_id, cancel.clone());
                let call_server = accept_server.clone();
                let bridges = bridges.clone();
                let id = next_id;
                tokio::spawn(async move {
                    call_server.serve(stream, cancel, bridges).await;
                    call_server
                        .calls
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(&id);
                });
            }
        });
        *server.accept.lock().unwrap_or_else(|p| p.into_inner()) = Some(handle);
        Ok(server)
    }

    pub fn port_record(&self) -> &Path {
        &self.path
    }

    /// Connections whose call or session is still entered (the oracle's `_calls`).
    pub fn active_calls(&self) -> usize {
        self.calls.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    async fn serve(&self, mut stream: TcpStream, cancel: CancellationToken, bridges: Bridges) {
        let mut deadline = Some(ACKNOWLEDGEMENT);
        loop {
            let request = tokio::select! {
                () = self.closing.cancelled() => return,
                request = read_frame(&mut stream, deadline) => request,
            };
            let Ok(Some(request)) = request else { return };
            let method = request
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let valid = request.get("format").and_then(Value::as_str) == Some(FORMAT)
                && request
                    .get("token")
                    .and_then(Value::as_str)
                    .is_some_and(|t| constant_time_eq(t, &self.token))
                && METHODS.contains(&method.as_str())
                && request.get("params").is_some_and(Value::is_object);
            let keep = valid
                && request.get("keep") == Some(&Value::Bool(true))
                && SESSION_METHODS.contains(&method.as_str());
            let mut response = if !valid {
                json!({"format": FORMAT, "result": null, "error": "relay_refused"})
            } else if keep {
                answer(&method, &request["params"], None, &bridges).await
            } else {
                let (mut reader, mut writer) = stream.split();
                let watcher = async {
                    let mut byte = [0u8; 1];
                    let _ = reader.read(&mut byte).await;
                };
                let outcome = tokio::select! {
                    response = answer(&method, &request["params"], Some(cancel.clone()), &bridges) => Some(response),
                    () = watcher => { cancel.cancel(); None }
                };
                match outcome {
                    Some(response) => {
                        if let Ok(frame) = encode(&response) {
                            let _ = tokio::time::timeout(ACKNOWLEDGEMENT, writer.write_all(&frame))
                                .await;
                        }
                    }
                    None => {
                        // The caller left: its call was cancelled; nothing to deliver.
                    }
                }
                let _ = stream.shutdown().await;
                return;
            };
            if keep {
                response["kept"] = Value::Bool(true);
            }
            let Ok(frame) = encode(&response) else {
                let _ = stream.shutdown().await;
                return;
            };
            if tokio::time::timeout(ACKNOWLEDGEMENT, stream.write_all(&frame))
                .await
                .is_err()
                || !keep
            {
                let _ = stream.shutdown().await;
                return;
            }
            deadline = None;
        }
    }

    /// Withdraw admission, cancel entered calls, and remove our record.
    pub async fn close(&self) {
        self.closing.cancel();
        for cancel in self
            .calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
        {
            cancel.cancel();
        }
        let handle = self.accept.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(handle) = handle {
            let _ = handle.await;
        }
        if let Ok(text) = read_regular_nofollow_to_string_bounded(&self.path, MAX_FRAME_BODY_BYTES)
        {
            let current: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            if current.get("token").and_then(Value::as_str) == Some(&self.token) {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

fn bad_request(kind: &str) -> Value {
    json!({"format": FORMAT, "result": null, "error": format!("relay_bad_request: {kind}")})
}

async fn answer(
    method: &str,
    params: &Value,
    cancel: Option<CancellationToken>,
    bridges: &Bridges,
) -> Value {
    let Some(owner) = params.get("owner_user_id") else {
        return bad_request("KeyError");
    };
    let Some(owner) = owner.as_u64() else {
        return bad_request("TypeError");
    };
    let bridge = bridges(owner);
    let result = match method {
        "catalog" => bridge.catalog_mirror(
            &params
                .get("known")
                .map(crate::pyos::py_str)
                .filter(|k| k != "None")
                .unwrap_or_default(),
        ),
        "list_servers" => Value::Array(bridge.list_servers()),
        _ => {
            let (Some(name), Some(arguments)) = (
                params.get("name").and_then(Value::as_str),
                params.get("arguments"),
            ) else {
                return bad_request("KeyError");
            };
            let options = match call_options(params, cancel) {
                Ok(options) => options,
                Err(error) => {
                    return json!({"format": FORMAT, "result": {"error": {"kind": error.kind(), "message": error.message()}}, "error": null})
                }
            };
            match bridge.call_tool(name, arguments.clone(), options).await {
                Ok(output) => json!({"result": output.relay_encode()}),
                Err(error) => json!({"error": {"kind": error.kind(), "message": error.message()}}),
            }
        }
    };
    json!({"format": FORMAT, "result": result, "error": null})
}

/// Relay/host call parameters with the oracle's argument checks.
pub fn call_options(
    params: &Value,
    cancel: Option<CancellationToken>,
) -> Result<CallOptions, CallError> {
    let timeout_override = match params.get("timeout_override") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) if n.is_i64() && n.as_i64().is_some_and(|v| v > 0) => n.as_i64(),
        Some(_) => {
            return Err(CallError::Invalid(
                "MCP timeout_override must be a positive integer".into(),
            ))
        }
    };
    let retry_on_disconnect = match params.get("retry_on_disconnect") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(flag)) => Some(*flag),
        Some(_) => {
            return Err(CallError::Invalid(
                "MCP retry_on_disconnect must be a boolean or None".into(),
            ))
        }
    };
    let meta = match params.get("meta") {
        None | Some(Value::Null) => None,
        Some(Value::Object(map)) => Some(map.clone()),
        Some(_) => {
            return Err(CallError::Invalid(
                "MCP request meta must be an object or None".into(),
            ))
        }
    };
    Ok(CallOptions {
        timeout_override,
        cancel,
        retry_on_disconnect,
        meta,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_bridges() -> Bridges {
        Arc::new(|_owner| unreachable!("relay test does not dispatch bridge calls"))
    }

    async fn loopback_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (client, accepted) = tokio::join!(TcpStream::connect(addr), listener.accept());
        (client.unwrap(), accepted.unwrap().0)
    }

    #[tokio::test]
    async fn read_frame_rejects_zero_and_oversized_frames_before_reading_payload() {
        for bad_len in [0u32, (MAX_FRAME_BODY_BYTES as u32) + 1, u32::MAX] {
            let mut raw = bad_len.to_be_bytes().to_vec();
            raw.extend_from_slice(b"trailing-payload");
            let mut cursor = std::io::Cursor::new(raw);
            let err = read_frame(&mut cursor, None)
                .await
                .expect_err("header must be rejected");
            assert_eq!(
                err.kind(),
                std::io::ErrorKind::InvalidData,
                "len={bad_len} produced unexpected error: {err}"
            );
            assert_eq!(
                cursor.position(),
                4,
                "len={bad_len} must not read past the 4-byte header"
            );

            let (mut client, mut server) = loopback_pair().await;
            client.write_all(&bad_len.to_be_bytes()).await.unwrap();
            client.flush().await.unwrap();
            let err = read_frame(&mut server, Some(Duration::from_millis(200)))
                .await
                .expect_err("header must be rejected");
            assert_eq!(
                err.kind(),
                std::io::ErrorKind::InvalidData,
                "loopback len={bad_len} produced unexpected error: {err}"
            );
        }
    }

    #[tokio::test]
    async fn encode_round_trips_and_rejects_oversized_payloads() {
        let payload = json!({"ok": true, "n": 42});
        let frame = encode(&payload).unwrap();
        let mut cursor = std::io::Cursor::new(frame);
        assert_eq!(read_frame(&mut cursor, None).await.unwrap(), Some(payload));

        let oversized = json!("a".repeat(MAX_FRAME_BODY_BYTES));
        let err = encode(&oversized).expect_err("oversized payload must be rejected");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[cfg(unix)]
    #[test]
    fn random_token_fails_closed_on_missing_or_short_source() {
        let token = random_token().unwrap();
        assert_eq!(token.len(), 64);
        assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));

        let dir = tempfile::tempdir().unwrap();
        assert!(random_token_from_path(&dir.path().join("missing")).is_err());
        let short = dir.path().join("short");
        std::fs::write(&short, [0u8; 16]).unwrap();
        assert!(random_token_from_path(&short).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn relay_server_rejects_symlinks_sets_0600_and_cleans_up_temp_on_error() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim.json");
        std::fs::write(&victim, b"keep-me").unwrap();

        // 1. Pre-planted symlink at the relay record path must be rejected.
        let link_path = dir.path().join("relay-link.json");
        symlink(&victim, &link_path).unwrap();
        let err = RelayServer::start(link_path.clone(), empty_bridges())
            .await
            .err()
            .expect("symlinked relay path must be rejected");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(std::fs::symlink_metadata(&link_path)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep-me");

        // 2. Pre-planted symlink at the legacy predictable temp path must never be followed.
        let normal_dir = tempfile::tempdir().unwrap();
        let record = normal_dir.path().join(RECORD_NAME);
        let legacy_temp = record.with_extension(format!("json.tmp-{}", std::process::id()));
        symlink(&victim, &legacy_temp).unwrap();
        let server = RelayServer::start(record.clone(), empty_bridges())
            .await
            .expect("start should use a unique temp file instead of following legacy temp");
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep-me");
        assert_eq!(
            std::fs::metadata(&record).unwrap().permissions().mode() & 0o777,
            0o600
        );
        server.close().await;
        assert!(!record.exists());

        // 3. Rename error (destination is a directory) must not leave temp files behind.
        let err_dir = tempfile::tempdir().unwrap();
        let dir_target = err_dir.path().join("as-dir.json");
        std::fs::create_dir(&dir_target).unwrap();
        assert!(RelayServer::start(dir_target.clone(), empty_bridges())
            .await
            .is_err());
        let leftovers: Vec<_> = std::fs::read_dir(err_dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .filter(|name| name != "as-dir.json")
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");

        // 4. Pre-planted symlink at the exact temp path fails closed without unlinking it or touching victim.
        let exact_dir = tempfile::tempdir().unwrap();
        let exact_target = exact_dir.path().join(RECORD_NAME);
        let exact_temp = exact_dir.path().join(".mcp-bridge-relay.json.tmp-exact");
        symlink(&victim, &exact_temp).unwrap();
        assert!(
            write_file_atomic_via_temp(&exact_target, &exact_temp, b"new", Some(0o600)).is_err()
        );
        assert!(std::fs::symlink_metadata(&exact_temp)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep-me");
        assert!(!exact_target.exists());
    }

    #[cfg(unix)]
    #[test]
    fn read_regular_nofollow_bounded_rejects_directory_symlink_and_oversized() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let err =
            read_regular_nofollow_bounded(dir.path(), 64).expect_err("directory must be rejected");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);

        let regular = dir.path().join("ok.txt");
        std::fs::write(&regular, "abcd").unwrap();
        assert_eq!(read_regular_nofollow_bounded(&regular, 4).unwrap(), b"abcd");
        let err = read_regular_nofollow_bounded(&regular, 3)
            .expect_err("file exceeding max must be rejected");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

        let link = dir.path().join("link.txt");
        symlink(&regular, &link).unwrap();
        assert!(read_regular_nofollow_bounded(&link, 64).is_err());

        let fifo = dir.path().join("pipe");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed: {status}");
        let err = read_regular_nofollow_bounded(&fifo, 64)
            .expect_err("FIFO must be rejected without blocking");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn relay_close_does_not_follow_symlinked_record_file() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join(RECORD_NAME);
        let server = RelayServer::start(record.clone(), empty_bridges())
            .await
            .unwrap();
        let target = dir.path().join("external-record.json");
        std::fs::write(&target, json!({"token": server.token}).to_string()).unwrap();
        std::fs::remove_file(&record).unwrap();
        symlink(&target, &record).unwrap();

        server.close().await;

        assert!(
            std::fs::symlink_metadata(&record).is_ok(),
            "close must not follow symlink and remove it"
        );
        assert!(target.exists());
    }
}
