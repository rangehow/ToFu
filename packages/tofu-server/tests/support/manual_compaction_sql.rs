//! Exercise the SQLite Sidecar through its authenticated storage.v1 protocol.
//! The loopback relay can pause a command before it reaches SQLite.

use super::{Arc, Duration, Instant, Mutex, Path, Read, TcpListener, TcpStream, Value, Write};
use super::{FakeAuthority, PausedStorageCommand, TOKEN};
use sha2::{Digest, Sha256};
use std::net::Shutdown;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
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
        Self::start_relay(
            Config::for_data_dir(directory.join("sql")),
            Some((operation, None)),
        )
    }

    pub(super) fn start_losing_managed_file_ack(directory: &Path) -> Self {
        Self::start_relay(
            Config::for_data_dir(directory.join("sql")),
            Some(("turn.event.record", Some("project_file_write"))),
        )
    }

    fn start_relay(
        config: Config,
        lose_once: Option<(&'static str, Option<&'static str>)>,
    ) -> Self {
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
                        // Read authority replies independently so an idle upstream close
                        // reaches the caller before it reuses the downstream socket.
                        let (requests, replies) = mpsc::channel();
                        let (forwarded, observed) = mpsc::sync_channel(0);
                        let pause_boundary = Arc::new(Mutex::new(()));
                        let mut upstream = authority.try_clone().unwrap();
                        let mut downstream = socket.try_clone().unwrap();
                        let close_boundary = Arc::clone(&pause_boundary);
                        let forward = thread::spawn(move || {
                            while let Ok(response) = read_frame(&mut upstream) {
                                let Ok(drop_selected_reply) = replies.recv() else {
                                    break;
                                };
                                // A retry must observe the actual committed receipt.
                                if drop_selected_reply
                                    && serde_json::from_slice::<Value>(&response[4..])
                                        .is_ok_and(|reply| reply["ok"] == true)
                                    && !lost_reply.swap(true, Ordering::AcqRel)
                                {
                                    break;
                                }
                                if downstream.write_all(&response).is_err()
                                    || forwarded.send(()).is_err()
                                {
                                    break;
                                }
                            }
                            // During an intentional pause, keep offering the old
                            // connection to the client until the fixture releases it.
                            let _pause = close_boundary.lock().unwrap();
                            let _ = downstream.shutdown(Shutdown::Both);
                        });
                        while let Ok(request) = read_frame(&mut socket) {
                            let request_value: Value =
                                serde_json::from_slice(&request[4..]).unwrap();
                            let operation = request_value["operation"].as_str().unwrap();
                            let payload = &request_value["payload"];
                            seen.lock()
                                .unwrap()
                                .push((operation.to_owned(), payload.clone()));
                            let command = request_value["command_id"].as_str().map(str::to_owned);
                            let disconnect = {
                                let _pause = pause_boundary.lock().unwrap();
                                super::pause_before_command(&pause, operation, payload, command)
                            };
                            if disconnect {
                                break;
                            }
                            let drop_response = lose_once.is_some_and(|(candidate, file_kind)| {
                                candidate == operation
                                    && file_kind.is_none_or(|kind| {
                                        payload["task_event"]["event"]["executionEffect"]["state"]
                                            == "entered"
                                            && payload["task_event"]["event"]["executionEffect"]
                                                ["reconciliation"]["kind"]
                                                == kind
                                    })
                            });
                            if requests.send(drop_response).is_err()
                                || authority.write_all(&request).is_err()
                                || observed.recv().is_err()
                            {
                                break;
                            }
                        }
                        drop(requests);
                        drop(observed);
                        let _ = authority.shutdown(Shutdown::Both);
                        forward.join().unwrap();
                    });
                }
            })
        };
        Self {
            authority: FakeAuthority {
                port,
                seen,
                pause,
                listener: None,
            },
            backend,
            server,
            server_port,
            stop_relay,
            accept: Some(accept),
            relay: Some(relay),
        }
    }

    /// Populate a synthetic retained market row as the fixture's importer.
    /// Application clients still enter through the ordinary authenticated relay.
    pub(super) fn seed_shared_market_observation(&self, payload: &Value) {
        use tofu_storage_client::contract::TRADING_PUT;
        let seed = tofu_sql_authority::ops::plugins::dynamic(TRADING_PUT, "command")
            .unwrap()
            .after
            .unwrap();
        let key = payload["document"]["key"].as_str().unwrap();
        self.backend
            .command(
                TRADING_PUT,
                &format!("{:x}", Sha256::digest(payload.to_string())),
                Some(key),
                &|session| {
                    seed(
                        session,
                        TRADING_PUT,
                        payload.as_object().unwrap(),
                        Value::Null,
                    )
                },
                Instant::now() + Duration::from_secs(10),
                true,
                None,
            )
            .unwrap();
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
        self.backend.command(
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

#[test]
fn sidecar_relay_propagates_idle_authority_eof() {
    use std::time::{SystemTime, UNIX_EPOCH};

    let sidecar = Sidecar::start(&super::scratch("sidecar-relay-idle-eof"));
    let open = |port| {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(super::HTTP_RESPONSE_TIMEOUT))
            .unwrap();
        let deadline =
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap() + super::HTTP_RESPONSE_TIMEOUT;
        let request = serde_json::json!({
            "protocol": "storage.v1",
            "auth": TOKEN,
            "request_id": "sqlite-idle-eof",
            "deadline_unix_ms": deadline.as_millis() as u64,
            "kind": "health",
            "operation": "system.health",
            "payload": {},
            "keep_alive": true,
        });
        let message = serde_json::to_vec(&request).unwrap();
        stream
            .write_all(&(message.len() as u32).to_be_bytes())
            .unwrap();
        stream.write_all(&message).unwrap();
        let response: Value =
            serde_json::from_slice(&read_frame(&mut stream).unwrap()[4..]).unwrap();
        assert_eq!(response["ok"], true, "{response}");
        assert_eq!(
            response["keep_alive"]["idle_timeout_ms"],
            tofu_sql_authority::server::FRAME_TIMEOUT.as_millis() as u64,
            "{response}"
        );
        stream
    };
    let mut direct = open(sidecar.server_port);
    let mut relayed = open(sidecar.authority.port);
    let mut byte = [0];
    assert_eq!(direct.read(&mut byte).unwrap(), 0);
    assert_eq!(
        relayed
            .read(&mut byte)
            .expect("relay should forward idle authority EOF"),
        0
    );
}
