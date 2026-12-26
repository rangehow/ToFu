//! Provider-curated offering `inference_profile` reconciliation.
//!
//! Third-party curated providers (e.g. `opencode_go`) can serve a creator's
//! model over a different reasoning wire protocol or `can_disable` contract
//! than the creator's official API. This module indexes validated recipe
//! profiles by both canonical `(creator_id, model_id)` and deployment
//! `wire_model_id` (covering dated aliases served behind a shared provider
//! wire, such as `deepseek-v4.1-flash-1214` behind `deepseek-v4.1-flash`) and
//! reconciles missing or creator-default-only offering profiles without
//! disturbing owner customizations.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::inference::validate_inference_profile;
use crate::json_util::{as_plain_object, py_text_or_empty};

#[derive(Default)]
pub(crate) struct CuratedOfferingProfileIndex {
    by_model: BTreeMap<(String, (String, String)), Value>,
    by_wire: BTreeMap<(String, String), Value>,
}

impl CuratedOfferingProfileIndex {
    pub(crate) fn record_wire(
        &mut self,
        access_id: &str,
        wire_lower: &str,
        profile: Option<&Value>,
    ) {
        let Some(ip) =
            profile.filter(|ip| validate_inference_profile(ip, "inference_profile").is_ok())
        else {
            return;
        };
        if !wire_lower.is_empty() {
            self.by_wire
                .entry((access_id.to_owned(), wire_lower.to_owned()))
                .or_insert_with(|| ip.clone());
        }
    }

    pub(crate) fn record_model(
        &mut self,
        access_id: &str,
        pair_lower: (String, String),
        profile: Option<&Value>,
    ) {
        let Some(ip) =
            profile.filter(|ip| validate_inference_profile(ip, "inference_profile").is_ok())
        else {
            return;
        };
        self.by_model
            .entry((access_id.to_owned(), pair_lower))
            .or_insert_with(|| ip.clone());
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.by_model.is_empty() && self.by_wire.is_empty()
    }

    /// Reconcile curated provider offering `inference_profile` overrides onto
    /// existing offerings in `document` whose offering-level reasoning profile
    /// is absent or still equals their bound creator model's default.
    /// Returns `true` if any offering was updated.
    pub(crate) fn apply_to_document(
        &self,
        document: &mut Value,
        models_by_key: &BTreeMap<(String, String), Value>,
        models_by_lower: &BTreeMap<String, (String, String)>,
    ) -> bool {
        if self.is_empty() {
            return false;
        }
        let mut wires_by_offering: BTreeMap<String, Vec<String>> = BTreeMap::new();
        if let Some(deps) = document.get("deployments").and_then(Value::as_array) {
            for d in deps.iter().filter_map(as_plain_object) {
                let oid = py_text_or_empty(d.get("offering_id"));
                let wire = py_text_or_empty(d.get("wire_model_id"))
                    .trim()
                    .to_ascii_lowercase();
                if !oid.is_empty() && !wire.is_empty() {
                    wires_by_offering.entry(oid).or_default().push(wire);
                }
            }
        }
        let Some(offerings) = document
            .as_object_mut()
            .and_then(|d| d.get_mut("offerings"))
            .and_then(Value::as_array_mut)
        else {
            return false;
        };
        let mut changed = false;
        for offering in offerings.iter_mut().filter_map(Value::as_object_mut) {
            let aid = py_text_or_empty(offering.get("provider_access_id"));
            let oid = py_text_or_empty(offering.get("offering_id"));
            let pair_opt = offering.get("model").and_then(as_plain_object).map(|m| {
                (
                    py_text_or_empty(m.get("creator_id")).to_ascii_lowercase(),
                    py_text_or_empty(m.get("model_id")).to_ascii_lowercase(),
                )
            });
            let offering_matches_model_default = offering
                .get("inference_profile")
                .zip(pair_opt.as_ref().and_then(|pair| {
                    models_by_lower
                        .get(&pair.1)
                        .and_then(|k| models_by_key.get(k))
                        .and_then(|m| m.get("inference_profile"))
                }))
                .is_some_and(|(off_ip, model_ip)| off_ip == model_ip);
            if !has_configured_reasoning(offering.get("inference_profile"))
                || offering_matches_model_default
            {
                let matched_profile = pair_opt
                    .as_ref()
                    .and_then(|pair| self.by_model.get(&(aid.clone(), pair.clone())))
                    .or_else(|| {
                        wires_by_offering.get(&oid).and_then(|wires| {
                            wires
                                .iter()
                                .find_map(|wire| self.by_wire.get(&(aid.clone(), wire.clone())))
                        })
                    });
                if let Some(ip) = matched_profile {
                    if offering.get("inference_profile") != Some(ip) {
                        offering.insert("inference_profile".to_owned(), ip.clone());
                        changed = true;
                    }
                }
            }
        }
        changed
    }
}

pub(crate) fn has_configured_reasoning(profile: Option<&Value>) -> bool {
    profile
        .and_then(as_plain_object)
        .and_then(|ip| ip.get("reasoning"))
        .and_then(as_plain_object)
        .and_then(|r| r.get("support"))
        .and_then(Value::as_str)
        .is_some_and(|s| matches!(s, "supported" | "unsupported"))
}
