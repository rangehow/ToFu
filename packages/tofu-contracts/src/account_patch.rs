//! Private storage command behind the administrator account PATCH.

use serde::{Deserialize, Serialize};

pub const ADMIN_USER_PATCH: &str = "tenant.user.patch";
pub const ADMIN_USER_PATCH_HEALTH_FIELD: &str = "ownerScopedAdminUserPatch";
pub const ADMIN_USER_PATCH_PROOF_FIELD: &str = "_nativeAdminUserPatchProof";
pub const USER_ROLES: [&str; 2] = ["user", "admin"];
pub const USER_STATUSES: [&str; 3] = ["active", "suspended", "deleted"];
pub const OPERATOR_KEY_HEALTH_FIELD: &str = "ownerScopedOperatorKeys";
pub const OPERATOR_KEY_FIELD: &str = "operator_key";
pub const OPERATOR_KEY_PROOF_FIELD: &str = "_nativeOperatorKeyProof";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AccountPatchActor {
    Credential {
        owner_user_id: u64,
        credential_id: String,
        tenant_id: String,
    },
    PersonalOpen,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountPatch {
    pub user_id: String,
    #[serde(rename = "owner_user_id")]
    pub target_owner_user_id: u64,
    pub actor: AccountPatchActor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

impl AccountPatch {
    pub fn valid(&self) -> bool {
        positive_owner(self.target_owner_user_id)
            && nonempty_text(&self.user_id, 256)
            && (self.role.is_some() || self.status.is_some())
            && self
                .role
                .as_deref()
                .is_none_or(|role| USER_ROLES.contains(&role))
            && self
                .status
                .as_deref()
                .is_none_or(|status| USER_STATUSES.contains(&status))
            && match &self.actor {
                AccountPatchActor::Credential {
                    owner_user_id,
                    credential_id,
                    tenant_id,
                } => {
                    positive_owner(*owner_user_id)
                        && nonempty_text(credential_id, 128)
                        && tenant_id.chars().count() <= 256
                }
                AccountPatchActor::PersonalOpen => true,
            }
    }

    pub fn sqlite_actor_owner(&self) -> Option<u64> {
        match &self.actor {
            AccountPatchActor::Credential {
                owner_user_id,
                tenant_id,
                ..
            } if tenant_id.is_empty() => Some(*owner_user_id),
            _ => None,
        }
    }

    pub fn sqlite_proof_message(&self, command_id: &str) -> serde_json::Result<Vec<u8>> {
        serde_json::to_vec(&("tofu.sqlite.admin-user-patch/v1", command_id, self))
    }
}

fn positive_owner(owner: u64) -> bool {
    i64::try_from(owner).is_ok_and(|owner| owner > 0)
}

fn nonempty_text(value: &str, maximum: usize) -> bool {
    !value.trim().is_empty() && value.chars().count() <= maximum
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatorKeyMutation {
    #[serde(rename = "user_id")]
    pub requester_owner_user_id: u64,
    pub actor: AccountPatchActor,
    pub operator_key: serde_json::Map<String, serde_json::Value>,
}

impl OperatorKeyMutation {
    pub fn sqlite_actor_owner(&self, operation: &str) -> Option<u64> {
        use serde_json::Value;

        let AccountPatchActor::Credential {
            owner_user_id,
            credential_id,
            tenant_id,
        } = &self.actor
        else {
            return None;
        };
        let fields: &[&str] = match operation {
            "credential.create" => &[
                "owner_user_id",
                "tenant_id",
                "credential_id",
                "account_user_id",
                "name",
                "prefix",
                "secret_hash",
                "scopes",
                "rate_limit_rpm",
                "rate_limit_tpd",
                "created_at",
                "expires_at",
                "metadata",
            ],
            "credential.update" => &["owner_user_id", "tenant_id", "credential_id", "updates"],
            _ => return None,
        };
        let key = &self.operator_key;
        (positive_owner(*owner_user_id)
            && *owner_user_id == self.requester_owner_user_id
            && nonempty_text(credential_id, 128)
            && tenant_id.is_empty()
            && key.len() == fields.len()
            && fields.iter().all(|field| key.contains_key(*field))
            && key.get("owner_user_id").and_then(Value::as_u64) == Some(*owner_user_id)
            && key.get("tenant_id").and_then(Value::as_str) == Some(""))
        .then_some(*owner_user_id)
    }

    pub fn sqlite_proof_message(
        &self,
        operation: &str,
        command_id: &str,
    ) -> serde_json::Result<Vec<u8>> {
        serde_json::to_vec(&("tofu.sqlite.operator-key/v1", operation, command_id, self))
    }
}

pub const ADMIN_USER_KEY_MINT: &str = "credential.create";
pub const ADMIN_USER_KEY_MINT_HEALTH_FIELD: &str = "ownerScopedAdminUserKeyMint";
pub const ADMIN_USER_KEY_MINT_PROOF_FIELD: &str = "_nativeAdminUserKeyMintProof";

/// SQLite's signed administrator command carries the actor separately from the
/// target account. The authority checks both in the credential transaction.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminUserKeyMint {
    #[serde(rename = "user_id")]
    pub requester_owner_user_id: u64,
    #[serde(rename = "owner_user_id")]
    pub target_owner_user_id: u64,
    pub actor: AccountPatchActor,
    pub credential: AdminUserKey,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminUserKey {
    pub account_user_id: String,
    pub credential_id: String,
    pub name: String,
    pub prefix: String,
    pub secret_hash: String,
    pub scopes: Vec<String>,
    pub rate_limit_rpm: i64,
    pub rate_limit_tpd: i64,
    pub created_at: f64,
}

impl AdminUserKeyMint {
    pub fn sqlite_actor_owner(&self) -> Option<u64> {
        match &self.actor {
            AccountPatchActor::Credential {
                owner_user_id,
                credential_id,
                tenant_id,
            } if *owner_user_id == self.requester_owner_user_id
                && positive_owner(*owner_user_id)
                && positive_owner(self.target_owner_user_id)
                && tenant_id.is_empty()
                && nonempty_text(credential_id, 128) =>
            {
                Some(*owner_user_id)
            }
            _ => None,
        }
    }

    pub fn sqlite_proof_message(&self, command_id: &str) -> serde_json::Result<Vec<u8>> {
        serde_json::to_vec(&("tofu.sqlite.admin-user-key-mint/v1", command_id, self))
    }
}

pub const ADMIN_USER_CREATE: &str = "tenant.user.create";
pub const ADMIN_USER_CREATE_HEALTH_FIELD: &str = "ownerScopedAdminUserCreate";
pub const ADMIN_USER_CREATE_PROOF_FIELD: &str = "_nativeAdminUserCreateProof";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminUserCreate {
    pub actor: AccountPatchActor,
    pub user_id: String,
    pub email: String,
    pub password_hash: String,
    pub display_name: String,
    pub role: String,
    pub created_at: i64,
}

impl AdminUserCreate {
    pub fn sqlite_actor_owner(&self) -> Option<u64> {
        let AccountPatchActor::Credential {
            owner_user_id,
            credential_id,
            tenant_id,
        } = &self.actor
        else {
            return None;
        };
        (positive_owner(*owner_user_id)
            && tenant_id.is_empty()
            && nonempty_text(credential_id, 128)
            && nonempty_text(&self.user_id, 256)
            && nonempty_text(&self.email, 320)
            && self.password_hash.chars().count() <= 512
            && self.display_name.chars().count() <= 256
            && USER_ROLES.contains(&self.role.as_str())
            && self.created_at >= 0)
            .then_some(*owner_user_id)
    }

    pub fn sqlite_proof_message(&self, command_id: &str) -> serde_json::Result<Vec<u8>> {
        serde_json::to_vec(&("tofu.sqlite.admin-user-create/v1", command_id, self))
    }
}
