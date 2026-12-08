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
