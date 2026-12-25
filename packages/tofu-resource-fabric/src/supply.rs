#![forbid(unsafe_code)]
//! Unified intelligence supply waterfall, owner/project Resource Charter,
//! deterministic zero-hyperparameter routing, and self-healing circuit breaker
//! for free, expiring-subscription, companion-credit, local-GPU, and BYO resources.
//!
//! Contract: `contracts/resource_supply_v1.schema.json`.
//!
//! Standing invariants:
//! - **Zero tuning hyperparameters**: ranking uses strictly deterministic
//!   lexicographic ordering over external provider facts (cost=0, external
//!   `resets_at`/`expires_at`, verified capability/locality) and reuses ToFu's
//!   existing `[5, 15, 30, 60, 120]s` outage backoff ladder when an upstream
//!   omits `Retry-After`.
//! - **Hardware never limits work**: cooled/exhausted free supplies are rotated
//!   around and failed over to healthy tiers; never refuses or queues user work.
//! - **Observation is never authorization**: `AuthOrPolicy` failures never
//!   silently bypass owner grants or data residency constraints.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

pub const SUPPLY_CONTRACT: &str = "tofu.resource-supply/v1";
pub const CHARTER_SCHEMA: &str = "tofu.resource-charter/v1";
pub const CHARTER_NAMESPACE: &str = "resource_charter.v1";
pub const SUPPLY_HEALTH_NAMESPACE: &str = "resource_supply_health.v1";

/// Shared ToFu failure cooldown ladder (`docs/modules/remote_execution.md`),
/// used only when an upstream error carries no explicit `Retry-After` / reset time.
const BACKOFF_LADDER_MS: [i64; 5] = [5_000, 15_000, 30_000, 60_000, 120_000];
const TRANSPORT_LADDER_MS: [i64; 3] = [15_000, 60_000, 120_000];
const MS_PER_DAY: i64 = 86_400_000;
const MAX_DESKTOP_NODES: usize = 32;
const MAX_BROWSER_DOMAINS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupplyTier {
    Free,
    LocalHosted,
    ExpiringQuota,
    CompanionCredit,
    Subscription,
    PaidByo,
}

impl SupplyTier {
    pub const ALL: [Self; 6] = [
        Self::Free,
        Self::LocalHosted,
        Self::ExpiringQuota,
        Self::CompanionCredit,
        Self::Subscription,
        Self::PaidByo,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Free => "free",
            Self::LocalHosted => "local_hosted",
            Self::ExpiringQuota => "expiring_quota",
            Self::CompanionCredit => "companion_credit",
            Self::Subscription => "subscription",
            Self::PaidByo => "paid_byo",
        }
    }

    pub fn is_zero_marginal_cost(self) -> bool {
        matches!(self, Self::Free | Self::LocalHosted)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkClass {
    BulkFree,
    StandardCoding,
    DeepReasoning,
    IndependentReview,
    LocalPrivate,
}

impl WorkClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BulkFree => "bulk_free",
            Self::StandardCoding => "standard_coding",
            Self::DeepReasoning => "deep_reasoning",
            Self::IndependentReview => "independent_review",
            Self::LocalPrivate => "local_private",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "bulk_free" | "bulk" | "free" | "cheap" | "explore" => Some(Self::BulkFree),
            "standard_coding" | "coding" | "standard" | "default" => Some(Self::StandardCoding),
            "deep_reasoning" | "deep" | "reasoning" | "flagship" | "architect" => {
                Some(Self::DeepReasoning)
            }
            "independent_review" | "review" | "audit" => Some(Self::IndependentReview),
            "local_private" | "local" | "private" => Some(Self::LocalPrivate),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ResourceStrategy {
    #[default]
    FreeFirst,
    Balanced,
    QualityFirst,
    LocalPrivate,
}

impl ResourceStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FreeFirst => "free_first",
            Self::Balanced => "balanced",
            Self::QualityFirst => "quality_first",
            Self::LocalPrivate => "local_private",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "free_first" | "free" => Some(Self::FreeFirst),
            "balanced" | "default" => Some(Self::Balanced),
            "quality_first" | "quality" => Some(Self::QualityFirst),
            "local_private" | "local" | "private" => Some(Self::LocalPrivate),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupplyFailureClass {
    RateLimited,
    QuotaExhausted,
    ModelRemoved,
    TransportOrProcess,
    QualityOrEmpty,
    AuthOrPolicy,
}

impl SupplyFailureClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RateLimited => "rate_limited",
            Self::QuotaExhausted => "quota_exhausted",
            Self::ModelRemoved => "model_removed",
            Self::TransportOrProcess => "transport_or_process",
            Self::QualityOrEmpty => "quality_or_empty",
            Self::AuthOrPolicy => "auth_or_policy",
        }
    }

    /// Auth/policy refusals never silently bypass authorization; every operational
    /// failure of a free or external supply admits automatic failover.
    pub fn allows_automatic_failover(self) -> bool {
        !matches!(self, Self::AuthOrPolicy)
    }
}

/// Deterministically classify an external/free runtime or provider error.
pub fn classify_supply_failure(
    code: &str,
    detail: &str,
    http_status: Option<u16>,
) -> SupplyFailureClass {
    let combined = format!(
        "{} {}",
        code.to_ascii_lowercase(),
        detail.to_ascii_lowercase()
    );
    let is_short_window_burst = combined.contains("per minute")
        || combined.contains("per second")
        || combined.contains("perminute")
        || combined.contains("persecond")
        || combined.contains("rpm")
        || combined.contains("tpm")
        || combined.contains("qps")
        || combined.contains("qpm");
    let has_hard_quota_marker = combined.contains("daily")
        || combined.contains("weekly")
        || combined.contains("monthly")
        || combined.contains("per day")
        || combined.contains("perday")
        || combined.contains("billing")
        || combined.contains("balance")
        || combined.contains("credit")
        || combined.contains("free-tier")
        || combined.contains("free tier")
        || combined.contains("free_tier")
        || combined.contains("token-plan")
        || combined.contains("coding-plan");
    let is_temp_preventive_rate_limit = combined.contains("temporarily rate-limited")
        || combined.contains("temporarily rate limited")
        || combined.contains("temporarily throttled")
        || combined.contains("spend-based rate limit")
        || combined.contains("spend based rate limit")
        || combined.contains("spending rate")
        || ((combined.contains("rate-limit")
            || combined.contains("rate limit")
            || combined.contains("throttl"))
            && combined.contains("to prevent exceeding"));
    // Check explicit upstream quota exhaustion before blanket HTTP 429
    // rate-limit classification: providers such as Bailian Token Plan return
    // HTTP 429 with `insufficient_quota` and a multi-day reset timestamp.
    if !is_temp_preventive_rate_limit
        && (http_status == Some(402)
            || code.trim().eq_ignore_ascii_case("quota")
            || combined.contains("free_limit_exceeded")
            || combined.contains("go_limit_exceeded")
            || combined.contains("budget_limit_exceeded")
            || combined.contains("usage_limit_exceeded")
            || combined.contains("quota_exceeded")
            || combined.contains("insufficient_quota")
            || combined.contains("quota_exhausted")
            || combined.contains("quota has been exhausted")
            || (combined.contains("quota exceeded")
                && (!is_short_window_burst || has_hard_quota_marker))
            || combined.contains("exceeded your current quota")
            || combined.contains("billing_hard_limit")
            || (combined.contains("token-plan") && combined.contains("exhaust"))
            || (combined.contains("credit") && combined.contains("exhaust"))
            || combined.contains("credit balance is too low")
            || combined.contains("payment_required")
            || combined.contains("daily limit")
            || combined.contains("usage limit"))
    {
        return SupplyFailureClass::QuotaExhausted;
    }
    if let Some(status) = http_status {
        match status {
            429 => return SupplyFailureClass::RateLimited,
            401 | 403 => return SupplyFailureClass::AuthOrPolicy,
            404 | 410 => return SupplyFailureClass::ModelRemoved,
            500..=599 => return SupplyFailureClass::TransportOrProcess,
            _ => {}
        }
    }
    if combined.contains("admission_required")
        || combined.contains("policy_denied")
        || combined.contains("data_residency_denied")
        || combined.contains("unauthorized")
        || combined.contains("forbidden")
        || combined.contains("not_connected")
        || combined.contains("login_required")
        || combined.contains("runtime_auth_required")
    {
        return SupplyFailureClass::AuthOrPolicy;
    }
    if combined.contains("ratelimit")
        || combined.contains("rate_limit")
        || combined.contains("rate-limit")
        || combined.contains("rate limit")
        || combined.contains("too many requests")
        || combined.contains("429")
    {
        return SupplyFailureClass::RateLimited;
    }
    if combined.contains("model_unavailable")
        || combined.contains("model_not_found")
        || combined.contains("not in the cli catalog")
        || combined.contains("deprecated")
        || combined.contains("does not exist")
    {
        return SupplyFailureClass::ModelRemoved;
    }
    if combined.contains("empty")
        || combined.contains("abnormal_stop")
        || combined.contains("no_output")
        || combined.contains("truncated")
    {
        return SupplyFailureClass::QualityOrEmpty;
    }
    SupplyFailureClass::TransportOrProcess
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerResourceGrants {
    #[serde(default = "default_true")]
    pub compute: bool,
    #[serde(default = "default_true")]
    pub storage: bool,
    #[serde(default = "default_true")]
    pub network: bool,
    #[serde(default = "default_true")]
    pub isolated_browser: bool,
    #[serde(default)]
    pub desktop_nodes: Vec<String>,
    #[serde(default)]
    pub personal_browser_domains: Vec<String>,
}

fn default_true() -> bool {
    true
}

impl Default for WorkerResourceGrants {
    fn default() -> Self {
        Self {
            compute: true,
            storage: true,
            network: true,
            isolated_browser: true,
            desktop_nodes: Vec::new(),
            personal_browser_domains: Vec::new(),
        }
    }
}

impl WorkerResourceGrants {
    pub fn sanitize(&mut self) -> Result<(), String> {
        self.desktop_nodes = clean_string_list(
            std::mem::take(&mut self.desktop_nodes),
            MAX_DESKTOP_NODES,
            128,
            "desktop_nodes",
        )?;
        self.personal_browser_domains = clean_string_list(
            std::mem::take(&mut self.personal_browser_domains),
            MAX_BROWSER_DOMAINS,
            253,
            "personal_browser_domains",
        )?;
        Ok(())
    }
}

fn clean_string_list(
    raw: Vec<String>,
    max_items: usize,
    max_len: usize,
    field: &str,
) -> Result<Vec<String>, String> {
    if raw.len() > max_items {
        return Err(format!("{field} allows at most {max_items} entries."));
    }
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for entry in raw {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.len() > max_len {
            return Err(format!("{field} entry exceeds {max_len} bytes."));
        }
        if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(format!("{field} entry contains invalid characters."));
        }
        let norm = trimmed.to_owned();
        if seen.insert(norm.clone()) {
            out.push(norm);
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceCharter {
    pub schema: String,
    pub scope: String,
    #[serde(default)]
    pub strategy: ResourceStrategy,
    #[serde(default = "default_true")]
    pub allow_free_external_workers: bool,
    #[serde(default = "default_true")]
    pub auto_fallback_on_free_failure: bool,
    #[serde(default)]
    pub worker_grants: WorkerResourceGrants,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<i64>,
    #[serde(default)]
    pub updated_at_ms: i64,
}

impl ResourceCharter {
    pub fn global_default(now_ms: i64) -> Self {
        Self {
            schema: CHARTER_SCHEMA.to_owned(),
            scope: "global".to_owned(),
            strategy: ResourceStrategy::FreeFirst,
            allow_free_external_workers: true,
            auto_fallback_on_free_failure: true,
            worker_grants: WorkerResourceGrants::default(),
            version: None,
            updated_at_ms: now_ms.max(0),
        }
    }

    pub fn for_project_default(canonical_path: &str, now_ms: i64) -> Self {
        let mut charter = Self::global_default(now_ms);
        charter.scope = format!("project:{canonical_path}");
        charter
    }

    pub fn global_storage_key(owner: u64) -> String {
        format!("{owner}:global")
    }

    pub fn project_storage_key(owner: u64, canonical_path: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(canonical_path.as_bytes());
        let digest = format!("{:x}", hasher.finalize());
        format!("{owner}:project:{}", &digest[..24])
    }

    /// True when the charter wants this delegated `work_class` to try zero-cost
    /// external CLI runtimes (such as OpenCode ACP) first before native routes.
    pub fn prefers_free_external_worker(&self, work_class: Option<WorkClass>) -> bool {
        if !self.allow_free_external_workers {
            return false;
        }
        match self.strategy {
            ResourceStrategy::LocalPrivate => false,
            ResourceStrategy::QualityFirst => matches!(work_class, Some(WorkClass::BulkFree)),
            ResourceStrategy::Balanced => matches!(work_class, Some(WorkClass::BulkFree)),
            ResourceStrategy::FreeFirst => match work_class {
                None | Some(WorkClass::BulkFree) | Some(WorkClass::StandardCoding) => true,
                Some(WorkClass::DeepReasoning)
                | Some(WorkClass::IndependentReview)
                | Some(WorkClass::LocalPrivate) => false,
            },
        }
    }

    pub fn validate(&mut self) -> Result<(), String> {
        if self.schema.trim().is_empty() {
            self.schema = CHARTER_SCHEMA.to_owned();
        }
        if self.schema != CHARTER_SCHEMA {
            return Err(format!("Unsupported charter schema '{}'.", self.schema));
        }
        if self.scope != "global" && !self.scope.starts_with("project:") {
            return Err("Charter scope must be 'global' or 'project:<path>'.".to_owned());
        }
        self.worker_grants.sanitize()?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupplyHealthStatus {
    Healthy,
    Cooled,
    Exhausted,
    Evicted,
    Attention,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SupplyHealthRecord {
    pub supply_id: String,
    pub status: SupplyHealthStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_class: Option<SupplyFailureClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default)]
    pub consecutive_failures: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooled_until_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failure_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_at_ms: Option<i64>,
    #[serde(default)]
    pub updated_at_ms: i64,
}

impl SupplyHealthRecord {
    /// Whether this supply unit may currently accept a request (or a single-flight
    /// recovery probe after its external reset / backoff window has elapsed).
    pub fn is_admissible(&self, now_ms: i64) -> bool {
        match self.status {
            SupplyHealthStatus::Healthy => true,
            SupplyHealthStatus::Cooled | SupplyHealthStatus::Exhausted => {
                self.cooled_until_ms.is_none_or(|until| now_ms >= until)
            }
            SupplyHealthStatus::Evicted | SupplyHealthStatus::Attention => false,
        }
    }

    pub fn is_active_incident(&self, now_ms: i64) -> bool {
        !self.is_admissible(now_ms)
    }
}

/// Owner-scoped circuit-breaker state for free and external intelligence supplies.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupplyHealthLedger {
    #[serde(default)]
    pub entries: BTreeMap<String, SupplyHealthRecord>,
    #[serde(default)]
    pub updated_at_ms: i64,
}

impl SupplyHealthLedger {
    pub fn storage_key(owner: u64) -> String {
        format!("{owner}:ledger")
    }

    /// Canonical supply health identifier for one provider credential/account
    /// shared across native HTTP execution, route compilation, and health views.
    pub fn credential_supply_id(
        provider_id: &str,
        credential_id: &str,
        account_id: &str,
    ) -> String {
        format!(
            "cred:{}:{}:{}",
            provider_id.trim(),
            credential_id.trim(),
            account_id.trim()
        )
    }

    /// Parse a canonical `cred:<provider>:<credential_id>:<account_id>` supply
    /// health identifier, preserving `local_cli:<vendor>` provider IDs that
    /// contain an embedded colon, colons within `account_id`, and empty or
    /// omitted trailing `account_id` segments.
    pub fn parse_credential_supply_id(supply_id: &str) -> Option<(&str, &str, &str)> {
        let rest = supply_id.strip_prefix("cred:")?;
        let (provider, tail) = if let Some(after_cli) = rest.strip_prefix(LOCAL_CLI_PROVIDER_PREFIX)
        {
            let (cli_name, tail) = after_cli.split_once(':')?;
            if cli_name.is_empty() {
                return None;
            }
            (
                &rest[..LOCAL_CLI_PROVIDER_PREFIX.len() + cli_name.len()],
                tail,
            )
        } else {
            let (provider, tail) = rest.split_once(':')?;
            if provider.is_empty() {
                return None;
            }
            (provider, tail)
        };
        let (cred_id, acct_id) = tail.split_once(':').unwrap_or((tail, ""));
        Some((provider, cred_id, acct_id))
    }

    /// Record an upstream-declared quota exhaustion until the exact upstream
    /// reset timestamp (`exact_reset_at_ms`), preserving multi-day/monthly reset
    /// horizons without client-invented backoff caps. Falls back to the
    /// existing UTC-midnight contract only when upstream omits a reset time.
    pub fn record_quota_exhausted_until(
        &mut self,
        supply_id: impl Into<String>,
        detail: impl Into<String>,
        exact_reset_at_ms: Option<i64>,
        now_ms: i64,
    ) -> SupplyHealthRecord {
        let id = supply_id.into();
        let prev_until = self
            .entries
            .get(&id)
            .and_then(|e| e.cooled_until_ms)
            .filter(|&ms| ms > now_ms);
        let target_until = exact_reset_at_ms
            .filter(|&ms| ms > now_ms)
            .unwrap_or_else(|| next_utc_midnight_ms(now_ms));
        let merged_until = prev_until.map_or(target_until, |p| p.max(target_until));
        let delta_ms = merged_until.saturating_sub(now_ms).max(1);
        self.record_failure(
            id,
            SupplyFailureClass::QuotaExhausted,
            detail,
            Some(delta_ms),
            now_ms,
        )
    }

    pub fn is_admissible(&self, supply_id: &str, now_ms: i64) -> bool {
        self.entries
            .get(supply_id)
            .is_none_or(|entry| entry.is_admissible(now_ms))
    }

    /// Whether `unit` may currently accept a request, consulting both its exact
    /// `unit.id` record and any `cred:<provider>:<cred_id>:<acct_id>` records
    /// recorded for the unit's provider.
    ///
    /// A unit is inadmissible when its direct `unit.id` record is an active
    /// incident, or when one or more matching `cred:<provider>:*` entries exist
    /// and every one of them is an active incident at `now_ms`.
    pub fn is_unit_admissible(&self, unit: &SupplyUnit, now_ms: i64) -> bool {
        self.is_unit_admissible_with_credentials(unit, None, now_ms)
    }

    /// Like [`Self::is_unit_admissible`], using an optional map of
    /// `provider_id -> enabled credential health keys` (from
    /// [`project_routing_provider_supply`]) so an untouched healthy sibling
    /// credential absent from `self.entries` keeps the unit admissible.
    pub fn is_unit_admissible_with_credentials(
        &self,
        unit: &SupplyUnit,
        known_credentials: Option<&BTreeMap<String, Vec<String>>>,
        now_ms: i64,
    ) -> bool {
        self.evaluate_unit_health(unit, known_credentials, now_ms)
            .admissible
    }

    fn evaluate_unit_health(
        &self,
        unit: &SupplyUnit,
        known_credentials: Option<&BTreeMap<String, Vec<String>>>,
        now_ms: i64,
    ) -> UnitHealthEval {
        if let Some(rec) = self.entries.get(&unit.id) {
            if !rec.is_admissible(now_ms) {
                let recovery_until_ms = matches!(
                    rec.status,
                    SupplyHealthStatus::Cooled | SupplyHealthStatus::Exhausted
                )
                .then(|| rec.cooled_until_ms.unwrap_or(i64::MAX));
                return UnitHealthEval {
                    admissible: false,
                    recovery_until_ms,
                };
            }
        }
        let providers = unit_credential_providers(unit);
        if providers.is_empty() {
            return UnitHealthEval {
                admissible: true,
                recovery_until_ms: None,
            };
        }
        if let Some(known_map) = known_credentials {
            let mut known_slots: Vec<&str> = Vec::new();
            for pid in &providers {
                if let Some(slots) = known_map.get(pid) {
                    for slot in slots {
                        let trimmed = slot.trim();
                        if !trimmed.is_empty() && !known_slots.contains(&trimmed) {
                            known_slots.push(trimmed);
                        }
                    }
                }
            }
            if !known_slots.is_empty() {
                let mut soonest_recovery: Option<i64> = None;
                for slot in known_slots {
                    let slot_eval = self.evaluate_credential_slot(slot, now_ms);
                    if slot_eval.admissible {
                        return UnitHealthEval {
                            admissible: true,
                            recovery_until_ms: None,
                        };
                    }
                    if let Some(until) = slot_eval.recovery_until_ms {
                        soonest_recovery =
                            Some(soonest_recovery.map_or(until, |cur| cur.min(until)));
                    }
                }
                return UnitHealthEval {
                    admissible: false,
                    recovery_until_ms: soonest_recovery,
                };
            }
        }
        let mut saw_any = false;
        let mut soonest_recovery: Option<i64> = None;
        for pid in &providers {
            let prefix = format!("cred:{pid}:");
            for (_, rec) in self
                .entries
                .range(prefix.clone()..)
                .take_while(|(k, _)| k.starts_with(&prefix))
            {
                saw_any = true;
                if rec.is_admissible(now_ms) {
                    return UnitHealthEval {
                        admissible: true,
                        recovery_until_ms: None,
                    };
                }
                if matches!(
                    rec.status,
                    SupplyHealthStatus::Cooled | SupplyHealthStatus::Exhausted
                ) {
                    let until = rec.cooled_until_ms.unwrap_or(i64::MAX);
                    soonest_recovery = Some(soonest_recovery.map_or(until, |cur| cur.min(until)));
                }
            }
        }
        UnitHealthEval {
            admissible: !saw_any,
            recovery_until_ms: if saw_any { soonest_recovery } else { None },
        }
    }

    fn evaluate_credential_slot(&self, slot: &str, now_ms: i64) -> UnitHealthEval {
        if let Some(base) = slot.strip_suffix(':') {
            // Query exact `base` separately from the `slot` prefix range because
            // ASCII characters such as `-` and `0`..`9` sort before `:`.
            let exact = self.entries.get(base).into_iter();
            let prefixed = self
                .entries
                .range(slot.to_owned()..)
                .take_while(|(k, _)| k.starts_with(slot))
                .map(|(_, rec)| rec);
            let mut saw_any = false;
            let mut soonest_recovery: Option<i64> = None;
            for rec in exact.chain(prefixed) {
                saw_any = true;
                if rec.is_admissible(now_ms) {
                    return UnitHealthEval {
                        admissible: true,
                        recovery_until_ms: None,
                    };
                }
                if matches!(
                    rec.status,
                    SupplyHealthStatus::Cooled | SupplyHealthStatus::Exhausted
                ) {
                    let until = rec.cooled_until_ms.unwrap_or(i64::MAX);
                    soonest_recovery = Some(soonest_recovery.map_or(until, |cur| cur.min(until)));
                }
            }
            UnitHealthEval {
                admissible: !saw_any,
                recovery_until_ms: if saw_any { soonest_recovery } else { None },
            }
        } else {
            match self.entries.get(slot) {
                None => UnitHealthEval {
                    admissible: true,
                    recovery_until_ms: None,
                },
                Some(rec) if rec.is_admissible(now_ms) => UnitHealthEval {
                    admissible: true,
                    recovery_until_ms: None,
                },
                Some(rec) => UnitHealthEval {
                    admissible: false,
                    recovery_until_ms: matches!(
                        rec.status,
                        SupplyHealthStatus::Cooled | SupplyHealthStatus::Exhausted
                    )
                    .then(|| rec.cooled_until_ms.unwrap_or(i64::MAX)),
                },
            }
        }
    }

    pub fn cooled_until(&self, supply_id: &str, now_ms: i64) -> Option<i64> {
        let rec = self.entries.get(supply_id)?;
        if rec.is_active_incident(now_ms) {
            rec.cooled_until_ms
        } else {
            None
        }
    }

    pub fn record_failure(
        &mut self,
        supply_id: impl Into<String>,
        class: SupplyFailureClass,
        detail: impl Into<String>,
        retry_after_ms: Option<i64>,
        now_ms: i64,
    ) -> SupplyHealthRecord {
        let id = supply_id.into();
        let clean_detail: String = detail.into().chars().take(500).collect();
        let prev_failures = self
            .entries
            .get(&id)
            .map(|e| e.consecutive_failures)
            .unwrap_or(0);
        let prev_success = self.entries.get(&id).and_then(|e| e.last_success_at_ms);
        let consecutive = prev_failures.saturating_add(1);

        let (status, cooled_until_ms) = match class {
            SupplyFailureClass::RateLimited => {
                let delay = retry_after_ms
                    .filter(|d| *d > 0)
                    .unwrap_or_else(|| ladder_delay(&BACKOFF_LADDER_MS, consecutive));
                (
                    SupplyHealthStatus::Cooled,
                    Some(now_ms.saturating_add(delay)),
                )
            }
            SupplyFailureClass::QuotaExhausted => {
                let until = retry_after_ms
                    .filter(|d| *d > 0)
                    .map(|d| now_ms.saturating_add(d))
                    .unwrap_or_else(|| next_utc_midnight_ms(now_ms));
                (SupplyHealthStatus::Exhausted, Some(until))
            }
            SupplyFailureClass::ModelRemoved => (SupplyHealthStatus::Evicted, None),
            SupplyFailureClass::TransportOrProcess | SupplyFailureClass::QualityOrEmpty => {
                let delay = retry_after_ms
                    .filter(|d| *d > 0)
                    .unwrap_or_else(|| ladder_delay(&TRANSPORT_LADDER_MS, consecutive));
                (
                    SupplyHealthStatus::Cooled,
                    Some(now_ms.saturating_add(delay)),
                )
            }
            SupplyFailureClass::AuthOrPolicy => (SupplyHealthStatus::Attention, None),
        };

        let record = SupplyHealthRecord {
            supply_id: id.clone(),
            status,
            failure_class: Some(class),
            detail: (!clean_detail.is_empty()).then_some(clean_detail),
            consecutive_failures: consecutive,
            cooled_until_ms,
            last_failure_at_ms: Some(now_ms),
            last_success_at_ms: prev_success,
            updated_at_ms: now_ms,
        };
        self.entries.insert(id, record.clone());
        self.updated_at_ms = now_ms;
        record
    }

    pub fn record_success(&mut self, supply_id: impl Into<String>, now_ms: i64) {
        let id = supply_id.into();
        let prev_failure = self.entries.get(&id).and_then(|e| e.last_failure_at_ms);
        self.entries.insert(
            id.clone(),
            SupplyHealthRecord {
                supply_id: id,
                status: SupplyHealthStatus::Healthy,
                failure_class: None,
                detail: None,
                consecutive_failures: 0,
                cooled_until_ms: None,
                last_failure_at_ms: prev_failure,
                last_success_at_ms: Some(now_ms),
                updated_at_ms: now_ms,
            },
        );
        self.updated_at_ms = now_ms;
    }

    pub fn reset(&mut self, supply_id: Option<&str>, now_ms: i64) -> usize {
        self.updated_at_ms = now_ms;
        match supply_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(target) => usize::from(self.entries.remove(target).is_some()),
            None => {
                let count = self.entries.len();
                self.entries.clear();
                count
            }
        }
    }

    pub fn active_incidents(&self, now_ms: i64) -> Vec<SupplyHealthRecord> {
        let mut out: Vec<SupplyHealthRecord> = self
            .entries
            .values()
            .filter(|rec| rec.is_active_incident(now_ms))
            .cloned()
            .collect();
        out.sort_by(|a, b| a.supply_id.cmp(&b.supply_id));
        out
    }
}

fn ladder_delay(ladder: &[i64], consecutive_failures: u32) -> i64 {
    let idx = consecutive_failures.saturating_sub(1) as usize;
    ladder[idx.min(ladder.len() - 1)]
}

fn next_utc_midnight_ms(now_ms: i64) -> i64 {
    if now_ms <= 0 {
        return MS_PER_DAY;
    }
    ((now_ms / MS_PER_DAY) + 1) * MS_PER_DAY
}

/// One normalized intelligence supply unit (free CLI model, `:free` API model,
/// local GPU model, expiring subscription, companion API credit, or BYO API).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SupplyUnit {
    pub id: String,
    pub label: String,
    pub provider: String,
    pub tier: SupplyTier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    #[serde(default)]
    pub local_only: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit_cost_usd_per_mtok: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SupplyPlan {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary: Option<SupplyUnit>,
    #[serde(default)]
    pub fallbacks: Vec<SupplyUnit>,
    #[serde(default)]
    pub skipped_unhealthy: Vec<String>,
    pub rationale: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UnitHealthEval {
    admissible: bool,
    recovery_until_ms: Option<i64>,
}

fn unit_credential_providers(unit: &SupplyUnit) -> Vec<String> {
    let id = unit.id.trim();
    if let Some(pid) = id.strip_prefix("provider:") {
        let trimmed = pid.trim();
        return if trimmed.is_empty() {
            Vec::new()
        } else {
            vec![trimmed.to_owned()]
        };
    }
    if let Some(rest) = id.strip_prefix("free_api:") {
        if let Some(mid) = unit
            .model_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Some(pid) = rest
                .strip_suffix(mid)
                .and_then(|s| s.strip_suffix(':'))
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return vec![pid.to_owned()];
            }
        }
        if let Some(cli_rest) = rest.strip_prefix(LOCAL_CLI_PROVIDER_PREFIX) {
            let sub = cli_rest
                .split_once(':')
                .map_or(cli_rest, |(head, _)| head)
                .trim();
            if !sub.is_empty() {
                return vec![format!("{LOCAL_CLI_PROVIDER_PREFIX}{sub}")];
            }
        }
        if let Some((pid, _)) = rest.split_once(':') {
            let trimmed = pid.trim();
            if !trimmed.is_empty() {
                return vec![trimmed.to_owned()];
            }
        }
        return Vec::new();
    }
    if let Some(pid) = id.strip_prefix("sub:") {
        let trimmed = pid.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let mut out = vec![trimmed.to_owned()];
        let lower = trimmed.to_ascii_lowercase();
        if matches!(lower.as_str(), "codex" | "claude" | "kimi") {
            out.push(format!("oauth_{lower}"));
        }
        return out;
    }
    Vec::new()
}

/// Deterministic zero-hyperparameter supply ranking and failover plan builder.
pub fn plan_supply(
    units: &[SupplyUnit],
    work_class: WorkClass,
    strategy: ResourceStrategy,
    exclude_family: Option<&str>,
    ledger: &SupplyHealthLedger,
    now_ms: i64,
) -> SupplyPlan {
    plan_supply_with_credentials(
        units,
        work_class,
        strategy,
        exclude_family,
        ledger,
        None,
        now_ms,
    )
}

/// Like [`plan_supply`], accepting an optional `provider_id -> enabled credential
/// health keys` map so untouched sibling credentials keep a provider unit admissible.
pub fn plan_supply_with_credentials(
    units: &[SupplyUnit],
    work_class: WorkClass,
    strategy: ResourceStrategy,
    exclude_family: Option<&str>,
    ledger: &SupplyHealthLedger,
    known_credentials: Option<&BTreeMap<String, Vec<String>>>,
    now_ms: i64,
) -> SupplyPlan {
    let require_local =
        work_class == WorkClass::LocalPrivate || strategy == ResourceStrategy::LocalPrivate;
    let tier_order = tier_preference_order(work_class, strategy);

    let mut healthy = Vec::new();
    let mut cooled_recovery = Vec::new();
    let mut skipped_unhealthy = Vec::new();

    for unit in units {
        if !unit.enabled {
            continue;
        }
        if require_local && !unit.local_only && unit.tier != SupplyTier::LocalHosted {
            continue;
        }
        let eval = ledger.evaluate_unit_health(unit, known_credentials, now_ms);
        if eval.admissible {
            healthy.push(unit.clone());
        } else {
            skipped_unhealthy.push(unit.id.clone());
            // Keep transient cooled candidates (never evicted or auth-blocked) as last resort
            // so hardware/cooldown observations never refuse work when every route is hot.
            if let Some(until) = eval.recovery_until_ms {
                cooled_recovery.push((until, unit.clone()));
            }
        }
    }

    let exclude_fam = exclude_family
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    healthy.sort_by(|a, b| {
        sort_key(a, &tier_order, work_class, exclude_fam.as_deref()).cmp(&sort_key(
            b,
            &tier_order,
            work_class,
            exclude_fam.as_deref(),
        ))
    });

    if healthy.is_empty() && !cooled_recovery.is_empty() {
        cooled_recovery.sort_by(|(t1, u1), (t2, u2)| t1.cmp(t2).then_with(|| u1.id.cmp(&u2.id)));
        healthy.extend(cooled_recovery.into_iter().map(|(_, u)| u));
    }

    let primary = if healthy.is_empty() {
        None
    } else {
        Some(healthy.remove(0))
    };
    let rationale = match &primary {
        Some(chosen) => format!(
            "Selected {} ({}) for work_class={} under strategy={} with {} fallback(s) ({} unhealthy skipped).",
            chosen.label,
            chosen.tier.as_str(),
            work_class.as_str(),
            strategy.as_str(),
            healthy.len(),
            skipped_unhealthy.len()
        ),
        None if require_local => {
            "No local-hosted model supply satisfies local_private residency.".to_owned()
        }
        None => "No enabled intelligence supply units found.".to_owned(),
    };

    SupplyPlan {
        primary,
        fallbacks: healthy,
        skipped_unhealthy,
        rationale,
    }
}

fn tier_preference_order(work_class: WorkClass, strategy: ResourceStrategy) -> [SupplyTier; 6] {
    if work_class == WorkClass::LocalPrivate || strategy == ResourceStrategy::LocalPrivate {
        return [
            SupplyTier::LocalHosted,
            SupplyTier::Free,
            SupplyTier::ExpiringQuota,
            SupplyTier::Subscription,
            SupplyTier::CompanionCredit,
            SupplyTier::PaidByo,
        ];
    }
    match (work_class, strategy) {
        (WorkClass::BulkFree, _) | (WorkClass::StandardCoding, ResourceStrategy::FreeFirst) => [
            SupplyTier::Free,
            SupplyTier::LocalHosted,
            SupplyTier::ExpiringQuota,
            SupplyTier::CompanionCredit,
            SupplyTier::Subscription,
            SupplyTier::PaidByo,
        ],
        (WorkClass::DeepReasoning, _) | (_, ResourceStrategy::QualityFirst) => [
            SupplyTier::ExpiringQuota,
            SupplyTier::Subscription,
            SupplyTier::CompanionCredit,
            SupplyTier::PaidByo,
            SupplyTier::Free,
            SupplyTier::LocalHosted,
        ],
        (WorkClass::IndependentReview, _) => [
            SupplyTier::ExpiringQuota,
            SupplyTier::Free,
            SupplyTier::Subscription,
            SupplyTier::CompanionCredit,
            SupplyTier::LocalHosted,
            SupplyTier::PaidByo,
        ],
        (WorkClass::StandardCoding, ResourceStrategy::Balanced) => [
            SupplyTier::ExpiringQuota,
            SupplyTier::Free,
            SupplyTier::Subscription,
            SupplyTier::CompanionCredit,
            SupplyTier::LocalHosted,
            SupplyTier::PaidByo,
        ],
        (WorkClass::LocalPrivate, _) | (_, ResourceStrategy::LocalPrivate) => [
            SupplyTier::LocalHosted,
            SupplyTier::Free,
            SupplyTier::ExpiringQuota,
            SupplyTier::Subscription,
            SupplyTier::CompanionCredit,
            SupplyTier::PaidByo,
        ],
    }
}

fn sort_key<'a>(
    unit: &'a SupplyUnit,
    tier_order: &[SupplyTier; 6],
    work_class: WorkClass,
    exclude_family: Option<&str>,
) -> (u8, usize, i64, u64, &'a str) {
    let family_penalty = if work_class == WorkClass::IndependentReview {
        match (exclude_family, unit.family.as_deref()) {
            (Some(ex), Some(fam)) if fam.eq_ignore_ascii_case(ex) => 1u8,
            _ => 0u8,
        }
    } else {
        0u8
    };
    let tier_rank = tier_order
        .iter()
        .position(|t| *t == unit.tier)
        .unwrap_or(tier_order.len());
    // Soonest external reset/expiry wins inside expiring/credit tiers so nothing goes to waste.
    let deadline = unit
        .resets_at_ms
        .into_iter()
        .chain(unit.expires_at_ms)
        .min()
        .unwrap_or(i64::MAX);
    // Exact unit cost in micro-USD/Mtok (cheapest first for equal tier).
    let cost_micro = unit
        .unit_cost_usd_per_mtok
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| (v * 1_000_000.0) as u64)
        .unwrap_or(if unit.tier.is_zero_marginal_cost() {
            0
        } else {
            u64::MAX
        });
    (family_penalty, tier_rank, deadline, cost_micro, &unit.id)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SupplyWaterfallTier {
    pub tier: SupplyTier,
    pub total: usize,
    pub healthy: usize,
    pub cooled: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soonest_reset_at_ms: Option<i64>,
    #[serde(default)]
    pub sources: Vec<String>,
}

/// Build the 6-tier Supply Waterfall summary for the Resource Hub & `resource_brief`.
pub fn build_waterfall(
    units: &[SupplyUnit],
    ledger: &SupplyHealthLedger,
    now_ms: i64,
) -> Vec<SupplyWaterfallTier> {
    build_waterfall_with_credentials(units, ledger, None, now_ms)
}

/// Like [`build_waterfall`], accepting an optional `provider_id -> enabled
/// credential health keys` map so untouched sibling credentials stay admissible.
pub fn build_waterfall_with_credentials(
    units: &[SupplyUnit],
    ledger: &SupplyHealthLedger,
    known_credentials: Option<&BTreeMap<String, Vec<String>>>,
    now_ms: i64,
) -> Vec<SupplyWaterfallTier> {
    let mut out = Vec::with_capacity(SupplyTier::ALL.len());
    for tier in SupplyTier::ALL {
        let mut total = 0usize;
        let mut healthy = 0usize;
        let mut cooled = 0usize;
        let mut soonest_reset_at_ms: Option<i64> = None;
        let mut sources = BTreeSet::new();

        for unit in units.iter().filter(|u| u.enabled && u.tier == tier) {
            total += 1;
            if ledger.is_unit_admissible_with_credentials(unit, known_credentials, now_ms) {
                healthy += 1;
            } else {
                cooled += 1;
            }
            if let Some(deadline) = unit.resets_at_ms.or(unit.expires_at_ms) {
                if deadline > now_ms {
                    soonest_reset_at_ms =
                        Some(soonest_reset_at_ms.map_or(deadline, |cur| cur.min(deadline)));
                }
            }
            sources.insert(unit.provider.clone());
        }

        out.push(SupplyWaterfallTier {
            tier,
            total,
            healthy,
            cooled,
            soonest_reset_at_ms,
            sources: sources.into_iter().collect(),
        });
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceOpportunity {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub detail: String,
    pub tone: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_target: Option<String>,
}

/// External CLI subscription provider prefix, mirroring
/// `tofu_model_routing::subscriptions::LOCAL_CLI_PROVIDER_PREFIX` (kept here
/// without introducing a `tofu-model-routing` dependency).
pub const LOCAL_CLI_PROVIDER_PREFIX: &str = "local_cli:";

/// Authoritative CLI driver whose vendor catalog supplies a per-model `free`
/// flag (OpenCode). No other CLI is classified free from installation, health,
/// vendor CLI quota, model-name suffixes, or zero pricing.
pub const AUTHORITATIVE_FREE_CLI_DRIVER: &str = "opencode_acp";
pub const AUTHORITATIVE_FREE_CLI_SUBSCRIPTION: &str = "opencode";

/// True only for OpenCode's `local_cli:opencode` provider projection.
pub fn is_authoritative_free_cli_provider(provider_id: &str) -> bool {
    provider_id
        .trim()
        .to_ascii_lowercase()
        .strip_prefix(LOCAL_CLI_PROVIDER_PREFIX)
        == Some(AUTHORITATIVE_FREE_CLI_SUBSCRIPTION)
}

/// True only when `driver` has an authoritative per-model free marker (OpenCode).
pub fn driver_has_authoritative_free_models(driver: &str) -> bool {
    driver
        .trim()
        .eq_ignore_ascii_case(AUTHORITATIVE_FREE_CLI_DRIVER)
}

/// True only when `model_id` appears in OpenCode's authoritative free-model
/// list recorded from vendor cost evidence. Unmarked, unknown, subscription,
/// or non-OpenCode models are never free.
pub fn is_authoritative_free_cli_model(
    driver: &str,
    model_id: &str,
    authoritative_free_models: &[String],
) -> bool {
    let trimmed = model_id.trim();
    driver_has_authoritative_free_models(driver)
        && !trimmed.is_empty()
        && authoritative_free_models
            .iter()
            .any(|candidate| candidate.trim() == trimmed)
}

/// Detect whether a non-CLI model offering is zero-marginal-cost (`:free`,
/// `$0`, or known free tier). External CLI providers (`local_cli:*`) are
/// deliberately excluded: only OpenCode's explicit per-model free marker can
/// classify a CLI model as free (see [`is_authoritative_free_cli_model`]).
pub fn is_zero_cost_offering(
    provider_id: &str,
    model_id: &str,
    input_price: Option<f64>,
    output_price: Option<f64>,
) -> bool {
    let pid = provider_id.trim().to_ascii_lowercase();
    let mid = model_id.trim().to_ascii_lowercase();
    if pid.starts_with(LOCAL_CLI_PROVIDER_PREFIX) {
        return false;
    }
    if mid.ends_with(":free") || mid.ends_with("-free") || mid.contains("/free:") {
        return true;
    }
    if pid == "glm"
        && matches!(
            mid.as_str(),
            "glm-4-flash" | "glm-4.5-flash" | "glm-4-flash-250414"
        )
    {
        return true;
    }
    if let (Some(inp), Some(out)) = (input_price, output_price) {
        if inp.is_finite() && out.is_finite() && inp == 0.0 && out == 0.0 {
            return true;
        }
    }
    false
}

/// Detect whether a provider runs locally on Home or a paired node (zero egress + zero marginal cost).
///
/// External CLI subscriptions (`local_cli:*`) are explicitly excluded even though
/// their prefix starts with `local_`, because they invoke remote cloud accounts
/// through a local CLI binary rather than local zero-egress inference.
pub fn is_local_hosted_provider(provider_id: &str, base_url: Option<&str>) -> bool {
    let pid = provider_id.trim().to_ascii_lowercase();
    if pid.starts_with(LOCAL_CLI_PROVIDER_PREFIX) {
        return false;
    }
    if matches!(
        pid.as_str(),
        "local_serve" | "ollama" | "vllm" | "lmstudio" | "llama_cpp" | "local"
    ) || pid.starts_with("local_")
        || pid.starts_with("ollama_")
        || pid.starts_with("auto_vllm")
        || pid.starts_with("auto_ollama")
        || pid.starts_with("auto_lmstudio")
        || pid.starts_with("auto_llama")
    {
        return true;
    }
    if let Some(url) = base_url.map(|u| u.trim().to_ascii_lowercase()) {
        if url.starts_with("http://127.0.0.1")
            || url.starts_with("http://localhost")
            || url.starts_with("http://[::1]")
            || url.starts_with("http://192.168.")
            || url.starts_with("http://10.")
        {
            return true;
        }
    }
    false
}

/// Provider role returned by the caller-supplied classifier in
/// [`project_routing_provider_supply`] (keeps `tofu-resource-fabric` free of a
/// `tofu-model-routing` dependency edge).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutingProviderKind {
    SubscriptionPrimary,
    SubscriptionApiCredit,
    Standalone,
}

/// Normalized, secret-free supply projection for one enabled provider row in a
/// `tofu.model-routing/v2` (or legacy map-shaped) document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedProviderSupply {
    pub provider_id: String,
    pub label: String,
    pub base_url: Option<String>,
    pub total_model_count: usize,
    /// Enabled, non-stale offering model IDs for this provider (deduplicated,
    /// offering order) so local-hosted provider units can carry a concrete
    /// native model instead of being dropped by model-id filters.
    pub model_ids: Vec<String>,
    pub free_models: Vec<String>,
    pub kind: RoutingProviderKind,
    pub linked_subscription: Option<String>,
    pub is_local_cli: bool,
    pub is_local_hosted: bool,
    pub runtime: &'static str,
    pub credential_health_keys: Vec<String>,
}

fn resolve_routing_row_provider_id<'a>(
    access_to_provider: &BTreeMap<&'a str, &'a str>,
    row: &'a Value,
) -> Option<&'a str> {
    if let Some(access_id) = row
        .get("provider_access_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return access_to_provider.get(access_id).copied();
    }
    row.get("provider_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Single shared `tofu.model-routing/v2` -> provider-supply projection used by
/// both `tofu-core-rs` (`resource_brief`) and `tofu-front-host` (`snapshot_supply`).
///
/// Joins `connections`, `offerings`, and `credentials` through enabled
/// `provider_accesses` (falling back to legacy `provider_id` only when
/// `provider_access_id` is absent), skips disabled and `stale: true` offerings,
/// emits every zero-cost model without truncation, classifies lowercased
/// provider IDs, and tags `local_cli:*` providers with `runtime = "local_cli"`.
pub fn project_routing_provider_supply(
    authority_or_doc: &Value,
    mut classify: impl FnMut(&str) -> (RoutingProviderKind, Option<String>),
) -> Vec<ProjectedProviderSupply> {
    let doc = authority_or_doc.get("document").unwrap_or(authority_or_doc);

    let mut access_to_provider: BTreeMap<&str, &str> = BTreeMap::new();
    if let Some(accesses) = doc.get("provider_accesses").and_then(Value::as_array) {
        for access in accesses {
            if access.get("enabled").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            if let (Some(aid), Some(pid)) = (
                access
                    .get("provider_access_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
                access
                    .get("provider_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
            ) {
                access_to_provider.insert(aid, pid);
            }
        }
    }

    let mut provider_urls: BTreeMap<String, String> = BTreeMap::new();
    if let Some(conns) = doc.get("connections").and_then(Value::as_array) {
        for conn in conns {
            if conn.get("enabled").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            if let (Some(pid), Some(url)) = (
                resolve_routing_row_provider_id(&access_to_provider, conn),
                conn.get("base_url")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
            ) {
                provider_urls
                    .entry(pid.to_owned())
                    .or_insert_with(|| url.to_owned());
            }
        }
    }

    let mut total_offerings_by_provider: BTreeMap<String, usize> = BTreeMap::new();
    let mut model_ids_by_provider: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut seen_models_by_provider: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut free_offerings_by_provider: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut seen_free_by_provider: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    if let Some(offerings) = doc.get("offerings").and_then(Value::as_array) {
        for off in offerings {
            if off.get("enabled").and_then(Value::as_bool) == Some(false)
                || off.get("stale").and_then(Value::as_bool) == Some(true)
            {
                continue;
            }
            let Some(pid) = resolve_routing_row_provider_id(&access_to_provider, off) else {
                continue;
            };
            let mid = off
                .get("model")
                .and_then(|m| m.get("model_id").and_then(Value::as_str))
                .or_else(|| off.get("wire_model_id").and_then(Value::as_str))
                .map(str::trim)
                .unwrap_or_default();
            if mid.is_empty() {
                continue;
            }
            *total_offerings_by_provider
                .entry(pid.to_owned())
                .or_insert(0) += 1;
            if seen_models_by_provider
                .entry(pid.to_owned())
                .or_default()
                .insert(mid.to_owned())
            {
                model_ids_by_provider
                    .entry(pid.to_owned())
                    .or_default()
                    .push(mid.to_owned());
            }
            let inp = off
                .get("pricing")
                .and_then(|p| p.get("input_per_million").and_then(Value::as_f64));
            let out = off
                .get("pricing")
                .and_then(|p| p.get("output_per_million").and_then(Value::as_f64));
            let pid_lower = pid.to_ascii_lowercase();
            let explicitly_free = off.get("free_tier").and_then(Value::as_bool) == Some(true)
                || off.get("service_tier").and_then(Value::as_str) == Some("free");
            let free = if pid_lower.starts_with(LOCAL_CLI_PROVIDER_PREFIX) {
                is_authoritative_free_cli_provider(pid) && explicitly_free
            } else {
                is_zero_cost_offering(pid, mid, inp, out)
            };
            if free
                && seen_free_by_provider
                    .entry(pid.to_owned())
                    .or_default()
                    .insert(mid.to_owned())
            {
                free_offerings_by_provider
                    .entry(pid.to_owned())
                    .or_default()
                    .push(mid.to_owned());
            }
        }
    }

    let mut sub_accounts_by_provider: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if let Some(accounts) = doc.get("subscription_accounts").and_then(Value::as_array) {
        for acct in accounts {
            if acct.get("enabled").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            let Some(prov) = acct
                .get("provider")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Some(acct_id) = acct
                .get("account_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let list = sub_accounts_by_provider
                .entry(prov.to_ascii_lowercase())
                .or_default();
            if !list.iter().any(|existing| existing == acct_id) {
                list.push(acct_id.to_owned());
            }
        }
    }

    let mut credentials_by_provider: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if let Some(credentials) = doc.get("credentials").and_then(Value::as_array) {
        for cred in credentials {
            if cred.get("enabled").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            let Some(pid) = resolve_routing_row_provider_id(&access_to_provider, cred) else {
                continue;
            };
            let Some(cid) = cred
                .get("credential_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let kind = cred
                .get("kind")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let list = credentials_by_provider.entry(pid.to_owned()).or_default();
            let mut push_unique = |key: String| {
                if !list.iter().any(|existing| existing == &key) {
                    list.push(key);
                }
            };
            if kind == "oauth" {
                let sub_key = pid
                    .strip_prefix("oauth_")
                    .unwrap_or(pid)
                    .to_ascii_lowercase();
                if let Some(accts) = sub_accounts_by_provider
                    .get(&sub_key)
                    .filter(|a| !a.is_empty())
                {
                    for acct_id in accts {
                        push_unique(SupplyHealthLedger::credential_supply_id(pid, cid, acct_id));
                    }
                } else {
                    push_unique(SupplyHealthLedger::credential_supply_id(pid, cid, ""));
                }
            } else {
                push_unique(SupplyHealthLedger::credential_supply_id(pid, cid, ""));
            }
        }
    }

    let mut raw_providers: Vec<(&str, &Value)> = Vec::new();
    match doc.get("providers") {
        Some(Value::Array(arr)) => {
            for row in arr {
                if let Some(pid) = row
                    .get("provider_id")
                    .or_else(|| row.get("id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    raw_providers.push((pid, row));
                }
            }
        }
        Some(Value::Object(map)) => {
            for (pid, row) in map {
                let trimmed = pid.trim();
                if !trimmed.is_empty() && row.is_object() {
                    raw_providers.push((trimmed, row));
                }
            }
        }
        _ => {}
    }

    let mut seen_providers = BTreeSet::new();
    let mut out = Vec::with_capacity(raw_providers.len());
    for (pid, row) in raw_providers {
        if row.get("enabled").and_then(Value::as_bool) == Some(false)
            || !seen_providers.insert(pid.to_owned())
        {
            continue;
        }
        let label = row
            .get("name")
            .or_else(|| row.get("display_name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(pid)
            .to_owned();
        let base_url = provider_urls.get(pid).cloned().or_else(|| {
            row.get("base_url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        });
        let total_model_count = row
            .get("models")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or_else(|| total_offerings_by_provider.get(pid).copied().unwrap_or(0));
        let model_ids = model_ids_by_provider.remove(pid).unwrap_or_default();
        let free_models = free_offerings_by_provider.remove(pid).unwrap_or_default();
        let credential_health_keys = credentials_by_provider.remove(pid).unwrap_or_default();
        let pid_lower = pid.to_ascii_lowercase();
        let is_local_cli = pid_lower.starts_with(LOCAL_CLI_PROVIDER_PREFIX);
        let (kind, linked_subscription) = classify(&pid_lower);
        let is_local_hosted = !is_local_cli && is_local_hosted_provider(pid, base_url.as_deref());
        let runtime = if is_local_cli {
            "local_cli"
        } else {
            "tofu_native"
        };
        out.push(ProjectedProviderSupply {
            provider_id: pid.to_owned(),
            label,
            base_url,
            total_model_count,
            model_ids,
            free_models,
            kind,
            linked_subscription,
            is_local_cli,
            is_local_hosted,
            runtime,
            credential_health_keys,
        });
    }
    out
}

/// Well-known free-tier API provider IDs supported in ToFu's provider catalogue
/// and free-quota discovery surfaces.
pub const FREE_TIER_PROVIDER_IDS: &[&str] = &[
    "openrouter",
    "gemini",
    "groq",
    "cerebras",
    "sambanova",
    "nvidia",
    "siliconflow",
    "modelscope",
    "huggingface",
    "mistral",
    "glm",
    "cloudflare",
    "ovhcloud",
];

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(id: &str, tier: SupplyTier) -> SupplyUnit {
        SupplyUnit {
            id: id.into(),
            label: id.into(),
            provider: id.into(),
            tier,
            runtime: None,
            model_id: Some(id.into()),
            family: None,
            local_only: tier == SupplyTier::LocalHosted,
            enabled: true,
            resets_at_ms: None,
            expires_at_ms: None,
            used_percent: None,
            unit_cost_usd_per_mtok: None,
        }
    }

    #[test]
    fn free_first_ranks_free_then_local_then_soonest_expiring_then_credit_then_byo() {
        let now = 1_000_000;
        let mut exp_late = unit("sub-late", SupplyTier::ExpiringQuota);
        exp_late.resets_at_ms = Some(now + 7_200_000);
        let mut exp_soon = unit("sub-soon", SupplyTier::ExpiringQuota);
        exp_soon.resets_at_ms = Some(now + 1_800_000);
        let units = vec![
            unit("byo", SupplyTier::PaidByo),
            exp_late,
            unit("credit", SupplyTier::CompanionCredit),
            exp_soon,
            unit("local-4090", SupplyTier::LocalHosted),
            unit("opencode-free", SupplyTier::Free),
        ];
        let plan = plan_supply(
            &units,
            WorkClass::BulkFree,
            ResourceStrategy::FreeFirst,
            None,
            &SupplyHealthLedger::default(),
            now,
        );
        let ordered: Vec<&str> = plan
            .primary
            .iter()
            .chain(plan.fallbacks.iter())
            .map(|u| u.id.as_str())
            .collect();
        assert_eq!(
            ordered,
            vec![
                "opencode-free",
                "local-4090",
                "sub-soon",
                "sub-late",
                "credit",
                "byo"
            ]
        );
    }

    #[test]
    fn circuit_breaker_rotates_around_failed_free_model_and_recovers_after_cooldown_or_success() {
        let now = 1_700_000_000_000;
        let mut ledger = SupplyHealthLedger::default();
        let rec = ledger.record_failure(
            "opencode:model-a",
            SupplyFailureClass::RateLimited,
            "429 Too Many Requests",
            None,
            now,
        );
        assert_eq!(rec.status, SupplyHealthStatus::Cooled);
        assert_eq!(rec.cooled_until_ms, Some(now + 5_000));
        assert!(!ledger.is_admissible("opencode:model-a", now + 1_000));
        assert!(ledger.is_admissible("opencode:model-a", now + 5_000));

        let units = vec![
            unit("opencode:model-a", SupplyTier::Free),
            unit("opencode:model-b", SupplyTier::Free),
            unit("codex", SupplyTier::Subscription),
        ];
        let plan = plan_supply(
            &units,
            WorkClass::BulkFree,
            ResourceStrategy::FreeFirst,
            None,
            &ledger,
            now + 1_000,
        );
        assert_eq!(plan.primary.as_ref().unwrap().id, "opencode:model-b");
        assert_eq!(plan.fallbacks[0].id, "codex");
        assert_eq!(plan.skipped_unhealthy, vec!["opencode:model-a"]);

        ledger.record_success("opencode:model-a", now + 5_100);
        assert!(ledger.is_admissible("opencode:model-a", now + 5_100));
        assert_eq!(ledger.entries["opencode:model-a"].consecutive_failures, 0);
    }

    #[test]
    fn local_private_strictly_excludes_external_free_or_paid_models() {
        let units = vec![
            unit("opencode-free", SupplyTier::Free),
            unit("byo", SupplyTier::PaidByo),
            unit("ollama-qwen", SupplyTier::LocalHosted),
        ];
        let plan = plan_supply(
            &units,
            WorkClass::LocalPrivate,
            ResourceStrategy::FreeFirst,
            None,
            &SupplyHealthLedger::default(),
            1_000,
        );
        assert_eq!(plan.primary.as_ref().unwrap().id, "ollama-qwen");
        assert!(plan.fallbacks.is_empty());
    }

    #[test]
    fn independent_review_prefers_different_model_family() {
        let mut same = unit("sub-claude", SupplyTier::Subscription);
        same.family = Some("anthropic".into());
        let mut diff = unit("sub-codex", SupplyTier::Subscription);
        diff.family = Some("openai".into());
        let plan = plan_supply(
            &[same, diff],
            WorkClass::IndependentReview,
            ResourceStrategy::Balanced,
            Some("anthropic"),
            &SupplyHealthLedger::default(),
            1_000,
        );
        assert_eq!(plan.primary.as_ref().unwrap().id, "sub-codex");
    }

    #[test]
    fn failure_classification_separates_auth_quota_rate_limit_and_removal() {
        assert_eq!(
            classify_supply_failure("external_runtime_model_unavailable", "not in catalog", None),
            SupplyFailureClass::ModelRemoved
        );
        assert_eq!(
            classify_supply_failure("err", "HTTP 429 rate limit exceeded", Some(429)),
            SupplyFailureClass::RateLimited
        );
        assert_eq!(
            classify_supply_failure("err", "insufficient_quota", Some(402)),
            SupplyFailureClass::QuotaExhausted
        );
        assert_eq!(
            classify_supply_failure("external_runtime_admission_required", "denied", None),
            SupplyFailureClass::AuthOrPolicy
        );
        assert_eq!(
            classify_supply_failure(
                "go_limit_exceeded",
                "OpenCode Go 用量已达上限（预计 4 天 16 小时后重置）。",
                None,
            ),
            SupplyFailureClass::QuotaExhausted
        );
        assert_eq!(
            classify_supply_failure(
                "budget_limit_exceeded",
                "OpenCode Console 预算已用完。",
                None
            ),
            SupplyFailureClass::QuotaExhausted
        );
        assert_eq!(
            classify_supply_failure("free_limit_exceeded", "OpenCode 免费额度已用完。", None),
            SupplyFailureClass::QuotaExhausted
        );
        assert_eq!(
            classify_supply_failure("opencode_login_required", "本机登录已失效。", None),
            SupplyFailureClass::AuthOrPolicy
        );
        assert!(!SupplyFailureClass::AuthOrPolicy.allows_automatic_failover());
        assert!(SupplyFailureClass::RateLimited.allows_automatic_failover());
    }

    #[test]
    fn http_429_with_insufficient_quota_classifies_as_quota_exhausted_not_rate_limited() {
        let bailian_body = r#"{"error":{"message":"Your token-plan 1-month quota has been exhausted. The quota will reset at 12-24 16:00:00 UTC.","type":"insufficient_quota","code":"insufficient_quota"}}"#;
        assert_eq!(
            classify_supply_failure("insufficient_quota", bailian_body, Some(429)),
            SupplyFailureClass::QuotaExhausted
        );
        assert_eq!(
            classify_supply_failure("ratelimit", bailian_body, Some(429)),
            SupplyFailureClass::QuotaExhausted
        );
        let spend_rate = r#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"You exceeded your spend-based rate limit. Your spending rate has exceeded the allowed limit for your account's billing history and tier. Please reduce the rate of your requests or wait before retrying."}}]"#;
        assert_eq!(
            classify_supply_failure("err", spend_rate, Some(429)),
            SupplyFailureClass::RateLimited
        );
        let rpm_quota =
            "Quota exceeded for quota metric 'Generate Content API requests per minute'";
        assert_eq!(
            classify_supply_failure("err", rpm_quota, Some(429)),
            SupplyFailureClass::RateLimited
        );
        let temp_spend_cap = "Your project is temporarily rate-limited to prevent exceeding its monthly spending cap. Please raise your project spend cap or wait before retrying.";
        assert_eq!(
            classify_supply_failure("err", temp_spend_cap, Some(429)),
            SupplyFailureClass::RateLimited
        );
        assert_eq!(
            classify_supply_failure("err", temp_spend_cap, None),
            SupplyFailureClass::RateLimited
        );
        let temp_usage_limit = "Your project is temporarily rate-limited to prevent exceeding its monthly usage limit. Please wait before retrying.";
        assert_eq!(
            classify_supply_failure("err", temp_usage_limit, Some(429)),
            SupplyFailureClass::RateLimited
        );
    }

    #[test]
    fn quota_exhausted_exact_reset_timestamp_circuits_until_exact_reset_time() {
        let mut ledger = SupplyHealthLedger::default();
        let now_ms: i64 = 1_797_316_800_000; // 2026-12-15T06:40:00Z
        let reset_at_ms: i64 = 1_798_128_000_000; // 2026-12-24T16:00:00Z
        let rec = ledger.record_quota_exhausted_until(
            "cred:bailian_token_plan:cred-1",
            "token-plan 1-month quota exhausted",
            Some(reset_at_ms),
            now_ms,
        );
        assert_eq!(rec.status, SupplyHealthStatus::Exhausted);
        assert_eq!(rec.cooled_until_ms, Some(reset_at_ms));
        assert!(!ledger.is_admissible("cred:bailian_token_plan:cred-1", now_ms + 3_600_000));
        assert!(!ledger.is_admissible("cred:bailian_token_plan:cred-1", reset_at_ms - 1));
        assert!(ledger.is_admissible("cred:bailian_token_plan:cred-1", reset_at_ms));
    }

    #[test]
    fn is_local_hosted_provider_excludes_local_cli_subscriptions() {
        assert!(!is_local_hosted_provider("local_cli:antigravity", None));
        assert!(!is_local_hosted_provider("local_cli:opencode", None));
        assert!(!is_local_hosted_provider(" local_cli:antigravity ", None));
        assert!(!is_local_hosted_provider(
            "LOCAL_CLI:Antigravity",
            Some("http://127.0.0.1:8080"),
        ));
        assert!(is_local_hosted_provider("local_ollama", None));
        assert!(is_local_hosted_provider("ollama", None));
        assert!(is_local_hosted_provider(
            "custom_node",
            Some("http://127.0.0.1:11434"),
        ));
        assert!(!is_local_hosted_provider(
            "openrouter",
            Some("https://openrouter.ai/api/v1"),
        ));
        assert!(is_zero_cost_offering("glm", "glm-4-flash", None, None));
        assert!(is_zero_cost_offering("glm", "glm-4.5-flash", None, None));
        assert!(!is_zero_cost_offering("glm", "glm-5.3", None, None));
        for expected in ["mistral", "glm", "cloudflare", "ovhcloud", "modelscope"] {
            assert!(
                FREE_TIER_PROVIDER_IDS.contains(&expected),
                "missing free provider {expected}"
            );
        }
    }

    #[test]
    fn plan_and_waterfall_respect_credential_scoped_exhaustion_and_sibling_health() {
        let now = 1_800_000_000_000i64;
        let mut ledger = SupplyHealthLedger::default();
        ledger.record_quota_exhausted_until(
            SupplyHealthLedger::credential_supply_id("bailian_token_plan", "cred-1", "oa_1"),
            "token-plan exhausted",
            Some(now + 60_000),
            now,
        );
        ledger.record_quota_exhausted_until(
            SupplyHealthLedger::credential_supply_id("openrouter", "cred-or-1", ""),
            "free quota exhausted",
            Some(now + 60_000),
            now,
        );
        ledger.record_quota_exhausted_until(
            SupplyHealthLedger::credential_supply_id("local_cli:antigravity", "cred-ag", ""),
            "antigravity exhausted",
            Some(now + 60_000),
            now,
        );
        ledger.record_quota_exhausted_until(
            SupplyHealthLedger::credential_supply_id("openai_proxy", "cred-px", ""),
            "proxy exhausted",
            Some(now + 60_000),
            now,
        );
        ledger.record_quota_exhausted_until(
            SupplyHealthLedger::credential_supply_id("oauth_codex", "cred-shared", "acct-a"),
            "codex acct-a exhausted",
            Some(now + 60_000),
            now,
        );

        let mut free_or = unit("free_api:openrouter:m1:free", SupplyTier::Free);
        free_or.model_id = Some("m1:free".into());
        let mut free_ag = unit("free_api:local_cli:antigravity:g:free", SupplyTier::Free);
        free_ag.model_id = Some("g:free".into());
        let units = vec![
            unit("provider:bailian_token_plan", SupplyTier::Subscription),
            unit("provider:local_cli:antigravity", SupplyTier::Subscription),
            unit("provider:local_cli:opencode", SupplyTier::Subscription),
            unit("sub:codex", SupplyTier::Subscription),
            unit("provider:openai", SupplyTier::PaidByo),
            free_or.clone(),
            free_ag.clone(),
        ];

        // While now_ms < cooled_until_ms, exhausted cred:* units are skipped & counted as cooled.
        let plan = plan_supply(
            &units,
            WorkClass::BulkFree,
            ResourceStrategy::FreeFirst,
            None,
            &ledger,
            now + 1_000,
        );
        assert!(plan
            .skipped_unhealthy
            .contains(&"provider:bailian_token_plan".to_owned()));
        assert!(plan
            .skipped_unhealthy
            .contains(&"free_api:openrouter:m1:free".to_owned()));
        assert!(plan
            .skipped_unhealthy
            .contains(&"provider:local_cli:antigravity".to_owned()));
        assert!(plan
            .skipped_unhealthy
            .contains(&"free_api:local_cli:antigravity:g:free".to_owned()));
        assert!(plan.skipped_unhealthy.contains(&"sub:codex".to_owned()));
        // Distinct prefixes (`local_cli:opencode`, `openai` vs `openai_proxy`) stay healthy.
        assert!(!plan
            .skipped_unhealthy
            .contains(&"provider:local_cli:opencode".to_owned()));
        assert!(!plan
            .skipped_unhealthy
            .contains(&"provider:openai".to_owned()));
        assert_eq!(
            plan.primary.as_ref().map(|u| u.id.as_str()),
            Some("provider:local_cli:opencode")
        );

        let wf = build_waterfall(&units, &ledger, now + 1_000);
        let free_tier = wf.iter().find(|t| t.tier == SupplyTier::Free).unwrap();
        assert_eq!(
            (free_tier.total, free_tier.healthy, free_tier.cooled),
            (2, 0, 2)
        );
        let sub_tier = wf
            .iter()
            .find(|t| t.tier == SupplyTier::Subscription)
            .unwrap();
        assert_eq!(
            (sub_tier.total, sub_tier.healthy, sub_tier.cooled),
            (4, 1, 3)
        );
        let byo_tier = wf.iter().find(|t| t.tier == SupplyTier::PaidByo).unwrap();
        assert_eq!(
            (byo_tier.total, byo_tier.healthy, byo_tier.cooled),
            (1, 1, 0)
        );

        // Once now_ms >= cooled_until_ms, units recover in both plan_supply and build_waterfall.
        let plan_recovered = plan_supply(
            &units,
            WorkClass::BulkFree,
            ResourceStrategy::FreeFirst,
            None,
            &ledger,
            now + 60_000,
        );
        assert!(plan_recovered.skipped_unhealthy.is_empty());
        let wf_recovered = build_waterfall(&units, &ledger, now + 60_000);
        let free_rec = wf_recovered
            .iter()
            .find(|t| t.tier == SupplyTier::Free)
            .unwrap();
        assert_eq!(
            (free_rec.total, free_rec.healthy, free_rec.cooled),
            (2, 2, 0)
        );

        // A healthy sibling credential/account keeps the unit admissible while another is exhausted.
        ledger.record_success(
            SupplyHealthLedger::credential_supply_id("openrouter", "cred-or-2", ""),
            now + 500,
        );
        ledger.record_success(
            SupplyHealthLedger::credential_supply_id("oauth_codex", "cred-shared", "acct-b"),
            now + 500,
        );
        let plan_sibling = plan_supply(
            &units,
            WorkClass::BulkFree,
            ResourceStrategy::FreeFirst,
            None,
            &ledger,
            now + 1_000,
        );
        assert!(!plan_sibling
            .skipped_unhealthy
            .contains(&"free_api:openrouter:m1:free".to_owned()));
        assert!(!plan_sibling
            .skipped_unhealthy
            .contains(&"sub:codex".to_owned()));
        assert_eq!(
            plan_sibling.primary.as_ref().map(|u| u.id.as_str()),
            Some("free_api:openrouter:m1:free")
        );

        // Once the sibling credential is also exhausted, the unit is cooled again,
        // and when every enabled unit is exhausted, soonest-recovering cred wins last-resort recovery.
        ledger.record_quota_exhausted_until(
            SupplyHealthLedger::credential_supply_id("openrouter", "cred-or-2", ""),
            "also exhausted",
            Some(now + 120_000),
            now + 1_000,
        );
        ledger.record_quota_exhausted_until(
            SupplyHealthLedger::credential_supply_id("openai", "cred-oa", ""),
            "openai exhausted soon",
            Some(now + 20_000),
            now + 1_000,
        );
        let only_two = vec![free_or, unit("provider:openai", SupplyTier::PaidByo)];
        let plan_all_hot = plan_supply(
            &only_two,
            WorkClass::BulkFree,
            ResourceStrategy::FreeFirst,
            None,
            &ledger,
            now + 1_000,
        );
        assert_eq!(plan_all_hot.skipped_unhealthy.len(), 2);
        assert_eq!(
            plan_all_hot.primary.as_ref().map(|u| u.id.as_str()),
            Some("provider:openai")
        );
    }

    #[test]
    fn with_credentials_keeps_untouched_sibling_admissible_and_separates_prefixes() {
        let now = 1_800_000_000_000i64;
        let doc = serde_json::json!({
            "providers": [
                {"provider_id": "openrouter", "name": "OpenRouter", "enabled": true},
                {"provider_id": "oauth_codex", "name": "Codex", "enabled": true},
                {"provider_id": "bailian_token_plan", "name": "Bailian", "enabled": true},
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-or", "provider_id": "openrouter", "enabled": true},
                {"provider_access_id": "pa-cx", "provider_id": "oauth_codex", "enabled": true},
                {"provider_access_id": "pa-bl", "provider_id": "bailian_token_plan", "enabled": true},
            ],
            "credentials": [
                {"credential_id": "c1", "provider_access_id": "pa-or", "kind": "api_key", "enabled": true},
                {"credential_id": "c10", "provider_access_id": "pa-or", "kind": "api_key", "enabled": true},
                {"credential_id": "c-disabled", "provider_access_id": "pa-or", "kind": "api_key", "enabled": false},
                {"credential_id": "cx-shared", "provider_access_id": "pa-cx", "kind": "oauth", "enabled": true},
                {"credential_id": "bl-1", "provider_access_id": "pa-bl", "kind": "api_key", "enabled": true},
            ],
            "subscription_accounts": [
                {"provider": "codex", "account_id": "acct-a"},
                {"provider": "codex", "account_id": "acct-b"},
            ],
        });
        let projected =
            project_routing_provider_supply(&doc, |_| (RoutingProviderKind::Standalone, None));
        let known: BTreeMap<String, Vec<String>> = projected
            .into_iter()
            .map(|p| (p.provider_id, p.credential_health_keys))
            .collect();
        assert_eq!(
            known["openrouter"],
            vec!["cred:openrouter:c1:", "cred:openrouter:c10:"]
        );
        assert_eq!(
            known["oauth_codex"],
            vec![
                "cred:oauth_codex:cx-shared:acct-a",
                "cred:oauth_codex:cx-shared:acct-b",
            ]
        );

        let mut ledger = SupplyHealthLedger::default();
        // Record c10 as healthy (sorts before `c1:` in ASCII because '0' < ':') and exhaust c1.
        ledger.record_success("cred:openrouter:c10:", now);
        ledger.record_quota_exhausted_until(
            "cred:openrouter:c1:oa_hash",
            "exhausted",
            Some(now + 60_000),
            now,
        );
        // Only acct-a exhausted; acct-b is untouched (absent from ledger).
        ledger.record_quota_exhausted_until(
            "cred:oauth_codex:cx-shared:acct-a",
            "exhausted",
            Some(now + 60_000),
            now,
        );
        // Legacy 3-segment entry without trailing colon still matches bl-1.
        ledger.record_quota_exhausted_until(
            "cred:bailian_token_plan:bl-1",
            "exhausted",
            Some(now + 60_000),
            now,
        );

        let units = vec![
            unit("provider:openrouter", SupplyTier::PaidByo),
            unit("sub:codex", SupplyTier::Subscription),
            unit("provider:bailian_token_plan", SupplyTier::Subscription),
        ];
        let wf = build_waterfall_with_credentials(&units, &ledger, Some(&known), now + 1_000);
        let byo = wf.iter().find(|t| t.tier == SupplyTier::PaidByo).unwrap();
        assert_eq!((byo.total, byo.healthy, byo.cooled), (1, 1, 0));
        let sub = wf
            .iter()
            .find(|t| t.tier == SupplyTier::Subscription)
            .unwrap();
        assert_eq!((sub.total, sub.healthy, sub.cooled), (2, 1, 1));

        // Exhaust c10 too: openrouter now cools (and `c1` vs `c10` range scan didn't stop early).
        ledger.record_quota_exhausted_until(
            "cred:openrouter:c10:",
            "exhausted",
            Some(now + 60_000),
            now,
        );
        let wf2 = build_waterfall_with_credentials(&units, &ledger, Some(&known), now + 1_000);
        let byo2 = wf2.iter().find(|t| t.tier == SupplyTier::PaidByo).unwrap();
        assert_eq!((byo2.total, byo2.healthy, byo2.cooled), (1, 0, 1));
    }

    #[test]
    fn parse_credential_supply_id_handles_local_cli_standard_and_malformed_inputs() {
        assert_eq!(
            SupplyHealthLedger::parse_credential_supply_id("cred:local_cli:antigravity:c1:a1"),
            Some(("local_cli:antigravity", "c1", "a1"))
        );
        assert_eq!(
            SupplyHealthLedger::parse_credential_supply_id("cred:local_cli:opencode:c1:"),
            Some(("local_cli:opencode", "c1", ""))
        );
        assert_eq!(
            SupplyHealthLedger::parse_credential_supply_id("cred:local_cli:opencode:c1"),
            Some(("local_cli:opencode", "c1", ""))
        );
        assert_eq!(
            SupplyHealthLedger::parse_credential_supply_id(
                "cred:local_cli:antigravity:c1:acct:with:colon"
            ),
            Some(("local_cli:antigravity", "c1", "acct:with:colon"))
        );
        assert_eq!(
            SupplyHealthLedger::parse_credential_supply_id("cred:openai:c2:a2"),
            Some(("openai", "c2", "a2"))
        );
        assert_eq!(
            SupplyHealthLedger::parse_credential_supply_id("cred:openai:c2:"),
            Some(("openai", "c2", ""))
        );
        assert_eq!(
            SupplyHealthLedger::parse_credential_supply_id("cred:openai:c2"),
            Some(("openai", "c2", ""))
        );
        assert_eq!(
            SupplyHealthLedger::parse_credential_supply_id(
                "cred:bailian_token_plan:cred-tp:bailian_token_plan:cred-tp"
            ),
            Some((
                "bailian_token_plan",
                "cred-tp",
                "bailian_token_plan:cred-tp"
            ))
        );
        for (provider, cred_id, acct_id) in [
            ("local_cli:antigravity", "c1", "a1"),
            ("local_cli:opencode", "c1", ""),
            ("openai", "c2", "a2"),
            ("oauth_codex", "shared", "acct-1"),
        ] {
            let formatted = SupplyHealthLedger::credential_supply_id(provider, cred_id, acct_id);
            assert_eq!(
                SupplyHealthLedger::parse_credential_supply_id(&formatted),
                Some((provider, cred_id, acct_id)),
                "round-trip failed for {formatted}"
            );
        }
        for malformed in [
            "",
            "cred",
            "cred:",
            "cred:openai",
            "cred::c1:a1",
            "cred:local_cli:",
            "cred:local_cli:antigravity",
            "cred:local_cli::c1:a1",
            "provider:openai:c2:a2",
            "openai:c2:a2",
        ] {
            assert_eq!(
                SupplyHealthLedger::parse_credential_supply_id(malformed),
                None,
                "expected None for malformed supply_id {malformed:?}"
            );
        }
    }

    #[test]
    fn projected_provider_supply_aggregates_ordered_unique_model_ids() {
        let doc = serde_json::json!({
            "providers": [
                {"provider_id": "auto_vllm_8000", "name": "vLLM (auto)", "enabled": true}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-vllm", "provider_id": "auto_vllm_8000", "enabled": true}
            ],
            "connections": [
                {"connection_id": "c-vllm", "provider_access_id": "pa-vllm", "base_url": "http://127.0.0.1:8000/v1", "enabled": true}
            ],
            "offerings": [
                {"offering_id": "o1", "provider_access_id": "pa-vllm", "enabled": true, "model": {"model_id": "qwen2.5-7b-instruct"}},
                {"offering_id": "o2", "provider_access_id": "pa-vllm", "enabled": true, "model": {"model_id": "qwen2.5-7b-instruct"}},
                {"offering_id": "o3", "provider_access_id": "pa-vllm", "enabled": true, "wire_model_id": "llama-3.1-8b"},
                {"offering_id": "o4", "provider_access_id": "pa-vllm", "enabled": false, "model": {"model_id": "disabled-model"}},
                {"offering_id": "o5", "provider_access_id": "pa-vllm", "enabled": true, "stale": true, "model": {"model_id": "stale-model"}}
            ]
        });
        let projected =
            project_routing_provider_supply(&doc, |_| (RoutingProviderKind::Standalone, None));
        let vllm = projected
            .iter()
            .find(|p| p.provider_id == "auto_vllm_8000")
            .expect("vllm provider projected");
        assert!(vllm.is_local_hosted);
        assert_eq!(
            vllm.model_ids,
            vec!["qwen2.5-7b-instruct".to_owned(), "llama-3.1-8b".to_owned()]
        );
        assert_eq!(vllm.total_model_count, 3);
    }

    #[test]
    fn cli_free_supply_requires_opencode_authoritative_marker_not_names_or_quota() {
        let doc = serde_json::json!({
            "providers": [
                {"provider_id": "local_cli:opencode", "name": "OpenCode CLI", "enabled": true},
                {"provider_id": "local_cli:antigravity", "name": "Antigravity CLI", "enabled": true},
                {"provider_id": "openrouter", "name": "OpenRouter", "enabled": true}
            ],
            "provider_accesses": [
                {"provider_access_id": "pa-oc", "provider_id": "local_cli:opencode", "enabled": true},
                {"provider_access_id": "pa-ag", "provider_id": "local_cli:antigravity", "enabled": true},
                {"provider_access_id": "pa-or", "provider_id": "openrouter", "enabled": true}
            ],
            "connections": [
                {"connection_id": "c-oc", "provider_access_id": "pa-oc", "base_url": "local-cli://opencode", "enabled": true},
                {"connection_id": "c-ag", "provider_access_id": "pa-ag", "base_url": "local-cli://antigravity", "enabled": true},
                {"connection_id": "c-or", "provider_access_id": "pa-or", "base_url": "https://openrouter.ai/api/v1", "enabled": true}
            ],
            "offerings": [
                {
                    "offering_id": "oc-marked-free",
                    "provider_access_id": "pa-oc",
                    "enabled": true,
                    "service_tier": "free",
                    "free_tier": true,
                    "model": {"model_id": "big-pickle"}
                },
                {
                    "offering_id": "oc-unmarked-suffix",
                    "provider_access_id": "pa-oc",
                    "enabled": true,
                    "model": {"model_id": "opencode/big-pickle-free"}
                },
                {
                    "offering_id": "oc-subscription",
                    "provider_access_id": "pa-oc",
                    "enabled": true,
                    "service_tier": "subscription",
                    "model": {"model_id": "opencode/paid:free"}
                },
                {
                    "offering_id": "ag-neon",
                    "provider_access_id": "pa-ag",
                    "enabled": true,
                    "model": {"model_id": "gemini-4-neon-high"}
                },
                {
                    "offering_id": "ag-suffix-free",
                    "provider_access_id": "pa-ag",
                    "enabled": true,
                    "model": {"model_id": "gemini-2.5-flash:free"}
                },
                {
                    "offering_id": "or-free",
                    "provider_access_id": "pa-or",
                    "enabled": true,
                    "model": {"model_id": "open-model:free"}
                }
            ]
        });
        let projected =
            project_routing_provider_supply(&doc, |_| (RoutingProviderKind::Standalone, None));
        let opencode = projected
            .iter()
            .find(|p| p.provider_id == "local_cli:opencode")
            .expect("opencode projected");
        assert_eq!(
            opencode.free_models,
            vec!["big-pickle".to_owned()],
            "only the explicitly free-marked OpenCode model is free"
        );
        let antigravity = projected
            .iter()
            .find(|p| p.provider_id == "local_cli:antigravity")
            .expect("antigravity projected");
        assert!(
            antigravity.free_models.is_empty(),
            "Antigravity models must never be labeled free: {:?}",
            antigravity.free_models
        );
        let openrouter = projected
            .iter()
            .find(|p| p.provider_id == "openrouter")
            .expect("openrouter projected");
        assert_eq!(openrouter.free_models, vec!["open-model:free".to_owned()]);

        // CLI model-name heuristics never establish free supply.
        assert!(!is_zero_cost_offering(
            "local_cli:opencode",
            "opencode/big-pickle-free",
            None,
            None
        ));
        assert!(!is_zero_cost_offering(
            "local_cli:antigravity",
            "gemini-2.5-flash:free",
            None,
            None
        ));
    }
}
