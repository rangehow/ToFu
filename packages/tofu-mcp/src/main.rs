//! `tofu-mcp-host`: the Rust MCP client behind the JSON-lines host protocol
//! (`tofu_mcp::host`). One current-thread runtime: I/O-bound work needs no
//! worker pool, and nothing here is sized by the machine.

use std::path::PathBuf;

struct NativeLaunch {
    owner: u64,
    config_dir: PathBuf,
    channel_storage: Option<PathBuf>,
}

fn native_launch() -> Result<Option<NativeLaunch>, &'static str> {
    let mut args = std::env::args_os().skip(1);
    let Some(option) = args.next() else {
        return Ok(None);
    };
    if option != "--native-network-owner" {
        return Err("invalid host arguments");
    }
    let owner = args
        .next()
        .and_then(|owner| owner.to_str()?.parse::<u64>().ok())
        .filter(|owner| *owner != 0)
        .ok_or("invalid native network owner")?;
    if args.next().as_deref() != Some(std::ffi::OsStr::new("--native-network-config")) {
        return Err("missing native network configuration directory");
    }
    let config_dir = args
        .next()
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .ok_or("missing native network configuration directory")?;
    let channel_storage = match args.next() {
        None => None,
        Some(arg) if arg == "--channel-storage-config" => Some(
            args.next()
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
                .ok_or("missing channel storage configuration file")?,
        ),
        Some(_) => return Err("unexpected host arguments"),
    };
    if args.next().is_some() {
        return Err("unexpected host arguments");
    }
    Ok(Some(NativeLaunch {
        owner,
        config_dir,
        channel_storage,
    }))
}

fn main() -> std::process::ExitCode {
    let launch = match native_launch() {
        Ok(launch) => launch,
        Err(error) => {
            eprintln!("tofu-mcp-host: {error}");
            return std::process::ExitCode::from(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("tofu-mcp-host: cannot start its runtime: {error}");
            return std::process::ExitCode::from(2);
        }
    };
    let result = match launch {
        None => runtime.block_on(tofu_mcp::host::run()),
        #[cfg(feature = "native-network")]
        Some(launch) => runtime.block_on(tofu_mcp::host::run_native(
            launch.owner,
            launch.config_dir,
            launch.channel_storage,
        )),
        #[cfg(not(feature = "native-network"))]
        Some(_) => Err(std::io::Error::other("native network binding is not built")),
    };
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("tofu-mcp-host: {error}");
            std::process::ExitCode::from(1)
        }
    }
}
