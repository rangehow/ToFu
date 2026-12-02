//! `tofu-engine`: the Rust execution engine's command line.
//!
//! - `tofu-engine parity` answers the `engine_session` boundary of the parity
//!   harness on stdin/stdout (`tests.rust_parity_engine.shared_harness`).
//! - `tofu-engine process-recovery --storage-config FILE --data-root ROOT`
//!   answers the real SIGKILL/reopen storage-backed crash-recovery boundary
//!   (`tests.rust_parity_engine.process_faults`).
//! - `tofu-engine serve [--storage-config FILE] [--data-root ROOT]
//!   [--control-file FILE] [--state-file FILE] [--service-id ID]
//!   [--manager-pid PID] [--manager-start TICKS] [--manager-fd FD]
//!   [--lease-fd FD] [--provider-base-url URL] [--proxy-url URL]
//!   [--mcp-host-bin PATH] [--search-cli-bin PATH] [--search-endpoint URL]
//!   [--worker-id ID]` runs the resident execution host daemon supervised by
//!   `tofu-manager` or invoked standalone.

use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use tofu_core_rs::engine::serve::ServeConfig;

fn parse_process_recovery_args(args: &[String]) -> Result<(PathBuf, PathBuf), String> {
    let mut storage_config: Option<PathBuf> = None;
    let mut data_root: Option<PathBuf> = None;
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--storage-config" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--storage-config requires a path".to_owned())?;
                storage_config = Some(PathBuf::from(value));
            }
            "--data-root" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--data-root requires a path".to_owned())?;
                data_root = Some(PathBuf::from(value));
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
        idx += 1;
    }
    let storage_config =
        storage_config.ok_or_else(|| "missing required --storage-config".to_owned())?;
    let data_root = data_root.ok_or_else(|| "missing required --data-root".to_owned())?;
    Ok((storage_config, data_root))
}

fn parse_serve_args(args: &[String]) -> Result<ServeConfig, String> {
    let mut storage_config: Option<PathBuf> = None;
    let mut data_root: Option<PathBuf> = None;
    let mut control_file: Option<PathBuf> = None;
    let mut state_file: Option<PathBuf> = None;
    let mut provider_base_url: Option<String> = None;
    let mut proxy_url: Option<String> = None;
    let mut mcp_host_bin: Option<PathBuf> = None;
    let mut search_cli_bin: Option<PathBuf> = None;
    let mut search_endpoint: Option<String> = None;
    let mut pyhost_bin: Option<PathBuf> = None;
    let mut pyhost_worker: Option<PathBuf> = None;
    let mut pyhost_python: Option<PathBuf> = None;
    let mut allow_plugins: Vec<String> = Vec::new();
    let mut worker_id: Option<String> = None;
    let mut service_id: Option<String> = None;
    let mut manager_pid: Option<u32> = None;
    let mut manager_start: Option<u64> = None;
    let mut manager_fd: Option<i32> = None;
    let mut lease_fd: Option<i32> = None;

    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--storage-config" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--storage-config requires a path".to_owned())?;
                storage_config = Some(PathBuf::from(value));
            }
            "--data-root" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--data-root requires a path".to_owned())?;
                data_root = Some(PathBuf::from(value));
            }
            "--control-file" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--control-file requires a path".to_owned())?;
                control_file = Some(PathBuf::from(value));
            }
            "--state-file" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--state-file requires a path".to_owned())?;
                state_file = Some(PathBuf::from(value));
            }
            "--provider-base-url" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--provider-base-url requires a URL".to_owned())?;
                provider_base_url = Some(value.clone());
            }
            "--proxy-url" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--proxy-url requires a URL".to_owned())?;
                proxy_url = Some(value.clone());
            }
            "--mcp-host-bin" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--mcp-host-bin requires a path".to_owned())?;
                mcp_host_bin = Some(PathBuf::from(value));
            }
            "--search-cli-bin" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--search-cli-bin requires a path".to_owned())?;
                search_cli_bin = Some(PathBuf::from(value));
            }
            "--search-endpoint" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--search-endpoint requires a URL".to_owned())?;
                search_endpoint = Some(value.clone());
            }
            "--pyhost-bin" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--pyhost-bin requires a path".to_owned())?;
                pyhost_bin = Some(PathBuf::from(value));
            }
            "--pyhost-worker" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--pyhost-worker requires a path".to_owned())?;
                pyhost_worker = Some(PathBuf::from(value));
            }
            "--pyhost-python" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--pyhost-python requires a path".to_owned())?;
                pyhost_python = Some(PathBuf::from(value));
            }
            "--allow-plugin" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--allow-plugin requires a plugin name".to_owned())?;
                allow_plugins.push(value.clone());
            }
            "--worker-id" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--worker-id requires an identifier".to_owned())?;
                worker_id = Some(value.clone());
            }
            "--service-id" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--service-id requires an identifier".to_owned())?;
                service_id = Some(value.clone());
            }
            "--manager-pid" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--manager-pid requires a positive integer".to_owned())?;
                let parsed: u32 = value
                    .parse()
                    .ok()
                    .filter(|&p| p > 0)
                    .ok_or_else(|| format!("invalid --manager-pid {value:?}"))?;
                manager_pid = Some(parsed);
            }
            "--manager-start" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--manager-start requires a positive integer".to_owned())?;
                let parsed: u64 = value
                    .parse()
                    .ok()
                    .filter(|&t| t > 0)
                    .ok_or_else(|| format!("invalid --manager-start {value:?}"))?;
                manager_start = Some(parsed);
            }
            "--manager-fd" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--manager-fd requires a file descriptor".to_owned())?;
                let parsed: i32 = value
                    .parse()
                    .ok()
                    .filter(|&fd| fd >= 0)
                    .ok_or_else(|| format!("invalid --manager-fd {value:?}"))?;
                manager_fd = Some(parsed);
            }
            "--lease-fd" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| "--lease-fd requires a file descriptor".to_owned())?;
                let parsed: i32 = value
                    .parse()
                    .ok()
                    .filter(|&fd| fd >= 0)
                    .ok_or_else(|| format!("invalid --lease-fd {value:?}"))?;
                lease_fd = Some(parsed);
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
        idx += 1;
    }

    if control_file.is_none() && state_file.is_none() {
        return Err("missing required --control-file or --state-file".to_owned());
    }
    let data_root = match data_root {
        Some(root) => root,
        None => state_file
            .as_ref()
            .and_then(|p| p.parent())
            .filter(|p| !p.as_os_str().is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| "missing required --data-root".to_owned())?,
    };
    let storage_config = match storage_config {
        Some(cfg) => cfg,
        None => {
            if state_file.is_some() {
                data_root.join("native-storage-connection.json")
            } else {
                return Err("missing required --storage-config".to_owned());
            }
        }
    };

    Ok(ServeConfig {
        storage_config,
        data_root,
        control_file,
        state_file,
        provider_base_url,
        proxy_url,
        mcp_host_bin,
        search_cli_bin,
        search_endpoint,
        pyhost_bin,
        pyhost_worker,
        pyhost_python,
        allow_plugins,
        worker_id,
        service_id,
        manager_pid,
        manager_start,
        manager_fd,
        lease_fd,
    })
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("parity") => {
            let stdin = io::stdin();
            let stdout = io::stdout();
            match tofu_core_rs::engine::replay::serve_lines(stdin.lock(), stdout.lock()) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("tofu-engine parity: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("process-recovery") => {
            let (storage_config, data_root) = match parse_process_recovery_args(&args[2..]) {
                Ok(parsed) => parsed,
                Err(error) => {
                    eprintln!("tofu-engine process-recovery: {error}");
                    return ExitCode::from(2);
                }
            };
            let stdin = io::stdin();
            let stdout = io::stdout();
            match tofu_core_rs::engine::process_recovery::serve_process_recovery(
                &storage_config,
                &data_root,
                stdin.lock(),
                stdout.lock(),
            ) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("tofu-engine process-recovery: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("serve") => {
            let config = match parse_serve_args(&args[2..]) {
                Ok(parsed) => parsed,
                Err(error) => {
                    eprintln!("tofu-engine serve: {error}");
                    return ExitCode::from(2);
                }
            };
            match tofu_core_rs::engine::serve::run_serve(&config) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("tofu-engine serve: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        _ => {
            eprintln!(
                "usage: tofu-engine parity | tofu-engine process-recovery --storage-config FILE --data-root ROOT | tofu-engine serve [--storage-config FILE] [--data-root ROOT] [--control-file FILE] [--state-file FILE] [--service-id ID] [--manager-pid PID] [--manager-start TICKS] [--manager-fd FD] [--lease-fd FD] [--provider-base-url URL] [--proxy-url URL] [--mcp-host-bin PATH] [--search-cli-bin PATH] [--search-endpoint URL] [--worker-id ID]"
            );
            ExitCode::from(2)
        }
    }
}
