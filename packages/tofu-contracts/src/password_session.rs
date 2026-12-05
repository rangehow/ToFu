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
