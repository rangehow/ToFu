//! Shared non-secret checks for personal Antigravity conversation execution.

use serde_json::Value;
use std::path::{Path, PathBuf};

pub const ATTEMPT_ACCOUNT: &str = "_antigravityAccountId";
pub const RESIDENT_CAPABILITY: &str = "antigravity_text_turn";

/// Locate the CLI visible to the personal host's processes.
pub fn find_cli() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let home_bin = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(|home| PathBuf::from(home).join(".local").join("bin"));
    std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .chain(home_bin)
        .map(|directory| directory.join("agy"))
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

/// The selected model-routing document's verified personal CLI account.
pub fn verified_account(authority: &Value) -> Option<&str> {
    let mut accounts = authority["document"]["subscription_accounts"]
        .as_array()?
        .iter()
        .filter(|row| {
            row["provider"] == "antigravity"
                && row["method"] == "local_cli"
                && row["expires_at"].as_f64().is_some_and(|time| time >= 1.0)
                && ["secret_reference", "credential_id"]
                    .into_iter()
                    .all(|key| row[key].is_null() || row[key].as_str() == Some(""))
        });
    let account = accounts.next()?["account_id"]
        .as_str()
        .filter(|id| !id.is_empty())?;
    accounts.next().is_none().then_some(account)
}

/// A resident checks the live host mode before spending an accepted personal grant.
pub fn personal_host_enabled(data_root: &Path) -> bool {
    personal_host_enabled_with_env(data_root, std::env::var("TOFU_AUTH_MODE").ok().as_deref())
}

fn personal_host_enabled_with_env(data_root: &Path, env_mode: Option<&str>) -> bool {
    let personal = |mode: &str| {
        matches!(
            mode.trim().to_ascii_lowercase().as_str(),
            "open"
                | "public"
                | "none"
                | "off"
                | "disabled"
                | "no-auth"
                | "noauth"
                | "private"
                | "on"
                | "enabled"
                | "token"
                | "bearer"
        )
    };
    if let Some(mode) = env_mode.map(str::trim).filter(|m| !m.is_empty()) {
        return personal(mode);
    }
    match crate::codex_native::read_bounded_regular_file(&data_root.join("config/auth.json")) {
        Ok(data) => serde_json::from_slice::<Value>(&data)
            .ok()
            .is_some_and(|config| config["mode"].as_str().is_some_and(personal)),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn authority(accounts: Vec<Value>) -> Value {
        json!({ "document": { "subscription_accounts": accounts } })
    }

    fn cli_account(id: &str) -> Value {
        json!({
            "provider": "antigravity",
            "method": "local_cli",
            "expires_at": 10.0,
            "secret_reference": "",
            "credential_id": null,
            "account_id": id,
        })
    }

    #[test]
    fn a_single_verified_cli_account_is_selected() {
        assert_eq!(
            verified_account(&authority(vec![cli_account("a")])),
            Some("a")
        );
    }

    #[test]
    fn multiple_or_secret_bearing_cli_accounts_are_refused() {
        assert_eq!(
            verified_account(&authority(vec![cli_account("a"), cli_account("b")])),
            None
        );
        let mut secret = cli_account("a");
        secret["secret_reference"] = json!("vault:antigravity");
        assert_eq!(verified_account(&authority(vec![secret])), None);
    }

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "tofu-oauth-antigravity-{label}-{}-{nanos}-{seq}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn personal_host_enabled_defaults_true_on_missing_and_rejects_oversized() {
        let missing = TempDirGuard::new("missing");
        assert!(personal_host_enabled_with_env(&missing.0, None));
        assert!(personal_host_enabled_with_env(&missing.0, Some("open")));
        assert!(!personal_host_enabled_with_env(
            &missing.0,
            Some("multi-user")
        ));

        let open_dir = TempDirGuard::new("open");
        std::fs::create_dir_all(open_dir.0.join("config")).unwrap();
        std::fs::write(open_dir.0.join("config/auth.json"), r#"{"mode":"open"}"#).unwrap();
        assert!(personal_host_enabled_with_env(&open_dir.0, None));

        let multi_dir = TempDirGuard::new("multi");
        std::fs::create_dir_all(multi_dir.0.join("config")).unwrap();
        std::fs::write(
            multi_dir.0.join("config/auth.json"),
            r#"{"mode":"multi-user"}"#,
        )
        .unwrap();
        assert!(!personal_host_enabled_with_env(&multi_dir.0, None));

        let oversize_dir = TempDirGuard::new("oversize");
        std::fs::create_dir_all(oversize_dir.0.join("config")).unwrap();
        let pad = "a".repeat(crate::codex_native::MAX_FILE_BYTES as usize);
        let payload = format!(r#"{{"mode":"open","pad":"{pad}"}}"#);
        std::fs::write(oversize_dir.0.join("config/auth.json"), payload).unwrap();
        assert!(!personal_host_enabled_with_env(&oversize_dir.0, None));
    }

    #[cfg(unix)]
    #[test]
    fn personal_host_enabled_rejects_symlink_dir_and_fifo_without_blocking() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        use std::sync::mpsc;
        use std::time::Duration;

        let target_dir = TempDirGuard::new("target");
        let real_auth = target_dir.0.join("auth.json");
        std::fs::write(&real_auth, r#"{"mode":"open"}"#).unwrap();

        // Non-secret config/auth.json remains readable even with group-writable mode.
        let gw_dir = TempDirGuard::new("group-writable");
        std::fs::create_dir_all(gw_dir.0.join("config")).unwrap();
        let gw_auth = gw_dir.0.join("config/auth.json");
        std::fs::write(&gw_auth, r#"{"mode":"open"}"#).unwrap();
        std::fs::set_permissions(&gw_auth, std::fs::Permissions::from_mode(0o664)).unwrap();
        assert!(personal_host_enabled_with_env(&gw_dir.0, None));

        let link_dir = TempDirGuard::new("link");
        std::fs::create_dir_all(link_dir.0.join("config")).unwrap();
        symlink(&real_auth, link_dir.0.join("config/auth.json")).unwrap();
        assert!(!personal_host_enabled_with_env(&link_dir.0, None));

        let dangling_dir = TempDirGuard::new("dangling");
        std::fs::create_dir_all(dangling_dir.0.join("config")).unwrap();
        symlink(
            target_dir.0.join("does-not-exist"),
            dangling_dir.0.join("config/auth.json"),
        )
        .unwrap();
        assert!(!personal_host_enabled_with_env(&dangling_dir.0, None));

        let sub_dir = TempDirGuard::new("dir");
        std::fs::create_dir_all(sub_dir.0.join("config/auth.json")).unwrap();
        assert!(!personal_host_enabled_with_env(&sub_dir.0, None));

        let fifo_dir = TempDirGuard::new("fifo");
        std::fs::create_dir_all(fifo_dir.0.join("config")).unwrap();
        let fifo = fifo_dir.0.join("config/auth.json");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed: {status:?}");
        let fifo_root = fifo_dir.0.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(personal_host_enabled_with_env(&fifo_root, None));
        });
        let enabled = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("personal_host_enabled blocked on FIFO");
        assert!(!enabled);
    }
}
