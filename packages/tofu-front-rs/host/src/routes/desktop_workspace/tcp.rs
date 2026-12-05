//! Establish two credential-bound TCP directions on the paired byte plane.
//! Pending stream offers and active tunnel policy share the connection's lifetime.

use super::{
    stream_id, unavailable, DesktopCommands, Link, LocalStream, StreamOffer, WorkspaceBridge,
};
use http::Method;
use serde_json::json;
use std::{io, sync::Arc, time::Duration};
use tofu_resource_fabric::{
    network::{
        tcp_service::{TunnelStreams, OPEN_COMMAND},
        DataClassification, NetworkServiceExport,
    },
    NodeId,
};
use tokio::{
    net::UnixStream,
    sync::{oneshot, watch},
};

pub(super) struct TunnelState {
    provider: Link,
    consumer: Link,
    grant: NetworkServiceExport,
    revision: i64,
    cancel: watch::Sender<bool>,
}

pub(super) struct TunnelHalf {
    cancel: watch::Sender<bool>,
    ready: Option<oneshot::Sender<()>>,
    armed: bool,
}

impl TunnelHalf {
    pub(super) fn attached(&mut self) {
        if let Some(ready) = self.ready.take() {
            let _ = ready.send(());
        }
    }

    pub(super) fn finish(&mut self) {
        self.armed = false;
    }

    pub(super) fn is_cancelled(&self) -> bool {
        *self.cancel.borrow()
    }

    pub(super) async fn cancelled(&self) {
        let _ = self
            .cancel
            .subscribe()
            .wait_for(|cancelled| *cancelled)
            .await;
    }
}

impl Drop for TunnelHalf {
    fn drop(&mut self) {
        if self.armed {
            self.cancel.send_replace(true);
        }
    }
}

struct End {
    socket: UnixStream,
    streams: TunnelStreams,
    ready: [oneshot::Receiver<()>; 2],
}

pub(in crate::routes) struct TcpAdmission {
    bridge: Arc<WorkspaceBridge>,
    id: String,
    provider: End,
    consumer: End,
    cancel: watch::Sender<bool>,
    provider_link: Link,
    expires: Option<tokio::time::Instant>,
}

impl WorkspaceBridge {
    pub(in crate::routes) fn prepare_tcp(
        self: &Arc<Self>,
        provider: Link,
        consumer: Link,
        grant: NetworkServiceExport,
        revision: i64,
    ) -> io::Result<TcpAdmission> {
        let id = stream_id()?;
        let (cancel, _) = watch::channel(false);
        let expires = grant.expires_at.and_then(|timestamp| {
            let now = crate::routes::now_millis() as f64 / 1000.0;
            Duration::try_from_secs_f64((timestamp - now).max(0.0))
                .ok()
                .and_then(|delay| tokio::time::Instant::now().checked_add(delay))
        });
        let (provider_end, provider_offers) = make_end(&provider, "egress", &cancel)?;
        let (consumer_end, consumer_offers) = make_end(&consumer, "read", &cancel)?;
        self.tcp.lock().unwrap().insert(
            id.clone(),
            TunnelState {
                grant,
                revision,
                provider: provider.clone(),
                consumer,
                cancel: cancel.clone(),
            },
        );
        self.streams
            .lock()
            .unwrap()
            .extend(provider_offers.into_iter().chain(consumer_offers));
        Ok(TcpAdmission {
            bridge: self.clone(),
            id,
            provider: provider_end,
            consumer: consumer_end,
            cancel,
            provider_link: provider,
            expires,
        })
    }

    pub(in crate::routes) fn recheck_tcp_exports(
        &self,
        owner: i64,
        exports: &[NetworkServiceExport],
        revision: i64,
        now: f64,
    ) {
        for tunnel in self
            .tcp
            .lock()
            .unwrap()
            .values()
            .filter(|tunnel| tunnel.provider.owner == owner && tunnel.revision < revision)
        {
            let allowed = NodeId::parse(&tunnel.consumer.node).is_ok_and(|consumer| {
                exports.iter().any(|export| {
                    export == &tunnel.grant
                        && export.is_active(now)
                        && export.allows_consumer(&consumer)
                        && export
                            .data_policy
                            .permits(DataClassification::Internal, true)
                })
            });
            if !allowed {
                tunnel.cancel.send_replace(true);
            }
        }
    }

    pub(in crate::routes) fn close_tcp_credential(&self, owner: i64, credential: &str) {
        for tunnel in self
            .tcp
            .lock()
            .unwrap()
            .values()
            .filter(|tunnel| tunnel.provider.owner == owner)
        {
            if tunnel.provider.credential == credential || tunnel.consumer.credential == credential
            {
                tunnel.cancel.send_replace(true);
            }
        }
    }

    pub(in crate::routes) fn recheck_tcp_ceilings(
        &self,
        owner: i64,
        egress_allowed: impl Fn(&str) -> bool,
    ) {
        for tunnel in self
            .tcp
            .lock()
            .unwrap()
            .values()
            .filter(|tunnel| tunnel.provider.owner == owner)
        {
            if !egress_allowed(&tunnel.provider.node) {
                tunnel.cancel.send_replace(true);
            }
        }
    }
}

fn make_end(
    link: &Link,
    tier: &'static str,
    cancel: &watch::Sender<bool>,
) -> io::Result<(End, [(String, StreamOffer); 2])> {
    let (socket, peer) = LocalStream::pair()?;
    socket.set_nonblocking(true)?;
    let socket = UnixStream::from_std(socket)?;
    let streams = TunnelStreams {
        download: stream_id()?,
        upload: stream_id()?,
    };
    let offer = |method, stream| {
        let (ready, attached) = oneshot::channel();
        (
            StreamOffer {
                method,
                stream,
                tier,
                link: link.clone(),
                tunnel: Some(TunnelHalf {
                    cancel: cancel.clone(),
                    ready: Some(ready),
                    armed: true,
                }),
            },
            attached,
        )
    };
    let (download, download_ready) = offer(Method::GET, peer.try_clone()?);
    let (upload, upload_ready) = offer(Method::PUT, peer);
    let offers = [
        (streams.download.clone(), download),
        (streams.upload.clone(), upload),
    ];
    Ok((
        End {
            socket,
            streams,
            ready: [download_ready, upload_ready],
        },
        offers,
    ))
}

impl TcpAdmission {
    pub(in crate::routes) async fn connect(
        self,
        commands: &Arc<DesktopCommands>,
        exact_target: &str,
    ) -> io::Result<TunnelStreams> {
        let mut cancelled = self.cancel.subscribe();
        let open = commands.workspace_command(
            &self.provider_link,
            OPEN_COMMAND,
            self.id.clone(),
            json!({"target": exact_target, "streams": self.provider.streams}),
        );
        let result = tokio::select! {
            biased;
            _ = cancelled.wait_for(|value| *value) => return Err(unavailable()),
            () = expired(self.expires) => return Err(unavailable()),
            result = open => result.ok_or_else(unavailable)?,
        };
        if result["connected"] != true {
            return Err(unavailable());
        }
        let reply = TunnelStreams {
            download: self.consumer.streams.download.clone(),
            upload: self.consumer.streams.upload.clone(),
        };
        tokio::spawn(self.run());
        Ok(reply)
    }

    async fn run(mut self) {
        let mut cancelled = self.cancel.subscribe();
        let attach_timeout = Duration::from_secs_f64(tofu_desktop::config::command_ttl_s());
        let connect = async {
            let [provider_read, provider_write] = &mut self.provider.ready;
            let [consumer_read, consumer_write] = &mut self.consumer.ready;
            tokio::time::timeout(attach_timeout, async {
                tokio::try_join!(provider_read, provider_write, consumer_read, consumer_write)
            })
            .await
            .map_err(io::Error::other)?
            .map_err(io::Error::other)?;
            tokio::io::copy_bidirectional(&mut self.provider.socket, &mut self.consumer.socket)
                .await?;
            Ok::<_, io::Error>(())
        };
        tokio::select! {
            _ = cancelled.wait_for(|value| *value) => {}
            () = expired(self.expires) => { self.cancel.send_replace(true); }
            outcome = connect => {
                if outcome.is_err() {
                    self.cancel.send_replace(true);
                }
            }
        }
    }
}

async fn expired(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

impl Drop for TcpAdmission {
    fn drop(&mut self) {
        self.bridge.tcp.lock().unwrap().remove(&self.id);
        let mut offers = self.bridge.streams.lock().unwrap();
        for end in [&self.provider, &self.consumer] {
            offers.remove(&end.streams.download);
            offers.remove(&end.streams.upload);
        }
    }
}
