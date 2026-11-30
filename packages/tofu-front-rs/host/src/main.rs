//! `tofu-front-host`: bind the Phase 1 host foundation and proxy to Python.
//!
//! Configuration (all explicit):
//! - `TOFU_FRONT_LISTEN`   socket address, default `127.0.0.1:15010`
//! - `TOFU_FRONT_UPSTREAM` absolute `http://` origin, default
//!   `http://127.0.0.1:15000`
//! - `TOFU_FRONT_STATIC`   checkout `static/` directory, default `static`

use std::path::Path;
use std::sync::Arc;
use tofu_front_host::storage_auth::{default_owner_id, AuthGate, StorageAuth};
use tofu_front_host::{serve, Config, FrontHost};
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let config = Config::from_env().map_err(std::io::Error::other)?;
    let listen = config.listen;
    let static_root = config.static_root.clone();
    let host = FrontHost::new(config).map_err(std::io::Error::other)?;
    // The storage connection file is the enforcing switch: when present the
    // host validates credentials and applies generated route scopes before
    // proxying. Without it the foundation keeps the legacy proxy-only behavior.
    let host = match std::env::var("TOFU_STORAGE_CONNECTION_FILE")
        .ok()
        .filter(|path| !path.trim().is_empty())
    {
        Some(path) => {
            let auth = StorageAuth::from_connection_file(Path::new(&path), default_owner_id())
                .map_err(std::io::Error::other)?;
            host.with_auth(Arc::new(AuthGate::new(Arc::new(auth))))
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
        let _ = tokio::signal::ctrl_c().await;
        let _ = shutdown_tx.send(());
    });
    serve(listener, host, shutdown_rx).await?;
    Ok(())
}
