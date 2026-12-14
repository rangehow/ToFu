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
#[path = "tcp_forward_tests.rs"]
mod tests;
