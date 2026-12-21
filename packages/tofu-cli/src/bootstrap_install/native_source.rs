//! Prepare an owned Rust source checkout and launch through the native manager.

use super::vscode_settings;
use crate::{ctl, healthcheck, prepare};
use std::fs::{self, File};
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tofu_manager::{
    datapaths, envpolicy, log_retention,
    native_engine::{
        inspect_tofudb_authority, managed_engine_destination, pinned_engine_digest,
        TofuDbAuthorityState,
    },
    resource_policy::{
        configured_storage_connection, deployment_storage_backend, sqlite_authority_bytes,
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
        || path.join("current").join("release-slot.json").is_file()
        || path.join(".tofu-prebuilt").is_file();
    let has_runtime = (path.join("VERSION").is_file()
        || path.join("current").join("VERSION").is_file())
        && (path
            .join("static")
            .join("vite")
            .join("manifest.json")
            .is_file()
            || path
                .join("current")
                .join("static")
                .join("vite")
                .join("manifest.json")
                .is_file())
        && (path.join("contracts").join("storage_v2.json").is_file()
            || path
                .join("current")
                .join("contracts")
                .join("storage_v2.json")
                .is_file());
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
        if !tofu_manager::win32::join_posix_rel(path, marker).is_file() {
            return Err(format!("{} is missing {marker}", path.display()));
        }
    }
    Ok(())
}

fn load_key(path: &Path) -> Result<String, String> {
    use std::io::Read;

    let mut opts = File::options();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NONBLOCK);
    let mut file = opts.open(path).map_err(|error| error.to_string())?;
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
    approved_engine_sha256: Option<&str>,
) -> Result<(), String> {
    let backend = deployment_storage_backend(project, environment)?;
    if backend != "tofudb" || configured_storage_connection(environment).is_some() {
        return Ok(());
    }
    let data = datapaths::runtime_base(project, environment).join("data");
    let authority = data.join("tofudb-authority");
    if matches!(
        inspect_tofudb_authority(&authority)?,
        TofuDbAuthorityState::Initialized
    ) {
        return Ok(());
    }
    if sqlite_authority_bytes(&data).is_some() {
        return Err("Existing SQLite data requires an explicit storage migration before TofuDB initialization".into());
    }
    let binary = managed_engine_destination(project, environment);
    if !binary.is_file() {
        return Err(format!(
            "Could not run {}: storage engine is missing or is not a regular file",
            binary.display()
        ));
    }
    let digest = pinned_engine_digest(&binary, environment).map_err(|error| {
        format!(
            "Storage initialization could not verify {}: {error}",
            binary.display()
        )
    })?;
    if approved_engine_sha256.is_some_and(|approved| approved != digest) {
        return Err(format!(
            "Storage engine {} changed after preparation.",
            binary.display()
        ));
    }
    let mut command = Command::new(&binary);
    command
        .stdin(Stdio::null())
        .current_dir(project)
        .envs(environment)
        .arg("init")
        .arg("--data-dir")
        .arg(&authority);
    tofu_manager::win32::configure_background_command(&mut command);
    let output = command
        .output()
        .map_err(|error| format!("Could not run {}: {error}", binary.display()))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        let detail = detail.trim();
        return Err(if detail.is_empty() {
            format!("Native storage initialization failed ({})", output.status)
        } else {
            format!(
                "Native storage initialization failed ({}): {detail}",
                output.status
            )
        });
    }
    if !matches!(
        inspect_tofudb_authority(&authority)?,
        TofuDbAuthorityState::Initialized
    ) {
        return Err(format!(
            "Native storage initialization did not create CONTROL in {}",
            authority.display()
        ));
    }
    Ok(())
}

fn lock_installation(project: &Path) -> Result<File, String> {
    let logs = project.join("logs");
    log_retention::ensure_private_log_directory(&logs).map_err(|error| error.to_string())?;
    let lock_path = logs.join(".native-install.lock");
    #[cfg(unix)]
    {
        let lock = File::options()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&lock_path)
            .map_err(|error| error.to_string())?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(format!(
                "Cannot lock source installation: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(lock)
    }
    #[cfg(not(unix))]
    {
        if let Ok(meta) = fs::symlink_metadata(&lock_path) {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err("Installation lock path must be a regular file".into());
            }
        }
        let lock = File::options()
            .create(true)
            .append(true)
            .open(&lock_path)
            .map_err(|error| error.to_string())?;
        #[cfg(windows)]
        tofu_manager::win32::lock_file(&lock, true, false)
            .map_err(|error| format!("Cannot lock source installation: {error}"))?;
        Ok(lock)
    }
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
    let project = fs::canonicalize(&project)
        .map(tofu_manager::win32::normalize_path)
        .map_err(|error| error.to_string())?;
    validate_checkout(&project)?;
    let _lock = lock_installation(&project)?;
    let dotenv = project.join(".env");
    let project_env_before = match envpolicy::read_dotenv(&dotenv) {
        Ok(values) => values,
        Err(_) if !dotenv.exists() => envpolicy::Env::new(),
        Err(error) => return Err(error),
    };
    let mut install_environment = project_env_before.clone();
    install_environment.extend(envpolicy::process_environment());
    let mut updates = envpolicy::Env::new();
    if let Some(port) = options.port {
        updates.insert("PORT".into(), port.to_string());
    }
    if let Some(file) = options.key_file.as_deref() {
        updates.insert("LLM_API_KEYS".into(), load_key(file)?);
    }
    install_environment.extend(updates.clone());
    install_frontend(&project, &install_environment)?;

    // Use the same forwarded overrides and project settings as `ctl start`.
    let mut forwarded = ctl::collect_forwarded_server_env(&project);
    forwarded.extend(updates.clone());
    let manager_values = envpolicy::Env::from([(
        "TOFU_PROJECT_PATH".into(),
        project.to_string_lossy().into_owned(),
    )]);
    let mut launch_environment =
        tofu_manager::resource_policy::compose(&project, &forwarded, &manager_values).environment;
    let storage_binding = if options.no_launch {
        None
    } else {
        Some(tofu_manager::manager::bind_install_storage(
            &project,
            &mut launch_environment,
        )?)
    };
    let approved_engine_sha256 =
        prepare::prepare_native_engine_artifact(&project, &launch_environment, None)?;
    if approved_engine_sha256.is_some() {
        let project_env_after = envpolicy::read_dotenv(&dotenv)?;
        tofu_manager::preparation::adopt_prepared_engine_settings(
            &mut launch_environment,
            &project_env_before,
            &project_env_after,
        );
    }
    initialize_storage(
        &project,
        &launch_environment,
        approved_engine_sha256.as_deref(),
    )?;
    // Dev-host hardening (non-fatal): keep VS Code's fileWatcher away from
    // build/runtime trees even when the opened folder is $HOME, not this
    // checkout. See `vscode_settings` for the root-cause write-up.
    match vscode_settings::ensure_machine_settings(
        install_environment.get("HOME").map(Path::new),
        &project,
    ) {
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
    let Some(binding) = storage_binding else {
        return Ok(());
    };

    let worker = ctl::start_source_installation(&project, options.port, &binding)?;
    if healthcheck::check_installed_worker(&project, worker) != 0 {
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

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tofu-native-source-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        if dir.exists() {
            fs::remove_dir_all(&dir).expect("clean prior scratch dir");
        }
        fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_owned()).collect()
    }

    fn write_marker(root: &Path, relative: &str) {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create marker parent");
        }
        fs::write(&path, "fixture").expect("write marker");
    }

    #[test]
    fn options_parse_accepts_valid_flags_and_rejects_bad_inputs_with_exact_messages() {
        let parsed = Options::parse(&s(&[
            "--project",
            "/srv/tofu",
            "--port",
            "16000",
            "--api-key-file",
            "/run/key",
            "--no-launch",
        ]))
        .expect("valid flags parse");
        assert_eq!(parsed.project, Some(PathBuf::from("/srv/tofu")));
        assert_eq!(parsed.port, Some(16000));
        assert_eq!(parsed.key_file, Some(PathBuf::from("/run/key")));
        assert!(parsed.no_launch);

        assert_eq!(
            Options::parse(&s(&["--project"])).err().as_deref(),
            Some("--project requires a directory")
        );
        assert_eq!(
            Options::parse(&s(&["--port"])).err().as_deref(),
            Some("--port requires a number")
        );
        assert_eq!(
            Options::parse(&s(&["--port", "0"])).err().as_deref(),
            Some("Invalid port")
        );
        assert_eq!(
            Options::parse(&s(&["--port", "70000"])).err().as_deref(),
            Some("Invalid port")
        );
        assert_eq!(
            Options::parse(&s(&["--api-key-file"])).err().as_deref(),
            Some("--api-key-file requires a file")
        );
        assert_eq!(
            Options::parse(&s(&["--bogus"])).err().as_deref(),
            Some("Unknown source installation option: --bogus")
        );
    }

    #[test]
    fn validate_checkout_accepts_complete_source_or_packaged_release_and_names_missing_marker() {
        let source = scratch("checkout-source");
        let markers = [
            "Cargo.lock",
            "packages/tofu-cli/Cargo.toml",
            "packages/tofu-server/Cargo.toml",
            "packages/tofu-core-rs/Cargo.toml",
            "contracts/storage_v2.json",
        ];
        for (idx, marker) in markers.iter().enumerate() {
            let err = validate_checkout(&source).unwrap_err();
            assert!(
                err.contains(marker),
                "step {idx}: expected missing marker {marker} in error: {err}"
            );
            write_marker(&source, marker);
        }
        assert_eq!(validate_checkout(&source), Ok(()));
        assert!(!is_packaged_release(&source));

        let release = scratch("checkout-release");
        write_marker(&release, "current/release-slot.json");
        write_marker(&release, "current/VERSION");
        write_marker(&release, "current/static/vite/manifest.json");
        assert!(!is_packaged_release(&release));
        write_marker(&release, "current/contracts/storage_v2.json");
        assert!(is_packaged_release(&release));
        assert_eq!(validate_checkout(&release), Ok(()));

        fs::remove_dir_all(&source).expect("remove source dir");
        fs::remove_dir_all(&release).expect("remove release dir");
    }

    #[test]
    fn load_key_trims_single_key_and_rejects_invalid_shapes_and_non_files() {
        let dir = scratch("load-key");
        let valid = dir.join("valid.key");
        fs::write(&valid, "  sk-test-key-12345  \n").expect("write valid key");
        assert_eq!(
            load_key(&valid).expect("valid key loads"),
            "sk-test-key-12345"
        );

        let empty = dir.join("empty.key");
        fs::write(&empty, "   \n").expect("write empty key");
        assert_eq!(
            load_key(&empty).unwrap_err(),
            "The API key file must contain exactly one key"
        );

        let multi = dir.join("multi.key");
        fs::write(&multi, "sk-one,sk-two").expect("write multi key");
        assert_eq!(
            load_key(&multi).unwrap_err(),
            "The API key file must contain exactly one key"
        );

        let multiline = dir.join("multiline.key");
        fs::write(&multiline, "sk-one\nsk-two").expect("write multiline key");
        assert_eq!(
            load_key(&multiline).unwrap_err(),
            "The API key file must contain exactly one key"
        );

        let oversized = dir.join("oversized.key");
        fs::write(&oversized, "a".repeat(8193)).expect("write oversized key");
        assert_eq!(
            load_key(&oversized).unwrap_err(),
            "The API key file exceeds 8192 bytes"
        );

        let bad_utf8 = dir.join("bad-utf8.key");
        fs::write(&bad_utf8, [0xff, 0xfe, 0x00]).expect("write bad utf8");
        assert_eq!(
            load_key(&bad_utf8).unwrap_err(),
            "The API key file must be UTF-8"
        );

        assert_eq!(
            load_key(&dir).unwrap_err(),
            "The API key must be stored in a regular file"
        );

        fs::remove_dir_all(&dir).expect("remove dir");
    }

    #[test]
    fn initialize_storage_guards_sqlite_migration_and_executes_managed_engine_init() {
        let dir = scratch("init-storage");
        let mut env = envpolicy::Env::new();
        env.insert("TOFU_DATA_LAYOUT".into(), "intree".into());

        // External connection file skips initialization completely.
        let mut external_env = env.clone();
        external_env.insert(
            "TOFU_STORAGE_CONNECTION_FILE".into(),
            dir.join("conn.json").to_string_lossy().into_owned(),
        );
        assert_eq!(initialize_storage(&dir, &external_env, None), Ok(()));

        // Existing SQLite database selects sqlite implicitly (skipping TofuDB init),
        // and refuses automatic TofuDB initialization when TofuDB is explicitly requested.
        let data_dir = dir.join("data");
        fs::create_dir_all(&data_dir).expect("create data dir");
        fs::write(data_dir.join("tofu.db"), b"sqlite-placeholder").expect("write tofu.db");
        assert_eq!(initialize_storage(&dir, &env, None), Ok(()));
        let mut explicit_tofudb_env = env.clone();
        explicit_tofudb_env.insert("TOFU_PERSONAL_STORAGE_BACKEND".into(), "tofudb".into());
        let migration_err = initialize_storage(&dir, &explicit_tofudb_env, None).unwrap_err();
        assert_eq!(
            migration_err,
            "Existing SQLite data requires an explicit storage migration before TofuDB initialization"
        );
        fs::remove_file(data_dir.join("tofu.db")).expect("remove tofu.db");

        // Missing TOFUDB_BIN fails closed naming the missing binary.
        let missing_bin = dir.join("missing-tofu-db");
        env.insert(
            "TOFUDB_BIN".into(),
            missing_bin.to_string_lossy().into_owned(),
        );
        let missing_err = initialize_storage(&dir, &env, None).unwrap_err();
        assert!(
            missing_err.starts_with(&format!("Could not run {}:", missing_bin.display())),
            "unexpected error: {missing_err}"
        );

        // Failing engine binary fails closed with exit status.
        #[cfg(unix)]
        {
            let failing_bin = dir.join("failing-tofu-db");
            fs::write(&failing_bin, "#!/bin/sh\nexit 7\n").expect("write failing bin");
            fs::set_permissions(&failing_bin, fs::Permissions::from_mode(0o700))
                .expect("chmod failing bin");
            env.insert(
                "TOFUDB_BIN".into(),
                failing_bin.to_string_lossy().into_owned(),
            );
            let fail_err = initialize_storage(&dir, &env, None).unwrap_err();
            assert!(
                fail_err.starts_with("Native storage initialization failed ("),
                "unexpected failure error: {fail_err}"
            );

            // Succeeding engine binary receives `init --data-dir <authority>` and creates authority markers.
            let args_log = dir.join("init-args.txt");
            let ok_bin = dir.join("ok-tofu-db");
            fs::write(
                &ok_bin,
                format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nmkdir -p \"$3\"\nprintf control > \"$3/CONTROL\"\n: > \"$3/store-format.v1\"\nexit 0\n",
                    args_log.display()
                ),
            )
            .expect("write ok bin");
            fs::set_permissions(&ok_bin, fs::Permissions::from_mode(0o700)).expect("chmod ok bin");
            env.insert("TOFUDB_BIN".into(), ok_bin.to_string_lossy().into_owned());
            assert_eq!(initialize_storage(&dir, &env, None), Ok(()));
            let recorded = fs::read_to_string(&args_log).expect("read init args");
            assert_eq!(
                recorded.lines().collect::<Vec<_>>(),
                vec![
                    "init",
                    "--data-dir",
                    data_dir.join("tofudb-authority").to_string_lossy().as_ref()
                ]
            );

            // An initialized authority keeps the same CONTROL across repeat installs.
            env.insert(
                "TOFUDB_BIN".into(),
                failing_bin.to_string_lossy().into_owned(),
            );
            assert_eq!(initialize_storage(&dir, &env, None), Ok(()));
        }

        fs::remove_dir_all(&dir).expect("remove dir");
    }

    #[cfg(unix)]
    #[test]
    fn initialize_storage_refuses_missing_selected_engine_even_if_a_default_exists() {
        let dir = scratch("init-explicit-engine");
        let fallback = dir.join("bin/tofu-db");
        fs::create_dir(fallback.parent().unwrap()).unwrap();
        fs::write(&fallback, "#!/bin/sh\nmkdir -p \"$3\"\n").unwrap();
        fs::set_permissions(&fallback, fs::Permissions::from_mode(0o700)).unwrap();
        let configured = dir.join("missing-engine");
        let env = envpolicy::Env::from([
            ("TOFU_DATA_LAYOUT".into(), "intree".into()),
            (
                "TOFUDB_BIN".into(),
                configured.to_string_lossy().into_owned(),
            ),
        ]);

        let result = initialize_storage(&dir, &env, None);
        assert!(!dir.join("data/tofudb-authority").exists());
        assert!(result
            .unwrap_err()
            .contains(configured.to_string_lossy().as_ref()));
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn initialize_storage_checks_the_engine_pin_before_writing_authority() {
        let dir = scratch("init-engine-digest");
        let binary = dir.join("tofu-db");
        fs::write(
            &binary,
            "#!/bin/sh\nmkdir -p \"$3\"\nprintf control > \"$3/CONTROL\"\n",
        )
        .unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        let mut env = envpolicy::Env::from([
            ("TOFU_DATA_LAYOUT".into(), "intree".into()),
            ("TOFUDB_BIN".into(), binary.to_string_lossy().into_owned()),
            ("TOFUDB_EXPECTED_SHA256".into(), "0".repeat(64)),
        ]);

        let result = initialize_storage(&dir, &env, None);
        assert!(!dir.join("data/tofudb-authority").exists());
        assert!(result
            .unwrap_err()
            .contains("does not match its SHA-256 pin"));
        let digest = tofu_manager::certification::sha256_file(&binary).unwrap();
        env.insert("TOFUDB_EXPECTED_SHA256".into(), digest.clone());
        let result = initialize_storage(&dir, &env, Some(&"0".repeat(64)));
        assert!(result.unwrap_err().contains("changed after preparation"));
        assert!(!dir.join("data/tofudb-authority").exists());
        initialize_storage(&dir, &env, Some(&digest)).unwrap();
        assert!(dir.join("data/tofudb-authority").is_dir());
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn initialize_storage_requires_control_after_a_successful_engine_exit() {
        let dir = scratch("init-without-control");
        let binary = dir.join("tofu-db");
        fs::write(&binary, "#!/bin/sh\nmkdir -p \"$3\"\n").unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        let env = envpolicy::Env::from([
            ("TOFU_DATA_LAYOUT".into(), "intree".into()),
            ("TOFUDB_BIN".into(), binary.to_string_lossy().into_owned()),
        ]);
        let result = initialize_storage(&dir, &env, None);
        assert!(result.unwrap_err().contains("did not create CONTROL"));
        assert!(dir.join("data/tofudb-authority").is_dir());
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn lock_installation_enforces_private_permissions_and_refuses_symlinks() {
        let dir = scratch("lock");
        let lock = lock_installation(&dir).expect("acquire install lock");
        let logs_mode = fs::metadata(dir.join("logs")).expect("logs meta").mode() & 0o777;
        let lock_mode = fs::metadata(dir.join("logs/.native-install.lock"))
            .expect("lock meta")
            .mode()
            & 0o777;
        assert_eq!(logs_mode, 0o700);
        assert_eq!(lock_mode, 0o600);
        drop(lock);

        // Replace lock file with a symlink -> O_NOFOLLOW must refuse it.
        let decoy = dir.join("decoy");
        fs::write(&decoy, "").expect("write decoy");
        let lock_path = dir.join("logs/.native-install.lock");
        fs::remove_file(&lock_path).expect("remove regular lock");
        symlink(&decoy, &lock_path).expect("create symlink lock");
        let err = lock_installation(&dir).unwrap_err();
        assert!(
            err.to_lowercase().contains("too many")
                || err.to_lowercase().contains("symlink")
                || err.contains("os error 40"),
            "expected ELOOP symlink refusal, got: {err}"
        );

        fs::remove_dir_all(&dir).expect("remove dir");
    }

    #[test]
    fn run_returns_expected_exit_codes_for_help_bad_flags_and_invalid_checkout() {
        assert_eq!(run(&s(&["--help"])), 0);
        assert_eq!(run(&s(&["-h"])), 0);
        assert_eq!(run(&s(&["--bogus"])), 2);
        let empty = scratch("run-empty-checkout");
        let empty_str = empty.to_string_lossy().into_owned();
        assert_eq!(run(&s(&["--project", &empty_str, "--no-launch"])), 1);
        fs::remove_dir_all(&empty).expect("remove empty dir");
    }
}
