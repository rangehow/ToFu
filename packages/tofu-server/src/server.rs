//! Binary-facing serve/check entry points.
//!
//! `run_serve` binds the listener, transitions the lifecycle, logs the boot
//! report (including every explicit gap), waits for SIGINT/SIGTERM, and then
//! drains the front host and every background subsystem concurrently within
//! the supervisor's `TOFU_SHUTDOWN_HARD_SECS` contract (minus the binary's
//! `RUNTIME_SHUTDOWN_JOIN_SECONDS` reserve) before emitting `server.stopped`.
//!
//! `run_check` composes the same graph without binding, so an operator or a
//! test can inspect the truthful composition report.

use std::cell::Cell;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use tokio::net::TcpListener;
use tokio::sync::oneshot;

use crate::composition::{compose, compose_with_local_kernel, BootReport};
use crate::config::ServerConfig;
use crate::instance_lock::InstanceLock;
use crate::lifecycle::LifecycleState;
use crate::logging::{LogLevel, Logger};
use crate::ServerError;

/// Matches `DEFAULT_WORKER_SHUTDOWN_HARD_SECS` and `worker_shutdown_hard_seconds`
/// in `packages/tofu-manager/src/manager/{mod,lifecycle_ops}.rs`
/// (`TOFU_SHUTDOWN_HARD_SECS`, clamped to `5.0..=300.0`, default `30.0`;
/// `tofu-manager` keeps its own `WORKER_TERMINATE_TIMEOUT_MARGIN = 5.0` on top).
const DEFAULT_WORKER_SHUTDOWN_HARD_SECS: f64 = 30.0;
const MIN_WORKER_SHUTDOWN_HARD_SECS: f64 = 5.0;
const MAX_WORKER_SHUTDOWN_HARD_SECS: f64 = 300.0;
/// Matches `RUNTIME_SHUTDOWN_JOIN_SECONDS` in
/// `packages/tofu-server/src/bin/tofu_server.rs` so `run_serve` finishes and
/// logs `server.stopped` before `runtime.shutdown_timeout(2s)` runs.
const RUNTIME_SHUTDOWN_JOIN_SECONDS: f64 = 2.0;

thread_local! {
    static EXECUTION_SHUTDOWN_INCOMPLETE: Cell<bool> = const { Cell::new(false) };
}

/// Record that `NativeExecution::shutdown` ran on the current thread and hit
/// its deadline with detached worker threads or background-command cleanup.
pub(crate) fn record_execution_shutdown_incomplete() {
    EXECUTION_SHUTDOWN_INCOMPLETE.with(|flag| flag.set(true));
}

pub(crate) fn parse_shutdown_budget_secs(raw: Option<&str>) -> Duration {
    let hard_secs = raw
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(DEFAULT_WORKER_SHUTDOWN_HARD_SECS)
        .clamp(MIN_WORKER_SHUTDOWN_HARD_SECS, MAX_WORKER_SHUTDOWN_HARD_SECS);
    Duration::from_secs_f64((hard_secs - RUNTIME_SHUTDOWN_JOIN_SECONDS).max(0.0))
}

/// Effective shutdown budget derived from the supervisor contract
/// (`28s` default = `30s` hard limit minus `2s` runtime shutdown join reserve).
pub(crate) fn shutdown_budget() -> Duration {
    let raw = std::env::var("TOFU_SHUTDOWN_HARD_SECS").ok();
    parse_shutdown_budget_secs(raw.as_deref())
}

/// Compose and serve until SIGINT/SIGTERM.
pub async fn run_serve(config: ServerConfig, logger: Arc<Logger>) -> Result<(), ServerError> {
    run_serve_with_local_kernel(config, logger, None).await
}

/// Compose and serve until SIGINT/SIGTERM, optionally honoring the Android /
/// embedded `TOFU_LOCAL_KERNEL=1` launch contract when `local_kernel_secret`
/// is supplied (loopback-only Host fence, direct private admin credential with
/// no random token minting, startup logs on stderr only, and a single JSON
/// listening record on stdout once bound).
pub async fn run_serve_with_local_kernel(
    config: ServerConfig,
    logger: Arc<Logger>,
    local_kernel_secret: Option<String>,
) -> Result<(), ServerError> {
    let is_local_kernel = local_kernel_secret.is_some();
    if is_local_kernel {
        crate::local_kernel::validate_loopback_listen(config.listen)?;
    }
    // The launcher contract: one serving process per data root, named in the
    // same `.server.lock` the manager, stop script and legacy entrypoint read.
    let instance_lock = InstanceLock::acquire(&config.data_dir)?;
    let mut composition = compose_with_local_kernel(config, local_kernel_secret.as_deref())?
        .with_log_file(logger.file_path().map(|path| path.to_path_buf()));
    let (error_log, error_rx) = crate::logging::request_error_log(Arc::clone(&logger));
    composition.attach_request_error_log(error_log)?;
    let error_log_task = tokio::spawn(error_rx);
    let listener = TcpListener::bind(composition.listen)
        .await
        .map_err(ServerError::Bind)?;
    let integration_service = crate::integration_service::IntegrationService::from_environment(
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
    if let Some(authority) = &composition.local_kernel_authority {
        let _ = authority.set(format!("127.0.0.1:{}", local.port()));
    }
    if let Some(supervisor) = composition.native_routes.remote_access_supervisor() {
        supervisor.set_local_port(local.port());
    }
    // Install the stop-signal handlers synchronously before anything can be
    // published as ready, and start accepting HTTP immediately so liveness and
    // the explicit readiness state answer while storage is still opening.
    #[cfg(unix)]
    let shutdown = shutdown_signal()?;
    #[cfg(not(unix))]
    let shutdown = shutdown_signal();
    let mut shutdown = Box::pin(shutdown);
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let host_for_serve = Arc::clone(&composition.host);
    let http_serve =
        tokio::spawn(
            async move { tofu_front_host::serve(listener, host_for_serve, shutdown_rx).await },
        );
    {
        use std::io::Write as _;
        if is_local_kernel {
            let record =
                crate::local_kernel::format_listening_record(local.port(), std::process::id());
            println!("{record}");
        } else {
            println!("tofu-server listening on http://{local}");
        }
        let _ = std::io::stdout().flush();
    }
    logger.info(
        "server.listening",
        &[("address", format!("http://{local}"))],
    );
    // The configured authority may still be opening (native storage startup
    // probes run before it serves). Wait for its readiness before starting
    // storage-backed boot work; `/api/ready` reports the explicit `starting`
    // storage state meanwhile instead of failing probes with opaque 503s.
    let boot_signal: Option<&'static str> =
        if composition.storage_mode == crate::storage::StorageMode::NativeClient {
            let routes = Arc::clone(&composition.native_routes);
            let wait_logger = Arc::clone(&logger);
            tokio::select! {
                biased;
                signal = &mut shutdown => Some(signal),
                attempts = await_storage_ready(&routes, &wait_logger) => {
                    if attempts > 0 {
                        logger.info(
                            "server.storage.ready",
                            &[("attempts", attempts.to_string())],
                        );
                    }
                    None
                }
            }
        } else {
            None
        };
    let channel_supervisor = if boot_signal.is_none() {
        Some(Arc::new(
            tofu_front_host::routes::channels::supervisor::start(Arc::clone(
                &composition.native_routes,
            )),
        ))
    } else {
        None
    };
    if boot_signal.is_none() {
        if let Some(secret) = local_kernel_secret.as_deref() {
            let (install_result, _) = tokio::join!(
                async {
                    if composition.storage_mode == crate::storage::StorageMode::NativeClient {
                        if let Some(client) = composition.storage_client() {
                            let secret = secret.to_owned();
                            let owner = composition.storage_owner_id;
                            return tokio::task::spawn_blocking(move || {
                                crate::local_kernel::persist_install_secret_if_owner_empty(
                                    &client, &secret, owner,
                                )
                            })
                            .await
                            .unwrap_or_else(|e| Err(format!("join error: {e}")));
                        }
                    }
                    Ok(false)
                },
                recover_orphaned_turns_on_boot(
                    &composition.native_routes,
                    composition.storage_owner_id,
                    &logger,
                ),
            );
            match install_result {
                Ok(installed) => logger.info(
                    "server.local_kernel.admin_key",
                    &[("persisted", installed.to_string())],
                ),
                Err(error) => logger.warn(
                    "server.local_kernel.admin_key",
                    &[("persisted", "false".to_owned()), ("error", error)],
                ),
            }
        } else {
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
        }
        composition.lifecycle.transition(LifecycleState::Ready);
    }

    let report = composition.boot_report();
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

    let lifecycle = Arc::clone(&composition.lifecycle);
    let stop_timer_recovery = Arc::new(crate::timer_schedule::Stop::default());
    let stop_billing_reaper = Arc::new(crate::timer_schedule::Stop::default());
    #[cfg(unix)]
    let stop_knowledge = Arc::new(crate::timer_schedule::Stop::default());
    let shutdown_started = Arc::new(OnceLock::<(Instant, Duration)>::new());
    let stopping = Arc::clone(&stop_timer_recovery);
    let stopping_billing_reaper = Arc::clone(&stop_billing_reaper);
    #[cfg(unix)]
    let stopping_knowledge = Arc::clone(&stop_knowledge);
    let signal_channels = channel_supervisor.clone();
    let signal_remote_access = composition.native_routes.remote_access_supervisor();
    let signal_execution = Arc::clone(&composition.execution);
    let signal_storage_fence = Arc::clone(&composition.storage_fence);
    let signal_started = Arc::clone(&shutdown_started);
    let signal_logger = Arc::clone(&logger);
    let signal_task = tokio::spawn(async move {
        let signal_name = match boot_signal {
            Some(signal) => signal,
            None => shutdown.await,
        };
        let budget = shutdown_budget();
        signal_logger.info(
            "server.shutdown.signal",
            &[
                ("signal", signal_name.to_owned()),
                ("budget_ms", budget.as_millis().to_string()),
            ],
        );
        stopping.cancel();
        stopping_billing_reaper.cancel();
        #[cfg(unix)]
        stopping_knowledge.cancel();
        if let Some(channels) = &signal_channels {
            channels.begin_stop();
        }
        if let Some(supervisor) = &signal_remote_access {
            supervisor.begin_stop();
        }
        signal_storage_fence.begin_drain("server_shutdown");
        signal_execution.begin_shutdown();
        // Record the outer start instant immediately after `begin_shutdown` so
        // `hard_deadline` is never earlier than the execution host's recorded
        // deadline, allowing wedged-thread warnings to flush before `server.stopped`.
        let _ = signal_started.set((Instant::now(), budget));
        lifecycle.transition(LifecycleState::Draining);
        let _ = shutdown_tx.send(());
    });

    // If a shutdown signal already arrived during `await_storage_ready`, do not
    // spawn background workers at all; drain `http_serve` and exit cleanly.
    let storage_recovery_monitor = if boot_signal.is_none() {
        composition.integration_storage().map(|client| {
            composition.storage_fence.spawn_recovery_monitor(move || {
                client.health(Some(Duration::from_millis(1500)))["ready"] == true
            })
        })
    } else {
        None
    };

    // Run foreground orphan sweep off the critical listener accept path so
    // filesystem traversal / process-quiescence checks never stall boot accept.
    // `sweep_orphaned_foreground_commands` skips records owned by `my_pid` or
    // any live parent process, so running concurrently with `serve` is safe.
    let foreground_orphan_sweep = if boot_signal.is_none() {
        let data_dir = composition.data_dir.clone();
        let logger = Arc::clone(&logger);
        Some(tokio::spawn(async move {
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
        }))
    } else {
        None
    };

    let composition = Arc::new(composition);
    let timer_recovery = if boot_signal.is_none() {
        let composition = Arc::clone(&composition);
        let logger = Arc::clone(&logger);
        let stopping = Arc::clone(&stop_timer_recovery);
        Some(tokio::spawn(async move {
            composition.run_timer_schedule(&logger, stopping).await
        }))
    } else {
        None
    };
    let billing_reaper = if boot_signal.is_none() {
        let composition = Arc::clone(&composition);
        let logger = Arc::clone(&logger);
        let stopping = Arc::clone(&stop_billing_reaper);
        Some(tokio::spawn(async move {
            composition
                .run_billing_reserve_reaper(&logger, stopping)
                .await
        }))
    } else {
        None
    };
    let dispatch_sweeper = if boot_signal.is_none() {
        composition.storage_owner_id.map(|primary_owner| {
            let routes = Arc::clone(&composition.native_routes);
            let owner_routes = Arc::clone(&composition.native_routes);
            let uses_sql_sidecar = composition.uses_sql_sidecar();
            tofu_front_host::project_dispatch_service::spawn_multi_owner_sweeper(
                routes,
                move || {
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
                },
            )
        })
    } else {
        None
    };
    let colab_grabber = if boot_signal.is_none() {
        composition.storage_owner_id.map(|primary_owner| {
            let routes = Arc::clone(&composition.native_routes);
            let owner_routes = Arc::clone(&composition.native_routes);
            let uses_sql_sidecar = composition.uses_sql_sidecar();
            tofu_front_host::routes::colab::spawn_colab_grabber(routes, move || {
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
        })
    } else {
        None
    };
    #[cfg(unix)]
    let knowledge_worker = if boot_signal.is_none() {
        composition.knowledge_enrichment.as_ref().map(|_| {
            let composition = Arc::clone(&composition);
            let stopping = Arc::clone(&stop_knowledge);
            let logger = Arc::clone(&logger);
            tokio::spawn(async move {
                composition.run_knowledge_enrichment(stopping, logger).await;
            })
        })
    } else {
        None
    };
    let served = match http_serve.await {
        Ok(result) => result,
        Err(error) => Err(Box::new(error) as Box<dyn std::error::Error + Send + Sync>),
    };
    signal_task.abort();
    stop_timer_recovery.cancel();
    stop_billing_reaper.cancel();
    #[cfg(unix)]
    stop_knowledge.cancel();
    if let Some(channels) = &channel_supervisor {
        channels.begin_stop();
    }
    if let Some(supervisor) = composition.native_routes.remote_access_supervisor() {
        supervisor.begin_stop();
    }
    composition.storage_fence.begin_drain("server_shutdown");
    let (started_at, budget) = match shutdown_started.get().copied() {
        Some(pair) => pair,
        None => {
            let budget = shutdown_budget();
            logger.info(
                "server.shutdown.signal",
                &[
                    ("signal", "serve_exit".to_owned()),
                    ("budget_ms", budget.as_millis().to_string()),
                ],
            );
            composition.execution.begin_shutdown();
            *shutdown_started.get_or_init(|| (Instant::now(), budget))
        }
    };
    // Idempotent if the signal task already cancelled active execution tokens.
    composition.execution.begin_shutdown();
    let hard_deadline_std = started_at + budget;
    let hard_deadline = tokio::time::Instant::from_std(hard_deadline_std);
    log_stage_outcome(
        &logger,
        &StageOutcome {
            stage: "http_serve",
            elapsed_ms: started_at.elapsed().as_millis(),
            timed_out: Instant::now() >= hard_deadline_std,
        },
    );
    if let Some(sweeper) = &dispatch_sweeper {
        sweeper.abort();
    }
    if let Some(grabber) = &colab_grabber {
        grabber.abort();
    }
    #[cfg(not(unix))]
    let knowledge_worker: Option<tokio::task::JoinHandle<()>> = None;
    let channel_stop = channel_supervisor.map(|supervisor| {
        tokio::spawn(async move {
            supervisor.stop().await;
            true
        })
    });
    let remote_access_stop =
        composition
            .native_routes
            .remote_access_supervisor()
            .map(|supervisor| {
                tokio::spawn(async move { supervisor.stop_until(hard_deadline).await.is_some() })
            });
    let integration_stop = integration_service.map(|mut service| {
        service.begin_stop();
        tokio::task::spawn_blocking(move || service.stop_until(hard_deadline_std))
    });
    let execution_stop = {
        let execution = Arc::clone(&composition.execution);
        tokio::task::spawn_blocking(move || {
            EXECUTION_SHUTDOWN_INCOMPLETE.with(|flag| flag.set(false));
            execution.shutdown();
            !EXECUTION_SHUTDOWN_INCOMPLETE.with(|flag| flag.replace(false))
        })
    };
    // None of the remaining post-serve subsystems require `execution` to stay
    // un-drained once `serve` has returned and `begin_shutdown()` has refused
    // new starts, and `composition` (owning `native_routes` and storage) stays
    // alive until after all concurrent stages finish or hit `hard_deadline`.
    let timed_out_stages = drain_post_serve_stages(
        &logger,
        hard_deadline,
        PostServeShutdownStages {
            foreground_orphan_sweep,
            timer_recovery,
            billing_reaper,
            knowledge_worker,
            dispatch_sweeper,
            colab_grabber,
            storage_recovery_monitor,
            channel_supervisor: channel_stop,
            remote_access_supervisor: remote_access_stop,
            integration_service: integration_stop,
            execution: Some(execution_stop),
        },
    )
    .await;
    error_log_task.abort();
    let _ = error_log_task.await;
    composition.lifecycle.transition(LifecycleState::Stopped);
    emit_server_stopped(&logger, composition.lifecycle.state(), &timed_out_stages);
    served.map_err(|error| ServerError::Serve(error.to_string()))
}

/// Wait for the configured storage authority to report ready.
///
/// Each failed probe records its cause in the routes' cached storage health
/// (`/api/health` and `/api/ready` project it), so diagnostics name the
/// authority wait instead of surfacing as an application-readiness failure.
/// Retries use the storage client's existing availability backoff schedule;
/// callers race this future against shutdown.
async fn await_storage_ready(
    routes: &tofu_front_host::routes::NativeRoutes,
    logger: &Logger,
) -> u32 {
    let mut attempt: u32 = 0;
    let mut announced = false;
    loop {
        let failure = match routes.probe_storage_ready().await {
            Ok(true) => return attempt,
            Ok(false) => Some("authority reported ready=false".to_owned()),
            Err(error) => Some(format!("{}: {}", error.code, error.message)),
        };
        if !announced {
            if let Some(detail) = failure {
                logger.info("server.storage.waiting", &[("detail", detail)]);
            }
            announced = true;
        }
        let delay = tofu_storage_client::policy::availability_delay(attempt, None);
        tokio::time::sleep(Duration::from_secs_f64(delay)).await;
        attempt = attempt.saturating_add(1);
    }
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
fn shutdown_signal() -> Result<impl std::future::Future<Output = &'static str>, ServerError> {
    use tokio::signal::unix::{signal, SignalKind};
    let subscribe = |kind| {
        signal(kind).map_err(|error| ServerError::Serve(format!("register {kind:?}: {error}")))
    };
    let mut terminate = subscribe(SignalKind::terminate())?;
    let mut interrupt = subscribe(SignalKind::interrupt())?;
    Ok(async move {
        tokio::select! {
            _ = terminate.recv() => "sigterm",
            _ = interrupt.recv() => "sigint",
        }
    })
}

/// The Windows supervisor requests shutdown by closing the worker's piped stdin.
#[cfg(not(unix))]
async fn shutdown_signal() -> &'static str {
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
            return tokio::select! {
                _ = tokio::signal::ctrl_c() => "sigint",
                _ = stdin_rx => "stdin_eof",
            };
        }
    }
    let _ = tokio::signal::ctrl_c().await;
    "sigint"
}

struct StageOutcome {
    stage: &'static str,
    elapsed_ms: u128,
    timed_out: bool,
}

fn log_stage_outcome(logger: &Logger, outcome: &StageOutcome) {
    let level = if outcome.timed_out {
        LogLevel::Warn
    } else {
        LogLevel::Info
    };
    logger.event(
        level,
        "server.shutdown.stage",
        &[
            ("stage", outcome.stage.to_owned()),
            ("elapsed_ms", outcome.elapsed_ms.to_string()),
            ("timed_out", outcome.timed_out.to_string()),
        ],
    );
}

async fn await_unit_stage(
    logger: &Logger,
    stage: &'static str,
    handle: Option<tokio::task::JoinHandle<()>>,
    deadline: tokio::time::Instant,
) -> Option<&'static str> {
    let mut handle = handle?;
    let started = tokio::time::Instant::now();
    let timed_out = match tokio::time::timeout_at(deadline, &mut handle).await {
        Ok(Ok(())) => false,
        Ok(Err(join_err)) => {
            if join_err.is_panic() {
                logger.warn(
                    "server.shutdown.stage.panic",
                    &[
                        ("stage", stage.to_owned()),
                        ("detail", join_err.to_string()),
                    ],
                );
            }
            false
        }
        Err(_) => {
            handle.abort();
            true
        }
    };
    log_stage_outcome(
        logger,
        &StageOutcome {
            stage,
            elapsed_ms: started.elapsed().as_millis(),
            timed_out,
        },
    );
    timed_out.then_some(stage)
}

async fn await_bool_stage(
    logger: &Logger,
    stage: &'static str,
    handle: Option<tokio::task::JoinHandle<bool>>,
    deadline: tokio::time::Instant,
) -> Option<&'static str> {
    let mut handle = handle?;
    let started = tokio::time::Instant::now();
    let timed_out = match tokio::time::timeout_at(deadline, &mut handle).await {
        Ok(Ok(completed)) => !completed,
        Ok(Err(join_err)) => {
            if join_err.is_panic() {
                logger.warn(
                    "server.shutdown.stage.panic",
                    &[
                        ("stage", stage.to_owned()),
                        ("detail", join_err.to_string()),
                    ],
                );
                true
            } else {
                false
            }
        }
        Err(_) => {
            handle.abort();
            true
        }
    };
    log_stage_outcome(
        logger,
        &StageOutcome {
            stage,
            elapsed_ms: started.elapsed().as_millis(),
            timed_out,
        },
    );
    timed_out.then_some(stage)
}

#[derive(Default)]
struct PostServeShutdownStages {
    foreground_orphan_sweep: Option<tokio::task::JoinHandle<()>>,
    timer_recovery: Option<tokio::task::JoinHandle<()>>,
    billing_reaper: Option<tokio::task::JoinHandle<()>>,
    knowledge_worker: Option<tokio::task::JoinHandle<()>>,
    dispatch_sweeper: Option<tokio::task::JoinHandle<()>>,
    colab_grabber: Option<tokio::task::JoinHandle<()>>,
    storage_recovery_monitor: Option<tokio::task::JoinHandle<()>>,
    channel_supervisor: Option<tokio::task::JoinHandle<bool>>,
    remote_access_supervisor: Option<tokio::task::JoinHandle<bool>>,
    integration_service: Option<tokio::task::JoinHandle<bool>>,
    execution: Option<tokio::task::JoinHandle<bool>>,
}

async fn drain_post_serve_stages(
    logger: &Logger,
    deadline: tokio::time::Instant,
    stages: PostServeShutdownStages,
) -> Vec<&'static str> {
    let (
        fg,
        timer,
        billing,
        knowledge,
        dispatch,
        colab,
        storage_monitor,
        channels,
        remote_access,
        integration,
        execution,
    ) = tokio::join!(
        await_unit_stage(
            logger,
            "foreground_orphan_sweep",
            stages.foreground_orphan_sweep,
            deadline,
        ),
        await_unit_stage(logger, "timer_recovery", stages.timer_recovery, deadline),
        await_unit_stage(logger, "billing_reaper", stages.billing_reaper, deadline),
        await_unit_stage(
            logger,
            "knowledge_worker",
            stages.knowledge_worker,
            deadline,
        ),
        await_unit_stage(
            logger,
            "dispatch_sweeper",
            stages.dispatch_sweeper,
            deadline,
        ),
        await_unit_stage(logger, "colab_grabber", stages.colab_grabber, deadline),
        await_unit_stage(
            logger,
            "storage_recovery_monitor",
            stages.storage_recovery_monitor,
            deadline,
        ),
        await_bool_stage(
            logger,
            "channel_supervisor",
            stages.channel_supervisor,
            deadline,
        ),
        await_bool_stage(
            logger,
            "remote_access_supervisor",
            stages.remote_access_supervisor,
            deadline,
        ),
        await_bool_stage(
            logger,
            "integration_service",
            stages.integration_service,
            deadline,
        ),
        await_bool_stage(logger, "execution", stages.execution, deadline),
    );
    [
        fg,
        timer,
        billing,
        knowledge,
        dispatch,
        colab,
        storage_monitor,
        channels,
        remote_access,
        integration,
        execution,
    ]
    .into_iter()
    .flatten()
    .collect()
}

fn emit_server_stopped(logger: &Logger, lifecycle: LifecycleState, timed_out_stages: &[&str]) {
    let mut fields = vec![("lifecycle", lifecycle.to_string())];
    if !timed_out_stages.is_empty() {
        fields.push(("timed_out_stages", timed_out_stages.join(",")));
    }
    logger.info("server.stopped", &fields);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn await_storage_ready_retries_until_authority_reports_ready() {
        use std::collections::VecDeque;
        use std::sync::Mutex;
        use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};

        struct BootStore {
            outcomes: Mutex<VecDeque<Result<serde_json::Value, RouteStorageError>>>,
        }

        impl ApiStoragePort for BootStore {
            fn query(
                &self,
                _operation: &str,
                _payload: &serde_json::Map<String, serde_json::Value>,
            ) -> Result<serde_json::Value, RouteStorageError> {
                self.outcomes
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("scripted storage outcome")
            }

            fn command(
                &self,
                _operation: &str,
                _payload: &serde_json::Map<String, serde_json::Value>,
                _command_id: Option<&str>,
            ) -> Result<serde_json::Value, RouteStorageError> {
                Ok(serde_json::json!({}))
            }
        }

        let unavailable = || {
            RouteStorageError::new(
                "database_unavailable",
                "storage.v2 transport closed before dispatch",
                true,
                Some(100),
                None,
            )
        };
        let store = Arc::new(BootStore {
            outcomes: Mutex::new(VecDeque::from([
                Err(unavailable()),
                Err(unavailable()),
                Ok(serde_json::json!({"ready": true})),
            ])),
        });
        let routes = NativeRoutes::with_store(store).with_storage_readiness_gate();
        let dir = tempfile::tempdir().expect("tempdir");
        let log_path = dir.path().join("boot.log");
        let logger = Logger::new(LogLevel::Info, Some(&log_path)).expect("logger");

        let attempts = await_storage_ready(&routes, &logger).await;
        assert_eq!(attempts, 2);
        assert!(routes.storage_ready());
        assert_eq!(routes.storage_health_snapshot()["state"], "ready");
        let text = std::fs::read_to_string(&log_path).expect("read boot log");
        assert!(
            text.contains("server.storage.waiting")
                && text.contains("storage.v2 transport closed before dispatch"),
            "boot wait must log the authority failure once: {text}"
        );
    }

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

    #[tokio::test]
    async fn shutdown_stages_run_concurrently_abort_stuck_and_record_timed_out() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct MarkDropped(Arc<AtomicBool>);
        impl Drop for MarkDropped {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let log_path = dir.path().join("server.log");
        let logger = Logger::new(LogLevel::Info, Some(&log_path)).expect("logger");

        let stuck_aborted = Arc::new(AtomicBool::new(false));
        let stuck_aborted_bg = Arc::clone(&stuck_aborted);
        let stuck = tokio::spawn(async move {
            let _guard = MarkDropped(stuck_aborted_bg);
            std::future::pending::<()>().await;
        });
        let fast_done = Arc::new(AtomicBool::new(false));
        let fast_done_bg = Arc::clone(&fast_done);
        let fast = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(15)).await;
            fast_done_bg.store(true, Ordering::SeqCst);
        });

        let started = tokio::time::Instant::now();
        let deadline = started + Duration::from_millis(80);
        let timed_out = tokio::time::timeout(
            Duration::from_millis(300),
            drain_post_serve_stages(
                &logger,
                deadline,
                PostServeShutdownStages {
                    foreground_orphan_sweep: Some(stuck),
                    timer_recovery: Some(fast),
                    ..Default::default()
                },
            ),
        )
        .await
        .expect("drain_post_serve_stages hung past shared deadline");

        assert!(
            started.elapsed() < Duration::from_millis(300),
            "shutdown stages exceeded deadline: {:?}",
            started.elapsed()
        );
        assert!(
            fast_done.load(Ordering::SeqCst),
            "fast stage must run concurrently and finish before deadline"
        );
        // Yield once so Tokio finishes dropping the aborted task.
        tokio::task::yield_now().await;
        assert!(
            stuck_aborted.load(Ordering::SeqCst),
            "stuck stage JoinHandle must be aborted at deadline"
        );
        assert_eq!(timed_out, vec!["foreground_orphan_sweep"]);

        emit_server_stopped(&logger, LifecycleState::Stopped, &timed_out);
        let text = std::fs::read_to_string(&log_path).expect("read log");
        assert!(
            text.contains("event=server.shutdown.stage")
                && text.contains("stage=foreground_orphan_sweep")
                && text.contains("timed_out=true"),
            "missing stuck stage telemetry: {text}"
        );
        assert!(
            text.contains("stage=timer_recovery") && text.contains("timed_out=false"),
            "missing fast stage telemetry: {text}"
        );
        assert!(
            text.contains("event=server.stopped")
                && text.contains("timed_out_stages=foreground_orphan_sweep"),
            "missing timed_out_stages in server.stopped: {text}"
        );

        let clean_path = dir.path().join("clean.log");
        let clean_logger = Logger::new(LogLevel::Info, Some(&clean_path)).expect("clean logger");
        emit_server_stopped(&clean_logger, LifecycleState::Stopped, &[]);
        let clean_text = std::fs::read_to_string(&clean_path).expect("read clean log");
        assert!(clean_text.contains("event=server.stopped"));
        assert!(!clean_text.contains("timed_out_stages"));
    }

    #[test]
    fn shutdown_budget_honors_supervisor_contract_and_clamps_bounds() {
        assert_eq!(parse_shutdown_budget_secs(None), Duration::from_secs(28));
        assert_eq!(
            parse_shutdown_budget_secs(Some("30")),
            Duration::from_secs(28)
        );
        assert_eq!(
            parse_shutdown_budget_secs(Some("12.5")),
            Duration::from_secs_f64(10.5)
        );
        // Matches `tofu-manager`'s `5.0..=300.0` clamp minus `2.0s` runtime join reserve.
        assert_eq!(
            parse_shutdown_budget_secs(Some("1")),
            Duration::from_secs(3)
        );
        assert_eq!(
            parse_shutdown_budget_secs(Some("600")),
            Duration::from_secs(298)
        );
        // Invalid, zero, negative, NaN, and infinite values fall back to default (28s).
        for bad in ["", "   ", "0", "-5", "NaN", "inf", "-inf", "abc"] {
            assert_eq!(
                parse_shutdown_budget_secs(Some(bad)),
                Duration::from_secs(28),
                "unexpected budget for {bad:?}"
            );
        }
    }
}
