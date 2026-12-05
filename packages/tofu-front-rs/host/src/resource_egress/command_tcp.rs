//! Per-command loopback listeners owned by the authenticated Home control
//! connection. Closing that connection closes the listeners and their tunnels.

use crate::routes::NativeRoutes;
use std::{io, net::Ipv4Addr, sync::Arc};
use tofu_resource_fabric::ServiceId;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, UnixStream},
    task::JoinSet,
};

pub(super) async fn serve(
    mut control: UnixStream,
    owner: i64,
    routes: Arc<NativeRoutes>,
    ids: Vec<ServiceId>,
) {
    let setup = async {
        routes.authorize_home_command_services(owner, &ids).await?;
        let mut offers = Vec::new();
        let mut reply = vec![0];
        for id in ids {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            reply.extend_from_slice(&listener.local_addr()?.port().to_be_bytes());
            offers.push((id, listener));
        }
        Ok::<_, io::Error>((offers, reply))
    };
    let result = tokio::select! {
        result = setup => result,
        _ = control.read_u8() => return,
    };
    let (offers, reply) = match result {
        Ok(prepared) => prepared,
        Err(error) => {
            let _ = control.write_u8(1).await;
            let _ = control.write_all(error.to_string().as_bytes()).await;
            return;
        }
    };
    if control.write_all(&reply).await.is_err() {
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
