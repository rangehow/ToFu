//! Binary-facing serve/check entry points.
//!
//! `run_serve` binds the listener, transitions the lifecycle, logs the boot
//! report (including every explicit gap), waits for SIGINT/SIGTERM, and then
//! lets the front host stop accepting. There is no drain deadline: in-flight
//! connections finish or are dropped when the process exits, and no hardware
//! probe sizes anything here.
//!
//! `run_check` composes the same graph without binding, so an operator or a
//! test can inspect the truthful composition report.

use std::sync::Arc;

use tokio::net::TcpListener;
use tokio::sync::oneshot;

use crate::composition::{compose, BootReport};
use crate::config::ServerConfig;
use crate::instance_lock::InstanceLock;
use crate::lifecycle::LifecycleState;
use crate::logging::{LogLevel, Logger};
use crate::ServerError;

/// Compose and serve until SIGINT/SIGTERM.
pub async fn run_serve(config: ServerConfig, logger: Arc<Logger>) -> Result<(), ServerError> {
    // The launcher contract: one serving process per data root, named in the
    // same `.server.lock` the manager, stop script and legacy entrypoint read.
    let instance_lock = InstanceLock::acquire(&config.data_dir)?;
    let composition =
        compose(config)?.with_log_file(logger.file_path().map(|path| path.to_path_buf()));
    let listener = TcpListener::bind(composition.listen)
        .await
        .map_err(ServerError::Bind)?;
    let _integration = crate::integration_service::IntegrationService::from_environment(
        &composition,
        Arc::clone(&logger),
    )?;
    #[cfg(target_os = "linux")]
    let _resource_egress = match composition.bind_resource_egress().await {
        Ok(listeners) => listeners,
        Err(error) => {
            logger.warn(
                "server.resource_egress.unavailable",
                &[("detail", error.to_string())],
            );
            Vec::new()
        }
    };
    let local = listener.local_addr().map_err(ServerError::Bind)?;
    let mut composition = composition;
    composition.listen = local;
    if let Some(supervisor) = composition.native_routes.remote_access_supervisor() {
        supervisor.set_local_port(local.port());
    }
    let channel_supervisor = tofu_front_host::routes::channels::supervisor::start(Arc::clone(
        &composition.native_routes,
    ));
    let (admin_key_result, _) = tokio::join!(
        composition.host.bootstrap_personal_admin_key(),
        recover_orphaned_turns_on_boot(
            &composition.native_routes,
            composition.storage_owner_id,
            &logger,
        ),
    );
    match admin_key_result {
        Ok(Some(token)) => {
            let url = local_login_url(local, &token);
            println!("\u{1f511} Personal admin key minted (first boot)");
            println!("   Token: {token}");
            println!("   Open : {url}");
            logger.info(
                "server.bootstrap.personal_admin_key",
                &[
                    ("minted", "true".to_owned()),
                    ("tokenFile", "data/config/.first_run_token".to_owned()),
                ],
            );
        }
        Ok(None) => {}
        Err(error) => logger.warn(
            "server.bootstrap.personal_admin_key",
            &[("minted", "false".to_owned()), ("error", error)],
        ),
    }
    // The supervisor can signal as soon as it sees the listener announcement.
    // Install both Unix handlers synchronously, before publishing readiness.
    #[cfg(unix)]
    let shutdown = shutdown_signal()?;
    #[cfg(not(unix))]
    let shutdown = shutdown_signal();
    composition.lifecycle.transition(LifecycleState::Ready);

    let report = composition.boot_report();
    println!("tofu-server listening on http://{local}");
    use std::io::Write as _;
    let _ = std::io::stdout().flush();
    logger.info(
        "server.listening",
        &[("address", format!("http://{local}"))],
    );
    logger.info(
        "server.instance_lock",
        &[
            ("path", instance_lock.path().display().to_string()),
            ("owner", instance_lock.owner().to_owned()),
            ("skipped", instance_lock.skipped().to_string()),
        ],
    );
    logger.info(
        "server.composition",
        &[(
            "report",
            serde_json::to_string(&report.to_json()).unwrap_or_else(|_| "{}".to_owned()),
        )],
    );
    if composition.storage_mode == crate::storage::StorageMode::Unconfigured {
        logger.warn(
            "server.storage.unconfigured",
            &[(
                "detail",
                "TOFU_STORAGE_CONNECTION_FILE is unset; native data routes fail closed with \
                 database_unavailable and no fallback store is opened"
                    .to_owned(),
            )],
        );
    }
    if logger.level() <= LogLevel::Debug {
        logger.event(
            LogLevel::Debug,
            "server.boot_report",
            &[("json", report.to_json().to_string())],
        );
    }

    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let lifecycle = Arc::clone(&composition.lifecycle);
    let stop_timer_recovery = Arc::new(crate::timer_schedule::Stop::default());
    let stop_billing_reaper = Arc::new(crate::timer_schedule::Stop::default());
    #[cfg(unix)]
    let stop_knowledge = Arc::new(crate::timer_schedule::Stop::default());
    let stopping = Arc::clone(&stop_timer_recovery);
    let stopping_billing_reaper = Arc::clone(&stop_billing_reaper);
    #[cfg(unix)]
    let stopping_knowledge = Arc::clone(&stop_knowledge);
    tokio::spawn(async move {
        shutdown.await;
        stopping.cancel();
        stopping_billing_reaper.cancel();
        #[cfg(unix)]
        stopping_knowledge.cancel();
        lifecycle.transition(LifecycleState::Draining);
        let _ = shutdown_tx.send(());
    });

    // Run foreground orphan sweep off the critical listener accept path so
    // filesystem traversal / process-quiescence checks never stall boot accept.
    // `sweep_orphaned_foreground_commands` skips records owned by `my_pid` or
    // any live parent process, so running concurrently with `serve` is safe.
    let foreground_orphan_sweep = {
        let data_dir = composition.data_dir.clone();
        let logger = Arc::clone(&logger);
        tokio::spawn(async move {
            match tokio::task::spawn_blocking(move || {
                tofu_core_rs::engine::tools::command::sweep_orphaned_foreground_commands(&data_dir)
            })
            .await
            {
                Ok(reaped_fg) if reaped_fg > 0 => {
                    logger.info(
                        "server.foreground_orphan_sweep",
                        &[("reaped", reaped_fg.to_string())],
                    );
                }
                Ok(_) => {}
                Err(error) => {
                    logger.warn(
                        "server.foreground_orphan_sweep.failed",
                        &[("detail", error.to_string())],
                    );
                }
            }
        })
    };

    let host = Arc::clone(&composition.host);
    let composition = Arc::new(composition);
    let timer_recovery = {
        let composition = Arc::clone(&composition);
        let logger = Arc::clone(&logger);
        let stopping = Arc::clone(&stop_timer_recovery);
        tokio::spawn(async move { composition.run_timer_schedule(&logger, stopping).await })
    };
    let billing_reaper = {
        let composition = Arc::clone(&composition);
        let logger = Arc::clone(&logger);
        let stopping = Arc::clone(&stop_billing_reaper);
        tokio::spawn(async move {
            composition
                .run_billing_reserve_reaper(&logger, stopping)
                .await
        })
    };
    let dispatch_sweeper = composition.storage_owner_id.map(|primary_owner| {
        let routes = Arc::clone(&composition.native_routes);
        let owner_routes = Arc::clone(&composition.native_routes);
        let uses_sql_sidecar = composition.uses_sql_sidecar();
        tofu_front_host::project_dispatch_service::spawn_multi_owner_sweeper(routes, move || {
            let owner_routes = Arc::clone(&owner_routes);
            async move {
                crate::composition::enumerate_active_owners(
                    &owner_routes,
                    Some(primary_owner),
                    uses_sql_sidecar,
                )
                .await
                .into_iter()
                .filter_map(|id| i64::try_from(id).ok())
                .collect()
            }
        })
    });
    #[cfg(unix)]
    let knowledge_worker = composition.knowledge_enrichment.as_ref().map(|_| {
        let composition = Arc::clone(&composition);
        let stopping = Arc::clone(&stop_knowledge);
        let logger = Arc::clone(&logger);
        tokio::spawn(async move {
            composition.run_knowledge_enrichment(stopping, logger).await;
        })
    });
    let served = tofu_front_host::serve(listener, host, shutdown_rx).await;
    stop_timer_recovery.cancel();
    stop_billing_reaper.cancel();
    #[cfg(unix)]
    stop_knowledge.cancel();
    let _ = foreground_orphan_sweep.await;
    let _ = timer_recovery.await;
    let _ = billing_reaper.await;
    #[cfg(unix)]
    if let Some(worker) = knowledge_worker {
        let _ = worker.await;
    }
    if let Some(sweeper) = dispatch_sweeper {
        sweeper.abort();
        let _ = sweeper.await;
    }
    channel_supervisor.stop().await;
    served.map_err(|error| ServerError::Serve(error.to_string()))?;
    if let Some(supervisor) = composition.native_routes.remote_access_supervisor() {
        let _ = supervisor.stop().await;
    }
    // Cancel active execution tokens up front, then offload blocking thread
    // joins to Tokio's blocking pool so shutdown never stalls worker threads.
    composition.execution.begin_shutdown();
    let execution = Arc::clone(&composition.execution);
    let _ = tokio::task::spawn_blocking(move || execution.shutdown()).await;
    composition.lifecycle.transition(LifecycleState::Stopped);
    logger.info(
        "server.stopped",
        &[("lifecycle", composition.lifecycle.state().to_string())],
    );
    Ok(())
}

/// Compose without binding and return the truthful report.
pub fn run_check(config: ServerConfig, logger: Arc<Logger>) -> Result<BootReport, ServerError> {
    let composition =
        compose(config)?.with_log_file(logger.file_path().map(|path| path.to_path_buf()));
    let report = composition.boot_report();
    logger.info(
        "server.check",
        &[(
            "report",
            serde_json::to_string(&report.to_json()).unwrap_or_else(|_| "{}".to_owned()),
        )],
    );
    Ok(report)
}

fn local_login_url(listen: std::net::SocketAddr, token: &str) -> String {
    let host = match listen.ip() {
        std::net::IpAddr::V4(ip) if ip.is_unspecified() => "127.0.0.1".to_owned(),
        std::net::IpAddr::V6(ip) if ip.is_unspecified() => "[::1]".to_owned(),
        std::net::IpAddr::V6(ip) => format!("[{ip}]"),
        std::net::IpAddr::V4(ip) => ip.to_string(),
    };
    format!("http://{host}:{}/?token={token}", listen.port())
}

/// Recover orphaned non-worker attempts (e.g. legacy `sched-wake:*` or
/// pre-restart in-process turns) for every active owner before serving traffic.
async fn recover_orphaned_turns_on_boot(
    routes: &tofu_front_host::routes::NativeRoutes,
    storage_owner_id: Option<u64>,
    logger: &Logger,
) {
    for (owner, outcome) in routes
        .recover_orphaned_turns_on_boot(storage_owner_id)
        .await
    {
        match outcome {
            Ok(recovered) if recovered > 0 => {
                logger.info(
                    "server.turn_recover",
                    &[
                        ("owner", owner.to_string()),
                        ("recovered", recovered.to_string()),
                    ],
                );
            }
            Ok(_) => {}
            Err(error) => {
                logger.warn(
                    "server.turn_recover.failed",
                    &[
                        ("owner", owner.to_string()),
                        ("code", error.code),
                        ("detail", error.message),
                    ],
                );
            }
        }
    }
}

#[cfg(unix)]
fn shutdown_signal() -> Result<impl std::future::Future<Output = ()>, ServerError> {
    use tokio::signal::unix::{signal, SignalKind};
    let subscribe = |kind| {
        signal(kind).map_err(|error| ServerError::Serve(format!("register {kind:?}: {error}")))
    };
    let mut terminate = subscribe(SignalKind::terminate())?;
    let mut interrupt = subscribe(SignalKind::interrupt())?;
    Ok(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    })
}

/// The Windows supervisor requests shutdown by closing the worker's piped stdin.
#[cfg(not(unix))]
async fn shutdown_signal() {
    #[cfg(windows)]
    {
        let supervised = std::env::var("TOFU_MANAGED_BY")
            .ok()
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("supervisor"));
        if supervised {
            let (stdin_tx, stdin_rx) = oneshot::channel::<()>();
            let _ = std::thread::Builder::new()
                .name("tofu-server-supervisor-stdin".into())
                .spawn(move || {
                    use std::io::Read as _;
                    let mut stdin = std::io::stdin().lock();
                    let mut buf = [0u8; 64];
                    loop {
                        match stdin.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {}
                        }
                    }
                    let _ = stdin_tx.send(());
                });
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = stdin_rx => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_login_url_names_a_reachable_loopback_host() {
        let wildcard: std::net::SocketAddr = "0.0.0.0:15000".parse().unwrap();
        assert_eq!(
            local_login_url(wildcard, "tofu_admin_abc"),
            "http://127.0.0.1:15000/?token=tofu_admin_abc"
        );
        let ipv6: std::net::SocketAddr = "[::]:15000".parse().unwrap();
        assert_eq!(
            local_login_url(ipv6, "tofu_admin_abc"),
            "http://[::1]:15000/?token=tofu_admin_abc"
        );
    }
}
