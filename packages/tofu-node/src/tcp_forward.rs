//! Loopback TCP forwarder and provider side of a paired Resource Fabric tunnel.

use crate::{commands::egress::wire, config, http, peer_page};
use serde_json::Value;
use std::{
    io::{self, Write},
    net::{Ipv4Addr, Shutdown, TcpListener, TcpStream},
    process::ExitCode,
    sync::Arc,
    time::Duration,
};
use tofu_resource_fabric::{
    native_workspace::STREAM_PREFIX,
    network::{
        http_service::{address, parse_address, ADDRESS_PREFIX},
        public_page::PAGE_REQUEST_TIMEOUT,
        tcp_service::{OpenRequest, TcpService, TunnelStreams, OPEN_PATH},
    },
    ServiceId,
};

const USAGE: &str =
    "usage: tofu node forward <service address or ID> [--port <port>] [--home <attachment ID or name>]";

pub(crate) fn run(args: &[String]) -> ExitCode {
    if args == ["-h"] || args == ["--help"] {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let Some((service, port, home)) = parse_args(args) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    match listen(service, port, home) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("tofu node forward: {error}");
            ExitCode::FAILURE
        }
    }
}

fn parse_args(args: &[String]) -> Option<(ServiceId, u16, Option<&str>)> {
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
                    parse_address(arg)?
                } else {
                    parse_address(&address(&ServiceId::parse(arg).ok()?))?
                });
            }
            _ => return None,
        }
    }
    Some((service?, port.unwrap_or_default(), home))
}

fn listen(service_id: ServiceId, port: u16, home: Option<&str>) -> Result<(), String> {
    let home = Arc::new(peer_page::paired_home(home)?);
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
        let request = OpenRequest {
            node_id: home.node_id.clone(),
            service_id: service_id.clone(),
        };
        std::thread::Builder::new()
            .name("tofu-tcp-consumer".into())
            .spawn(move || {
                let result = open_home_tunnel(&home, &request)
                    .and_then(|streams| relay(&home.base, &home.secret, streams, socket));
                if let Err(error) = result {
                    eprintln!("tofu node forward: {error}");
                }
            })
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn open_home_tunnel(
    home: &peer_page::PairedHome,
    request: &OpenRequest,
) -> Result<TunnelStreams, String> {
    let ttl = crate::contract::bridge()["x-resource-limits"]["replay_retention_seconds"]
        .as_f64()
        .expect("desktop replay lifetime");
    let url = format!("{}{OPEN_PATH}", home.base);
    let body = serde_json::to_value(request).expect("TCP open request serializes");
    let reply = http::post_json(
        &url,
        &body,
        &[("X-Bridge-Secret", &home.secret)],
        Duration::from_secs_f64(ttl),
    )
    .map_err(|_| "The paired Home is unreachable.")?;
    match reply.status {
        200 => serde_json::from_slice::<TunnelStreams>(&reply.body)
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
    let (base, credential) = (base.to_owned(), credential.to_owned());
    std::thread::Builder::new()
        .name("tofu-tcp-provider".into())
        .spawn(move || {
            if relay(&base, &credential, streams, socket).is_err() {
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
) -> Result<(), String> {
    let mut writer = socket.try_clone().map_err(|error| error.to_string())?;
    let download = format!("{base}{STREAM_PREFIX}{}", streams.download);
    let upload = format!("{base}{STREAM_PREFIX}{}", streams.upload);
    std::thread::scope(|scope| {
        let receive = scope.spawn(|| {
            let result = (|| {
                let response = http::get_workspace_stream(&download, credential)?;
                io::copy(&mut response.into_reader(), &mut writer)
                    .map_err(|error| error.to_string())?;
                writer
                    .shutdown(Shutdown::Write)
                    .map_err(|error| error.to_string())
            })();
            if result.is_err() {
                let _ = writer.shutdown(Shutdown::Both);
            }
            result
        });
        let sent = send_to_home(&upload, credential, &socket);
        if sent.is_err() {
            let _ = socket.shutdown(Shutdown::Both);
        }
        let received = receive
            .join()
            .map_err(|_| "The paired receive stream stopped.")?;
        sent.and(received)
    })
}

fn send_to_home(destination: &str, credential: &str, mut input: &TcpStream) -> Result<(), String> {
    let url = wire::parse_url(destination).map_err(|_| "The paired Home address is invalid.")?;
    let proxy = http::proxy_for(destination);
    let options = wire::Options {
        proxy: proxy.as_deref(),
        connect_timeout: PAGE_REQUEST_TIMEOUT,
        read_timeout: PAGE_REQUEST_TIMEOUT,
    };
    let headers = [
        ("X-Bridge-Secret".into(), credential.into()),
        ("Content-Type".into(), "application/octet-stream".into()),
    ];
    let response = wire::send_interactive(&url, &headers, &mut input, &options)
        .map_err(|_| "The paired Home did not accept the TCP upload stream.")?;
    if response.status == 204 {
        Ok(())
    } else {
        Err("The paired Home could not complete the TCP upload stream.".into())
    }
}
