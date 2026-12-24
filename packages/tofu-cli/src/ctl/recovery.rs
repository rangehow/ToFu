use crate::bounded_exec;
use crate::doctor::{self};
use crate::http_client::{self, percent_encode};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use tofu_manager::json::python_pretty;

use super::config::*;
use super::ensure::*;

/// Replace `# tofu_guard` / `# tofu_manager` entries in the user's crontab.
pub fn render_recovery_crontab(existing: &str, project: &Path, tofu_bin: &Path) -> String {
    let mut kept: Vec<&str> = existing
        .lines()
        .filter(|line| !line.contains("# tofu_guard") && !line.contains("# tofu_manager"))
        .collect();
    let qproject = shell_quote(&project.to_string_lossy());
    let qtofu = shell_quote(&tofu_bin.to_string_lossy());
    let reboot = format!(
        "@reboot cd {qproject} && {qtofu} ctl ensure --project {qproject} >/dev/null 2>&1 # tofu_manager"
    );
    let minute = format!(
        "* * * * * cd {qproject} && {qtofu} ctl ensure --project {qproject} >/dev/null 2>&1 # tofu_manager"
    );
    let mut out = String::new();
    for line in kept.drain(..) {
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(&reboot);
    out.push('\n');
    out.push_str(&minute);
    out.push('\n');
    out
}

pub(super) fn read_recovery_crontab() -> Result<String, String> {
    let mut cmd = Command::new("crontab");
    cmd.env("LC_ALL", "C").arg("-l");
    match bounded_exec::run_command_output(
        cmd,
        Duration::from_secs_f64(DEFAULT_RELOAD_TIMEOUT_SECS),
        None,
        bounded_exec::STREAM_LIMIT,
        bounded_exec::OUTPUT_LIMIT,
    ) {
        Ok(out) if out.timed_out => Err(format!(
            "crontab -l timed out after {DEFAULT_RELOAD_TIMEOUT_SECS}s"
        )),
        Ok(out) if out.success() => {
            if out.stdout_truncated {
                return Err(format!(
                    "crontab -l output exceeded {} bytes",
                    bounded_exec::STREAM_LIMIT
                ));
            }
            String::from_utf8(out.stdout).map_err(|err| err.to_string())
        }
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if stderr.starts_with("no crontab for ") {
                Ok(String::new())
            } else {
                Err(stderr.trim().to_owned())
            }
        }
        Err(err) => Err(err.to_string()),
    }
}

pub(super) fn write_recovery_crontab(updated: &str) -> Result<(), String> {
    let mut cmd = Command::new("crontab");
    cmd.arg("-");
    let applied = bounded_exec::run_command_output(
        cmd,
        Duration::from_secs_f64(DEFAULT_RELOAD_TIMEOUT_SECS),
        Some(updated.as_bytes()),
        bounded_exec::OUTPUT_LIMIT,
        bounded_exec::OUTPUT_LIMIT,
    )
    .map_err(|err| err.to_string())?;
    if applied.timed_out {
        return Err(format!(
            "crontab - timed out after {DEFAULT_RELOAD_TIMEOUT_SECS}s"
        ));
    }
    if !applied.success() {
        return Err(String::from_utf8_lossy(&applied.stderr).trim().to_owned());
    }
    Ok(())
}

pub(super) fn remove_legacy_recovery() -> Result<bool, String> {
    let existing = read_recovery_crontab()?;
    let updated: String = existing
        .split_inclusive('\n')
        .filter(|line| !line.contains("# tofu_guard"))
        .collect();
    let changed = updated != existing;
    if changed {
        write_recovery_crontab(&updated)?;
    }
    Ok(changed)
}

pub(super) fn cmd_install_recovery(config: &CtlConfig, args: &[String]) -> i32 {
    let mut dry_run = false;
    let mut remove_legacy = false;
    for arg in args {
        match arg.as_str() {
            "--dry-run" => dry_run = true,
            "--remove-legacy" => remove_legacy = true,
            "-h" | "--help" => {
                println!(
                    "Usage: tofu ctl install-recovery [--dry-run | --remove-legacy] [--project PATH] [--supervisor-port N] [--json]\n\n\
                     Install native boot recovery. --remove-legacy only removes old watchdog cron entries."
                );
                return 0;
            }
            other => {
                eprintln!("error: unknown option `{other}` for `tofu ctl install-recovery`");
                return 2;
            }
        }
    }

    if remove_legacy {
        if dry_run {
            eprintln!("--remove-legacy and --dry-run cannot be combined");
            return 2;
        }
        return match remove_legacy_recovery() {
            Ok(changed) => {
                if config.json {
                    println!(
                        "{}",
                        python_pretty(&json!({"ok": true, "changed": changed}))
                    );
                } else if changed {
                    println!("Removed legacy Tofu watchdog cron entries.");
                } else {
                    println!("No legacy Tofu watchdog cron entries found.");
                }
                0
            }
            Err(err) => {
                eprintln!("Cannot remove legacy recovery cron entries: {err}");
                1
            }
        };
    }

    let project = config.canonical_project();
    let project_text = project.to_string_lossy().into_owned();
    let timeout = config
        .timeout_override
        .unwrap_or(DEFAULT_ENSURE_TIMEOUT_SECS);
    let health = match ensure_manager_ready(config, timeout, !dry_run) {
        Ok(h) => h,
        Err(err) => return emit_ensure_error(config, err),
    };

    let query = format!(
        "/status?projectPath={}&probe=1",
        percent_encode(&project_text)
    );
    if let Ok(resp) = http_client::get_json(
        &config.supervisor_host,
        config.supervisor_port,
        &query,
        DEFAULT_STATUS_TIMEOUT_SECS,
    ) {
        if resp.status == 200
            && resp.json.get("observed").and_then(Value::as_str) == Some("conflict")
        {
            let err = resp
                .json
                .get("lastError")
                .and_then(Value::as_str)
                .unwrap_or("external owner detected");
            if config.json {
                println!(
                    "{}",
                    python_pretty(&json!({
                        "ok": false,
                        "error": format!("Manager cannot take ownership safely: {err}"),
                    }))
                );
            } else {
                eprintln!("Manager cannot take ownership safely: {err}");
                eprintln!("Diagnose: tofu doctor");
            }
            return 1;
        }
    }

    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("tofu"));
    if dry_run {
        let preview = render_recovery_crontab("", &project, &exe);
        if config.json {
            println!(
                "{}",
                python_pretty(&json!({
                    "ok": true,
                    "dryRun": true,
                    "managerPid": health.get("managerPid"),
                    "crontabPreview": preview,
                }))
            );
        } else {
            println!("Dry-run recovery crontab entries:\n{preview}");
        }
        return 0;
    }

    let result = read_recovery_crontab().and_then(|existing| {
        let updated = render_recovery_crontab(&existing, &project, &exe);
        write_recovery_crontab(&updated)
    });
    if let Err(err) = result {
        if config.json {
            println!(
                "{}",
                python_pretty(&json!({
                    "ok": false,
                    "error": format!("Manager is running, but cron migration failed: {err}"),
                }))
            );
        } else {
            eprintln!("Manager is running, but cron migration failed: {err}");
            eprintln!("Legacy recovery was left unchanged.");
        }
        return 1;
    }

    // Terminate any remaining legacy tofu_guard loops without invoking retired `--stop`.
    let mut terminated_guards: Vec<i64> = Vec::new();
    for (pid, _line) in doctor::matching_proc_pids_and_lines("tofu_guard.sh --loop", &project_text)
    {
        if pid > 1 {
            #[cfg(unix)]
            let terminated = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) } == 0;
            #[cfg(windows)]
            let terminated = tofu_manager::win32::terminate_pid(pid as u32, 1);
            #[cfg(not(any(unix, windows)))]
            let terminated = false;
            if terminated {
                terminated_guards.push(pid);
            }
        }
    }

    if config.json {
        println!(
            "{}",
            python_pretty(&json!({
                "ok": true,
                "managerPid": health.get("managerPid"),
                "terminatedLegacyGuardPids": terminated_guards,
            }))
        );
    } else {
        println!(
            "Tofu manager installed (PID {:?}).",
            health.get("managerPid").and_then(Value::as_i64)
        );
        println!(
            "Legacy tofu_guard cron entries were replaced; the current server was not restarted."
        );
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    pub(super) fn render_recovery_crontab_replaces_guard_and_preserves_unrelated() {
        let existing = "\
0 3 * * * /usr/local/bin/backup.sh
* * * * * /srv/tofu/deploy/tofu_guard.sh --check # tofu_guard
@reboot cd /srv/tofu && python serverctl.py ensure # tofu_manager
";
        let rendered = render_recovery_crontab(
            existing,
            Path::new("/srv/my tofu"),
            Path::new("/usr/local/bin/tofu"),
        );
        assert!(rendered.contains("0 3 * * * /usr/local/bin/backup.sh"));
        assert!(!rendered.contains("tofu_guard"));
        assert_eq!(rendered.matches("# tofu_manager").count(), 2);
        assert!(rendered.contains("'/srv/my tofu'"));
        assert!(rendered.contains("ctl ensure --project '/srv/my tofu'"));
    }
}
