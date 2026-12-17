//! CLI runner for `tofu-mcp-host`, invoked through the multicall `tofu-server`
//! distribution binary (argv[0] = `tofu-mcp-host` or `tofu-server multicall tofu-mcp-host`).

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::process::ExitCode;

struct NativeLaunch {
    owner: u64,
    config_dir: PathBuf,
    channel_storage: Option<PathBuf>,
}

fn parse_native_launch(args: &[OsString]) -> Result<Option<NativeLaunch>, &'static str> {
    let mut iter = args.iter();
    let Some(option) = iter.next() else {
        return Ok(None);
    };
    if option != "--native-network-owner" {
        return Err("invalid host arguments");
    }
    let owner = iter
        .next()
        .and_then(|owner| owner.to_str()?.parse::<u64>().ok())
        .filter(|owner| *owner != 0)
        .ok_or("invalid native network owner")?;
    if iter.next().map(OsString::as_os_str) != Some(OsStr::new("--native-network-config")) {
        return Err("missing native network configuration directory");
    }
    let config_dir = iter
        .next()
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .ok_or("missing native network configuration directory")?;
    let channel_storage = match iter.next() {
        None => None,
        Some(arg) if arg == "--channel-storage-config" => Some(
            iter.next()
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
                .ok_or("missing channel storage configuration file")?,
        ),
        Some(_) => return Err("unexpected host arguments"),
    };
    if iter.next().is_some() {
        return Err("unexpected host arguments");
    }
    Ok(Some(NativeLaunch {
        owner,
        config_dir,
        channel_storage,
    }))
}

pub fn run_from_env() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    run_from_args(&args)
}

pub fn run_from_args(args: &[OsString]) -> ExitCode {
    let launch = match parse_native_launch(args) {
        Ok(launch) => launch,
        Err(error) => {
            eprintln!("tofu-mcp-host: {error}");
            return ExitCode::from(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("tofu-mcp-host: cannot start its runtime: {error}");
            return ExitCode::from(2);
        }
    };
    let result = match launch {
        None => runtime.block_on(crate::host::run()),
        #[cfg(feature = "native-network")]
        Some(launch) => runtime.block_on(crate::host::run_native(
            launch.owner,
            launch.config_dir,
            launch.channel_storage,
        )),
        #[cfg(not(feature = "native-network"))]
        Some(_) => Err(std::io::Error::other("native network binding is not built")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("tofu-mcp-host: {error}");
            ExitCode::from(1)
        }
    }
}

async fn connect_with_timeout<F>(
    timeout: std::time::Duration,
    connect: F,
) -> std::io::Result<tokio::net::TcpStream>
where
    F: std::future::Future<Output = std::io::Result<tokio::net::TcpStream>>,
{
    tokio::time::timeout(timeout, connect).await.map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("timed out connecting to host TCP stream after {timeout:?}"),
        )
    })?
}

async fn connect_tcp_with_timeout(
    addr: &str,
    timeout: std::time::Duration,
) -> std::io::Result<tokio::net::TcpStream> {
    connect_with_timeout(timeout, tokio::net::TcpStream::connect(addr)).await
}

/// Run the exact `tofu-mcp-host` CLI lifecycle over a loopback TCP stream
/// instead of stdio (used by isolated subprocess integration tests so the
/// workspace does not compile a redundant standalone `tofu-mcp-host` binary).
#[doc(hidden)]
pub fn run_from_args_over_tcp(addr: &str, args: &[OsString]) -> ExitCode {
    let launch = match parse_native_launch(args) {
        Ok(launch) => launch,
        Err(error) => {
            eprintln!("tofu-mcp-host: {error}");
            return ExitCode::from(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("tofu-mcp-host: cannot start its runtime: {error}");
            return ExitCode::from(2);
        }
    };
    let result = runtime.block_on(async move {
        let stream =
            connect_tcp_with_timeout(addr, crate::rmcp_session::MCP_CONNECT_TIMEOUT).await?;
        let (read_half, write_half) = stream.into_split();
        let reader = tokio::io::BufReader::new(read_half);
        match launch {
            None => crate::host::run_with_io(reader, write_half).await,
            #[cfg(feature = "native-network")]
            Some(launch) => {
                crate::host::run_native_with_io(
                    launch.owner,
                    launch.config_dir,
                    launch.channel_storage,
                    reader,
                    write_half,
                )
                .await
            }
            #[cfg(not(feature = "native-network"))]
            Some(_) => Err(std::io::Error::other("native network binding is not built")),
        }
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("tofu-mcp-host: {error}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn connect_with_timeout_honors_short_deadline_on_stalled_connect() {
        let outcome = tokio::time::timeout(
            Duration::from_millis(300),
            connect_with_timeout(
                Duration::from_millis(30),
                std::future::pending::<std::io::Result<tokio::net::TcpStream>>(),
            ),
        )
        .await
        .expect("connect_with_timeout must abort stalled connect promptly");
        let err = outcome.expect_err("stalled connect must return TimedOut");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn connect_tcp_with_timeout_connects_to_loopback_listener() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let stream = connect_tcp_with_timeout(&addr, Duration::from_secs(2))
            .await
            .expect("loopback listener should connect");
        drop(stream);
        let _ = listener.accept().await.unwrap();
    }
}
