//! Per-command loopback listeners owned by the authenticated Home control
//! connection. Closing that connection closes the listeners and their tunnels.

use crate::routes::NativeRoutes;
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::Ipv4Addr,
    sync::Arc,
};
use tofu_resource_fabric::{
    network::{
        public_page::MAX_REPLY_BYTES,
        relay_socket::{CommandNetworkPorts, CommandNetworkRequest, COMMAND_NETWORK_REVIEW_STATUS},
    },
    workspace_execution::CommandServiceReviews,
    ServiceId,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, UnixStream},
    task::JoinSet,
};

pub(super) enum Bindings {
    LegacyTcp(Vec<ServiceId>),
    Network(CommandNetworkRequest),
}

pub(super) async fn serve(
    mut control: UnixStream,
    owner: i64,
    routes: Arc<NativeRoutes>,
    bindings: Bindings,
) {
    let setup = async {
        let (ids, http, legacy) = match bindings {
            Bindings::LegacyTcp(ids) => {
                routes.authorize_home_command_services(owner, &ids).await?;
                (ids, BTreeSet::new(), true)
            }
            Bindings::Network(services) => {
                let http = routes.admit_home_command_network(owner, &services).await?;
                (
                    services
                        .ids
                        .into_iter()
                        .filter(|id| !http.contains(id))
                        .collect(),
                    http,
                    false,
                )
            }
        };
        let mut offers = Vec::new();
        let mut ports = BTreeMap::new();
        for id in ids {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            ports.insert(id.clone(), listener.local_addr()?.port());
            offers.push((id, listener));
        }
        let reply = if legacy {
            let mut response = vec![0];
            for (id, _) in &offers {
                response.extend_from_slice(&ports[id].to_be_bytes());
            }
            response
        } else {
            CommandNetworkPorts { http, tcp: ports }.encode()?
        };
        Ok::<_, io::Error>((offers, reply))
    };
    let result = tokio::select! {
        result = setup => result,
        _ = control.read_u8() => return,
    };
    let (offers, reply) = match result {
        Ok(prepared) => prepared,
        Err(error) => {
            if let Some(reviews) = error
                .get_ref()
                .and_then(|source| source.downcast_ref::<CommandServiceReviews>())
            {
                if let Ok(body) = serde_json::to_vec(reviews) {
                    if body.len() <= MAX_REPLY_BYTES {
                        if control
                            .write_u8(COMMAND_NETWORK_REVIEW_STATUS)
                            .await
                            .is_ok()
                        {
                            let _ = control.write_all(&body).await;
                        }
                        return;
                    }
                }
            }
            let _ = control.write_u8(1).await;
            let _ = control.write_all(error.to_string().as_bytes()).await;
            return;
        }
    };
    if control.write_all(&reply).await.is_err() {
        return;
    }
    if offers.is_empty() {
        return;
    }
    let mut listeners = JoinSet::new();
    for (id, listener) in offers {
        listeners.spawn(accept(Arc::clone(&routes), owner, id, listener));
    }
    tokio::select! {
        _ = control.read_u8() => {},
        _ = listeners.join_next() => {},
    }
}

async fn accept(routes: Arc<NativeRoutes>, owner: i64, id: ServiceId, listener: TcpListener) {
    let id = Arc::new(id);
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accept = listener.accept() => {
                let Ok((socket, _)) = accept else { break };
                let routes = Arc::clone(&routes);
                let id = Arc::clone(&id);
                connections.spawn(async move { routes.relay_home_command_tcp(owner, &id, socket).await });
            }
            _ = connections.join_next(), if !connections.is_empty() => {},
        }
    }
}
