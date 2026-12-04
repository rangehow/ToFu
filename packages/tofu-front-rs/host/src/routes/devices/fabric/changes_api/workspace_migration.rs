//! Resume the owner-approved workspace move under its binding lease.
//! Storage owns the revision and receipt. The data plane retains the source.

use super::{
    build_inventory, integrity_err, load_config, read_change, response, write_change,
    write_config_command, NativeRoutes, ReviewRequest, RouteStorageError,
};
use crate::routes::{now_millis, v4_bad_request, v4_problem_with_code, v4_storage_problem};
use crate::BoxBody;
use http::{Response, StatusCode};
use rustix::fs::{flock, open, openat, FlockOperation, Mode, OFlags};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::{io, os::fd::OwnedFd, path::Path, sync::Arc};
use tofu_resource_fabric::{
    access::SshAccess,
    changes::{ChangeIntent, ChangeRecord, Settlement, WorkspaceMigration},
    migration::{endpoint_version, transfer_verified, TreeVersion, WorkspaceMove},
    Inventory,
};

enum Failure {
    Refused(String),
    Storage(RouteStorageError),
    LeaseHeld,
    CopyUnavailable(String),
}

impl From<RouteStorageError> for Failure {
    fn from(error: RouteStorageError) -> Self {
        Self::Storage(error)
    }
}

pub(super) async fn confirm(
    routes: &NativeRoutes,
    request: &ReviewRequest<'_>,
    approver: &str,
    record: ChangeRecord,
) -> Response<BoxBody> {
    let ReviewRequest {
        method,
        path,
        request_id,
    } = *request;
    match settle(routes, approver, record).await {
        Ok(record) => response(method, path, request_id, &record, true, StatusCode::OK),
        Err(Failure::Refused(reason)) => v4_bad_request(method, &reason, path, request_id),
        Err(Failure::Storage(error)) => v4_storage_problem(method, &error, path, request_id, false),
        Err(Failure::LeaseHeld) => v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "resource_migration_in_progress",
            "This workspace binding has a migration in progress.",
            path,
            request_id,
        ),
        Err(Failure::CopyUnavailable(reason)) => v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "resource_migration_io",
            &reason,
            path,
            request_id,
        ),
    }
}

async fn inventory(
    routes: &NativeRoutes,
    owner: i64,
    config: &Map<String, Value>,
) -> Result<Inventory, Failure> {
    build_inventory(routes, owner, config)
        .await?
        .map_err(Failure::Refused)
}

fn now() -> f64 {
    now_millis() as f64 / 1000.0
}

fn active(settlement: &Settlement) -> Option<&WorkspaceMove> {
    match settlement {
        Settlement::WorkspaceMigration {
            migration:
                WorkspaceMigration::Copying { placement, .. }
                | WorkspaceMigration::Cutover { placement, .. },
        } => Some(placement),
        _ => None,
    }
}

fn lease(directory: &Path, owner: u64, placement: &WorkspaceMove) -> Result<OwnedFd, Failure> {
    let directory = directory.join("resource-workspace-leases");
    let lease_name = format!(
        "{:x}",
        Sha256::digest(format!(
            "{owner}:{}:{}",
            placement.workspace, placement.before.alias
        ),)
    );
    let acquire = || -> io::Result<_> {
        std::fs::create_dir_all(&directory)?;
        let directory = open(
            &directory,
            OFlags::DIRECTORY | OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let file = openat(
            &directory,
            lease_name,
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?;
        flock(&file, FlockOperation::NonBlockingLockExclusive)?;
        Ok(file)
    };
    match acquire() {
        Ok(lease) => Ok(lease),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Err(Failure::LeaseHeld),
        Err(error) => Err(Failure::CopyUnavailable(format!(
            "The workspace lease could not be opened: {error}"
        ))),
    }
}

async fn plan(
    routes: &NativeRoutes,
    record: &ChangeRecord,
    inventory: &Inventory,
) -> Result<(WorkspaceMove, Option<TreeVersion>), Failure> {
    match &record.intent {
        ChangeIntent::MoveWorkspace {
            workspace_id,
            alias,
            target_resource_id,
        } => WorkspaceMove::plan(
            inventory,
            workspace_id,
            alias.as_deref(),
            target_resource_id,
            true,
            now(),
        )
        .map(|placement| (placement, None))
        .map_err(Failure::Refused),
        ChangeIntent::RollbackWorkspace { change_id } => {
            let Some((original, _)) = read_change(routes, record.owner, change_id).await? else {
                return Err(Failure::Refused(
                    "Choose an applied workspace move to roll back.".into(),
                ));
            };
            let (placement, version) = match (original.intent, original.settlement) {
                (
                    ChangeIntent::MoveWorkspace { .. },
                    Settlement::WorkspaceMigration {
                        migration:
                            WorkspaceMigration::Applied {
                                placement, version, ..
                            },
                    },
                ) => (placement.reverse(), version),
                _ => {
                    return Err(Failure::Refused(
                        "Choose an applied workspace move to roll back.".into(),
                    ))
                }
            };
            placement
                .revalidate(inventory, false, now())
                .map_err(Failure::Refused)?;
            Ok((placement, Some(version)))
        }
        _ => Err(Failure::Refused(
            "Invalid workspace migration intent.".into(),
        )),
    }
}

// The filesystem mutex is shared by processes on the same Home. The exact
// candidate is journaled separately, so a restart can replay a cutover receipt
// through the same config CAS command ID.
async fn settle(
    routes: &NativeRoutes,
    approver: &str,
    mut record: ChangeRecord,
) -> Result<ChangeRecord, Failure> {
    let owner = record.owner as i64;
    let copy = matches!(&record.intent, ChangeIntent::MoveWorkspace { .. });
    let (placement, rollback_version) = if let Some(placement) = active(&record.settlement) {
        (placement.clone(), None)
    } else if record.settlement == Settlement::AwaitingConfirmation {
        let (config, revision) = load_config(routes, owner).await?;
        if revision != record.base_revision {
            let (mut current, version) = read_change(routes, record.owner, &record.id)
                .await?
                .ok_or_else(|| integrity_err("Missing workspace review"))?;
            if current.settlement == Settlement::AwaitingConfirmation {
                current.settlement = Settlement::RevisionChanged { revision };
                write_change(routes, &current, version).await?;
            }
            return Ok(current);
        }
        plan(routes, &record, &inventory(routes, owner, &config).await?).await?
    } else {
        return Ok(record);
    };

    let directory = routes.data_dir();
    let leased_placement = placement.clone();
    let bound_owner = record.owner;
    let lease =
        tokio::task::spawn_blocking(move || lease(&directory, bound_owner, &leased_placement))
            .await
            .map_err(|_| integrity_err("The workspace lease worker stopped."))??;
    let lease = Arc::new(lease);
    let (current, mut row_version) = read_change(routes, record.owner, &record.id)
        .await?
        .ok_or_else(|| integrity_err("Missing workspace review"))?;
    record = current;

    if record.settlement == Settlement::AwaitingConfirmation {
        let (config, revision) = load_config(routes, owner).await?;
        if revision != record.base_revision {
            record.settlement = Settlement::RevisionChanged { revision };
            write_change(routes, &record, row_version).await?;
            return Ok(record);
        }
        let current = inventory(routes, owner, &config).await?;
        placement
            .revalidate(&current, copy, now())
            .map_err(Failure::Refused)?;
        let version = if let Some(version) = rollback_version {
            version
        } else {
            let pinned = placement.clone();
            let source = placement
                .source
                .ssh_access(&current)
                .map_err(Failure::Refused)?
                .cloned();
            let data = routes.data_dir();
            let held = Arc::clone(&lease);
            tokio::task::spawn_blocking(move || {
                let _lease = held;
                workspace_paths(&data, &pinned)?;
                endpoint_version(Path::new(&pinned.source.root), source.as_ref())
            })
            .await
            .map_err(|_| integrity_err("The workspace version worker stopped."))?
            .map_err(|error| Failure::Refused(error.to_string()))?
        };
        record.settlement = Settlement::WorkspaceMigration {
            migration: WorkspaceMigration::Copying {
                approver: approver.to_owned(),
                placement,
                version,
            },
        };
        row_version = write_change(routes, &record, row_version).await?;
    }

    let mut verified_here = false;
    if let Settlement::WorkspaceMigration {
        migration:
            WorkspaceMigration::Copying {
                approver,
                placement,
                version,
            },
    } = record.settlement.clone()
    {
        let (mut config, revision) = load_config(routes, owner).await?;
        let preparation = if revision == record.base_revision {
            let inventory = inventory(routes, owner, &config).await?;
            placement
                .revalidate(&inventory, copy, now())
                .and_then(|()| placement.apply(&mut config))
                .and_then(|()| MoveAccess::resolve(&placement, &inventory))
        } else {
            Err("The resource configuration changed. Review a new move.".into())
        };
        let result = match preparation {
            Ok(access) => {
                let pinned = placement.clone();
                let expected = version.clone();
                let data = routes.data_dir();
                let held = Arc::clone(&lease);
                tokio::task::spawn_blocking(move || {
                    let _lease = held;
                    workspace_paths(&data, &pinned)?;
                    if copy {
                        transfer_verified(
                            Path::new(&pinned.source.root),
                            access.source.as_ref(),
                            Path::new(&pinned.target.root),
                            access.target.as_ref(),
                            &expected,
                        )?;
                        Ok(())
                    } else {
                        copies_match(&pinned, &access, &expected)
                    }
                })
                .await
                .map_err(|_| integrity_err("The workspace transfer worker stopped."))?
            }
            Err(reason) => Err(io::Error::new(io::ErrorKind::InvalidData, reason)),
        };
        let migration = match result {
            Ok(()) => {
                verified_here = true;
                WorkspaceMigration::Cutover {
                    approver,
                    placement,
                    version,
                    config,
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::AlreadyExists
                        | io::ErrorKind::InvalidData
                        | io::ErrorKind::InvalidInput
                ) =>
            {
                WorkspaceMigration::Conflict {
                    approver,
                    placement,
                    version,
                    reason: error.to_string(),
                }
            }
            Err(error) => return Err(Failure::CopyUnavailable(error.to_string())),
        };
        record.settlement = Settlement::WorkspaceMigration { migration };
        row_version = write_change(routes, &record, row_version).await?;
    }
    if let Settlement::WorkspaceMigration {
        migration:
            WorkspaceMigration::Cutover {
                approver,
                placement,
                version,
                config,
            },
    } = record.settlement.clone()
    {
        if !verified_here {
            let (current, revision) = load_config(routes, owner).await?;
            // A changed revision can include our own committed cutover. The
            // repeat command below can recover its receipt, but its CAS
            // cannot newly apply at that revision.
            if revision == record.base_revision {
                let current = inventory(routes, owner, &current).await?;
                placement
                    .revalidate(&current, copy, now())
                    .map_err(Failure::Refused)?;
                let access = MoveAccess::resolve(&placement, &current).map_err(Failure::Refused)?;
                let pinned = placement.clone();
                let expected = version.clone();
                let data = routes.data_dir();
                let held = Arc::clone(&lease);
                let verified = tokio::task::spawn_blocking(move || {
                    let _lease = held;
                    workspace_paths(&data, &pinned)?;
                    copies_match(&pinned, &access, &expected)
                })
                .await
                .map_err(|_| integrity_err("The workspace verification worker stopped."))?;
                if let Err(error) = verified {
                    if error.kind() != io::ErrorKind::InvalidData
                        && error.kind() != io::ErrorKind::InvalidInput
                    {
                        return Err(Failure::CopyUnavailable(error.to_string()));
                    }
                    record.settlement = Settlement::WorkspaceMigration {
                        migration: WorkspaceMigration::Conflict {
                            approver,
                            placement,
                            version,
                            reason: error.to_string(),
                        },
                    };
                    write_change(routes, &record, row_version).await?;
                    return Ok(record);
                }
            }
        }
        let command = format!("resource-change-apply:{}:{}", record.owner, record.id);
        let migration = match write_config_command(
            routes,
            owner,
            &config,
            record.base_revision,
            command,
        )
        .await
        {
            Ok(revision) => WorkspaceMigration::Applied {
                approver,
                placement,
                version,
                revision,
            },
            Err(error) if error.code == "database_conflict" => WorkspaceMigration::Conflict {
                approver,
                placement,
                version,
                reason:
                    "The configuration changed before cutover. The workspace copies are preserved."
                        .into(),
            },
            Err(error) => return Err(error.into()),
        };
        record.settlement = Settlement::WorkspaceMigration { migration };
        write_change(routes, &record, row_version).await?;
    }
    Ok(record)
}

fn workspace_paths(data: &Path, placement: &WorkspaceMove) -> io::Result<()> {
    let data = data.canonicalize()?;
    for endpoint in [&placement.source, &placement.target] {
        if !endpoint.is_home_path() {
            continue;
        }
        let path = Path::new(&endpoint.root);
        let resolved = match path.canonicalize() {
            Ok(path) => path,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let name = path.file_name().ok_or(error)?;
                path.parent()
                    .expect("registered absolute root")
                    .canonicalize()?
                    .join(name)
            }
            Err(error) => return Err(error),
        };
        if resolved.starts_with(&data) || data.starts_with(&resolved) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "The registered workspace overlaps Home server storage.",
            ));
        }
    }
    Ok(())
}

struct MoveAccess {
    source: Option<SshAccess>,
    target: Option<SshAccess>,
}

impl MoveAccess {
    fn resolve(placement: &WorkspaceMove, inventory: &Inventory) -> Result<Self, String> {
        Ok(Self {
            source: placement.source.ssh_access(inventory)?.cloned(),
            target: placement.target.ssh_access(inventory)?.cloned(),
        })
    }
}

fn copies_match(
    placement: &WorkspaceMove,
    access: &MoveAccess,
    version: &TreeVersion,
) -> io::Result<()> {
    if endpoint_version(Path::new(&placement.source.root), access.source.as_ref())? != *version
        || endpoint_version(Path::new(&placement.target.root), access.target.as_ref())? != *version
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "A workspace copy changed since verification. Both copies remain available.",
        ));
    }
    Ok(())
}
