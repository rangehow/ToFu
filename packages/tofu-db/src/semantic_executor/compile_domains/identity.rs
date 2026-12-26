use super::super::{
    command_effects, optional_nonnegative_integer, owner_user_id, payload_object, python_truthy,
    required_text, SemanticExecutionError,
};
use crate::generated_tofudb_ir::MAX_TENANT_USER_LIST_ROWS;
use crate::generated_tofudb_ir::MAX_TENANT_USER_LIST_SCAN_ROWS;
use crate::semantic::AdmittedRequest;
use crate::transaction_ir::TransactionIr;
use crate::transaction_ir::TransactionIrResult;
use crate::transaction_ir::TransactionIrStep;
use serde_json::json;
use serde_json::Map;
use serde_json::Value;

pub(in super::super) fn compile_tenant_user(
    admitted: AdmittedRequest<'_>,
    authority_now_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let optional_text = |field: &str, maximum: usize| -> Result<String, SemanticExecutionError> {
        match payload.get(field) {
            None => Ok(String::new()),
            Some(Value::String(value)) if value.chars().count() <= maximum => Ok(value.clone()),
            _ => Err(SemanticExecutionError::InvalidPayload),
        }
    };
    let normalized_email = || -> Result<String, SemanticExecutionError> {
        Ok(required_text(&payload, "email", 320)?.trim().to_lowercase())
    };
    let role = || -> Result<String, SemanticExecutionError> {
        let value = required_text(&payload, "role", 32)?;
        matches!(value, "user" | "admin")
            .then(|| value.to_owned())
            .ok_or(SemanticExecutionError::InvalidPayload)
    };
    let status = |optional: bool| -> Result<Option<String>, SemanticExecutionError> {
        match payload.get("status") {
            None if optional => Ok(None),
            Some(Value::String(value)) if optional && value.is_empty() => Ok(None),
            Some(Value::String(value))
                if matches!(value.as_str(), "active" | "suspended" | "deleted") =>
            {
                Ok(Some(value.clone()))
            }
            _ => Err(SemanticExecutionError::InvalidPayload),
        }
    };
    let (steps, result) = match admitted.operation.name {
        "tenant.user.create" => {
            let metadata = payload
                .get("metadata")
                .cloned()
                .unwrap_or_else(|| json!({}));
            if !metadata.is_object() {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            (
                vec![TransactionIrStep::TenantUserCreate {
                    request: crate::tenant_user::CreateRequest {
                        user_id: required_text(&payload, "user_id", 256)?.to_owned(),
                        email: normalized_email()?,
                        password_hash: optional_text("password_hash", 512)?,
                        display_name: optional_text("display_name", 256)?,
                        role: role()?,
                        created_at: payload
                            .get("created_at")
                            .and_then(Value::as_u64)
                            .ok_or(SemanticExecutionError::InvalidPayload)?,
                        metadata,
                        physical_updated_at_ms: authority_now_ms.max(1),
                    },
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
            )
        }
        "tenant.user.get" => {
            let has_user_id = python_truthy(payload.get("user_id"));
            let has_email = python_truthy(payload.get("email"));
            if has_user_id == has_email {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let selector = if has_user_id {
                crate::tenant_user::Selector::UserId(
                    required_text(&payload, "user_id", 256)?.to_owned(),
                )
            } else {
                crate::tenant_user::Selector::Email(normalized_email()?)
            };
            (
                vec![TransactionIrStep::TenantUserGet { selector, slot: 0 }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
            )
        }
        "tenant.user.list" => {
            let limit = usize::try_from(optional_nonnegative_integer(&payload, "limit", 100)?)
                .ok()
                .filter(|value| (1..=MAX_TENANT_USER_LIST_ROWS).contains(value))
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            let offset = usize::try_from(optional_nonnegative_integer(&payload, "offset", 0)?)
                .ok()
                .filter(|value| *value <= 10_000_000)
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            if offset
                .checked_add(limit)
                .is_none_or(|rows| rows > MAX_TENANT_USER_LIST_SCAN_ROWS)
            {
                return Err(crate::resource_exhaustion::semantic_bound(
                    "tenant user list scan exceeds its row bound",
                ));
            }
            (
                vec![TransactionIrStep::TenantUserList {
                    request: crate::tenant_user::ListRequest {
                        status: status(true)?,
                        limit,
                        offset,
                    },
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: Vec::new(),
                },
            )
        }
        tofu_contracts::account_patch::ADMIN_USER_PATCH => {
            let request: tofu_contracts::account_patch::AccountPatch =
                serde_json::from_value(Value::Object(payload.clone()))
                    .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            if !request.valid() {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            (
                vec![TransactionIrStep::TenantUserPatch {
                    request,
                    authority_now_ms,
                    slot: 0,
                }],
                TransactionIrResult::SlotOrLiteral {
                    slot: 0,
                    missing: b"null".to_vec(),
                },
            )
        }
        "tenant.user.set_status" => (
            vec![TransactionIrStep::TenantUserSetStatus {
                user_id: required_text(&payload, "user_id", 256)?.to_owned(),
                status: status(false)?.ok_or(SemanticExecutionError::InvalidPayload)?,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
        ),
        "tenant.user.set_role" => (
            vec![TransactionIrStep::TenantUserSetRole {
                user_id: required_text(&payload, "user_id", 256)?.to_owned(),
                role: role()?,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
        ),
        "tenant.user.authentication" => (
            vec![TransactionIrStep::TenantUserAuthentication {
                email: normalized_email()?,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: b"null".to_vec(),
            },
        ),
        "tenant.user.record_login" => (
            vec![TransactionIrStep::TenantUserRecordLogin {
                user_id: required_text(&payload, "user_id", 256)?.to_owned(),
                last_login_at: payload
                    .get("last_login_at")
                    .and_then(Value::as_u64)
                    .ok_or(SemanticExecutionError::InvalidPayload)?,
                slot: 0,
            }],
            TransactionIrResult::SlotOrLiteral {
                slot: 0,
                missing: Vec::new(),
            },
        ),
        _ => return Err(SemanticExecutionError::UnsupportedOperation),
    };
    Ok(TransactionIr {
        tenant_id,
        owner_user_id: admitted.request.owner_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps,
        result,
        command_effects: admitted
            .operation
            .kind
            .mutates_state()
            .then(|| command_effects(admitted, &payload, authority_now_ms))
            .transpose()?,
    })
}

pub(in super::super) fn compile_credential(
    admitted: AdmittedRequest<'_>,
    authority_now_ms: u64,
) -> Result<TransactionIr, SemanticExecutionError> {
    let payload = payload_object(&admitted.request.payload)?;
    let tenant_id = admitted
        .request
        .tenant_id
        .ok_or(SemanticExecutionError::AuthorityScopeMismatch)?;
    let optional_trimmed = |field: &str, maximum: usize| match payload.get(field) {
        None => Ok(String::new()),
        Some(Value::String(value)) if value.chars().count() <= maximum => {
            Ok(value.trim().to_owned())
        }
        _ => Err(SemanticExecutionError::InvalidPayload),
    };
    let number = |object: &Map<String, Value>, field: &str| {
        object
            .get(field)
            .and_then(Value::as_f64)
            .filter(|value| {
                value.is_finite()
                    && (0.0..=crate::generated_tofudb_ir::MAX_CREDENTIAL_TIMESTAMP_SECONDS)
                        .contains(value)
            })
            .ok_or(SemanticExecutionError::InvalidPayload)
    };
    let integer = |object: &Map<String, Value>, field: &str| {
        object
            .get(field)
            .and_then(Value::as_u64)
            .ok_or(SemanticExecutionError::InvalidPayload)
    };
    let scopes = |value: Option<&Value>, require_nonempty: bool| {
        let values = value
            .and_then(Value::as_array)
            .filter(|values| values.len() <= crate::generated_tofudb_ir::MAX_CREDENTIAL_SCOPES)
            .ok_or(SemanticExecutionError::InvalidPayload)?;
        let mut normalized = values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .filter(|scope| !scope.is_empty() && scope.chars().count() <= 128)
                    .map(str::to_owned)
                    .ok_or(SemanticExecutionError::InvalidPayload)
            })
            .collect::<Result<Vec<_>, _>>()?;
        normalized.sort();
        normalized.dedup();
        if require_nonempty && normalized.is_empty() {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        Ok(normalized)
    };
    let boundary = || {
        if owner_user_id(&payload)? != admitted.request.owner_id {
            return Err(SemanticExecutionError::AuthorityScopeMismatch);
        }
        Ok(crate::credential::Boundary {
            owner_user_id: admitted.request.owner_id,
            tenant_label: optional_trimmed("tenant_id", 256)?,
        })
    };
    let create_request = || {
        let metadata = payload
            .get("metadata")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if !metadata.is_object() {
            return Err(SemanticExecutionError::InvalidPayload);
        }
        let expires_at = match payload.get("expires_at") {
            None | Some(Value::Null) => None,
            Some(_) => Some(number(&payload, "expires_at")?),
        };
        Ok(crate::credential::CreateRequest {
            credential_id: required_text(&payload, "credential_id", 128)?.to_owned(),
            boundary: boundary()?,
            account_user_id: optional_trimmed("account_user_id", 256)?,
            name: required_text(&payload, "name", 80)?.trim().to_owned(),
            prefix: required_text(&payload, "prefix", 32)?.to_owned(),
            secret_hash: required_text(&payload, "secret_hash", 64)?.to_owned(),
            scopes: scopes(payload.get("scopes"), true)?,
            rate_limit_rpm: integer(&payload, "rate_limit_rpm")?,
            rate_limit_tpd: integer(&payload, "rate_limit_tpd")?,
            created_at: number(&payload, "created_at")?,
            expires_at,
            metadata,
            physical_updated_at_ms: authority_now_ms.max(1),
        })
    };
    let credential_id = || required_text(&payload, "credential_id", 128).map(str::to_owned);
    let secret_hash = || required_text(&payload, "secret_hash", 64).map(str::to_owned);
    let result = || TransactionIrResult::SlotOrLiteral {
        slot: 0,
        missing: b"null".to_vec(),
    };
    let (steps, result) = match admitted.operation.name {
        "credential.create"
            if payload.contains_key("actor") && payload.contains_key("credential") =>
        {
            let request: tofu_contracts::account_patch::AdminUserKeyMint =
                serde_json::from_value(Value::Object(payload.clone()))
                    .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            let actor_matches_requester = match &request.actor {
                tofu_contracts::account_patch::AccountPatchActor::Credential {
                    owner_user_id,
                    credential_id,
                    tenant_id,
                } => {
                    *owner_user_id == admitted.request.owner_id
                        && request.requester_owner_user_id == admitted.request.owner_id
                        && tenant_id.is_empty()
                        && !credential_id.is_empty()
                        && credential_id.chars().count() <= 128
                }
                tofu_contracts::account_patch::AccountPatchActor::PersonalOpen => {
                    admitted.request.owner_id == 1 && request.requester_owner_user_id == 1
                }
            };
            if !actor_matches_requester {
                return Err(SemanticExecutionError::AuthorityScopeMismatch);
            }
            if request.target_owner_user_id == 0
                || request.credential.account_user_id.is_empty()
                || request.credential.rate_limit_rpm < 0
                || request.credential.rate_limit_tpd < 0
                || request.credential.scopes.is_empty()
            {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            (
                vec![TransactionIrStep::AdminUserKeyMint {
                    request,
                    authority_now_ms,
                    slot: 0,
                }],
                result(),
            )
        }
        "credential.create" => (
            vec![TransactionIrStep::CredentialCreate {
                request: create_request()?,
                slot: 0,
            }],
            result(),
        ),
        "credential.create_if_owner_empty" => (
            vec![TransactionIrStep::CredentialCreateIfOwnerEmpty {
                request: create_request()?,
                slot: 0,
            }],
            result(),
        ),
        "credential.get" => (
            vec![TransactionIrStep::CredentialGet {
                boundary: boundary()?,
                credential_id: credential_id()?,
                slot: 0,
            }],
            result(),
        ),
        "credential.list" => (
            vec![TransactionIrStep::CredentialList {
                boundary: boundary()?,
                slot: 0,
            }],
            result(),
        ),
        "credential.exists" => (
            vec![TransactionIrStep::CredentialExists {
                boundary: boundary()?,
                slot: 0,
            }],
            result(),
        ),
        "credential.authenticate" => (
            vec![TransactionIrStep::CredentialAuthenticate {
                secret_hash: secret_hash()?,
                now: number(&payload, "now")?,
                slot: 0,
            }],
            result(),
        ),
        "credential.validate" => (
            vec![TransactionIrStep::CredentialValidate {
                secret_hash: secret_hash()?,
                now: number(&payload, "now")?,
                slot: 0,
            }],
            result(),
        ),
        "credential.identify" => (
            vec![TransactionIrStep::CredentialIdentify {
                secret_hash: secret_hash()?,
                slot: 0,
            }],
            result(),
        ),
        "credential.touch"
            if payload.contains_key(tofu_contracts::desktop_device_waits::OBSERVE) =>
        {
            use tofu_contracts::desktop_device_waits::{Observation, OBSERVE};
            if payload
                .keys()
                .any(|key| !matches!(key.as_str(), "owner_user_id" | "user_id" | OBSERVE))
                || payload.get("owner_user_id").and_then(Value::as_u64)
                    != Some(admitted.request.owner_id)
                || payload
                    .get("user_id")
                    .is_some_and(|id| id.as_u64() != Some(admitted.request.owner_id))
            {
                return Err(SemanticExecutionError::AuthorityScopeMismatch);
            }
            let observation: Observation = serde_json::from_value(payload[OBSERVE].clone())
                .map_err(|_| SemanticExecutionError::InvalidPayload)?;
            if !observation.valid(authority_now_ms) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            (
                vec![TransactionIrStep::DesktopConnectionObservation {
                    observation: Box::new(observation),
                    now_unix_ms: authority_now_ms,
                    slot: 0,
                }],
                result(),
            )
        }
        "credential.touch" => (
            vec![TransactionIrStep::CredentialTouch {
                boundary: boundary()?,
                credential_id: credential_id()?,
                used_at: number(&payload, "used_at")?,
                touch_if_before: number(&payload, "touch_if_before")?,
                slot: 0,
            }],
            result(),
        ),
        "credential.update" => {
            let updates = payload
                .get("updates")
                .and_then(Value::as_object)
                .filter(|updates| !updates.is_empty())
                .ok_or(SemanticExecutionError::InvalidPayload)?;
            const ALLOWED: [&str; 7] = [
                "name",
                "scopes",
                "rate_limit_rpm",
                "rate_limit_tpd",
                "expires_at",
                "disabled",
                "metadata",
            ];
            if updates.keys().any(|key| !ALLOWED.contains(&key.as_str())) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let name = updates
                .get("name")
                .map(|_| required_text(updates, "name", 80).map(|value| value.trim().to_owned()))
                .transpose()?;
            let scopes = updates
                .get("scopes")
                .map(|value| scopes(Some(value), false))
                .transpose()?;
            let metadata = updates.get("metadata").cloned();
            if metadata.as_ref().is_some_and(|value| !value.is_object()) {
                return Err(SemanticExecutionError::InvalidPayload);
            }
            let disabled = updates
                .get("disabled")
                .map(|value| {
                    value
                        .as_bool()
                        .ok_or(SemanticExecutionError::InvalidPayload)
                })
                .transpose()?;
            let expires_at = updates
                .get("expires_at")
                .map(|value| {
                    if value.is_null() {
                        Ok(None)
                    } else {
                        number(updates, "expires_at").map(Some)
                    }
                })
                .transpose()?;
            let request = crate::credential::UpdateRequest {
                name,
                scopes,
                rate_limit_rpm: updates
                    .get("rate_limit_rpm")
                    .map(|_| integer(updates, "rate_limit_rpm"))
                    .transpose()?,
                rate_limit_tpd: updates
                    .get("rate_limit_tpd")
                    .map(|_| integer(updates, "rate_limit_tpd"))
                    .transpose()?,
                expires_at,
                disabled,
                metadata,
                physical_updated_at_ms: authority_now_ms.max(1),
            };
            (
                vec![TransactionIrStep::CredentialUpdate {
                    boundary: boundary()?,
                    credential_id: credential_id()?,
                    request,
                    slot: 0,
                }],
                result(),
            )
        }
        "credential.revoke" => (
            vec![TransactionIrStep::CredentialRevoke {
                boundary: boundary()?,
                credential_id: credential_id()?,
                revoked_at: number(&payload, "revoked_at")?,
                slot: 0,
            }],
            result(),
        ),
        _ => return Err(SemanticExecutionError::UnsupportedOperation),
    };
    Ok(TransactionIr {
        tenant_id,
        owner_user_id: admitted.request.owner_id,
        operation: admitted.operation.name.to_owned(),
        operation_kind: admitted.operation.kind,
        steps,
        result,
        command_effects: admitted
            .operation
            .kind
            .mutates_state()
            .then(|| command_effects(admitted, &payload, authority_now_ms))
            .transpose()?,
    })
}
