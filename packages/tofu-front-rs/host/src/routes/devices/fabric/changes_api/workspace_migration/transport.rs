//! Choose mounted, pinned SSH, or paired native I/O for the approved endpoints.
use super::{workspace_paths, Failure};
use crate::routes::{
    desktop_workspace::Link, devices::registered_resource_node_link, NativeRoutes,
};
use std::{
    io,
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::PathBuf,
    sync::Arc,
};
use tofu_resource_fabric::{
    access::SshAccess,
    migration::{
        endpoint_version, stream_workspace_from, stream_workspace_to, transfer_verified,
        TreeVersion, WorkspaceEndpoint, WorkspaceMove,
    },
    native_workspace::{NativeWorkspaceCommand, EXPORT, IMPORT, VERSION},
    Inventory, ResourceId,
};

enum Access {
    Direct(Option<SshAccess>),
    Native(Link),
}

struct Endpoint {
    root: String,
    resource: ResourceId,
    access: Access,
}

impl Endpoint {
    async fn bind(
        routes: &NativeRoutes,
        owner: i64,
        tenant: &str,
        inventory: &Inventory,
        endpoint: &WorkspaceEndpoint,
    ) -> Result<Self, Failure> {
        let access = if endpoint.uses_native_bridge() {
            let link = registered_resource_node_link(routes, owner, tenant, endpoint.node.as_str())
                .await?
                .ok_or_else(|| {
                    Failure::Refused(
                        "The approved native workspace connection is unavailable.".into(),
                    )
                })?;
            Access::Native(link)
        } else {
            Access::Direct(
                endpoint
                    .ssh_access(inventory)
                    .map_err(Failure::Refused)?
                    .cloned(),
            )
        };
        Ok(Self {
            root: endpoint.root.clone(),
            resource: endpoint.resource.clone(),
            access,
        })
    }

    fn command(&self, expected: Option<TreeVersion>) -> NativeWorkspaceCommand {
        NativeWorkspaceCommand {
            root_id: self.resource.clone(),
            root_path: self.root.clone(),
            expected,
        }
    }

    async fn version(&self, routes: &NativeRoutes, lease: Arc<OwnedFd>) -> io::Result<TreeVersion> {
        match &self.access {
            Access::Direct(ssh) => {
                let root = PathBuf::from(&self.root);
                let ssh = ssh.clone();
                blocking(lease, move || endpoint_version(&root, ssh.as_ref())).await
            }
            Access::Native(link) => routes
                .workspace_bridge
                .call(routes, link, VERSION, self.command(None), None)
                .await?
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound)),
        }
    }

    async fn send(
        &self,
        routes: &NativeRoutes,
        version: &TreeVersion,
        stream: UnixStream,
        lease: Arc<OwnedFd>,
    ) -> io::Result<()> {
        match &self.access {
            Access::Direct(ssh) => {
                let root = PathBuf::from(&self.root);
                let ssh = ssh.clone();
                let version = version.clone();
                blocking(lease, move || {
                    stream_workspace_from(&root, ssh.as_ref(), &version, stream)
                })
                .await
            }
            Access::Native(link) => {
                let sent = routes
                    .workspace_bridge
                    .call(
                        routes,
                        link,
                        EXPORT,
                        self.command(Some(version.clone())),
                        Some(stream),
                    )
                    .await?;
                verify_receipt(sent, version)
            }
        }
    }

    async fn receive(
        &self,
        routes: &NativeRoutes,
        version: &TreeVersion,
        stream: UnixStream,
        lease: Arc<OwnedFd>,
    ) -> io::Result<()> {
        let received = match &self.access {
            Access::Direct(ssh) => {
                let root = PathBuf::from(&self.root);
                let ssh = ssh.clone();
                let version = version.clone();
                Some(
                    blocking(lease, move || {
                        stream_workspace_to(&root, ssh.as_ref(), &version, stream)
                    })
                    .await?,
                )
            }
            Access::Native(link) => {
                routes
                    .workspace_bridge
                    .call(
                        routes,
                        link,
                        IMPORT,
                        self.command(Some(version.clone())),
                        Some(stream),
                    )
                    .await?
            }
        };
        verify_receipt(received, version)
    }
}

pub(super) struct MoveIo {
    source: Endpoint,
    target: Endpoint,
    lease: Arc<OwnedFd>,
}

impl MoveIo {
    pub(super) async fn bind(
        routes: &NativeRoutes,
        owner: i64,
        tenant: &str,
        inventory: &Inventory,
        placement: &WorkspaceMove,
        lease: Arc<OwnedFd>,
    ) -> Result<Self, Failure> {
        let (source, target) = tokio::try_join!(
            Endpoint::bind(routes, owner, tenant, inventory, &placement.source),
            Endpoint::bind(routes, owner, tenant, inventory, &placement.target),
        )?;
        let directory = routes.data_dir();
        let placement = placement.clone();
        blocking(Arc::clone(&lease), move || {
            workspace_paths(&directory, &placement)
        })
        .await
        .map_err(|error| Failure::Refused(error.to_string()))?;
        Ok(Self {
            source,
            target,
            lease,
        })
    }

    pub(super) async fn source_version(&self, routes: &NativeRoutes) -> io::Result<TreeVersion> {
        self.source.version(routes, Arc::clone(&self.lease)).await
    }

    pub(super) async fn verify_copies(
        &self,
        routes: &NativeRoutes,
        version: &TreeVersion,
    ) -> io::Result<()> {
        let (source, target) = tokio::try_join!(
            self.source_version(routes),
            self.target.version(routes, Arc::clone(&self.lease)),
        )?;
        verify_receipt(Some(source), version)?;
        verify_receipt(Some(target), version)
    }

    pub(super) async fn copy(
        &self,
        routes: &NativeRoutes,
        expected: &TreeVersion,
    ) -> io::Result<()> {
        if let (Access::Direct(source_ssh), Access::Direct(target_ssh)) =
            (&self.source.access, &self.target.access)
        {
            let source = PathBuf::from(&self.source.root);
            let target = PathBuf::from(&self.target.root);
            let source_ssh = source_ssh.clone();
            let target_ssh = target_ssh.clone();
            let expected = expected.clone();
            return blocking(Arc::clone(&self.lease), move || {
                transfer_verified(
                    &source,
                    source_ssh.as_ref(),
                    &target,
                    target_ssh.as_ref(),
                    &expected,
                )?;
                Ok(())
            })
            .await;
        }

        match self.target.version(routes, Arc::clone(&self.lease)).await {
            Ok(target) if &target == expected => {
                return verify_receipt(Some(self.source_version(routes).await?), expected)
            }
            Ok(target) if target.files == 0 && target.directories == 0 && target.symlinks == 0 => {}
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "The target workspace contains different files.",
                ))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let (source, target) = UnixStream::pair()?;
        tokio::try_join!(
            self.source
                .send(routes, expected, source, Arc::clone(&self.lease)),
            self.target
                .receive(routes, expected, target, Arc::clone(&self.lease)),
        )?;
        Ok(())
    }
}

async fn blocking<T: Send + 'static>(
    lease: Arc<OwnedFd>,
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(move || {
        let _lease = lease;
        work()
    })
    .await
    .map_err(|_| io::Error::other("The workspace transfer worker stopped."))?
}

fn verify_receipt(receipt: Option<TreeVersion>, expected: &TreeVersion) -> io::Result<()> {
    if receipt.as_ref() == Some(expected) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "A workspace copy changed since verification. Both copies remain available.",
        ))
    }
}
