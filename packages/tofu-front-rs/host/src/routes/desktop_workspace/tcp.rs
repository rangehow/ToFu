//! Establish two credential-bound TCP directions on the paired byte plane.
//! Pending stream offers and active tunnel policy share the connection's lifetime.

use super::{
    stream_id, unavailable, DesktopCommands, Link, LocalStream, StreamOffer, WorkspaceBridge,
};
use http::Method;
use serde_json::json;
use std::{io, sync::Arc, time::Duration};
use tofu_resource_fabric::network::{
    tcp_service::{TunnelStreams, OPEN_COMMAND},
    NetworkServiceExport,
};
use tokio::{
    net::{TcpStream, UnixStream},
    sync::{oneshot, watch},
};

pub(super) struct TunnelState {
    provider: Link,
    consumer: Option<Link>,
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
    consumer: Option<End>,
    cancel: watch::Sender<bool>,
    provider_link: Link,
    expires: Option<tokio::time::Instant>,
    settled: bool,
}

impl WorkspaceBridge {
    pub(in crate::routes) fn prepare_tcp(
        self: &Arc<Self>,
        provider: Link,
        consumer: Option<Link>,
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
        let consumer_end = consumer
            .as_ref()
            .map(|link| make_end(link, "read", &cancel))
            .transpose()?;
        let (consumer_end, consumer_offers) = match consumer_end {
            Some((end, offers)) => (Some(end), Some(offers)),
            None => (None, None),
        };
        self.tcp.lock().unwrap_or_else(|e| e.into_inner()).insert(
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
            .unwrap_or_else(|e| e.into_inner())
            .extend(
                provider_offers
                    .into_iter()
                    .chain(consumer_offers.into_iter().flatten()),
            );
        Ok(TcpAdmission {
            bridge: self.clone(),
            id,
            provider: provider_end,
            consumer: consumer_end,
            cancel,
            provider_link: provider,
            expires,
            settled: false,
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
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|tunnel| tunnel.provider.owner == owner && tunnel.revision < revision)
        {
            let allowed = exports
                .iter()
                .any(|export| export == &tunnel.grant && export.is_active(now));
            if !allowed {
                tunnel.cancel.send_replace(true);
            }
        }
    }

    pub(in crate::routes) fn close_tcp_credential(&self, owner: i64, credential: &str) {
        for tunnel in self
            .tcp
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|tunnel| tunnel.provider.owner == owner)
        {
            if tunnel.provider.credential == credential
                || tunnel
                    .consumer
                    .as_ref()
                    .is_some_and(|link| link.credential == credential)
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
            .unwrap_or_else(|e| e.into_inner())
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
    pub(in crate::routes) async fn connect_provider(
        &self,
        commands: &Arc<DesktopCommands>,
        exact_target: &str,
    ) -> io::Result<()> {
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
            result = open => result.map_err(|_| unavailable())?,
        };
        if result["connected"] != true {
            return Err(unavailable());
        }
        Ok(())
    }

    pub(in crate::routes) fn serve_paired(self) -> io::Result<TunnelStreams> {
        let consumer = self.consumer.as_ref().ok_or_else(unavailable)?;
        let reply = TunnelStreams {
            download: consumer.streams.download.clone(),
            upload: consumer.streams.upload.clone(),
        };
        crate::spawn_task(self.run(None));
        Ok(reply)
    }

    pub(in crate::routes) async fn serve_home(self, socket: TcpStream) {
        self.run(Some(socket)).await;
    }

    async fn run(mut self, local: Option<TcpStream>) {
        let mut cancelled = self.cancel.subscribe();
        let attach_timeout =
            Duration::from_secs_f64(crate::desktop_domain::config::command_ttl_s());
        let connect = async {
            let [provider_read, provider_write] = &mut self.provider.ready;
            let consumer_ready = async {
                if let Some(consumer) = &mut self.consumer {
                    let [download, upload] = &mut consumer.ready;
                    tokio::try_join!(download, upload)?;
                }
                Ok(())
            };
            tokio::time::timeout(attach_timeout, async {
                tokio::try_join!(provider_read, provider_write, consumer_ready)
            })
            .await
            .map_err(io::Error::other)?
            .map_err(io::Error::other)?;
            match (&mut self.consumer, local) {
                (Some(consumer), None) => {
                    tokio::io::copy_bidirectional(&mut self.provider.socket, &mut consumer.socket)
                        .await?;
                }
                (None, Some(mut socket)) => {
                    tokio::io::copy_bidirectional(&mut self.provider.socket, &mut socket).await?;
                }
                _ => return Err(io::ErrorKind::InvalidInput.into()),
            }
            Ok::<_, io::Error>(())
        };
        self.settled = tokio::select! {
            biased;
            _ = cancelled.wait_for(|value| *value) => false,
            () = expired(self.expires) => false,
            outcome = connect => outcome.is_ok(),
        };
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
        self.bridge
            .tcp
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
        if !self.settled {
            self.cancel.send_replace(true);
        }
        let mut offers = self
            .bridge
            .streams
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for end in std::iter::once(&self.provider).chain(&self.consumer) {
            offers.remove(&end.streams.download);
            offers.remove(&end.streams.upload);
        }
    }
}
