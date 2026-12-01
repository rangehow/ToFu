//! CLI entry points shared by `tofu node` (`src/main.rs`) and `tofu-node` (`src/bin/tofu_node.rs`).

use crate::commands::exec;
use crate::links::NodeLinks;
use crate::permissions::Permissions;
use crate::poll::{run_link, LinkOptions};
use crate::util::Stop;
use crate::{autostart, config, host_identity, log, pairing, tray};
use serde_json::{json, Value};
use std::process::ExitCode;
use std::time::Duration;

/// The packaged app's process capability for its own server, handed over by
/// the launcher (`lib/desktop_wire/process_agent_token.py`).
const LOCAL_CAPABILITY_ENV: &str = "TOFU_DESKTOP_AGENT_TOKEN";

const USAGE: &str = "usage: tofu node [--join PAIRING_LINK] [--server URL --bridge-token TOKEN]
                 [--allow-write] [--allow-exec] [--allow-gui] [--allow-egress]
                 [--allow-codex-login] [--allow-all] [--poll-interval SECONDS]
                 [--root NAME=PATH]... [--tray] [--local-server URL]
       tofu node autostart [--enable | --disable | --status] [--app-path PATH] [--arg ARG]... [--cwd PATH] [--json]
       tofu node config [show | set-permissions | remove-service <ID> | list-services] [--json]
       tofu node host-identity [--json]
       tofu node attach <PAIR_CODE_OR_LINK> [--server URL] [--json]

Tofu node — let Tofu servers use this computer. Read-only unless --allow-* is
given; a newly joined node waits until the Home's owner confirms it (compare
the printed fingerprint), and the Home's own ceiling applies on top.

  tofu node --join 'https://tofu.example/#tofu-pair=...'   join, then serve
  tofu node --join 'https://tofu.example 123456'            join with the 6-digit code
  tofu node                                                  serve every joined server
  tofu node --server URL --bridge-token TOKEN                one explicit server
  tofu node --tray [--join ...]                              system tray: servers, permissions
  tofu node autostart --status --json                        inspect/manage login startup
  tofu node config show --json                               inspect/update local node config
  tofu node host-identity --json                             print host slot key and fingerprint
  tofu node attach 123456 --server https://tofu.example      redeem a pairing link or code

--local-server URL links to the packaged app's own server with the capability
the launcher passes in TOFU_DESKTOP_AGENT_TOKEN (retried on refusal).";

#[derive(Default)]
struct Args {
    join: String,
    server: String,
    bridge_token: String,
    tiers: Vec<&'static str>,
    poll_interval: f64,
    roots: Vec<String>,
    simulate: Option<(String, String, String)>,
    host_key: bool,
    relay_pair: bool,
    tray: bool,
    local_server: String,
}

fn usage_error(message: &str) -> ExitCode {
    eprintln!("{USAGE}\ntofu node: error: {message}");
    ExitCode::from(2)
}

fn parse(argv: &[String]) -> Result<Args, String> {
    let mut args = Args {
        poll_interval: 1.0,
        ..Args::default()
    };
    let mut it = argv.iter();
    let value = |it: &mut std::slice::Iter<'_, String>, flag: &str| {
        it.next()
            .cloned()
            .ok_or_else(|| format!("argument {flag}: expected one argument"))
    };
    while let Some(arg) = it.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_string())),
            _ => (arg.as_str(), None),
        };
        let take = |it: &mut std::slice::Iter<'_, String>| {
            inline.clone().map(Ok).unwrap_or_else(|| value(it, flag))
        };
        match flag {
            "--join" => args.join = take(&mut it)?,
            "--server" => args.server = take(&mut it)?,
            "--bridge-token" => args.bridge_token = take(&mut it)?,
            "--root" => args.roots.push(take(&mut it)?),
            "--poll-interval" => {
                let raw = take(&mut it)?;
                args.poll_interval = raw.parse().map_err(|_| {
                    format!("argument --poll-interval: invalid float value: {raw:?}")
                })?;
            }
            "--allow-write" => args.tiers.push("write"),
            "--allow-exec" => args.tiers.push("exec"),
            "--allow-gui" => args.tiers.push("gui"),
            "--allow-egress" => args.tiers.push("egress"),
            "--allow-codex-login" => args.tiers.push("codex_login"),
            "--allow-all" => args.tiers.push("all"),
            // Fault-injection seam (tests/chaos): run as a simulated host so
            // several "hosts" share one test machine, as tests/chaos/node_main.py
            // does for the Python node. It changes only which config slot this
            // process claims; the Home's credential binding and boot check apply.
            "--simulate-host" => {
                let machine = value(&mut it, flag)?;
                let hostname = value(&mut it, flag)?;
                let container = value(&mut it, flag)?;
                args.simulate = Some((machine, hostname, container));
            }
            "--host-key" => args.host_key = true,
            "--relay-pair" => args.relay_pair = true,
            "--tray" => args.tray = true,
            "--local-server" => args.local_server = take(&mut it)?,
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            other => return Err(format!("unrecognized arguments: {other}")),
        }
    }
    Ok(args)
}

fn node_main(argv: &[String]) -> ExitCode {
    match argv.first().map(String::as_str) {
        Some("autostart") => return autostart_main(&argv[1..]),
        Some("config") => return config_main(&argv[1..]),
        Some("host-identity") => return host_identity_main(&argv[1..]),
        Some("attach") => return attach_main(&argv[1..]),
        _ => {}
    }
    let args = match parse(argv) {
        Ok(args) => args,
        Err(message) => return usage_error(&message),
    };
    if let Some((machine, hostname, container)) = &args.simulate {
        host_identity::simulate(machine, hostname, container);
    }
    if args.host_key {
        println!("{}", host_identity::host_key());
        return ExitCode::SUCCESS;
    }
    if args.relay_pair {
        return relay_pair_main();
    }
    // Taken out of the environment before any thread or command starts, so no
    // command this node runs inherits the capability.
    let capability = std::env::var(LOCAL_CAPABILITY_ENV).unwrap_or_default();
    std::env::remove_var(LOCAL_CAPABILITY_ENV);
    let local = if args.local_server.is_empty() {
        None
    } else {
        match pairing::http_base(&args.local_server).ok() {
            Some(url) if !capability.trim().is_empty() => {
                Some((url, capability.trim().to_string()))
            }
            Some(_) => return usage_error(&format!("--local-server needs {LOCAL_CAPABILITY_ENV}")),
            None => return usage_error("argument --local-server: not an http(s) URL"),
        }
    };
    let mut own = Permissions::from_tiers(&args.tiers);
    let (restored, saved) = tray::load_computer_control(&config::load());
    if args.tray {
        tray::restore_permissions(&mut own, &saved);
    }
    let permissions = std::sync::Arc::new(std::sync::RwLock::new(own));
    let token = args.bridge_token.trim().to_string();
    if args.server.is_empty() != token.is_empty() {
        return usage_error("--server and --bridge-token go together");
    }
    if !args.roots.is_empty() {
        let merged = config::update(
            |cfg| {
                let existing = cfg.get("share_roots").cloned().unwrap_or_default();
                let merged = config::merge_cli_roots(&existing, &args.roots);
                if let Ok(roots) = &merged {
                    cfg.insert(
                        "share_roots".into(),
                        serde_json::Value::Array(roots.clone()),
                    );
                }
                merged
            },
            |merged| merged.is_ok(),
        );
        match merged {
            Ok(Ok(roots)) => {
                for root in &roots {
                    let path = root.get("path").and_then(|p| p.as_str()).unwrap_or("");
                    if !config::expand_user(path).is_dir() {
                        log::warn(&format!(
                            "share root {:?} path does not exist: {path}",
                            root.get("name")
                        ));
                    }
                }
            }
            Ok(Err(message)) | Err(message) => return usage_error(&message),
        }
    }
    let identity = match config::node_identity() {
        Ok(identity) => identity,
        Err(error) => {
            log::error(&format!("could not resolve this node's identity: {error}"));
            return ExitCode::from(1);
        }
    };
    log::info(&format!(
        "Permissions: {}",
        serde_json::Value::Object(
            permissions
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .as_allow_map()
        )
    ));
    if args.tray {
        let node = tray::Tray::new(&identity.node_id, permissions, args.poll_interval, local);
        if !args.join.is_empty() {
            match node.join(&args.join, &Stop::new()) {
                Ok(record) => announce(&record),
                Err(code) => return usage_error(&format!("could not join: {code}")),
            }
        }
        return match tray::run(node, restored) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                log::error(&error);
                ExitCode::from(1)
            }
        };
    }
    let links = NodeLinks::new(
        &identity.node_id,
        permissions.clone(),
        args.poll_interval,
        std::sync::Arc::new(|| {}),
    );
    if !args.join.is_empty() {
        match links.join(&args.join, "server", &Stop::new()) {
            Ok(record) => announce(&record),
            Err(error) => return usage_error(&format!("could not join: {}", error.0)),
        }
    }
    if !args.server.is_empty() {
        let options = LinkOptions {
            url: args.server.clone(),
            secret: token,
            candidates: Vec::new(),
            poll_interval: args.poll_interval,
            stop_on_refusal: true,
            on_status: Box::new(|status| log::info(&format!("Link status: {status:?}"))),
            persist_route: None,
            relay: None,
        };
        run_link(&identity.node_id, permissions, options, Stop::new());
        return ExitCode::SUCCESS;
    }
    if let Err(error) = links.start(local) {
        log::error(&format!("could not read joined servers: {error}"));
        return ExitCode::from(1);
    }
    let started = links.labels();
    if started.is_empty() {
        return usage_error("no joined server: pass --join <pairing link>");
    }
    for label in &started {
        log::info(&format!("serving {label}"));
    }
    // Serve until the process is stopped; a refused link ends by itself.
    loop {
        std::thread::park();
    }
}

fn next_flag_value(
    it: &mut std::slice::Iter<'_, String>,
    flag: &str,
    inline: Option<String>,
) -> Result<String, String> {
    if let Some(value) = inline {
        return Ok(value);
    }
    it.next()
        .cloned()
        .ok_or_else(|| format!("argument {flag}: expected one argument"))
}

fn split_flag(arg: &str) -> (&str, Option<String>) {
    match arg.split_once('=') {
        Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_string())),
        _ => (arg, None),
    }
}

fn subcommand_usage_error(subcommand: &str, usage: &str, message: &str) -> ExitCode {
    eprintln!("{usage}\ntofu node {subcommand}: error: {message}");
    ExitCode::from(2)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AutostartMode {
    Status,
    Enable,
    Disable,
}

#[derive(Debug, PartialEq, Eq)]
struct AutostartArgs {
    mode: AutostartMode,
    app_path: Option<String>,
    extra_args: Vec<String>,
    cwd: Option<String>,
    json: bool,
}

const AUTOSTART_USAGE: &str =
    "usage: tofu node autostart [--enable | --disable | --status] [--app-path PATH] [--arg ARG]... [--cwd PATH] [--json]";

fn parse_autostart_args(argv: &[String]) -> Result<AutostartArgs, String> {
    let mut mode: Option<AutostartMode> = None;
    let mut app_path = None;
    let mut extra_args = Vec::new();
    let mut cwd = None;
    let mut json = false;
    let mut it = argv.iter();
    while let Some(arg) = it.next() {
        let (flag, inline) = split_flag(arg);
        match flag {
            "--enable" => {
                if mode.is_some() {
                    return Err("only one of --enable, --disable, --status may be given".into());
                }
                mode = Some(AutostartMode::Enable);
            }
            "--disable" => {
                if mode.is_some() {
                    return Err("only one of --enable, --disable, --status may be given".into());
                }
                mode = Some(AutostartMode::Disable);
            }
            "--status" => {
                if mode.is_some() {
                    return Err("only one of --enable, --disable, --status may be given".into());
                }
                mode = Some(AutostartMode::Status);
            }
            "--app-path" => app_path = Some(next_flag_value(&mut it, flag, inline)?),
            "--arg" => extra_args.push(next_flag_value(&mut it, flag, inline)?),
            "--cwd" => cwd = Some(next_flag_value(&mut it, flag, inline)?),
            "--json" => json = true,
            "-h" | "--help" => {
                println!("{AUTOSTART_USAGE}");
                std::process::exit(0);
            }
            other => return Err(format!("unrecognized arguments: {other}")),
        }
    }
    Ok(AutostartArgs {
        mode: mode.unwrap_or(AutostartMode::Status),
        app_path,
        extra_args,
        cwd,
        json,
    })
}

fn autostart_main(argv: &[String]) -> ExitCode {
    let args = match parse_autostart_args(argv) {
        Ok(args) => args,
        Err(message) => return subcommand_usage_error("autostart", AUTOSTART_USAGE, &message),
    };
    let outcome = match args.mode {
        AutostartMode::Status => autostart::status(),
        AutostartMode::Disable => autostart::disable(),
        AutostartMode::Enable => {
            let app = match args.app_path {
                Some(path) => path,
                None => match std::env::current_exe() {
                    Ok(path) => path.to_string_lossy().into_owned(),
                    Err(err) => {
                        return autostart_error(
                            args.json,
                            &autostart::AutostartError::Io(format!(
                                "could not determine current executable: {err}"
                            )),
                        );
                    }
                },
            };
            let mut full_argv = vec![app];
            full_argv.extend(args.extra_args);
            let cwd = args.cwd.unwrap_or_else(|| {
                std::env::current_dir()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
            autostart::enable(&full_argv, &cwd)
        }
    };
    match outcome {
        Ok(status) => {
            if args.json {
                println!("{}", status.to_json());
            } else if !status.supported {
                println!("unsupported");
            } else if status.enabled {
                println!("enabled");
            } else {
                println!("disabled");
            }
            ExitCode::SUCCESS
        }
        Err(err) => autostart_error(args.json, &err),
    }
}

fn autostart_error(as_json: bool, err: &autostart::AutostartError) -> ExitCode {
    if as_json {
        println!(
            "{}",
            json!({
                "error": err.message(),
                "error_kind": err.kind(),
            })
        );
    } else {
        eprintln!("tofu node autostart: error: {err}");
    }
    ExitCode::from(1)
}

#[derive(Debug, PartialEq, Eq)]
enum ConfigAction {
    Show,
    SetPermissions {
        enabled: Option<bool>,
        allow_all: Option<bool>,
        tiers: Vec<(&'static str, bool)>,
    },
    ListServices,
    RemoveService(String),
}

#[derive(Debug, PartialEq, Eq)]
struct ConfigArgs {
    action: ConfigAction,
    json: bool,
    simulate: Option<(String, String, String)>,
}

const CONFIG_USAGE: &str = "usage: tofu node config [show | set-permissions | remove-service <ID> | list-services] [--json]
  show                              print the node config snapshot
  set-permissions [--enable|--disable] [--allow-write|--deny-write] [--allow-exec|--deny-exec]
                  [--allow-gui|--deny-gui] [--allow-egress|--deny-egress]
                  [--allow-codex-login|--deny-codex-login] [--allow-all|--deny-all]
  list-services                     list this host's joined servers (secrets omitted)
  remove-service <ATTACHMENT_ID>    forget one joined server of this host";

fn parse_config_args(argv: &[String]) -> Result<ConfigArgs, String> {
    let mut json = false;
    let mut simulate = None;
    let mut positional: Vec<String> = Vec::new();
    let mut enabled: Option<bool> = None;
    let mut allow_all: Option<bool> = None;
    let mut tiers: Vec<(&'static str, bool)> = Vec::new();
    let mut it = argv.iter();
    while let Some(arg) = it.next() {
        let (flag, _inline) = split_flag(arg);
        match flag {
            "--json" => json = true,
            "--enable" => {
                if enabled == Some(false) {
                    return Err("--enable and --disable are mutually exclusive".into());
                }
                enabled = Some(true);
            }
            "--disable" => {
                if enabled == Some(true) {
                    return Err("--enable and --disable are mutually exclusive".into());
                }
                enabled = Some(false);
            }
            "--allow-all" => {
                if allow_all == Some(false) {
                    return Err("--allow-all and --deny-all are mutually exclusive".into());
                }
                allow_all = Some(true);
            }
            "--deny-all" => {
                if allow_all == Some(true) {
                    return Err("--allow-all and --deny-all are mutually exclusive".into());
                }
                allow_all = Some(false);
            }
            "--allow-write" => tiers.push(("write", true)),
            "--deny-write" => tiers.push(("write", false)),
            "--allow-exec" => tiers.push(("exec", true)),
            "--deny-exec" => tiers.push(("exec", false)),
            "--allow-gui" => tiers.push(("gui", true)),
            "--deny-gui" => tiers.push(("gui", false)),
            "--allow-egress" => tiers.push(("egress", true)),
            "--deny-egress" => tiers.push(("egress", false)),
            "--allow-codex-login" => tiers.push(("codex_login", true)),
            "--deny-codex-login" => tiers.push(("codex_login", false)),
            "--simulate-host" => {
                let machine = next_flag_value(&mut it, flag, None)?;
                let hostname = next_flag_value(&mut it, flag, None)?;
                let container = next_flag_value(&mut it, flag, None)?;
                simulate = Some((machine, hostname, container));
            }
            "-h" | "--help" => {
                println!("{CONFIG_USAGE}");
                std::process::exit(0);
            }
            other if other.starts_with('-') => {
                return Err(format!("unrecognized arguments: {other}"));
            }
            other => positional.push(other.to_string()),
        }
    }
    let has_perm_flags = enabled.is_some() || allow_all.is_some() || !tiers.is_empty();
    let action_name = positional.first().map(String::as_str).unwrap_or("show");
    let action = match action_name {
        "show" => {
            if positional.len() > 1 || has_perm_flags {
                return Err("unexpected arguments for `config show`".into());
            }
            ConfigAction::Show
        }
        "set-permissions" => {
            if positional.len() > 1 {
                return Err("unexpected positional arguments for `config set-permissions`".into());
            }
            ConfigAction::SetPermissions {
                enabled,
                allow_all,
                tiers,
            }
        }
        "list-services" => {
            if positional.len() > 1 || has_perm_flags {
                return Err("unexpected arguments for `config list-services`".into());
            }
            ConfigAction::ListServices
        }
        "remove-service" => {
            if has_perm_flags || positional.len() != 2 || positional[1].trim().is_empty() {
                return Err("`config remove-service` requires exactly one <ATTACHMENT_ID>".into());
            }
            ConfigAction::RemoveService(positional[1].trim().to_string())
        }
        other => return Err(format!("unknown config action: {other:?}")),
    };
    Ok(ConfigArgs {
        action,
        json,
        simulate,
    })
}

fn config_main(argv: &[String]) -> ExitCode {
    let args = match parse_config_args(argv) {
        Ok(args) => args,
        Err(message) => return subcommand_usage_error("config", CONFIG_USAGE, &message),
    };
    if let Some((machine, hostname, container)) = &args.simulate {
        host_identity::simulate(machine, hostname, container);
    }
    match args.action {
        ConfigAction::Show => {
            let cfg = config::load();
            let (cc_enabled, cc_perms) = tray::load_computer_control(&cfg);
            let share_roots = cfg.get("share_roots").cloned().unwrap_or_else(|| json!([]));
            let path = config::config_path().display().to_string();
            let payload = json!({
                "path": path,
                "config": Value::Object(cfg),
                "computer_control": {
                    "enabled": cc_enabled,
                    "perms": Value::Object(cc_perms),
                },
                "share_roots": share_roots,
            });
            if args.json {
                println!("{payload}");
            } else {
                println!("config: {path}");
                println!("computer_control: enabled={cc_enabled}");
            }
            ExitCode::SUCCESS
        }
        ConfigAction::SetPermissions {
            enabled,
            allow_all,
            tiers,
        } => {
            let cfg = config::load();
            let (existing_enabled, saved_perms) = tray::load_computer_control(&cfg);
            let mut permissions = Permissions::safe_default();
            tray::restore_permissions(&mut permissions, &saved_perms);
            if let Some(all) = allow_all {
                permissions = if all {
                    Permissions::from_tiers(&["all"])
                } else {
                    Permissions::safe_default()
                };
            }
            for (tier, on) in tiers {
                permissions.set(tier, on);
            }
            let next_enabled = enabled.unwrap_or(existing_enabled);
            if let Err(err) = tray::save_computer_control(next_enabled, &permissions) {
                if args.json {
                    println!("{}", json!({"error": err}));
                } else {
                    eprintln!("tofu node config set-permissions: error: {err}");
                }
                return ExitCode::from(1);
            }
            let allow_map = permissions.as_allow_map();
            if args.json {
                println!(
                    "{}",
                    json!({
                        "enabled": next_enabled,
                        "perms": Value::Object(allow_map),
                    })
                );
            } else {
                println!(
                    "computer_control: enabled={next_enabled} perms={}",
                    Value::Object(allow_map)
                );
            }
            ExitCode::SUCCESS
        }
        ConfigAction::ListServices => match config::attachments() {
            Ok(rows) => {
                let services: Vec<Value> = rows
                    .iter()
                    .map(|row| {
                        let secret_len = row
                            .get("secret")
                            .and_then(Value::as_str)
                            .map(str::len)
                            .unwrap_or(0);
                        let url = row.get("url").and_then(Value::as_str).unwrap_or("");
                        let label = row
                            .get("label")
                            .and_then(Value::as_str)
                            .filter(|l| !l.is_empty())
                            .unwrap_or(url);
                        json!({
                            "id": row.get("id").and_then(Value::as_str).unwrap_or(""),
                            "label": label,
                            "url": url,
                            "candidates": row.get("candidates").cloned().unwrap_or_else(|| json!([])),
                            "state": row.get("state").and_then(Value::as_str).unwrap_or("active"),
                            "fingerprint": row.get("fingerprint").and_then(Value::as_str).unwrap_or(""),
                            "paired_at": row.get("paired_at").cloned().unwrap_or(Value::Null),
                            "has_secret": secret_len > 0,
                            "secret_len": secret_len,
                        })
                    })
                    .collect();
                if args.json {
                    println!("{}", json!({"services": services}));
                } else if services.is_empty() {
                    println!("(no services)");
                } else {
                    for svc in &services {
                        println!(
                            "{}  {}  {}  {}",
                            svc["id"].as_str().unwrap_or(""),
                            svc["label"].as_str().unwrap_or(""),
                            svc["url"].as_str().unwrap_or(""),
                            svc["state"].as_str().unwrap_or("active"),
                        );
                    }
                }
                ExitCode::SUCCESS
            }
            Err(err) => {
                if args.json {
                    println!("{}", json!({"error": err}));
                } else {
                    eprintln!("tofu node config list-services: error: {err}");
                }
                ExitCode::from(1)
            }
        },
        ConfigAction::RemoveService(id) => match config::remove_attachment(&id) {
            Ok(removed) => {
                if args.json {
                    println!("{}", json!({"id": id, "removed": removed}));
                } else if removed {
                    println!("removed {id}");
                } else {
                    println!("not found: {id}");
                }
                ExitCode::SUCCESS
            }
            Err(err) => {
                if args.json {
                    println!("{}", json!({"error": err}));
                } else {
                    eprintln!("tofu node config remove-service: error: {err}");
                }
                ExitCode::from(1)
            }
        },
    }
}

#[derive(Debug, PartialEq, Eq)]
struct HostIdentityArgs {
    json: bool,
    simulate: Option<(String, String, String)>,
    platform: Option<String>,
    node_id: Option<String>,
    credential_id: Option<String>,
}

const HOST_IDENTITY_USAGE: &str =
    "usage: tofu node host-identity [--json] [--node-id ID --credential-id ID]
       [--simulate-host MACHINE HOSTNAME CONTAINER] [--platform linux|darwin|win32]";

fn parse_host_identity_args(argv: &[String]) -> Result<HostIdentityArgs, String> {
    let mut json = false;
    let mut simulate = None;
    let mut platform = None;
    let mut node_id = None;
    let mut credential_id = None;
    let mut it = argv.iter();
    while let Some(arg) = it.next() {
        let (flag, inline) = split_flag(arg);
        match flag {
            "--json" => json = true,
            "--platform" => platform = Some(next_flag_value(&mut it, flag, inline)?),
            "--node-id" => node_id = Some(next_flag_value(&mut it, flag, inline)?),
            "--credential-id" => credential_id = Some(next_flag_value(&mut it, flag, inline)?),
            "--simulate-host" => {
                let machine = next_flag_value(&mut it, flag, None)?;
                let hostname = next_flag_value(&mut it, flag, None)?;
                let container = next_flag_value(&mut it, flag, None)?;
                simulate = Some((machine, hostname, container));
            }
            "-h" | "--help" => {
                println!("{HOST_IDENTITY_USAGE}");
                std::process::exit(0);
            }
            other => return Err(format!("unrecognized arguments: {other}")),
        }
    }
    if node_id.is_some() != credential_id.is_some() {
        return Err("--node-id and --credential-id go together".into());
    }
    Ok(HostIdentityArgs {
        json,
        simulate,
        platform,
        node_id,
        credential_id,
    })
}

fn host_identity_main(argv: &[String]) -> ExitCode {
    let args = match parse_host_identity_args(argv) {
        Ok(args) => args,
        Err(message) => {
            return subcommand_usage_error("host-identity", HOST_IDENTITY_USAGE, &message);
        }
    };
    if let Some((machine, hostname, container)) = &args.simulate {
        let scoped = args
            .platform
            .as_deref()
            .map_or(true, |p| p.starts_with("linux"));
        host_identity::simulate_with_scope(machine, hostname, container, scoped);
    }
    let mut payload = host_identity::summary();
    if let Some(platform) = &args.platform {
        payload["platform"] = Value::String(platform.clone());
    }
    if let (Some(node_id), Some(credential_id)) = (&args.node_id, &args.credential_id) {
        payload["fingerprint"] = Value::String(pairing::fingerprint(node_id, credential_id));
    }
    if args.json {
        println!("{payload}");
    } else {
        println!("host_key={}", payload["host_key"].as_str().unwrap_or(""));
        println!(
            "phase0_host_key={}",
            payload["phase0_host_key"].as_str().unwrap_or("")
        );
        println!(
            "fingerprint={}",
            payload["fingerprint"].as_str().unwrap_or("")
        );
    }
    ExitCode::SUCCESS
}

#[derive(Debug, PartialEq)]
struct AttachArgs {
    input: Option<String>,
    server: Option<String>,
    node_id: Option<String>,
    name: Option<String>,
    kind: String,
    via_browser: bool,
    timeout_secs: f64,
    relay_ports: (u16, u16),
    save: bool,
    stdin: bool,
    json: bool,
    simulate: Option<(String, String, String)>,
}

const ATTACH_USAGE: &str =
    "usage: tofu node attach <PAIR_CODE_OR_LINK> [--server URL] [--kind computer|server]
                        [--name NAME] [--node-id ID] [--no-browser] [--relay-ports START-END]
                        [--timeout SECONDS] [--no-save] [--json]
       tofu node attach --stdin [--json]";

fn parse_port_range(raw: &str) -> Result<(u16, u16), String> {
    let Some((start, end)) = raw.split_once('-') else {
        let port: u16 = raw
            .parse()
            .map_err(|_| format!("invalid --relay-ports value: {raw:?}"))?;
        return Ok((port, port));
    };
    let start: u16 = start
        .parse()
        .map_err(|_| format!("invalid --relay-ports start: {raw:?}"))?;
    let end: u16 = end
        .parse()
        .map_err(|_| format!("invalid --relay-ports end: {raw:?}"))?;
    if start > end {
        return Err(format!("--relay-ports start > end: {raw:?}"));
    }
    Ok((start, end))
}

fn parse_attach_args(argv: &[String]) -> Result<AttachArgs, String> {
    let mut args = AttachArgs {
        input: None,
        server: None,
        node_id: None,
        name: None,
        kind: "server".into(),
        via_browser: true,
        timeout_secs: 8.0,
        relay_ports: (crate::relay::PORT_START, crate::relay::PORT_END),
        save: true,
        stdin: false,
        json: false,
        simulate: None,
    };
    let mut it = argv.iter();
    while let Some(arg) = it.next() {
        let (flag, inline) = split_flag(arg);
        match flag {
            "--server" => args.server = Some(next_flag_value(&mut it, flag, inline)?),
            "--node-id" => args.node_id = Some(next_flag_value(&mut it, flag, inline)?),
            "--name" => args.name = Some(next_flag_value(&mut it, flag, inline)?),
            "--kind" => {
                let kind = next_flag_value(&mut it, flag, inline)?;
                if kind != "computer" && kind != "server" {
                    return Err(format!(
                        "argument --kind: expected computer or server, got {kind:?}"
                    ));
                }
                args.kind = kind;
            }
            "--timeout" => {
                let raw = next_flag_value(&mut it, flag, inline)?;
                let secs: f64 = raw
                    .parse()
                    .map_err(|_| format!("argument --timeout: invalid float: {raw:?}"))?;
                if !(secs > 0.0 && secs.is_finite()) {
                    return Err(format!("argument --timeout: must be positive, got {raw:?}"));
                }
                args.timeout_secs = secs;
            }
            "--relay-ports" => {
                let raw = next_flag_value(&mut it, flag, inline)?;
                args.relay_ports = parse_port_range(&raw)?;
            }
            "--no-browser" => args.via_browser = false,
            "--no-save" => args.save = false,
            "--stdin" => args.stdin = true,
            "--json" => args.json = true,
            "--simulate-host" => {
                let machine = next_flag_value(&mut it, flag, None)?;
                let hostname = next_flag_value(&mut it, flag, None)?;
                let container = next_flag_value(&mut it, flag, None)?;
                args.simulate = Some((machine, hostname, container));
            }
            "-h" | "--help" => {
                println!("{ATTACH_USAGE}");
                std::process::exit(0);
            }
            other if other.starts_with('-') => {
                return Err(format!("unrecognized arguments: {other}"));
            }
            other => {
                if args.input.is_some() {
                    return Err(format!("unexpected extra positional argument: {other}"));
                }
                args.input = Some(other.to_string());
            }
        }
    }
    if !args.stdin && args.input.is_none() {
        return Err("expected <PAIR_CODE_OR_LINK> or --stdin".into());
    }
    Ok(args)
}

fn attach_main(argv: &[String]) -> ExitCode {
    use std::io::Read;

    let mut args = match parse_attach_args(argv) {
        Ok(args) => args,
        Err(message) => return subcommand_usage_error("attach", ATTACH_USAGE, &message),
    };
    let mut renew_route = true;
    if args.stdin {
        let mut raw = String::new();
        if std::io::stdin().read_to_string(&mut raw).is_err() {
            return attach_error(args.json, "missing_parts");
        }
        let Ok(spec) = serde_json::from_str::<Value>(&raw) else {
            return attach_error(args.json, "missing_parts");
        };
        if let Some(input) = spec.get("input").and_then(Value::as_str) {
            args.input = Some(input.to_string());
        }
        if let Some(server) = spec
            .get("server")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            args.server = Some(server.to_string());
        }
        if let Some(node_id) = spec
            .get("node_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            args.node_id = Some(node_id.to_string());
        }
        if let Some(name) = spec
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            args.name = Some(name.to_string());
        }
        if let Some(kind) = spec
            .get("kind")
            .and_then(Value::as_str)
            .filter(|k| *k == "computer" || *k == "server")
        {
            args.kind = kind.to_string();
        }
        if let Some(via_browser) = spec.get("via_browser").and_then(Value::as_bool) {
            args.via_browser = via_browser;
        }
        if let Some(timeout) = spec
            .get("timeout")
            .and_then(Value::as_f64)
            .filter(|t| *t > 0.0 && t.is_finite())
        {
            args.timeout_secs = timeout;
        }
        if let Some(save) = spec.get("save").and_then(Value::as_bool) {
            args.save = save;
        }
        if let Some(renew) = spec.get("renew_route").and_then(Value::as_bool) {
            renew_route = renew;
        }
        if let (Some(start), Some(end)) = (
            spec.get("port_start")
                .and_then(Value::as_u64)
                .and_then(|v| u16::try_from(v).ok()),
            spec.get("port_end")
                .and_then(Value::as_u64)
                .and_then(|v| u16::try_from(v).ok()),
        ) {
            if start <= end {
                args.relay_ports = (start, end);
            }
        }
    }
    if let Some((machine, hostname, container)) = &args.simulate {
        host_identity::simulate(machine, hostname, container);
    }
    let raw_input = args.input.unwrap_or_default();
    let join_text = match args
        .server
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(server) => format!("{server} {}", raw_input.trim()),
        None => raw_input,
    };
    let node_id = match args.node_id {
        Some(id) => id,
        None => match config::node_identity() {
            Ok(identity) => identity.node_id,
            Err(err) => return attach_error(args.json, &err),
        },
    };
    let options = pairing::JoinOptions {
        node_id: &node_id,
        name: args.name.as_deref(),
        kind: &args.kind,
        timeout: Duration::from_secs_f64(args.timeout_secs),
        via_browser: args.via_browser,
        relay_ports: args.relay_ports.0..=args.relay_ports.1,
        save: args.save,
        renew_route,
    };
    match pairing::join_with_options(&join_text, &options, &|msg| log::info(msg), &Stop::new()) {
        Ok(record) => {
            if args.json {
                println!("{}", Value::Object(record));
            } else {
                announce(&record);
            }
            ExitCode::SUCCESS
        }
        Err(err) => attach_error(args.json, &err.0),
    }
}

fn attach_error(as_json: bool, code: &str) -> ExitCode {
    if as_json {
        println!("{}", json!({"error": code}));
    } else {
        eprintln!("tofu node attach: error: {code}");
    }
    ExitCode::from(1)
}

fn relay_pair_main() -> ExitCode {
    use std::io::Read;

    let mut raw = String::new();
    if std::io::stdin().read_to_string(&mut raw).is_err() {
        println!("{}", serde_json::json!({"error": "browser_unavailable"}));
        return ExitCode::from(1);
    }
    let Ok(spec) = serde_json::from_str::<serde_json::Value>(&raw) else {
        println!("{}", serde_json::json!({"error": "browser_unavailable"}));
        return ExitCode::from(1);
    };
    let candidates: Vec<String> = spec
        .get("candidates")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let url = spec.get("url").and_then(|v| v.as_str()).unwrap_or("");
    let body = spec
        .get("body")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    let port_start = spec
        .get("port_start")
        .and_then(|v| v.as_u64())
        .and_then(|v| u16::try_from(v).ok())
        .unwrap_or(crate::relay::PORT_START);
    let port_end = spec
        .get("port_end")
        .and_then(|v| v.as_u64())
        .and_then(|v| u16::try_from(v).ok())
        .unwrap_or(crate::relay::PORT_END);
    if candidates.is_empty() || url.is_empty() || port_start > port_end {
        println!("{}", serde_json::json!({"error": "browser_unavailable"}));
        return ExitCode::from(1);
    }
    match pairing::relay_pair_request(
        &candidates,
        url,
        &body,
        port_start..=port_end,
        &|msg| log::info(msg),
        &Stop::new(),
    ) {
        Ok(response) => {
            println!(
                "{}",
                serde_json::json!({
                    "status": response.status,
                    "body": String::from_utf8_lossy(&response.body),
                })
            );
            ExitCode::SUCCESS
        }
        Err(reason) => {
            println!("{}", serde_json::json!({"error": reason}));
            ExitCode::from(1)
        }
    }
}

fn announce(record: &serde_json::Map<String, serde_json::Value>) {
    let label = record.get("label").and_then(|l| l.as_str()).unwrap_or("");
    log::info(&format!("joined {label}"));
    if let Some(print) = record.get("fingerprint").and_then(|f| f.as_str()) {
        println!(
            "Joined {label}. Confirm this node on that Tofu's Devices page; fingerprint {print}."
        );
    }
}

/// Entry point shared by `tofu` (`direct_node = false`) and `tofu-node` (`direct_node = true`).
///
/// Both binaries accept `node <args>` and `node __supervise ...` (the supervisor
/// re-exec protocol). `tofu-node` also accepts `<args>` and `__supervise ...`
/// without the leading `node` subcommand.
pub fn run(direct_node: bool) -> ExitCode {
    let raw: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if raw.len() >= 2 && raw[0] == "node" && raw[1] == exec::SUPERVISE_ARG {
        return ExitCode::from(exec::supervise_main(&raw[2..]));
    }
    if direct_node && raw.first().is_some_and(|arg| arg == exec::SUPERVISE_ARG) {
        return ExitCode::from(exec::supervise_main(&raw[1..]));
    }
    let argv: Vec<String> = std::env::args().skip(1).collect();
    match argv.first().map(String::as_str) {
        Some("node") => node_main(&argv[1..]),
        _ if direct_node => node_main(&argv),
        Some("-h") | Some("--help") | None => {
            println!("usage: tofu node [options]   (tofu node --help)");
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("tofu: unknown subcommand {other:?}; available: node");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_inline_and_split_flags() {
        let argv: Vec<String> = [
            "--join",
            "https://home.example/#tofu-pair=abcdef",
            "--allow-write",
            "--poll-interval=0.25",
            "--root=app=/tmp/app",
            "--local-server",
            "http://127.0.0.1:15000",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let parsed = parse(&argv).unwrap();
        assert_eq!(parsed.join, "https://home.example/#tofu-pair=abcdef");
        assert_eq!(parsed.tiers, vec!["write"]);
        assert_eq!(parsed.poll_interval, 0.25);
        assert_eq!(parsed.roots, vec!["app=/tmp/app"]);
        assert_eq!(parsed.local_server, "http://127.0.0.1:15000");
    }

    fn svec(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_autostart_subcommand_flags() {
        let parsed = parse_autostart_args(&svec(&[
            "--enable",
            "--app-path=/opt/Tofu",
            "--arg",
            "-m",
            "--arg=desktop.launcher",
            "--cwd",
            "/opt",
            "--json",
        ]))
        .unwrap();
        assert_eq!(parsed.mode, AutostartMode::Enable);
        assert_eq!(parsed.app_path.as_deref(), Some("/opt/Tofu"));
        assert_eq!(parsed.extra_args, svec(&["-m", "desktop.launcher"]));
        assert_eq!(parsed.cwd.as_deref(), Some("/opt"));
        assert!(parsed.json);

        let default_status = parse_autostart_args(&svec(&["--json"])).unwrap();
        assert_eq!(default_status.mode, AutostartMode::Status);
        assert!(parse_autostart_args(&svec(&["--enable", "--disable"])).is_err());
    }

    #[test]
    fn parses_config_subcommand_actions() {
        assert_eq!(
            parse_config_args(&svec(&["--json"])).unwrap().action,
            ConfigAction::Show
        );
        assert_eq!(
            parse_config_args(&svec(&["list-services", "--json"]))
                .unwrap()
                .action,
            ConfigAction::ListServices
        );
        assert_eq!(
            parse_config_args(&svec(&["remove-service", "abc123def456", "--json"]))
                .unwrap()
                .action,
            ConfigAction::RemoveService("abc123def456".into())
        );
        assert_eq!(
            parse_config_args(&svec(&[
                "set-permissions",
                "--enable",
                "--allow-write",
                "--deny-exec",
                "--json"
            ]))
            .unwrap()
            .action,
            ConfigAction::SetPermissions {
                enabled: Some(true),
                allow_all: None,
                tiers: vec![("write", true), ("exec", false)],
            }
        );
        assert!(parse_config_args(&svec(&["remove-service"])).is_err());
        assert!(parse_config_args(&svec(&["set-permissions", "--enable", "--disable"])).is_err());
        assert!(parse_config_args(&svec(&["bogus"])).is_err());
    }

    #[test]
    fn parses_host_identity_and_attach_subcommands() {
        let hi = parse_host_identity_args(&svec(&[
            "--simulate-host",
            "m1",
            "h1",
            "c1",
            "--platform=darwin",
            "--node-id",
            "n1",
            "--credential-id",
            "k1",
            "--json",
        ]))
        .unwrap();
        assert!(hi.json);
        assert_eq!(hi.platform.as_deref(), Some("darwin"));
        assert_eq!(hi.node_id.as_deref(), Some("n1"));
        assert_eq!(hi.credential_id.as_deref(), Some("k1"));
        assert!(parse_host_identity_args(&svec(&["--node-id", "n1"])).is_err());

        let att = parse_attach_args(&svec(&[
            "123456",
            "--server=https://home.example",
            "--kind",
            "computer",
            "--no-browser",
            "--relay-ports=0-0",
            "--json",
        ]))
        .unwrap();
        assert_eq!(att.input.as_deref(), Some("123456"));
        assert_eq!(att.server.as_deref(), Some("https://home.example"));
        assert_eq!(att.kind, "computer");
        assert!(!att.via_browser);
        assert_eq!(att.relay_ports, (0, 0));
        assert!(att.json);
        assert!(parse_attach_args(&svec(&[])).is_err());
        assert!(parse_attach_args(&svec(&["--stdin", "--json"])).is_ok());
    }
}
