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
    if let Ok(mode) = std::env::var("TOFU_AUTH_MODE") {
        return personal(&mode);
    }
    match std::fs::read(data_root.join("config/auth.json")) {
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
}
