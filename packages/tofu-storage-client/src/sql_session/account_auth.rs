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

#[cfg_attr(test, derive(Default))]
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
        evaluate_owned_credential_for_owner(self.owner, operation, payload, auth)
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

/// Matches `APK_DOWNLOAD_TOKEN_TTL_SECS` in
/// `packages/tofu-front-rs/host/src/routes/mobile.rs`.
const MOBILE_APK_DOWNLOAD_TOKEN_TTL_SECS: f64 = 3600.0;

fn is_bounded_mobile_apk_ttl(created_at: f64, expires_at: f64) -> bool {
    let ttl = expires_at - created_at;
    created_at.is_finite()
        && expires_at.is_finite()
        && ttl.is_finite()
        && ttl > 0.0
        && ttl <= MOBILE_APK_DOWNLOAD_TOKEN_TTL_SECS
}

fn is_open_mode_owned_credential(payload: &Map<String, Value>) -> bool {
    let Some(metadata) = payload.get("metadata").and_then(Value::as_object) else {
        return false;
    };
    let scopes = payload.get("scopes");
    if scopes == Some(&json!(["agents:bridge"])) {
        return metadata.is_empty();
    }
    if scopes == Some(&json!(["mobile:apk"])) {
        let valid_metadata = metadata.len() == 1
            && metadata.get("kind").and_then(Value::as_str) == Some("mobile_apk_download");
        let valid_ttl = match (
            payload.get("created_at").and_then(Value::as_f64),
            payload.get("expires_at").and_then(Value::as_f64),
        ) {
            (Some(created_at), Some(expires_at)) => {
                is_bounded_mobile_apk_ttl(created_at, expires_at)
            }
            _ => false,
        };
        return valid_metadata && valid_ttl;
    }
    false
}

fn evaluate_owned_credential_for_owner(
    owner: u64,
    operation: &str,
    payload: &Map<String, Value>,
    auth: &AccountAuthScope,
) -> Result<Option<&'static str>, WireResponse> {
    if operation == "credential.create_if_owner_empty" {
        // Only the personal first-run request can reach the authority's atomic
        // create-if-empty operation. In particular it cannot bind an account.
        let fields = [
            "owner_user_id",
            "user_id",
            "tenant_id",
            "credential_id",
            "name",
            "prefix",
            "secret_hash",
            "scopes",
            "rate_limit_rpm",
            "rate_limit_tpd",
            "created_at",
            "metadata",
        ];
        let personal_bootstrap = payload.get("owner_user_id").and_then(Value::as_u64)
            == Some(owner)
            && payload
                .get("user_id")
                .is_none_or(|id| id.as_u64() == Some(owner))
            && payload.get("tenant_id").and_then(Value::as_str) == Some("")
            && payload.get("scopes") == Some(&json!(["admin"]))
            && payload.get("metadata") == Some(&json!({"origin": "bootstrap_personal_key"}))
            && payload.keys().all(|key| fields.contains(&key.as_str()));
        return if personal_bootstrap {
            Ok(Some("command"))
        } else {
            Err(refusal(
                "database_forbidden",
                "Personal admin bootstrap escaped the configured owner or credential scope",
            ))
        };
    }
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
        && (payload.get("owner_user_id").and_then(Value::as_u64) != Some(owner)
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
        && !is_open_mode_owned_credential(payload)
    {
        return Err(refusal(
            "database_forbidden",
            "SQLite credential creation requires a bridge or bounded mobile APK token",
        ));
    }
    Ok(owned_credential_operation)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eval(payload: Value) -> Result<Option<&'static str>, WireResponse> {
        let map = payload.as_object().expect("payload object");
        evaluate_owned_credential_for_owner(
            7,
            "credential.create",
            map,
            &AccountAuthScope::default(),
        )
    }

    fn assert_forbidden(payload: Value, label: &str) {
        let err = eval(payload).expect_err(label);
        assert_eq!(
            err.error_code.as_deref(),
            Some("database_forbidden"),
            "{label}"
        );
    }

    fn mobile_apk_payload() -> Value {
        json!({
            "owner_user_id": 7,
            "tenant_id": "",
            "scopes": ["mobile:apk"],
            "metadata": { "kind": "mobile_apk_download" },
            "created_at": 1_700_000_000.0,
            "expires_at": 1_700_003_600.0,
        })
    }

    #[test]
    fn open_mode_credential_create_admits_bridge_and_bounded_mobile_apk_only() {
        // Existing bridge policy remains intact.
        assert_eq!(
            eval(json!({
                "owner_user_id": 7,
                "tenant_id": "",
                "scopes": ["agents:bridge"],
                "metadata": {},
            }))
            .expect("bridge token admitted"),
            Some("command")
        );
        assert_forbidden(
            json!({
                "owner_user_id": 7,
                "tenant_id": "",
                "scopes": ["agents:bridge"],
                "metadata": { "kind": "mobile_apk_download" },
            }),
            "bridge token rejects non-empty metadata",
        );

        // Bounded mobile:apk tokens are admitted (exact 3600s, shorter, integer, absent tenant_id).
        assert_eq!(
            eval(mobile_apk_payload()).expect("exact 3600s mobile:apk admitted"),
            Some("command")
        );
        let mut short = mobile_apk_payload();
        short["expires_at"] = json!(1_700_000_060.5);
        assert_eq!(
            eval(short).expect("short TTL mobile:apk admitted"),
            Some("command")
        );

        let mut int_times = mobile_apk_payload();
        int_times["created_at"] = json!(1_700_000_000_u64);
        int_times["expires_at"] = json!(1_700_003_600_u64);
        assert_eq!(
            eval(int_times).expect("integer timestamps admitted"),
            Some("command")
        );

        let mut omitted_tenant = mobile_apk_payload();
        omitted_tenant.as_object_mut().unwrap().remove("tenant_id");
        assert_eq!(
            eval(omitted_tenant).expect("omitted tenant_id admitted"),
            Some("command")
        );

        // Owner and tenant boundary checks remain enforced.
        let mut wrong_owner = mobile_apk_payload();
        wrong_owner["owner_user_id"] = json!(8);
        assert_forbidden(wrong_owner, "wrong owner rejected");

        for bad_tenant in [json!("acme"), json!(null), json!(1)] {
            let mut p = mobile_apk_payload();
            p["tenant_id"] = bad_tenant.clone();
            assert_forbidden(p, &format!("non-empty tenant_id {bad_tenant} rejected"));
        }

        // Missing / non-expiring / non-numeric timestamps rejected.
        for field in ["created_at", "expires_at"] {
            let mut missing = mobile_apk_payload();
            missing.as_object_mut().unwrap().remove(field);
            assert_forbidden(missing, &format!("missing {field} rejected"));

            for bad_val in [json!(null), json!("1700000000"), json!(true), json!({})] {
                let mut p = mobile_apk_payload();
                p[field] = bad_val.clone();
                assert_forbidden(p, &format!("invalid {field}={bad_val} rejected"));
            }
        }

        // Zero, negative, oversized, and overflow TTLs rejected.
        for (created, expires, label) in [
            (1000.0, 1000.0, "expires_at == created_at"),
            (1000.0, 999.0, "expires_at < created_at"),
            (1000.0, 4600.001, "ttl > 3600.0"),
            (1_700_000_000.0, 1_700_003_601.0, "ttl 3601s"),
            (-1.0e308, 1.0e308, "overflow ttl"),
        ] {
            let mut p = mobile_apk_payload();
            p["created_at"] = json!(created);
            p["expires_at"] = json!(expires);
            assert_forbidden(p, label);
        }

        // Wrong, missing, or extra metadata keys rejected.
        for bad_meta in [
            json!({}),
            json!({ "kind": "other" }),
            json!({ "kind": 1 }),
            json!({ "kind": "mobile_apk_download", "extra": true }),
            json!(null),
            json!("mobile_apk_download"),
        ] {
            let mut p = mobile_apk_payload();
            p["metadata"] = bad_meta.clone();
            assert_forbidden(p, &format!("bad metadata {bad_meta} rejected"));
        }
        let mut missing_meta = mobile_apk_payload();
        missing_meta.as_object_mut().unwrap().remove("metadata");
        assert_forbidden(missing_meta, "missing metadata rejected");

        // Any other scope or scope combination rejected.
        for bad_scopes in [
            json!([]),
            json!(["conversations"]),
            json!(["admin"]),
            json!(["*"]),
            json!(["mobile:apk", "conversations"]),
            json!(["agents:bridge", "mobile:apk"]),
            json!("mobile:apk"),
        ] {
            let mut p = mobile_apk_payload();
            p["scopes"] = bad_scopes.clone();
            assert_forbidden(p, &format!("bad scopes {bad_scopes} rejected"));
        }
    }

    #[test]
    fn bounded_mobile_apk_ttl_rejects_non_finite_and_out_of_range_values() {
        assert!(is_bounded_mobile_apk_ttl(1000.0, 1000.0 + 1.0));
        assert!(is_bounded_mobile_apk_ttl(1000.0, 4600.0));
        for (created, expires) in [
            (f64::NAN, 1000.0),
            (1000.0, f64::NAN),
            (f64::INFINITY, f64::INFINITY),
            (f64::NEG_INFINITY, 0.0),
            (0.0, f64::INFINITY),
            (1000.0, f64::NEG_INFINITY),
            (-1.0e308, 1.0e308),
            (1000.0, 1000.0),
            (1000.0, 999.999),
            (1000.0, 4600.001),
        ] {
            assert!(
                !is_bounded_mobile_apk_ttl(created, expires),
                "expected ({created}, {expires}) to be rejected"
            );
        }
    }
}
