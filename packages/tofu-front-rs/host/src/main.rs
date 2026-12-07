//! `tofu-front-host`: bind the Phase 1 front-door host, serve static assets,
//! native Rust API v4 domain routes, conversation SSE, `/api/push`, and stream
//! remaining traffic to the retained Python application.
//!
//! Configuration (all explicit):
//! - `TOFU_FRONT_LISTEN`   socket address, default `127.0.0.1:15010`
//! - `TOFU_FRONT_UPSTREAM` absolute `http://` origin, default
//!   `http://127.0.0.1:15000`
//! - `TOFU_FRONT_STATIC`   checkout `static/` directory, default `static`
//! - `TOFU_FRONT_INDEX`    SPA entry file, default `index.html`

use std::path::Path;
use std::sync::Arc;
use tofu_front_host::conversation_sse::ConversationSse;
use tofu_front_host::routes::NativeRoutes;
use tofu_front_host::storage_auth::{default_owner_id, open_storage_client, AuthGate, StorageAuth};
use tofu_front_host::{serve, Config, FrontHost};
use tokio::net::TcpListener;

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut sigterm) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = sigterm.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let cli_standalone = std::env::args().any(|a| a == "--standalone");
    let env_standalone = std::env::var("TOFU_FRONT_UPSTREAM").ok().is_some_and(|v| {
        let t = v.trim();
        t.is_empty() || t.eq_ignore_ascii_case("none") || t.eq_ignore_ascii_case("standalone")
    });
    let standalone = cli_standalone || env_standalone;
    let config = Config::from_env().map_err(std::io::Error::other)?;
    let listen = config.listen;
    let static_root = config.static_root.clone();
    let host = FrontHost::new(config).map_err(std::io::Error::other)?;
    let host = if standalone {
        host.with_standalone(true)
    } else {
        host
    };
    // The storage connection file is the enforcing switch: when present the
    // host validates credentials, applies generated route scopes, serves
    // conversation SSE streams, and serves native API v4 domain routes
    // directly against storage over one shared session pool. Without it the
    // foundation keeps the legacy proxy-only behavior.
    let mut dispatch_sweeper: Option<tokio::task::JoinHandle<()>> = None;
    let host = match std::env::var("TOFU_STORAGE_CONNECTION_FILE")
        .ok()
        .filter(|path| !path.trim().is_empty())
    {
        Some(path) => {
            let owner_id = default_owner_id();
            let client =
                open_storage_client(Path::new(&path), owner_id).map_err(std::io::Error::other)?;
            let auth = StorageAuth::from_client(Arc::clone(&client), owner_id);
            let sse = ConversationSse::with_storage_client(Arc::clone(&client));
            let mut native_routes = NativeRoutes::with_storage_client(client)
                .with_wake_broker(Arc::clone(sse.broker()));
            if let Some(hub) = host.push_hub() {
                native_routes = native_routes.with_push_hub(hub);
            }
            // Project-dispatch liveness: retire expired/stale redline cards and
            // re-queue stalled DAG workers on the owning 15 s Tick. The task is
            // aborted with the process on shutdown below.
            let sweeper_owner = i64::try_from(owner_id)
                .map_err(|_| std::io::Error::other("configured owner id out of range"))?;
            dispatch_sweeper = Some(tofu_front_host::project_dispatch_service::spawn_sweeper(
                Arc::clone(&native_routes),
                sweeper_owner,
            ));
            let process_agent_token = std::env::var("TOFU_DESKTOP_AGENT_TOKEN").ok();
            std::env::remove_var("TOFU_DESKTOP_AGENT_TOKEN");
            host.with_auth(Arc::new(
                AuthGate::new(Arc::new(auth)).with_process_agent_token(process_agent_token),
            ))
            .with_conversation_sse(sse)
            .with_native_routes(native_routes)
        }
        None => host,
    };
    let listener = TcpListener::bind(listen).await?;
    println!(
        "tofu-front-host listening on http://{} (static {:?})",
        listener.local_addr()?,
        static_root
    );
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        shutdown_signal().await;
        let _ = shutdown_tx.send(());
    });
    serve(listener, host, shutdown_rx).await?;
    if let Some(handle) = dispatch_sweeper {
        handle.abort();
    }
    Ok(())
}
