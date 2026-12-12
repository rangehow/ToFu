//! OS process-tree isolation and OOM diagnosis for external agent CLIs.
//!
//! POSIX `process_group(0)` misses descendants that call `setsid` (build
//! daemons, browsers, dev servers). On Linux with a systemd user manager,
//! wrapping an agent in a transient user scope (`systemd-run --user --scope`)
//! keeps every descendant inside one cgroup for clean teardown and lets ToFu
//! distinguish kernel OOM kills (`Result=oom-kill`) from ordinary crashes.
//! When systemd scopes are unavailable (containers, macOS, Windows), spawning
//! degrades transparently to the existing process-group owner with no extra
//! configuration knobs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

/// Above systemd's default user-manager score (200) so runaway agent trees are
/// reaped by the OOM killer before the host desktop or ToFu server itself.
pub const AGENT_OOM_SCORE_ADJ: i32 = 300;

const DEFAULT_SLICE: &str = "app-tofu-agents.slice";
const SYSTEMD_RUN_CANDIDATES: &[&str] = &["/usr/bin/systemd-run", "/bin/systemd-run"];
const SYSTEMCTL_CANDIDATES: &[&str] = &["/usr/bin/systemctl", "/bin/systemctl"];
static NEXT_SCOPE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopedCommand {
    pub program: String,
    pub args: Vec<String>,
    /// Transient systemd unit name when launched inside a Linux user scope.
    pub unit: Option<String>,
    /// True when the process serves multiple conversations (never killed for one thread).
    pub shared: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopeEnvironment {
    pub systemd_run: Option<PathBuf>,
    pub systemctl: Option<PathBuf>,
    pub runtime_dir: Option<PathBuf>,
}

impl ScopeEnvironment {
    /// Passive filesystem check for a Linux user systemd bus; never spawns a probe process.
    pub fn detect(env: &BTreeMap<String, String>) -> Self {
        #[cfg(target_os = "linux")]
        {
            let runtime_dir = env
                .get("XDG_RUNTIME_DIR")
                .map(PathBuf::from)
                .filter(|dir| dir.join("bus").exists());
            if runtime_dir.is_none() {
                return Self {
                    systemd_run: None,
                    systemctl: None,
                    runtime_dir: None,
                };
            }
            let path_env = env.get("PATH").map(String::as_str).unwrap_or_default();
            let systemd_run = find_binary("systemd-run", path_env, SYSTEMD_RUN_CANDIDATES);
            let systemctl = find_binary("systemctl", path_env, SYSTEMCTL_CANDIDATES);
            Self {
                systemd_run,
                systemctl,
                runtime_dir,
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = env;
            Self {
                systemd_run: None,
                systemctl: None,
                runtime_dir: None,
            }
        }
    }

    pub fn supports_systemd_scope(&self) -> bool {
        self.systemd_run.is_some() && self.runtime_dir.is_some()
    }
}

#[cfg(target_os = "linux")]
fn find_binary(name: &str, path_env: &str, fallbacks: &[&str]) -> Option<PathBuf> {
    for dir in std::env::split_paths(path_env) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    fallbacks.iter().map(PathBuf::from).find(|p| p.is_file())
}

fn sanitize_unit_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(32));
    for ch in raw.chars() {
        if out.len() >= 32 {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push('-');
        }
    }
    if out.is_empty() {
        "agent".to_string()
    } else {
        out
    }
}

pub fn allocate_unit_name(driver: &str, shared: bool) -> String {
    let seq = NEXT_SCOPE_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tag = sanitize_unit_component(driver);
    let kind = if shared { "shared" } else { "session" };
    format!("tofu-agent-{tag}-{kind}-{pid}-{seq}.scope")
}

/// Build the launch command for a child runtime. When a Linux user systemd bus
/// is available, wraps the child in a transient scope and sets `oom_score_adj`
/// via `exec` (preserving PID, stdio, and signals). Otherwise returns the raw
/// command unchanged.
pub fn wrap_scoped_command(
    program: &str,
    args: &[String],
    driver: &str,
    shared: bool,
    scope_env: &ScopeEnvironment,
) -> ScopedCommand {
    let (Some(systemd_run), Some(runtime_dir)) = (&scope_env.systemd_run, &scope_env.runtime_dir)
    else {
        return ScopedCommand {
            program: program.to_string(),
            args: args.to_vec(),
            unit: None,
            shared,
        };
    };

    let unit = allocate_unit_name(driver, shared);
    let mut wrapped_args = vec![
        "-c".to_string(),
        format!(
            "{{ echo {AGENT_OOM_SCORE_ADJ} >/proc/self/oom_score_adj; }} 2>/dev/null; export XDG_RUNTIME_DIR=\"$1\"; shift; exec \"$@\""
        ),
        "tofu-agent".to_string(),
        runtime_dir.to_string_lossy().into_owned(),
        systemd_run.to_string_lossy().into_owned(),
        "--user".to_string(),
        "--scope".to_string(),
        "--quiet".to_string(),
        "--no-ask-password".to_string(),
        format!("--slice={DEFAULT_SLICE}"),
        format!("--unit={unit}"),
    ];
    if shared {
        // Keep a shared daemon alive if one of its sub-tool invocations OOMs.
        wrapped_args.push("-p".to_string());
        wrapped_args.push("OOMPolicy=continue".to_string());
    }
    wrapped_args.push("--".to_string());
    wrapped_args.push(program.to_string());
    wrapped_args.extend(args.iter().cloned());

    ScopedCommand {
        program: resolve_posix_shell(),
        args: wrapped_args,
        unit: Some(unit),
        shared,
    }
}

fn resolve_posix_shell() -> String {
    if Path::new("/bin/sh").is_file() {
        "/bin/sh".to_string()
    } else {
        "sh".to_string()
    }
}

/// Query systemd whether `unit` terminated due to a kernel OOM kill.
pub fn unit_was_oom_killed(unit: &str, scope_env: &ScopeEnvironment) -> bool {
    let (Some(systemctl), Some(runtime_dir)) = (&scope_env.systemctl, &scope_env.runtime_dir)
    else {
        return false;
    };
    let Ok(output) = Command::new(systemctl)
        .args(["--user", "show", "-p", "Result", "--value", unit])
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .output()
    else {
        return false;
    };
    output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "oom-kill"
}

/// Stop a transient scope so any `setsid` descendants left after the leader
/// exits are reaped cleanly. Never invoked on a shared scope unless retiring it.
pub fn stop_unit(unit: &str, scope_env: &ScopeEnvironment) {
    let (Some(systemctl), Some(runtime_dir)) = (&scope_env.systemctl, &scope_env.runtime_dir)
    else {
        return;
    };
    let _ = Command::new(systemctl)
        .args(["--user", "stop", "--no-block", unit])
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .output();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn falls_back_transparently_when_systemd_unavailable() {
        let env = ScopeEnvironment {
            systemd_run: None,
            systemctl: None,
            runtime_dir: None,
        };
        let cmd = wrap_scoped_command(
            "codex",
            &["app-server".to_string()],
            "codex_app_server",
            true,
            &env,
        );
        assert_eq!(cmd.program, "codex");
        assert_eq!(cmd.args, vec!["app-server"]);
        assert_eq!(cmd.unit, None);
        assert!(cmd.shared);
    }

    #[test]
    fn wraps_command_with_systemd_scope_and_oom_policy_for_shared_daemons() {
        let env = ScopeEnvironment {
            systemd_run: Some(PathBuf::from("/usr/bin/systemd-run")),
            systemctl: Some(PathBuf::from("/usr/bin/systemctl")),
            runtime_dir: Some(PathBuf::from("/run/user/1000")),
        };
        let shared = wrap_scoped_command(
            "/usr/local/bin/codex",
            &["app-server".to_string(), "--listen".to_string()],
            "codex_app_server",
            true,
            &env,
        );
        assert!(shared
            .unit
            .as_deref()
            .unwrap()
            .starts_with("tofu-agent-codex_app_server-shared-"));
        assert!(shared.args.iter().any(|arg| arg == "--scope"));
        assert!(shared.args.iter().any(|arg| arg == "--no-ask-password"));
        assert!(shared.args.iter().any(|arg| arg == "OOMPolicy=continue"));
        assert!(shared.args.iter().any(|arg| arg.contains("oom_score_adj")));
        assert_eq!(
            &shared.args[shared.args.len() - 3..],
            &["/usr/local/bin/codex", "app-server", "--listen"]
        );

        let dedicated =
            wrap_scoped_command("claude", &["-p".to_string()], "claude_code", false, &env);
        assert!(dedicated
            .unit
            .as_deref()
            .unwrap()
            .starts_with("tofu-agent-claude_code-session-"));
        assert!(!dedicated.args.iter().any(|arg| arg == "OOMPolicy=continue"));
    }
}
