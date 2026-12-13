use serde_json::{json, Map, Value};
use sha2::Sha256;
use tofu_contracts::account_patch::{
    AccountPatch, AdminUserCreate, AdminUserKeyMint, OperatorKeyMutation,
    ADMIN_USER_CREATE_PROOF_FIELD, ADMIN_USER_KEY_MINT_PROOF_FIELD, ADMIN_USER_PATCH_PROOF_FIELD,
    OPERATOR_KEY_PROOF_FIELD,
};
use tofu_contracts::password_session::{self, PasswordSessionMint};

use crate::session::{TransportError, TransportResult, WireResponse};

use super::connector::SqlSession;
use super::refusal;

pub(super) struct AccountAuthScope {
    pub(super) account_patch: Option<AccountPatch>,
    pub(super) operator_key: Option<OperatorKeyMutation>,
    pub(super) admin_user_key_mint: Option<AdminUserKeyMint>,
    pub(super) admin_user_create: Option<AdminUserCreate>,
    pub(super) password_authentication: bool,
    pub(super) password_session_mint: Option<PasswordSessionMint>,
    pub(super) account_command: bool,
    pub(super) scoped_read: bool,
    pub(super) account_selector_read: bool,
}

impl SqlSession {
    pub(super) fn evaluate_account_auth(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        command_id: Option<&str>,
    ) -> Result<AccountAuthScope, WireResponse> {
        use tofu_contracts::account_patch::{
            ADMIN_USER_CREATE, ADMIN_USER_KEY_MINT, ADMIN_USER_PATCH, OPERATOR_KEY_FIELD,
        };
        let account_patch = if operation == ADMIN_USER_PATCH {
            if !self.admin_user_patch {
                return Err(refusal(
                    "database_unsupported",
                    "SQL Sidecar administrator account patch is unavailable",
                ));
            }
            if command_id.is_none() {
                return Err(refusal(
                    "database_protocol_error",
                    "Administrator account patch requires a command receipt",
                ));
            }
            let patch: AccountPatch = match serde_json::from_value(Value::Object(payload.clone())) {
                Ok(patch) => patch,
                Err(_) => {
                    return Err(refusal(
                        "database_protocol_error",
                        "Invalid administrator account patch",
                    ))
                }
            };
            if !patch.valid() || patch.sqlite_actor_owner() != Some(self.owner) {
                return Err(refusal(
                    "database_forbidden",
                    "Administrator account patch escaped the configured SQLite scope",
                ));
            }
            Some(patch)
        } else {
            None
        };
        let operator_key = if payload.contains_key(OPERATOR_KEY_FIELD) {
            if !self.operator_keys {
                return Err(refusal(
                    "database_unsupported",
                    "SQL Sidecar administrator key management is unavailable",
                ));
            }
            let key: OperatorKeyMutation =
                match serde_json::from_value(Value::Object(payload.clone())) {
                    Ok(key) => key,
                    Err(_) => {
                        return Err(refusal(
                            "database_protocol_error",
                            "Invalid administrator key request",
                        ))
                    }
                };
            if key.sqlite_actor_owner(operation) != Some(self.owner) || command_id.is_none() {
                return Err(refusal(
                    "database_forbidden",
                    "Administrator key request escaped the configured SQLite scope",
                ));
            }
            Some(key)
        } else {
            None
        };
        let admin_user_key_mint = if operation == ADMIN_USER_KEY_MINT
            && payload.contains_key("actor")
            && operator_key.is_none()
        {
            if !self.admin_user_key_mint {
                return Err(refusal(
                    "database_unsupported",
                    "SQL Sidecar administrator user key issuance is unavailable",
                ));
            }
            if command_id.is_none() {
                return Err(refusal(
                    "database_protocol_error",
                    "Administrator user key issuance requires a command receipt",
                ));
            }
            let mint: AdminUserKeyMint =
                match serde_json::from_value(Value::Object(payload.clone())) {
                    Ok(mint) => mint,
                    Err(_) => {
                        return Err(refusal(
                            "database_protocol_error",
                            "Invalid administrator user key request",
                        ))
                    }
                };
            if mint.sqlite_actor_owner() != Some(self.owner) {
                return Err(refusal(
                    "database_forbidden",
                    "Administrator user key issuance escaped the configured SQLite scope",
                ));
            }
            Some(mint)
        } else {
            None
        };
        let admin_user_create = if operation == ADMIN_USER_CREATE && payload.contains_key("actor") {
            if !self.admin_user_create {
                return Err(refusal(
                    "database_unsupported",
                    "SQL Sidecar administrator account creation is unavailable",
                ));
            }
            let create: AdminUserCreate =
                match serde_json::from_value(Value::Object(payload.clone())) {
                    Ok(value) => value,
                    Err(_) => {
                        return Err(refusal(
                            "database_protocol_error",
                            "Invalid administrator account creation request",
                        ))
                    }
                };
            if create.sqlite_actor_owner() != Some(self.owner) || command_id.is_none() {
                return Err(refusal(
                    "database_forbidden",
                    "Administrator account creation escaped the configured owner",
                ));
            }
            Some(create)
        } else {
            None
        };
        use tofu_contracts::password_session::{self, PasswordSessionMint};
        let password_authentication = operation == password_session::AUTHENTICATION;
        let password_session_mint =
            if operation == "credential.create" && payload.contains_key("password_record_digest") {
                if !self.password_session {
                    return Err(refusal(
                        "database_unsupported",
                        "SQL Sidecar password sessions are unavailable",
                    ));
                }
                let mint: PasswordSessionMint =
                    match serde_json::from_value(Value::Object(payload.clone())) {
                        Ok(value) => value,
                        Err(_) => {
                            return Err(refusal(
                                "database_protocol_error",
                                "Invalid password session request",
                            ))
                        }
                    };
                if !mint.valid() || mint.owner_user_id != self.owner || command_id.is_none() {
                    return Err(refusal(
                        "database_forbidden",
                        "Password session escaped the configured owner",
                    ));
                }
                Some(mint)
            } else {
                None
            };
        if password_authentication {
            if !self.password_session {
                return Err(refusal(
                    "database_unsupported",
                    "SQL Sidecar password sessions are unavailable",
                ));
            }
            if command_id.is_some()
                || payload.len() != 2
                || payload.get("user_id").and_then(Value::as_u64) != Some(self.owner)
                || !payload
                    .get("email")
                    .and_then(Value::as_str)
                    .is_some_and(|email| !email.trim().is_empty())
            {
                return Err(refusal(
                    "database_forbidden",
                    "Password lookup escaped the configured owner",
                ));
            }
        }
        let account_command = account_patch.is_some()
            || admin_user_key_mint.is_some()
            || password_session_mint.is_some()
            || admin_user_create.is_some()
            || operator_key.is_some();
        use tofu_contracts::account_read::{
            AccountReadScope, ADMIN_USER_GET, ADMIN_USER_LIST, ADMIN_USER_SCOPE_FIELD,
            BILLING_SCOPE_FIELD, LEDGER_LIST, PAYMENT_LIST, REDEEM_CODE_LIST, WALLET_GET,
        };
        let billing_read = matches!(operation, PAYMENT_LIST | REDEEM_CODE_LIST);
        let admin_user_directory = operation == ADMIN_USER_LIST;
        let admin_user_detail =
            operation == ADMIN_USER_GET && payload.contains_key(ADMIN_USER_SCOPE_FIELD);
        let admin_user_read = admin_user_detail || admin_user_directory;
        let wallet_ledger_read = matches!(operation, WALLET_GET | LEDGER_LIST)
            && payload.contains_key(BILLING_SCOPE_FIELD);
        let scoped_read = billing_read || wallet_ledger_read || admin_user_read;
        let account_selector_read =
            operation == PAYMENT_LIST || wallet_ledger_read || admin_user_detail;
        if scoped_read {
            let (available, scope_field) = if admin_user_read {
                let available = if admin_user_directory {
                    self.admin_user_directory
                } else {
                    self.admin_user_read
                };
                (available, ADMIN_USER_SCOPE_FIELD)
            } else {
                let available = if wallet_ledger_read {
                    self.wallet_ledger_read
                } else {
                    self.billing_read
                };
                (available, BILLING_SCOPE_FIELD)
            };
            if !available {
                return Err(refusal(
                    "database_unsupported",
                    "SQL Sidecar account read is unavailable",
                ));
            }
            let scope = payload
                .get(scope_field)
                .and_then(|value| serde_json::from_value::<AccountReadScope>(value.clone()).ok());
            let valid_scope = scope
                .is_some_and(|scope| scope.owner_user_id == self.owner && scope.permits(operation));
            let allowed_fields: &[&str] = match operation {
                WALLET_GET => &["user_id", BILLING_SCOPE_FIELD],
                LEDGER_LIST => &["user_id", "limit", "offset", "kinds", BILLING_SCOPE_FIELD],
                PAYMENT_LIST => &[
                    "user_id",
                    "provider",
                    "status",
                    "limit",
                    "offset",
                    BILLING_SCOPE_FIELD,
                ],
                REDEEM_CODE_LIST => &[
                    "user_id",
                    "batch",
                    "status",
                    "limit",
                    "offset",
                    BILLING_SCOPE_FIELD,
                ],
                ADMIN_USER_LIST => &[
                    "user_id",
                    "limit",
                    "offset",
                    "status",
                    ADMIN_USER_SCOPE_FIELD,
                ],
                _ => &["user_id", ADMIN_USER_SCOPE_FIELD],
            };
            let valid_selector = if account_selector_read {
                payload
                    .get("user_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.trim().is_empty())
            } else {
                // Directory and redemption reads carry the configured numeric requester.
                payload.get("user_id").and_then(Value::as_u64) == Some(self.owner)
            };
            if !valid_scope
                || !valid_selector
                || !payload
                    .keys()
                    .all(|key| allowed_fields.contains(&key.as_str()))
            {
                return Err(refusal(
                    "database_forbidden",
                    "Account read escaped the configured SQLite scope",
                ));
            }
        }
        Ok(AccountAuthScope {
            account_patch,
            operator_key,
            admin_user_key_mint,
            admin_user_create,
            password_authentication,
            password_session_mint,
            account_command,
            scoped_read,
            account_selector_read,
        })
    }

    pub(super) fn evaluate_owned_credential(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        auth: &AccountAuthScope,
    ) -> Result<Option<&'static str>, WireResponse> {
        let admin_user_key_mint = &auth.admin_user_key_mint;
        let password_session_mint = &auth.password_session_mint;
        let operator_key = &auth.operator_key;
        let owned_credential_operation = match operation {
            "credential.get" | "credential.list" => Some("query"),
            "credential.create" | "credential.revoke" => Some("command"),
            _ => None,
        };
        if owned_credential_operation.is_some()
            && admin_user_key_mint.is_none()
            && password_session_mint.is_none()
            && operator_key.is_none()
            && (payload.get("owner_user_id").and_then(Value::as_u64) != Some(self.owner)
                || payload.get("tenant_id").is_some_and(|tenant| tenant != ""))
        {
            return Err(refusal(
                "database_forbidden",
                "Credential request escaped the configured owner",
            ));
        }
        if operation == "credential.create"
            && admin_user_key_mint.is_none()
            && password_session_mint.is_none()
            && operator_key.is_none()
            && (payload.get("scopes") != Some(&json!(["agents:bridge"]))
                || !payload
                    .get("metadata")
                    .and_then(Value::as_object)
                    .is_some_and(Map::is_empty))
        {
            return Err(refusal(
                "database_forbidden",
                "SQLite credential creation requires a bridge token",
            ));
        }
        Ok(owned_credential_operation)
    }

    pub(super) fn sign_account_proof(
        &self,
        operation: &str,
        receipt: Option<&str>,
        auth: &AccountAuthScope,
        body: &mut Map<String, Value>,
    ) -> TransportResult<()> {
        let account_patch = auth.account_patch.as_ref();
        let operator_key = auth.operator_key.as_ref();
        let admin_user_key_mint = auth.admin_user_key_mint.as_ref();
        let admin_user_create = auth.admin_user_create.as_ref();
        let password_session_mint = auth.password_session_mint.as_ref();
        let account_proof = receipt.and_then(|receipt| {
            if let Some(patch) = account_patch {
                Some((
                    ADMIN_USER_PATCH_PROOF_FIELD,
                    patch.sqlite_proof_message(receipt),
                ))
            } else if let Some(key) = operator_key {
                Some((
                    OPERATOR_KEY_PROOF_FIELD,
                    key.sqlite_proof_message(operation, receipt),
                ))
            } else if let Some(mint) = admin_user_key_mint {
                Some((
                    ADMIN_USER_KEY_MINT_PROOF_FIELD,
                    mint.sqlite_proof_message(receipt),
                ))
            } else if let Some(create) = admin_user_create {
                Some((
                    ADMIN_USER_CREATE_PROOF_FIELD,
                    create.sqlite_proof_message(receipt),
                ))
            } else {
                password_session_mint.map(|mint| {
                    (
                        password_session::PROOF_FIELD,
                        mint.sqlite_proof_message(receipt),
                    )
                })
            }
        });
        if let Some((field, message)) = account_proof {
            use hmac::{Hmac, Mac};

            let message = message.map_err(|error| TransportError::Protocol(error.to_string()))?;
            let mut mac = Hmac::<Sha256>::new_from_slice(self.token.as_bytes())
                .map_err(|error| TransportError::Protocol(error.to_string()))?;
            mac.update(&message);
            body.insert(
                field.into(),
                Value::String(format!("{:x}", mac.finalize().into_bytes())),
            );
        }
        Ok(())
    }
}
