//! Validated authority indexes and logical/provider-scoped selector resolution,
//! ported from `packages/tofu-model-routing/src`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};

use crate::creator_identity::canonical_key;
use crate::domain::{normalize_document, ModelRef, NativeModelSelection, ProviderOfferingRef};
use crate::error::RoutingError;
use crate::json_util::{as_plain_object, py_repr_str, py_text_or_empty};
use crate::model_defaults::ModelDefaultsTable;
use crate::subscriptions::{companion_credit_provider_id, known_plan_subscription_ids};

/// Pre-indexed normalized authority document for O(1) lookups during candidate compilation.
#[derive(Clone, Debug)]
pub struct CompiledAuthority {
    pub document: Value,
    pub models: BTreeMap<ModelRef, Value>,
    pub providers: BTreeMap<String, Value>,
    pub accesses: BTreeMap<String, Value>,
    pub connections: BTreeMap<String, Value>,
    pub offerings: BTreeMap<String, Value>,
    pub offerings_by_model: BTreeMap<ModelRef, Vec<Value>>,
    pub deployments_by_offering: BTreeMap<String, Vec<Value>>,
    pub credentials_by_access: BTreeMap<String, Vec<Value>>,
    pub accounts_by_credential: BTreeMap<(String, String), Value>,
    pub plan_subscription_ids: BTreeSet<String>,
    pub revoked_grants: BTreeMap<(String, String, String), Value>,
    pub models_by_canonical: BTreeMap<String, Vec<ModelRef>>,
}

impl CompiledAuthority {
    pub fn build(
        document: &Value,
        normalized: bool,
        defaults: &ModelDefaultsTable,
        extra_thinking_formats: &[String],
    ) -> Result<Self, RoutingError> {
        let canonical = if normalized {
            document.clone()
        } else {
            normalize_document(document, None, defaults, extra_thinking_formats)?
        };
        Self::from_normalized(canonical)
    }

    pub fn from_normalized(canonical: Value) -> Result<Self, RoutingError> {
        let Some(doc) = as_plain_object(&canonical) else {
            return Err(RoutingError::routing(
                "model routing document must be an object",
            ));
        };

        let mut models = BTreeMap::new();
        let mut models_by_canonical: BTreeMap<String, Vec<ModelRef>> = BTreeMap::new();
        if let Some(arr) = doc.get("models").and_then(Value::as_array) {
            for row in arr {
                if let Some(obj) = as_plain_object(row) {
                    let c = py_text_or_empty(obj.get("creator_id"));
                    let m = py_text_or_empty(obj.get("model_id"));
                    let r = ModelRef {
                        creator_id: c,
                        model_id: m.clone(),
                    };
                    let ckey = canonical_key(&m);
                    if !ckey.is_empty() {
                        models_by_canonical.entry(ckey).or_default().push(r.clone());
                    }
                    models.insert(r, row.clone());
                }
            }
        }

        let mut providers = BTreeMap::new();
        if let Some(arr) = doc.get("providers").and_then(Value::as_array) {
            for row in arr {
                if let Some(pid) = row.get("provider_id").and_then(Value::as_str) {
                    providers.insert(pid.to_owned(), row.clone());
                }
            }
        }

        let mut accesses = BTreeMap::new();
        let mut credentials_by_access: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        if let Some(arr) = doc.get("provider_accesses").and_then(Value::as_array) {
            for row in arr {
                if let Some(aid) = row.get("provider_access_id").and_then(Value::as_str) {
                    accesses.insert(aid.to_owned(), row.clone());
                    credentials_by_access.insert(aid.to_owned(), Vec::new());
                }
            }
        }

        let mut connections = BTreeMap::new();
        if let Some(arr) = doc.get("connections").and_then(Value::as_array) {
            for row in arr {
                if let Some(cid) = row.get("connection_id").and_then(Value::as_str) {
                    connections.insert(cid.to_owned(), row.clone());
                }
            }
        }

        let mut offerings = BTreeMap::new();
        let mut offerings_by_model: BTreeMap<ModelRef, Vec<Value>> = BTreeMap::new();
        let mut deployments_by_offering: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        if let Some(arr) = doc.get("offerings").and_then(Value::as_array) {
            for row in arr {
                if let Some(obj) = as_plain_object(row) {
                    if let Some(oid) = obj.get("offering_id").and_then(Value::as_str) {
                        offerings.insert(oid.to_owned(), row.clone());
                        deployments_by_offering.insert(oid.to_owned(), Vec::new());
                    }
                    if let Some(mval) = obj.get("model") {
                        if let Ok(mref) = ModelRef::from_value(Some(mval), "model") {
                            offerings_by_model
                                .entry(mref)
                                .or_default()
                                .push(row.clone());
                        }
                    }
                }
            }
        }

        if let Some(arr) = doc.get("deployments").and_then(Value::as_array) {
            for row in arr {
                if let Some(oid) = row.get("offering_id").and_then(Value::as_str) {
                    deployments_by_offering
                        .entry(oid.to_owned())
                        .or_default()
                        .push(row.clone());
                }
            }
        }

        if let Some(arr) = doc.get("credentials").and_then(Value::as_array) {
            for row in arr {
                if let Some(aid) = row.get("provider_access_id").and_then(Value::as_str) {
                    credentials_by_access
                        .entry(aid.to_owned())
                        .or_default()
                        .push(row.clone());
                }
            }
        }

        let mut plan_subscription_ids = known_plan_subscription_ids();
        let mut accounts_by_credential = BTreeMap::new();
        if let Some(arr) = doc.get("subscription_accounts").and_then(Value::as_array) {
            for row in arr {
                let Some(obj) = as_plain_object(row) else {
                    continue;
                };
                let cred_id = py_text_or_empty(obj.get("credential_id"));
                if cred_id.is_empty() {
                    continue;
                }
                let method = obj.get("method").and_then(Value::as_str).unwrap_or("");
                let provider = py_text_or_empty(obj.get("provider"));
                if method == "api_key" && !provider.is_empty() {
                    plan_subscription_ids.insert(provider.clone());
                    accounts_by_credential.insert((provider, cred_id), row.clone());
                } else if method == "api_credit" {
                    let credit_pid = companion_credit_provider_id(&provider);
                    if !credit_pid.is_empty() {
                        accounts_by_credential.insert((credit_pid, cred_id), row.clone());
                    }
                }
            }
        }

        let mut revoked_grants = BTreeMap::new();
        if let Some(arr) = doc.get("revocation_history").and_then(Value::as_array) {
            for row in arr {
                if let Some(obj) = as_plain_object(row) {
                    let key = (
                        py_text_or_empty(obj.get("credential_id")),
                        py_text_or_empty(obj.get("creator_id")),
                        py_text_or_empty(obj.get("model_id")),
                    );
                    revoked_grants.insert(key, row.clone());
                }
            }
        }

        Ok(Self {
            document: canonical,
            models,
            providers,
            accesses,
            connections,
            offerings,
            offerings_by_model,
            deployments_by_offering,
            credentials_by_access,
            accounts_by_credential,
            plan_subscription_ids,
            revoked_grants,
            models_by_canonical,
        })
    }

    /// Resolve a model ref, tolerating provider respellings absorbed by trained-model merge.
    pub fn resolve_model_ref(&self, r: &ModelRef) -> Option<ModelRef> {
        if self.models.contains_key(r) {
            return Some(r.clone());
        }
        let ckey = canonical_key(&r.model_id);
        let matches: Vec<&ModelRef> = self
            .models_by_canonical
            .get(&ckey)?
            .iter()
            .filter(|cand| cand.creator_id == r.creator_id)
            .collect();
        if matches.len() == 1 {
            Some(matches[0].clone())
        } else {
            None
        }
    }

    /// Resolve one exact logical ID using this validated authority.
    pub fn resolve_model_id(&self, model_id: &str) -> Result<ModelRef, RoutingError> {
        let mut resolved: Option<ModelRef> = None;
        for r in self.models.keys() {
            if r.model_id != model_id {
                continue;
            }
            if resolved.is_some() {
                return Err(RoutingError::routing(
                    "logical model ID has multiple creator identities",
                )
                .with_kind("model_identity_ambiguous"));
            }
            resolved = Some(r.clone());
        }
        resolved.ok_or_else(|| {
            RoutingError::routing("logical model ID is not registered").with_kind("model_not_found")
        })
    }

    /// Resolve target offerings and optional official model ref for one selection.
    pub fn resolve_targets(
        &self,
        selection: &NativeModelSelection,
    ) -> Result<(Vec<Value>, Option<ModelRef>), RoutingError> {
        if let Some(ref scoped) = selection.provider_offering {
            let Some(offering) = self.offerings.get(&scoped.offering_id) else {
                return Err(
                    RoutingError::routing("provider-scoped offering does not exist")
                        .with_kind("offering_not_found"),
                );
            };
            let access_id = py_text_or_empty(offering.get("provider_access_id"));
            let access_provider = self
                .accesses
                .get(&access_id)
                .map(|a| py_text_or_empty(a.get("provider_id")))
                .unwrap_or_default();
            if access_provider != scoped.provider_id {
                return Err(RoutingError::routing(
                    "offering does not belong to the selected provider",
                )
                .with_kind("provider_scope_violation"));
            }
            let target_model =
                if offering.get("identity_state").and_then(Value::as_str) == Some("confirmed") {
                    Some(ModelRef::from_value(offering.get("model"), "model")?)
                } else {
                    selection.model.clone()
                };
            Ok((vec![offering.clone()], target_model))
        } else if let Some(ref model_ref) = selection.model {
            let Some(resolved) = self.resolve_model_ref(model_ref) else {
                return Err(RoutingError::routing("official model is not registered")
                    .with_kind("model_not_found"));
            };
            let target_offerings = self
                .offerings_by_model
                .get(&resolved)
                .cloned()
                .unwrap_or_default();
            Ok((target_offerings, Some(resolved)))
        } else {
            Err(RoutingError::routing("model selection is empty"))
        }
    }

    /// Resolve an OpenAI/Anthropic model string plus Tofu creator/provider hints.
    pub fn resolve_compatible_model(
        &self,
        model_id: &str,
        creator_id: &str,
        preferred_provider_id: &str,
    ) -> Result<NativeModelSelection, RoutingError> {
        let text = model_id.trim();
        if text.is_empty() {
            return Err(RoutingError::routing("model is required").with_field("model"));
        }
        if text.contains('@') {
            return Err(RoutingError::routing(
                "model@provider selectors were removed; use Tofu routing fields",
            )
            .with_kind("legacy_model_selector_removed")
            .with_field("model"));
        }
        let preferred = preferred_provider_id.trim();
        let creator = creator_id.trim();

        if !preferred.is_empty() {
            let access_ids: BTreeSet<&str> = self
                .accesses
                .iter()
                .filter(|(_, a)| a.get("provider_id").and_then(Value::as_str) == Some(preferred))
                .map(|(aid, _)| aid.as_str())
                .collect();
            let mut wire_matches: Vec<&Value> = Vec::new();
            let mut seen_oids: BTreeSet<&str> = BTreeSet::new();
            if let Some(deps) = self.document.get("deployments").and_then(Value::as_array) {
                for dep in deps {
                    let wire = dep
                        .get("wire_model_id")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let effort_match = dep
                        .get("effort_wire_ids")
                        .and_then(Value::as_object)
                        .is_some_and(|ew| ew.values().any(|v| v.as_str() == Some(text)));
                    if wire != text && !effort_match {
                        continue;
                    }
                    let oid = dep.get("offering_id").and_then(Value::as_str).unwrap_or("");
                    if !seen_oids.insert(oid) {
                        continue;
                    }
                    if let Some(offering) = self.offerings.get(oid) {
                        let aid = offering
                            .get("provider_access_id")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if access_ids.contains(aid) {
                            wire_matches.push(offering);
                        }
                    }
                }
            }
            if wire_matches.is_empty() {
                for offering in self.offerings.values() {
                    if offering.get("identity_state").and_then(Value::as_str)
                        != Some("pending_identity")
                    {
                        continue;
                    }
                    let aid = offering
                        .get("provider_access_id")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if access_ids.contains(aid)
                        && offering.get("pending_model_id").and_then(Value::as_str) == Some(text)
                    {
                        wire_matches.push(offering);
                    }
                }
            }
            if wire_matches.len() > 1 {
                let candidates: Vec<Map<String, Value>> = wire_matches
                    .iter()
                    .map(|off| {
                        let mut m = Map::new();
                        m.insert("provider_id".into(), Value::String(preferred.to_owned()));
                        m.insert(
                            "offering_id".into(),
                            Value::String(py_text_or_empty(off.get("offering_id"))),
                        );
                        m
                    })
                    .collect();
                return Err(RoutingError::routing(format!(
                    "wire model {} is ambiguous within provider {}",
                    py_repr_str(text),
                    py_repr_str(preferred)
                ))
                .with_kind("model_selector_ambiguous")
                .with_candidates(candidates));
            }
            if wire_matches.len() == 1 {
                let offering = wire_matches[0];
                if offering.get("identity_state").and_then(Value::as_str)
                    == Some("pending_identity")
                {
                    return Ok(NativeModelSelection {
                        model: None,
                        provider_offering: Some(ProviderOfferingRef {
                            provider_id: preferred.to_owned(),
                            offering_id: py_text_or_empty(offering.get("offering_id")),
                        }),
                        preferred_provider_id: preferred.to_owned(),
                    });
                }
                let mref = ModelRef::from_value(offering.get("model"), "model")?;
                return Ok(NativeModelSelection {
                    model: Some(mref),
                    provider_offering: None,
                    preferred_provider_id: preferred.to_owned(),
                });
            }
        }

        let mut matches: Vec<ModelRef> = self
            .models
            .keys()
            .filter(|r| r.model_id == text && (creator.is_empty() || r.creator_id == creator))
            .cloned()
            .collect();
        if matches.is_empty() {
            let ckey = canonical_key(text);
            if let Some(cands) = self.models_by_canonical.get(&ckey) {
                matches = cands
                    .iter()
                    .filter(|r| creator.is_empty() || r.creator_id == creator)
                    .cloned()
                    .collect();
            }
        }
        if matches.len() == 1 {
            return Ok(NativeModelSelection {
                model: Some(matches.remove(0)),
                provider_offering: None,
                preferred_provider_id: preferred.to_owned(),
            });
        }
        if matches.is_empty() {
            // Fall back to unique deployment wire_model_id / effort_wire_ids match
            // (for legacy saved CLI wire IDs such as `opencode/muse-ember-1.1-free`
            // or `gemini-4-neon-high`) and pending_identity Offerings.
            let mut fallback_offerings: Vec<(String, &Value)> = Vec::new();
            let mut seen_fallback_oids: BTreeSet<String> = BTreeSet::new();
            if let Some(deps) = self.document.get("deployments").and_then(Value::as_array) {
                for dep in deps {
                    let wire = dep
                        .get("wire_model_id")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let effort_match = dep
                        .get("effort_wire_ids")
                        .and_then(Value::as_object)
                        .is_some_and(|ew| ew.values().any(|v| v.as_str() == Some(text)));
                    if wire != text && !effort_match {
                        continue;
                    }
                    let oid = dep.get("offering_id").and_then(Value::as_str).unwrap_or("");
                    if let Some(offering) = self.offerings.get(oid) {
                        let aid = py_text_or_empty(offering.get("provider_access_id"));
                        let pid = self
                            .accesses
                            .get(&aid)
                            .map(|a| py_text_or_empty(a.get("provider_id")))
                            .unwrap_or_default();
                        if (!preferred.is_empty() && pid != preferred) || pid.is_empty() {
                            continue;
                        }
                        if seen_fallback_oids.insert(oid.to_owned()) {
                            fallback_offerings.push((pid, offering));
                        }
                    }
                }
            }
            if fallback_offerings.is_empty() {
                for offering in self.offerings.values() {
                    if offering.get("identity_state").and_then(Value::as_str)
                        != Some("pending_identity")
                    {
                        continue;
                    }
                    if offering.get("pending_model_id").and_then(Value::as_str) != Some(text) {
                        continue;
                    }
                    let oid = py_text_or_empty(offering.get("offering_id"));
                    let aid = py_text_or_empty(offering.get("provider_access_id"));
                    let pid = self
                        .accesses
                        .get(&aid)
                        .map(|a| py_text_or_empty(a.get("provider_id")))
                        .unwrap_or_default();
                    if (!preferred.is_empty() && pid != preferred) || pid.is_empty() {
                        continue;
                    }
                    if seen_fallback_oids.insert(oid) {
                        fallback_offerings.push((pid, offering));
                    }
                }
            }
            if fallback_offerings.len() == 1 {
                let (pid, offering) = fallback_offerings.remove(0);
                if offering.get("identity_state").and_then(Value::as_str)
                    == Some("pending_identity")
                {
                    return Ok(NativeModelSelection {
                        model: None,
                        provider_offering: Some(ProviderOfferingRef {
                            provider_id: pid.clone(),
                            offering_id: py_text_or_empty(offering.get("offering_id")),
                        }),
                        preferred_provider_id: if preferred.is_empty() {
                            pid
                        } else {
                            preferred.to_owned()
                        },
                    });
                }
                let mref = ModelRef::from_value(offering.get("model"), "model")?;
                return Ok(NativeModelSelection {
                    model: Some(mref),
                    provider_offering: None,
                    preferred_provider_id: if preferred.is_empty() {
                        pid
                    } else {
                        preferred.to_owned()
                    },
                });
            }
            return Err(RoutingError::routing(format!(
                "model {} is not registered",
                py_repr_str(text)
            ))
            .with_kind("model_not_found")
            .with_field("model"));
        }
        matches.sort();
        let candidates: Vec<Map<String, Value>> = matches
            .into_iter()
            .map(|r| {
                let mut m = Map::new();
                m.insert("creator_id".into(), Value::String(r.creator_id));
                m.insert("model_id".into(), Value::String(r.model_id));
                m
            })
            .collect();
        Err(RoutingError::routing(format!(
            "model {} is ambiguous; send tofu.creator_id",
            py_repr_str(text)
        ))
        .with_kind("model_selector_ambiguous")
        .with_field("model")
        .with_candidates(candidates))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn mref(creator_id: &str, model_id: &str) -> ModelRef {
        ModelRef {
            creator_id: creator_id.into(),
            model_id: model_id.into(),
        }
    }

    fn sample_authority() -> CompiledAuthority {
        CompiledAuthority::from_normalized(json!({
            "revision": 3,
            "contract_version": "tofu.model-routing/v2",
            "creators": [
                {"creator_id": "openai", "name": "OpenAI"},
                {"creator_id": "anthropic", "name": "Anthropic"},
                {"creator_id": "acme", "name": "Acme"},
            ],
            "models": [
                {"creator_id": "openai", "model_id": "gpt-5.4", "capabilities": ["chat"], "context_window": 128000},
                {"creator_id": "openai", "model_id": "shared-name", "capabilities": ["chat"], "context_window": 64000},
                {"creator_id": "acme", "model_id": "shared-name", "capabilities": ["chat"], "context_window": 64000},
                {"creator_id": "anthropic", "model_id": "claude-4.5", "capabilities": ["chat"], "context_window": 200000},
            ],
            "providers": [
                {"provider_id": "openai", "name": "OpenAI"},
                {"provider_id": "openrouter", "name": "OpenRouter"},
            ],
            "provider_accesses": [
                {"provider_access_id": "acc-oa", "provider_id": "openai", "enabled": true},
                {"provider_access_id": "acc-or", "provider_id": "openrouter", "enabled": true},
            ],
            "connections": [
                {"connection_id": "conn-oa", "provider_access_id": "acc-oa", "base_url": "https://api.openai.com/v1", "protocol": "openai", "priority": 1, "enabled": true},
                {"connection_id": "conn-or", "provider_access_id": "acc-or", "base_url": "https://openrouter.ai/api/v1", "protocol": "openai", "priority": 1, "enabled": true},
            ],
            "credentials": [],
            "offerings": [
                {
                    "offering_id": "off-gpt54-oa",
                    "provider_access_id": "acc-oa",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "openai", "model_id": "gpt-5.4"},
                    "capabilities": ["chat"],
                    "context_window": 128000,
                    "enabled": true,
                    "stale": false,
                    "priority": 1,
                },
                {
                    "offering_id": "off-pending-oa",
                    "provider_access_id": "acc-oa",
                    "identity_state": "pending_identity",
                    "pending_model_id": "experimental-alpha",
                    "capabilities": ["chat"],
                    "context_window": 32768,
                    "enabled": true,
                    "stale": false,
                    "priority": 1,
                },
                {
                    "offering_id": "off-ambig-1",
                    "provider_access_id": "acc-or",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "openai", "model_id": "gpt-5.4"},
                    "capabilities": ["chat"],
                    "context_window": 128000,
                    "enabled": true,
                    "stale": false,
                    "priority": 1,
                },
                {
                    "offering_id": "off-ambig-2",
                    "provider_access_id": "acc-or",
                    "identity_state": "confirmed",
                    "model": {"creator_id": "anthropic", "model_id": "claude-4.5"},
                    "capabilities": ["chat"],
                    "context_window": 200000,
                    "enabled": true,
                    "stale": false,
                    "priority": 2,
                },
            ],
            "deployments": [
                {
                    "deployment_id": "dep-oa-1",
                    "offering_id": "off-gpt54-oa",
                    "connection_id": "conn-oa",
                    "wire_model_id": "gpt-5.4-wire",
                    "effort_wire_ids": {"high": "gpt-5.4-wire-high"},
                    "priority": 1,
                },
                {
                    "deployment_id": "dep-or-1",
                    "offering_id": "off-ambig-1",
                    "connection_id": "conn-or",
                    "wire_model_id": "dup-wire",
                    "priority": 1,
                },
                {
                    "deployment_id": "dep-or-2",
                    "offering_id": "off-ambig-2",
                    "connection_id": "conn-or",
                    "wire_model_id": "dup-wire",
                    "priority": 1,
                },
            ],
            "revocation_history": [],
        }))
        .unwrap()
    }

    #[test]
    fn resolve_model_ref_and_id_handle_exact_respellings_ambiguity_and_missing() {
        let auth = sample_authority();
        assert_eq!(
            auth.resolve_model_ref(&mref("openai", "gpt-5.4")),
            Some(mref("openai", "gpt-5.4"))
        );
        // Canonical key respelling resolves within same creator, not across creators.
        assert_eq!(
            auth.resolve_model_ref(&mref("openai", "gpt_5_4")),
            Some(mref("openai", "gpt-5.4"))
        );
        assert_eq!(auth.resolve_model_ref(&mref("anthropic", "gpt_5_4")), None);

        assert_eq!(
            auth.resolve_model_id("gpt-5.4").unwrap(),
            mref("openai", "gpt-5.4")
        );
        let ambig = auth.resolve_model_id("shared-name").unwrap_err();
        assert_eq!(ambig.kind, "model_identity_ambiguous");
        let missing = auth.resolve_model_id("does-not-exist").unwrap_err();
        assert_eq!(missing.kind, "model_not_found");
    }

    #[test]
    fn resolve_targets_enforces_provider_scope_offering_existence_and_model_registration() {
        let auth = sample_authority();

        // Confirmed provider-scoped offering resolves its bound model ref.
        let (offs, target_mref) = auth
            .resolve_targets(&NativeModelSelection {
                model: None,
                provider_offering: Some(ProviderOfferingRef {
                    provider_id: "openai".into(),
                    offering_id: "off-gpt54-oa".into(),
                }),
                preferred_provider_id: "openai".into(),
            })
            .unwrap();
        assert_eq!(offs.len(), 1);
        assert_eq!(offs[0]["offering_id"], "off-gpt54-oa");
        assert_eq!(target_mref, Some(mref("openai", "gpt-5.4")));

        // Pending provider-scoped offering preserves target_model=None.
        let (pending_offs, pending_mref) = auth
            .resolve_targets(&NativeModelSelection {
                model: None,
                provider_offering: Some(ProviderOfferingRef {
                    provider_id: "openai".into(),
                    offering_id: "off-pending-oa".into(),
                }),
                preferred_provider_id: "openai".into(),
            })
            .unwrap();
        assert_eq!(pending_offs[0]["offering_id"], "off-pending-oa");
        assert_eq!(pending_mref, None);

        // Wrong provider for existing offering -> provider_scope_violation.
        let scope_err = auth
            .resolve_targets(&NativeModelSelection {
                model: None,
                provider_offering: Some(ProviderOfferingRef {
                    provider_id: "openrouter".into(),
                    offering_id: "off-gpt54-oa".into(),
                }),
                preferred_provider_id: "openrouter".into(),
            })
            .unwrap_err();
        assert_eq!(scope_err.kind, "provider_scope_violation");

        // Missing offering -> offering_not_found.
        let missing_off = auth
            .resolve_targets(&NativeModelSelection {
                model: None,
                provider_offering: Some(ProviderOfferingRef {
                    provider_id: "openai".into(),
                    offering_id: "no-such-offering".into(),
                }),
                preferred_provider_id: "openai".into(),
            })
            .unwrap_err();
        assert_eq!(missing_off.kind, "offering_not_found");

        // Model-ref selection returns all offerings bound to that model (respelling resolved).
        let (model_offs, resolved_ref) = auth
            .resolve_targets(&NativeModelSelection {
                model: Some(mref("openai", "gpt_5_4")),
                provider_offering: None,
                preferred_provider_id: String::new(),
            })
            .unwrap();
        assert_eq!(resolved_ref, Some(mref("openai", "gpt-5.4")));
        let ids: Vec<&str> = model_offs
            .iter()
            .filter_map(|o| o["offering_id"].as_str())
            .collect();
        assert_eq!(ids, vec!["off-gpt54-oa", "off-ambig-1"]);

        // Unregistered model refused.
        let missing_model = auth
            .resolve_targets(&NativeModelSelection {
                model: Some(mref("openai", "unknown")),
                provider_offering: None,
                preferred_provider_id: String::new(),
            })
            .unwrap_err();
        assert_eq!(missing_model.kind, "model_not_found");

        // Empty selection refused.
        let empty = auth
            .resolve_targets(&NativeModelSelection {
                model: None,
                provider_offering: None,
                preferred_provider_id: String::new(),
            })
            .unwrap_err();
        assert_eq!(empty.message, "model selection is empty");
    }

    #[test]
    fn resolve_compatible_model_handles_legacy_refusal_wires_efforts_pending_and_ambiguity() {
        let auth = sample_authority();

        // Empty and legacy @provider selectors refused.
        let empty = auth.resolve_compatible_model("  ", "", "").unwrap_err();
        assert_eq!(empty.field, "model");
        assert_eq!(empty.message, "model is required");

        let legacy = auth
            .resolve_compatible_model("gpt-5.4@openai", "", "")
            .unwrap_err();
        assert_eq!(legacy.kind, "legacy_model_selector_removed");
        assert_eq!(legacy.field, "model");

        // Preferred provider matches deployment wire_model_id and effort_wire_ids.
        let wire_sel = auth
            .resolve_compatible_model("gpt-5.4-wire-high", "", "openai")
            .unwrap();
        assert_eq!(wire_sel.model, Some(mref("openai", "gpt-5.4")));
        assert_eq!(wire_sel.preferred_provider_id, "openai");

        // Ambiguous wire within preferred provider returns candidates.
        let wire_ambig = auth
            .resolve_compatible_model("dup-wire", "", "openrouter")
            .unwrap_err();
        assert_eq!(wire_ambig.kind, "model_selector_ambiguous");
        assert_eq!(wire_ambig.candidates.len(), 2);

        // Preferred provider matches pending_identity offering.
        let pending_sel = auth
            .resolve_compatible_model("experimental-alpha", "", "openai")
            .unwrap();
        assert_eq!(pending_sel.model, None);
        assert_eq!(
            pending_sel.provider_offering,
            Some(ProviderOfferingRef {
                provider_id: "openai".into(),
                offering_id: "off-pending-oa".into(),
            })
        );

        // Ambiguous logical model across creators returns sorted candidates, disambiguated by creator_id.
        let logical_ambig = auth
            .resolve_compatible_model("shared-name", "", "")
            .unwrap_err();
        assert_eq!(logical_ambig.kind, "model_selector_ambiguous");
        assert_eq!(logical_ambig.candidates.len(), 2);
        assert_eq!(logical_ambig.candidates[0]["creator_id"], "acme");
        assert_eq!(logical_ambig.candidates[1]["creator_id"], "openai");

        let disambig = auth
            .resolve_compatible_model("shared-name", "acme", "")
            .unwrap();
        assert_eq!(disambig.model, Some(mref("acme", "shared-name")));

        // Fallback without preferred_provider resolves unique wire_model_id and pending_model_id.
        let fb_wire = auth
            .resolve_compatible_model("gpt-5.4-wire", "", "")
            .unwrap();
        assert_eq!(fb_wire.model, Some(mref("openai", "gpt-5.4")));
        assert_eq!(fb_wire.preferred_provider_id, "openai");

        let fb_pending = auth
            .resolve_compatible_model("experimental-alpha", "", "")
            .unwrap();
        assert_eq!(
            fb_pending.provider_offering,
            Some(ProviderOfferingRef {
                provider_id: "openai".into(),
                offering_id: "off-pending-oa".into(),
            })
        );

        // Completely unknown model -> model_not_found.
        let not_found = auth
            .resolve_compatible_model("totally-unknown", "", "")
            .unwrap_err();
        assert_eq!(not_found.kind, "model_not_found");
        assert_eq!(not_found.field, "model");
    }
}
