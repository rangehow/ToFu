//! Exercise the SQLite Sidecar through its authenticated storage.v1 protocol.
//! The loopback relay can pause a command before it reaches SQLite.

use super::{Arc, Duration, Instant, Mutex, Path, Read, TcpListener, TcpStream, Value, Write};
use super::{FakeAuthority, PausedStorageCommand, TOKEN};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use tofu_sql_authority::{
    backend::{Backend, Config},
    error::StorageError,
    server::Server,
};

pub(super) struct Sidecar {
    pub authority: FakeAuthority,
    backend: Arc<Backend>,
    server: Arc<Server>,
    server_port: u16,
    stop_relay: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
    relay: Option<JoinHandle<()>>,
}

impl Sidecar {
    pub(super) fn start(directory: &Path) -> Self {
        Self::start_with_config(Config::for_data_dir(directory.join("sql")))
    }

    pub(super) fn start_with_config(config: Config) -> Self {
        Self::start_relay(config, None)
    }

    pub(super) fn start_losing_command_reply(directory: &Path, operation: &'static str) -> Self {
        Self::start_relay(Config::for_data_dir(directory.join("sql")), Some(operation))
    }

    fn start_relay(config: Config, lose_once: Option<&'static str>) -> Self {
        let backend = Arc::new(Backend::start(config).unwrap());
        let server = Server::new(backend.clone(), TOKEN.to_owned(), false);
        let listener = Server::bind().unwrap();
        let server_port = listener.local_addr().unwrap().port();
        let accept = {
            let server = server.clone();
            thread::spawn(move || server.serve(listener))
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let pause = Arc::new(Mutex::new(None::<PausedStorageCommand>));
        let stop_relay = Arc::new(AtomicBool::new(false));
        let lost_reply = Arc::new(AtomicBool::new(false));
        let relay = {
            let seen = seen.clone();
            let pause = pause.clone();
            let stop = stop_relay.clone();
            thread::spawn(move || {
                for socket in listener.incoming() {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(socket) = socket else { break };
                    let seen = seen.clone();
                    let pause = pause.clone();
                    let lost_reply = Arc::clone(&lost_reply);
                    thread::spawn(move || {
                        let mut socket = socket;
                        let mut authority = TcpStream::connect(("127.0.0.1", server_port)).unwrap();
                        while let Ok(request) = read_frame(&mut socket) {
                            let request_value: Value =
                                serde_json::from_slice(&request[4..]).unwrap();
                            let operation = request_value["operation"].as_str().unwrap();
                            let payload = &request_value["payload"];
                            seen.lock()
                                .unwrap()
                                .push((operation.to_owned(), payload.clone()));
                            let command = request_value["command_id"].as_str().map(str::to_owned);
                            if super::pause_before_command(&pause, operation, payload, command) {
                                return;
                            }
                            if authority.write_all(&request).is_err() {
                                return;
                            }
                            let Ok(response) = read_frame(&mut authority) else {
                                return;
                            };
                            // Only discard a reply after the selected command has a
                            // successful SQLite receipt. A retry observes the same commit.
                            if lose_once == Some(operation)
                                && serde_json::from_slice::<Value>(&response[4..])
                                    .is_ok_and(|reply| reply["ok"] == true)
                                && !lost_reply.swap(true, Ordering::AcqRel)
                            {
                                return;
                            }
                            if socket.write_all(&response).is_err() {
                                return;
                            }
                        }
                    });
                }
            })
        };
        Self {
            authority: FakeAuthority { port, seen, pause, listener: None },
            backend,
            server,
            server_port,
            stop_relay,
            accept: Some(accept),
            relay: Some(relay),
        }
    }

    pub(super) fn query_fixture(&self, operation: &str, payload: Value) -> Value {
        let handler = tofu_sql_authority::ops::registry()[operation].handler;
        self.backend
            .query(
                |session| handler(session, payload.as_object().unwrap()),
                Instant::now() + Duration::from_secs(10),
            )
            .unwrap()
    }

    pub(super) fn execute_fixture_sql(&self, statement: &str) {
        self.backend
            .command(
                "test.setup",
                "",
                None,
                &|session| {
                    session.execute(statement, &[])?;
                    Ok(Value::Null)
                },
                Instant::now() + Duration::from_secs(10),
                false,
                None,
            )
            .unwrap();
    }

    pub(super) fn seed(&self, operation: &str, payload: Value, command: &str) -> Value {
        self.try_seed(operation, payload, command).unwrap()
    }

    pub(super) fn try_seed(
        &self,
        operation: &str,
        payload: Value,
        command: &str,
    ) -> Result<Value, StorageError> {
        let spec = &tofu_sql_authority::ops::registry()[operation];
        self.backend
            .command(
                operation,
                &format!("{:x}", Sha256::digest(payload.to_string())),
                Some(command),
                &|session| (spec.handler)(session, payload.as_object().unwrap()),
                Instant::now() + Duration::from_secs(10),
                spec.receipt_required,
                spec.transaction_timeout_s,
            )
    }
}

impl Drop for Sidecar {
    fn drop(&mut self) {
        self.stop_relay.store(true, Ordering::Release);
        let _ = TcpStream::connect(("127.0.0.1", self.authority.port));
        self.relay.take().unwrap().join().unwrap();
        self.server.stop();
        let _ = TcpStream::connect(("127.0.0.1", self.server_port));
        self.accept.take().unwrap().join().unwrap();
        self.backend.close();
    }
}

pub(super) fn read_frame(socket: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut length = [0; 4];
    socket.read_exact(&mut length)?;
    let mut bytes = Vec::from(length);
    bytes.resize(4 + u32::from_be_bytes(length) as usize, 0);
    socket.read_exact(&mut bytes[4..])?;
    Ok(bytes)
}
