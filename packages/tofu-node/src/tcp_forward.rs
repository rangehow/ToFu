//! Loopback TCP forwarder and provider side of a paired Resource Fabric tunnel.

use crate::{commands::egress::wire, config, http, peer_page};
use serde_json::Value;
use std::{
    io::{self, Read, Write},
    net::{Ipv4Addr, Shutdown, TcpListener, TcpStream},
    process::ExitCode,
    sync::{Arc, Mutex},
    time::Duration,
};
use tofu_resource_fabric::{
    native_workspace::STREAM_PREFIX,
    network::{
        http_service::{address, parse_address, ForwardProtocol, ADDRESS_PREFIX},
        public_page::{PeerPageRequest, MAX_REPLY_BYTES, PAGE_REQUEST_TIMEOUT},
        tcp_service::{OpenRequest, TcpService, TunnelStreams, OPEN_PATH},
        web_forward::WebTarget,
    },
    ServiceId,
};

#[cfg(target_os = "linux")]
mod command;
#[cfg(target_os = "linux")]
pub(crate) use command::bind_command_services;
mod web;

const USAGE: &str =
    "usage: tofu node forward <service address or ID | public HTTP(S) URL> [--port <port>] [--home <attachment ID or name>]";

enum Target {
    Named(ServiceId),
    Web(tofu_resource_fabric::network::public_page::PublicPage),
}

pub(crate) fn run(args: &[String]) -> ExitCode {
    if args == ["-h"] || args == ["--help"] {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let Some((target, port, home)) = parse_args(args) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let result = forward(target, port, home);
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("tofu node forward: {error}");
            ExitCode::FAILURE
        }
    }
}

fn parse_args(args: &[String]) -> Option<(Target, u16, Option<&str>)> {
    let mut service = None;
    let mut port = None;
    let mut home = None;
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--port" if port.is_none() => port = Some(args.next()?.parse().ok()?),
            "--home" if home.is_none() => {
                home = Some(
                    args.next()
                        .filter(|name| !name.is_empty() && !name.starts_with('-'))?,
                )
            }
            arg if !arg.starts_with('-') && service.is_none() => {
                service = Some(if arg.starts_with(ADDRESS_PREFIX) {
                    Target::Named(parse_address(arg)?)
                } else if arg.contains("://") {
                    Target::Web(tofu_resource_fabric::network::public_page::PublicPage::parse(arg)?)
                } else {
                    Target::Named(parse_address(&address(&ServiceId::parse(arg).ok()?))?)
                });
            }
            _ => return None,
        }
    }
    Some((service?, port.unwrap_or_default(), home))
}

fn forward(target: Target, port: u16, home: Option<&str>) -> Result<(), String> {
    let home = Arc::new(peer_page::paired_home(home)?);
    match target {
        Target::Web(page) => web::listen(WebTarget::Public(page), port, home),
        Target::Named(id) => {
            let request = PeerPageRequest {
                node_id: home.node_id.clone(),
                url: address(&id),
                shared_export: false,
            };
            match http::forward_protocol(&home.base, &home.secret, &request)
                .map_err(|failure| failure.message())?
            {
                Some(ForwardProtocol::Http) => web::listen(WebTarget::Named(id), port, home),
                Some(ForwardProtocol::Tcp) | None => listen_tcp(id, port, home),
            }
        }
    }
}

fn listen_tcp(
    service_id: ServiceId,
    port: u16,
    home: Arc<peer_page::PairedHome>,
) -> Result<(), String> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .map_err(|error| format!("Could not bind the loopback listener: {error}"))?;
    println!(
        "{}",
        listener.local_addr().map_err(|error| error.to_string())?
    );
    io::stdout().flush().map_err(|error| error.to_string())?;
    for socket in listener.incoming() {
        let socket = socket.map_err(|error| error.to_string())?;
        let home = home.clone();
        let id = service_id.clone();
        std::thread::Builder::new()
            .name("tofu-tcp-consumer".into())
            .spawn(move || {
                let result = RelaySockets::new(&socket)
                    .map_err(|error| error.to_string())
                    .and_then(|sockets| connect(&home, id, socket, &sockets));
                if let Err(error) = result {
                    eprintln!("tofu node forward: {error}");
                }
            })
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn connect(
    home: &peer_page::PairedHome,
    id: ServiceId,
    socket: TcpStream,
    sockets: &RelaySockets,
) -> Result<(), String> {
    let request = OpenRequest {
        node_id: home.node_id.clone(),
        service_id: id,
    };
    let streams = open_home_tunnel(home, &request, sockets)?;
    relay(&home.base, &home.secret, streams, socket, sockets)
}

fn open_home_tunnel(
    home: &peer_page::PairedHome,
    request: &OpenRequest,
    sockets: &RelaySockets,
) -> Result<TunnelStreams, String> {
    let ttl = crate::contract::bridge()["x-resource-limits"]["replay_retention_seconds"]
        .as_f64()
        .expect("desktop replay lifetime");
    let destination = format!("{}{OPEN_PATH}", home.base);
    let url = wire::parse_url(&destination).map_err(|_| "The paired Home address is invalid.")?;
    let proxy = http::proxy_for(&destination);
    let options = wire::Options {
        proxy: proxy.as_deref(),
        connect_timeout: PAGE_REQUEST_TIMEOUT,
        read_timeout: Duration::from_secs_f64(ttl),
    };
    let headers = paired_headers(&home.secret, "application/json");
    let body = serde_json::to_vec(request).expect("TCP open request serializes");
    let opening = sockets.track(Leg::Opening)?;
    let reply = wire::send("POST", &url, &headers, &body, &options, &mut |socket| {
        opening.register(socket)
    })
    .map_err(|_| "The paired Home is unreachable.")?;
    match reply.status {
        200 => serde_json::from_reader::<_, TunnelStreams>(
            reply.into_body().take(MAX_REPLY_BYTES as u64),
        )
        .ok()
        .filter(TunnelStreams::valid)
        .ok_or_else(|| "The paired Home returned invalid stream IDs.".into()),
        401 | 403 => Err("This node has no active pairing with the selected Home.".into()),
        404 => Err("No authorized online node could open this TCP service.".into()),
        _ => Err("The paired Home could not open the TCP service.".into()),
    }
}

pub(crate) fn open_provider(base: &str, credential: &str, params: &Value) -> Result<(), String> {
    let service = params["target"]
        .as_str()
        .and_then(TcpService::from_target)
        .filter(|service| {
            crate::inventory::network::tcp_services(&config::load()).contains(service)
        })
        .ok_or("The node does not offer this TCP endpoint.")?;
    let streams = serde_json::from_value::<TunnelStreams>(params["streams"].clone())
        .ok()
        .filter(TunnelStreams::valid)
        .ok_or("Invalid paired TCP stream IDs.")?;
    let (host, port) = service.connect_address();
    let socket = wire::dial(host, port, PAGE_REQUEST_TIMEOUT)
        .map_err(|_| "The serving node could not connect to the TCP endpoint.")?;
    let sockets = RelaySockets::new(&socket).map_err(|error| error.to_string())?;
    let (base, credential) = (base.to_owned(), credential.to_owned());
    std::thread::Builder::new()
        .name("tofu-tcp-provider".into())
        .spawn(move || {
            if relay(&base, &credential, streams, socket, &sockets).is_err() {
                crate::log::warn("The paired TCP stream ended with a transport error.");
            }
        })
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn relay(
    base: &str,
    credential: &str,
    streams: TunnelStreams,
    socket: TcpStream,
    sockets: &RelaySockets,
) -> Result<(), String> {
    let mut writer = socket.try_clone().map_err(|error| error.to_string())?;
    let download = format!("{base}{STREAM_PREFIX}{}", streams.download);
    let upload = format!("{base}{STREAM_PREFIX}{}", streams.upload);
    std::thread::scope(|scope| {
        let receive = scope.spawn(|| {
            let result =
                receive_from_home(&download, credential, &mut writer, sockets).and_then(|()| {
                    writer
                        .shutdown(Shutdown::Write)
                        .map_err(|error| error.to_string())
                });
            if result.is_err() {
                sockets.close();
            }
            result
        });
        let sent = send_to_home(&upload, credential, &socket, sockets);
        if sent.is_err() {
            sockets.close();
        }
        let received = receive
            .join()
            .map_err(|_| "The paired receive stream stopped.")?;
        sent.and(received)
    })
}

fn receive_from_home(
    destination: &str,
    credential: &str,
    writer: &mut TcpStream,
    sockets: &RelaySockets,
) -> Result<(), String> {
    let url = wire::parse_url(destination).map_err(|_| "The paired Home address is invalid.")?;
    let proxy = http::proxy_for(destination);
    let options = wire::Options {
        proxy: proxy.as_deref(),
        connect_timeout: PAGE_REQUEST_TIMEOUT,
        read_timeout: PAGE_REQUEST_TIMEOUT,
    };
    let receive = sockets.track(Leg::Receive)?;
    let response = wire::send(
        "GET",
        &url,
        &paired_headers(credential, "application/octet-stream"),
        &[],
        &options,
        &mut |socket| receive.register(socket),
    )
    .map_err(|_| "The paired Home did not open the TCP download stream.")?;
    if response.status != 200 {
        return Err("The paired Home did not open the TCP download stream.".into());
    }
    // An established TCP application can stay idle. Socket tracking, not
    // a read timeout, stops it when the owning command or relay ends.
    receive.remove_read_timeout()?;
    io::copy(&mut response.into_body(), writer)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

fn send_to_home(
    destination: &str,
    credential: &str,
    mut input: &TcpStream,
    sockets: &RelaySockets,
) -> Result<(), String> {
    let url = wire::parse_url(destination).map_err(|_| "The paired Home address is invalid.")?;
    let proxy = http::proxy_for(destination);
    let options = wire::Options {
        proxy: proxy.as_deref(),
        connect_timeout: PAGE_REQUEST_TIMEOUT,
        read_timeout: PAGE_REQUEST_TIMEOUT,
    };
    let upload = sockets.track(Leg::Upload)?;
    let response = wire::send_interactive(
        &url,
        &paired_headers(credential, "application/octet-stream"),
        &mut input,
        &options,
        &mut |socket| upload.register(socket),
    )
    .map_err(|_| "The paired Home did not accept the TCP upload stream.")?;
    if response.status == 204 {
        Ok(())
    } else {
        Err("The paired Home could not complete the TCP upload stream.".into())
    }
}

fn paired_headers(credential: &str, content_type: &str) -> [(String, String); 2] {
    [
        ("X-Bridge-Secret".into(), credential.into()),
        ("Content-Type".into(), content_type.into()),
    ]
}

#[derive(Clone, Copy)]
enum Leg {
    Application,
    Opening,
    Upload,
    Receive,
}

/// Copies of the sockets allow a command lifecycle or a failed direction
/// to interrupt simultaneous reads, writes and Home requests.
struct RelaySockets(Mutex<Option<[Option<TcpStream>; 4]>>);

impl RelaySockets {
    fn new(application: &TcpStream) -> io::Result<Self> {
        let mut sockets = [None, None, None, None];
        sockets[Leg::Application as usize] = Some(application.try_clone()?);
        Ok(Self(Mutex::new(Some(sockets))))
    }

    fn track(&self, leg: Leg) -> Result<TrackedSocket<'_>, String> {
        if self.0.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
            return Err("The paired TCP relay closed.".into());
        }
        Ok(TrackedSocket { relay: self, leg })
    }

    fn close(&self) {
        if let Some(sockets) = self.0.lock().unwrap_or_else(|e| e.into_inner()).take() {
            for socket in sockets.into_iter().flatten() {
                let _ = socket.shutdown(Shutdown::Both);
            }
        }
    }
}

struct TrackedSocket<'a> {
    relay: &'a RelaySockets,
    leg: Leg,
}

impl TrackedSocket<'_> {
    fn register(&self, socket: &TcpStream) {
        let mut sockets = self.relay.0.lock().unwrap_or_else(|e| e.into_inner());
        if let (Some(sockets), Ok(clone)) = (sockets.as_mut(), socket.try_clone()) {
            sockets[self.leg as usize] = Some(clone);
        } else {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }

    fn remove_read_timeout(&self) -> Result<(), String> {
        let sockets = self.relay.0.lock().unwrap_or_else(|e| e.into_inner());
        let socket = sockets
            .as_ref()
            .and_then(|current| current[self.leg as usize].as_ref())
            .ok_or("The paired TCP relay closed.")?;
        socket
            .set_read_timeout(None)
            .map_err(|error| error.to_string())
    }
}

impl Drop for TrackedSocket<'_> {
    fn drop(&mut self) {
        if let Some(sockets) = self
            .relay
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            sockets[self.leg as usize] = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader};
    use std::sync::mpsc;
    use tofu_resource_fabric::NodeId;

    fn tcp_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        let (server, _) = listener.accept().unwrap();
        (client, server)
    }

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

    fn read_chunked_stream(
        reader: &mut BufReader<&mut TcpStream>,
        on_chunk: impl FnMut(&[u8]),
    ) -> Vec<u8> {
        let mut on_chunk = on_chunk;
        let mut collected = Vec::new();
        loop {
            let mut size_line = String::new();
            let n = reader.read_line(&mut size_line).unwrap();
            assert!(n > 0, "unexpected EOF while reading chunk size");
            let size = usize::from_str_radix(size_line.trim(), 16).unwrap();
            if size == 0 {
                let mut trailer = String::new();
                reader.read_line(&mut trailer).unwrap();
                break;
            }
            let mut chunk = vec![0u8; size];
            reader.read_exact(&mut chunk).unwrap();
            let mut crlf = [0u8; 2];
            reader.read_exact(&mut crlf).unwrap();
            assert_eq!(&crlf, b"\r\n");
            on_chunk(&chunk);
            collected.extend_from_slice(&chunk);
        }
        collected
    }

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    #[test]
    fn parse_args_accepts_named_web_and_flags_and_rejects_malformed_inputs() {
        let args = s(&["tofu://service/postgres"]);
        let (target, port, home) = parse_args(&args).unwrap();
        match target {
            Target::Named(id) => assert_eq!(id.as_str(), "postgres"),
            Target::Web(_) => panic!("expected named target"),
        }
        assert_eq!(port, 0);
        assert_eq!(home, None);

        let args = s(&["redis-cache", "--port", "5432", "--home", "office"]);
        let (target, port, home) = parse_args(&args).unwrap();
        match target {
            Target::Named(id) => assert_eq!(id.as_str(), "redis-cache"),
            Target::Web(_) => panic!("expected named target"),
        }
        assert_eq!(port, 5432);
        assert_eq!(home, Some("office"));

        let args = s(&[
            "--home",
            "lab",
            "--port",
            "8080",
            "https://example.com/docs",
        ]);
        let (target, port, home) = parse_args(&args).unwrap();
        match target {
            Target::Web(page) => assert_eq!(page.target(), "https://example.com/docs"),
            Target::Named(_) => panic!("expected web target"),
        }
        assert_eq!(port, 8080);
        assert_eq!(home, Some("lab"));

        for invalid in [
            &[][..],
            &["--port", "80"],
            &["db", "--port", "80", "--port", "81"],
            &["db", "--home", "a", "--home", "b"],
            &["db", "--port", "not-a-port"],
            &["db", "--home"],
            &["db", "--home", "-bad"],
            &["db", "--unknown"],
            &["db", "extra-target"],
            &["http://127.0.0.1:8080/"],
            &["bad/service"],
            &["tofu://service/bad space"],
        ] {
            assert!(
                parse_args(&s(invalid)).is_none(),
                "expected rejection for args {invalid:?}"
            );
        }

        assert_eq!(run(&s(&["-h"])), ExitCode::SUCCESS);
        assert_eq!(run(&s(&["--help"])), ExitCode::SUCCESS);
        assert_eq!(run(&s(&["--bogus"])), ExitCode::from(2));
    }

    #[test]
    fn relay_sockets_tracks_legs_removes_timeout_and_closes_all_registered_sockets() {
        let (mut app_client, app_server) = tcp_pair();
        let (mut leg_client, leg_server) = tcp_pair();
        leg_server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let sockets = RelaySockets::new(&app_server).unwrap();
        {
            let tracked = sockets.track(Leg::Receive).unwrap();
            assert_eq!(
                tracked
                    .remove_read_timeout()
                    .expect_err("unregistered leg cannot clear timeout"),
                "The paired TCP relay closed."
            );
            tracked.register(&leg_server);
            tracked.remove_read_timeout().unwrap();
            assert_eq!(leg_server.read_timeout().unwrap(), None);
        }
        // Dropping TrackedSocket clears the leg slot without closing the relay.
        let tracked = sockets.track(Leg::Receive).unwrap();
        assert_eq!(
            tracked
                .remove_read_timeout()
                .expect_err("dropped leg slot must be empty"),
            "The paired TCP relay closed."
        );
        tracked.register(&leg_server);

        sockets.close();
        assert_eq!(
            sockets
                .track(Leg::Opening)
                .err()
                .expect("closed relay must refuse new legs"),
            "The paired TCP relay closed."
        );

        let mut buf = [0u8; 8];
        app_client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        leg_client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(app_client.read(&mut buf).unwrap(), 0);
        assert_eq!(leg_client.read(&mut buf).unwrap(), 0);

        // Registering onto an already-closed relay shuts down the incoming socket immediately.
        let (mut late_client, late_server) = tcp_pair();
        tracked.register(&late_server);
        late_client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(late_client.read(&mut buf).unwrap(), 0);
    }

    #[test]
    fn open_home_tunnel_classifies_http_statuses_and_validates_stream_ids() {
        let dl_id = "0123456789abcdef0123456789abcdef";
        let ul_id = "fedcba9876543210fedcba9876543210";
        let responses = vec![
            (
                "200 OK",
                json!({"download": dl_id, "upload": ul_id}).to_string(),
            ),
            (
                "200 OK",
                json!({"download": dl_id, "upload": dl_id}).to_string(),
            ),
            (
                "200 OK",
                json!({"download": "short", "upload": ul_id}).to_string(),
            ),
            ("401 Unauthorized", "{}".to_string()),
            ("403 Forbidden", "{}".to_string()),
            ("404 Not Found", "{}".to_string()),
            ("500 Internal Server Error", "{}".to_string()),
        ];
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let expected_count = responses.len();
        let (req_tx, req_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&mut stream);
                let (line, headers) = read_http_head(&mut reader);
                let len: usize = headers
                    .get("content-length")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                let mut raw_body = vec![0u8; len];
                reader.read_exact(&mut raw_body).unwrap();
                req_tx.send((line, headers, raw_body)).unwrap();
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).unwrap();
                stream.flush().unwrap();
            }
        });

        let home = peer_page::PairedHome {
            base: format!("http://127.0.0.1:{port}"),
            secret: "tunnel-secret".into(),
            node_id: NodeId::parse("node-alpha").unwrap(),
        };
        let request = OpenRequest {
            node_id: NodeId::parse("node-alpha").unwrap(),
            service_id: ServiceId::parse("db").unwrap(),
        };
        let (_c, s_sock) = tcp_pair();
        let sockets = RelaySockets::new(&s_sock).unwrap();

        let ok = open_home_tunnel(&home, &request, &sockets).expect("valid 200 tunnel");
        assert_eq!(ok.download, dl_id);
        assert_eq!(ok.upload, ul_id);

        assert_eq!(
            open_home_tunnel(&home, &request, &sockets)
                .expect_err("identical stream ids must be rejected"),
            "The paired Home returned invalid stream IDs."
        );
        assert_eq!(
            open_home_tunnel(&home, &request, &sockets)
                .expect_err("non-32-hex stream ids must be rejected"),
            "The paired Home returned invalid stream IDs."
        );
        assert_eq!(
            open_home_tunnel(&home, &request, &sockets).expect_err("401 must fail"),
            "This node has no active pairing with the selected Home."
        );
        assert_eq!(
            open_home_tunnel(&home, &request, &sockets).expect_err("403 must fail"),
            "This node has no active pairing with the selected Home."
        );
        assert_eq!(
            open_home_tunnel(&home, &request, &sockets).expect_err("404 must fail"),
            "No authorized online node could open this TCP service."
        );
        assert_eq!(
            open_home_tunnel(&home, &request, &sockets).expect_err("500 must fail"),
            "The paired Home could not open the TCP service."
        );

        for _ in 0..expected_count {
            let (line, headers, raw_body) = req_rx.recv().unwrap();
            assert_eq!(line, format!("POST {OPEN_PATH} HTTP/1.1"));
            assert_eq!(
                headers.get("x-bridge-secret").map(String::as_str),
                Some("tunnel-secret")
            );
            assert_eq!(
                headers.get("content-type").map(String::as_str),
                Some("application/json")
            );
            let decoded: OpenRequest = serde_json::from_slice(&raw_body).unwrap();
            assert_eq!(decoded.node_id.as_str(), "node-alpha");
            assert_eq!(decoded.service_id.as_str(), "db");
        }
        server.join().unwrap();

        let invalid_home = peer_page::PairedHome {
            base: "not-a-valid-url".into(),
            secret: "s".into(),
            node_id: NodeId::parse("node-alpha").unwrap(),
        };
        assert_eq!(
            open_home_tunnel(&invalid_home, &request, &sockets)
                .expect_err("invalid base URL must fail"),
            "The paired Home address is invalid."
        );

        // Bind-and-drop ephemeral port for guaranteed connection refusal.
        let closed_port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let closed_home = peer_page::PairedHome {
            base: format!("http://127.0.0.1:{closed_port}"),
            secret: "s".into(),
            node_id: NodeId::parse("node-alpha").unwrap(),
        };
        assert_eq!(
            open_home_tunnel(&closed_home, &request, &sockets)
                .expect_err("closed Home port must fail"),
            "The paired Home is unreachable."
        );
    }

    #[test]
    fn relay_transfers_full_duplex_bytes_and_propagates_half_close_eof() {
        let dl_id = "11111111111111111111111111111111";
        let ul_id = "22222222222222222222222222222222";
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (first_upload_tx, first_upload_rx) = mpsc::channel();
        let (full_upload_tx, full_upload_rx) = mpsc::channel();

        let server = std::thread::spawn(move || {
            let mut workers = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let first_tx = first_upload_tx.clone();
                let full_tx = full_upload_tx.clone();
                workers.push(std::thread::spawn(move || {
                    let mut reader = BufReader::new(&mut stream);
                    let (line, headers) = read_http_head(&mut reader);
                    assert_eq!(
                        headers.get("x-bridge-secret").map(String::as_str),
                        Some("duplex-secret")
                    );
                    if line == format!("GET {STREAM_PREFIX}{dl_id} HTTP/1.1") {
                        let reply = concat!(
                            "HTTP/1.1 200 OK\r\n",
                            "Transfer-Encoding: chunked\r\n",
                            "Connection: close\r\n\r\n",
                            "d\r\nserver-reply\n\r\n",
                            "0\r\n\r\n"
                        );
                        stream.write_all(reply.as_bytes()).unwrap();
                        stream.flush().unwrap();
                    } else if line == format!("PUT {STREAM_PREFIX}{ul_id} HTTP/1.1") {
                        assert_eq!(
                            headers.get("transfer-encoding").map(String::as_str),
                            Some("chunked")
                        );
                        let mut notified = false;
                        let body = read_chunked_stream(&mut reader, |chunk| {
                            if !notified && !chunk.is_empty() {
                                notified = true;
                                first_tx.send(chunk.to_vec()).unwrap();
                            }
                        });
                        full_tx.send(body).unwrap();
                        stream
                            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                            .unwrap();
                        stream.flush().unwrap();
                    } else {
                        panic!("unexpected fake Home request line: {line}");
                    }
                }));
            }
            for worker in workers {
                worker.join().unwrap();
            }
        });

        let (mut app_client, app_server) = tcp_pair();
        let sockets = RelaySockets::new(&app_server).unwrap();
        let base = format!("http://127.0.0.1:{port}");
        let streams = TunnelStreams {
            download: dl_id.into(),
            upload: ul_id.into(),
        };
        let relay_handle = std::thread::spawn(move || {
            relay(&base, "duplex-secret", streams, app_server, &sockets)
        });

        // Interactive upload flushes immediately before client write half-close.
        app_client.write_all(b"client-hello\n").unwrap();
        app_client.flush().unwrap();
        let first_chunk = first_upload_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("interactive upload chunk received before EOF");
        assert_eq!(first_chunk, b"client-hello\n");

        // Download finishes and propagates half-close EOF to the application reader.
        let mut downloaded = Vec::new();
        app_client.read_to_end(&mut downloaded).unwrap();
        assert_eq!(downloaded, b"server-reply\n");

        // Application write half remains open after download EOF and completes cleanly.
        app_client.write_all(b"after-download-eof").unwrap();
        app_client.shutdown(Shutdown::Write).unwrap();

        let uploaded = full_upload_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("full uploaded stream received");
        assert_eq!(uploaded, b"client-hello\nafter-download-eof");
        relay_handle
            .join()
            .expect("relay thread joined")
            .expect("full-duplex relay succeeded");
        server.join().unwrap();
    }

    #[test]
    fn relay_isolates_concurrent_multi_streams() {
        let pairs: Vec<(String, String, Vec<u8>, Vec<u8>)> = (0..3u8)
            .map(|i| {
                (
                    format!("{i:032x}"),
                    format!("{:032x}", i + 0x10),
                    format!("upload-stream-{i}").into_bytes(),
                    format!("download-stream-{i}").into_bytes(),
                )
            })
            .collect();
        let dl_map: Arc<HashMap<String, Vec<u8>>> = Arc::new(
            pairs
                .iter()
                .map(|(dl, _, _, resp)| (format!("GET {STREAM_PREFIX}{dl} HTTP/1.1"), resp.clone()))
                .collect(),
        );
        let ul_map: Arc<HashMap<String, Vec<u8>>> = Arc::new(
            pairs
                .iter()
                .map(|(_, ul, req, _)| (format!("PUT {STREAM_PREFIX}{ul} HTTP/1.1"), req.clone()))
                .collect(),
        );

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let dl_server = dl_map.clone();
        let ul_server = ul_map.clone();
        let server = std::thread::spawn(move || {
            let mut handlers = Vec::new();
            for _ in 0..6 {
                let (mut stream, _) = listener.accept().unwrap();
                let dl = dl_server.clone();
                let ul = ul_server.clone();
                handlers.push(std::thread::spawn(move || {
                    let mut reader = BufReader::new(&mut stream);
                    let (line, _) = read_http_head(&mut reader);
                    if let Some(payload) = dl.get(&line) {
                        let reply = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        );
                        stream.write_all(reply.as_bytes()).unwrap();
                        stream.write_all(payload).unwrap();
                        stream.flush().unwrap();
                    } else if let Some(expected) = ul.get(&line) {
                        let got = read_chunked_stream(&mut reader, |_| {});
                        assert_eq!(&got, expected, "cross-talk on {line}");
                        stream
                            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                            .unwrap();
                        stream.flush().unwrap();
                    } else {
                        panic!("unexpected request {line}");
                    }
                }));
            }
            for h in handlers {
                h.join().unwrap();
            }
        });

        let base = format!("http://127.0.0.1:{port}");
        let mut clients = Vec::new();
        for (dl, ul, req, expected_resp) in pairs {
            let base = base.clone();
            clients.push(std::thread::spawn(move || {
                let (mut app_client, app_server) = tcp_pair();
                let sockets = RelaySockets::new(&app_server).unwrap();
                let streams = TunnelStreams {
                    download: dl,
                    upload: ul,
                };
                let relay_t = std::thread::spawn(move || {
                    relay(&base, "multi-secret", streams, app_server, &sockets)
                });
                app_client.write_all(&req).unwrap();
                app_client.shutdown(Shutdown::Write).unwrap();
                let mut got = Vec::new();
                app_client.read_to_end(&mut got).unwrap();
                assert_eq!(got, expected_resp);
                relay_t.join().unwrap().unwrap();
            }));
        }
        for c in clients {
            c.join().unwrap();
        }
        server.join().unwrap();
    }

    #[test]
    fn relay_revocation_via_sockets_close_unblocks_idle_streams() {
        let dl_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let ul_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));

        let server = std::thread::spawn(move || {
            let mut handlers = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let rx = release_rx.clone();
                handlers.push(std::thread::spawn(move || {
                    let mut reader = BufReader::new(&mut stream);
                    let (line, _) = read_http_head(&mut reader);
                    if line == format!("GET {STREAM_PREFIX}{dl_id} HTTP/1.1") {
                        stream
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nopen\r\n",
                            )
                            .unwrap();
                        stream.flush().unwrap();
                        rx.lock()
                            .unwrap()
                            .recv()
                            .expect("test signals idle download shutdown");
                    } else if line == format!("PUT {STREAM_PREFIX}{ul_id} HTTP/1.1") {
                        let mut sink = [0u8; 64];
                        // Drain until client closes/resets the upload leg.
                        while matches!(reader.read(&mut sink), Ok(n) if n > 0) {}
                    } else {
                        panic!("unexpected request {line}");
                    }
                }));
            }
            for h in handlers {
                h.join().unwrap();
            }
        });

        let (mut app_client, app_server) = tcp_pair();
        let sockets = Arc::new(RelaySockets::new(&app_server).unwrap());
        let relay_sockets = sockets.clone();
        let base = format!("http://127.0.0.1:{port}");
        let streams = TunnelStreams {
            download: dl_id.into(),
            upload: ul_id.into(),
        };
        let relay_t = std::thread::spawn(move || {
            relay(&base, "revoke-sec", streams, app_server, &relay_sockets)
        });

        // Wait deterministically for the idle download leg to be established.
        let mut first = [0u8; 4];
        app_client.read_exact(&mut first).unwrap();
        assert_eq!(&first, b"open");

        let started = std::time::Instant::now();
        sockets.close();
        let relay_err = relay_t
            .join()
            .expect("relay thread joined")
            .expect_err("closing RelaySockets must abort idle relay");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "revocation took {:?}",
            started.elapsed()
        );
        assert!(
            relay_err.contains("paired Home")
                || relay_err.contains("paired TCP")
                || relay_err.contains("IncompleteRead")
                || relay_err.contains("reset")
                || relay_err.contains("Broken pipe"),
            "unexpected revocation error: {relay_err}"
        );
        let mut tail = [0u8; 16];
        app_client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let end = app_client.read(&mut tail);
        assert!(
            matches!(end, Ok(0) | Err(_)),
            "revoked client socket must hit EOF or error, got {end:?}"
        );
        release_tx.send(()).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn open_provider_refuses_malformed_and_unregistered_targets() {
        let valid_streams = json!({
            "download": "0123456789abcdef0123456789abcdef",
            "upload": "fedcba9876543210fedcba9876543210"
        });
        for params in [
            json!({}),
            json!({"target": "not-a-tcp-target", "streams": valid_streams}),
            json!({"target": "tcp-service:bad/id:tcp://127.0.0.1:5432", "streams": valid_streams}),
            json!({
                "target": "tcp-service:unregistered-svc-9f8e7d:tcp://127.0.0.1:5432",
                "streams": valid_streams
            }),
        ] {
            assert_eq!(
                open_provider("http://127.0.0.1:1", "sec", &params)
                    .expect_err("malformed or unregistered target must be refused"),
                "The node does not offer this TCP endpoint."
            );
        }
    }
}
