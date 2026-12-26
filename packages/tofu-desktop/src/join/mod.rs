//! Zero-friction desktop Resource Fabric enrollment (`tofu://pair?link=...`
//! and `Tofu --join <link>`).

mod html;
pub(crate) mod server;

pub use html::render_join_html;

use crate::launcher;
use crate::shell::{self, DesktopLang, DesktopSurfaceOptions, SurfaceKind};
use crate::DesktopHost;
use serde_json::{json, Value};
use server::{DesktopJoinServer, JoinCancelHandle, JoinExecutor, JoinRequestOptions, JoinResult};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tofu_desktop_shell::WindowFrameStyle;

pub(crate) use crate::shell::html_escape;
pub(crate) use crate::EMBEDDED_FAVICON_SVG;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedJoinTarget {
    pub pairing_link: String,
    pub server_url: String,
    pub via_candidates: Vec<String>,
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3])
                    .ok()
                    .and_then(|h| u8::from_str_radix(h, 16).ok());
                match hex {
                    Some(b) => {
                        out.push(b);
                        i += 3;
                    }
                    None => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_qsl(text: &str) -> Vec<(String, String)> {
    text.split('&')
        .filter(|part| !part.is_empty())
        .map(|part| match part.split_once('=') {
            Some((k, v)) => (percent_decode(k), percent_decode(v)),
            None => (percent_decode(part), String::new()),
        })
        .collect()
}

fn normalize_http_base(value: &str) -> Result<String, &'static str> {
    let raw = value.trim();
    if raw.is_empty() || raw.chars().any(|c| c.is_whitespace() || (c as u32) < 32) {
        return Err("bad_url");
    }
    let Some((raw_scheme, rest)) = raw.split_once("://") else {
        return Err("bad_url");
    };
    let scheme = raw_scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err("bad_url");
    }
    let without_frag = rest.split('#').next().unwrap_or("");
    let without_query = without_frag.split('?').next().unwrap_or("");
    let (netloc, path) = match without_query.find('/') {
        Some(idx) => (&without_query[..idx], &without_query[idx..]),
        None => (without_query, ""),
    };
    if netloc.is_empty() || netloc.contains('@') {
        return Err("bad_url");
    }
    let host_ok = if let Some(inner) = netloc.strip_prefix('[') {
        inner.split_once(']').is_some_and(|(h, _)| !h.is_empty())
    } else {
        !netloc.contains(']') && !netloc.split(':').next().unwrap_or("").is_empty()
    };
    if !host_ok {
        return Err("bad_url");
    }
    Ok(format!("{scheme}://{netloc}{}", path.trim_end_matches('/')))
}

fn validate_pairing_link(raw: &str) -> Result<ParsedJoinTarget, &'static str> {
    let trimmed = raw.trim();
    let Some((head, fragment)) = trimmed.split_once('#') else {
        return Err("not_a_pairing_link");
    };
    let fields = parse_qsl(fragment.replace('?', "&").trim_start_matches('/'));
    let secrets: Vec<&String> = fields
        .iter()
        .filter(|(k, _)| k.rsplit('/').next() == Some("tofu-pair"))
        .map(|(_, v)| v)
        .collect();
    if secrets.len() != 1 {
        return Err("not_a_pairing_link");
    }
    let secret = secrets[0].trim();
    let len = secret.chars().count();
    if !(6..=64).contains(&len)
        || !secret
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err("bad_secret");
    }
    let server_url = normalize_http_base(head)?;
    let mut via_candidates = Vec::new();
    for (key, value) in &fields {
        if key == "via" {
            let candidate = normalize_http_base(value)?;
            if candidate != server_url && !via_candidates.contains(&candidate) {
                via_candidates.push(candidate);
            }
        }
    }
    via_candidates.truncate(8);
    Ok(ParsedJoinTarget {
        pairing_link: trimmed.to_owned(),
        server_url,
        via_candidates,
    })
}

/// Returns true when `arg` begins with the `tofu://` custom protocol scheme.
pub fn is_tofu_uri(arg: &str) -> bool {
    let trimmed = arg.trim();
    trimmed
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("tofu://"))
}

/// Parse either a `tofu://pair?link=...` custom protocol URI or a direct
/// HTTP(S) pairing link (`https://server/#tofu-pair=...`).
pub fn parse_join_target(raw: &str) -> Result<ParsedJoinTarget, String> {
    let trimmed = raw.trim();
    if is_tofu_uri(trimmed) {
        let rest = &trimmed[7..];
        let (authority, query_and_frag) = match rest.split_once('?') {
            Some((a, q)) => (a, Some(q)),
            None => (rest.split('#').next().unwrap_or(rest), None),
        };
        let action = authority.trim_end_matches('/').to_ascii_lowercase();
        if action != "pair" {
            return Err(format!("unsupported tofu:// action `{action}`"));
        }
        let query = query_and_frag
            .map(|q| q.split('#').next().unwrap_or(q))
            .unwrap_or("");
        let link = parse_qsl(query)
            .into_iter()
            .find(|(k, _)| k == "link")
            .map(|(_, v)| v)
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| "missing `link` parameter in tofu://pair URI".to_owned())?;
        return validate_pairing_link(&link).map_err(|code| code.to_owned());
    }
    validate_pairing_link(trimmed).map_err(|code| code.to_owned())
}

pub(crate) fn localized_join_error(code: &str, lang: DesktopLang) -> String {
    let zh = lang.is_zh();
    match code {
        "not_a_pairing_link" | "bad_secret" => {
            if zh {
                "配对链接格式无效，请回到服务器页面重新生成一次。"
            } else {
                "Invalid pairing link. Please generate a fresh link on the server."
            }
            .to_owned()
        }
        "bad_url" => {
            if zh {
                "服务器地址必须是 http:// 或 https:// 开头。"
            } else {
                "Server address must start with http:// or https://."
            }
            .to_owned()
        }
        "invalid_code" => {
            if zh {
                "配对码已失效或已被使用，请回到服务器页面点击「新验证码」重试。"
            } else {
                "This pairing code expired or was already used. Generate a new code on the server."
            }
            .to_owned()
        }
        "rate_limited" => {
            if zh {
                "尝试过于频繁，请稍候几分钟再试。"
            } else {
                "Too many pairing attempts. Wait a few minutes and try again."
            }
            .to_owned()
        }
        "browser_unavailable" => {
            if zh {
                "无法通过当前浏览器中继完成配对。请保持已登录的服务器页面处于打开状态后重试。"
            } else {
                "Could not reach the signed-in server tab for relay pairing. Keep the server page open and retry."
            }
            .to_owned()
        }
        "unreachable" => {
            if zh {
                "暂时无法连接到服务器。如果服务器在登录墙或内网后，请保持服务器网页标签页打开后重试。"
            } else {
                "Could not reach the server. If it sits behind an SSO login wall, keep the signed-in server tab open and retry."
            }
            .to_owned()
        }
        other => {
            if let Some(status) = other.strip_prefix("http_") {
                if zh {
                    format!("服务器返回了 HTTP {status}，请确认服务器正常运行。")
                } else {
                    format!("Server answered HTTP {status}. Verify the server is healthy.")
                }
            } else {
                other.to_owned()
            }
        }
    }
}

pub(crate) fn run_node_json_command_cancellable(
    node_bin: &Path,
    args: &[&str],
    cancel: &Arc<JoinCancelHandle>,
) -> Result<Value, String> {
    run_node_json_command_with_stdin_cancellable(node_bin, args, None, cancel)
}

fn run_node_json_command_with_stdin_cancellable(
    node_bin: &Path,
    args: &[&str],
    stdin_payload: Option<&[u8]>,
    cancel: &Arc<JoinCancelHandle>,
) -> Result<Value, String> {
    if cancel.is_cancelled() {
        return Err("cancelled".into());
    }
    let mut cmd = Command::new(node_bin);
    cmd.args(args)
        .stdin(if stdin_payload.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    tofu_desktop_shell::configure_background_command(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|err| format!("failed to launch {}: {err}", node_bin.display()))?;
    if let Some(payload) = stdin_payload {
        if let Some(mut stdin) = child.stdin.take() {
            if let Err(err) = stdin.write_all(payload) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "failed writing stdin to {}: {err}",
                    node_bin.display()
                ));
            }
        }
    }
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stdout_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stderr_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });

    {
        let mut guard = cancel
            .active_child
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if cancel.is_cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            drop(guard);
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            return Err("cancelled".into());
        }
        *guard = Some(child);
    }

    let status = loop {
        let mut guard = cancel
            .active_child
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if cancel.is_cancelled() {
            if let Some(mut running) = guard.take() {
                let _ = running.kill();
                let _ = running.wait();
            }
            drop(guard);
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            return Err("cancelled".into());
        }
        let Some(running) = guard.as_mut() else {
            drop(guard);
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            return Err("cancelled".into());
        };
        match running.try_wait() {
            Ok(Some(st)) => {
                guard.take();
                break st;
            }
            Ok(None) => {
                let _ = cancel
                    .wake
                    .wait_timeout(guard, Duration::from_millis(25))
                    .unwrap_or_else(|e| e.into_inner());
            }
            Err(err) => {
                if let Some(mut running) = guard.take() {
                    let _ = running.kill();
                    let _ = running.wait();
                }
                drop(guard);
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(format!("failed waiting on {}: {err}", node_bin.display()));
            }
        }
    };

    let stdout_bytes = stdout_reader.join().unwrap_or_default();
    let stderr_bytes = stderr_reader.join().unwrap_or_default();
    let stdout = String::from_utf8_lossy(&stdout_bytes).trim().to_owned();
    let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_owned();
    let parsed = serde_json::from_str::<Value>(&stdout).ok();
    if status.success() {
        return Ok(parsed.unwrap_or_else(|| json!({ "raw": stdout })));
    }
    if let Some(code) = parsed
        .as_ref()
        .and_then(|v| v.get("error"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Err(code.to_owned());
    }
    if !stderr.is_empty() {
        Err(stderr)
    } else if !stdout.is_empty() {
        Err(stdout)
    } else {
        Err(format!("tofu-node exited with status {status}"))
    }
}

pub(crate) fn derive_share_root_name(folder: &str) -> String {
    let raw = Path::new(folder.trim())
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("shared");
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '/' | '\\' | ':'))
        .take(96)
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." || cleaned.contains("..") {
        "shared".to_owned()
    } else {
        cleaned
    }
}

pub(crate) fn build_attach_stdin_payload(pairing_link: &str) -> String {
    json!({
        "input": pairing_link,
        "kind": "computer",
    })
    .to_string()
}

fn execute_node_join(
    project: &Path,
    node_bin: &Path,
    target: &ParsedJoinTarget,
    opts: &JoinRequestOptions,
    cancel: &Arc<JoinCancelHandle>,
) -> Result<JoinResult, String> {
    let attach_payload = build_attach_stdin_payload(&target.pairing_link);
    let attach_res = run_node_json_command_with_stdin_cancellable(
        node_bin,
        &["attach", "--stdin", "--json"],
        Some(attach_payload.as_bytes()),
        cancel,
    )?;
    if cancel.is_cancelled() {
        return Err("cancelled".into());
    }
    let fingerprint = attach_res
        .get("fingerprint")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let label = attach_res
        .get("label")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&target.server_url)
        .to_owned();
    let url = attach_res
        .get("url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&target.server_url)
        .to_owned();

    let perm_args = opts.preset.set_permissions_args();
    let (permissions_applied, permissions_note) =
        match run_node_json_command_cancellable(node_bin, perm_args, cancel) {
            Ok(_) => (true, None),
            Err(err) => (false, Some(err)),
        };

    let (share_root_applied, share_root_note) = match opts.share_folder.as_deref() {
        Some(folder) if !folder.trim().is_empty() && !cancel.is_cancelled() => {
            let root_name = derive_share_root_name(folder);
            let spec = format!("{root_name}={}", folder.trim());
            match run_node_json_command_cancellable(
                node_bin,
                &["config", "add-root", &spec, "--json"],
                cancel,
            ) {
                Ok(_) => (Some(true), None),
                Err(err) => (Some(false), Some(err)),
            }
        }
        _ => (None, None),
    };

    let (autostart_applied, autostart_note) = if opts.enable_autostart && !cancel.is_cancelled() {
        let exe_str = launcher::resolve_desktop_entry_executable(project)
            .map(tofu_bytes_util::path_norm::normalize_path)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let cwd_str = project.to_string_lossy().into_owned();
        if !exe_str.is_empty() {
            match run_node_json_command_cancellable(
                node_bin,
                &[
                    "autostart",
                    "--enable",
                    "--app-path",
                    &exe_str,
                    "--arg",
                    "--no-browser",
                    "--cwd",
                    &cwd_str,
                    "--json",
                ],
                cancel,
            ) {
                Ok(_) => (true, None),
                Err(err) => (false, Some(err)),
            }
        } else {
            (
                false,
                Some("could not resolve Tofu desktop executable path for autostart".into()),
            )
        }
    } else {
        (false, None)
    };

    let background_started = if opts.start_background && !cancel.is_cancelled() {
        launcher::ensure_background_desktop_running(project)
    } else {
        false
    };

    Ok(JoinResult {
        fingerprint,
        label,
        url,
        permissions_applied,
        permissions_note,
        share_root_applied,
        share_root_note,
        autostart_applied,
        autostart_note,
        background_started,
    })
}

/// Interactive desktop join entry point invoked by `Tofu.exe "tofu://pair?..."`
/// or `Tofu.exe --join <link>`.
pub fn run_join_flow(
    host: &dyn DesktopHost,
    raw_target: &str,
    project_override: Option<&Path>,
    node_override: Option<PathBuf>,
    browser_tab: bool,
) -> i32 {
    let lang = shell::detect_lang();
    let target = match parse_join_target(raw_target) {
        Ok(parsed) => parsed,
        Err(err) => {
            let msg = localized_join_error(&err, lang);
            let title = if lang.is_zh() {
                "Tofu — 无法解析接入链接"
            } else {
                "Tofu — Invalid Join Link"
            };
            shell::show_native_error_dialog(title, &msg);
            return 2;
        }
    };

    let project = project_override
        .map(tofu_bytes_util::path_norm::canonical_path)
        .unwrap_or_else(|| launcher::default_project_root_for_join(host));
    let _ = launcher::materialize_bundle_hardlinks(&project);
    let Some(node_bin) = launcher::discover_node_for_join(&project, node_override) else {
        let title = if lang.is_zh() {
            "Tofu — 缺少节点组件"
        } else {
            "Tofu — Missing Node Binary"
        };
        let msg = if lang.is_zh() {
            format!(
                "未在 {} 下找到 tofu-node 程序，请重新安装 Tofu 桌面版。",
                project.display()
            )
        } else {
            format!(
                "Could not locate tofu-node under {}. Please reinstall Tofu Desktop.",
                project.display()
            )
        };
        shell::show_native_error_dialog(title, &msg);
        return 1;
    };

    let exec_project = project.clone();
    let exec_node = node_bin.clone();
    let executor: JoinExecutor = Arc::new(move |parsed, opts, cancel| {
        execute_node_join(&exec_project, &exec_node, parsed, opts, cancel)
    });

    let mut server =
        match DesktopJoinServer::start(lang, host.app_version().to_owned(), target, executor) {
            Ok(srv) => srv,
            Err(err) => {
                shell::show_native_error_dialog(
                    "Tofu",
                    &format!("Could not start local join dialog: {err}"),
                );
                return 1;
            }
        };

    let window_mode = shell::configured_window_mode(browser_tab);
    let url = server.url();
    let icon_path = project.join("static").join("icons").join("tofu.ico");
    let dialog_profile = tempfile::tempdir().ok();
    let surface_opts = DesktopSurfaceOptions {
        profile_dir: dialog_profile.as_ref().map(|d| d.path()),
        icon_path: icon_path.is_file().then_some(icon_path.as_path()),
        frame_style: Some(WindowFrameStyle::TOFU_LIGHT),
        geometry: None,
    };
    if let Err(err) = shell::open_desktop_surface_with_options(
        &url,
        SurfaceKind::Dialog,
        window_mode,
        &surface_opts,
    ) {
        shell::show_native_error_dialog("Tofu", &format!("Could not open join window: {err}"));
        server.shutdown();
        return 1;
    }

    server.wait_until_closed(Duration::from_secs(15 * 60));
    server.shutdown();
    0
}

#[cfg(test)]
mod tests;
