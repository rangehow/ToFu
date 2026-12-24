//! Loopback forwards owned by one supervised workspace command.

use super::{connect, peer_page::PairedHome, RelaySockets};
use std::{
    collections::{BTreeMap, HashMap},
    io,
    net::{Ipv4Addr, TcpListener},
    os::fd::AsRawFd,
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
};
use tofu_resource_fabric::{
    command_services::CommandServices,
    network::web_forward::{bind_command_web, WebForward},
    NodeId, ServiceId,
};

type ActiveConnections = Arc<Mutex<Option<HashMap<usize, Arc<RelaySockets>>>>>;

pub(crate) struct CommandForwarders {
    listeners: Vec<(TcpListener, JoinHandle<()>)>,
    active: ActiveConnections,
    _web: Vec<WebForward>,
}

pub(crate) fn bind_command_services(
    services: &CommandServices,
    base: &str,
    credential: &str,
    node: &str,
) -> io::Result<(Vec<(String, String)>, CommandForwarders)> {
    // The workspace command already has an authenticated link. Keep its
    // exact Home and credential for applications started by this command.
    let home = Arc::new(PairedHome {
        base: base.into(),
        secret: credential.into(),
        node_id: NodeId::parse(node).map_err(io::Error::other)?,
    });
    let listeners: BTreeMap<_, _> = services
        .service_ids()
        .into_iter()
        .map(|id| TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map(|listener| (id, listener)))
        .collect::<io::Result<_>>()?;
    let ports = listeners
        .iter()
        .map(|(id, listener)| {
            listener
                .local_addr()
                .map(|address| (id.clone(), address.port()))
        })
        .collect::<io::Result<_>>()?;
    let mut environment = BTreeMap::new();
    services.add_environment(&mut environment, &ports)?;
    let web = bind_command_web(
        services,
        &mut environment,
        super::web::reader(home.clone(), true),
    )?;

    let mut forwarders = CommandForwarders {
        listeners: Vec::new(),
        active: Arc::new(Mutex::new(Some(HashMap::new()))),
        _web: web,
    };
    for (id, listener) in listeners {
        let accept = listener.try_clone()?;
        let active = forwarders.active.clone();
        let home = home.clone();
        let worker = thread::Builder::new()
            .name("tofu-workspace-tcp".into())
            .spawn(move || run_listener(accept, active, home, id))?;
        forwarders.listeners.push((listener, worker));
    }
    Ok((environment.into_iter().collect(), forwarders))
}

fn run_listener(
    listener: TcpListener,
    active: ActiveConnections,
    home: Arc<PairedHome>,
    id: ServiceId,
) {
    for socket in listener.incoming() {
        let Ok(socket) = socket else { break };
        let Ok(sockets) = RelaySockets::new(&socket) else {
            continue;
        };
        let sockets = Arc::new(sockets);
        // The Arc stays live until deregistration, so its address uniquely
        // identifies this connection even if the application port is reused.
        let key = Arc::as_ptr(&sockets) as usize;
        {
            let mut active = active.lock().unwrap_or_else(|e| e.into_inner());
            let Some(active) = active.as_mut() else { break };
            active.insert(key, sockets.clone());
        }
        let registration = Registration {
            active: active.clone(),
            key,
        };
        let home = home.clone();
        let id = id.clone();
        let _ = thread::Builder::new()
            .name("tofu-workspace-relay".into())
            .spawn(move || {
                let _registration = registration;
                if connect(&home, id, socket, &sockets).is_err() {
                    sockets.close();
                }
            });
    }
}

struct Registration {
    active: ActiveConnections,
    key: usize,
}

impl Drop for Registration {
    fn drop(&mut self) {
        if let Some(connections) = self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            connections.remove(&self.key);
        }
    }
}

impl Drop for CommandForwarders {
    fn drop(&mut self) {
        if let Some(connections) = self.active.lock().unwrap_or_else(|e| e.into_inner()).take() {
            for (_, sockets) in connections {
                sockets.close();
            }
        }
        for (listener, _) in &self.listeners {
            // SAFETY: this is a live TCP listener owned by this command.
            // Linux shutdown interrupts accept on its cloned descriptor.
            unsafe { libc::shutdown(listener.as_raw_fd(), libc::SHUT_RDWR) };
        }
        for (_, worker) in self.listeners.drain(..) {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{Shutdown, TcpStream};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    use tofu_resource_fabric::{
        native_workspace::STREAM_PREFIX,
        network::tcp_service::{OpenRequest, OPEN_PATH},
    };

    fn read_http_head(reader: &mut BufReader<&mut TcpStream>) -> (String, HashMap<String, String>) {
        let mut request_line = String::new();
        let n = reader.read_line(&mut request_line).unwrap();
        assert!(n > 0, "expected HTTP request line");
        let mut headers = HashMap::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        (request_line.trim().to_string(), headers)
    }

    fn read_chunked_body(reader: &mut BufReader<&mut TcpStream>) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).unwrap();
            assert!(n > 0, "unexpected EOF reading chunk length");
            let size = usize::from_str_radix(line.trim(), 16).unwrap();
            if size == 0 {
                let mut trailer = String::new();
                reader.read_line(&mut trailer).unwrap();
                break;
            }
            let mut buf = vec![0u8; size];
            reader.read_exact(&mut buf).unwrap();
            let mut crlf = [0u8; 2];
            reader.read_exact(&mut crlf).unwrap();
            assert_eq!(&crlf, b"\r\n");
            out.extend_from_slice(&buf);
        }
        out
    }

    #[test]
    fn bind_command_services_rejects_invalid_node_id() {
        let services: CommandServices = serde_json::from_value(json!({"DB_ADDR": "db"})).unwrap();
        let err = bind_command_services(&services, "http://127.0.0.1:1", "sec", "bad node id!")
            .err()
            .expect("invalid node ID must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::Other);
        assert!(
            err.to_string().contains("invalid") || err.to_string().contains("node"),
            "unexpected node ID error: {err}"
        );
    }

    #[test]
    fn bind_command_services_relays_traffic_and_tears_down_active_streams_on_drop() {
        let dl1 = "10101010101010101010101010101010";
        let ul1 = "20202020202020202020202020202020";
        let dl2 = "30303030303030303030303030303030";
        let ul2 = "40404040404040404040404040404040";

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let home_port = listener.local_addr().unwrap().port();
        let (uploaded_tx, uploaded_rx) = mpsc::channel();
        let (release_idle_tx, release_idle_rx) = mpsc::channel::<()>();
        let release_idle_rx = Arc::new(Mutex::new(release_idle_rx));

        // Expect 6 HTTP connections total: 2 * (POST open + GET download + PUT upload).
        let server = thread::spawn(move || {
            let open_count = Arc::new(Mutex::new(0usize));
            let mut handlers = Vec::new();
            for _ in 0..6 {
                let (mut stream, _) = listener.accept().unwrap();
                let open_count = open_count.clone();
                let uploaded_tx = uploaded_tx.clone();
                let release_rx = release_idle_rx.clone();
                handlers.push(thread::spawn(move || {
                    let mut reader = BufReader::new(&mut stream);
                    let (line, headers) = read_http_head(&mut reader);
                    assert_eq!(
                        headers.get("x-bridge-secret").map(String::as_str),
                        Some("cmd-secret")
                    );
                    if line == format!("POST {OPEN_PATH} HTTP/1.1") {
                        let len: usize = headers["content-length"].parse().unwrap();
                        let mut body = vec![0u8; len];
                        reader.read_exact(&mut body).unwrap();
                        let req: OpenRequest = serde_json::from_slice(&body).unwrap();
                        assert_eq!(req.node_id.as_str(), "node-cmd");
                        assert_eq!(req.service_id.as_str(), "db");
                        let idx = {
                            let mut guard = open_count.lock().unwrap();
                            let current = *guard;
                            *guard += 1;
                            current
                        };
                        let payload = if idx == 0 {
                            json!({"download": dl1, "upload": ul1}).to_string()
                        } else {
                            json!({"download": dl2, "upload": ul2}).to_string()
                        };
                        let reply = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                            payload.len()
                        );
                        stream.write_all(reply.as_bytes()).unwrap();
                        stream.flush().unwrap();
                    } else if line == format!("GET {STREAM_PREFIX}{dl1} HTTP/1.1") {
                        let payload = b"hello-from-provider";
                        let reply = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        );
                        stream.write_all(reply.as_bytes()).unwrap();
                        stream.write_all(payload).unwrap();
                        stream.flush().unwrap();
                    } else if line == format!("PUT {STREAM_PREFIX}{ul1} HTTP/1.1") {
                        let body = read_chunked_body(&mut reader);
                        uploaded_tx.send(body).unwrap();
                        stream
                            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                            .unwrap();
                        stream.flush().unwrap();
                    } else if line == format!("GET {STREAM_PREFIX}{dl2} HTTP/1.1") {
                        stream
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nready\r\n",
                            )
                            .unwrap();
                        stream.flush().unwrap();
                        release_rx
                            .lock()
                            .unwrap()
                            .recv()
                            .expect("test signals idle command download shutdown");
                    } else if line == format!("PUT {STREAM_PREFIX}{ul2} HTTP/1.1") {
                        let mut sink = [0u8; 64];
                        while matches!(reader.read(&mut sink), Ok(n) if n > 0) {}
                    } else {
                        panic!("unexpected fake Home request: {line}");
                    }
                }));
            }
            for h in handlers {
                h.join().unwrap();
            }
        });

        let services: CommandServices = serde_json::from_value(json!({"DB_ADDR": "db"})).unwrap();
        let (env, forwarders) = bind_command_services(
            &services,
            &format!("http://127.0.0.1:{home_port}"),
            "cmd-secret",
            "node-cmd",
        )
        .expect("bind_command_services succeeded");
        assert_eq!(env.len(), 1);
        assert_eq!(env[0].0, "DB_ADDR");
        let bound_addr = env[0].1.clone();
        assert!(
            bound_addr.starts_with("127.0.0.1:"),
            "expected loopback addr, got {bound_addr}"
        );

        // Connection 1: full-duplex request & response relay through the bound loopback listener.
        let mut client1 = TcpStream::connect(&bound_addr).unwrap();
        client1.write_all(b"hello-from-cmd").unwrap();
        client1.shutdown(Shutdown::Write).unwrap();
        let mut response = Vec::new();
        client1.read_to_end(&mut response).unwrap();
        assert_eq!(response, b"hello-from-provider");
        assert_eq!(
            uploaded_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("command upload received"),
            b"hello-from-cmd"
        );

        // Connection 2: stays open until Drop revokes active relays and tears down the listener.
        let mut client2 = TcpStream::connect(&bound_addr).unwrap();
        let mut ready = [0u8; 5];
        client2.read_exact(&mut ready).unwrap();
        assert_eq!(&ready, b"ready");

        let started = Instant::now();
        drop(forwarders);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "CommandForwarders::drop stalled for {:?}",
            started.elapsed()
        );

        client2
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut buf = [0u8; 8];
        let closed_read = client2.read(&mut buf);
        assert!(
            matches!(closed_read, Ok(0) | Err(_)),
            "active command client must close on drop, got {closed_read:?}"
        );

        let err = TcpStream::connect(&bound_addr)
            .expect_err("dropped command listener must refuse new connections");
        assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused);

        release_idle_tx.send(()).unwrap();
        server.join().unwrap();
    }
}
