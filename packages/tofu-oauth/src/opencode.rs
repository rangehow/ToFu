//! Shared non-secret checks for personal OpenCode CLI conversation execution.
//!
//! OpenCode is a `local_cli` subscription: the installed `opencode` binary
//! owns its login (or anonymous free tier), model catalog and quota. Tofu
//! never reads its credential store; the ACP catalog probe is the only
//! supply evidence, and free labels join vendor cost facts there.

use serde_json::Value;
use std::path::PathBuf;

pub const RESIDENT_CAPABILITY: &str = "opencode_text_turn";
pub const RUNTIME: &str = "opencode_acp";
pub const SUBSCRIPTION: &str = "opencode";

/// The exact external-runtime selection object for OpenCode conversations.
pub fn is_selection(value: &Value) -> bool {
    value.get("runtime").and_then(Value::as_str) == Some(RUNTIME)
        && value.get("subscription").and_then(Value::as_str) == Some(SUBSCRIPTION)
        && value.as_object().is_some_and(|obj| obj.len() == 2)
}

/// Locate the OpenCode CLI visible to the personal host's processes.
pub fn find_cli() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut dirs: Vec<PathBuf> = std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .collect();
    if let Some(home) = &home {
        dirs.push(home.join(".local").join("bin"));
        dirs.push(home.join(".opencode").join("bin"));
    }
    dirs.into_iter()
        .map(|directory| directory.join("opencode"))
        .find(|candidate| {
            let Ok(metadata) = std::fs::metadata(candidate) else {
                return false;
            };
            if !metadata.is_file() {
                return false;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                metadata.permissions().mode() & 0o111 != 0
            }
            #[cfg(not(unix))]
            {
                true
            }
        })
}

/// Keep only executable candidates under a directory list (test seam).
pub fn find_cli_in(directories: &[PathBuf]) -> Option<PathBuf> {
    directories
        .iter()
        .map(|directory| directory.join("opencode"))
        .find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn selection_requires_exact_runtime_and_subscription() {
        assert!(is_selection(
            &json!({"runtime":"opencode_acp","subscription":"opencode"})
        ));
        assert!(!is_selection(
            &json!({"runtime":"acp","subscription":"antigravity"})
        ));
        assert!(!is_selection(&json!({"runtime":"opencode_acp"})));
        assert!(!is_selection(
            &json!({"runtime":"opencode_acp","subscription":"opencode","model":"x"})
        ));
        assert!(!is_selection(&json!(null)));
    }

    #[test]
    fn find_cli_in_locates_an_executable_file() {
        let dir = std::env::temp_dir().join(format!("tofu-opencode-find-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let candidate = dir.join("opencode");
        std::fs::write(&candidate, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(
            find_cli_in(std::slice::from_ref(&dir)),
            Some(candidate.clone())
        );
        std::fs::remove_file(candidate).unwrap();
        assert_eq!(find_cli_in(std::slice::from_ref(&dir)), None);
        std::fs::remove_dir(dir).unwrap();
    }
}
