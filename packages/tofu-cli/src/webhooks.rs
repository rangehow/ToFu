//! `tofu webhooks` CLI for managing signed outbound webhook subscriptions
//! (`/api/v4/webhooks/*`).
//!
//! Subcommands:
//!   tofu webhooks list
//!   tofu webhooks create --url <URL> [--channel <CH>] [--task-id <ID>] [--events <e1,e2>]
//!   tofu webhooks update <ID> [--url <URL>] [--channel <CH>] [--task-id <ID>] [--events <e1,e2>] [--enable|--disable] [--rotate-secret]
//!   tofu webhooks delete <ID>
//!   tofu webhooks test <ID>
//!   tofu webhooks deliveries <ID> [--limit <N>]

use crate::http_client::{self, percent_encode};
use crate::login_url;
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use tofu_manager::json::python_pretty;
use tofu_manager::{datapaths, envpolicy, resource_policy};

const DEFAULT_API_PORT: u16 = 15000;

struct WebhooksConfig {
    project: PathBuf,
    api_url: Option<String>,
    api_token_env: Option<String>,
    json: bool,
}

impl WebhooksConfig {
    fn new() -> Self {
        Self {
            project: crate::resolve_project_root(None),
            api_url: std::env::var("TOFU_API_URL")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            api_token_env: None,
            json: false,
        }
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(u16, Value), String> {
        let project = std::fs::canonicalize(&self.project).unwrap_or_else(|_| self.project.clone());
        let mut env = resource_policy::read_project_dotenv(&project);
        for (k, v) in envpolicy::process_environment() {
            env.insert(k, v);
        }
        let data_dir = datapaths::runtime_base(&project, &env).join("data");
        let origin = self.api_url.clone().unwrap_or_else(|| {
            let port = env
                .get("PORT")
                .and_then(|p| envpolicy::valid_port(p))
                .unwrap_or(DEFAULT_API_PORT);
            format!("http://127.0.0.1:{port}")
        });
        let trimmed = origin.trim().trim_end_matches('/');
        let rest = trimmed
            .strip_prefix("http://")
            .ok_or_else(|| "--api-url must start with http://".to_owned())?;
        let authority = rest.split('/').next().unwrap_or(rest);
        let (host, port) = if let Some(h) = authority.strip_prefix('[') {
            let (addr, tail) = h
                .split_once(']')
                .ok_or_else(|| "Invalid IPv6 host".to_owned())?;
            let port = tail
                .strip_prefix(':')
                .map(|p| p.parse::<u16>().map_err(|_| "Invalid port".to_owned()))
                .transpose()?
                .unwrap_or(80);
            (format!("[{addr}]"), port)
        } else if let Some((h, p)) = authority.rsplit_once(':') {
            (
                h.to_owned(),
                p.parse::<u16>().map_err(|_| "Invalid port".to_owned())?,
            )
        } else {
            (authority.to_owned(), 80)
        };
        let mut headers = Vec::new();
        let token = self
            .api_token_env
            .as_deref()
            .and_then(|v| std::env::var(v).ok())
            .or_else(|| std::env::var("TOFU_API_TOKEN").ok())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                let loopback = host == "[::1]"
                    || host.eq_ignore_ascii_case("localhost")
                    || host
                        .parse::<std::net::Ipv4Addr>()
                        .is_ok_and(|ip| ip.is_loopback());
                if loopback {
                    login_url::read_first_run_token(&data_dir)
                        .ok()
                        .map(|(tok, _)| tok)
                } else {
                    None
                }
            });
        if let Some(tok) = token {
            headers.push(("Authorization", format!("Bearer {tok}")));
        }
        let resp =
            http_client::request_json_with_headers(&host, port, method, path, body, &headers, 30.0)
                .map_err(|e| e.to_string())?;
        Ok((resp.status, resp.json))
    }
}

fn print_usage() {
    println!(
        "Usage: tofu webhooks <SUBCOMMAND> [OPTIONS]\n\n\
         Subcommands:\n\
           list\n\
           create --url <URL> [--channel <CH>] [--task-id <ID>] [--events <e1,e2>]\n\
           update <ID> [--url <URL>] [--channel <CH>] [--task-id <ID>] [--events <e1,e2>] [--enable|--disable] [--rotate-secret]\n\
           delete <ID>\n\
           test <ID>\n\
           deliveries <ID> [--limit <N>]\n\n\
         Common options:\n\
           --project <DIR>         Project root\n\
           --api-url <URL>         ToFu server origin\n\
           --api-token-env <VAR>   Env var holding Bearer token\n\
           --json                  Output formatted JSON\n"
    );
}

pub fn run(args: &[String]) -> i32 {
    let Some(sub) = args.first().map(String::as_str) else {
        print_usage();
        return 2;
    };
    if matches!(sub, "-h" | "--help" | "help") {
        print_usage();
        return 0;
    }

    let mut cfg = WebhooksConfig::new();
    let mut url: Option<String> = None;
    let mut channel: Option<String> = None;
    let mut task_id: Option<String> = None;
    let mut events: Option<Vec<String>> = None;
    let mut disabled: Option<bool> = None;
    let mut rotate_secret = false;
    let mut limit: Option<usize> = None;
    let mut positional: Vec<String> = Vec::new();

    let rest = &args[1..];
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            "--json" => cfg.json = true,
            "--project" => {
                i += 1;
                if i >= rest.len() {
                    return 2;
                }
                cfg.project = PathBuf::from(&rest[i]);
            }
            "--api-url" => {
                i += 1;
                if i >= rest.len() {
                    return 2;
                }
                cfg.api_url = Some(rest[i].clone());
            }
            "--api-token-env" => {
                i += 1;
                if i >= rest.len() {
                    return 2;
                }
                cfg.api_token_env = Some(rest[i].clone());
            }
            "--url" => {
                i += 1;
                if i >= rest.len() {
                    return 2;
                }
                url = Some(rest[i].clone());
            }
            "--channel" => {
                i += 1;
                if i >= rest.len() {
                    return 2;
                }
                channel = Some(rest[i].clone());
            }
            "--task-id" => {
                i += 1;
                if i >= rest.len() {
                    return 2;
                }
                task_id = Some(rest[i].clone());
            }
            "--events" | "--event-types" => {
                i += 1;
                if i >= rest.len() {
                    return 2;
                }
                events = Some(
                    rest[i]
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect(),
                );
            }
            "--disable" => disabled = Some(true),
            "--enable" => disabled = Some(false),
            "--rotate-secret" => rotate_secret = true,
            "--limit" => {
                i += 1;
                if i >= rest.len() {
                    return 2;
                }
                match rest[i].parse::<usize>() {
                    Ok(v) => limit = Some(v),
                    Err(_) => {
                        eprintln!("error: invalid --limit");
                        return 2;
                    }
                }
            }
            other if !other.starts_with('-') => positional.push(other.to_owned()),
            other => {
                eprintln!("error: unknown option `{other}`");
                return 2;
            }
        }
        i += 1;
    }

    let result = match sub {
        "list" | "ls" => cfg.request("GET", "/api/v4/webhooks", None),
        "create" => {
            let Some(target_url) = url.or_else(|| positional.first().cloned()) else {
                eprintln!("error: --url is required for `tofu webhooks create`");
                return 2;
            };
            let mut body = Map::new();
            body.insert("url".into(), Value::String(target_url));
            if let Some(c) = channel {
                body.insert("channel".into(), Value::String(c));
            }
            if let Some(t) = task_id {
                body.insert("task_id".into(), Value::String(t));
            }
            if let Some(ev) = events {
                body.insert("event_types".into(), json!(ev));
            }
            cfg.request("POST", "/api/v4/webhooks", Some(&Value::Object(body)))
        }
        "update" | "patch" => {
            let Some(sub_id) = positional.first() else {
                eprintln!("error: subscription ID is required for `tofu webhooks update`");
                return 2;
            };
            let mut body = Map::new();
            if let Some(u) = url {
                body.insert("url".into(), Value::String(u));
            }
            if let Some(c) = channel {
                body.insert("channel".into(), Value::String(c));
            }
            if let Some(t) = task_id {
                body.insert("task_id".into(), Value::String(t));
            }
            if let Some(ev) = events {
                body.insert("event_types".into(), json!(ev));
            }
            if let Some(d) = disabled {
                body.insert("disabled".into(), Value::Bool(d));
            }
            if rotate_secret {
                body.insert("rotate_secret".into(), Value::Bool(true));
            }
            let path = format!("/api/v4/webhooks/{}", percent_encode(sub_id));
            cfg.request("PATCH", &path, Some(&Value::Object(body)))
        }
        "delete" | "rm" => {
            let Some(sub_id) = positional.first() else {
                eprintln!("error: subscription ID is required for `tofu webhooks delete`");
                return 2;
            };
            let path = format!("/api/v4/webhooks/{}", percent_encode(sub_id));
            cfg.request("DELETE", &path, None)
        }
        "test" => {
            let Some(sub_id) = positional.first() else {
                eprintln!("error: subscription ID is required for `tofu webhooks test`");
                return 2;
            };
            let path = format!("/api/v4/webhooks/{}/test", percent_encode(sub_id));
            cfg.request("POST", &path, Some(&json!({})))
        }
        "deliveries" => {
            let Some(sub_id) = positional.first() else {
                eprintln!("error: subscription ID is required for `tofu webhooks deliveries`");
                return 2;
            };
            let mut path = format!("/api/v4/webhooks/{}/deliveries", percent_encode(sub_id));
            if let Some(n) = limit {
                path.push_str(&format!("?limit={n}"));
            }
            cfg.request("GET", &path, None)
        }
        other => {
            eprintln!("error: unknown webhooks subcommand `{other}`");
            print_usage();
            return 2;
        }
    };

    match result {
        Ok((status, resp)) if (200..300).contains(&status) => {
            let data = resp.get("data").unwrap_or(&resp);
            println!("{}", python_pretty(data));
            0
        }
        Ok((status, resp)) => {
            let detail = resp
                .get("detail")
                .and_then(Value::as_str)
                .unwrap_or("request failed");
            eprintln!("error (HTTP {status}): {detail}");
            1
        }
        Err(msg) => {
            eprintln!("error: {msg}");
            1
        }
    }
}
