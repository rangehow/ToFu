//! Owner-scoped live OAuth quota cache and upstream reader for Codex & Claude.
//!
//! Fetches real-time window usage exclusively through `PlanQuotaNetwork`
//! (`ResourceNetwork::subscription_client`) and stores exact-account snapshots
//! keyed by `(owner_user_id, provider)` with single-flight coalescing.

use crate::auth::AuthContext;
use crate::routes::fernet::open_bound_secret;
use crate::routes::oauth_local_tokens::{read_local_token, token_subject};
use crate::routes::plan_quota_network::{
    PlanQuotaEndpoint, PlanQuotaFailure, PlanQuotaKey, PlanQuotaNetwork,
};
use crate::routes::{now_seconds, tenant_id_str, NativeRoutes};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tofu_oauth::accounts::ACCOUNT_FIELD;
use tofu_oauth::plan_usage::{
    op_parse_claude_usage, op_parse_codex_usage, parse_claude_status_quota,
    parse_codex_reset_offer, parse_codex_status_quota,
};
use tofu_oauth::token_store::{read_legacy_codex_login, LocalCodexFiles};

#[derive(Clone)]
pub(crate) struct CachedOAuthQuota {
    pub(crate) account_key: String,
    pub(crate) captured_at: f64,
    pub(crate) status_quota: Value,
    pub(crate) reset_offer: Option<Value>,
    pub(crate) plan_quota: Value,
    pub(crate) plan_type: Option<String>,
}

#[derive(Default)]
struct CacheState {
    /// Keyed by `(owner_user_id, provider, account_key)` so multiple linked
    /// accounts never overwrite each other's live quota snapshots.
    entries: HashMap<(i64, String, String), CachedOAuthQuota>,
    /// Tracks the latest account key cached for `(owner_user_id, provider)` so
    /// single-account / summary lookups with empty `account_key` return immediately.
    latest_account: HashMap<(i64, String), String>,
    in_flight: HashSet<(i64, String, String)>,
}

/// Instance-scoped owner-keyed live OAuth quota cache (no process globals).
#[derive(Clone, Default)]
pub(crate) struct OAuthLiveQuotaCache {
    inner: Arc<Mutex<CacheState>>,
}

impl OAuthLiveQuotaCache {
    pub(crate) fn get(
        &self,
        owner: i64,
        provider: &str,
        account_key: &str,
    ) -> Option<CachedOAuthQuota> {
        let guard = self.inner.lock().ok()?;
        let effective_key = if !account_key.is_empty() {
            account_key.to_owned()
        } else {
            guard
                .latest_account
                .get(&(owner, provider.to_owned()))
                .cloned()
                .unwrap_or_default()
        };
        if let Some(entry) = guard
            .entries
            .get(&(owner, provider.to_owned(), effective_key))
        {
            return Some(entry.clone());
        }
        // Fallback: if account_key was unspecified, return any cached reading for this provider.
        if account_key.is_empty() {
            return guard
                .entries
                .iter()
                .find(|((o, p, _), _)| *o == owner && p == provider)
                .map(|(_, entry)| entry.clone());
        }
        None
    }

    pub(crate) fn store(&self, owner: i64, provider: &str, entry: CachedOAuthQuota) {
        if let Ok(mut guard) = self.inner.lock() {
            let acct = entry.account_key.clone();
            guard
                .latest_account
                .insert((owner, provider.to_owned()), acct.clone());
            guard
                .entries
                .insert((owner, provider.to_owned(), acct), entry);
        }
    }

    pub(crate) fn invalidate(&self, owner: i64, provider: &str) {
        if let Ok(mut guard) = self.inner.lock() {
            guard
                .entries
                .retain(|(o, p, _), _| !(*o == owner && p == provider));
            guard.latest_account.remove(&(owner, provider.to_owned()));
        }
    }

    fn try_begin_flight(&self, owner: i64, provider: &str, account_key: &str) -> bool {
        let Ok(mut guard) = self.inner.lock() else {
            return false;
        };
        guard
            .in_flight
            .insert((owner, provider.to_owned(), account_key.to_owned()))
    }

    fn end_flight(&self, owner: i64, provider: &str, account_key: &str) {
        if let Ok(mut guard) = self.inner.lock() {
            guard
                .in_flight
                .remove(&(owner, provider.to_owned(), account_key.to_owned()));
        }
    }
}

pub(crate) struct ResolvedOAuthBearer {
    pub(crate) access_token: String,
    pub(crate) account_key: String,
    pub(crate) chatgpt_account_id: Option<String>,
}

fn local_codex_env() -> Option<(Option<String>, String, Option<u32>)> {
    let home = std::env::var("HOME")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())?;
    let codex_home = std::env::var("CODEX_HOME")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    #[cfg(unix)]
    let uid = Some(rustix::process::getuid().as_raw());
    #[cfg(not(unix))]
    let uid = None;
    Some((codex_home, home, uid))
}

async fn read_stored_oauth_secret_json(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    reference: &str,
) -> Option<Map<String, Value>> {
    if reference.trim().is_empty() {
        return None;
    }
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), json!(owner));
    payload.insert("tenant_id".to_owned(), json!(tenant));
    payload.insert("secret_reference".to_owned(), json!(reference));
    let secret = routes
        .query("model_routing.secret.get", payload)
        .await
        .ok()?;
    let ciphertext = secret.get("ciphertext")?.as_str()?.to_owned();
    let ref_owned = reference.to_owned();
    let config_dir = routes.config_dir();
    let plaintext = crate::spawn_blocking(move || {
        open_bound_secret(
            &config_dir,
            &ciphertext,
            super::providers::MODEL_ROUTING_SECRET_PURPOSE,
            owner,
            &ref_owned,
        )
    })
    .await
    .ok()?
    .ok()?;
    serde_json::from_str::<Value>(&plaintext)
        .ok()?
        .as_object()
        .cloned()
}

fn default_oauth_account_secret_ref(
    document: Option<&Map<String, Value>>,
    provider: &str,
) -> Option<String> {
    let rows = document?.get(ACCOUNT_FIELD)?.as_array()?;
    let mut fallback: Option<String> = None;
    for row in rows.iter().filter_map(Value::as_object) {
        if row.get("provider").and_then(Value::as_str) != Some(provider) {
            continue;
        }
        let method = row.get("method").and_then(Value::as_str).unwrap_or("");
        if matches!(method, "api_key" | "api_credit" | "local_cli") {
            continue;
        }
        let Some(reference) = row
            .get("secret_reference")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|r| r.starts_with("oauth_"))
        else {
            continue;
        };
        if row.get("is_default").and_then(Value::as_bool) == Some(true) {
            return Some(reference.to_owned());
        }
        if fallback.is_none() {
            fallback = Some(reference.to_owned());
        }
    }
    fallback
}

/// Resolve the active owner-bound bearer token for Codex (`local_codex`, host
/// `codex.json`, or owner-scoped stored OAuth secret).
pub(crate) async fn resolve_codex_bearer(
    routes: &NativeRoutes,
    owner: i64,
    ctx: &AuthContext,
    document: Option<&Map<String, Value>>,
) -> Option<ResolvedOAuthBearer> {
    let tenant = tenant_id_str(Some(ctx));
    let allow_host_files = super::oauth::can_use_host_oauth_files(routes, ctx);
    resolve_codex_bearer_for_owner(routes, owner, &tenant, allow_host_files, document).await
}

/// Owner/tenant-scoped Codex OAuth bearer resolution shared by live quota
/// probing and background/on-demand model catalog discovery.
pub(crate) async fn resolve_codex_bearer_for_owner(
    routes: &NativeRoutes,
    owner: i64,
    tenant: &str,
    allow_host_files: bool,
    document: Option<&Map<String, Value>>,
) -> Option<ResolvedOAuthBearer> {
    if allow_host_files {
        let config = routes.config_dir();
        let now = now_seconds();
        let snap = crate::spawn_blocking(move || {
            let env = local_codex_env();
            let local_files = env
                .as_ref()
                .map(|(codex_home, home_dir, uid)| LocalCodexFiles {
                    codex_home: codex_home.as_deref(),
                    home_dir: home_dir.as_str(),
                    expected_uid: *uid,
                });
            read_legacy_codex_login(&config, owner, "", Some(owner), now, local_files)
        })
        .await
        .ok()
        .flatten();
        if let Some(snap) = snap {
            let token = snap
                .get("access_token")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty())?
                .to_owned();
            let account_id = snap
                .get("account_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|a| !a.is_empty())
                .map(str::to_owned);
            return Some(ResolvedOAuthBearer {
                access_token: token,
                account_key: account_id.clone().unwrap_or_default(),
                chatgpt_account_id: account_id,
            });
        }
    }

    let mut refs = Vec::new();
    if let Some(account_ref) = default_oauth_account_secret_ref(document, "codex") {
        refs.push(account_ref);
    }
    refs.push(super::oauth_ext::oauth_token_secret_reference("codex"));
    for reference in refs {
        if let Some(secret) = read_stored_oauth_secret_json(routes, owner, tenant, &reference).await
        {
            let Some(token) = secret
                .get("access_token")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty())
            else {
                continue;
            };
            let account_id = secret
                .get("account_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|a| !a.is_empty())
                .map(str::to_owned);
            let account_key = account_id.clone().unwrap_or_else(|| token_subject(&secret));
            return Some(ResolvedOAuthBearer {
                access_token: token.to_owned(),
                account_key,
                chatgpt_account_id: account_id,
            });
        }
    }
    None
}

/// Resolve the active owner-bound bearer token for Claude OAuth (`claude.json`
/// or owner-scoped stored OAuth secret).
pub(crate) async fn resolve_claude_bearer(
    routes: &NativeRoutes,
    owner: i64,
    ctx: &AuthContext,
    document: Option<&Map<String, Value>>,
) -> Option<ResolvedOAuthBearer> {
    let tenant = tenant_id_str(Some(ctx));
    if super::oauth::can_use_host_oauth_files(routes, ctx) {
        if let Some(tok) = read_local_token(routes, "claude") {
            let token = tok
                .get("access_token")
                .or_else(|| tok.get("accessToken"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty());
            if let Some(token) = token {
                return Some(ResolvedOAuthBearer {
                    access_token: token.to_owned(),
                    account_key: token_subject(&tok),
                    chatgpt_account_id: None,
                });
            }
        }
    }

    let mut refs = Vec::new();
    if let Some(account_ref) = default_oauth_account_secret_ref(document, "claude") {
        refs.push(account_ref);
    }
    refs.push(super::oauth_ext::oauth_token_secret_reference("claude"));
    for reference in refs {
        if let Some(secret) =
            read_stored_oauth_secret_json(routes, owner, &tenant, &reference).await
        {
            let Some(token) = secret
                .get("access_token")
                .or_else(|| secret.get("accessToken"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty())
            else {
                continue;
            };
            return Some(ResolvedOAuthBearer {
                access_token: token.to_owned(),
                account_key: token_subject(&secret),
                chatgpt_account_id: None,
            });
        }
    }
    None
}

async fn execute_fetch(
    network: &dyn PlanQuotaNetwork,
    owner: u64,
    provider: &str,
    bearer: &ResolvedOAuthBearer,
) -> Result<CachedOAuthQuota, PlanQuotaFailure> {
    let token = bearer.access_token.clone();
    let authorize = || -> PlanQuotaKey<'_> {
        let tok = token.clone();
        Box::pin(async move { Some(tok) })
    };
    let endpoint = match provider {
        "codex" => PlanQuotaEndpoint::CodexUsage {
            account_id: bearer.chatgpt_account_id.as_deref(),
        },
        "claude" => PlanQuotaEndpoint::ClaudeUsage,
        _ => return Err(PlanQuotaFailure::CredentialUnavailable),
    };
    let payload = network.fetch(owner, endpoint, &authorize).await?;
    let now = now_seconds();
    let now_i64 = now as i64;
    let parse_input = json!({"payload": payload, "now": now});
    match provider {
        "codex" => {
            let mut plan_quota = op_parse_codex_usage(&parse_input)
                .map_err(|_| PlanQuotaFailure::InvalidResponse)?;
            let status_quota = parse_codex_status_quota(&payload, now_i64)
                .ok_or(PlanQuotaFailure::InvalidResponse)?;
            let reset_offer = parse_codex_reset_offer(&payload, now_i64);
            let plan_type = payload
                .get("plan_type")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if plan_quota.is_object() {
                plan_quota["status"] = json!("ok");
            }
            Ok(CachedOAuthQuota {
                account_key: bearer.account_key.clone(),
                captured_at: now,
                status_quota,
                reset_offer: Some(reset_offer),
                plan_quota,
                plan_type,
            })
        }
        "claude" => {
            let mut plan_quota = op_parse_claude_usage(&parse_input)
                .map_err(|_| PlanQuotaFailure::InvalidResponse)?;
            let status_quota = parse_claude_status_quota(&payload, now_i64)
                .ok_or(PlanQuotaFailure::InvalidResponse)?;
            if plan_quota.is_object() {
                plan_quota["status"] = json!("ok");
            }
            Ok(CachedOAuthQuota {
                account_key: bearer.account_key.clone(),
                captured_at: now,
                status_quota,
                reset_offer: None,
                plan_quota,
                plan_type: None,
            })
        }
        _ => Err(PlanQuotaFailure::InvalidResponse),
    }
}

/// Resolve an owner-bound bearer token for one specific `subscription_accounts` row
/// so multi-account quota checks never mix tokens across sibling accounts.
pub(crate) async fn resolve_bearer_for_account_row(
    routes: &NativeRoutes,
    owner: i64,
    ctx: &AuthContext,
    provider: &str,
    account_row: &Map<String, Value>,
    document: Option<&Map<String, Value>>,
) -> Option<ResolvedOAuthBearer> {
    let tenant = tenant_id_str(Some(ctx));
    let account_id = account_row
        .get("account_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let method = account_row
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("");
    let secret_ref = account_row
        .get("secret_reference")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(reference) = secret_ref {
        if let Some(secret) = read_stored_oauth_secret_json(routes, owner, &tenant, reference).await
        {
            if let Some(token) = secret
                .get("access_token")
                .or_else(|| secret.get("accessToken"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty())
            {
                let chatgpt_account_id = if provider == "codex" {
                    secret
                        .get("account_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|a| !a.is_empty())
                        .map(str::to_owned)
                        .or_else(|| {
                            let derived = tofu_oauth::jwt::codex_access_token_account_id(token);
                            (!derived.is_empty()).then_some(derived)
                        })
                } else {
                    None
                };
                let key = if !account_id.is_empty() {
                    account_id.to_owned()
                } else {
                    chatgpt_account_id
                        .clone()
                        .unwrap_or_else(|| token_subject(&secret))
                };
                return Some(ResolvedOAuthBearer {
                    access_token: token.to_owned(),
                    account_key: key,
                    chatgpt_account_id,
                });
            }
        }
    }

    // Borrowed local CLI or legacy default account row without its own secret ref.
    if method == "local_cli"
        || account_row.get("is_default").and_then(Value::as_bool) == Some(true)
        || secret_ref.is_none()
    {
        let mut resolved = match provider {
            "codex" => resolve_codex_bearer(routes, owner, ctx, document).await,
            "claude" => resolve_claude_bearer(routes, owner, ctx, document).await,
            _ => None,
        }?;
        if !account_id.is_empty() {
            resolved.account_key = account_id.to_owned();
        }
        return Some(resolved);
    }
    None
}

/// Fetch fresh live quota for one specific `subscription_accounts` row and store it
/// under `(owner, provider, account_key)` without overwriting sibling accounts.
pub(crate) async fn refresh_live_oauth_quota_for_account(
    routes: &NativeRoutes,
    owner: i64,
    ctx: &AuthContext,
    provider: &str,
    account_row: &Map<String, Value>,
    document: Option<&Map<String, Value>>,
) -> Result<CachedOAuthQuota, PlanQuotaFailure> {
    let Some(network) = routes.plan_quota_network.as_deref() else {
        return Err(PlanQuotaFailure::NetworkFailed);
    };
    let bearer =
        resolve_bearer_for_account_row(routes, owner, ctx, provider, account_row, document)
            .await
            .ok_or(PlanQuotaFailure::CredentialUnavailable)?;
    let owner_u64 = u64::try_from(owner).map_err(|_| PlanQuotaFailure::CredentialUnavailable)?;
    let entry = execute_fetch(network, owner_u64, provider, &bearer).await?;
    routes
        .oauth_live_quota
        .store(owner, provider, entry.clone());
    if provider == "codex" && account_row.get("is_default").and_then(Value::as_bool) == Some(true) {
        if let Some(ref offer) = entry.reset_offer {
            routes.notify_codex_reset_offer_updated(owner, offer);
        }
    }
    Ok(entry)
}

/// Fetch fresh live quota for `codex` or `claude` and update the owner cache.
pub(crate) async fn refresh_live_oauth_quota(
    routes: &NativeRoutes,
    owner: i64,
    ctx: &AuthContext,
    provider: &str,
    document: Option<&Map<String, Value>>,
) -> Result<CachedOAuthQuota, PlanQuotaFailure> {
    let Some(network) = routes.plan_quota_network.as_deref() else {
        return Err(PlanQuotaFailure::NetworkFailed);
    };
    let bearer = match provider {
        "codex" => resolve_codex_bearer(routes, owner, ctx, document).await,
        "claude" => resolve_claude_bearer(routes, owner, ctx, document).await,
        _ => None,
    }
    .ok_or(PlanQuotaFailure::CredentialUnavailable)?;
    let owner_u64 = u64::try_from(owner).map_err(|_| PlanQuotaFailure::CredentialUnavailable)?;
    let entry = execute_fetch(network, owner_u64, provider, &bearer).await?;
    routes
        .oauth_live_quota
        .store(owner, provider, entry.clone());
    if provider == "codex" {
        if let Some(ref offer) = entry.reset_offer {
            routes.notify_codex_reset_offer_updated(owner, offer);
        }
    }
    Ok(entry)
}

/// Trigger a single-flight background refresh for `codex` or `claude` without
/// blocking `/api/v4/oauth/status` on cold cache.
pub(crate) async fn spawn_background_refresh_if_needed(
    routes: &NativeRoutes,
    owner: i64,
    ctx: &AuthContext,
    provider: &str,
    document: Option<&Map<String, Value>>,
) {
    let Some(network) = routes.plan_quota_network.as_ref().map(Arc::clone) else {
        return;
    };
    let Ok(owner_u64) = u64::try_from(owner) else {
        return;
    };
    if !routes
        .oauth_live_quota
        .try_begin_flight(owner, provider, "")
    {
        return;
    }
    let bearer = match provider {
        "codex" => resolve_codex_bearer(routes, owner, ctx, document).await,
        "claude" => resolve_claude_bearer(routes, owner, ctx, document).await,
        _ => None,
    };
    let Some(bearer) = bearer else {
        routes.oauth_live_quota.end_flight(owner, provider, "");
        return;
    };
    let cache = routes.oauth_live_quota.clone();
    let push_hub = routes.push_hub().cloned();
    let provider_owned = provider.to_owned();
    crate::spawn_task(async move {
        if let Ok(entry) =
            execute_fetch(network.as_ref(), owner_u64, &provider_owned, &bearer).await
        {
            if provider_owned == "codex" {
                if let (Some(hub), Some(offer)) = (push_hub.as_deref(), entry.reset_offer.as_ref())
                {
                    crate::routes::liveness::deliver_codex_reset_offer_updated(hub, owner, offer);
                }
            }
            cache.store(owner, &provider_owned, entry);
        }
        cache.end_flight(owner, &provider_owned, "");
    });
}

/// Project cached status `quota` with live `age_seconds` relative to `now`.
pub(crate) fn project_cached_status_quota(entry: &CachedOAuthQuota, now: f64) -> Value {
    let mut quota = entry.status_quota.clone();
    if let Some(obj) = quota.as_object_mut() {
        let age = (now - entry.captured_at).max(0.0).round() as i64;
        obj.insert("age_seconds".to_owned(), json!(age));
    }
    quota
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_quota_cache_isolates_multiple_accounts_per_owner_and_provider() {
        let cache = OAuthLiveQuotaCache::default();
        cache.store(
            1,
            "codex",
            CachedOAuthQuota {
                account_key: "oa_acct_a".into(),
                captured_at: 100.0,
                status_quota: json!({"primary": {"used_percent": 20.0}}),
                reset_offer: None,
                plan_quota: json!({"status": "ok", "used": 20}),
                plan_type: Some("pro".into()),
            },
        );
        cache.store(
            1,
            "codex",
            CachedOAuthQuota {
                account_key: "oa_acct_b".into(),
                captured_at: 101.0,
                status_quota: json!({"primary": {"used_percent": 85.0}}),
                reset_offer: None,
                plan_quota: json!({"status": "ok", "used": 85}),
                plan_type: Some("plus".into()),
            },
        );
        assert_eq!(
            cache.get(1, "codex", "oa_acct_a").unwrap().plan_quota["used"],
            json!(20)
        );
        assert_eq!(
            cache.get(1, "codex", "oa_acct_b").unwrap().plan_quota["used"],
            json!(85)
        );
        assert!(cache.get(2, "codex", "oa_acct_a").is_none());
        cache.invalidate(1, "codex");
        assert!(cache.get(1, "codex", "oa_acct_a").is_none());
        assert!(cache.get(1, "codex", "oa_acct_b").is_none());
    }
}
