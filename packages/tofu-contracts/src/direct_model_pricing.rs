//! Verified USD pricing and an exact hold for one direct model exchange.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const SINGLE_REQUEST_FORMAT: &str = "tofu.direct-single-request/v1";

pub fn single_request_note(model: &str, provider: &str, claim: &str) -> String {
    json!({"format":SINGLE_REQUEST_FORMAT,"model":model,"provider":provider,"claim":claim})
        .to_string()
}

/// The caller's selected deployment and output budget, resolved by the
/// caller and checked again against the authoritative owner's catalog.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DirectModelPriceWitness {
    pub revision: u64,
    pub offering: String,
    pub deployment: String,
    pub model: String,
    pub provider: String,
    pub tenant_label: String,
    pub output_tokens: u64,
    pub margin: f64,
}

impl DirectModelPriceWitness {
    pub fn valid(&self) -> bool {
        self.revision > 0
            && self.output_tokens > 0
            && self.margin.is_finite()
            && self.margin >= 0.0
            && self.tenant_label.chars().count() <= 256
            && [
                &self.offering,
                &self.deployment,
                &self.model,
                &self.provider,
            ]
            .into_iter()
            .all(|id| !id.is_empty() && id.chars().count() <= 256)
    }

    pub fn verified_hold(&self, authority: &Value, owner: u64) -> Option<i64> {
        if !self.valid()
            || authority["owner_user_id"] != owner
            || authority["revision"] != self.revision
            || authority["tenant_id"] != self.tenant_label
        {
            return None;
        }
        let document = &authority["document"];
        let offer = document["offerings"].as_array()?.iter().find(|offer| {
            offer["offering_id"] == self.offering
                && offer["enabled"] == true
                && offer["stale"] != true
                && offer["identity_state"] == "confirmed"
                && offer["model"]["model_id"] == self.model
        })?;
        let access = document["provider_accesses"]
            .as_array()?
            .iter()
            .find(|access| {
                access["provider_access_id"] == offer["provider_access_id"]
                    && access["provider_id"] == self.provider
                    && access["enabled"] == true
            })?;
        let deployment = document["deployments"]
            .as_array()?
            .iter()
            .find(|deployment| {
                deployment["deployment_id"] == self.deployment
                    && deployment["offering_id"] == self.offering
                    && deployment["probe_status"] == "passed"
            })?;
        document["connections"]
            .as_array()?
            .iter()
            .find(|connection| {
                connection["connection_id"] == deployment["connection_id"]
                    && connection["provider_access_id"] == access["provider_access_id"]
                    && connection["enabled"] == true
            })?;
        let context = offer["context_window"].as_u64()?;
        let limit = deployment["max_output_tokens"]
            .as_u64()
            .unwrap_or(context)
            .min(context);
        if self.output_tokens > limit {
            return None;
        }
        hold_micro(
            usd_rates(&offer["actual_pricing"])?,
            context,
            self.output_tokens,
            self.margin,
        )
    }
}

/// Exact provisioned pricing required for one paid or free call.
pub fn usd_rates(pricing: &Value) -> Option<[f64; 4]> {
    if pricing["currency"] != "USD" || pricing["unit"] != "per_million_tokens" {
        return None;
    }
    let rate = |key: &str| {
        pricing[key]
            .as_f64()
            .filter(|rate| rate.is_finite() && *rate >= 0.0)
    };
    Some([
        rate("input")?,
        rate("output")?,
        rate("cache_read")?,
        rate("cache_write")?,
    ])
}

pub fn hold_micro(
    [input, output_rate, read, write]: [f64; 4],
    context_window: u64,
    output: u64,
    margin: f64,
) -> Option<i64> {
    let input_ceiling = (context_window as f64 * input.max(read).max(write)).ceil();
    let output_ceiling = (output as f64 * output_rate).ceil();
    // Independent input/cache rounding can cost one extra microcredit.
    let rounding = f64::from(input_ceiling > 0.0 && (read > 0.0 || write > 0.0));
    let base = input_ceiling + output_ceiling + rounding;
    let held = base + (base * margin).ceil();
    (held.is_finite() && held > 0.0 && held < i64::MAX as f64).then(|| held as i64)
}
