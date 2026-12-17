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
    // Check explicit upstream quota exhaustion before blanket HTTP 429
    // rate-limit classification: providers such as Bailian Token Plan return
    // HTTP 429 with `insufficient_quota` and a multi-day reset timestamp.
    if http_status == Some(402)
        || combined.contains("insufficient_quota")
        || combined.contains("quota_exhausted")
        || combined.contains("quota has been exhausted")
        || combined.contains("quota exceeded")
        || combined.contains("exceeded your current quota")
        || combined.contains("billing_hard_limit")
        || (combined.contains("token-plan") && combined.contains("exhaust"))
        || (combined.contains("credit") && combined.contains("exhaust"))
        || combined.contains("credit balance is too low")
        || combined.contains("payment_required")
        || combined.contains("daily limit")
        || combined.contains("usage limit")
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
    {
        return SupplyFailureClass::AuthOrPolicy;
    }
    if combined.contains("ratelimit")
        || combined.contains("rate_limit")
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

/// Deterministic zero-hyperparameter supply ranking and failover plan builder.
pub fn plan_supply(
    units: &[SupplyUnit],
    work_class: WorkClass,
    strategy: ResourceStrategy,
    exclude_family: Option<&str>,
    ledger: &SupplyHealthLedger,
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
        if ledger.is_admissible(&unit.id, now_ms) {
            healthy.push(unit.clone());
        } else {
            skipped_unhealthy.push(unit.id.clone());
            // Keep transient cooled candidates (never evicted or auth-blocked) as last resort
            // so hardware/cooldown observations never refuse work when every route is hot.
            if let Some(rec) = ledger.entries.get(&unit.id) {
                if matches!(
                    rec.status,
                    SupplyHealthStatus::Cooled | SupplyHealthStatus::Exhausted
                ) {
                    cooled_recovery.push((rec.cooled_until_ms.unwrap_or(i64::MAX), unit.clone()));
                }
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
    let mut out = Vec::with_capacity(SupplyTier::ALL.len());
    for tier in SupplyTier::ALL {
        let mut total = 0usize;
        let mut healthy = 0usize;
        let mut cooled = 0usize;
        let mut soonest_reset_at_ms: Option<i64> = None;
        let mut sources = BTreeSet::new();

        for unit in units.iter().filter(|u| u.enabled && u.tier == tier) {
            total += 1;
            if ledger.is_admissible(&unit.id, now_ms) {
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

/// Detect whether a model offering is zero-marginal-cost (`:free`, `$0`, or known free tier).
pub fn is_zero_cost_offering(
    provider_id: &str,
    model_id: &str,
    input_price: Option<f64>,
    output_price: Option<f64>,
) -> bool {
    let pid = provider_id.trim().to_ascii_lowercase();
    let mid = model_id.trim().to_ascii_lowercase();
    if mid.ends_with(":free") || mid.ends_with("-free") || mid.contains("/free:") {
        return true;
    }
    if pid.strip_prefix(LOCAL_CLI_PROVIDER_PREFIX) == Some("opencode") || pid == "opencode" {
        return mid.contains("free");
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

/// Well-known free-tier provider IDs already supported in ToFu's `lib/model_info/data/`.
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
    }
}
