//! Desktop launcher diagnostic logging and startup error dialog formatting.

use crate::shell::{self, DesktopLang};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;

static DESKTOP_LOG_FILE: Mutex<Option<(PathBuf, fs::File)>> = Mutex::new(None);

pub(super) fn configure_desktop_log(path: PathBuf) {
    let mut guard = DESKTOP_LOG_FILE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.as_ref().is_some_and(|(active, _)| *active == path) {
        return;
    }
    if let Some(parent) = path.parent() {
        if fs::create_dir_all(parent).is_err() {
            return;
        }
    }
    if let Ok(file) = OpenOptions::new().create(true).append(true).open(&path) {
        *guard = Some((path, file));
    }
}

pub(super) fn log_desktop_line(message: &str) {
    // GUI-subsystem Windows processes have no stderr handle; never let a
    // diagnostic write panic the launcher when launched from Explorer.
    let _ = writeln!(std::io::stderr().lock(), "{message}");
    let mut guard = DESKTOP_LOG_FILE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((_, file)) = guard.as_mut() {
        let body = message.strip_prefix("[desktop] ").unwrap_or(message);
        let line = tofu_manager::log::format_line(
            tofu_manager::timing::now(),
            tofu_manager::log::Level::Info,
            "desktop",
            body,
        );
        let _ = file.write_all(line.as_bytes());
        let _ = file.flush();
    }
}

pub(super) fn env_truthy(raw: Option<&str>) -> bool {
    raw.is_some_and(tofu_bytes_util::is_truthy_env_value)
}

pub(super) fn should_show_error_dialog(
    open_browser: bool,
    tray: bool,
    no_dialog_env: Option<&str>,
) -> bool {
    if !open_browser && !tray {
        return false;
    }
    !env_truthy(no_dialog_env)
}

pub(super) fn read_recent_log_tail(path: &Path, max_lines: usize) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len == 0 {
        return None;
    }
    let window = len.min(4096);
    file.seek(SeekFrom::Start(len - window)).ok()?;
    let mut buf = Vec::with_capacity(window as usize);
    file.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    let start = lines.len().saturating_sub(max_lines);
    Some(lines[start..].join("\n"))
}

pub(super) fn format_startup_error_dialog(
    summary: &str,
    logs_dir: Option<&Path>,
    lang: DesktopLang,
) -> String {
    let diag = shell::diagnose_startup_error(summary, lang);
    let mut body = if lang.is_zh() {
        format!(
            "{}\n\n{}\n{}\n\n详细信息：{summary}",
            diag.title, diag.explanation, diag.hint
        )
    } else {
        format!(
            "{}\n\n{}\n{}\n\nDetails: {summary}",
            diag.title, diag.explanation, diag.hint
        )
    };
    if let Some(logs) = logs_dir {
        let manager_log = logs.join("server-manager.log");
        if let Some(tail) = read_recent_log_tail(&manager_log, 4) {
            body.push_str(if lang.is_zh() {
                "\n\n最近服务日志：\n"
            } else {
                "\n\nRecent manager log:\n"
            });
            body.push_str(&tail);
        }
        body.push_str(&format!(
            "{}\n  {}\n  {}",
            if lang.is_zh() {
                "\n\n日志位置："
            } else {
                "\n\nLogs:"
            },
            logs.join("desktop.log").display(),
            manager_log.display()
        ));
    }
    body
}

pub(super) fn report_startup_error(
    open_browser: bool,
    tray: bool,
    logs_dir: Option<&Path>,
    summary: &str,
    lang: DesktopLang,
) {
    log_desktop_line(&format!("[desktop] {summary}"));
    let no_dialog = std::env::var("TOFU_DESKTOP_NO_DIALOG").ok();
    if should_show_error_dialog(open_browser, tray, no_dialog.as_deref()) {
        let dialog_text = format_startup_error_dialog(summary, logs_dir, lang);
        let title = if lang.is_zh() {
            "Tofu — 启动失败"
        } else {
            "Tofu — Startup Failed"
        };
        shell::show_native_error_dialog(title, &dialog_text);
    }
}

pub(super) fn open_log(directory: &Path) -> Stdio {
    open_log_file(&directory.join("desktop.log"))
}

pub(super) fn open_log_file(path: &Path) -> Stdio {
    if let Some(directory) = path.parent() {
        if fs::create_dir_all(directory).is_err() {
            return Stdio::inherit();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(directory, fs::Permissions::from_mode(0o700));
        }
    }
    match OpenOptions::new().create(true).append(true).open(path) {
        Ok(file) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
            }
            Stdio::from(file)
        }
        Err(error) => {
            log_desktop_line(&format!(
                "[desktop] could not open {}: {error}",
                path.display()
            ));
            Stdio::inherit()
        }
    }
}
