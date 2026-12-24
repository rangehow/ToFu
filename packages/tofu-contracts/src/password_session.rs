//! Owner-bound password login between the HTTP host and the SQLite authority.

use serde::{Deserialize, Serialize};

pub const AUTHENTICATION: &str = "tenant.user.authentication";
pub const HEALTH_FIELD: &str = "ownerScopedPasswordSession";
pub const LOOKUP_SCOPE_FIELD: &str = "_nativePasswordSessionLookup";
pub const PROOF_FIELD: &str = "_nativePasswordSessionProof";

const SESSION_SCOPES: [&str; 13] = [
    "chat",
    "tasks",
    "conversations",
    "files",
    "agents:paper",
    "agents:translate",
    "agents:memory",
    "agents:browser",
    "agents:search",
    "agents:image",
    "webhooks",
    "capabilities",
    "usage",
];

pub fn scopes(role: &str, model_relay: bool) -> Vec<String> {
    if role == "admin" {
        return vec!["admin".into()];
    }
    let mut scopes = SESSION_SCOPES.to_vec();
    if !model_relay {
        scopes.retain(|scope| *scope != "chat");
        scopes.extend(["providers", "agents:run"]);
    }
    scopes.sort_unstable();
    scopes.into_iter().map(str::to_owned).collect()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PasswordSessionMint {
    #[serde(rename = "user_id")]
    pub owner_user_id: u64,
    pub account_user_id: String,
    pub password_record_digest: String,
    pub role: String,
    pub model_relay: bool,
    pub credential_id: String,
    pub prefix: String,
    pub secret_hash: String,
    pub created_at: f64,
}

impl PasswordSessionMint {
    pub fn valid(&self) -> bool {
        i64::try_from(self.owner_user_id).is_ok_and(|id| id > 0)
            && !self.account_user_id.trim().is_empty()
            && self.account_user_id.chars().count() <= 256
            && matches!(self.role.as_str(), "user" | "admin")
            && is_digest(&self.password_record_digest)
            && is_digest(&self.secret_hash)
    }

    pub fn sqlite_proof_message(&self, receipt: &str) -> serde_json::Result<Vec<u8>> {
        serde_json::to_vec(&("tofu.sqlite.password-session-mint/v1", receipt, self))
    }
}

fn is_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_mint() -> PasswordSessionMint {
        PasswordSessionMint {
            owner_user_id: 42,
            account_user_id: "acct-42".into(),
            password_record_digest: "a".repeat(64),
            role: "user".into(),
            model_relay: true,
            credential_id: "cred-1".into(),
            prefix: "tf_".into(),
            secret_hash: "0123456789abcdef".repeat(4),
            created_at: 1_700_000_000.5,
        }
    }

    #[test]
    fn scopes_splits_admin_relay_and_direct_provider_roles() {
        assert_eq!(scopes("admin", true), vec!["admin".to_owned()]);
        assert_eq!(scopes("admin", false), vec!["admin".to_owned()]);

        let relay = scopes("user", true);
        assert!(relay.contains(&"chat".to_owned()));
        assert!(!relay.contains(&"providers".to_owned()));
        assert!(!relay.contains(&"agents:run".to_owned()));
        assert!(relay.windows(2).all(|w| w[0] <= w[1]));

        let direct = scopes("user", false);
        assert!(!direct.contains(&"chat".to_owned()));
        assert!(direct.contains(&"providers".to_owned()));
        assert!(direct.contains(&"agents:run".to_owned()));
        assert!(direct.windows(2).all(|w| w[0] <= w[1]));
    }

    #[test]
    fn password_session_mint_validation_serde_and_proof_message() {
        let mint = sample_mint();
        assert!(mint.valid());

        let proof_a = mint.sqlite_proof_message("rcpt-1").unwrap();
        let proof_b = mint.sqlite_proof_message("rcpt-2").unwrap();
        assert_ne!(proof_a, proof_b);
        let decoded: serde_json::Value = serde_json::from_slice(&proof_a).unwrap();
        assert_eq!(decoded[0], "tofu.sqlite.password-session-mint/v1");
        assert_eq!(decoded[1], "rcpt-1");
        assert_eq!(decoded[2]["user_id"], 42);

        let mut bad_owner = mint.clone();
        bad_owner.owner_user_id = 0;
        assert!(!bad_owner.valid());

        let mut huge_owner = mint.clone();
        huge_owner.owner_user_id = u64::MAX;
        assert!(!huge_owner.valid());

        let mut blank_acct = mint.clone();
        blank_acct.account_user_id = "   ".into();
        assert!(!blank_acct.valid());

        let mut long_acct = mint.clone();
        long_acct.account_user_id = "x".repeat(257);
        assert!(!long_acct.valid());

        let mut bad_role = mint.clone();
        bad_role.role = "guest".into();
        assert!(!bad_role.valid());

        let mut upper_digest = mint.clone();
        upper_digest.password_record_digest = "A".repeat(64);
        assert!(!upper_digest.valid());

        let mut short_secret = mint;
        short_secret.secret_hash = "abc".into();
        assert!(!short_secret.valid());

        let raw_with_unknown = serde_json::json!({
            "user_id": 1,
            "account_user_id": "a",
            "password_record_digest": "a".repeat(64),
            "role": "admin",
            "model_relay": false,
            "credential_id": "c",
            "prefix": "p",
            "secret_hash": "b".repeat(64),
            "created_at": 1.0,
            "unexpected": true
        });
        let err = serde_json::from_value::<PasswordSessionMint>(raw_with_unknown)
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown field `unexpected`"), "got: {err}");
    }
}
