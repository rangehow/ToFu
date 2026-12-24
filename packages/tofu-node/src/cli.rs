//! CLI entry points shared by `tofu node` (`src/main.rs`) and `tofu-node` (`src/bin/tofu_node.rs`).

use crate::commands::exec;
use crate::links::NodeLinks;
use crate::permissions::Permissions;
use crate::poll::{run_link, LinkOptions};
use crate::util::Stop;
use crate::{autostart, companion, config, host_identity, links, log, pairing, post_install, tray};
use serde_json::{json, Map, Value};
use std::process::ExitCode;
use std::time::Duration;
use tofu_resource_fabric::network::public_page::{PublicWebScope, PublicWebShare};

/// The packaged app's process capability for its own server, handed over by
/// the launcher (`packages/tofu-node/src`).
const LOCAL_CAPABILITY_ENV: &str = "TOFU_DESKTOP_AGENT_TOKEN";

const USAGE: &str = "usage: tofu node [--join PAIRING_LINK] [--server URL --bridge-token TOKEN]
                 [--allow-write] [--allow-exec] [--allow-gui] [--allow-egress]
                 [--allow-codex-login] [--allow-all] [--poll-interval SECONDS]
                 [--root NAME=PATH]... [--tray] [--local-server URL]
       tofu node autostart [--enable | --disable | --status] [--app-path PATH] [--arg ARG]... [--cwd PATH] [--json]
       tofu node config [show | identity | attachments | save-attachment | update-attachment <ID> | set-permissions | computer-control | list-roots | add-root <NAME=PATH> | remove-root <NAME> | merge-roots | save | remove-service <ID> | list-services | share-page <URL> | unshare-page <URL> | share-site <URL> | unshare-site <URL> | share-http <ID> <URL> | unshare-http <ID> <URL> | share-tcp <ID> <URL> | unshare-tcp <ID> <URL>] [--json]
       tofu node fetch <URL> [--home <attachment ID or name>] [--json]
       tofu node forward <service address or ID | public HTTP(S) URL> [--port <port>] [--home <attachment ID or name>]
       tofu node host-identity [--json]
       tofu node attach <PAIR_CODE_OR_LINK> [--server URL] [--json]
       tofu node links [parse <INPUT> | parse-status --stdin | status-rows --stdin] [--json]
       tofu node post-install [status | mark-prompted | install | check-chromium] [--data-dir DIR] [--json]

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
            // several "hosts" share one test machine, as packages/tofu-server/tests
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
        Some("companion") => return companion_main(&argv[1..]),
        Some("config") => return config_main(&argv[1..]),
        Some("fetch") => return crate::peer_page::run(&argv[1..]),
        #[cfg(unix)]
        Some("forward") => return crate::tcp_forward::run(&argv[1..]),
        Some("host-identity") => return host_identity_main(&argv[1..]),
        Some("attach") => return attach_main(&argv[1..]),
        Some("links") => return links_main(&argv[1..]),
        Some("post-install") => return post_install_main(&argv[1..]),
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
    if args.tray || args.tiers.is_empty() {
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
    // Serve until the process is stopped, watching desktop_agent.json every 1s
    // so external `set-permissions`, `add-root`, or `attach` edits hot-reload cleanly.
    let mut last_stamp = config::config_file_stamp();
    loop {
        std::thread::sleep(Duration::from_secs(1));
        sync_headless_config(&permissions, &links, &mut last_stamp);
    }
}

fn sync_headless_config(
    permissions: &crate::permissions::SharedPermissions,
    links: &NodeLinks,
    last_stamp: &mut Option<(std::time::SystemTime, u64)>,
) -> bool {
    let stamp = config::config_file_stamp();
    if stamp.is_none() || stamp == *last_stamp {
        return false;
    }
    *last_stamp = stamp;
    let cfg = config::load();
    let (_, saved_perms) = tray::load_computer_control(&cfg);
    let mut changed = false;
    if !saved_perms.is_empty() {
        let mut perms = permissions.write().unwrap_or_else(|e| e.into_inner());
        let before = perms.as_allow_map();
        tray::restore_permissions(&mut perms, &saved_perms);
        if perms.as_allow_map() != before {
            changed = true;
        }
    }
    match links.sync_from_config() {
        Ok(true) => changed = true,
        Ok(false) => {}
        Err(err) => log::warn(&format!("Could not hot-reload joined servers: {err}")),
    }
    if changed {
        log::info("Hot-reloaded external desktop_agent.json changes into headless node");
    }
    changed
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
    backend: Option<String>,
    app_path: Option<String>,
    extra_args: Vec<String>,
    cwd: Option<String>,
    json: bool,
}

const AUTOSTART_USAGE: &str =
    "usage: tofu node autostart [--enable | --disable | --status] [--backend auto|desktop|systemd] [--app-path PATH] [--arg ARG]... [--cwd PATH] [--json]";

fn parse_autostart_args(argv: &[String]) -> Result<AutostartArgs, String> {
    let mut mode: Option<AutostartMode> = None;
    let mut backend = None;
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
            "--backend" => backend = Some(next_flag_value(&mut it, flag, inline)?),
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
        backend,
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
    let use_systemd = match args.backend.as_deref() {
        None => false,
        Some(raw) => match autostart::AutostartKind::parse_linux_selector(raw) {
            Ok(autostart::AutostartKind::LinuxSystemdUser) => true,
            Ok(_) => false,
            Err(err) => return autostart_error(args.json, &err),
        },
    };
    let outcome = match args.mode {
        AutostartMode::Status => {
            if use_systemd {
                autostart::status_systemd()
            } else {
                autostart::status()
            }
        }
        AutostartMode::Disable => {
            if use_systemd {
                autostart::disable_systemd()
            } else {
                autostart::disable()
            }
        }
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
            if use_systemd {
                autostart::enable_systemd(&full_argv, &cwd)
            } else {
                autostart::enable(&full_argv, &cwd)
            }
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

const COMPANION_USAGE: &str = "usage: tofu node companion <ACTION> [OPTIONS]
  health [--server URL] [--json]
  restart [--server URL] [--json]
  logs [--open] [--json]
  update <check|apply|stage> [--channel NAME] [--manifest-url URL] [--pubkey PATH] [--json]
  quick-ask <PROMPT> [--conv ID] [--server URL] [--json]
  clipboard-to-chat [--prompt TEXT] [--conv ID] [--server URL] [--json]
  screen-to-chat [--prompt TEXT] [--conv ID] [--server URL] [--json]
  hotkey [--spec COMBO] [--json]";

fn companion_main(argv: &[String]) -> ExitCode {
    let Some(action) = argv.first().map(String::as_str) else {
        println!("{COMPANION_USAGE}");
        return ExitCode::SUCCESS;
    };
    if matches!(action, "-h" | "--help" | "help") {
        println!("{COMPANION_USAGE}");
        return ExitCode::SUCCESS;
    }
    let rest = &argv[1..];
    let mut as_json = false;
    let mut server: Option<String> = None;
    let mut conv_id: Option<String> = None;
    let mut prompt_text: Option<String> = None;
    let mut open_flag = false;
    let mut channel: Option<String> = None;
    let mut manifest_url: Option<String> = None;
    let mut pubkey: Option<std::path::PathBuf> = None;
    let mut hotkey_spec: Option<String> = None;
    let mut positional: Vec<String> = Vec::new();
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        let (flag, inline) = split_flag(arg);
        match flag {
            "--json" => as_json = true,
            "--open" => open_flag = true,
            "--server" | "--api-url" => match next_flag_value(&mut it, flag, inline) {
                Ok(v) => server = Some(v),
                Err(e) => return subcommand_usage_error("companion", COMPANION_USAGE, &e),
            },
            "--conv" => match next_flag_value(&mut it, flag, inline) {
                Ok(v) => conv_id = Some(v),
                Err(e) => return subcommand_usage_error("companion", COMPANION_USAGE, &e),
            },
            "--prompt" => match next_flag_value(&mut it, flag, inline) {
                Ok(v) => prompt_text = Some(v),
                Err(e) => return subcommand_usage_error("companion", COMPANION_USAGE, &e),
            },
            "--channel" => match next_flag_value(&mut it, flag, inline) {
                Ok(v) => channel = Some(v),
                Err(e) => return subcommand_usage_error("companion", COMPANION_USAGE, &e),
            },
            "--manifest-url" => match next_flag_value(&mut it, flag, inline) {
                Ok(v) => manifest_url = Some(v),
                Err(e) => return subcommand_usage_error("companion", COMPANION_USAGE, &e),
            },
            "--pubkey" => match next_flag_value(&mut it, flag, inline) {
                Ok(v) => pubkey = Some(std::path::PathBuf::from(v)),
                Err(e) => return subcommand_usage_error("companion", COMPANION_USAGE, &e),
            },
            "--spec" => match next_flag_value(&mut it, flag, inline) {
                Ok(v) => hotkey_spec = Some(v),
                Err(e) => return subcommand_usage_error("companion", COMPANION_USAGE, &e),
            },
            "-h" | "--help" => {
                println!("{COMPANION_USAGE}");
                return ExitCode::SUCCESS;
            }
            other if other.starts_with('-') => {
                return subcommand_usage_error(
                    "companion",
                    COMPANION_USAGE,
                    &format!("unrecognized option: {other}"),
                );
            }
            other => positional.push(other.to_owned()),
        }
    }

    match action {
        "health" => {
            let ctrl = companion::LocalServerController::new(
                companion::LocalServerConfig::from_env(server.as_deref()),
            );
            let report = ctrl.probe_health();
            if as_json {
                println!("{}", report.to_json());
            } else {
                println!(
                    "local server: {} ({}) — {}",
                    report.state.as_str(),
                    report.server_url,
                    report.detail
                );
            }
            if report.ready {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        "restart" => {
            let ctrl = companion::LocalServerController::new(
                companion::LocalServerConfig::from_env(server.as_deref()),
            );
            match ctrl.restart_server() {
                Ok(report) => {
                    if as_json {
                        println!("{}", report.to_json());
                    } else {
                        println!("{}", report.detail);
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    if as_json {
                        println!("{}", json!({"ok": false, "error": err}));
                    } else {
                        eprintln!("tofu node companion restart: {err}");
                    }
                    ExitCode::from(1)
                }
            }
        }
        "logs" => {
            let ctrl = companion::LocalServerController::new(
                companion::LocalServerConfig::from_env(server.as_deref()),
            );
            let res = if open_flag {
                ctrl.open_logs_with(companion::open_path_in_os)
            } else {
                ctrl.resolve_log_target()
            };
            match res {
                Ok(path) => {
                    if as_json {
                        println!(
                            "{}",
                            json!({"ok": true, "path": path.to_string_lossy(), "opened": open_flag})
                        );
                    } else {
                        println!("{}", path.display());
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    if as_json {
                        println!("{}", json!({"ok": false, "error": err}));
                    } else {
                        eprintln!("tofu node companion logs: {err}");
                    }
                    ExitCode::from(1)
                }
            }
        }
        "update" => {
            let sub = positional.first().map(String::as_str).unwrap_or("check");
            let svc = companion::CompanionUpdateService::new();
            let req = companion::CompanionUpdateRequest {
                channel,
                manifest_url,
                pubkey,
                stage_only: sub == "stage",
                ..companion::CompanionUpdateRequest::default()
            };
            match sub {
                "check" => match svc.check(&req) {
                    Ok(report) => {
                        if as_json {
                            println!("{}", report.to_json());
                        } else {
                            println!("{}", report.summary);
                        }
                        ExitCode::SUCCESS
                    }
                    Err(err) => {
                        if as_json {
                            println!("{}", json!({"ok": false, "error": err}));
                        } else {
                            eprintln!("tofu node companion update check: {err}");
                        }
                        ExitCode::from(1)
                    }
                },
                "apply" | "stage" => match svc.apply(&req) {
                    Ok(report) => {
                        if as_json {
                            println!("{}", report.to_json());
                        } else {
                            println!("{}", report.summary);
                        }
                        ExitCode::SUCCESS
                    }
                    Err(err) => {
                        if as_json {
                            println!("{}", json!({"ok": false, "error": err}));
                        } else {
                            eprintln!("tofu node companion update {sub}: {err}");
                        }
                        ExitCode::from(1)
                    }
                },
                other => subcommand_usage_error(
                    "companion",
                    COMPANION_USAGE,
                    &format!("unknown update action {other:?} (expected check|apply|stage)"),
                ),
            }
        }
        "quick-ask" => {
            let text = prompt_text.unwrap_or_else(|| positional.join(" "));
            let bridge = companion::QuickAskBridge::from_env(server.as_deref(), None);
            match bridge.ask_prompt(&text, conv_id.as_deref()) {
                Ok(res) => {
                    if as_json {
                        println!("{}", res.to_json());
                    } else {
                        println!("{}", res.chat_url);
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    if as_json {
                        println!("{}", json!({"ok": false, "error": err.to_string()}));
                    } else {
                        eprintln!("tofu node companion quick-ask: {err}");
                    }
                    ExitCode::from(1)
                }
            }
        }
        "clipboard-to-chat" => {
            let extra =
                prompt_text.or_else(|| (!positional.is_empty()).then(|| positional.join(" ")));
            let bridge = companion::QuickAskBridge::from_env(server.as_deref(), None);
            match bridge.clipboard_to_chat(extra.as_deref(), conv_id.as_deref()) {
                Ok(res) => {
                    if as_json {
                        println!("{}", res.to_json());
                    } else {
                        println!("{}", res.chat_url);
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    if as_json {
                        println!("{}", json!({"ok": false, "error": err.to_string()}));
                    } else {
                        eprintln!("tofu node companion clipboard-to-chat: {err}");
                    }
                    ExitCode::from(1)
                }
            }
        }
        "screen-to-chat" => {
            let extra =
                prompt_text.or_else(|| (!positional.is_empty()).then(|| positional.join(" ")));
            let bridge = companion::QuickAskBridge::from_env(server.as_deref(), None);
            match bridge.screen_to_chat(extra.as_deref(), conv_id.as_deref(), Some(1600)) {
                Ok(res) => {
                    if as_json {
                        println!("{}", res.to_json());
                    } else {
                        println!("{}", res.chat_url);
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    if as_json {
                        println!("{}", json!({"ok": false, "error": err.to_string()}));
                    } else {
                        eprintln!("tofu node companion screen-to-chat: {err}");
                    }
                    ExitCode::from(1)
                }
            }
        }
        "hotkey" => {
            let spec = match hotkey_spec {
                Some(raw) => match companion::HotkeySpec::parse(&raw) {
                    Ok(s) => s,
                    Err(err) => return subcommand_usage_error("companion", COMPANION_USAGE, &err),
                },
                None => companion::default_quick_ask_hotkey(),
            };
            let guard = companion::start_global_hotkey_listener(spec, std::sync::Arc::new(|| {}));
            if as_json {
                println!("{}", guard.status().to_json());
            } else {
                let status = guard.status().to_json();
                println!(
                    "hotkey {} -> {} ({})",
                    status["hotkey"].as_str().unwrap_or(""),
                    status["mode"].as_str().unwrap_or("unknown"),
                    status["reason"]
                        .as_str()
                        .unwrap_or(status["backend"].as_str().unwrap_or("ready"))
                );
            }
            ExitCode::SUCCESS
        }
        other => subcommand_usage_error(
            "companion",
            COMPANION_USAGE,
            &format!("unknown companion action {other:?}"),
        ),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ConfigAction {
    Show,
    Identity {
        clear_predecessor: bool,
    },
    Attachments {
        raw: bool,
    },
    SaveAttachment {
        renew_route: bool,
    },
    UpdateAttachment(String),
    ListRoots,
    AddRoot {
        name: String,
        path: String,
    },
    RemoveRoot(String),
    MergeRoots,
    SaveSnapshot,
    ComputerControl {
        set: bool,
    },
    SetPermissions {
        enabled: Option<bool>,
        allow_all: Option<bool>,
        tiers: Vec<(&'static str, bool)>,
    },
    ListServices,
    RemoveService(String),
    ShareWeb {
        url: String,
        scope: PublicWebScope,
        shared: bool,
    },
    DelegatePublicWeb {
        attachment: String,
        allowed: bool,
    },
    ShareEndpoint {
        id: String,
        url: String,
        tcp: bool,
        shared: bool,
    },
}

#[derive(Debug, PartialEq, Eq)]
struct ConfigArgs {
    action: ConfigAction,
    json: bool,
    stdin: bool,
    simulate: Option<(String, String, String)>,
    platform: Option<String>,
}

const CONFIG_USAGE: &str = "usage: tofu node config [show | identity | attachments | save-attachment | update-attachment <ID> | set-permissions | computer-control | list-roots | add-root <NAME=PATH> | remove-root <NAME> | merge-roots | save | remove-service <ID> | list-services | share-page <URL> | unshare-page <URL> | share-site <URL> | unshare-site <URL> | share-http <ID> <URL> | unshare-http <ID> <URL>] [--json]
  show                              print the node config snapshot
  identity [--clear-predecessor]    resolve & persist this host's node_id and predecessor
  attachments [--raw]               list this host's joined servers (--raw includes secrets)
  save-attachment --stdin [--renew-route]
                                    atomically save one attachment JSON from stdin
  update-attachment <ID> --stdin    atomically update fields of one attachment from stdin
  computer-control [--set --stdin]  read or persist tray computer-control state
  list-roots                        list declared shared folders (share_roots)
  add-root <NAME=PATH | NAME PATH>  persist a validated shared folder
  remove-root <NAME>                remove a declared shared folder by name
  merge-roots --stdin               merge --root NAME=PATH specs from stdin JSON
  save --stdin                      atomically replace full config snapshot from stdin JSON
  set-permissions [--enable|--disable] [--allow-write|--deny-write] [--allow-exec|--deny-exec]
                  [--allow-gui|--deny-gui] [--allow-egress|--deny-egress]
                  [--allow-codex-login|--deny-codex-login] [--allow-all|--deny-all|--read-only]
  list-services                     list this host's joined servers (secrets omitted)
  remove-service <ATTACHMENT_ID>    forget one joined server of this host
  share-page <URL>                   offer a public page to authorized Homes
  unshare-page <URL>                 withdraw the public page
  share-site <URL>                   offer public pages on the same scheme, host and port
  unshare-site <URL>                 withdraw that site
  delegate-public-web <ATTACHMENT_ID>
                                    let this paired Home review public web reads
  revoke-public-web <ATTACHMENT_ID>  withdraw its public web delegation
  share-http <ID> <URL>              offer an exact HTTP endpoint as tofu://service/<ID>
  unshare-http <ID> <URL>            withdraw that endpoint
  share-tcp <ID> <URL>               offer an exact tcp://host:port endpoint
  unshare-tcp <ID> <URL>             withdraw that endpoint";

fn parse_config_args(argv: &[String]) -> Result<ConfigArgs, String> {
    let mut json = false;
    let mut stdin = false;
    let mut raw = false;
    let mut clear_predecessor = false;
    let mut renew_route = false;
    let mut set_flag = false;
    let mut simulate = None;
    let mut platform = None;
    let mut positional: Vec<String> = Vec::new();
    let mut enabled: Option<bool> = None;
    let mut allow_all: Option<bool> = None;
    let mut tiers: Vec<(&'static str, bool)> = Vec::new();
    let mut it = argv.iter();
    while let Some(arg) = it.next() {
        let (flag, inline) = split_flag(arg);
        match flag {
            "--json" => json = true,
            "--stdin" => stdin = true,
            "--raw" => raw = true,
            "--clear-predecessor" => clear_predecessor = true,
            "--renew-route" => renew_route = true,
            "--set" => set_flag = true,
            "--platform" => platform = Some(next_flag_value(&mut it, flag, inline)?),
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
                    return Err(
                        "--allow-all and --deny-all/--read-only are mutually exclusive".into(),
                    );
                }
                allow_all = Some(true);
            }
            "--deny-all" | "--read-only" => {
                if allow_all == Some(true) {
                    return Err(
                        "--allow-all and --deny-all/--read-only are mutually exclusive".into(),
                    );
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
        "identity" => {
            if positional.len() > 1 || has_perm_flags {
                return Err("unexpected arguments for `config identity`".into());
            }
            ConfigAction::Identity { clear_predecessor }
        }
        "attachments" => {
            if positional.len() > 1 || has_perm_flags {
                return Err("unexpected arguments for `config attachments`".into());
            }
            ConfigAction::Attachments { raw }
        }
        "save-attachment" => {
            if positional.len() > 1 || has_perm_flags || !stdin {
                return Err("`config save-attachment` requires --stdin".into());
            }
            ConfigAction::SaveAttachment { renew_route }
        }
        "update-attachment" => {
            if has_perm_flags || !stdin || positional.len() != 2 || positional[1].trim().is_empty()
            {
                return Err("`config update-attachment` requires <ID> and --stdin".into());
            }
            ConfigAction::UpdateAttachment(positional[1].trim().to_string())
        }
        "list-roots" => {
            if positional.len() > 1 || has_perm_flags {
                return Err("unexpected arguments for `config list-roots`".into());
            }
            ConfigAction::ListRoots
        }
        "add-root" => {
            if has_perm_flags {
                return Err("unexpected permission flags for `config add-root`".into());
            }
            if positional.len() == 2 {
                let Some((name, path)) = positional[1].split_once('=') else {
                    return Err("`config add-root` expects <NAME=PATH> or <NAME> <PATH>".into());
                };
                ConfigAction::AddRoot {
                    name: name.trim().to_owned(),
                    path: path.trim().to_owned(),
                }
            } else if positional.len() == 3 {
                ConfigAction::AddRoot {
                    name: positional[1].trim().to_owned(),
                    path: positional[2].trim().to_owned(),
                }
            } else {
                return Err("`config add-root` expects <NAME=PATH> or <NAME> <PATH>".into());
            }
        }
        "remove-root" => {
            if has_perm_flags || positional.len() != 2 || positional[1].trim().is_empty() {
                return Err("`config remove-root` requires exactly one <NAME>".into());
            }
            ConfigAction::RemoveRoot(positional[1].trim().to_string())
        }
        "merge-roots" => {
            if positional.len() > 1 || has_perm_flags || !stdin {
                return Err("`config merge-roots` requires --stdin".into());
            }
            ConfigAction::MergeRoots
        }
        "save" => {
            if positional.len() > 1 || has_perm_flags || !stdin {
                return Err("`config save` requires --stdin".into());
            }
            ConfigAction::SaveSnapshot
        }
        "computer-control" => {
            if positional.len() > 1 || has_perm_flags || (set_flag && !stdin) {
                return Err("`config computer-control --set` requires --stdin".into());
            }
            ConfigAction::ComputerControl { set: set_flag }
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
        action @ ("share-page" | "unshare-page" | "share-site" | "unshare-site") => {
            if has_perm_flags || positional.len() != 2 {
                return Err(format!("config {action} requires one public page URL"));
            }
            ConfigAction::ShareWeb {
                url: positional[1].clone(),
                scope: if action.ends_with("-site") {
                    PublicWebScope::Site
                } else {
                    PublicWebScope::Page
                },
                shared: action.starts_with("share-"),
            }
        }
        action @ ("delegate-public-web" | "revoke-public-web") => {
            if has_perm_flags || positional.len() != 2 || positional[1].trim().is_empty() {
                return Err(format!(
                    "config {action} requires a paired Home attachment ID"
                ));
            }
            ConfigAction::DelegatePublicWeb {
                attachment: positional[1].trim().to_owned(),
                allowed: action == "delegate-public-web",
            }
        }
        action @ ("share-http" | "unshare-http" | "share-tcp" | "unshare-tcp") => {
            if has_perm_flags || positional.len() != 3 {
                return Err(format!(
                    "config {action} requires a service ID and exact endpoint"
                ));
            }
            ConfigAction::ShareEndpoint {
                id: positional[1].clone(),
                url: positional[2].clone(),
                tcp: action.ends_with("-tcp"),
                shared: action.starts_with("share-"),
            }
        }
        other => return Err(format!("unknown config action: {other:?}")),
    };
    Ok(ConfigArgs {
        action,
        json,
        stdin,
        simulate,
        platform,
    })
}

fn read_reader_bounded<R: std::io::Read>(reader: R, max_bytes: usize) -> Result<String, String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    reader
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| format!("stdin: {e}"))?;
    if bytes.len() > max_bytes {
        return Err(format!("stdin exceeds {max_bytes} byte limit"));
    }
    String::from_utf8(bytes).map_err(|e| format!("stdin: {e}"))
}

fn read_stdin_bounded() -> Result<String, String> {
    read_reader_bounded(std::io::stdin(), crate::relay::MAX_BODY)
}

fn read_stdin_json() -> Result<Value, String> {
    let raw = read_stdin_bounded()?;
    serde_json::from_str(&raw).map_err(|e| format!("invalid JSON on stdin: {e}"))
}

fn config_error(as_json: bool, sub: &str, kind: &str, message: &str) -> ExitCode {
    if as_json {
        println!("{}", json!({"error": message, "error_kind": kind}));
    } else {
        eprintln!("tofu node config {sub}: error: {message}");
    }
    ExitCode::from(1)
}

fn config_main(argv: &[String]) -> ExitCode {
    let args = match parse_config_args(argv) {
        Ok(args) => args,
        Err(message) => return subcommand_usage_error("config", CONFIG_USAGE, &message),
    };
    if let Some((machine, hostname, container)) = &args.simulate {
        let scoped = args
            .platform
            .as_deref()
            .is_none_or(|p| p.starts_with("linux"));
        host_identity::simulate_with_scope(machine, hostname, container, scoped);
    }
    match args.action {
        ConfigAction::Show => {
            let cfg = config::load();
            let (cc_enabled, cc_perms) = config::load_computer_control_from(&cfg);
            let mut effective_perms = Permissions::safe_default();
            tray::restore_permissions(&mut effective_perms, &cc_perms);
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
                println!(
                    "permissions: read=true write={} exec={} gui={} egress={} codex_login={}",
                    effective_perms.allows("write"),
                    effective_perms.allows("exec"),
                    effective_perms.allows("gui"),
                    effective_perms.allows("egress"),
                    effective_perms.allows("codex_login"),
                );
                let roots = share_roots.as_array().map(Vec::as_slice).unwrap_or(&[]);
                if roots.is_empty() {
                    println!("share_roots: (none)");
                } else {
                    println!("share_roots:");
                    for root in roots {
                        let rname = root.get("name").and_then(Value::as_str).unwrap_or("");
                        let rpath = root.get("path").and_then(Value::as_str).unwrap_or("");
                        println!("  {rname} = {rpath}");
                    }
                }
            }
            ExitCode::SUCCESS
        }
        ConfigAction::Identity { clear_predecessor } => {
            if clear_predecessor {
                if let Err(err) = config::clear_predecessor() {
                    return config_error(args.json, "identity", "io", &err);
                }
                if args.json {
                    println!("{}", json!({"cleared": true}));
                } else {
                    println!("cleared predecessor");
                }
                return ExitCode::SUCCESS;
            }
            match config::node_identity() {
                Ok(id) => {
                    if args.json {
                        println!(
                            "{}",
                            json!({"node_id": id.node_id, "predecessor": id.predecessor})
                        );
                    } else {
                        println!("node_id={}", id.node_id);
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => config_error(args.json, "identity", "io", &err),
            }
        }
        ConfigAction::Attachments { raw } => match config::attachments() {
            Ok(rows) => {
                let items: Vec<Value> = if raw {
                    rows.into_iter().map(Value::Object).collect()
                } else {
                    rows.into_iter()
                        .map(|mut row| {
                            row.shift_remove("secret");
                            Value::Object(row)
                        })
                        .collect()
                };
                if args.json {
                    println!("{}", json!({"attachments": items}));
                } else {
                    println!("{} attachments", items.len());
                }
                ExitCode::SUCCESS
            }
            Err(err) => config_error(args.json, "attachments", "io", &err),
        },
        ConfigAction::SaveAttachment { renew_route } => {
            let val = match read_stdin_json() {
                Ok(v) => v,
                Err(e) => return config_error(args.json, "save-attachment", "value", &e),
            };
            let Some(record) = val.as_object().cloned() else {
                return config_error(
                    args.json,
                    "save-attachment",
                    "value",
                    "attachment must be a JSON object",
                );
            };
            match config::save_attachment_renew(record, renew_route) {
                Ok(saved) => {
                    if args.json {
                        println!("{}", Value::Object(saved));
                    } else {
                        println!(
                            "saved {}",
                            saved.get("id").and_then(Value::as_str).unwrap_or("")
                        );
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    let kind = if err.contains("multiple saved attachments") {
                        "value"
                    } else {
                        "io"
                    };
                    config_error(args.json, "save-attachment", kind, &err)
                }
            }
        }
        ConfigAction::UpdateAttachment(id) => {
            let val = match read_stdin_json() {
                Ok(v) => v,
                Err(e) => return config_error(args.json, "update-attachment", "value", &e),
            };
            let Some(spec) = val.as_object() else {
                return config_error(
                    args.json,
                    "update-attachment",
                    "value",
                    "update payload must be a JSON object",
                );
            };
            let expected_secret = spec.get("expected_secret").and_then(Value::as_str);
            let fields = spec
                .get("fields")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            match config::update_attachment_checked(&id, expected_secret, fields) {
                Ok(updated) => {
                    let row_val = updated.map(Value::Object).unwrap_or(Value::Null);
                    if args.json {
                        println!("{}", json!({"attachment": row_val}));
                    } else {
                        println!("updated {id}");
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => config_error(args.json, "update-attachment", "io", &err),
            }
        }
        ConfigAction::ListRoots => {
            let roots = config::share_roots();
            if args.json {
                println!("{}", json!({"share_roots": roots}));
            } else if roots.is_empty() {
                println!("(no shared folders)");
            } else {
                for root in &roots {
                    println!(
                        "{}  {}",
                        root.get("name").and_then(Value::as_str).unwrap_or(""),
                        root.get("path").and_then(Value::as_str).unwrap_or(""),
                    );
                }
            }
            ExitCode::SUCCESS
        }
        ConfigAction::AddRoot { name, path } => match config::add_share_root(&name, &path) {
            Ok(roots) => {
                if args.json {
                    println!(
                        "{}",
                        json!({"name": name, "added": true, "share_roots": roots})
                    );
                } else {
                    println!("added share root {name}");
                }
                ExitCode::SUCCESS
            }
            Err(err) => config_error(args.json, "add-root", "value", &err),
        },
        ConfigAction::RemoveRoot(name) => match config::remove_share_root(&name) {
            Ok((removed, roots)) => {
                if args.json {
                    println!(
                        "{}",
                        json!({"name": name, "removed": removed, "share_roots": roots})
                    );
                } else if removed {
                    println!("removed share root {name}");
                } else {
                    println!("not found: {name}");
                }
                ExitCode::SUCCESS
            }
            Err(err) => config_error(args.json, "remove-root", "value", &err),
        },
        ConfigAction::MergeRoots => {
            let val = match read_stdin_json() {
                Ok(v) => v,
                Err(e) => return config_error(args.json, "merge-roots", "value", &e),
            };
            let existing = val.get("existing").cloned().unwrap_or_else(|| json!([]));
            let specs: Vec<String> = val
                .get("specs")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|v| v.as_str().unwrap_or("").to_string())
                        .collect()
                })
                .unwrap_or_default();
            match config::merge_cli_roots(&existing, &specs) {
                Ok(roots) => {
                    if args.json {
                        println!("{}", json!({"roots": roots}));
                    } else {
                        println!("{} roots", roots.len());
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => config_error(args.json, "merge-roots", "value", &err),
            }
        }
        ConfigAction::SaveSnapshot => {
            let val = match read_stdin_json() {
                Ok(v) => v,
                Err(e) => return config_error(args.json, "save", "value", &e),
            };
            let Some(snapshot) = val.as_object().cloned() else {
                return config_error(
                    args.json,
                    "save",
                    "value",
                    "config snapshot must be a JSON object",
                );
            };
            match config::save_snapshot(snapshot) {
                Ok(saved) => {
                    if args.json {
                        println!("{}", Value::Object(saved));
                    } else {
                        println!("saved");
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => config_error(args.json, "save", "io", &err),
            }
        }
        ConfigAction::ComputerControl { set } => {
            if set {
                let val = match read_stdin_json() {
                    Ok(v) => v,
                    Err(e) => return config_error(args.json, "computer-control", "value", &e),
                };
                let enabled = val.get("enabled").and_then(Value::as_bool).unwrap_or(false);
                let perms = val
                    .get("perms")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                match config::save_computer_control_raw(enabled, &perms) {
                    Ok(state) => {
                        if args.json {
                            println!("{state}");
                        } else {
                            println!("computer_control saved");
                        }
                        ExitCode::SUCCESS
                    }
                    Err(err) => config_error(args.json, "computer-control", "io", &err),
                }
            } else {
                let cfg = config::load();
                let (enabled, perms) = config::load_computer_control_from(&cfg);
                if args.json {
                    println!(
                        "{}",
                        json!({"enabled": enabled, "perms": Value::Object(perms)})
                    );
                } else {
                    println!("enabled={enabled}");
                }
                ExitCode::SUCCESS
            }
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
        ConfigAction::DelegatePublicWeb {
            attachment,
            allowed,
        } => {
            let action = if allowed {
                "delegate-public-web"
            } else {
                "revoke-public-web"
            };
            match config::set_public_web_delegation(&attachment, allowed) {
                Ok(changed) => {
                    if args.json {
                        println!(
                            "{}",
                            json!({"attachment_id":attachment,"delegated":allowed,"changed":changed})
                        );
                    } else if allowed {
                        println!("Paired Home {attachment} can use this node for approved public web reads.");
                    } else {
                        println!("Withdrew public web delegation for paired Home {attachment}.");
                    }
                    ExitCode::SUCCESS
                }
                Err(error) => config_error(args.json, action, "config_failed", &error),
            }
        }
        ConfigAction::ShareWeb { url, scope, shared } => {
            let action = match (scope, shared) {
                (PublicWebScope::Page, true) => "share-page",
                (PublicWebScope::Page, false) => "unshare-page",
                (PublicWebScope::Site, true) => "share-site",
                (PublicWebScope::Site, false) => "unshare-site",
            };
            let Some(share) = PublicWebShare::parse(&url, scope) else {
                return config_error(
                    args.json,
                    action,
                    "invalid_url",
                    "Use a public HTTP(S) page URL without credentials, a query, or a fragment.",
                );
            };
            let endpoint = share.page().target();
            match config::set_public_web_shared(&share, shared) {
                Ok(changed) => {
                    if args.json {
                        println!(
                            "{}",
                            json!({"url":endpoint,"shared":shared,"changed":changed})
                        );
                    } else {
                        println!(
                            "{} {}",
                            if shared { "Shared" } else { "Withdrew" },
                            endpoint
                        );
                    }
                    ExitCode::SUCCESS
                }
                Err(error) => config_error(args.json, action, "config_failed", &error),
            }
        }
        ConfigAction::ShareEndpoint {
            id,
            url,
            tcp,
            shared,
        } => {
            use tofu_resource_fabric::{
                changes,
                network::{http_service::address, tcp_service},
                ServiceId,
            };
            let action = match (tcp, shared) {
                (true, true) => "share-tcp",
                (true, false) => "unshare-tcp",
                (false, true) => "share-http",
                (false, false) => "unshare-http",
            };
            let id = match ServiceId::parse(id) {
                Ok(id) => id,
                Err(error) => {
                    return config_error(args.json, action, "invalid_service", &error.message)
                }
            };
            let (endpoint, result) = if tcp {
                let service = match changes::parse_tcp_service(&id, &url) {
                    Ok(service) => service,
                    Err(error) => {
                        return config_error(args.json, action, "invalid_service", &error)
                    }
                };
                (
                    service.endpoint().to_owned(),
                    config::set_network_export(
                        id.as_str(),
                        service.target(),
                        tcp_service::PROTOCOL,
                        shared,
                    ),
                )
            } else {
                let service = match changes::parse_http_service(&id, &url) {
                    Ok(service) => service,
                    Err(error) => {
                        return config_error(args.json, action, "invalid_service", &error)
                    }
                };
                (
                    service.endpoint().to_owned(),
                    config::set_http_service_shared(&service, shared),
                )
            };
            let address = address(&id);
            match result {
                Ok(changed) => {
                    if args.json {
                        println!(
                            "{}",
                            json!({"address": address, "endpoint": endpoint, "offered": shared, "changed": changed})
                        );
                    } else {
                        println!("{} {address}", if shared { "Offered" } else { "Withdrew" });
                    }
                    ExitCode::SUCCESS
                }
                Err(error) => config_error(args.json, action, "config_failed", &error),
            }
        }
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
            .is_none_or(|p| p.starts_with("linux"));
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
    let mut args = match parse_attach_args(argv) {
        Ok(args) => args,
        Err(message) => return subcommand_usage_error("attach", ATTACH_USAGE, &message),
    };
    let mut renew_route = true;
    if args.stdin {
        let Ok(raw) = read_stdin_bounded() else {
            return attach_error(args.json, "missing_parts");
        };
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

const LINKS_USAGE: &str = "usage: tofu node links parse <INPUT> [--json]
       tofu node links parse-status --stdin [--json]
       tofu node links status-rows --stdin [--json]";

fn links_main(argv: &[String]) -> ExitCode {
    let mut json = false;
    let mut stdin = false;
    let mut positional: Vec<String> = Vec::new();
    for arg in argv {
        match arg.as_str() {
            "--json" => json = true,
            "--stdin" => stdin = true,
            "-h" | "--help" => {
                println!("{LINKS_USAGE}");
                return ExitCode::SUCCESS;
            }
            other if other.starts_with('-') => {
                return subcommand_usage_error(
                    "links",
                    LINKS_USAGE,
                    &format!("unrecognized arguments: {other}"),
                );
            }
            other => positional.push(other.to_string()),
        }
    }
    let Some(action) = positional.first().map(String::as_str) else {
        return subcommand_usage_error(
            "links",
            LINKS_USAGE,
            "expected parse, parse-status, or status-rows",
        );
    };
    match action {
        "parse" => {
            let input = if stdin {
                let Ok(raw) = read_stdin_bounded() else {
                    return ExitCode::from(1);
                };
                raw
            } else if positional.len() >= 2 {
                positional[1..].join(" ")
            } else {
                return subcommand_usage_error("links", LINKS_USAGE, "expected <INPUT> or --stdin");
            };
            match pairing::parse_join_input(&input) {
                Ok(pairing::JoinInput::Pairing(link)) => {
                    let payload = json!({
                        "kind": "pairing",
                        "server_url": link.server_url,
                        "secret": link.secret,
                        "candidates": link.candidates,
                        "attachment_id": pairing::attachment_id(&link.server_url),
                    });
                    if json {
                        println!("{payload}");
                    } else {
                        println!("pairing {}", link.server_url);
                    }
                    ExitCode::SUCCESS
                }
                Ok(pairing::JoinInput::LegacyConnectLine { server_url, secret }) => {
                    let payload = json!({
                        "kind": "legacy",
                        "server_url": server_url,
                        "secret": secret,
                        "candidates": [server_url],
                        "attachment_id": pairing::attachment_id(&server_url),
                    });
                    if json {
                        println!("{payload}");
                    } else {
                        println!("legacy {server_url}");
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    if json {
                        println!("{}", json!({"error": err.0}));
                    } else {
                        eprintln!("tofu node links parse: error: {}", err.0);
                    }
                    ExitCode::from(1)
                }
            }
        }
        "parse-status" => {
            if !stdin {
                return subcommand_usage_error(
                    "links",
                    LINKS_USAGE,
                    "parse-status requires --stdin",
                );
            }
            let Ok(raw) = read_stdin_bounded() else {
                return ExitCode::from(1);
            };
            let mut statuses = Map::new();
            let mut lines_out = Vec::new();
            for line in raw.lines() {
                if let Some((label, status)) = links::parse_status_line(line) {
                    statuses.insert(label.clone(), status.clone());
                    lines_out.push(json!({"label": label, "status": status}));
                }
            }
            if json {
                println!(
                    "{}",
                    json!({"statuses": Value::Object(statuses), "parsed": lines_out})
                );
            } else {
                println!("parsed {} status line(s)", lines_out.len());
            }
            ExitCode::SUCCESS
        }
        "status-rows" => {
            if !stdin {
                return subcommand_usage_error(
                    "links",
                    LINKS_USAGE,
                    "status-rows requires --stdin",
                );
            }
            let spec = match read_stdin_json() {
                Ok(v) => v,
                Err(e) => return config_error(json, "links", "value", &e),
            };
            let local_url = spec.get("local_url").and_then(Value::as_str);
            let running = spec
                .get("running")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let alive = spec.get("alive").and_then(Value::as_bool).unwrap_or(false);
            let live_statuses = spec
                .get("live_statuses")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let records: Vec<Map<String, Value>> =
                match spec.get("attachments").and_then(Value::as_array) {
                    Some(arr) => arr.iter().filter_map(|v| v.as_object().cloned()).collect(),
                    None => match config::attachments() {
                        Ok(rows) => rows,
                        Err(err) => return config_error(json, "links", "io", &err),
                    },
                };
            let rows =
                links::build_status_rows(local_url, running, alive, &live_statuses, &records);
            if json {
                println!("{}", json!({"rows": rows}));
            } else {
                println!("{} rows", rows.len());
            }
            ExitCode::SUCCESS
        }
        other => {
            subcommand_usage_error("links", LINKS_USAGE, &format!("unknown action: {other:?}"))
        }
    }
}

const POST_INSTALL_USAGE: &str =
    "usage: tofu node post-install [status | mark-prompted | install | check-chromium]
                               [--data-dir DIR] [--component chromium] [--no-system]
                               [--python PATH | --frozen-exe PATH] [--timeout SECONDS] [--json]";

#[derive(Debug, PartialEq, Eq)]
enum PostInstallAction {
    Status,
    MarkPrompted,
    Install,
    CheckChromium,
}

#[derive(Debug, PartialEq, Eq)]
struct PostInstallArgs {
    action: PostInstallAction,
    data_dir: Option<String>,
    component: String,
    include_system: bool,
    python_exe: Option<String>,
    frozen_exe: Option<String>,
    timeout_secs: u64,
    json: bool,
}

fn parse_post_install_args(argv: &[String]) -> Result<PostInstallArgs, String> {
    let mut data_dir = None;
    let mut component = post_install::COMPONENT_CHROMIUM_KEY.to_string();
    let mut include_system = true;
    let mut python_exe = None;
    let mut frozen_exe = None;
    let mut timeout_secs = 600u64;
    let mut json = false;
    let mut positional: Vec<String> = Vec::new();
    let mut it = argv.iter();
    while let Some(arg) = it.next() {
        let (flag, inline) = split_flag(arg);
        match flag {
            "--data-dir" => data_dir = Some(next_flag_value(&mut it, flag, inline)?),
            "--component" => component = next_flag_value(&mut it, flag, inline)?,
            "--no-system" => include_system = false,
            "--python" => python_exe = Some(next_flag_value(&mut it, flag, inline)?),
            "--frozen-exe" => frozen_exe = Some(next_flag_value(&mut it, flag, inline)?),
            "--timeout" => {
                let raw = next_flag_value(&mut it, flag, inline)?;
                timeout_secs = raw
                    .parse()
                    .map_err(|_| format!("argument --timeout: invalid integer: {raw:?}"))?;
            }
            "--json" => json = true,
            "-h" | "--help" => {
                println!("{POST_INSTALL_USAGE}");
                std::process::exit(0);
            }
            other if other.starts_with('-') => {
                return Err(format!("unrecognized arguments: {other}"));
            }
            other => positional.push(other.to_string()),
        }
    }
    if positional.len() > 1 {
        return Err(format!("unexpected extra argument: {}", positional[1]));
    }
    let action = match positional.first().map(String::as_str).unwrap_or("status") {
        "status" => PostInstallAction::Status,
        "mark-prompted" => PostInstallAction::MarkPrompted,
        "install" => PostInstallAction::Install,
        "check-chromium" => PostInstallAction::CheckChromium,
        other => return Err(format!("unknown post-install action: {other:?}")),
    };
    Ok(PostInstallArgs {
        action,
        data_dir,
        component,
        include_system,
        python_exe,
        frozen_exe,
        timeout_secs,
        json,
    })
}

fn post_install_main(argv: &[String]) -> ExitCode {
    let args = match parse_post_install_args(argv) {
        Ok(a) => a,
        Err(msg) => return subcommand_usage_error("post-install", POST_INSTALL_USAGE, &msg),
    };
    let dir = post_install::resolve_data_dir(args.data_dir.as_deref());
    match args.action {
        PostInstallAction::Status => {
            let payload = post_install::status_json(&dir, args.include_system);
            if args.json {
                println!("{payload}");
            } else {
                println!(
                    "first_launch={} uninstalled={}",
                    payload["first_launch"], payload["uninstalled"]
                );
            }
            ExitCode::SUCCESS
        }
        PostInstallAction::MarkPrompted => match post_install::mark_prompted(&dir) {
            Ok(marker) => {
                if args.json {
                    println!(
                        "{}",
                        json!({"marked": true, "marker_path": marker.to_string_lossy()})
                    );
                } else {
                    println!("marked {}", marker.display());
                }
                ExitCode::SUCCESS
            }
            Err(err) => {
                if args.json {
                    println!("{}", json!({"error": err}));
                } else {
                    eprintln!("tofu node post-install mark-prompted: error: {err}");
                }
                ExitCode::from(1)
            }
        },
        PostInstallAction::CheckChromium => {
            let exe = post_install::chromium_executable(args.include_system);
            let installed = exe.is_some();
            if args.json {
                println!(
                    "{}",
                    json!({
                        "installed": installed,
                        "executable": exe.map(|p| p.to_string_lossy().into_owned()),
                    })
                );
            } else if let Some(path) = exe {
                println!("{}", path.display());
            } else {
                println!("not installed");
            }
            ExitCode::SUCCESS
        }
        PostInstallAction::Install => {
            if args.component != post_install::COMPONENT_CHROMIUM_KEY {
                let err = format!("unknown component: {:?}", args.component);
                if args.json {
                    println!(
                        "{}",
                        json!({"success": false, "message": format!("detail:{err}")})
                    );
                } else {
                    eprintln!("tofu node post-install install: error: {err}");
                }
                return ExitCode::from(1);
            }
            let (success, message) = post_install::install_chromium(
                args.python_exe.as_deref(),
                args.frozen_exe.as_deref(),
                args.timeout_secs,
            );
            if args.json {
                println!(
                    "{}",
                    json!({"component": args.component, "success": success, "message": message})
                );
            } else {
                println!(
                    "[{}] {}: {}",
                    if success { "OK" } else { "FAIL" },
                    post_install::COMPONENT_CHROMIUM_NAME,
                    message
                );
            }
            if success {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
    }
}

fn relay_pair_main() -> ExitCode {
    let Ok(raw) = read_stdin_bounded() else {
        println!("{}", serde_json::json!({"error": "browser_unavailable"}));
        return ExitCode::from(1);
    };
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
        assert_eq!(
            parse_config_args(&svec(&[
                "set-permissions",
                "--enable",
                "--read-only",
                "--json"
            ]))
            .unwrap()
            .action,
            ConfigAction::SetPermissions {
                enabled: Some(true),
                allow_all: Some(false),
                tiers: vec![],
            }
        );
        assert!(
            parse_config_args(&svec(&["set-permissions", "--allow-all", "--read-only"])).is_err()
        );
        assert_eq!(
            parse_config_args(&svec(&["list-roots", "--json"]))
                .unwrap()
                .action,
            ConfigAction::ListRoots
        );
        assert_eq!(
            parse_config_args(&svec(&["add-root", "work=/tmp/work", "--json"]))
                .unwrap()
                .action,
            ConfigAction::AddRoot {
                name: "work".into(),
                path: "/tmp/work".into(),
            }
        );
        assert_eq!(
            parse_config_args(&svec(&["add-root", "work", "/tmp/work", "--json"]))
                .unwrap()
                .action,
            ConfigAction::AddRoot {
                name: "work".into(),
                path: "/tmp/work".into(),
            }
        );
        assert_eq!(
            parse_config_args(&svec(&["remove-root", "work", "--json"]))
                .unwrap()
                .action,
            ConfigAction::RemoveRoot("work".into())
        );
        assert!(parse_config_args(&svec(&["add-root", "missing-eq"])).is_err());
        assert!(parse_config_args(&svec(&["remove-root"])).is_err());
        assert!(parse_config_args(&svec(&["remove-service"])).is_err());
        assert!(parse_config_args(&svec(&["set-permissions", "--enable", "--disable"])).is_err());
        assert!(parse_config_args(&svec(&["bogus"])).is_err());
    }

    #[test]
    fn headless_config_watcher_hot_reloads_permissions() {
        let _guard = config::TEST_CONFIG_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("desktop_agent.json");
        std::fs::write(
            &cfg_path,
            r#"{"computer_control":{"enabled":true,"perms":{"allow_write":false,"allow_exec":false}},"attachments":[]}"#,
        )
        .unwrap();
        let prev = std::env::var_os("TOFU_DESKTOP_CONFIG");
        std::env::set_var("TOFU_DESKTOP_CONFIG", &cfg_path);

        let perms = std::sync::Arc::new(std::sync::RwLock::new(Permissions::safe_default()));
        let links = NodeLinks::new(
            "headless-node",
            perms.clone(),
            1.0,
            std::sync::Arc::new(|| {}),
        );
        let mut stamp = config::config_file_stamp();
        assert!(!sync_headless_config(&perms, &links, &mut stamp));

        std::fs::write(
            &cfg_path,
            r#"{"computer_control":{"enabled":true,"perms":{"allow_write":true,"allow_exec":true}},"attachments":[]}"#,
        )
        .unwrap();
        assert!(sync_headless_config(&perms, &links, &mut stamp));
        assert!(perms.read().unwrap().allows("write"));
        assert!(perms.read().unwrap().allows("exec"));
        assert!(!sync_headless_config(&perms, &links, &mut stamp));

        match prev {
            Some(v) => std::env::set_var("TOFU_DESKTOP_CONFIG", v),
            None => std::env::remove_var("TOFU_DESKTOP_CONFIG"),
        }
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

    #[test]
    fn parses_extended_config_and_post_install_subcommands() {
        assert_eq!(
            parse_config_args(&svec(&["identity", "--clear-predecessor", "--json"]))
                .unwrap()
                .action,
            ConfigAction::Identity {
                clear_predecessor: true
            }
        );
        assert_eq!(
            parse_config_args(&svec(&["attachments", "--raw", "--json"]))
                .unwrap()
                .action,
            ConfigAction::Attachments { raw: true }
        );
        assert_eq!(
            parse_config_args(&svec(&[
                "save-attachment",
                "--stdin",
                "--renew-route",
                "--json"
            ]))
            .unwrap()
            .action,
            ConfigAction::SaveAttachment { renew_route: true }
        );
        assert_eq!(
            parse_config_args(&svec(&["update-attachment", "abc123", "--stdin", "--json"]))
                .unwrap()
                .action,
            ConfigAction::UpdateAttachment("abc123".into())
        );
        assert_eq!(
            parse_config_args(&svec(&["merge-roots", "--stdin", "--json"]))
                .unwrap()
                .action,
            ConfigAction::MergeRoots
        );
        assert_eq!(
            parse_config_args(&svec(&["computer-control", "--set", "--stdin", "--json"]))
                .unwrap()
                .action,
            ConfigAction::ComputerControl { set: true }
        );
        assert!(parse_config_args(&svec(&["save-attachment"])).is_err());

        let pi = parse_post_install_args(&svec(&[
            "install",
            "--data-dir",
            "/tmp/tofu",
            "--component=chromium",
            "--no-system",
            "--timeout=120",
            "--json",
        ]))
        .unwrap();
        assert_eq!(pi.action, PostInstallAction::Install);
        assert_eq!(pi.data_dir.as_deref(), Some("/tmp/tofu"));
        assert_eq!(pi.component, "chromium");
        assert!(!pi.include_system);
        assert_eq!(pi.timeout_secs, 120);
        assert!(pi.json);
        assert!(parse_post_install_args(&svec(&["bogus"])).is_err());
    }

    #[test]
    fn read_reader_bounded_enforces_limit_before_utf8_decoding() {
        struct CountingReader<'a, R> {
            inner: R,
            read: &'a mut usize,
        }
        impl<R: std::io::Read> std::io::Read for CountingReader<'_, R> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.inner.read(buf)?;
                *self.read += n;
                Ok(n)
            }
        }

        let limit = crate::relay::MAX_BODY;
        let mut exact = vec![b'a'; limit - 4];
        exact.extend_from_slice("🦀".as_bytes());
        assert_eq!(exact.len(), limit);
        let mut read_exact = 0usize;
        let out = read_reader_bounded(
            CountingReader {
                inner: std::io::Cursor::new(&exact),
                read: &mut read_exact,
            },
            limit,
        )
        .expect("exact limit valid UTF-8 succeeds");
        assert_eq!(out.len(), limit);
        assert!(out.ends_with('🦀'));
        assert_eq!(read_exact, limit);

        let mut split_utf8 = vec![b'a'; limit - 1];
        split_utf8.extend_from_slice("🦀".as_bytes());
        split_utf8.extend_from_slice(&vec![b'z'; 4096]);
        let mut read_over = 0usize;
        let Err(err) = read_reader_bounded(
            CountingReader {
                inner: std::io::Cursor::new(&split_utf8),
                read: &mut read_over,
            },
            limit,
        ) else {
            panic!("oversized stdin must fail");
        };
        assert_eq!(read_over, limit + 1);
        assert!(err.contains("exceeds"), "expected limit error, got: {err}");

        assert!(read_reader_bounded(std::io::Cursor::new(&[0xffu8, 0xfe]), limit).is_err());
    }
}
