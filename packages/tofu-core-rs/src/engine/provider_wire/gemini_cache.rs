//! Gemini explicit context caching registry and lazy fallback route resolution.

use super::*;

// ── Gemini explicit Context Caching (`POST .../v1beta/cachedContents`) ───────

/// Documented Google Gemini API explicit `cachedContents` minimum token floors
/// (`https://ai.google.dev/gemini-api/docs/caching`), NOT a client tuning knob.
/// Returns `None` for models without documented explicit `cachedContents` support.
pub fn gemini_explicit_cache_min_tokens(
    model: &str,
    inference_profile: Option<&Value>,
) -> Option<usize> {
    if let Some(profile) = inference_profile {
        if let Some(caching) = profile
            .get("caching")
            .or_else(|| profile.get("prompt_caching"))
            .and_then(Value::as_object)
        {
            if caching.get("explicit").and_then(Value::as_str) == Some("unsupported") {
                return None;
            }
            if let Some(floor) = caching
                .get("explicit_min_tokens")
                .or_else(|| caching.get("min_tokens"))
                .and_then(Value::as_u64)
            {
                return (floor > 0).then_some(floor as usize);
            }
        }
    }
    let normalized = model
        .trim()
        .strip_prefix("models/")
        .unwrap_or(model.trim())
        .to_ascii_lowercase();
    if normalized.starts_with("gemini-3") {
        Some(4_096)
    } else if normalized.starts_with("gemini-2.5-flash") {
        Some(1_024)
    } else if normalized.starts_with("gemini-2") {
        Some(2_048)
    } else if normalized.starts_with("gemini-1.5") {
        Some(32_768)
    } else {
        None
    }
}

pub(in crate::engine) fn is_official_gemini_api_host(base_url: &str) -> bool {
    ParsedHttpUrl::parse(base_url).is_ok_and(|u| {
        u.host
            .eq_ignore_ascii_case("generativelanguage.googleapis.com")
    })
}

/// Exact number of Gemini `contents` entries produced up through the last
/// non-system message carrying `cache_breakpoint == true` (mirroring `wire::to_gemini`
/// consecutive `Role::Tool` merging into one `functionResponse` entry).
pub(in crate::engine) fn count_gemini_archived_prefix_contents(messages: &[Arc<Message>]) -> usize {
    let mut total_contents = 0usize;
    let mut last_was_tool_group = false;
    let mut breakpoint_contents = 0usize;
    for (idx, msg) in messages.iter().enumerate() {
        match msg.role {
            crate::engine::types::Role::System => continue,
            crate::engine::types::Role::User | crate::engine::types::Role::Assistant => {
                total_contents += 1;
                last_was_tool_group = false;
            }
            crate::engine::types::Role::Tool => {
                if !last_was_tool_group {
                    total_contents += 1;
                    last_was_tool_group = true;
                }
            }
        }
        if msg.cache_breakpoint {
            let splits_tool_group = msg.role == crate::engine::types::Role::Tool
                && messages
                    .get(idx + 1)
                    .is_some_and(|next| next.role == crate::engine::types::Role::Tool);
            if !splits_tool_group {
                breakpoint_contents = total_contents;
            }
        }
    }
    breakpoint_contents.min(total_contents.saturating_sub(1))
}

#[derive(Debug, Clone)]
pub(in crate::engine) struct GeminiCachedEntry {
    pub(in crate::engine) name: String,
    pub(in crate::engine) expire_time: SystemTime,
}

/// Process-local exact-expiration cache of active Gemini explicit
/// `cachedContents` resources keyed by SHA-256 over `(model, systemInstruction,
/// tools, archived_prefix)`, plus `(endpoint, model, prefix_key)` negative
/// failure memoization so failing `POST cachedContents` calls never stall
/// subsequent rounds synchronously.
pub struct GeminiExplicitCacheRegistry {
    entries: Mutex<HashMap<String, GeminiCachedEntry>>,
    failed_creates: Mutex<std::collections::HashSet<(String, String, String)>>,
    in_flight: Mutex<std::collections::HashSet<(String, String, String)>>,
    allow_custom_host: bool,
}

impl GeminiExplicitCacheRegistry {
    /// Production global registry (strictly restricted to official
    /// `generativelanguage.googleapis.com` routes).
    pub fn global() -> &'static Arc<Self> {
        static GLOBAL: OnceLock<Arc<GeminiExplicitCacheRegistry>> = OnceLock::new();
        GLOBAL.get_or_init(|| {
            Arc::new(Self {
                entries: Mutex::new(HashMap::new()),
                failed_creates: Mutex::new(std::collections::HashSet::new()),
                in_flight: Mutex::new(std::collections::HashSet::new()),
                allow_custom_host: false,
            })
        })
    }

    /// Isolated test registry permitting loopback mock Gemini endpoints.
    pub fn for_test() -> Arc<Self> {
        Arc::new(Self {
            entries: Mutex::new(HashMap::new()),
            failed_creates: Mutex::new(std::collections::HashSet::new()),
            in_flight: Mutex::new(std::collections::HashSet::new()),
            allow_custom_host: true,
        })
    }

    pub(in crate::engine) fn allows_host(&self, base_url: &str) -> bool {
        self.allow_custom_host || is_official_gemini_api_host(base_url)
    }

    pub fn is_create_failed(&self, endpoint: &str, model: &str, prefix_key: &str) -> bool {
        self.failed_creates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&(endpoint.to_owned(), model.to_owned(), prefix_key.to_owned()))
    }

    pub fn record_create_failure(&self, endpoint: &str, model: &str, prefix_key: &str) {
        self.failed_creates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((endpoint.to_owned(), model.to_owned(), prefix_key.to_owned()));
    }

    pub(in crate::engine) fn try_begin_create(&self, key: &(String, String, String)) -> bool {
        self.in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.clone())
    }

    pub(in crate::engine) fn finish_create(&self, key: &(String, String, String)) {
        self.in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
    }

    pub fn get_live(&self, key: &str, now: SystemTime) -> Option<String> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = entries.get(key)?;
        if now < entry.expire_time {
            Some(entry.name.clone())
        } else {
            entries.remove(key);
            None
        }
    }

    pub fn insert(&self, key: String, name: String, expire_time: SystemTime) {
        let now = SystemTime::now();
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|_, v| now < v.expire_time);
        entries.insert(key, GeminiCachedEntry { name, expire_time });
    }

    pub fn evict(&self, key: &str) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.remove(key);
    }

    pub fn len(&self) -> usize {
        self.entries.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// On-demand route resolver for declared fallback models. Keeps Turn startup
/// O(1) by deferring `model_routing.secret.get`, Fernet decryption, and OAuth
/// token refreshes for unused fallback models until a primary failure actually
/// selects one.
pub trait LazyFallbackRouteResolver: Send + Sync {
    /// Returns `true` when at least one declared fallback model other than
    /// `current_model` currently has a healthy (non-`Open`) candidate.
    fn has_healthy_alternate_model(
        &self,
        current_model: &str,
        circuit_breaker: Option<&ProviderCircuitBreaker>,
        owner_user_id: u64,
    ) -> bool;

    /// Ranked unique provider identifiers of currently healthy (non-`Open`)
    /// targets for `model`, using zero-secret probe metadata when available so
    /// candidate selection avoids decrypting secrets for unchosen models.
    fn healthy_providers(
        &self,
        model: &str,
        circuit_breaker: Option<&ProviderCircuitBreaker>,
        owner_user_id: u64,
    ) -> Option<Vec<String>> {
        let targets = self.resolve_targets(model)?;
        Some(collect_healthy_providers(
            &targets,
            circuit_breaker,
            owner_user_id,
        ))
    }

    /// Materialize and cache runnable endpoints for `model` on demand.
    fn resolve_targets(&self, model: &str) -> Option<Vec<WireEndpointTarget>>;
}

pub(crate) fn collect_healthy_providers(
    targets: &[WireEndpointTarget],
    circuit_breaker: Option<&ProviderCircuitBreaker>,
    owner_user_id: u64,
) -> Vec<String> {
    let mut out = Vec::new();
    for target in targets {
        if circuit_breaker.is_some_and(|cb| {
            cb.state_for_target_for_owner(owner_user_id, target) == CircuitState::Open
        }) {
            continue;
        }
        let id = if target.provider_id.is_empty() {
            target.endpoint_key()
        } else {
            target.provider_id.clone()
        };
        if !out.iter().any(|existing| existing == &id) {
            out.push(id);
        }
    }
    out
}
