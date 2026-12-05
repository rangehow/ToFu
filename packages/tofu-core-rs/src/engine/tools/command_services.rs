//! Resolve command-declared TCP resources through the authenticated Home
//! port. The control socket owns the resulting loopback forwards.

use super::web::HomeResourceEndpoint;
use crate::engine::cancel::CancelToken;
use serde_json::Value;
use std::{collections::BTreeMap, io, time::Duration};
use tofu_resource_fabric::{network::http_service::parse_address, ServiceId};

pub(in crate::engine) struct CommandServiceLease {
    #[cfg(target_os = "linux")]
    _control: std::os::unix::net::UnixStream,
}

pub(super) fn bind(
    requested: Option<&Value>,
    environment: &mut BTreeMap<String, String>,
    home: Option<&HomeResourceEndpoint>,
    timeout: Duration,
    cancel: &CancelToken,
) -> io::Result<Option<CommandServiceLease>> {
    let Some(requested) = requested else {
        return Ok(None);
    };
    let assignments = parse(requested, environment)?;
    if assignments.is_empty() {
        return Ok(None);
    }
    let home = home.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "This conversation cannot use Home TCP services.",
        )
    })?;
    bind_home(assignments, environment, home, timeout, cancel).map(Some)
}

fn parse(
    requested: &Value,
    environment: &BTreeMap<String, String>,
) -> io::Result<BTreeMap<ServiceId, Vec<String>>> {
    let Some(requested) = requested.as_object() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Map command environment names to tofu://service addresses.",
        ));
    };
    let mut assignments = BTreeMap::<_, Vec<_>>::new();
    for (name, address) in requested {
        let mut characters = name.bytes();
        let valid_name = characters
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == b'_')
            && characters.all(|ch| ch.is_ascii_alphanumeric() || ch == b'_');
        if !valid_name || environment.contains_key(name) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput,
                format!("Use a distinct shell environment name for each service binding. Invalid name {name:?}.")));
        }
        let id = address.as_str().and_then(parse_address).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Provide a tofu://service address for {name}."),
            )
        })?;
        assignments.entry(id).or_default().push(name.clone());
    }
    Ok(assignments)
}

#[cfg(target_os = "linux")]
fn bind_home(
    assignments: BTreeMap<ServiceId, Vec<String>>,
    environment: &mut BTreeMap<String, String>,
    home: &HomeResourceEndpoint,
    timeout: Duration,
    cancel: &CancelToken,
) -> io::Result<CommandServiceLease> {
    use std::net::{Ipv4Addr, Shutdown, SocketAddrV4};
    use tofu_resource_fabric::network::relay_socket;

    let mut control = relay_socket::connect(&home.data_dir, timeout)
        .map_err(|_| io::Error::other("The Home service connection is unavailable."))?;
    let interrupt = control.try_clone()?;
    let _cancel = cancel.on_cancel(move || {
        let _ = interrupt.shutdown(Shutdown::Both);
    });
    let ids: Vec<_> = assignments.keys().cloned().collect();
    let ports = relay_socket::request_command_tcp_ports(&mut control, home.owner, &ids)?;
    for (names, port) in assignments.into_values().zip(ports) {
        let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port).to_string();
        for name in names {
            environment.insert(name, address.clone());
        }
    }
    Ok(CommandServiceLease { _control: control })
}

#[cfg(not(target_os = "linux"))]
fn bind_home(
    _: BTreeMap<ServiceId, Vec<String>>,
    _: &mut BTreeMap<String, String>,
    _: &HomeResourceEndpoint,
    _: Duration,
    _: &CancelToken,
) -> io::Result<CommandServiceLease> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Command TCP services require a Linux Home.",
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
            "background".into(),
            "read".into(),
            child.id(),
            child,
            None,
            None,
            Some(CommandServiceLease { _control: control }),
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
}
