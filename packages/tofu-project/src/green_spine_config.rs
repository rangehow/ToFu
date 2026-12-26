#![forbid(unsafe_code)]
//! Green Spine configuration schema and layered resolution.
//!
//! Resolution order (highest precedence first):
//! 1. `TOFU_GREEN_SPINE_CHECK_CMD` environment override (with optional
//!    `TOFU_GREEN_SPINE_AUTO_REVERT`).
//! 2. Local untracked override at `<repo_root>/.tofu/green-spine.json`.
//! 3. Tracked repository config at `<repo_root>/tofu.green-spine.json`.

use std::path::Path;

use serde::{Deserialize, Serialize};

/// Tracked repository-root Green Spine configuration filename.
pub const TRACKED_GREEN_SPINE_CONFIG_FILENAME: &str = "tofu.green-spine.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GreenSpineConfig {
    pub check_command: String,
    #[serde(default)]
    pub auto_revert: bool,
    #[serde(default = "default_max_bisect_window")]
    pub max_bisect_window: usize,
}

fn default_max_bisect_window() -> usize {
    16
}

fn load_green_spine_file(path: &Path) -> Option<GreenSpineConfig> {
    let bytes = crate::fs_compat::read_regular_nofollow_bounded(
        path,
        crate::context_core::MAX_GUIDANCE_BYTES as u64,
    )
    .ok()?;
    let raw = String::from_utf8(bytes).ok()?;
    let cfg = serde_json::from_str::<GreenSpineConfig>(&raw).ok()?;
    if cfg.check_command.trim().is_empty() {
        return None;
    }
    Some(cfg)
}

/// Loads Green Spine configuration for `repo_root` using process environment
/// overrides first, then `.tofu/green-spine.json`, then tracked
/// `tofu.green-spine.json`.
pub fn load_green_spine_config(repo_root: &Path) -> Option<GreenSpineConfig> {
    load_green_spine_config_with_env(repo_root, |key| std::env::var(key).ok())
}

/// Deterministic, thread-safe variant of [`load_green_spine_config`] taking an
/// explicit environment lookup closure.
pub fn load_green_spine_config_with_env<F>(repo_root: &Path, env_get: F) -> Option<GreenSpineConfig>
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(check_command) = env_get("TOFU_GREEN_SPINE_CHECK_CMD")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
    {
        return Some(GreenSpineConfig {
            check_command,
            auto_revert: env_get("TOFU_GREEN_SPINE_AUTO_REVERT")
                .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
                .unwrap_or(false),
            max_bisect_window: default_max_bisect_window(),
        });
    }

    let local_override = repo_root.join(".tofu").join("green-spine.json");
    if let Some(cfg) = load_green_spine_file(&local_override) {
        return Some(cfg);
    }

    let tracked_path = repo_root.join(TRACKED_GREEN_SPINE_CONFIG_FILENAME);
    load_green_spine_file(&tracked_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tempdir_guard::TempDirGuard;
    use std::collections::HashMap;
    use std::fs;

    #[test]
    fn loads_tracked_config_and_applies_local_and_env_precedence() {
        let tmp = TempDirGuard::new("tofu-gs-cfg-order-").expect("tempdir");
        let repo = tmp.path();
        let no_env = |_: &str| None;

        // Absent everywhere -> None.
        assert!(load_green_spine_config_with_env(repo, no_env).is_none());

        // Tracked repo config loads when `.tofu/green-spine.json` is absent.
        let tracked = repo.join(TRACKED_GREEN_SPINE_CONFIG_FILENAME);
        fs::write(
            &tracked,
            r#"{"checkCommand":"tracked-cmd","autoRevert":false,"maxBisectWindow":12}"#,
        )
        .expect("write tracked");
        let cfg = load_green_spine_config_with_env(repo, no_env).expect("tracked loads");
        assert_eq!(cfg.check_command, "tracked-cmd");
        assert!(!cfg.auto_revert);
        assert_eq!(cfg.max_bisect_window, 12);

        // Local `.tofu/green-spine.json` overrides tracked `tofu.green-spine.json`.
        fs::create_dir_all(repo.join(".tofu")).expect("mkdir .tofu");
        let local = repo.join(".tofu").join("green-spine.json");
        fs::write(
            &local,
            r#"{"checkCommand":"local-cmd","autoRevert":true,"maxBisectWindow":6}"#,
        )
        .expect("write local");
        let cfg = load_green_spine_config_with_env(repo, no_env).expect("local overrides tracked");
        assert_eq!(cfg.check_command, "local-cmd");
        assert!(cfg.auto_revert);
        assert_eq!(cfg.max_bisect_window, 6);

        // `TOFU_GREEN_SPINE_CHECK_CMD` env overrides BOTH local and tracked configs.
        let mut env_map = HashMap::new();
        env_map.insert(
            "TOFU_GREEN_SPINE_CHECK_CMD".to_owned(),
            "env-override-cmd".to_owned(),
        );
        env_map.insert("TOFU_GREEN_SPINE_AUTO_REVERT".to_owned(), "true".to_owned());
        let cfg = load_green_spine_config_with_env(repo, |k| env_map.get(k).cloned())
            .expect("env overrides files");
        assert_eq!(cfg.check_command, "env-override-cmd");
        assert!(cfg.auto_revert);
        assert_eq!(cfg.max_bisect_window, 16);
    }

    #[cfg(unix)]
    #[test]
    fn tracked_config_rejects_symlink_oversized_and_fifo() {
        use std::os::unix::fs::symlink;

        let tmp = TempDirGuard::new("tofu-gs-tracked-hardening-").expect("tempdir");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).expect("mkdir repo");
        let tracked = repo.join(TRACKED_GREEN_SPINE_CONFIG_FILENAME);
        let valid_src = tmp.path().join("valid.json");
        let valid_bytes = br#"{"checkCommand":"true"}"#;
        fs::write(&valid_src, valid_bytes).expect("write valid");

        // Symlink refused.
        symlink(&valid_src, &tracked).expect("symlink");
        assert!(load_green_spine_config_with_env(&repo, |_| None).is_none());
        fs::remove_file(&tracked).expect("rm symlink");

        // Oversized refused.
        let mut big = vec![b' '; crate::context_core::MAX_GUIDANCE_BYTES];
        big.extend_from_slice(valid_bytes);
        fs::write(&tracked, &big).expect("write big");
        assert!(load_green_spine_config_with_env(&repo, |_| None).is_none());
        fs::remove_file(&tracked).expect("rm big");

        // FIFO refused without blocking.
        crate::fs_compat::make_fifo(&tracked);
        let repo_clone = repo.clone();
        let res: Option<GreenSpineConfig> =
            crate::state_file::run_nonblocking_fifo(&tracked, "tracked FIFO", move || {
                Ok::<_, crate::error::ProjectError>(load_green_spine_config_with_env(
                    &repo_clone,
                    |_| None,
                ))
            })
            .expect("nonblocking");
        assert!(res.is_none());
    }
}
