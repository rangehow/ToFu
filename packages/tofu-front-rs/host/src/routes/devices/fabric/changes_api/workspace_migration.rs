//! Resume the owner-approved workspace move under its binding lease.
//! Storage owns the revision and receipt. The data plane retains the source.

mod transport;
use super::super::workspace_lease;
use transport::MoveIo;

use super::{
    build_inventory, integrity_err, load_config, read_change, response, write_change,
    write_config_command, NativeRoutes, ReviewRequest, RouteStorageError,
};
use crate::routes::{now_millis, v4_bad_request, v4_problem_with_code, v4_storage_problem};
use crate::{auth::AuthContext, BoxBody};
use http::{Response, StatusCode};
use rustix::fs::FlockOperation;
use serde_json::{Map, Value};
use std::{io, os::fd::OwnedFd, path::Path, sync::Arc};
use tofu_resource_fabric::{
    changes::{ChangeIntent, ChangeRecord, Settlement, WorkspaceMigration},
    migration::{TreeVersion, WorkspaceMove},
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
    principal: &AuthContext,
    record: ChangeRecord,
) -> Response<BoxBody> {
    let ReviewRequest {
        method,
        path,
        request_id,
    } = *request;
    let tenant = crate::routes::tenant_id_str(Some(principal));
    match settle(routes, &principal.key_id, &tenant, record).await {
        Ok(record) => response(method, path, request_id, &record, true, StatusCode::OK),
        Err(Failure::Refused(reason)) => v4_bad_request(method, &reason, path, request_id),
        Err(Failure::Storage(error)) => v4_storage_problem(method, &error, path, request_id, false),
        Err(Failure::LeaseHeld) => v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "resource_migration_in_progress",
            "This workspace binding has a migration or file modification in progress.",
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
        Settlement::WorkspaceMigration { migration } => match migration.as_ref() {
            WorkspaceMigration::Copying { placement, .. }
            | WorkspaceMigration::Cutover { placement, .. } => Some(placement),
            _ => None,
        },
        _ => None,
    }
}

fn lease(directory: &Path, owner: u64, placement: &WorkspaceMove) -> Result<OwnedFd, Failure> {
    match workspace_lease::acquire(
        directory,
        owner,
        &placement.workspace,
        &placement.before.alias,
        FlockOperation::NonBlockingLockExclusive,
    ) {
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
        } => {
            let placement = WorkspaceMove::plan(
                inventory,
                workspace_id,
                alias.as_deref(),
                target_resource_id,
                true,
                now(),
            )
            .map_err(Failure::Refused)?;
            if record
                .workspace_move_review
                .as_ref()
                .is_some_and(|review| !review.matches(&placement))
            {
                return Err(Failure::Refused("The registered source or destination changed. Open a new workspace move review.".into()));
            }
            Ok((placement, None))
        }
        ChangeIntent::RollbackWorkspace { change_id } => {
            let Some((original, _)) = read_change(routes, record.owner, change_id).await? else {
                return Err(Failure::Refused(
                    "Choose an applied workspace move to roll back.".into(),
                ));
            };
            let (placement, version) = match (original.intent, original.settlement) {
                (
                    ChangeIntent::MoveWorkspace { .. },
                    Settlement::WorkspaceMigration { migration },
                ) => match *migration {
                    WorkspaceMigration::Applied {
                        placement, version, ..
                    } => (placement.reverse(), version),
                    _ => {
                        return Err(Failure::Refused(
                            "Choose an applied workspace move to roll back.".into(),
                        ))
                    }
                },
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

// A reviewed offer authorizes a provisional root for this move. It enters the
// live configuration with the binding, in the existing cutover CAS.
async fn config_for_move(
    routes: &NativeRoutes,
    record: &ChangeRecord,
    config: Map<String, Value>,
) -> Result<Map<String, Value>, Failure> {
    let Some(review) = &record.workspace_move_review else {
        return Ok(config);
    };
    verify_destination(routes, record).await?;
    review.stage_destination(config).map_err(Failure::Refused)
}

async fn verify_destination(routes: &NativeRoutes, record: &ChangeRecord) -> Result<(), Failure> {
    let move_review = record.workspace_move_review.as_ref();
    let execution = record.workspace_execution_review.as_ref();
    if move_review.is_some_and(|review| review.selection.workspace_exec) != execution.is_some() {
        return Err(Failure::Refused(
            "The destination execution review is missing or inconsistent.".into(),
        ));
    }
    let owner = record.owner as i64;
    if let Some(execution) = execution {
        if !cfg!(target_os = "linux") {
            return Err(Failure::Refused(
                "Workspace execution requires a Linux Home.".into(),
            ));
        }
        if let Some(share) = execution.native_share() {
            super::super::verify_native_workspace(routes, owner, &share, &execution.path, true)
                .await?
                .map_err(Failure::Refused)?;
            #[cfg(target_os = "linux")]
            routes
                .workspace_execution_link(owner, share.node_id.as_str())
                .await
                .map_err(|error| {
                    if error.kind() == io::ErrorKind::PermissionDenied {
                        Failure::Refused(error.to_string())
                    } else {
                        Failure::CopyUnavailable(error.to_string())
                    }
                })?;
        }
    } else if let Some((share, path)) = move_review.and_then(|review| review.destination_offer()) {
        super::super::verify_native_workspace(routes, owner, share, path, true)
            .await?
            .map_err(Failure::Refused)?;
    }
    Ok(())
}

// The filesystem mutex is shared by processes on the same Home. The exact
// candidate is journaled separately, so a restart can replay a cutover receipt
// through the same config CAS command ID.
async fn settle(
    routes: &NativeRoutes,
    approver: &str,
    tenant: &str,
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
        let config = config_for_move(routes, &record, config).await?;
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
    #[cfg(target_os = "linux")]
    super::super::workspace_remote_write::Binding {
        owner,
        workspace: &placement.workspace,
        alias: &placement.before.alias,
    }
    .reconcile(routes)
    .await
    .map_err(|error| Failure::CopyUnavailable(error.to_string()))?;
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
        let config = config_for_move(routes, &record, config).await?;
        let current = inventory(routes, owner, &config).await?;
        placement
            .revalidate(&current, copy, now())
            .map_err(Failure::Refused)?;
        let version = if let Some(version) = rollback_version {
            version
        } else {
            let io = MoveIo::bind(
                routes,
                owner,
                tenant,
                &current,
                &placement,
                Arc::clone(&lease),
            )
            .await?;
            io.source_version(routes).await.map_err(|error| {
                if error.kind() == io::ErrorKind::NotConnected {
                    Failure::CopyUnavailable(error.to_string())
                } else {
                    Failure::Refused(error.to_string())
                }
            })?
        };
        record.settlement = Settlement::WorkspaceMigration {
            migration: Box::new(WorkspaceMigration::Copying {
                approver: approver.to_owned(),
                placement,
                version,
            }),
        };
        row_version = write_change(routes, &record, row_version).await?;
    }

    let mut verified_here = false;
    if let Settlement::WorkspaceMigration { migration } = record.settlement.clone() {
        if let WorkspaceMigration::Copying {
            approver,
            placement,
            version,
        } = *migration
        {
            let (mut config, revision) = load_config(routes, owner).await?;
            let result = if revision == record.base_revision {
                config = config_for_move(routes, &record, config).await?;
                let current = inventory(routes, owner, &config).await?;
                match placement
                    .revalidate(&current, copy, now())
                    .and_then(|()| placement.apply(&mut config))
                    .and_then(|()| {
                        let Some(execution) = &record.workspace_execution_review else {
                            return Ok(());
                        };
                        if !execution.matches_workspace_move(&placement) {
                            return Err(
                                "The destination changed since execution was approved.".into()
                            );
                        }
                        execution.apply_to(&mut config, now())
                    }) {
                    Ok(()) => {
                        let io = MoveIo::bind(
                            routes,
                            owner,
                            tenant,
                            &current,
                            &placement,
                            Arc::clone(&lease),
                        )
                        .await?;
                        if copy {
                            io.copy(routes, &version).await
                        } else {
                            io.verify_copies(routes, &version).await
                        }
                    }
                    Err(reason) => Err(io::Error::new(io::ErrorKind::InvalidData, reason)),
                }
            } else {
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "The resource configuration changed. Review a new move.",
                ))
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
            record.settlement = Settlement::WorkspaceMigration {
                migration: Box::new(migration),
            };
            row_version = write_change(routes, &record, row_version).await?;
        }
    }
    if let Settlement::WorkspaceMigration { migration } = record.settlement.clone() {
        if let WorkspaceMigration::Cutover {
            approver,
            placement,
            version,
            config,
        } = *migration
        {
            if verified_here {
                verify_destination(routes, &record).await?;
            } else {
                let (current, revision) = load_config(routes, owner).await?;
                // A changed revision can include our own committed cutover. The
                // repeat command below can recover its receipt, but its CAS
                // cannot newly apply at that revision.
                if revision == record.base_revision {
                    let current = config_for_move(routes, &record, current).await?;
                    let current = inventory(routes, owner, &current).await?;
                    placement
                        .revalidate(&current, copy, now())
                        .map_err(Failure::Refused)?;
                    let io = MoveIo::bind(
                        routes,
                        owner,
                        tenant,
                        &current,
                        &placement,
                        Arc::clone(&lease),
                    )
                    .await?;
                    let verified = io.verify_copies(routes, &version).await;
                    if let Err(error) = verified {
                        if error.kind() != io::ErrorKind::InvalidData
                            && error.kind() != io::ErrorKind::InvalidInput
                        {
                            return Err(Failure::CopyUnavailable(error.to_string()));
                        }
                        record.settlement = Settlement::WorkspaceMigration {
                            migration: Box::new(WorkspaceMigration::Conflict {
                                approver,
                                placement,
                                version,
                                reason: error.to_string(),
                            }),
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
            record.settlement = Settlement::WorkspaceMigration {
                migration: Box::new(migration),
            };
            write_change(routes, &record, row_version).await?;
        }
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
