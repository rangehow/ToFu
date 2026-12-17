//! Resolved front-door authentication state and scope vocabulary.
//!
//! Ported from `packages/tofu-front-rs/host/src/auth.rs` and `lib/identity.require_user_id`.
//! This module owns identity/scope state only; credential lookup and authority
//! validation still belong to the storage-backed owner until Phase 1 moves
//! them. The account subject and repository owner are deliberately separate
//! and are never coerced into one another.

use serde_json::Value;
use std::collections::BTreeSet;

pub const PERSONAL_USER_ID: i64 = 1;
pub const ADMIN_SCOPE: &str = "admin";
/// Narrow download-only scope granted to temporary QR tokens embedded in
/// `GET /api/v4/mobile/android/link`. Admits only `GET /api/v4/mobile/android/apk`.
pub const MOBILE_APK_SCOPE: &str = "mobile:apk";
/// Audit identity for the packaged app's in-process desktop node. It has no
/// credential row; only the desktop poll boundary accepts its process token.
pub const PROCESS_AGENT_KEY_ID: &str = "process:desktop-agent";

/// Closed scope vocabulary. A route asking for an unknown scope is a
/// programming error at registration time.
pub const ALL_SCOPES: &[&str] = &[
    "chat",
    "tasks",
    "conversations",
    "files",
    "providers",
    "agents:paper",
    "agents:translate",
    "agents:swarm",
    "agents:scheduler",
    "agents:memory",
    "agents:browser",
    "agents:bridge",
    "agents:search",
    "agents:trading",
    "agents:image",
    "agents:mcp",
    "agents:run",
    "mcp:serve",
    "mcp:memory",
    "mcp:knowledge",
    "mcp:research",
    "mcp:office",
    "mcp:search",
    "mcp:conv",
    "webhooks",
    "capabilities",
    "automations:read",
    "automations:manage",
    "automations:execute",
    "skills:read",
    "skills:install",
    "conversation.execute",
    "usage",
    MOBILE_APK_SCOPE,
    ADMIN_SCOPE,
];

/// Return a positive owner id or fail closed.
///
/// Accepts a positive integer or its base-10 text representation. Rejects
/// booleans, floats, zero, negative values, and non-numeric values.
pub fn require_user_id(value: &Value, context: &str) -> Result<i64, String> {
    let user_id = match value {
        Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                value
            } else if let Some(value) = number.as_u64() {
                if value > i64::MAX as u64 {
                    return Err(format!("{context} requires a numeric user_id"));
                }
                value as i64
            } else {
                return Err(format!("{context} requires a numeric user_id"));
            }
        }
        Value::String(text) => {
            parse_owner_text(text).ok_or_else(|| format!("{context} requires a numeric user_id"))?
        }
        _ => return Err(format!("{context} requires a numeric user_id")),
    };
    if user_id <= 0 {
        return Err(format!("{context} requires a positive user_id"));
    }
    Ok(user_id)
}

/// Drop unknown, non-string and empty scopes. `admin` is always accepted.
pub fn normalise_scopes(values: &[Value]) -> BTreeSet<String> {
    let mut cleaned = BTreeSet::new();
    for value in values {
        let Some(text) = value.as_str() else {
            continue;
        };
        let scope = text.trim();
        if scope.is_empty() {
            continue;
        }
        if scope == ADMIN_SCOPE || ALL_SCOPES.contains(&scope) {
            cleaned.insert(scope.to_string());
        }
    }
    cleaned
}

/// Resolved auth state for one request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuthContext {
    pub key_id: String,
    pub name: String,
    pub scopes: BTreeSet<String>,
    pub rate_limit_rpm: u64,
    pub rate_limit_tpd: u64,
    pub via_open_mode: bool,
    pub owner_user_id: Option<i64>,
    pub account_user_id: String,
    pub tenant_id: Option<String>,
}

impl AuthContext {
    /// Validate and normalize the fields that cross the request boundary.
    pub fn validate(mut self) -> Result<Self, String> {
        if let Some(owner) = self.owner_user_id {
            let owner = require_value_user_id(owner, "authentication owner")?;
            self.owner_user_id = Some(owner);
        }
        self.account_user_id = self.account_user_id.trim().to_string();
        if self.account_user_id.chars().count() > 256 {
            return Err("account_user_id must be at most 256 characters".to_string());
        }
        if !self.account_user_id.is_empty() && self.owner_user_id.is_none() {
            return Err("account identity requires owner_user_id".to_string());
        }
        let tenant = self.tenant_id.unwrap_or_default().trim().to_string();
        if tenant.chars().count() > 256 {
            return Err("tenant_id must be at most 256 characters".to_string());
        }
        self.tenant_id = if tenant.is_empty() {
            None
        } else {
            Some(tenant)
        };
        Ok(self)
    }

    /// `admin` implicitly grants every scope; open mode grants everything.
    pub fn has_scope(&self, scope: &str) -> bool {
        self.via_open_mode || self.scopes.contains(ADMIN_SCOPE) || self.scopes.contains(scope)
    }

    pub fn is_authenticated(&self) -> bool {
        !self.key_id.is_empty() || self.via_open_mode
    }

    /// The packaged app's own node, admitted only by the process capability.
    pub fn is_process_agent(&self) -> bool {
        self.key_id == PROCESS_AGENT_KEY_ID
    }
}

fn decimal_digit(character: char) -> Option<u32> {
    // Python `int(text, 10)` accepts every Unicode Nd digit. This port covers
    // the decimal blocks a repository owner is realistically encoded in and
    // records the remaining Nd blocks as an intentional narrowing in AGENTS.md.
    let code = character as u32;
    let zero = match code {
        0x30..=0x39 => 0x30,
        0x0660..=0x0669 => 0x0660,
        0x06f0..=0x06f9 => 0x06f0,
        0x0966..=0x096f => 0x0966,
        0xff10..=0xff19 => 0xff10,
        _ => return None,
    };
    Some(code - zero)
}

fn parse_owner_text(text: &str) -> Option<i64> {
    // Python `int(text, 10)` accepts Unicode decimal digits and underscores
    // between digits. Repository owner ids are bounded to i64 in this port;
    // a larger integer is intentionally rejected (recorded in AGENTS.md).
    let mut chars = text.trim().chars().peekable();
    let mut normalized = String::new();
    if let Some(sign @ ('+' | '-')) = chars.peek().copied() {
        normalized.push(sign);
        chars.next();
    }
    let digits: Vec<char> = chars.collect();
    let mut saw_digit = false;
    for (index, character) in digits.iter().enumerate() {
        if *character == '_' {
            if index == 0
                || index + 1 == digits.len()
                || decimal_digit(digits[index - 1]).is_none()
                || decimal_digit(digits[index + 1]).is_none()
            {
                return None;
            }
            continue;
        }
        let digit = decimal_digit(*character)?;
        normalized.push(char::from_digit(digit, 10)?);
        saw_digit = true;
    }
    if !saw_digit {
        return None;
    }
    normalized.parse().ok()
}

fn require_value_user_id(value: i64, context: &str) -> Result<i64, String> {
    if value <= 0 {
        return Err(format!("{context} requires a positive user_id"));
    }
    Ok(value)
}

/// Synthetic full-privilege context for personal single-tenant `mode=open`
/// requests. Rejects non-positive owner ids and refuses any multi-tenant
/// `tenant_id` (enterprise multi-tenant deployments must use authenticated
/// principals via [`tenant_principal_context`], never open mode).
pub fn open_mode_admin_context(
    owner_user_id: i64,
    tenant_id: Option<String>,
) -> Result<AuthContext, String> {
    let owner = require_value_user_id(owner_user_id, "open-mode admin owner")?;
    if tenant_id.as_deref().is_some_and(|t| !t.trim().is_empty()) {
        return Err(
            "open-mode admin context is forbidden for multi-tenant deployments; authenticate an explicit tenant principal"
                .to_string(),
        );
    }
    AuthContext {
        key_id: "local".to_string(),
        name: "local".to_string(),
        scopes: BTreeSet::from([ADMIN_SCOPE.to_string()]),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: true,
        owner_user_id: Some(owner),
        account_user_id: String::new(),
        tenant_id: None,
    }
    .validate()
}

/// Construct a validated, default-deny authenticated principal bound to an
/// explicit `(tenant_id, owner_user_id)` boundary for multi-tenant deployments.
pub fn tenant_principal_context(
    key_id: impl Into<String>,
    name: impl Into<String>,
    scopes: BTreeSet<String>,
    owner_user_id: i64,
    account_user_id: impl Into<String>,
    tenant_id: impl Into<String>,
) -> Result<AuthContext, String> {
    let key_id = key_id.into().trim().to_string();
    if key_id.is_empty() {
        return Err("tenant principal requires a non-empty key_id".to_string());
    }
    let tenant = tenant_id.into().trim().to_string();
    if tenant.is_empty() {
        return Err("tenant principal requires a non-empty tenant_id".to_string());
    }
    AuthContext {
        key_id,
        name: name.into(),
        scopes,
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(owner_user_id),
        account_user_id: account_user_id.into(),
        tenant_id: Some(tenant),
    }
    .validate()
}

/// Synthetic full-privilege context for personal loopback `mode=open`
/// requests, explicitly bound to `PERSONAL_USER_ID` with no tenant scope.
pub fn local_admin_context() -> AuthContext {
    AuthContext {
        key_id: "local".to_string(),
        name: "local".to_string(),
        scopes: BTreeSet::from([ADMIN_SCOPE.to_string()]),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: true,
        owner_user_id: Some(PERSONAL_USER_ID),
        account_user_id: String::new(),
        tenant_id: None,
    }
}

/// The packaged app's in-process node identity. Scope is limited to the
/// desktop bridge; it is never an admin or open-mode principal.
pub fn process_agent_context() -> AuthContext {
    AuthContext {
        key_id: PROCESS_AGENT_KEY_ID.to_string(),
        name: "in-process desktop agent".to_string(),
        scopes: BTreeSet::from(["agents:bridge".to_string()]),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(PERSONAL_USER_ID),
        account_user_id: String::new(),
        tenant_id: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn owner_ids_accept_integer_and_decimal_text_only() {
        assert_eq!(require_user_id(&json!(1), "test").unwrap(), 1);
        assert_eq!(require_user_id(&json!("2"), "test").unwrap(), 2);
        assert_eq!(require_user_id(&json!(" 3 "), "test").unwrap(), 3);
        assert_eq!(require_user_id(&json!("+4"), "test").unwrap(), 4);
        assert_eq!(require_user_id(&json!("1_0"), "test").unwrap(), 10);
        assert_eq!(require_user_id(&json!("١٢٣"), "test").unwrap(), 123);
        assert_eq!(require_user_id(&json!("１２３"), "test").unwrap(), 123);
        for rejected in [
            json!(0),
            json!(-1),
            json!(1.0),
            json!(true),
            json!(""),
            json!("1.0"),
            json!("1__0"),
            json!("9223372036854775808"),
            json!("abc"),
            json!(null),
        ] {
            assert!(
                require_user_id(&rejected, "test").is_err(),
                "accepted {rejected}"
            );
        }
    }

    #[test]
    fn scopes_drop_unknown_and_non_string_values() {
        let scopes = normalise_scopes(&[
            json!(" chat "),
            json!("agents:bridge"),
            json!("mobile:apk"),
            json!("unknown"),
            json!(""),
            json!(1),
            json!("admin"),
        ]);
        assert_eq!(
            scopes,
            BTreeSet::from([
                "chat".to_string(),
                "agents:bridge".to_string(),
                "mobile:apk".to_string(),
                "admin".to_string(),
            ])
        );
    }

    #[test]
    fn admin_and_open_mode_grant_every_scope() {
        let admin = AuthContext {
            key_id: "key".to_string(),
            name: "key".to_string(),
            scopes: BTreeSet::from([ADMIN_SCOPE.to_string()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: String::new(),
            tenant_id: None,
        };
        assert!(admin.has_scope("agents:trading"));
        assert!(admin.is_authenticated());
        let limited = AuthContext {
            scopes: BTreeSet::from(["chat".to_string()]),
            ..admin.clone()
        };
        assert!(limited.has_scope("chat"));
        assert!(!limited.has_scope("agents:trading"));
        let open = local_admin_context();
        assert!(open.has_scope("anything"));
        assert_eq!(open.key_id, "local");
        assert_eq!(open.owner_user_id, Some(PERSONAL_USER_ID));
    }

    #[test]
    fn account_and_tenant_validation_follows_the_identity_contract() {
        let base = AuthContext {
            key_id: "key".to_string(),
            name: "key".to_string(),
            scopes: BTreeSet::new(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(7),
            account_user_id: " user ".to_string(),
            tenant_id: Some(" tenant ".to_string()),
        };
        let valid = base.clone().validate().unwrap();
        assert_eq!(valid.account_user_id, "user");
        assert_eq!(valid.tenant_id.as_deref(), Some("tenant"));
        assert!(AuthContext {
            account_user_id: "user".to_string(),
            owner_user_id: None,
            ..base.clone()
        }
        .validate()
        .is_err());
        assert!(AuthContext {
            account_user_id: "x".repeat(257),
            ..base.clone()
        }
        .validate()
        .is_err());
        let blank_tenant = AuthContext {
            tenant_id: Some("   ".to_string()),
            ..base
        }
        .validate()
        .unwrap();
        assert_eq!(blank_tenant.tenant_id, None);
    }
}
