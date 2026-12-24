//! Bind command-declared network resources through the authenticated Home.

use super::web::HomeResourceEndpoint;
use crate::engine::cancel::CancelToken;
use serde_json::Value;
use std::{collections::BTreeMap, io, time::Duration};
use tofu_resource_fabric::command_services::CommandServices;

#[derive(Default)]
pub(in crate::engine) struct CommandServiceLease {
    #[cfg(target_os = "linux")]
    _control: Option<std::os::unix::net::UnixStream>,
    #[cfg(target_os = "linux")]
    _web: Vec<tofu_resource_fabric::network::web_forward::WebForward>,
    #[cfg(target_os = "linux")]
    pub(super) workspace: Option<tofu_resource_fabric::network::relay_socket::HomeWorkspaceCommand>,
}

pub(super) fn bind(
    requested: Option<&Value>,
    environment: &mut BTreeMap<String, String>,
    home: Option<&HomeResourceEndpoint>,
    timeout: Duration,
    cancel: &CancelToken,
) -> io::Result<Option<CommandServiceLease>> {
    let assignments = CommandServices::from_tool(requested)?;
    if assignments.is_empty() {
        return Ok(None);
    }
    let home = home.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            if assignments.web().next().is_some() {
                "This conversation cannot use Home web services."
            } else {
                "This conversation cannot use Home TCP services."
            },
        )
    })?;
    bind_home(assignments, environment, home, timeout, cancel).map(Some)
}

#[cfg(target_os = "linux")]
fn bind_home(
    mut assignments: CommandServices,
    environment: &mut BTreeMap<String, String>,
    home: &HomeResourceEndpoint,
    timeout: Duration,
    cancel: &CancelToken,
) -> io::Result<CommandServiceLease> {
    use std::net::Shutdown;
    use std::sync::Arc;
    use tofu_resource_fabric::network::{
        relay_socket,
        web_forward::{self, WebTarget},
    };

    assignments.check_environment(environment)?;
    let connect = || {
        relay_socket::connect(&home.data_dir, timeout)
            .map_err(|_| io::Error::other("The Home service connection is unavailable."))
    };
    let mut control = connect()?;
    let ports = {
        let interrupt = control.try_clone()?;
        let _cancel = cancel.on_cancel(move || {
            let _ = interrupt.shutdown(Shutdown::Both);
        });
        relay_socket::request_command_network(&mut control, home.owner, &assignments)?
    };
    assignments.resolve_http(&ports.http)?;
    assignments.add_environment(environment, &ports.tcp)?;
    let control = (!ports.tcp.is_empty()).then_some(control);
    let home = home.clone();
    let web = web_forward::bind_command_web(
        &assignments,
        environment,
        Arc::new(move |target| {
            let stream = relay_socket::connect(&home.data_dir, timeout).map_err(|_| 502_u16)?;
            match target {
                WebTarget::Public(page) => {
                    relay_socket::request_public_stream(stream, home.owner, page)
                }
                WebTarget::Named(id) => relay_socket::request_http_service(stream, home.owner, id),
            }
            .map_err(|_| 502_u16)?
            .map(|(head, body)| (head, Box::new(body) as web_forward::PageBody))
            .ok_or(404)
        }),
    )?;
    Ok(CommandServiceLease {
        _control: control,
        _web: web,
        workspace: None,
    })
}

#[cfg(not(target_os = "linux"))]
fn bind_home(
    _: CommandServices,
    _: &mut BTreeMap<String, String>,
    _: &HomeResourceEndpoint,
    _: Duration,
    _: &CancelToken,
) -> io::Result<CommandServiceLease> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Command network services require a Linux Home.",
    ))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::engine::resident::BackgroundCommandHandle;
    use std::{
        io::Read,
        os::unix::net::UnixStream,
        process::{Command, Stdio},
    };

    #[test]
    fn the_background_tracker_keeps_the_binding_until_the_child_exits() {
        let (control, mut home) = UnixStream::pair().unwrap();
        let mut child = Command::new("/bin/sh")
            .args(["-c", "read -r line || :"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let _handle = BackgroundCommandHandle::spawn_tracker(
            7,
            "task".into(),
            String::new(),
            "background".into(),
            "read".into(),
            child.id(),
            child,
            None,
            None,
            Some(CommandServiceLease {
                _control: Some(control),
                _web: Vec::new(),
                workspace: None,
            }),
            None,
        );
        home.set_nonblocking(true).unwrap();
        assert_eq!(
            home.read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        home.set_nonblocking(false).unwrap();
        home.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        drop(input);
        assert_eq!(home.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn home_command_web_preflights_and_leases_one_origin() {
        use serde_json::json;
        use std::{io::Write, net::TcpStream, os::unix::net::UnixListener, thread};
        use tofu_resource_fabric::network::{
            public_page::PublicPageHead,
            relay_socket::{
                socket_address, CommandNetworkPorts, COMMAND_NETWORK_FRAME, PUBLIC_STREAM_FRAME,
            },
        };
        let directory = super::super::tests::temp_workspace("home-command-web");
        let home = HomeResourceEndpoint {
            data_dir: directory.clone(),
            owner: 7,
        };
        let listener = UnixListener::bind_addr(&socket_address(&home.data_dir).unwrap()).unwrap();
        let read_frame = move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut prefix = [0; 10];
            stream.read_exact(&mut prefix).unwrap();
            assert_eq!(u64::from_be_bytes(prefix[..8].try_into().unwrap()), 7);
            let mut payload =
                vec![0; usize::from(u16::from_be_bytes(prefix[8..].try_into().unwrap()))];
            stream.read_exact(&mut payload).unwrap();
            (stream, payload)
        };
        let relay = thread::spawn(move || {
            for accept in [false, true] {
                let (mut stream, frame) = read_frame();
                assert_eq!(frame[0], COMMAND_NETWORK_FRAME);
                assert_eq!(
                    serde_json::from_slice::<Value>(&frame[1..]).unwrap(),
                    json!({"ids":["builds"],"pages":["https://docs.example/data", "https://docs.example/index"]})
                );
                if accept {
                    let reply = CommandNetworkPorts {
                        http: [tofu_resource_fabric::ServiceId::parse("builds").unwrap()].into(),
                        tcp: Default::default(),
                    };
                    stream.write_all(&reply.encode().unwrap()).unwrap();
                } else {
                    stream.write_all(b"\x01No approved route.").unwrap();
                }
            }
            for target in ["https://docs.example/data", "tofu://service/builds"] {
                let (mut stream, frame) = read_frame();
                assert_eq!(frame[0], PUBLIC_STREAM_FRAME);
                assert_eq!(&frame[1..], target.as_bytes());
                let mut response = PublicPageHead {
                    status: 200,
                    content_type: "text/plain".into(),
                    location: None,
                    content_length: Some(4),
                }
                .encode()
                .unwrap();
                response.extend_from_slice(b"data");
                stream.write_all(&[1]).unwrap();
                stream
                    .write_all(&(response.len() as u32).to_be_bytes())
                    .unwrap();
                stream.write_all(&response).unwrap();
                stream.write_all(&0u32.to_be_bytes()).unwrap();
            }
        });
        let services = json!({"DOWNLOAD_URL":"https://docs.example/data", "INDEX":"https://docs.example/index", "BUILDS_URL":"tofu://service/builds"});
        let mut env = BTreeMap::new();
        let cancel = CancelToken::new();
        let timeout = Duration::from_secs(5);
        let denied = bind(Some(&services), &mut env, Some(&home), timeout, &cancel);
        assert!(matches!(denied, Err(error) if error.to_string() == "No approved route."));
        assert!(env.is_empty());
        let lease = bind(Some(&services), &mut env, Some(&home), timeout, &cancel).unwrap();
        let endpoint = env["DOWNLOAD_URL"]
            .strip_prefix("http://")
            .unwrap()
            .strip_suffix("/data")
            .unwrap();
        assert_eq!(env["INDEX"], format!("http://{endpoint}/index"));
        let (builds, token) = env["BUILDS_URL"]
            .strip_prefix("http://")
            .unwrap()
            .split_once('/')
            .unwrap();
        assert_eq!(token.len(), 32);
        let build_path = format!("/{token}");
        assert_ne!(endpoint, builds);
        for (authority, path) in [(endpoint, "/data"), (builds, build_path.as_str())] {
            let mut client = TcpStream::connect(authority).unwrap();
            client.set_read_timeout(Some(timeout)).unwrap();
            write!(client, "GET {path} HTTP/1.1\r\nHost: {authority}\r\n\r\n").unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            assert!(response.ends_with("4\r\ndata\r\n0\r\n\r\n"));
        }
        let pending = TcpStream::connect(endpoint).unwrap();
        pending.set_read_timeout(Some(timeout)).unwrap();
        drop(lease);
        assert_eq!(
            TcpStream::connect(endpoint).unwrap_err().kind(),
            io::ErrorKind::ConnectionRefused
        );
        assert_eq!(
            TcpStream::connect(builds).unwrap_err().kind(),
            io::ErrorKind::ConnectionRefused
        );
        match (&pending).read(&mut [0]) {
            Ok(0) => {}
            Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
            other => panic!("The command left a live client socket: {other:?}"),
        }
        relay.join().unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }
}
