//! `tofu-pyhost`: pure-Rust out-of-process supervisor binary for C-bound
//! Python document libraries (`documents`) and opt-in third-party Python
//! plugins (`plugins`). Links ZERO `libpython`.

#![forbid(unsafe_code)]

use std::env;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use serde_json::{json, Value};
use tofu_pyhost::{
    HostMode, PyHostConfig, PyHostSupervisor, DEFAULT_REQUEST_TIMEOUT, PROTOCOL_VERSION,
};

const USAGE: &str = "\
tofu-pyhost — pure-Rust out-of-process Python document & plugin host supervisor (zero libpython)

USAGE:
  tofu-pyhost documents [OPTIONS]
  tofu-pyhost plugins [OPTIONS]
  tofu-pyhost serve [OPTIONS]
  tofu-pyhost call <documents|plugins> <METHOD> --owner-id <ID> [--json <PAYLOAD>] [OPTIONS]

OPTIONS:
  --python PATH           Python executable (default: auto-discover .venv/bin/python3 or python3)
  --worker PATH           Path to worker.py (default: auto-discover packages/tofu-pyhost/worker.py)
  --workspace DIR         Workspace confinement directory for documents mode
  --timeout-ms MS         Per-request worker timeout in milliseconds (default: 60000)
  --allow-plugin NAME     Opt-in plugin name allow-list entry (repeatable)
  --plugin-dir DIR        Additional plugin discovery directory (repeatable)
  --plugin-module N=MOD   Explicit plugin registration `name=/path/to/mod.py` (repeatable)
";

struct CommonOpts {
    python: Option<PathBuf>,
    worker: Option<PathBuf>,
    workspace: Option<PathBuf>,
    timeout: Duration,
    allow_plugins: Vec<String>,
    plugin_dirs: Vec<PathBuf>,
    plugin_modules: Vec<(String, String)>,
}

impl Default for CommonOpts {
    fn default() -> Self {
        Self {
            python: None,
            worker: None,
            workspace: None,
            timeout: DEFAULT_REQUEST_TIMEOUT,
            allow_plugins: Vec::new(),
            plugin_dirs: Vec::new(),
            plugin_modules: Vec::new(),
        }
    }
}

impl CommonOpts {
    fn parse_option(&mut self, args: &[String], idx: &mut usize) -> Result<bool, String> {
        match args[*idx].as_str() {
            "--python" => {
                *idx += 1;
                let v = args
                    .get(*idx)
                    .ok_or_else(|| "--python requires a path".to_owned())?;
                self.python = Some(PathBuf::from(v));
                Ok(true)
            }
            "--worker" => {
                *idx += 1;
                let v = args
                    .get(*idx)
                    .ok_or_else(|| "--worker requires a path".to_owned())?;
                self.worker = Some(PathBuf::from(v));
                Ok(true)
            }
            "--workspace" => {
                *idx += 1;
                let v = args
                    .get(*idx)
                    .ok_or_else(|| "--workspace requires a directory".to_owned())?;
                self.workspace = Some(PathBuf::from(v));
                Ok(true)
            }
            "--timeout-ms" => {
                *idx += 1;
                let v = args
                    .get(*idx)
                    .ok_or_else(|| "--timeout-ms requires milliseconds".to_owned())?;
                let ms: u64 = v
                    .parse()
                    .ok()
                    .filter(|&n| n > 0)
                    .ok_or_else(|| format!("invalid --timeout-ms {v:?}"))?;
                self.timeout = Duration::from_millis(ms);
                Ok(true)
            }
            "--allow-plugin" => {
                *idx += 1;
                let v = args
                    .get(*idx)
                    .ok_or_else(|| "--allow-plugin requires a plugin name".to_owned())?;
                self.allow_plugins.push(v.clone());
                Ok(true)
            }
            "--plugin-dir" => {
                *idx += 1;
                let v = args
                    .get(*idx)
                    .ok_or_else(|| "--plugin-dir requires a directory".to_owned())?;
                self.plugin_dirs.push(PathBuf::from(v));
                Ok(true)
            }
            "--plugin-module" => {
                *idx += 1;
                let v = args
                    .get(*idx)
                    .ok_or_else(|| "--plugin-module requires name=path_or_module".to_owned())?;
                let (name, target) = v
                    .split_once('=')
                    .ok_or_else(|| format!("invalid --plugin-module {v:?}, expected name=path"))?;
                self.plugin_modules
                    .push((name.to_owned(), target.to_owned()));
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn into_config(self) -> Result<PyHostConfig, String> {
        let python_bin = self
            .python
            .or_else(|| PyHostConfig::discover_python(None))
            .ok_or_else(|| "could not discover python3 executable; pass --python".to_owned())?;
        let worker_script = self
            .worker
            .or_else(|| PyHostConfig::discover_worker_script(None))
            .ok_or_else(|| "could not discover worker.py; pass --worker".to_owned())?;
        let mut cfg = PyHostConfig::new(python_bin, worker_script);
        cfg.workspace_root = self.workspace;
        cfg.request_timeout = self.timeout;
        cfg.allow_plugins = self.allow_plugins;
        cfg.plugin_dirs = self.plugin_dirs;
        cfg.plugin_modules = self.plugin_modules;
        Ok(cfg)
    }
}

fn serve_jsonl(default_mode: Option<HostMode>, opts: CommonOpts) -> Result<(), String> {
    let config = opts.into_config()?;
    let supervisor = PyHostSupervisor::new(config);
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();

    for line_res in stdin.lock().lines() {
        let line = line_res.map_err(|err| format!("stdin read failed: {err}"))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(trimmed) {
            Err(err) => json!({
                "protocol": PROTOCOL_VERSION,
                "id": Value::Null,
                "ok": false,
                "error": {"code": "invalid_json", "message": err.to_string()},
            }),
            Ok(req) => {
                let id = req.get("id").cloned().unwrap_or(Value::Null);
                let owner_id = req
                    .get("owner_id")
                    .or_else(|| req.get("ownerId"))
                    .or_else(|| req.get("owner_user_id"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
                let mode = req
                    .get("mode")
                    .and_then(Value::as_str)
                    .and_then(HostMode::parse)
                    .or(default_mode);
                if method == "shutdown" {
                    supervisor.shutdown_all();
                    let resp = json!({
                        "protocol": PROTOCOL_VERSION,
                        "id": id,
                        "ok": true,
                        "result": {"shutting_down": true},
                    });
                    let encoded = serde_json::to_string(&resp)
                        .map_err(|err| format!("serialize error: {err}"))?;
                    writeln!(stdout, "{encoded}").map_err(|err| format!("stdout error: {err}"))?;
                    let _ = stdout.flush();
                    break;
                }
                match mode {
                    None => json!({
                        "protocol": PROTOCOL_VERSION,
                        "id": id,
                        "ok": false,
                        "error": {
                            "code": "invalid_request",
                            "message": "request must specify mode (documents or plugins)",
                        },
                    }),
                    Some(resolved_mode) => {
                        match supervisor.invoke(owner_id, resolved_mode, method, params) {
                            Ok(result) => json!({
                                "protocol": PROTOCOL_VERSION,
                                "id": id,
                                "ok": true,
                                "result": result,
                            }),
                            Err(err) => json!({
                                "protocol": PROTOCOL_VERSION,
                                "id": id,
                                "ok": false,
                                "error": err.to_error_json(),
                            }),
                        }
                    }
                }
            }
        };
        let encoded =
            serde_json::to_string(&reply).map_err(|err| format!("serialize error: {err}"))?;
        writeln!(stdout, "{encoded}").map_err(|err| format!("stdout error: {err}"))?;
        stdout
            .flush()
            .map_err(|err| format!("flush error: {err}"))?;
    }
    supervisor.shutdown_all();
    Ok(())
}

fn run_call(args: &[String]) -> Result<(), String> {
    if args.len() < 2 {
        return Err("usage: tofu-pyhost call <documents|plugins> <METHOD> --owner-id <ID> [--json <PAYLOAD>]".into());
    }
    let mode = HostMode::parse(&args[0])
        .ok_or_else(|| format!("invalid mode {:?}, expected documents or plugins", args[0]))?;
    let method = args[1].as_str();
    let mut owner_id: u64 = 1;
    let mut payload_raw = "{}".to_owned();
    let mut opts = CommonOpts::default();
    let mut idx = 2;
    while idx < args.len() {
        if opts.parse_option(args, &mut idx)? {
            idx += 1;
            continue;
        }
        match args[idx].as_str() {
            "--owner-id" => {
                idx += 1;
                let v = args
                    .get(idx)
                    .ok_or_else(|| "--owner-id requires a positive integer".to_owned())?;
                owner_id = v
                    .parse()
                    .ok()
                    .filter(|&n| n > 0)
                    .ok_or_else(|| format!("invalid --owner-id {v:?}"))?;
            }
            "--json" => {
                idx += 1;
                payload_raw = args
                    .get(idx)
                    .ok_or_else(|| "--json requires a JSON payload".to_owned())?
                    .clone();
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
        idx += 1;
    }
    let params: Value = serde_json::from_str(&payload_raw)
        .map_err(|err| format!("invalid --json payload: {err}"))?;
    let supervisor = PyHostSupervisor::new(opts.into_config()?);
    let result = supervisor
        .invoke(owner_id, mode, method, params)
        .map_err(|err| err.to_string())?;
    let encoded =
        serde_json::to_string_pretty(&result).map_err(|err| format!("serialize failed: {err}"))?;
    println!("{encoded}");
    supervisor.shutdown_all();
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    if matches!(args[0].as_str(), "-V" | "--version") {
        println!(
            "tofu-pyhost {} ({PROTOCOL_VERSION})",
            env!("CARGO_PKG_VERSION")
        );
        return ExitCode::SUCCESS;
    }
    let res = match args[0].as_str() {
        "documents" => {
            let mut opts = CommonOpts::default();
            let mut idx = 1;
            let mut err_opt = None;
            while idx < args.len() {
                match opts.parse_option(&args, &mut idx) {
                    Ok(true) => idx += 1,
                    Ok(false) => {
                        err_opt = Some(format!("unknown argument {:?}", args[idx]));
                        break;
                    }
                    Err(e) => {
                        err_opt = Some(e);
                        break;
                    }
                }
            }
            match err_opt {
                Some(e) => Err(e),
                None => serve_jsonl(Some(HostMode::Documents), opts),
            }
        }
        "plugins" => {
            let mut opts = CommonOpts::default();
            let mut idx = 1;
            let mut err_opt = None;
            while idx < args.len() {
                match opts.parse_option(&args, &mut idx) {
                    Ok(true) => idx += 1,
                    Ok(false) => {
                        err_opt = Some(format!("unknown argument {:?}", args[idx]));
                        break;
                    }
                    Err(e) => {
                        err_opt = Some(e);
                        break;
                    }
                }
            }
            match err_opt {
                Some(e) => Err(e),
                None => serve_jsonl(Some(HostMode::Plugins), opts),
            }
        }
        "serve" => {
            let mut opts = CommonOpts::default();
            let mut idx = 1;
            let mut err_opt = None;
            while idx < args.len() {
                match opts.parse_option(&args, &mut idx) {
                    Ok(true) => idx += 1,
                    Ok(false) => {
                        err_opt = Some(format!("unknown argument {:?}", args[idx]));
                        break;
                    }
                    Err(e) => {
                        err_opt = Some(e);
                        break;
                    }
                }
            }
            match err_opt {
                Some(e) => Err(e),
                None => serve_jsonl(None, opts),
            }
        }
        "call" => run_call(&args[1..]),
        other => Err(format!("unknown subcommand {other:?}\n\n{USAGE}")),
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("tofu-pyhost: {err}");
            ExitCode::FAILURE
        }
    }
}
