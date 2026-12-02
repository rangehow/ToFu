#![forbid(unsafe_code)]
//! Pure-Rust engine for `lib/runtime/work_process_priority.py`.

use crate::error::{RpcError, RpcResult};
use crate::runtime::util::{opt_str, opt_str_vec, req_i64, req_str, req_str_vec};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if meta.is_dir() {
        return false;
    }
    #[cfg(unix)]
    {
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

fn is_writable_without_modifying(path: &Path) -> bool {
    OpenOptions::new().write(true).open(path).is_ok()
}

fn which_in_entries(name: &str, dirs: &[String]) -> Option<String> {
    for dir in dirs {
        let candidate = if dir.is_empty() {
            PathBuf::from(name)
        } else {
            Path::new(dir).join(name)
        };
        if is_executable_file(&candidate) {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

fn shlex_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    let safe = s.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'
            )
    });
    if safe {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

fn ionice_class_num(io_class: &str) -> RpcResult<u8> {
    match io_class {
        "realtime" => Ok(1),
        "best-effort" => Ok(2),
        "idle" => Ok(3),
        other => Err(RpcError::key_error(format!("unknown io_class: {other}"))),
    }
}

fn spawnable(program: &str, cwd: Option<&str>, exec_path_entries: &[String]) -> bool {
    let has_dir = program.contains('/') || (cfg!(windows) && program.contains('\\'));
    if has_dir {
        let path = match cwd {
            Some(c) => Path::new(c).join(program),
            None => PathBuf::from(program),
        };
        return is_executable_file(&path);
    }
    which_in_entries(program, exec_path_entries).is_some()
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "runtime.work_process_priority.probe" => probe(payload),
        "runtime.work_process_priority.wrap_argv" => wrap_argv(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown runtime.work_process_priority op: {op}"
        ))),
    }
}

fn probe(payload: &Value) -> RpcResult<Value> {
    let platform = opt_str(payload, "platform").unwrap_or("");
    let shell = opt_str(payload, "shell").unwrap_or("/bin/sh");
    let oom_path = opt_str(payload, "oom_path").unwrap_or("/proc/self/oom_score_adj");
    let system_path = opt_str(payload, "system_path").unwrap_or("/usr/bin:/bin");
    let oom_score_adj = req_i64(payload, "oom_score_adj")?;
    let nice_val = req_i64(payload, "nice")?;
    let io_class = req_str(payload, "io_class")?;

    if !platform.starts_with("linux") || !is_executable_file(Path::new(shell)) {
        return Ok(json!({ "script": "", "warnings": [] }));
    }

    let mut warnings: Vec<String> = Vec::new();
    let prefix = if is_writable_without_modifying(Path::new(oom_path)) {
        format!("{{ echo {oom_score_adj} >{oom_path}; }} 2>/dev/null; ")
    } else {
        warnings.push(format!(
            "[work-process-priority] {oom_path} cannot be raised here (it is missing or read-only); \
             started work keeps the OOM priority of the process that starts it, so under \
             memory exhaustion the kernel may kill a server process first"
        ));
        String::new()
    };

    let sys_dirs: Vec<String> = system_path.split(':').map(ToString::to_string).collect();
    let nice = which_in_entries("nice", &sys_dirs);
    let ionice = which_in_entries("ionice", &sys_dirs);

    let mut runners: Vec<String> = Vec::new();
    if let Some(ref p) = nice {
        runners.push(format!("{} -n {} --", shlex_quote(p), nice_val));
    }
    if let Some(ref p) = ionice {
        let cls = ionice_class_num(io_class)?;
        runners.push(format!("{} -t -c {} --", shlex_quote(p), cls));
    }
    if nice.is_none() || ionice.is_none() {
        let mut missing = Vec::new();
        if nice.is_none() {
            missing.push("nice");
        }
        if ionice.is_none() {
            missing.push("ionice");
        }
        warnings.push(format!(
            "[work-process-priority] {} not found in {system_path}; started work keeps the CPU or I/O \
             priority of the process that starts it and can starve the servers",
            missing.join(" and ")
        ));
    }

    let script = if prefix.is_empty() && runners.is_empty() {
        String::new()
    } else {
        let mut s = prefix;
        s.push_str("exec ");
        for r in runners {
            s.push_str(&r);
            s.push(' ');
        }
        s.push_str("\"$@\"");
        s
    };

    Ok(json!({
        "script": script,
        "warnings": warnings,
    }))
}

fn wrap_argv(payload: &Value) -> RpcResult<Value> {
    let argv = req_str_vec(payload, "argv")?;
    if argv.is_empty() {
        return Ok(json!(argv));
    }
    let script = opt_str(payload, "script").unwrap_or("");
    let shell = opt_str(payload, "shell").unwrap_or("/bin/sh");
    let cwd = opt_str(payload, "cwd");
    let exec_path_entries = opt_str_vec(payload, "exec_path_entries");

    if script.is_empty() || !spawnable(&argv[0], cwd, &exec_path_entries) {
        return Ok(json!(argv));
    }

    let mut wrapped = Vec::with_capacity(argv.len() + 4);
    wrapped.push(shell.to_string());
    wrapped.push("-c".to_string());
    wrapped.push(script.to_string());
    wrapped.push("sh".to_string());
    wrapped.extend(argv);
    Ok(json!(wrapped))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shlex_quote_matches_python() {
        assert_eq!(shlex_quote(""), "''");
        assert_eq!(shlex_quote("/usr/bin/nice"), "/usr/bin/nice");
        assert_eq!(shlex_quote("a b"), "'a b'");
        assert_eq!(shlex_quote("it's"), "'it'\"'\"'s'");
    }

    #[test]
    fn non_linux_probe_returns_empty_without_warnings() {
        let res = probe(&json!({
            "platform": "darwin",
            "shell": "/bin/sh",
            "oom_path": "/proc/self/oom_score_adj",
            "system_path": "/usr/bin:/bin",
            "oom_score_adj": 1000,
            "nice": 19,
            "io_class": "idle",
        }))
        .unwrap();
        assert_eq!(res["script"], "");
        assert_eq!(res["warnings"], json!([]));
    }

    #[test]
    fn wrap_argv_keeps_missing_program_unwrapped() {
        let res = wrap_argv(&json!({
            "argv": ["definitely-absent-tofu-binary-xyz"],
            "script": "exec \"$@\"",
            "shell": "/bin/sh",
            "exec_path_entries": ["/usr/bin", "/bin"],
        }))
        .unwrap();
        assert_eq!(res, json!(["definitely-absent-tofu-binary-xyz"]));
    }
}
