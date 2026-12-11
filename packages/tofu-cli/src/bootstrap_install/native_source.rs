//! Prepare an owned Rust source checkout and launch through the native manager.

use super::vscode_settings;
use crate::{ctl, healthcheck, prepare};
use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use tofu_manager::{
    datapaths, envpolicy, log_retention,
    native_engine::managed_engine_destination,
    resource_policy::{
        deployment_storage_backend, sqlite_authority_bytes, tofudb_authority_has_data,
    },
};

#[derive(Default)]
struct Options {
    project: Option<PathBuf>,
    port: Option<u16>,
    key_file: Option<PathBuf>,
    no_launch: bool,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut options = Self::default();
        let mut values = args.iter();
        while let Some(flag) = values.next() {
            match flag.as_str() {
                "--project" => {
                    options.project = Some(PathBuf::from(
                        values.next().ok_or("--project requires a directory")?,
                    ));
                }
                "--port" => {
                    let port = values.next().ok_or("--port requires a number")?;
                    options.port = Some(envpolicy::valid_port(port).ok_or("Invalid port")?);
                }
                "--api-key-file" => {
                    options.key_file = Some(PathBuf::from(
                        values.next().ok_or("--api-key-file requires a file")?,
                    ));
                }
                "--no-launch" => options.no_launch = true,
                _ => return Err(format!("Unknown source installation option: {flag}")),
            }
        }
        Ok(options)
    }
}

fn is_packaged_release(path: &Path) -> bool {
    let has_marker = path.join("release-slot.json").is_file()
        || path.join(".tofu-release-state.json").is_file()
        || path.join("current/release-slot.json").is_file()
        || path.join(".tofu-prebuilt").is_file();
    let has_runtime = (path.join("VERSION").is_file() || path.join("current/VERSION").is_file())
        && (path.join("static/vite/manifest.json").is_file()
            || path.join("current/static/vite/manifest.json").is_file())
        && (path.join("contracts/storage_v2.json").is_file()
            || path.join("current/contracts/storage_v2.json").is_file());
    has_marker && has_runtime
}

fn validate_checkout(path: &Path) -> Result<(), String> {
    if is_packaged_release(path) {
        return Ok(());
    }
    for marker in [
        "Cargo.lock",
        "packages/tofu-cli/Cargo.toml",
        "packages/tofu-server/Cargo.toml",
        "packages/tofu-core-rs/Cargo.toml",
        "contracts/storage_v2.json",
    ] {
        if !path.join(marker).is_file() {
            return Err(format!("{} is missing {marker}", path.display()));
        }
    }
    Ok(())
}

fn load_key(path: &Path) -> Result<String, String> {
    use std::io::Read;

    let mut file = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| error.to_string())?;
    let meta = file.metadata().map_err(|error| error.to_string())?;
    if !meta.is_file() {
        return Err("The API key must be stored in a regular file".into());
    }
    let mut input = vec![];
    file.by_ref()
        .take(8193)
        .read_to_end(&mut input)
        .map_err(|e| e.to_string())?;
    if input.len() > 8192 {
        return Err("The API key file exceeds 8192 bytes".into());
    }
    let input = String::from_utf8(input).map_err(|_| "The API key file must be UTF-8")?;
    let key = input.trim();
    if key.is_empty() || key.contains([',', '\n', '\r', '\0']) {
        return Err("The API key file must contain exactly one key".into());
    }
    Ok(key.to_owned())
}

/// Initialize the selected native authority when the data root is empty.
/// Shared with the desktop launcher's first-run path.
pub(crate) fn initialize_storage(
    project: &Path,
    environment: &envpolicy::Env,
) -> Result<(), String> {
    let backend = deployment_storage_backend(project, environment)?;
    if environment
        .get("TOFU_STORAGE_CONNECTION_FILE")
        .is_some_and(|path| !path.is_empty())
        || backend != "tofudb"
    {
        return Ok(());
    }
    let data = datapaths::runtime_base(project, environment).join("data");
    let authority = data.join("tofudb-authority");
    if tofudb_authority_has_data(&authority)
        || (authority.join("CONTROL").is_file() && authority.join("store-format.v1").is_file())
    {
        return Ok(());
    }
    if sqlite_authority_bytes(&data).is_some() {
        return Err("Existing SQLite data requires an explicit storage migration before TofuDB initialization".into());
    }
    let binary = managed_engine_destination(project, environment);
    let status = Command::new(&binary)
        .current_dir(project)
        .envs(environment)
        .arg("init")
        .arg("--data-dir")
        .arg(&authority)
        .status()
        .map_err(|error| format!("Could not run {}: {error}", binary.display()))?;
    if !status.success() {
        return Err(format!("Native storage initialization failed ({status})"));
    }
    Ok(())
}

fn lock_installation(project: &Path) -> Result<File, String> {
    let logs = project.join("logs");
    log_retention::ensure_private_log_directory(&logs).map_err(|error| error.to_string())?;
    let lock = File::options()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(logs.join(".native-install.lock"))
        .map_err(|error| error.to_string())?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(format!(
            "Cannot lock source installation: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(lock)
}

fn install_frontend(project: &Path, environment: &envpolicy::Env) -> Result<(), String> {
    if crate::frontend_artifact::validate(project, true).is_ok() {
        return Ok(());
    }
    if !project.join("node_modules").is_symlink() {
        let result = Command::new("npm")
            .current_dir(project)
            .arg("ci")
            .status()
            .map_err(|error| format!("Could not run npm: {error}"))?;
        if !result.success() {
            return Err(format!(
                "Locked frontend dependency installation failed ({result})"
            ));
        }
    }
    prepare::prepare_source_frontend_artifact(project, "source install", environment, false)
}

fn install(options: Options) -> Result<(), String> {
    let project = options
        .project
        .unwrap_or_else(|| crate::resolve_project_root(None));
    let project = fs::canonicalize(&project).map_err(|error| error.to_string())?;
    validate_checkout(&project)?;
    let _lock = lock_installation(&project)?;
    let dotenv = project.join(".env");
    let mut environment = match envpolicy::read_dotenv(&dotenv) {
        Ok(values) => values,
        Err(_) if !dotenv.exists() => envpolicy::Env::new(),
        Err(error) => return Err(error),
    };
    environment.extend(envpolicy::process_environment());
    let mut updates = envpolicy::Env::new();
    if let Some(port) = options.port {
        updates.insert("PORT".into(), port.to_string());
    }
    if let Some(file) = options.key_file.as_deref() {
        updates.insert("LLM_API_KEYS".into(), load_key(file)?);
    }
    environment.extend(updates.clone());
    install_frontend(&project, &environment)?;
    prepare::prepare_native_engine_artifact(&project, &environment, None)?;
    initialize_storage(&project, &environment)?;
    // Dev-host hardening (non-fatal): keep VS Code's fileWatcher away from
    // build/runtime trees even when the opened folder is $HOME, not this
    // checkout. See `vscode_settings` for the root-cause write-up.
    match vscode_settings::ensure_machine_settings(environment.get("HOME").map(Path::new), &project)
    {
        Ok(vscode_settings::Outcome::Created) => {
            eprintln!(
                "Prepared VS Code machine settings (~/.vscode-server/data/Machine/settings.json)"
            );
        }
        Ok(vscode_settings::Outcome::Updated { added }) => {
            eprintln!(
                "Added {added} entries to VS Code machine settings (~/.vscode-server/data/Machine/settings.json)"
            );
        }
        Ok(_) => {}
        Err(error) => {
            eprintln!("Warning: could not apply VS Code watcher exclusions: {error}");
        }
    }
    if !updates.is_empty() {
        envpolicy::update_dotenv_file(&dotenv, &updates, &[])?;
    }
    if options.no_launch {
        return Ok(());
    }

    let project = project.to_str().ok_or("Project directory must be UTF-8")?;
    let mut start = vec![
        "start".into(),
        "--project".into(),
        project.into(),
        "--ensure".into(),
        "--wait".into(),
        "120".into(),
    ];
    if let Some(port) = options.port {
        start.extend(["--".into(), "--port".into(), port.to_string()]);
    }
    if ctl::run(&start) != 0 {
        return Err("The native manager did not report a ready application".into());
    }
    let port = envpolicy::server_port(&[], &environment);
    let check = [
        "--runtime",
        "--project",
        project,
        "--port",
        &port.to_string(),
        "--wait",
        "15",
    ];
    if healthcheck::run(&check.map(str::to_owned)) != 0 {
        return Err("The native application failed its runtime health check".into());
    }
    Ok(())
}

pub(super) fn run(args: &[String]) -> i32 {
    if args.iter().any(|flag| flag == "-h" || flag == "--help") {
        println!("Usage: tofu install source [--project PATH] [--port N] [--api-key-file PATH] [--no-launch]");
        return 0;
    }
    let options = match Options::parse(args) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("{error}");
            return 2;
        }
    };
    match install(options) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("Source installation: {error}");
            1
        }
    }
}
