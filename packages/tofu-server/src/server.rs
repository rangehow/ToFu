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
    let local = listener.local_addr().map_err(ServerError::Bind)?;
    let mut composition = composition;
    composition.listen = local;
    let _integration = if let Some(path) = std::env::var_os("TOFU_INTEGRATION_CHECKOUT") {
        let storage = composition.integration_storage().ok_or_else(|| {
            ServerError::Serve("the integration driver requires the selected storage authority".into())
        })?;
        Some(crate::integration_service::IntegrationService::start(
            std::path::Path::new(&path), storage, Arc::clone(&logger),
        ).map_err(ServerError::Serve)?)
    } else {
        None
    };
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
    tokio::spawn(async move {
        shutdown_signal().await;
        lifecycle.transition(LifecycleState::Draining);
        let _ = shutdown_tx.send(());
    });

    let host = Arc::clone(&composition.host);
    tofu_front_host::serve(listener, host, shutdown_rx)
        .await
        .map_err(|error| ServerError::Serve(error.to_string()))?;
    composition.execution.shutdown();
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

/// Wait for a process termination request. SIGTERM is the supervisor's normal
/// path; Ctrl-C is the interactive equivalent.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
