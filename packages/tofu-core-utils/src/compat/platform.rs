//! Pure platform command/argv/path/shell-splitting helpers (Rust port of pure logic in `lib/compat/_platform.py`).

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use serde_json::{json, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};

/// CreateProcessW `lpCommandLine` holds at most 32,767 UTF-16 code units including NUL.
pub const WINDOWS_COMMAND_LINE_LIMIT: usize = 32767;

const POWERSHELL_BOOTSTRAP: &str = concat!(
    "$ProgressPreference='SilentlyContinue'\n",
    "try{[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false)}catch{}\n",
    "$OutputEncoding=[Text.UTF8Encoding]::new($false)\n",
    "if($PSStyle){$PSStyle.OutputRendering='PlainText'}\n",
    "$env:__SuppressAnsiEscapeSequences='1'\n",
    "$__tofu_source='{source}'\n",
    "$__tofu_errors=$null\n",
    "[void][Management.Automation.Language.Parser]::ParseInput(",
    "$__tofu_source,[ref]$null,[ref]$__tofu_errors)\n",
    "if($__tofu_errors){foreach($__tofu_error in $__tofu_errors){",
    "[Console]::Error.WriteLine('At line '+$__tofu_error.Extent.StartLineNumber+",
    "' char '+$__tofu_error.Extent.StartColumnNumber+': '+$__tofu_error.Message)};exit 1}\n",
    ". ([ScriptBlock]::Create($__tofu_source+\"`n\"+",
    "'$__tofu_ok=$?;$__tofu_code=$global:LASTEXITCODE;'+",
    "'if(-not $__tofu_ok){if($__tofu_code){exit $__tofu_code};exit 1};exit 0'))\n"
);

/// Build the argv list to execute `command` via the platform's shell.
pub fn get_shell_args(command: &str, is_windows: bool) -> Vec<String> {
    if is_windows {
        vec!["cmd.exe".into(), "/c".into(), command.to_string()]
    } else {
        vec!["/bin/sh".into(), "-c".into(), command.to_string()]
    }
}

/// Exact port of CPython's `subprocess.list2cmdline`.
pub fn windows_list2cmdline(args: &[String]) -> String {
    let mut result = String::new();
    for arg in args {
        let mut bs_count: usize = 0;
        if !result.is_empty() {
            result.push(' ');
        }
        let needquote = arg.is_empty() || arg.contains(' ') || arg.contains('\t');
        if needquote {
            result.push('"');
        }
        for c in arg.chars() {
            if c == '\\' {
                bs_count += 1;
            } else if c == '"' {
                for _ in 0..(bs_count * 2) {
                    result.push('\\');
                }
                bs_count = 0;
                result.push_str("\\\"");
            } else {
                for _ in 0..bs_count {
                    result.push('\\');
                }
                bs_count = 0;
                result.push(c);
            }
        }
        for _ in 0..bs_count {
            result.push('\\');
        }
        if needquote {
            for _ in 0..bs_count {
                result.push('\\');
            }
            result.push('"');
        }
    }
    result
}

/// Build the non-interactive PowerShell `-EncodedCommand` argv for `command`.
pub fn powershell_args(command: &str, executable: &str) -> CoreUtilsResult<Vec<String>> {
    let escaped = command.replace('\'', "''");
    let script = POWERSHELL_BOOTSTRAP.replace("{source}", &escaped);
    let mut utf16_le = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        utf16_le.extend_from_slice(&unit.to_le_bytes());
    }
    let encoded = BASE64_STANDARD.encode(&utf16_le);
    let argv = vec![
        executable.to_string(),
        "-NoLogo".into(),
        "-NoProfile".into(),
        "-NonInteractive".into(),
        "-ExecutionPolicy".into(),
        "Bypass".into(),
        "-OutputFormat".into(),
        "Text".into(),
        "-EncodedCommand".into(),
        encoded,
    ];
    if windows_list2cmdline(&argv).chars().count() >= WINDOWS_COMMAND_LINE_LIMIT {
        return Err(CoreUtilsError::value_error(format!(
            "This command is too long for a Windows command line ({} characters once encoded for PowerShell). Write the script to a .ps1 file first, then run that file.",
            WINDOWS_COMMAND_LINE_LIMIT - 1
        )));
    }
    Ok(argv)
}

/// Build the OS command argv used by `is_process_named`.
pub fn process_name_argv(pid: i64, is_windows: bool) -> Vec<String> {
    if is_windows {
        vec![
            "tasklist".into(),
            "/FI".into(),
            format!("PID eq {pid}"),
            "/FO".into(),
            "CSV".into(),
            "/NH".into(),
        ]
    } else {
        vec![
            "ps".into(),
            "-p".into(),
            pid.to_string(),
            "-o".into(),
            "comm=".into(),
        ]
    }
}

/// Heuristic platform check for network/FUSE mount paths.
pub fn is_network_mount(path: &str, is_linux: bool, is_macos: bool, is_windows: bool) -> bool {
    if is_linux {
        return path.starts_with("/mnt/");
    }
    if is_macos {
        return false;
    }
    if is_windows {
        return path.starts_with("\\\\");
    }
    false
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LexState {
    Space,
    Word,
    Quote(char),
    Escape,
    Eof,
}

fn is_shlex_whitespace(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n')
}

/// Exact port of CPython's `shlex.split(s, comments=False, posix=posix)`.
pub fn shlex_split(command: Option<&str>, posix: bool) -> CoreUtilsResult<Vec<String>> {
    let Some(s) = command else {
        return Err(CoreUtilsError::value_error("s argument must not be None"));
    };
    let mut chars = s.chars();
    let mut state = LexState::Space;
    let mut tokens = Vec::new();

    while state != LexState::Eof {
        let mut token = String::new();
        let mut quoted = false;
        let mut escaped_state = LexState::Space;

        loop {
            let nextchar = chars.next();
            match state {
                LexState::Eof => {
                    token.clear();
                    break;
                }
                LexState::Space => match nextchar {
                    None => {
                        state = LexState::Eof;
                        break;
                    }
                    Some(c) if is_shlex_whitespace(c) => {
                        if !token.is_empty() || (posix && quoted) {
                            break;
                        }
                    }
                    Some('\\') if posix => {
                        escaped_state = LexState::Word;
                        state = LexState::Escape;
                    }
                    Some(c) if c == '\'' || c == '"' => {
                        if !posix {
                            token.push(c);
                        }
                        state = LexState::Quote(c);
                    }
                    Some(c) => {
                        token.push(c);
                        state = LexState::Word;
                    }
                },
                LexState::Quote(q) => {
                    quoted = true;
                    match nextchar {
                        None => {
                            return Err(CoreUtilsError::value_error("No closing quotation"));
                        }
                        Some(c) if c == q => {
                            if posix {
                                state = LexState::Word;
                            } else {
                                token.push(c);
                                state = LexState::Space;
                                break;
                            }
                        }
                        Some('\\') if posix && q == '"' => {
                            escaped_state = LexState::Quote(q);
                            state = LexState::Escape;
                        }
                        Some(c) => {
                            token.push(c);
                        }
                    }
                }
                LexState::Escape => match nextchar {
                    None => {
                        return Err(CoreUtilsError::value_error("No escaped character"));
                    }
                    Some(c) => {
                        if let LexState::Quote(q) = escaped_state {
                            if c != '\\' && c != q {
                                token.push('\\');
                            }
                        }
                        token.push(c);
                        state = escaped_state;
                    }
                },
                LexState::Word => match nextchar {
                    None => {
                        state = LexState::Eof;
                        break;
                    }
                    Some(c) if is_shlex_whitespace(c) => {
                        state = LexState::Space;
                        if !token.is_empty() || (posix && quoted) {
                            break;
                        }
                    }
                    Some(c) if posix && (c == '\'' || c == '"') => {
                        state = LexState::Quote(c);
                    }
                    Some('\\') if posix => {
                        escaped_state = LexState::Word;
                        state = LexState::Escape;
                    }
                    Some(c) => {
                        token.push(c);
                    }
                },
            }
        }

        if token.is_empty() && (!posix || !quoted) {
            break;
        }
        tokens.push(token);
    }

    Ok(tokens)
}

// ── RPC entry points ────────────────────────────────────────────────

pub fn op_get_shell_args(payload: &Value) -> CoreUtilsResult<Value> {
    let command = payload
        .get("command")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::type_error("command must be a string"))?;
    let is_windows = payload
        .get("is_windows")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(json!(get_shell_args(command, is_windows)))
}

pub fn op_powershell_args(payload: &Value) -> CoreUtilsResult<Value> {
    let command = payload
        .get("command")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::type_error("command must be a string"))?;
    let executable = payload
        .get("executable")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::type_error("executable must be a string"))?;
    Ok(json!(powershell_args(command, executable)?))
}

pub fn op_process_name_argv(payload: &Value) -> CoreUtilsResult<Value> {
    let pid = payload
        .get("pid")
        .and_then(Value::as_i64)
        .ok_or_else(|| CoreUtilsError::type_error("pid must be an integer"))?;
    let is_windows = payload
        .get("is_windows")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(json!(process_name_argv(pid, is_windows)))
}

pub fn op_is_network_mount(payload: &Value) -> CoreUtilsResult<Value> {
    let path = payload
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::type_error("path must be a string"))?;
    let is_linux = payload
        .get("is_linux")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_macos = payload
        .get("is_macos")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_windows = payload
        .get("is_windows")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(Value::Bool(is_network_mount(
        path, is_linux, is_macos, is_windows,
    )))
}

pub fn op_shlex_split(payload: &Value) -> CoreUtilsResult<Value> {
    let command = match payload.get("command") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => {
            return Err(CoreUtilsError::type_error(
                "command must be a string or None",
            ))
        }
    };
    let posix = payload
        .get("posix")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    Ok(json!(shlex_split(command, posix)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_args_unix_and_windows() {
        assert_eq!(
            get_shell_args("echo hi", false),
            vec!["/bin/sh", "-c", "echo hi"]
        );
        assert_eq!(
            get_shell_args("echo hi", true),
            vec!["cmd.exe", "/c", "echo hi"]
        );
    }

    #[test]
    fn powershell_args_encodes_utf16le_and_enforces_limit() {
        let argv = powershell_args("git commit -m \"it's\" && echo 你好", "pwsh.exe").unwrap();
        assert_eq!(
            &argv[..4],
            &["pwsh.exe", "-NoLogo", "-NoProfile", "-NonInteractive"]
        );
        assert_eq!(argv[argv.len() - 2], "-EncodedCommand");
        let raw = BASE64_STANDARD.decode(&argv[argv.len() - 1]).unwrap();
        assert_eq!(raw.len() % 2, 0);
        let units: Vec<u16> = raw
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let script = String::from_utf16(&units).unwrap();
        assert!(script.contains("$__tofu_source='git commit -m \"it''s\" && echo 你好'\n"));

        let ok = powershell_args(&"x".repeat(11000), "pwsh.exe").unwrap();
        assert_eq!(ok[ok.len() - 2], "-EncodedCommand");

        let err = powershell_args(&"x".repeat(13000), "pwsh.exe").unwrap_err();
        assert_eq!(err.error_type, "ValueError");
        assert!(err.message.contains("too long for a Windows command line"));
    }

    #[test]
    fn list2cmdline_matches_cpython_quoting() {
        assert_eq!(
            windows_list2cmdline(&["a".into(), "b c".into(), "".into(), "d\"e".into()]),
            r#"a "b c" "" d\"e"#
        );
        assert_eq!(
            windows_list2cmdline(&[r#"a\b\"c"#.into(), r#"c:\dir with spaces\"#.into()]),
            r#"a\b\\\"c "c:\dir with spaces\\""#
        );
    }

    #[test]
    fn shlex_split_posix_and_non_posix() {
        assert_eq!(
            shlex_split(Some("echo 'hello world' \"a\\\"b\" c\\ d ''"), true).unwrap(),
            vec!["echo", "hello world", "a\"b", "c d", ""]
        );
        assert_eq!(
            shlex_split(Some(r#"C:\Users\me "arg 1" foo"bar""#), false).unwrap(),
            vec![r"C:\Users\me", "\"arg 1\"", "foo\"bar\""]
        );
        assert_eq!(
            shlex_split(Some("\"foo\"bar"), false).unwrap(),
            vec!["\"foo\"", "bar"]
        );
        assert!(shlex_split(Some("unterminated 'quote"), true).is_err());
        assert!(shlex_split(Some("trailing\\"), true).is_err());
        assert!(shlex_split(None, true).is_err());
    }

    #[test]
    fn network_mount_heuristics() {
        assert!(is_network_mount("/mnt/data", true, false, false));
        assert!(!is_network_mount("/home/user", true, false, false));
        assert!(!is_network_mount("/Volumes/Share", false, true, false));
        assert!(is_network_mount(r"\\server\share", false, false, true));
        assert!(!is_network_mount(r"C:\Users", false, false, true));
    }
}
