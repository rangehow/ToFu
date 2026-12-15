//! `tofu keys` CLI for managing Personal Access Tokens (`/api/v4/keys`).
//!
//! Subcommands:
//!   tofu keys create --name <NAME> [--scopes <a,b,c>] [--rpm <N>] [--tpd <N>] [--expires-days <N>]
//!   tofu keys list
//!   tofu keys revoke <KEY_ID>
//!   tofu keys whoami

use crate::http_client::{self, percent_encode};
use crate::login_url;
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use tofu_manager::json::python_pretty;
use tofu_manager::{datapaths, envpolicy, resource_policy};

const DEFAULT_API_PORT: u16 = 15000;

struct KeysConfig {
    project: PathBuf,
    api_url: Option<String>,
    api_token_env: Option<String>,
    json: bool,
}

impl KeysConfig {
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
        let (host, port) = parse_origin(&origin)?;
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

fn parse_origin(raw: &str) -> Result<(String, u16), String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let rest = trimmed
        .strip_prefix("http://")
        .ok_or_else(|| "--api-url must start with http://".to_owned())?;
    let authority = rest.split('/').next().unwrap_or(rest);
    if let Some(h) = authority.strip_prefix('[') {
        let (addr, tail) = h
            .split_once(']')
            .ok_or_else(|| "Invalid IPv6 host".to_owned())?;
        let port = tail
            .strip_prefix(':')
            .map(|p| p.parse::<u16>().map_err(|_| "Invalid port".to_owned()))
            .transpose()?
            .unwrap_or(80);
        Ok((format!("[{addr}]"), port))
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        Ok((
            h.to_owned(),
            p.parse::<u16>().map_err(|_| "Invalid port".to_owned())?,
        ))
    } else {
        Ok((authority.to_owned(), 80))
    }
}

fn print_usage() {
    println!(
        "Usage: tofu keys <SUBCOMMAND> [OPTIONS]\n\n\
         Subcommands:\n\
           create --name <NAME> [--scopes <a,b>] [--rpm <N>] [--tpd <N>] [--expires-days <N>]\n\
           list\n\
           revoke <KEY_ID>\n\
           whoami\n\n\
         Common options:\n\
           --project <DIR>         Project root\n\
           --api-url <URL>         ToFu server origin (default http://127.0.0.1:$PORT)\n\
           --api-token-env <VAR>   Env var holding admin/API Bearer token\n\
           --json                  Output formatted JSON\n"
    );
}

fn emit_result(status: u16, resp: &Value, json_mode: bool) -> i32 {
    if !(200..300).contains(&status) {
        let detail = resp
            .get("detail")
            .or_else(|| resp.get("error").and_then(|e| e.get("message")))
            .and_then(Value::as_str)
            .unwrap_or("request failed");
        eprintln!("error (HTTP {status}): {detail}");
        return 1;
    }
    let data = resp.get("data").unwrap_or(resp);
    if json_mode {
        println!("{}", python_pretty(data));
    } else if let Some(token) = data.get("token").and_then(Value::as_str) {
        let id = data["key"]["id"]
            .as_str()
            .or_else(|| data["id"].as_str())
            .unwrap_or("");
        println!("Created API key {id}");
        println!("Token (shown once): {token}");
    } else if let Some(keys) = data.get("keys").and_then(Value::as_array) {
        if keys.is_empty() {
            println!("No API keys found.");
        } else {
            for k in keys {
                let id = k["id"].as_str().unwrap_or("-");
                let name = k["name"].as_str().unwrap_or("-");
                let rpm = k["rate_limit_rpm"].as_u64().unwrap_or(0);
                let tpd = k["rate_limit_tpd"].as_u64().unwrap_or(0);
                let scopes = k["scopes"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(",")
                    })
                    .unwrap_or_default();
                println!("{id}\t{name}\trpm={rpm}\ttpd={tpd}\tscopes=[{scopes}]");
            }
        }
    } else {
        println!("{}", python_pretty(data));
    }
    0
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

    let mut cfg = KeysConfig::new();
    let mut name: Option<String> = None;
    let mut scopes: Vec<String> = Vec::new();
    let mut rpm: Option<u64> = None;
    let mut tpd: Option<u64> = None;
    let mut expires_days: Option<u64> = None;
    let mut positional: Vec<String> = Vec::new();

    let rest = &args[1..];
    let mut i = 0;
    while i < rest.len() {
        let a = rest[i].as_str();
        match a {
            "-h" | "--help" => {
                print_usage();
                return 0;
            }
            "--json" => cfg.json = true,
            "--project" => {
                i += 1;
                if i >= rest.len() {
                    eprintln!("error: --project requires a path");
                    return 2;
                }
                cfg.project = PathBuf::from(&rest[i]);
            }
            "--api-url" => {
                i += 1;
                if i >= rest.len() {
                    eprintln!("error: --api-url requires a URL");
                    return 2;
                }
                cfg.api_url = Some(rest[i].clone());
            }
            "--api-token-env" => {
                i += 1;
                if i >= rest.len() {
                    eprintln!("error: --api-token-env requires a var name");
                    return 2;
                }
                cfg.api_token_env = Some(rest[i].clone());
            }
            "--name" => {
                i += 1;
                if i >= rest.len() {
                    eprintln!("error: --name requires a value");
                    return 2;
                }
                name = Some(rest[i].clone());
            }
            "--scopes" | "--scope" => {
                i += 1;
                if i >= rest.len() {
                    eprintln!("error: --scopes requires a comma-separated list");
                    return 2;
                }
                for part in rest[i].split(',') {
                    let s = part.trim();
                    if !s.is_empty() {
                        scopes.push(s.to_owned());
                    }
                }
            }
            "--rpm" => {
                i += 1;
                if i >= rest.len() {
                    eprintln!("error: --rpm requires an integer");
                    return 2;
                }
                match rest[i].parse::<u64>() {
                    Ok(v) => rpm = Some(v),
                    Err(_) => {
                        eprintln!("error: invalid --rpm value");
                        return 2;
                    }
                }
            }
            "--tpd" => {
                i += 1;
                if i >= rest.len() {
                    eprintln!("error: --tpd requires an integer");
                    return 2;
                }
                match rest[i].parse::<u64>() {
                    Ok(v) => tpd = Some(v),
                    Err(_) => {
                        eprintln!("error: invalid --tpd value");
                        return 2;
                    }
                }
            }
            "--expires-days" => {
                i += 1;
                if i >= rest.len() {
                    eprintln!("error: --expires-days requires an integer");
                    return 2;
                }
                match rest[i].parse::<u64>() {
                    Ok(v) => expires_days = Some(v),
                    Err(_) => {
                        eprintln!("error: invalid --expires-days value");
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
        "list" | "ls" => cfg.request("GET", "/api/v4/keys", None),
        "whoami" => cfg.request("GET", "/api/v4/keys/whoami", None),
        "create" => {
            let key_name = name
                .or_else(|| positional.first().cloned())
                .unwrap_or_default();
            if key_name.trim().is_empty() {
                eprintln!("error: --name is required for `tofu keys create`");
                return 2;
            }
            let mut body = Map::new();
            body.insert("name".into(), Value::String(key_name));
            if !scopes.is_empty() {
                body.insert("scopes".into(), json!(scopes));
            }
            if let Some(v) = rpm {
                body.insert("rate_limit_rpm".into(), Value::from(v));
            }
            if let Some(v) = tpd {
                body.insert("rate_limit_tpd".into(), Value::from(v));
            }
            if let Some(v) = expires_days {
                body.insert("expires_in_days".into(), Value::from(v));
            }
            cfg.request("POST", "/api/v4/keys", Some(&Value::Object(body)))
        }
        "revoke" | "delete" | "rm" => {
            let Some(key_id) = positional.first() else {
                eprintln!("error: KEY_ID is required for `tofu keys revoke`");
                return 2;
            };
            let path = format!("/api/v4/keys/{}", percent_encode(key_id));
            cfg.request("DELETE", &path, None)
        }
        other => {
            eprintln!("error: unknown keys subcommand `{other}`");
            print_usage();
            return 2;
        }
    };

    match result {
        Ok((status, resp)) => emit_result(status, &resp, cfg.json),
        Err(msg) => {
            eprintln!("error: {msg}");
            1
        }
    }
}
