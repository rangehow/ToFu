//! Process entry point (`lib/storage_authority_sql/__main__.py` and
//! `lib/storage_authority_sql/cli.py`): the same environment, project lease,
//! stdout startup envelope, stdin/PPID ownership channel, and offline SQLite
//! maintenance commands as the Python Sidecar.
//!
//! Commands:
//! - `tofu-sql-authority [serve] [--root <project_root>]`
//! - `tofu-sql-authority unported`
//! - `tofu-sql-authority status [--root <project_root>] [--json]`
//! - `tofu-sql-authority preflight [--root <project_root>] [--json]`
//! - `tofu-sql-authority backup [--root <project_root>] [--json]`
//! - `tofu-sql-authority baseline [--root <project_root>] [--json]`
//! - `tofu-sql-authority integrity-check [--root <project_root>] [--json]`
//! - `tofu-sql-authority restore --backup <path> --confirm [--root <project_root>] [--json]`
//! - `tofu-sql-authority retire-fastpath --confirm [--root <project_root>] [--json]`
//! - `tofu-sql-authority integration-status --root <path> --user-id <n> [--data-dir <path>] [--project-root <path>] [--json]`

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tofu_sql_authority::backend::{Backend, Config};
use tofu_sql_authority::error::StorageError;
use tofu_sql_authority::lease::ProjectLease;
use tofu_sql_authority::maintenance;
use tofu_sql_authority::server::{Server, PROTOCOL_VERSION};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn request_stop(_signal: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Serve {
        root: Option<PathBuf>,
    },
    Unported,
    Status {
        root: Option<PathBuf>,
        json_output: bool,
    },
    Preflight {
        root: Option<PathBuf>,
        json_output: bool,
    },
    Backup {
        root: Option<PathBuf>,
        json_output: bool,
    },
    Baseline {
        root: Option<PathBuf>,
        json_output: bool,
    },
    IntegrityCheck {
        root: Option<PathBuf>,
        json_output: bool,
    },
    Restore {
        root: Option<PathBuf>,
        backup: PathBuf,
        json_output: bool,
    },
    RetireFastpath {
        root: Option<PathBuf>,
        json_output: bool,
    },
    IntegrationStatus {
        root: Option<PathBuf>,
        data_dir: Option<PathBuf>,
        project_root: Option<String>,
        user_id: i64,
        json_output: bool,
    },
}

fn parse_root_flag(items: &[String], index: &mut usize) -> Result<Option<PathBuf>, String> {
    let arg = items[*index].as_str();
    if arg == "--root" {
        *index += 1;
        let Some(value) = items.get(*index) else {
            return Err("--root requires a path".into());
        };
        if value.trim().is_empty() {
            return Err("--root requires a non-empty path".into());
        }
        *index += 1;
        return Ok(Some(PathBuf::from(value)));
    }
    if let Some(value) = arg.strip_prefix("--root=") {
        if value.trim().is_empty() {
            return Err("--root requires a non-empty path".into());
        }
        *index += 1;
        return Ok(Some(PathBuf::from(value)));
    }
    Ok(None)
}

fn parse_simple_maintenance_args(items: &[String]) -> Result<(Option<PathBuf>, bool), String> {
    let mut root = None;
    let mut json_output = false;
    let mut index = 1usize;
    while index < items.len() {
        if let Some(parsed_root) = parse_root_flag(items, &mut index)? {
            root = Some(parsed_root);
            continue;
        }
        match items[index].as_str() {
            "--json" => {
                json_output = true;
                index += 1;
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    Ok((root, json_output))
}

fn parse_args<I, S>(args: I) -> Result<Command, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let items: Vec<String> = args.into_iter().map(|item| item.as_ref().to_owned()).collect();
    if items.is_empty() {
        return Ok(Command::Serve { root: None });
    }
    match items[0].as_str() {
        "unported" => {
            if items.len() > 1 {
                return Err(format!("unexpected argument {:?} for unported", items[1]));
            }
            return Ok(Command::Unported);
        }
        "status" => {
            let (root, json_output) = parse_simple_maintenance_args(&items)?;
            return Ok(Command::Status { root, json_output });
        }
        "preflight" => {
            let (root, json_output) = parse_simple_maintenance_args(&items)?;
            return Ok(Command::Preflight { root, json_output });
        }
        "backup" => {
            let (root, json_output) = parse_simple_maintenance_args(&items)?;
            return Ok(Command::Backup { root, json_output });
        }
        "baseline" => {
            let (root, json_output) = parse_simple_maintenance_args(&items)?;
            return Ok(Command::Baseline { root, json_output });
        }
        "integrity-check" => {
            let (root, json_output) = parse_simple_maintenance_args(&items)?;
            return Ok(Command::IntegrityCheck { root, json_output });
        }
        "restore" => {
            let mut root = None;
            let mut backup: Option<PathBuf> = None;
            let mut confirm = false;
            let mut json_output = false;
            let mut index = 1usize;
            while index < items.len() {
                if let Some(parsed_root) = parse_root_flag(&items, &mut index)? {
                    root = Some(parsed_root);
                    continue;
                }
                let arg = items[index].as_str();
                if arg == "--backup" {
                    index += 1;
                    let Some(value) = items.get(index) else {
                        return Err("--backup requires a path".into());
                    };
                    if value.trim().is_empty() {
                        return Err("--backup requires a non-empty path".into());
                    }
                    backup = Some(PathBuf::from(value));
                    index += 1;
                } else if let Some(value) = arg.strip_prefix("--backup=") {
                    if value.trim().is_empty() {
                        return Err("--backup requires a non-empty path".into());
                    }
                    backup = Some(PathBuf::from(value));
                    index += 1;
                } else if arg == "--confirm" {
                    confirm = true;
                    index += 1;
                } else if arg == "--json" {
                    json_output = true;
                    index += 1;
                } else {
                    return Err(format!("unknown argument {arg:?}"));
                }
            }
            let Some(backup) = backup else {
                return Err("restore requires --backup PATH".into());
            };
            if !confirm {
                return Err("restore requires --confirm".into());
            }
            return Ok(Command::Restore { root, backup, json_output });
        }
        "retire-fastpath" => {
            let mut root = None;
            let mut confirm = false;
            let mut json_output = false;
            let mut index = 1usize;
            while index < items.len() {
                if let Some(parsed_root) = parse_root_flag(&items, &mut index)? {
                    root = Some(parsed_root);
                    continue;
                }
                match items[index].as_str() {
                    "--confirm" => {
                        confirm = true;
                        index += 1;
                    }
                    "--json" => {
                        json_output = true;
                        index += 1;
                    }
                    other => return Err(format!("unknown argument {other:?}")),
                }
            }
            if !confirm {
                return Err("retire-fastpath requires --confirm".into());
            }
            return Ok(Command::RetireFastpath { root, json_output });
        }
        "integration-status" => {
            let mut root = None;
            let mut data_dir: Option<PathBuf> = None;
            let mut project_root: Option<String> = None;
            let mut user_id: Option<i64> = None;
            let mut json_output = false;
            let mut index = 1usize;
            while index < items.len() {
                if let Some(parsed_root) = parse_root_flag(&items, &mut index)? {
                    root = Some(parsed_root);
                    continue;
                }
                let arg = items[index].as_str();
                if arg == "--data-dir" {
                    index += 1;
                    let Some(value) = items.get(index) else {
                        return Err("--data-dir requires a path".into());
                    };
                    if value.trim().is_empty() {
                        return Err("--data-dir requires a non-empty path".into());
                    }
                    data_dir = Some(PathBuf::from(value));
                    index += 1;
                } else if let Some(value) = arg.strip_prefix("--data-dir=") {
                    if value.trim().is_empty() {
                        return Err("--data-dir requires a non-empty path".into());
                    }
                    data_dir = Some(PathBuf::from(value));
                    index += 1;
                } else if arg == "--project-root" {
                    index += 1;
                    let Some(value) = items.get(index) else {
                        return Err("--project-root requires a path".into());
                    };
                    if value.trim().is_empty() {
                        return Err("--project-root requires a non-empty path".into());
                    }
                    project_root = Some(value.clone());
                    index += 1;
                } else if let Some(value) = arg.strip_prefix("--project-root=") {
                    if value.trim().is_empty() {
                        return Err("--project-root requires a non-empty path".into());
                    }
                    project_root = Some(value.to_owned());
                    index += 1;
                } else if arg == "--user-id" {
                    index += 1;
                    let Some(value) = items.get(index) else {
                        return Err("--user-id requires an integer".into());
                    };
                    let parsed = value.trim().parse::<i64>().map_err(|_| "--user-id must be a positive integer")?;
                    if parsed < 1 {
                        return Err("--user-id must be a positive integer".into());
                    }
                    user_id = Some(parsed);
                    index += 1;
                } else if let Some(value) = arg.strip_prefix("--user-id=") {
                    let parsed = value.trim().parse::<i64>().map_err(|_| "--user-id must be a positive integer")?;
                    if parsed < 1 {
                        return Err("--user-id must be a positive integer".into());
                    }
                    user_id = Some(parsed);
                    index += 1;
                } else if arg == "--json" {
                    json_output = true;
                    index += 1;
                } else {
                    return Err(format!("unknown argument {arg:?}"));
                }
            }
            let Some(user_id) = user_id else {
                return Err("integration-status requires --user-id N".into());
            };
            return Ok(Command::IntegrationStatus { root, data_dir, project_root, user_id, json_output });
        }
        _ => {}
    }

    let mut index = 0usize;
    match items[0].as_str() {
        "serve" => index = 1,
        other if other == "--root" || other.starts_with("--root=") => {}
        other => {
            return Err(format!(
                "unknown command {other:?}; expected serve, unported, status, preflight, \
                 backup, baseline, integrity-check, restore, retire-fastpath, or integration-status"
            ));
        }
    }
    let mut root: Option<PathBuf> = None;
    while index < items.len() {
        if let Some(parsed_root) = parse_root_flag(&items, &mut index)? {
            root = Some(parsed_root);
        } else {
            return Err(format!("unknown argument {:?}", items[index]));
        }
    }
    Ok(Command::Serve { root })
}

fn startup_error(code: &str, diagnostic: &str) {
    let line = json!({
        "type": "storage.error",
        "protocol": PROTOCOL_VERSION,
        "code": code.chars().take(80).collect::<String>(),
        "diagnostic": diagnostic.chars().take(500).collect::<String>(),
    });
    let mut stdout = std::io::stdout();
    let _ = writeln!(stdout, "{line}");
    let _ = stdout.flush();
}

struct Environment {
    data_dir: PathBuf,
    token: String,
    parent_pid: Option<i32>,
}

fn resolve_requested_root(cli_root: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(root) = cli_root {
        return Ok(root);
    }
    let allow_override = std::env::var("TOFU_STORAGE_ALLOW_PROJECT_OVERRIDE").as_deref() == Ok("1");
    let env_root = std::env::var("TOFU_STORAGE_PROJECT_ROOT").unwrap_or_default();
    let env_root = env_root.trim();
    if !env_root.is_empty() {
        if !allow_override {
            return Err("project-root override requires explicit test authority".into());
        }
        return Ok(PathBuf::from(env_root));
    }
    Err("the Rust SQL authority requires --root or TOFU_STORAGE_PROJECT_ROOT".into())
}

fn environment(cli_root: Option<PathBuf>) -> Result<Environment, String> {
    let allow_override = std::env::var("TOFU_STORAGE_ALLOW_PROJECT_OVERRIDE").as_deref() == Ok("1");
    let backend = std::env::var("TOFU_STORAGE_TEST_BACKEND").unwrap_or_default().trim().to_lowercase();
    if !backend.is_empty() {
        if !allow_override {
            return Err("TOFU_STORAGE_TEST_BACKEND requires explicit test authority".into());
        }
        if backend != "sqlite" {
            return Err("the Rust SQL authority serves only the SQLite backend".into());
        }
    }
    if !std::env::var("TOFU_STORAGE_CONNECTION_FILE").unwrap_or_default().trim().is_empty() {
        return Err("connection-file mode is not ported to the Rust SQL authority".into());
    }
    let _ = tofu_sql_authority::native_checkpoint::NativeCheckpointConfiguration::from_environment()?;
    let token = std::env::var("TOFU_STORAGE_TOKEN").unwrap_or_default();
    if token.len() < 32 {
        return Err("TOFU_STORAGE_TOKEN is missing or too short".into());
    }
    let env_root = std::env::var("TOFU_STORAGE_PROJECT_ROOT").unwrap_or_default();
    let env_root = env_root.trim();
    let requested_root = if !env_root.is_empty() {
        if !allow_override {
            return Err("project-root override requires explicit test authority".into());
        }
        PathBuf::from(env_root)
    } else if let Some(root) = cli_root {
        root
    } else {
        return Err("the Rust SQL authority requires --root or TOFU_STORAGE_PROJECT_ROOT".into());
    };
    std::fs::create_dir_all(&requested_root).map_err(|error| format!("project root: {error}"))?;
    let project_root = std::fs::canonicalize(&requested_root).map_err(|error| format!("project root: {error}"))?;
    let data_dir = project_root.join("data");
    std::fs::create_dir_all(&data_dir).map_err(|error| format!("data dir: {error}"))?;
    std::fs::create_dir_all(project_root.join("logs")).map_err(|error| format!("logs dir: {error}"))?;
    let parent_pid = match std::env::var("TOFU_STORAGE_PARENT_PID").unwrap_or_default().trim() {
        "" => None,
        raw => match raw.parse::<i32>() {
            Ok(pid) if pid > 1 => Some(pid),
            _ => return Err("invalid TOFU_STORAGE_PARENT_PID".into()),
        },
    };
    Ok(Environment { data_dir, token, parent_pid })
}

fn watch_parent(parent_pid: i32) {
    std::thread::Builder::new()
        .name("storage-parent-watch".into())
        .spawn(move || {
            let mut stdin = std::io::stdin();
            let mut byte = [0u8; 1];
            // EOF on the ownership pipe covers parent death and exec.
            loop {
                match stdin.read(&mut byte) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => continue,
                }
            }
            STOP.store(true, Ordering::SeqCst);
        })
        .expect("parent watch thread");
    std::thread::Builder::new()
        .name("storage-ppid-watch".into())
        .spawn(move || loop {
            if unsafe { libc::getppid() } != parent_pid {
                STOP.store(true, Ordering::SeqCst);
                return;
            }
            std::thread::sleep(Duration::from_millis(250));
        })
        .expect("ppid watch thread");
}

fn serve(cli_root: Option<PathBuf>) -> i32 {
    let environment = match environment(cli_root) {
        Ok(environment) => environment,
        Err(diagnostic) => {
            startup_error("database_unavailable", &diagnostic);
            return 2;
        }
    };
    let mut lease = match ProjectLease::acquire(&environment.data_dir, environment.parent_pid) {
        Ok(lease) => lease,
        Err(error) => {
            startup_error(&error.code, &error.message);
            return 2;
        }
    };
    let config = match Config::from_environment(environment.data_dir.clone()) {
        Ok(config) => config,
        Err(diagnostic) => {
            startup_error("database_unavailable", &diagnostic);
            return 2;
        }
    };
    let backend = match Backend::start(config) {
        Ok(backend) => Arc::new(backend),
        Err(error) => {
            startup_error(&error.code, &error.message);
            return 2;
        }
    };
    lease.publish_storage_locator(backend.diagnostic_locator());
    let listener = match Server::bind() {
        Ok(listener) => listener,
        Err(error) => {
            startup_error("database_unavailable", &format!("bind failed: {error}"));
            return 2;
        }
    };
    let port = listener.local_addr().map(|address| address.port()).unwrap_or(0);
    unsafe {
        libc::signal(libc::SIGTERM, request_stop as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, request_stop as *const () as libc::sighandler_t);
    }
    if let Some(parent) = environment.parent_pid {
        watch_parent(parent);
        if unsafe { libc::getppid() } != parent {
            startup_error("database_unavailable", "Storage supervisor exited during startup");
            return 2;
        }
    }
    let server = Server::new(Arc::clone(&backend), environment.token, false);
    let accept_server = Arc::clone(&server);
    std::thread::Builder::new()
        .name("storage-accept".into())
        .spawn(move || accept_server.serve(listener))
        .expect("accept thread");
    let ready = json!({"type": "storage.ready", "protocol": PROTOCOL_VERSION, "port": port, "backend": "sqlite"});
    let mut stdout = std::io::stdout();
    let _ = writeln!(stdout, "{ready}");
    let _ = stdout.flush();
    while !STOP.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(200));
    }
    server.stop();
    backend.close();
    lease.release();
    0
}

fn emit_maintenance_result(outcome: Result<Value, StorageError>, _json_output: bool) -> i32 {
    match outcome {
        Ok(value) => {
            let encoded = tofu_sql_authority::json::dumps_sorted(&value);
            let mut stdout = std::io::stdout();
            let _ = stdout.write_all(&encoded);
            let _ = stdout.write_all(b"\n");
            let _ = stdout.flush();
            0
        }
        Err(error) => {
            let error_name = if error.code == "database_not_found" { "FileNotFoundError" } else { "RuntimeError" };
            let encoded = tofu_sql_authority::json::dumps_sorted(&json!({
                "ok": false,
                "error": error_name,
                "message": error.message,
            }));
            let mut stderr = std::io::stderr();
            let _ = stderr.write_all(&encoded);
            let _ = stderr.write_all(b"\n");
            let _ = stderr.flush();
            2
        }
    }
}

fn run_maintenance<F>(cli_root: Option<PathBuf>, json_output: bool, action: F) -> i32
where
    F: FnOnce(&PathBuf) -> Result<Value, StorageError>,
{
    let root = match resolve_requested_root(cli_root) {
        Ok(root) => root,
        Err(diagnostic) => {
            return emit_maintenance_result(Err(StorageError::new("database_unavailable", diagnostic)), json_output);
        }
    };
    emit_maintenance_result(action(&root), json_output)
}

fn main() {
    let command = match parse_args(std::env::args().skip(1)) {
        Ok(command) => command,
        Err(diagnostic) => {
            eprintln!("{diagnostic}");
            std::process::exit(2);
        }
    };
    let code = match command {
        Command::Serve { root } => serve(root),
        Command::Unported => {
            for name in tofu_sql_authority::ops::unported_operations() {
                println!("{name}");
            }
            0
        }
        Command::Status { root, json_output } => run_maintenance(root, json_output, |r| maintenance::status(r)),
        Command::Preflight { root, json_output } => run_maintenance(root, json_output, |r| maintenance::preflight(r)),
        Command::Backup { root, json_output } => run_maintenance(root, json_output, |r| maintenance::backup(r)),
        Command::Baseline { root, json_output } => run_maintenance(root, json_output, |r| maintenance::baseline(r)),
        Command::IntegrityCheck { root, json_output } => {
            run_maintenance(root, json_output, |r| maintenance::integrity_check(r))
        }
        Command::Restore { root, backup, json_output } => {
            run_maintenance(root, json_output, |r| maintenance::restore(r, &backup))
        }
        Command::RetireFastpath { root, json_output } => {
            run_maintenance(root, json_output, |r| maintenance::retire_fastpath(r))
        }
        Command::IntegrationStatus { root, data_dir, project_root, user_id, json_output } => {
            let resolved = match data_dir {
                Some(data_dir) => {
                    let query_project = project_root
                        .or_else(|| root.map(|path| path.to_string_lossy().into_owned()))
                        .ok_or_else(|| {
                            StorageError::protocol(
                                "integration-status with --data-dir requires --project-root or --root",
                            )
                        });
                    query_project.map(|project| (data_dir, project))
                }
                None => resolve_requested_root(root)
                    .map_err(|diagnostic| StorageError::new("database_unavailable", diagnostic))
                    .map(|authority_root| {
                        let query_project =
                            project_root.unwrap_or_else(|| authority_root.to_string_lossy().into_owned());
                        (authority_root.join("data"), query_project)
                    }),
            };
            let outcome = resolved.and_then(|(data_dir, query_project)| {
                maintenance::integration_status(&data_dir, user_id, &query_project)
            });
            emit_maintenance_result(outcome, json_output)
        }
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_accepts_serve_root_unported_and_maintenance_subcommands() {
        assert_eq!(parse_args::<_, &str>([]), Ok(Command::Serve { root: None }));
        assert_eq!(parse_args(["serve"]), Ok(Command::Serve { root: None }));
        assert_eq!(
            parse_args(["--root", "/tmp/project"]),
            Ok(Command::Serve { root: Some(PathBuf::from("/tmp/project")) })
        );
        assert_eq!(
            parse_args(["serve", "--root", "/tmp/project"]),
            Ok(Command::Serve { root: Some(PathBuf::from("/tmp/project")) })
        );
        assert_eq!(
            parse_args(["--root=/tmp/project"]),
            Ok(Command::Serve { root: Some(PathBuf::from("/tmp/project")) })
        );
        assert_eq!(parse_args(["unported"]), Ok(Command::Unported));
        assert_eq!(
            parse_args(["status", "--root", "/tmp/p", "--json"]),
            Ok(Command::Status { root: Some(PathBuf::from("/tmp/p")), json_output: true })
        );
        assert_eq!(parse_args(["preflight"]), Ok(Command::Preflight { root: None, json_output: false }));
        assert_eq!(
            parse_args(["backup", "--root=/tmp/p"]),
            Ok(Command::Backup { root: Some(PathBuf::from("/tmp/p")), json_output: false })
        );
        assert_eq!(
            parse_args(["baseline", "--json", "--root", "/tmp/p"]),
            Ok(Command::Baseline { root: Some(PathBuf::from("/tmp/p")), json_output: true })
        );
        assert_eq!(
            parse_args(["integrity-check", "--root", "/tmp/p", "--json"]),
            Ok(Command::IntegrityCheck { root: Some(PathBuf::from("/tmp/p")), json_output: true })
        );
        assert_eq!(
            parse_args(["restore", "--backup", "/tmp/p/data/backups/a.sqlite3", "--confirm", "--root", "/tmp/p"]),
            Ok(Command::Restore {
                root: Some(PathBuf::from("/tmp/p")),
                backup: PathBuf::from("/tmp/p/data/backups/a.sqlite3"),
                json_output: false,
            })
        );
        assert_eq!(
            parse_args(["retire-fastpath", "--confirm", "--root=/tmp/p", "--json"]),
            Ok(Command::RetireFastpath { root: Some(PathBuf::from("/tmp/p")), json_output: true })
        );
        assert_eq!(
            parse_args(["integration-status", "--root", "/tmp/p", "--user-id", "7", "--json"]),
            Ok(Command::IntegrationStatus {
                root: Some(PathBuf::from("/tmp/p")),
                data_dir: None,
                project_root: None,
                user_id: 7,
                json_output: true,
            })
        );
        assert_eq!(
            parse_args([
                "integration-status",
                "--data-dir=/tmp/p/data",
                "--project-root=/project/a",
                "--user-id=1",
                "--json"
            ]),
            Ok(Command::IntegrationStatus {
                root: None,
                data_dir: Some(PathBuf::from("/tmp/p/data")),
                project_root: Some("/project/a".into()),
                user_id: 1,
                json_output: true,
            })
        );

        assert!(parse_args(["--root"]).is_err());
        assert!(parse_args(["--root", ""]).is_err());
        assert!(parse_args(["unknown"]).is_err());
        assert!(parse_args(["unported", "--root", "/tmp/x"]).is_err());
        assert!(parse_args(["restore", "--backup", "/tmp/x"]).is_err());
        assert!(parse_args(["restore", "--confirm"]).is_err());
        assert!(parse_args(["retire-fastpath"]).is_err());
        assert!(parse_args(["integration-status", "--root", "/tmp/p"]).is_err());
        assert!(parse_args(["integration-status", "--root", "/tmp/p", "--user-id", "0"]).is_err());
        assert!(parse_args(["integration-status", "--root", "/tmp/p", "--user-id", "abc"]).is_err());
    }
}
