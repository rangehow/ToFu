use crate::bounded_exec;
use crate::http_client::{self, percent_encode};
use serde_json::{json, Value};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_manager::datapaths;
use tofu_manager::envpolicy::{self, Env};
use tofu_manager::json::python_pretty;
use tofu_manager::resource_policy;

use super::config::*;

pub(super) const INSPECT_LOG_TAIL_BYTES: u64 = 4 * 1024 * 1024;
pub(super) const INSPECT_DEFAULT_LOG_LINES: usize = 50;

pub(super) struct InspectOptions {
    pub(super) conv_id: String,
    pub(super) db: Option<PathBuf>,
    pub(super) api_url: Option<String>,
    pub(super) api_token_env: Option<String>,
    pub(super) user_id: Option<i64>,
    pub(super) json: bool,
    pub(super) raw: bool,
    pub(super) full: bool,
    pub(super) tools: bool,
    pub(super) lines: usize,
    pub(super) no_logs: bool,
    pub(super) logs_dir: Option<PathBuf>,
}

pub(super) fn inspect_value(
    args: &[String],
    index: &mut usize,
    flag: &str,
) -> Result<String, String> {
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| format!("{flag} requires a value"))
}

pub(super) fn parse_inspect_options(args: &[String]) -> Result<InspectOptions, String> {
    let mut conv_id: Option<String> = None;
    let mut db = None;
    let mut api_url = None;
    let mut api_token_env = None;
    let mut user_id = None;
    let mut json = false;
    let mut raw = false;
    let mut full = false;
    let mut tools = false;
    let mut lines = INSPECT_DEFAULT_LOG_LINES;
    let mut no_logs = false;
    let mut logs_dir = None;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--db" => db = Some(PathBuf::from(inspect_value(args, &mut i, "--db")?)),
            s if s.starts_with("--db=") => db = Some(PathBuf::from(&s["--db=".len()..])),
            "--api-url" => api_url = Some(inspect_value(args, &mut i, "--api-url")?),
            s if s.starts_with("--api-url=") => api_url = Some(s["--api-url=".len()..].to_owned()),
            "--api-token-env" => {
                api_token_env = Some(inspect_value(args, &mut i, "--api-token-env")?)
            }
            s if s.starts_with("--api-token-env=") => {
                api_token_env = Some(s["--api-token-env=".len()..].to_owned())
            }
            "--user-id" => {
                let value = inspect_value(args, &mut i, "--user-id")?;
                let parsed = value
                    .trim()
                    .parse::<i64>()
                    .ok()
                    .filter(|id| *id > 0)
                    .ok_or_else(|| "--user-id must be a positive integer".to_owned())?;
                user_id = Some(parsed);
            }
            s if s.starts_with("--user-id=") => {
                let parsed = s["--user-id=".len()..]
                    .trim()
                    .parse::<i64>()
                    .ok()
                    .filter(|id| *id > 0)
                    .ok_or_else(|| "--user-id must be a positive integer".to_owned())?;
                user_id = Some(parsed);
            }
            "--lines" => lines = parse_log_lines(&inspect_value(args, &mut i, "--lines")?)?,
            s if s.starts_with("--lines=") => lines = parse_log_lines(&s["--lines=".len()..])?,
            "--logs-dir" => {
                logs_dir = Some(PathBuf::from(inspect_value(args, &mut i, "--logs-dir")?))
            }
            s if s.starts_with("--logs-dir=") => {
                logs_dir = Some(PathBuf::from(&s["--logs-dir=".len()..]))
            }
            "--no-logs" => no_logs = true,
            "--json" => json = true,
            "--raw" => {
                raw = true;
                json = true;
            }
            "--full" => full = true,
            "--tools" => tools = true,
            other if other.starts_with('-') => {
                return Err(format!("unknown option `{other}` for inspect-conversation"))
            }
            other => {
                if conv_id.is_some() {
                    return Err("inspect-conversation accepts exactly one conversation ID".into());
                }
                conv_id = Some(other.to_owned());
            }
        }
        i += 1;
    }
    let conv_id =
        conv_id.ok_or_else(|| "inspect-conversation requires a conversation ID".to_owned())?;
    if conv_id.is_empty() || conv_id.chars().count() > 256 {
        return Err("conversation ID must be 1..256 characters".into());
    }
    if raw && !json {
        json = true;
    }
    Ok(InspectOptions {
        conv_id,
        db,
        api_url,
        api_token_env,
        user_id,
        json,
        raw,
        full,
        tools,
        lines: if no_logs { 0 } else { lines },
        no_logs,
        logs_dir,
    })
}

/// Merge the project `.env` under the live process environment.
pub(super) fn inspect_environment(project: &Path) -> Env {
    let mut environment = envpolicy::read_dotenv(&project.join(".env")).unwrap_or_default();
    for (key, value) in std::env::vars() {
        environment.insert(key, value);
    }
    environment
}

fn read_inspect_log_tail<R: Read + Seek>(reader: &mut R, length: u64) -> Vec<u8> {
    if length > INSPECT_LOG_TAIL_BYTES {
        let _ = reader.seek(SeekFrom::Start(length - INSPECT_LOG_TAIL_BYTES));
    }
    let mut raw = Vec::new();
    let _ = reader
        .by_ref()
        .take(INSPECT_LOG_TAIL_BYTES)
        .read_to_end(&mut raw);
    raw
}

pub(super) fn inspect_logs(project: &Path, options: &InspectOptions) -> Value {
    if options.no_logs || options.lines == 0 {
        return json!([]);
    }
    let directory = options
        .logs_dir
        .clone()
        .unwrap_or_else(|| project.join("logs"));
    let mut matches = Vec::new();
    let Ok(entries) = std::fs::read_dir(&directory) else {
        return json!([]);
    };
    let mut paths: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|ext| ext == "log" || ext == "jsonl")
        })
        .map(|path| {
            let modified = std::fs::symlink_metadata(&path)
                .and_then(|meta| meta.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            (modified, path)
        })
        .collect();
    // Newest log files first, and newest matching lines within each file first,
    // so live runtime logs (server-console.log, native-storage-host.log) are
    // never drowned out by older alphabetically-earlier files like access.log.
    paths.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let short: String = options.conv_id.chars().take(8).collect();
    for (_, path) in paths {
        if matches.len() >= options.lines {
            break;
        }
        let Ok(mut file) = crate::companion::open_regular_nofollow(&path) else {
            continue;
        };
        let Ok(length) = file.metadata().map(|meta| meta.len()) else {
            continue;
        };
        let raw = read_inspect_log_tail(&mut file, length);
        let text = String::from_utf8_lossy(&raw);
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        for line in text.lines().rev() {
            if matches.len() >= options.lines {
                break;
            }
            let hit = line.contains(&options.conv_id)
                || (short.chars().count() >= 8 && line.contains(&short));
            if hit {
                matches.push(json!({"file": name, "line": line}));
            }
        }
    }
    Value::Array(matches)
}

pub(super) fn inspect_sqlite(
    project: &Path,
    data_dir: &Path,
    options: &InspectOptions,
) -> Result<(Value, i32), String> {
    let spec = crate::dispatch::find_dispatched_subcommand("sql-authority")
        .ok_or_else(|| "tofu-sql-authority is not in the binary catalog".to_owned())?;
    let resolved =
        crate::dispatch::resolve_binary(spec, Some(project)).map_err(|error| error.to_string())?;
    let mut command = Command::new(&resolved.path);
    command
        .arg("inspect")
        .arg("--conv-id")
        .arg(&options.conv_id)
        .arg("--json");
    if let Some(db) = &options.db {
        command.arg("--db").arg(db);
    } else {
        command.arg("--data-dir").arg(data_dir);
    }
    if let Some(user_id) = options.user_id {
        command.arg("--user-id").arg(user_id.to_string());
    }
    let output = bounded_exec::run_command_output(
        command,
        Duration::from_secs_f64(DEFAULT_STATUS_TIMEOUT_SECS),
        None,
        MAX_FRAME_BODY_BYTES,
        bounded_exec::OUTPUT_LIMIT,
    )
    .map_err(|error| format!("could not run {}: {error}", resolved.path.display()))?;
    if output.timed_out {
        return Err(format!(
            "SQLite authority inspection timed out after {DEFAULT_STATUS_TIMEOUT_SECS}s"
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = if stdout.trim().is_empty() {
            stderr
        } else {
            stdout
        };
        return Err(format!(
            "SQLite authority inspection failed: {}",
            detail.trim()
        ));
    }
    if output.stdout_truncated {
        return Err(format!(
            "SQLite authority inspection output exceeded {MAX_FRAME_BODY_BYTES} bytes"
        ));
    }
    let report: Value = serde_json::from_str(stdout.trim())
        .map_err(|error| format!("SQLite authority returned invalid JSON: {error}"))?;
    let found = !report["document"].is_null();
    Ok((report, if found { 0 } else { 2 }))
}

pub(super) fn parse_api_origin(raw: &str) -> Result<(String, u16), String> {
    let Some(rest) = raw.strip_prefix("http://") else {
        return Err("--api-url must be an http:// loopback origin".into());
    };
    let rest = rest.trim_end_matches('/');
    let (host, port) = if let Some(rest) = rest.strip_prefix('[') {
        let (host, tail) = rest
            .split_once(']')
            .ok_or_else(|| "--api-url has an invalid IPv6 host".to_owned())?;
        let port = tail
            .strip_prefix(':')
            .filter(|port| !port.is_empty())
            .map(|port| {
                port.parse::<u16>()
                    .map_err(|_| "--api-url has an invalid port".to_owned())
            })
            .transpose()?
            .unwrap_or(80);
        (format!("[{host}]"), port)
    } else if let Some((host, port)) = rest.rsplit_once(':') {
        if host.contains(':') {
            return Err("--api-url has an invalid origin; IPv6 hosts need brackets".into());
        }
        let port = port
            .parse::<u16>()
            .map_err(|_| "--api-url has an invalid port".to_owned())?;
        (host.to_owned(), port)
    } else {
        (rest.to_owned(), 80)
    };
    if !crate::login_url::is_loopback_host(&host) {
        return Err("--api-url must name a loopback address".into());
    }
    Ok((host, port))
}

pub(super) fn inspect_api(origin: &str, options: &InspectOptions) -> Result<(Value, i32), String> {
    let (host, port) = parse_api_origin(origin)?;
    let token = options
        .api_token_env
        .as_deref()
        .and_then(|name| std::env::var(name).ok())
        .map(|token| token.trim().to_owned())
        .filter(|token| !token.is_empty());
    let mut headers: Vec<(&str, String)> = Vec::new();
    if let Some(token) = &token {
        headers.push(("Authorization", format!("Bearer {token}")));
    }
    let conversation_path = format!("/api/v4/conversations/{}", percent_encode(&options.conv_id));
    let conversation = http_client::request_json_with_headers_unbounded(
        &host,
        port,
        "GET",
        &conversation_path,
        None,
        &headers,
        60.0,
    )
    .map_err(|error| format!("application API read failed: {error}"))?;
    if conversation.status == 404 {
        return Ok((
            json!({
                "source": "authenticated-application-api",
                "apiUrl": origin,
                "conversation": Value::Null,
            }),
            2,
        ));
    }
    if !(200..300).contains(&conversation.status) {
        return Err(format!(
            "application API returned HTTP {}: {}",
            conversation.status,
            conversation.raw_body.trim()
        ));
    }
    let compactions = http_client::request_json_with_headers_unbounded(
        &host,
        port,
        "GET",
        &format!("{conversation_path}/compactions"),
        None,
        &headers,
        60.0,
    )
    .ok()
    .filter(|reply| (200..300).contains(&reply.status))
    .map(|reply| reply.json)
    .unwrap_or(Value::Null);
    let tail = if options.tools {
        http_client::request_json_with_headers_unbounded(
            &host,
            port,
            "GET",
            &format!("{conversation_path}/tail?turns=20&include_tool_details=true"),
            None,
            &headers,
            60.0,
        )
        .ok()
        .filter(|reply| (200..300).contains(&reply.status))
        .map(|reply| reply.json)
        .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let mut payload = json!({
        "source": "authenticated-application-api",
        "apiUrl": origin,
        "conversation": conversation.json,
        "compactions": compactions,
    });
    if !tail.is_null() {
        payload["tail"] = tail;
    }
    Ok((payload, 0))
}

pub(super) fn inspect_summary_value<'a>(document: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|key| {
        let direct = document.get(*key);
        direct.or_else(|| document.get("data").and_then(|data| data.get(*key)))
    })
}

pub(super) fn print_inspect_summary(report: &Value, show_tools: bool) {
    let conversation = report.get("conversation").unwrap_or(&Value::Null);
    let data_doc = conversation.get("data").unwrap_or(conversation);
    let metadata = inspect_summary_value(conversation, &["metadata", "conversation"])
        .filter(|v| v.is_object())
        .unwrap_or(data_doc);
    let messages = inspect_summary_value(conversation, &["messages"])
        .and_then(Value::as_array)
        .map(Vec::len);
    println!(
        "Conversation: {}",
        metadata
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| data_doc.get("id").and_then(Value::as_str))
            .or_else(|| conversation.get("id").and_then(Value::as_str))
            .unwrap_or("(not reported)")
    );
    println!(
        "Source      : {}",
        report
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
    );
    if let Some(api) = report.get("apiUrl").and_then(Value::as_str) {
        println!("API         : {api}");
    }
    if let Some(authority) = report.get("authority") {
        println!(
            "Authority   : {} ({})",
            authority.get("path").and_then(Value::as_str).unwrap_or("?"),
            authority
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("?")
        );
    }
    if let Some(title) = metadata.get("title").and_then(Value::as_str) {
        println!("Title       : {title}");
    }
    if let Some(count) = messages {
        println!("Messages    : {count}");
    }
    if let Some(archives) = report.get("archives").and_then(Value::as_array) {
        println!("Archives    : {}", archives.len());
    }
    if let Some(attempts) = report.get("attempt_ids").and_then(Value::as_array) {
        println!("Attempts    : {}", attempts.len());
    }
    if let Some(probes) = report.get("probes").and_then(Value::as_array) {
        let hits: Vec<String> = probes
            .iter()
            .filter(|probe| probe.get("present") == Some(&Value::Bool(true)))
            .map(|probe| {
                format!(
                    "{} ({})",
                    probe.get("table").and_then(Value::as_str).unwrap_or("?"),
                    probe
                        .get("detail")
                        .and_then(Value::as_str)
                        .unwrap_or("present")
                )
            })
            .collect();
        if !hits.is_empty() {
            println!("Probes      : {}", hits.join(", "));
        }
    }
    if show_tools {
        let tail_data = report
            .get("tail")
            .and_then(|t| t.get("data").or(Some(t)))
            .unwrap_or(&Value::Null);
        if let Some(run_state) = tail_data.get("run_state").and_then(Value::as_str) {
            println!("Run state   : {run_state}");
        }
        if let Some(turns) = tail_data.get("turns").and_then(Value::as_array) {
            println!("Recent turns: {}", turns.len());
            for turn in turns {
                let role = turn.get("role").and_then(Value::as_str).unwrap_or("?");
                let status = turn.get("status").and_then(Value::as_str).unwrap_or("?");
                let tid = turn.get("turn_id").and_then(Value::as_str).unwrap_or("?");
                let tools = turn.get("tools").and_then(Value::as_array);
                let tool_count = tools.map(Vec::len).unwrap_or(0);
                println!("  [{role}/{status}] {tid} (tools={tool_count})");
                if let Some(tools) = tools {
                    for tool in tools {
                        let name = tool
                            .get("name")
                            .or_else(|| tool.get("tool"))
                            .and_then(Value::as_str)
                            .unwrap_or("?");
                        let tstatus = tool.get("status").and_then(Value::as_str).unwrap_or("?");
                        let args_str = tool
                            .get("args_preview")
                            .or_else(|| tool.get("arguments"))
                            .map(|v| match v {
                                Value::String(s) => s.clone(),
                                other => other.to_string(),
                            })
                            .unwrap_or_default();
                        let clipped: String = args_str.chars().take(160).collect();
                        if clipped.is_empty() {
                            println!("    - {name} ({tstatus})");
                        } else {
                            println!("    - {name} ({tstatus}): {clipped}");
                        }
                    }
                }
            }
        } else if let Some(msgs) =
            inspect_summary_value(conversation, &["messages"]).and_then(Value::as_array)
        {
            for msg in msgs.iter().rev().take(20).rev() {
                if let Some(rounds) = msg.get("toolRounds").and_then(Value::as_array) {
                    if !rounds.is_empty() {
                        let mid = msg.get("_msgId").and_then(Value::as_str).unwrap_or("?");
                        println!("  [assistant] {mid} (toolRounds={})", rounds.len());
                        for r in rounds {
                            let name = r.get("toolName").and_then(Value::as_str).unwrap_or("?");
                            let status = r.get("status").and_then(Value::as_str).unwrap_or("?");
                            println!("    - {name} ({status})");
                        }
                    }
                }
            }
        }
    }
    let logs = report.get("logs").and_then(Value::as_array);
    println!("Log lines   : {}", logs.map(Vec::len).unwrap_or(0));
    if let Some(logs) = logs {
        for row in logs.iter().take(10) {
            println!(
                "  {}: {}",
                row.get("file").and_then(Value::as_str).unwrap_or("?"),
                row.get("line").and_then(Value::as_str).unwrap_or("")
            );
        }
    }
}

pub(super) fn cmd_inspect_conversation(config: &CtlConfig, args: &[String]) -> i32 {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("Usage: tofu ctl inspect-conversation CONVERSATION_ID [--db PATH | --api-url URL] [--api-token-env NAME] [--user-id N] [--tools] [--json] [--full] [--raw] [--lines N | --no-logs] [--logs-dir DIR]");
        return 0;
    }
    let mut options = match parse_inspect_options(args) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("error: {error}");
            return 2;
        }
    };
    // `--json` is also a `tofu ctl` global flag, so it may be consumed before
    // the action arguments reach this parser.
    if config.json {
        options.json = true;
    }
    let project = config.canonical_project();
    let environment = inspect_environment(&project);
    let data_dir = datapaths::runtime_base(&project, &environment).join("data");
    let api_origin = if let Some(api) = &options.api_url {
        Some(api.clone())
    } else if options.db.is_none() {
        match resource_policy::deployment_storage_backend(&project, &environment) {
            Ok(backend) if backend == "sqlite" => None,
            Ok(_) => {
                let port = environment
                    .get("PORT")
                    .and_then(|port| envpolicy::valid_port(port))
                    .unwrap_or(15000);
                Some(format!("http://127.0.0.1:{port}"))
            }
            Err(error) => {
                eprintln!("error: cannot resolve the configured storage backend: {error}");
                return 1;
            }
        }
    } else {
        None
    };
    let inspected = match (&options.db, &api_origin) {
        (Some(_), _) => inspect_sqlite(&project, &data_dir, &options),
        (None, Some(origin)) => inspect_api(origin, &options),
        (None, None) => inspect_sqlite(&project, &data_dir, &options),
    };
    let (mut report, code) = match inspected {
        Ok(inspected) => inspected,
        Err(error) => {
            eprintln!("error: {error}");
            return 1;
        }
    };
    report["logs"] = inspect_logs(&project, &options);
    if code == 2 {
        if options.json {
            println!("{}", python_pretty(&report));
        } else {
            eprintln!("Conversation not found: {}", options.conv_id);
        }
        return 2;
    }
    if options.json {
        if options.raw {
            println!(
                "{}",
                python_pretty(report.get("conversation").unwrap_or(&Value::Null))
            );
        } else {
            println!("{}", python_pretty(&report));
        }
    } else if options.full {
        println!("{}", python_pretty(&report));
    } else {
        print_inspect_summary(&report, options.tools);
    }
    if options.no_logs && !options.json {
        eprintln!("(--no-logs: matching log lines were not scanned)");
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspect_options_supports_tools_and_logs_prioritize_newest_files_and_lines() {
        let parsed = parse_inspect_options(&[
            "coordinator-abc12345".to_owned(),
            "--tools".to_owned(),
            "--lines".to_owned(),
            "3".to_owned(),
        ])
        .expect("parse --tools");
        assert!(parsed.tools);
        assert_eq!(parsed.conv_id, "coordinator-abc12345");
        assert_eq!(parsed.lines, 3);

        let dir = std::env::temp_dir().join(format!("tofu-ctl-logs-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let old_log = dir.join("access.log");
        let new_log = dir.join("server-console.log");
        std::fs::write(&old_log, "2026-12-01 old line coordinator-abc12345\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(
            &new_log,
            "2026-12-14 line-1 coordinator-abc12345\n2026-12-14 line-2 coordinator-abc12345\n",
        )
        .unwrap();

        let opts = InspectOptions {
            conv_id: "coordinator-abc12345".to_owned(),
            db: None,
            api_url: None,
            api_token_env: None,
            user_id: None,
            json: false,
            raw: false,
            full: false,
            tools: true,
            lines: 2,
            no_logs: false,
            logs_dir: Some(dir.clone()),
        };
        let logs = inspect_logs(&dir, &opts);
        let arr = logs.as_array().expect("logs array");
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["file"], "server-console.log");
        assert!(arr[0]["line"].as_str().unwrap().contains("line-2"));
        assert!(arr[1]["line"].as_str().unwrap().contains("line-1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_api_origin_accepts_ipv4_mapped_loopback_only() {
        assert_eq!(
            parse_api_origin("http://[::ffff:127.0.0.1]:15000").unwrap(),
            ("[::ffff:127.0.0.1]".to_owned(), 15000)
        );
        assert_eq!(
            parse_api_origin("http://[::1]:15000").unwrap(),
            ("[::1]".to_owned(), 15000)
        );
        assert_eq!(
            parse_api_origin("http://127.0.0.1:15000").unwrap(),
            ("127.0.0.1".to_owned(), 15000)
        );
        assert!(parse_api_origin("http://[::ffff:1.1.1.1]:15000").is_err());
        assert!(parse_api_origin("http://[::ffff:10.0.0.1]:15000").is_err());
        assert!(parse_api_origin("http://[::127.0.0.1]:15000").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn w28_inspect_logs_skips_symlink_and_fifo_and_caps_tail() {
        use std::io::Write;
        use std::os::unix::fs::symlink;
        use std::sync::mpsc;

        let dir = tempfile::tempdir().unwrap();
        let logs_dir = dir.path().join("logs");
        std::fs::create_dir_all(&logs_dir).unwrap();

        let outside = dir.path().join("secret.log");
        std::fs::write(&outside, "2026-12-17 conv-secret-11111111\n").unwrap();
        symlink(&outside, logs_dir.join("link.log")).unwrap();

        let fifo = logs_dir.join("hang.log");
        let status = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(status.success(), "mkfifo failed: {status}");

        let make_opts = |conv_id: &str| InspectOptions {
            conv_id: conv_id.to_owned(),
            db: None,
            api_url: None,
            api_token_env: None,
            user_id: None,
            json: false,
            raw: false,
            full: false,
            tools: false,
            lines: 10,
            no_logs: false,
            logs_dir: Some(logs_dir.clone()),
        };

        let root_clone = dir.path().to_path_buf();
        let opts = make_opts("conv-secret-11111111");
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(inspect_logs(&root_clone, &opts));
        });
        let found = match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(val) => val,
            Err(_) => {
                let _ = std::fs::OpenOptions::new().write(true).open(&fifo);
                let _ = handle.join();
                panic!("inspect_logs blocked on FIFO");
            }
        };
        handle.join().unwrap();
        assert_eq!(found, json!([]), "symlink target must not be read: {found}");

        let big = logs_dir.join("big.log");
        let mut f = std::fs::File::create(&big).unwrap();
        f.write_all(b"conv-old-22222222\n").unwrap();
        let pad = vec![b'x'; INSPECT_LOG_TAIL_BYTES as usize + 1024];
        f.write_all(&pad).unwrap();
        f.write_all(b"\nconv-new-33333333\n").unwrap();
        drop(f);

        assert_eq!(
            inspect_logs(dir.path(), &make_opts("conv-old-22222222")),
            json!([])
        );
        let tail_hits = inspect_logs(dir.path(), &make_opts("conv-new-33333333"));
        assert_eq!(tail_hits.as_array().unwrap().len(), 1);
    }

    #[test]
    fn w28_read_inspect_log_tail_caps_growing_reader() {
        let mut cursor = std::io::Cursor::new(vec![b'x'; INSPECT_LOG_TAIL_BYTES as usize + 512]);
        let raw = read_inspect_log_tail(&mut cursor, 0);
        assert_eq!(raw.len(), INSPECT_LOG_TAIL_BYTES as usize);
    }
}
