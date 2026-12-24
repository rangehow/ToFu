//! Verified USD pricing and an exact hold for one direct model exchange.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const SINGLE_REQUEST_FORMAT: &str = "tofu.direct-single-request/v1";
pub const DIRECT_CHAT_REQUEST_PREFIX: &str = "direct-chat:";

/// Original provider usage from one completed OpenAI Chat Completions stream.
/// Transport and provider completion must both be confirmed before billing.
#[derive(Default)]
pub struct OpenAiChatUsage {
    finish_reason: Option<String>,
    usage: Option<Value>,
    done: bool,
    invalid: bool,
}

impl OpenAiChatUsage {
    pub fn observe(&mut self, line: &str) {
        let Some(data) = line.trim().strip_prefix("data:").map(str::trim) else {
            return;
        };
        if self.done {
            self.invalid = true;
            return;
        }
        if data == "[DONE]" {
            self.done = true;
            return;
        }
        let Ok(event) = serde_json::from_str::<Value>(data) else {
            self.invalid = true;
            return;
        };
        if !event.is_object() || event.get("error").is_some_and(|error| !error.is_null()) {
            self.invalid = true;
            return;
        }
        if let Some(choices) = event.get("choices") {
            match choices.as_array().map(Vec::as_slice) {
                Some([choice])
                    if choice.is_object() && choice.get("index").is_none_or(|index| index == 0) =>
                {
                    if let Some(reason) = choice
                        .get("finish_reason")
                        .filter(|reason| !reason.is_null())
                    {
                        match reason.as_str() {
                            Some(reason)
                                if self
                                    .finish_reason
                                    .as_deref()
                                    .is_none_or(|seen| seen == reason) =>
                            {
                                self.finish_reason = Some(reason.to_owned());
                            }
                            _ => self.invalid = true,
                        }
                    }
                }
                Some([]) => {}
                _ => self.invalid = true,
            }
        }
        if let Some(usage) = event.get("usage").filter(|usage| !usage.is_null()) {
            if !usage.is_object() || self.usage.as_ref().is_some_and(|seen| seen != usage) {
                self.invalid = true;
            } else if self.usage.is_none() {
                self.usage = Some(usage.clone());
            }
        }
    }

    pub fn finish(self, terminal_reason: &str) -> Option<Value> {
        self.usage.filter(|_| {
            self.done && !self.invalid && self.finish_reason.as_deref() == Some(terminal_reason)
        })
    }
}

pub fn direct_chat_request_id(owner: u64, digest: &str) -> Option<String> {
    (owner > 0 && is_digest(digest))
        .then(|| format!("{DIRECT_CHAT_REQUEST_PREFIX}{owner}:{digest}"))
}

pub fn direct_chat_request_owner(request: &str) -> Option<u64> {
    let (owner_text, digest) = request
        .strip_prefix(DIRECT_CHAT_REQUEST_PREFIX)?
        .split_once(':')?;
    let owner: u64 = owner_text.parse().ok()?;
    (owner > 0 && owner_text == owner.to_string() && is_digest(digest)).then_some(owner)
}

fn is_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub fn single_request_note(model: &str, provider: &str, claim: &str) -> String {
    json!({"format":SINGLE_REQUEST_FORMAT,"model":model,"provider":provider,"claim":claim})
        .to_string()
}

#[cfg(test)]
#[test]
fn direct_chat_request_ids_have_a_canonical_owner_and_digest() {
    let digest = "a1".repeat(32);
    let request = direct_chat_request_id(2, &digest).unwrap();
    assert_eq!(direct_chat_request_owner(&request), Some(2));
    assert_eq!(
        direct_chat_request_owner(&format!("direct-chat:02:{digest}")),
        None
    );
    assert_eq!(
        direct_chat_request_owner(&format!("direct-chat:0:{digest}")),
        None
    );
    assert_eq!(
        direct_chat_request_id(2, &digest.to_ascii_uppercase()),
        None
    );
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

/// The original catalog terms frozen with one paid direct request.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DirectModelPriceTerms {
    pub rates: [f64; 4],
    pub context_tokens: u64,
    pub held_micro: i64,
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

    pub fn verified_terms(&self, authority: &Value, owner: u64) -> Option<DirectModelPriceTerms> {
        self.verified_terms_for_protocol(authority, owner, None)
    }

    pub fn verified_terms_for_protocol(
        &self,
        authority: &Value,
        owner: u64,
        protocol: Option<&str>,
    ) -> Option<DirectModelPriceTerms> {
        let (rates, context) = self.bound_rates(authority, owner, protocol)?;
        Some(DirectModelPriceTerms {
            rates,
            context_tokens: context,
            held_micro: hold_micro(rates, context, self.output_tokens, self.margin)?,
        })
    }

    /// Verify an explicitly zero-price route without entering the paid hold path.
    pub fn verifies_zero_price(&self, authority: &Value, owner: u64, protocol: &str) -> bool {
        self.margin == 0.0
            && self
                .bound_rates(authority, owner, Some(protocol))
                .is_some_and(|(rates, _)| rates == [0.0; 4])
    }

    fn bound_rates(
        &self,
        authority: &Value,
        owner: u64,
        protocol: Option<&str>,
    ) -> Option<([f64; 4], u64)> {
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
                    && protocol.is_none_or(|protocol| connection["protocol"] == protocol)
            })?;
        let context = offer["context_window"].as_u64()?;
        let limit = deployment["max_output_tokens"]
            .as_u64()
            .unwrap_or(context)
            .min(context);
        if self.output_tokens > limit {
            return None;
        }
        Some((usd_rates(&offer["actual_pricing"])?, context))
    }
}

/// Quote one direct exchange using the wallet's component-wise ties-to-even
/// microcredit rounding and truncation of the margin.
pub fn direct_request_quote(
    rates: [f64; 4],
    model: &str,
    provider: &str,
    margin: f64,
    tokens: [i64; 4],
    usage: Value,
) -> Option<Value> {
    if !margin.is_finite() || margin < 0.0 {
        return None;
    }
    let money = |value: f64| {
        (value.is_finite() && value >= 0.0 && value < i64::MAX as f64).then_some(value as i64)
    };
    let mut components = [0; 4];
    for (index, (tokens, rate)) in tokens.into_iter().zip(rates).enumerate() {
        if tokens < 0 || !rate.is_finite() || rate < 0.0 {
            return None;
        }
        let usd = (tokens as f64 / 1_000_000.0) * rate;
        components[index] = money((usd * 1_000_000.0).round_ties_even())?;
    }
    let base = components.into_iter().try_fold(0_i64, i64::checked_add)?;
    let margin = money(base as f64 * margin)?;
    let total = base.checked_add(margin)?;
    let fields = |values: [Value; 4]| {
        let [input, output, cache_read, cache_write] = values;
        json!({"input":input,"output":output,"cache_read":cache_read,"cache_write":cache_write})
    };
    Some(json!({
        "model":model,"provider_id":provider,"usage":usage,"cost_micro":total,
        "snapshot":{
            "source":"model_routing_actual_pricing","currency":"USD","unit":"per_million_tokens",
            "rates":fields(rates.map(Value::from)),"componentsMicro":fields(components.map(Value::from)),
            "baseMicro":base,"marginMicro":margin,"totalMicro":total,
        },
    }))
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
    (held.is_finite() && held > 0.0 && held < i64::MAX as f64).then_some(held as i64)
}
