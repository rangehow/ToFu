#![forbid(unsafe_code)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tempfile::TempDir;
use tofu_bytes_util::sha256_hex_str;
use tofu_sql_authority::backend::{Backend, BackendCore, Config};
use tofu_sql_authority::error::StorageError;
use tofu_sql_authority::ops::{registry, Kind};
use tofu_sql_authority::server::{Server, PROTOCOL_VERSION};
use tofu_sql_authority::session::Session;

pub struct Harness {
    pub _dir: Option<TempDir>,
    pub backend: BackendCore,
    next_cmd: AtomicU64,
}

impl Harness {
    #[allow(dead_code)]
    pub fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir for SQL authority test");
        let backend =
            BackendCore::start(Config::for_data_dir(dir.path().to_path_buf())).expect("start SQLite authority backend");
        Self { _dir: Some(dir), backend, next_cmd: AtomicU64::new(1) }
    }

    #[allow(dead_code)]
    pub fn at_dir(data_dir: PathBuf) -> Self {
        let backend = BackendCore::start(Config::for_data_dir(data_dir)).expect("reopen SQLite authority backend");
        Self { _dir: None, backend, next_cmd: AtomicU64::new(1) }
    }

    pub fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(15)
    }

    pub fn now_ms() -> i64 {
        SystemTime::now().duration_since(UNIX_EPOCH).expect("system clock after epoch").as_millis() as i64
    }

    #[allow(dead_code)]
    pub fn sha256_hex(input: &str) -> String {
        sha256_hex_str(input)
    }

    pub fn try_query(&self, operation: &str, payload: Value) -> Result<Value, StorageError> {
        let spec = &registry()[operation];
        assert_eq!(spec.kind, Kind::Query, "{operation} is not a query");
        let map = payload.as_object().expect("query payload must be JSON object");
        self.backend.query(|session: &Session<'_>| (spec.handler)(session, map), Self::deadline())
    }

    pub fn query(&self, operation: &str, payload: Value) -> Value {
        self.try_query(operation, payload).unwrap_or_else(|error| panic!("query {operation} failed: {error:?}"))
    }

    #[allow(dead_code)]
    pub fn query_err(&self, operation: &str, payload: Value) -> StorageError {
        self.try_query(operation, payload).expect_err(&format!("expected query {operation} to fail with StorageError"))
    }

    pub fn try_command(
        &self,
        operation: &str,
        command_id: Option<&str>,
        payload: Value,
    ) -> Result<Value, StorageError> {
        let spec = &registry()[operation];
        assert_ne!(spec.kind, Kind::Query, "{operation} is a query, not a command");
        let digest = sha256_hex_str(&payload.to_string());
        let map = payload.as_object().expect("command payload must be JSON object");
        let requires_receipt = spec.requires_receipt(map);
        let apply = |session: &Session<'_>| {
            let value = (spec.handler)(session, map)?;
            match spec.after {
                Some(after) => after(session, operation, map, value),
                None => Ok(value),
            }
        };
        self.backend.command(
            operation,
            &digest,
            command_id,
            &apply,
            Self::deadline(),
            requires_receipt,
            spec.transaction_timeout_s,
        )
    }

    #[allow(dead_code)]
    pub fn command(&self, operation: &str, payload: Value) -> Value {
        let seq = self.next_cmd.fetch_add(1, Ordering::Relaxed);
        let generated_id = format!("cmd-{operation}-{seq}");
        self.try_command(operation, Some(&generated_id), payload)
            .unwrap_or_else(|error| panic!("command {operation} failed: {error:?}"))
    }

    #[allow(dead_code)]
    pub fn command_with_id(&self, operation: &str, command_id: &str, payload: Value) -> Value {
        self.try_command(operation, Some(command_id), payload)
            .unwrap_or_else(|error| panic!("command {operation} ({command_id}) failed: {error:?}"))
    }

    #[allow(dead_code)]
    pub fn command_err(&self, operation: &str, payload: Value) -> StorageError {
        let seq = self.next_cmd.fetch_add(1, Ordering::Relaxed);
        let generated_id = format!("cmd-err-{operation}-{seq}");
        self.try_command(operation, Some(&generated_id), payload)
            .expect_err(&format!("expected command {operation} to fail with StorageError"))
    }

    #[allow(dead_code)]
    pub fn command_err_with_id(&self, operation: &str, command_id: Option<&str>, payload: Value) -> StorageError {
        self.try_command(operation, command_id, payload)
            .expect_err(&format!("expected command {operation} to fail with StorageError"))
    }

    #[allow(dead_code)]
    pub fn close(self) {
        self.backend.close();
    }
}

/// Loopback `storage.v1` RPC server harness exercising `server.rs`
/// authentication, authorization middleware (`authorize_working_facts`, etc.),
/// command receipts, and `after` hooks end-to-end.
#[allow(dead_code)]
pub struct RpcHarness {
    _dir: TempDir,
    backend: Arc<Backend>,
    server: Arc<Server>,
    addr: SocketAddr,
    token: String,
    next_id: AtomicU64,
    thread: Option<thread::JoinHandle<()>>,
}

#[allow(dead_code)]
impl RpcHarness {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir for RPC authority test");
        let backend =
            Arc::new(Backend::start(Config::for_data_dir(dir.path().to_path_buf())).expect("start SQLite Backend"));
        let token = "test-rpc-secret-token".to_owned();
        let server = Server::new(Arc::clone(&backend), token.clone(), false);
        let listener = Server::bind().expect("bind loopback RPC listener");
        let addr = listener.local_addr().expect("loopback listener address");
        let server_thread = Arc::clone(&server);
        let handle = thread::spawn(move || {
            server_thread.serve(listener);
        });
        Self { _dir: dir, backend, server, addr, token, next_id: AtomicU64::new(1), thread: Some(handle) }
    }

    pub fn call(&self, kind: &str, operation: &str, command_id: Option<&str>, payload: Value) -> Result<Value, Value> {
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut frame = json!({
            "protocol": PROTOCOL_VERSION,
            "request_id": format!("req-{seq}"),
            "auth": self.token,
            "deadline_unix_ms": Harness::now_ms() + 15_000,
            "kind": kind,
            "operation": operation,
            "payload": payload,
        });
        if let Some(id) = command_id {
            frame["command_id"] = json!(id);
        }
        let encoded = serde_json::to_vec(&frame).expect("encode RPC request");
        let mut stream = TcpStream::connect(self.addr).expect("connect to loopback RPC server");
        stream.set_read_timeout(Some(Duration::from_secs(10))).expect("set read timeout");
        stream.write_all(&(encoded.len() as u32).to_be_bytes()).expect("write frame length");
        stream.write_all(&encoded).expect("write frame body");
        stream.flush().expect("flush RPC frame");
        let mut len_buf = [0u8; 4];
        stream.read_exact(&mut len_buf).expect("read response length");
        let resp_len = u32::from_be_bytes(len_buf) as usize;
        let mut resp_buf = vec![0u8; resp_len];
        stream.read_exact(&mut resp_buf).expect("read response body");
        let resp: Value = serde_json::from_slice(&resp_buf).expect("decode RPC response");
        if resp["ok"] == true {
            Ok(resp["result"].clone())
        } else {
            Err(resp["error"].clone())
        }
    }

    pub fn close(mut self) {
        self.server.stop();
        // Wake the blocking `listener.incoming()` call cleanly.
        drop(TcpStream::connect(self.addr));
        if let Some(handle) = self.thread.take() {
            handle.join().expect("RPC server thread stopped cleanly");
        }
        self.backend.close();
    }
}
