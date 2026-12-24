//! Unified subscription vocabulary, companion API credit presets, official plan
//! price catalogue, entitlement price projection, and owner tier validation.

use std::collections::BTreeSet;

use serde_json::{json, Map, Value};

use crate::error::OAuthError;
use crate::json_util::{as_exact_i64, as_finite_f64, py_str_or_empty, round_dp};

pub const OAUTH_METHOD: &str = "oauth";
pub const PLAN_KEY_METHOD: &str = "plan_key";
pub const LOCAL_CLI_METHOD: &str = "local_cli";
pub const API_CREDIT_METHOD: &str = "api_credit";
pub use routing::{
    canonical_subscription_id, channel_tier, companion_credit_provider_id, is_folded_plan_template,
    preferred_provider_rank, primary_provider_id_for_subscription,
    subscription_id_from_credit_provider, COMPANION_CREDIT_PREFIX, TIER_FIELD,
};
use tofu_model_routing::subscriptions as routing;

pub const CREDENTIAL_TOFU: &str = "tofu";
pub const CREDENTIAL_VENDOR_CLI: &str = "vendor_cli";
pub const CREDENTIAL_PLAN: &str = "plan_credential";
pub const CREDENTIAL_API_CREDIT: &str = "api_credit";

pub const AVAILABILITY_AVAILABLE: &str = "available";
pub const AVAILABILITY_PLANNED: &str = "planned";
pub const TOFU_RUNTIME: &str = "tofu";

pub const PERIOD_MONTH: &str = "month";
pub const UNIT_PLAN: &str = "plan";
pub const UNIT_MEMBER: &str = "member";

pub const MISSING_NOT_PUBLISHED: &str = "not_published";
pub const MISSING_TIER_UNKNOWN: &str = "tier_unknown";
pub const MISSING_TIER_CLEARED: &str = "tier_cleared";
pub const MISSING_TIER_SELECTION_INVALID: &str = "tier_selection_invalid";
pub const MISSING_EXCHANGE_RATE: &str = "exchange_rate_unavailable";
pub const MISSING_ACCOUNT: &str = "account_not_connected";

pub const PROVIDER_PATTERN: &str = r"[a-z0-9][a-z0-9_.-]{0,63}";

#[derive(Clone, Copy, Debug)]
pub struct PlanTierSpec {
    pub name: &'static str,
    pub amount: f64,
    pub currency: &'static str,
    pub unit: &'static str,
    pub source_url: &'static str,
    pub checked_at: &'static str,
    pub note: &'static str,
}

pub fn subscription_price_tiers(provider: &str) -> &'static [PlanTierSpec] {
    match provider {
        "bailian_coding_plan" => &[PlanTierSpec {
            name: "Pro",
            amount: 200.0,
            currency: "CNY",
            unit: UNIT_PLAN,
            source_url: "https://help.aliyun.com/zh/model-studio/coding-plan",
            checked_at: "2026-11-25",
            note: "The only purchasable Coding Plan tier; Lite stopped renewing on 2026-04-13.",
        }],
        "tencent_coding_plan" => &[
            PlanTierSpec {
                name: "Lite",
                amount: 40.0,
                currency: "CNY",
                unit: UNIT_PLAN,
                source_url: "https://cloud.tencent.com.cn/document/product/1823/130092",
                checked_at: "2026-11-25",
                note: "",
            },
            PlanTierSpec {
                name: "Pro",
                amount: 200.0,
                currency: "CNY",
                unit: UNIT_PLAN,
                source_url: "https://cloud.tencent.com.cn/document/product/1823/130092",
                checked_at: "2026-11-25",
                note: "",
            },
        ],
        "opencode_go" => &[
            PlanTierSpec {
                name: "Go",
                amount: 10.0,
                currency: "USD",
                unit: UNIT_PLAN,
                source_url: "https://opencode.ai/docs/console/go/",
                checked_at: "2026-11-25",
                note: "",
            },
            PlanTierSpec {
                name: "Go Plus",
                amount: 40.0,
                currency: "USD",
                unit: UNIT_PLAN,
                source_url: "https://opencode.ai/docs/console/go/",
                checked_at: "2026-11-25",
                note: "",
            },
            PlanTierSpec {
                name: "Go Teams",
                amount: 20.0,
                currency: "USD",
                unit: UNIT_MEMBER,
                source_url: "https://opencode.ai/docs/console/go/",
                checked_at: "2026-11-25",
                note: "Per member per month; two-member minimum.",
            },
        ],
        "codex" => &[
            PlanTierSpec {
                name: "Plus",
                amount: 20.0,
                currency: "USD",
                unit: UNIT_PLAN,
                source_url: "https://help.openai.com/en/articles/6950777-what-is-chatgpt-plus",
                checked_at: "2026-11-25",
                note: "",
            },
            PlanTierSpec {
                name: "Pro 100",
                amount: 100.0,
                currency: "USD",
                unit: UNIT_PLAN,
                source_url: "https://help.openai.com/en/articles/9793128-what-is-chatgpt-pro",
                checked_at: "2026-11-25",
                note: "",
            },
            PlanTierSpec {
                name: "Pro 200",
                amount: 200.0,
                currency: "USD",
                unit: UNIT_PLAN,
                source_url: "https://help.openai.com/en/articles/9793128-what-is-chatgpt-pro",
                checked_at: "2026-11-25",
                note: "",
            },
            PlanTierSpec {
                name: "Pro 500",
                amount: 500.0,
                currency: "USD",
                unit: UNIT_PLAN,
                source_url: "https://help.openai.com/en/articles/9793128-what-is-chatgpt-pro",
                checked_at: "2026-11-25",
                note: "",
            },
        ],
        "claude" => &[
            PlanTierSpec {
                name: "Pro",
                amount: 20.0,
                currency: "USD",
                unit: UNIT_PLAN,
                source_url: "https://support.claude.com/en/articles/8325606-what-is-claude-pro",
                checked_at: "2026-11-25",
                note: "",
            },
            PlanTierSpec {
                name: "Max",
                amount: 100.0,
                currency: "USD",
                unit: UNIT_PLAN,
                source_url: "https://support.claude.com/en/articles/11049741-what-is-the-max-plan",
                checked_at: "2026-11-25",
                note: "",
            },
            PlanTierSpec {
                name: "Ultra",
                amount: 200.0,
                currency: "USD",
                unit: UNIT_PLAN,
                source_url:
                    "https://support.claude.com/en/articles/17728952-what-is-the-ultra-plan",
                checked_at: "2026-11-25",
                note: "",
            },
        ],
        "kimi" => &[
            PlanTierSpec {
                name: "Plus",
                amount: 99.0,
                currency: "CNY",
                unit: UNIT_PLAN,
                source_url: "https://www.kimi.com/en/help/membership/membership-pricing",
                checked_at: "2026-11-25",
                note: "China membership plan; Kimi Code included.",
            },
            PlanTierSpec {
                name: "Pro",
                amount: 199.0,
                currency: "CNY",
                unit: UNIT_PLAN,
                source_url: "https://www.kimi.com/en/help/membership/membership-pricing",
                checked_at: "2026-11-25",
                note: "China membership plan; Kimi Code included.",
            },
            PlanTierSpec {
                name: "Max",
                amount: 699.0,
                currency: "CNY",
                unit: UNIT_PLAN,
                source_url: "https://www.kimi.com/en/help/membership/membership-pricing",
                checked_at: "2026-11-25",
                note: "China membership plan; Kimi Code included.",
            },
            PlanTierSpec {
                name: "Ultra",
                amount: 1399.0,
                currency: "CNY",
                unit: UNIT_PLAN,
                source_url: "https://www.kimi.com/en/help/membership/membership-pricing",
                checked_at: "2026-11-25",
                note: "China membership plan; Kimi Code included.",
            },
        ],
        "bailian_token_plan" => &[
            PlanTierSpec {
                name: "Lite",
                amount: 39.0,
                currency: "CNY",
                unit: UNIT_PLAN,
                source_url: "https://docs.bailian.console.aliyun.com/zh/model-studio/token-plan-personal-overview",
                checked_at: "2026-12-13",
                note: "Personal Token Plan (20,000 Credits/month).",
            },
            PlanTierSpec {
                name: "Essential",
                amount: 79.0,
                currency: "CNY",
                unit: UNIT_PLAN,
                source_url: "https://docs.bailian.console.aliyun.com/zh/model-studio/token-plan-personal-overview",
                checked_at: "2026-12-13",
                note: "Personal Token Plan (45,000 Credits/month).",
            },
            PlanTierSpec {
                name: "Standard",
                amount: 139.0,
                currency: "CNY",
                unit: UNIT_PLAN,
                source_url: "https://docs.bailian.console.aliyun.com/zh/model-studio/token-plan-personal-overview",
                checked_at: "2026-12-13",
                note: "Personal Token Plan (80,000 Credits/month).",
            },
            PlanTierSpec {
                name: "Pro",
                amount: 312.0,
                currency: "CNY",
                unit: UNIT_PLAN,
                source_url: "https://docs.bailian.console.aliyun.com/zh/model-studio/token-plan-personal-overview",
                checked_at: "2026-12-13",
                note: "Personal Token Plan (200,000 Credits/month).",
            },
        ],
        "ark_coding_plan" => &[
            PlanTierSpec {
                name: "Lite",
                amount: 40.0,
                currency: "CNY",
                unit: UNIT_PLAN,
                source_url: "https://ark.volcengine.com/region:cn-beijing/docs/coding-plan-personal-plan-overview",
                checked_at: "2026-12-13",
                note: "",
            },
            PlanTierSpec {
                name: "Pro",
                amount: 200.0,
                currency: "CNY",
                unit: UNIT_PLAN,
                source_url: "https://ark.volcengine.com/region:cn-beijing/docs/coding-plan-personal-plan-overview",
                checked_at: "2026-12-13",
                note: "",
            },
        ],
        "minimax_mplan" => &[
            PlanTierSpec {
                name: "Go",
                amount: 49.0,
                currency: "CNY",
                unit: UNIT_PLAN,
                source_url: "https://platform.minimax.cn/docs/m-plan/faq",
                checked_at: "2026-12-13",
                note: "",
            },
            PlanTierSpec {
                name: "Explore",
                amount: 119.0,
                currency: "CNY",
                unit: UNIT_PLAN,
                source_url: "https://platform.minimax.cn/docs/m-plan/faq",
                checked_at: "2026-12-13",
                note: "",
            },
            PlanTierSpec {
                name: "Build",
                amount: 469.0,
                currency: "CNY",
                unit: UNIT_PLAN,
                source_url: "https://platform.minimax.cn/docs/m-plan/faq",
                checked_at: "2026-12-13",
                note: "",
            },
            PlanTierSpec {
                name: "Scale",
                amount: 1299.0,
                currency: "CNY",
                unit: UNIT_PLAN,
                source_url: "https://platform.minimax.cn/docs/m-plan/faq",
                checked_at: "2026-12-13",
                note: "",
            },
        ],
        "glm_coding_plan" => &[
            PlanTierSpec {
                name: "Lite",
                amount: 49.0,
                currency: "CNY",
                unit: UNIT_PLAN,
                source_url: "https://docs.bigmodel.cn/cn/coding-plan/overview",
                checked_at: "2026-12-13",
                note: "",
            },
            PlanTierSpec {
                name: "Pro",
                amount: 149.0,
                currency: "CNY",
                unit: UNIT_PLAN,
                source_url: "https://docs.bigmodel.cn/cn/coding-plan/overview",
                checked_at: "2026-12-13",
                note: "",
            },
            PlanTierSpec {
                name: "Max",
                amount: 469.0,
                currency: "CNY",
                unit: UNIT_PLAN,
                source_url: "https://docs.bigmodel.cn/cn/coding-plan/overview",
                checked_at: "2026-12-13",
                note: "",
            },
        ],
        "baidu_token_plan" => &[
            PlanTierSpec {
                name: "Mini",
                amount: 9.9,
                currency: "CNY",
                unit: UNIT_PLAN,
                source_url: "https://cloud.baidu.com/doc/qianfan-api/index.html",
                checked_at: "2026-12-13",
                note: "",
            },
            PlanTierSpec {
                name: "Lite",
                amount: 40.0,
                currency: "CNY",
                unit: UNIT_PLAN,
                source_url: "https://cloud.baidu.com/doc/qianfan-api/index.html",
                checked_at: "2026-12-13",
                note: "",
            },
            PlanTierSpec {
                name: "Pro",
                amount: 200.0,
                currency: "CNY",
                unit: UNIT_PLAN,
                source_url: "https://cloud.baidu.com/doc/qianfan-api/index.html",
                checked_at: "2026-12-13",
                note: "",
            },
            PlanTierSpec {
                name: "Max",
                amount: 600.0,
                currency: "CNY",
                unit: UNIT_PLAN,
                source_url: "https://cloud.baidu.com/doc/qianfan-api/index.html",
                checked_at: "2026-12-13",
                note: "",
            },
        ],
        "command_code" => &[
            PlanTierSpec {
                name: "Go",
                amount: 1.0,
                currency: "USD",
                unit: UNIT_PLAN,
                source_url: "https://commandcode.ai/docs/reference/cli/models",
                checked_at: "2026-12-13",
                note: "",
            },
            PlanTierSpec {
                name: "GOAT",
                amount: 10.0,
                currency: "USD",
                unit: UNIT_PLAN,
                source_url: "https://commandcode.ai/docs/reference/cli/models",
                checked_at: "2026-12-13",
                note: "",
            },
            PlanTierSpec {
                name: "Pro",
                amount: 20.0,
                currency: "USD",
                unit: UNIT_PLAN,
                source_url: "https://commandcode.ai/docs/reference/cli/models",
                checked_at: "2026-12-13",
                note: "",
            },
            PlanTierSpec {
                name: "Max 10×",
                amount: 100.0,
                currency: "USD",
                unit: UNIT_PLAN,
                source_url: "https://commandcode.ai/docs/reference/cli/models",
                checked_at: "2026-12-13",
                note: "",
            },
            PlanTierSpec {
                name: "Max 20×",
                amount: 200.0,
                currency: "USD",
                unit: UNIT_PLAN,
                source_url: "https://commandcode.ai/docs/reference/cli/models",
                checked_at: "2026-12-13",
                note: "",
            },
        ],
        "opendesign" => &[
            PlanTierSpec {
                name: "Go",
                amount: 10.0,
                currency: "USD",
                unit: UNIT_PLAN,
                source_url: "https://open-design.ai/pricing/",
                checked_at: "2026-12-13",
                note: "",
            },
            PlanTierSpec {
                name: "Go Plus",
                amount: 20.0,
                currency: "USD",
                unit: UNIT_PLAN,
                source_url: "https://open-design.ai/pricing/",
                checked_at: "2026-12-13",
                note: "",
            },
        ],
        "antigravity" => &[
            PlanTierSpec {
                name: "Google AI Plus",
                amount: 4.99,
                currency: "USD",
                unit: UNIT_PLAN,
                source_url: "https://antigravity.google",
                checked_at: "2026-12-13",
                note: "",
            },
            PlanTierSpec {
                name: "Google AI Pro",
                amount: 19.9,
                currency: "USD",
                unit: UNIT_PLAN,
                source_url: "https://antigravity.google",
                checked_at: "2026-12-13",
                note: "",
            },
            PlanTierSpec {
                name: "Google AI Ultra (5x)",
                amount: 99.99,
                currency: "USD",
                unit: UNIT_PLAN,
                source_url: "https://antigravity.google",
                checked_at: "2026-12-13",
                note: "",
            },
            PlanTierSpec {
                name: "Google AI Ultra (20x)",
                amount: 199.9,
                currency: "USD",
                unit: UNIT_PLAN,
                source_url: "https://antigravity.google",
                checked_at: "2026-12-13",
                note: "",
            },
        ],
        _ => &[],
    }
}

pub fn subscription_prices_catalog_json() -> Value {
    let providers = [
        "bailian_coding_plan",
        "bailian_token_plan",
        "ark_coding_plan",
        "tencent_coding_plan",
        "minimax_mplan",
        "glm_coding_plan",
        "baidu_token_plan",
        "opencode_go",
        "command_code",
        "opendesign",
        "antigravity",
        "codex",
        "claude",
        "kimi",
    ];
    let mut map = Map::new();
    for provider in providers {
        let rows: Vec<Value> = subscription_price_tiers(provider)
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "amount": t.amount,
                    "currency": t.currency,
                    "unit": t.unit,
                    "source_url": t.source_url,
                    "checked_at": t.checked_at,
                    "note": t.note,
                })
            })
            .collect();
        map.insert(provider.to_owned(), Value::Array(rows));
    }
    Value::Object(map)
}

pub fn classify_provider(
    provider_id: &str,
    plan_subscription_ids: &BTreeSet<String>,
) -> (&'static str, Option<String>) {
    let (role, sub) = routing::classify_provider(provider_id, plan_subscription_ids);
    (role.as_str(), sub)
}

pub fn companion_api_preset(subscription_id: &str) -> Value {
    routing::companion_api_preset(subscription_id).into()
}

pub fn resolve_companion_base_url(
    subscription_id: &str,
    custom_base_url: Option<&str>,
) -> Result<String, OAuthError> {
    routing::resolve_companion_url(
        subscription_id,
        custom_base_url,
        routing::BaseUrlLength::Characters,
    )
    .map_err(OAuthError::value_error)
}

pub fn oauth_subscription_specs_json() -> Vec<Value> {
    vec![
        json!({
            "provider_id": "codex",
            "name": "ChatGPT (Codex)",
            "brand": "openai",
            "method": OAUTH_METHOD,
            "multi_account": true,
            "key_console_url": "",
            "terms_url": "",
            "account_provider": "codex",
            "access_methods": [
                {
                    "method": OAUTH_METHOD,
                    "supported_runtimes": [TOFU_RUNTIME],
                    "multi_account": true,
                    "credential_owner": CREDENTIAL_TOFU,
                    "availability": AVAILABILITY_AVAILABLE,
                },
                {
                    "method": LOCAL_CLI_METHOD,
                    "supported_runtimes": ["codex_app_server"],
                    "multi_account": false,
                    "credential_owner": CREDENTIAL_VENDOR_CLI,
                    "availability": AVAILABILITY_AVAILABLE,
                }
            ]
        }),
        json!({
            "provider_id": "claude",
            "name": "Claude (Pro/Max)",
            "brand": "claude",
            "method": OAUTH_METHOD,
            "multi_account": false,
            "key_console_url": "",
            "terms_url": "",
            "account_provider": "claude",
            "access_methods": [
                {
                    "method": OAUTH_METHOD,
                    "supported_runtimes": [TOFU_RUNTIME],
                    "multi_account": false,
                    "credential_owner": CREDENTIAL_TOFU,
                    "availability": AVAILABILITY_AVAILABLE,
                },
                {
                    "method": LOCAL_CLI_METHOD,
                    "supported_runtimes": ["claude_code"],
                    "multi_account": false,
                    "credential_owner": CREDENTIAL_VENDOR_CLI,
                    "availability": AVAILABILITY_AVAILABLE,
                }
            ]
        }),
        json!({
            "provider_id": "kimi",
            "name": "Kimi Code",
            "brand": "kimi",
            "method": OAUTH_METHOD,
            "multi_account": false,
            "key_console_url": "https://www.kimi.com/code/console",
            "terms_url": "https://www.kimi.com/code/docs/en/kimi-code/models.html",
            "account_provider": "kimi",
            "access_methods": [
                {
                    "method": OAUTH_METHOD,
                    "supported_runtimes": [TOFU_RUNTIME],
                    "multi_account": false,
                    "credential_owner": CREDENTIAL_TOFU,
                    "availability": AVAILABILITY_AVAILABLE,
                },
                {
                    "method": PLAN_KEY_METHOD,
                    "supported_runtimes": [TOFU_RUNTIME],
                    "multi_account": true,
                    "credential_owner": CREDENTIAL_PLAN,
                    "availability": AVAILABILITY_AVAILABLE,
                }
            ]
        }),
        json!({
            "provider_id": "antigravity",
            "name": "Antigravity (Google)",
            "brand": "antigravity",
            "method": LOCAL_CLI_METHOD,
            "multi_account": false,
            "key_console_url": "",
            "terms_url": "",
            "account_provider": "antigravity",
            "access_methods": [
                {
                    "method": LOCAL_CLI_METHOD,
                    "supported_runtimes": ["acp"],
                    "multi_account": false,
                    "credential_owner": CREDENTIAL_VENDOR_CLI,
                    "availability": AVAILABILITY_AVAILABLE,
                }
            ]
        }),
    ]
}

pub fn build_plan_specs_from_templates(templates: &[Value]) -> Vec<Value> {
    let mut specs = Vec::new();
    for tpl in templates {
        let Some(obj) = tpl.as_object() else {
            continue;
        };
        if obj.get("category").and_then(Value::as_str) != Some("subscription") {
            continue;
        }
        let Some(subscription) = obj.get("subscription").and_then(Value::as_object) else {
            continue;
        };
        let key = py_str_or_empty(obj.get("key"));
        if key.is_empty() {
            continue;
        }
        let name = {
            let n = py_str_or_empty(obj.get("name"));
            if n.is_empty() {
                key.clone()
            } else {
                n
            }
        };
        let brand = {
            let b = py_str_or_empty(obj.get("brand"));
            if b.is_empty() {
                "generic".to_owned()
            } else {
                b
            }
        };
        let key_console_url = py_str_or_empty(subscription.get("key_console_url"));
        let terms_url = obj
            .get("catalog_source")
            .and_then(Value::as_object)
            .map(|cs| py_str_or_empty(cs.get("url")))
            .unwrap_or_default();
        let mut access_methods = vec![json!({
            "method": PLAN_KEY_METHOD,
            "supported_runtimes": [TOFU_RUNTIME],
            "multi_account": true,
            "credential_owner": CREDENTIAL_PLAN,
            "availability": AVAILABILITY_AVAILABLE,
        })];
        if key == "opencode_go" {
            access_methods.push(json!({
                "method": LOCAL_CLI_METHOD,
                "supported_runtimes": ["opencode_acp"],
                "multi_account": false,
                "credential_owner": CREDENTIAL_VENDOR_CLI,
                "availability": AVAILABILITY_AVAILABLE,
            }));
        } else if key == "command_code" {
            access_methods.push(json!({
                "method": LOCAL_CLI_METHOD,
                "supported_runtimes": ["command_code_acp"],
                "multi_account": false,
                "credential_owner": CREDENTIAL_VENDOR_CLI,
                "availability": AVAILABILITY_AVAILABLE,
            }));
        }
        specs.push(json!({
            "provider_id": key,
            "name": name,
            "brand": brand,
            "method": PLAN_KEY_METHOD,
            "multi_account": true,
            "key_console_url": key_console_url,
            "terms_url": terms_url,
            "account_provider": "",
            "access_methods": access_methods
        }));
    }
    specs
}

pub fn build_subscription_specs(templates: &[Value], include_folded: bool) -> Vec<Value> {
    let mut plans: Vec<Value> = build_plan_specs_from_templates(templates)
        .into_iter()
        .filter(|row| {
            let pid = row.get("provider_id").and_then(Value::as_str).unwrap_or("");
            include_folded || !is_folded_plan_template(pid)
        })
        .collect();
    plans.sort_by(|a, b| {
        let na = a
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase();
        let nb = b
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase();
        na.cmp(&nb)
    });
    let mut out = oauth_subscription_specs_json();
    out.extend(plans);
    out
}

// ── Subscription Pricing ──────────────────────────────────────────────────

pub fn extract_exchange_rate(pricing_data: Option<&Value>) -> Value {
    let Some(obj) = pricing_data.and_then(Value::as_object) else {
        return json!({"usdToCny": null, "source": "unavailable", "updatedAt": 0});
    };
    let rate_val = obj
        .get("usdRates")
        .and_then(Value::as_object)
        .and_then(|rates| rates.get("CNY"))
        .filter(|v| !v.is_null())
        .or_else(|| obj.get("usdToCny"));
    let rate = rate_val.and_then(as_finite_f64).filter(|&v| v > 0.0);
    let updated_at = obj
        .get("exchangeRateUpdated")
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        .unwrap_or(0);
    let source = obj
        .get("exchangeRateSource")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unavailable");
    json!({
        "usdToCny": rate,
        "source": source,
        "updatedAt": updated_at,
    })
}

fn amount_usd(amount: f64, currency: &str, rate: Option<f64>) -> Option<f64> {
    if currency == "USD" {
        return Some(round_dp(amount, 6));
    }
    if currency == "CNY" {
        if let Some(r) = rate {
            if r.is_finite() && r != 0.0 {
                return Some(round_dp(amount / r, 6));
            }
        }
    }
    None
}

fn tier_payload(tier: &PlanTierSpec, rate: Option<f64>) -> Value {
    let mut row = Map::new();
    row.insert("name".to_owned(), Value::String(tier.name.to_owned()));
    row.insert("amount".to_owned(), json!(tier.amount));
    row.insert(
        "currency".to_owned(),
        Value::String(tier.currency.to_owned()),
    );
    row.insert("period".to_owned(), Value::String(PERIOD_MONTH.to_owned()));
    row.insert("unit".to_owned(), Value::String(tier.unit.to_owned()));
    row.insert(
        "sourceUrl".to_owned(),
        Value::String(tier.source_url.to_owned()),
    );
    row.insert(
        "checkedAt".to_owned(),
        Value::String(tier.checked_at.to_owned()),
    );
    if let Some(usd) = amount_usd(tier.amount, tier.currency, rate) {
        row.insert("amountUsd".to_owned(), json!(usd));
    }
    if !tier.note.is_empty() {
        row.insert("note".to_owned(), Value::String(tier.note.to_owned()));
    }
    Value::Object(row)
}

pub fn subscription_price(
    provider: &str,
    rate: Option<f64>,
    selected_tier: Option<&str>,
    cleared: bool,
) -> Value {
    let tiers = subscription_price_tiers(provider);
    if tiers.is_empty() {
        return json!({
            "status": "unknown",
            "tiers": [],
            "missing": MISSING_NOT_PUBLISHED,
        });
    }
    let payload: Vec<Value> = tiers.iter().map(|t| tier_payload(t, rate)).collect();
    if cleared {
        return json!({
            "status": "unknown",
            "tiers": payload,
            "missing": MISSING_TIER_CLEARED,
        });
    }
    if let Some(sel) = selected_tier {
        let matched = payload
            .iter()
            .find(|t| t.get("name").and_then(Value::as_str) == Some(sel));
        let Some(matched) = matched else {
            return json!({
                "status": "unknown",
                "tiers": payload,
                "missing": MISSING_TIER_SELECTION_INVALID,
                "selectedTier": sel,
            });
        };
        if matched.get("amountUsd").is_none() {
            return json!({
                "status": "unknown",
                "tiers": payload,
                "missing": MISSING_EXCHANGE_RATE,
                "selectedTier": sel,
            });
        }
        return json!({
            "status": "known",
            "tiers": payload,
            "selected": matched,
            "selectionSource": "owner",
        });
    }
    if payload.len() > 1 {
        return json!({
            "status": "ambiguous",
            "tiers": payload,
            "missing": MISSING_TIER_UNKNOWN,
        });
    }
    if payload[0].get("amountUsd").is_none() {
        return json!({
            "status": "unknown",
            "tiers": payload,
            "missing": MISSING_EXCHANGE_RATE,
        });
    }
    json!({
        "status": "known",
        "tiers": payload,
        "selected": payload[0],
        "selectionSource": "published",
    })
}

pub fn build_subscription_pricing(
    subscriptions: &[Value],
    exchange: &Value,
    selections: Option<&Map<String, Value>>,
    detected: Option<&Map<String, Value>>,
) -> Value {
    let rate = exchange
        .get("usdToCny")
        .and_then(as_finite_f64)
        .filter(|&v| v > 0.0);
    let mut providers = Map::new();
    for row in subscriptions {
        let Some(row_obj) = row.as_object() else {
            continue;
        };
        let provider = py_str_or_empty(row_obj.get("provider"));
        if provider.is_empty() {
            continue;
        }
        let has_selection_key = selections.is_some_and(|s| s.contains_key(&provider));
        let raw_sel = selections.and_then(|s| s.get(&provider));
        let cleared = has_selection_key && raw_sel.is_some_and(Value::is_null);
        let mut selected_tier: Option<String> = if has_selection_key {
            raw_sel.and_then(Value::as_str).map(str::to_owned)
        } else {
            None
        };
        let detection = if !has_selection_key && !cleared {
            detected
                .and_then(|d| d.get(&provider))
                .and_then(Value::as_object)
        } else {
            None
        };
        let mut source: Option<&'static str> = if selected_tier.is_some() {
            Some("owner")
        } else {
            None
        };
        let mut basis = String::new();
        if source.is_none() {
            if let Some(det) = detection {
                if let Some(det_tier) = det
                    .get("tier")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    selected_tier = Some(det_tier.to_owned());
                    source = Some("provider");
                    basis = py_str_or_empty(det.get("basis"));
                }
            }
        }
        let mut pricing = subscription_price(&provider, rate, selected_tier.as_deref(), cleared)
            .as_object()
            .cloned()
            .unwrap_or_default();
        if let Some(src) = source {
            if pricing.get("status").and_then(Value::as_str) == Some("known") {
                pricing.insert("selectionSource".to_owned(), Value::String(src.to_owned()));
                if !basis.is_empty() {
                    pricing.insert("selectionBasis".to_owned(), Value::String(basis));
                }
            }
        }
        if !cleared {
            if let Some(note) = detection
                .and_then(|det| det.get("note"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                pricing.insert("detectionNote".to_owned(), Value::String(note.to_owned()));
            }
        }
        let account_count = row_obj
            .get("account_count")
            .and_then(as_exact_i64)
            .filter(|&n| n > 0)
            .unwrap_or(0);
        pricing.insert("accountCount".to_owned(), Value::from(account_count));
        if let Some(selected_usd) = pricing
            .get("selected")
            .and_then(Value::as_object)
            .and_then(|s| s.get("amountUsd"))
            .and_then(as_finite_f64)
        {
            if account_count > 0 {
                pricing.insert(
                    "monthlyPriceUsd".to_owned(),
                    json!(round_dp(selected_usd * account_count as f64, 6)),
                );
            } else {
                pricing.insert(
                    "missing".to_owned(),
                    Value::String(MISSING_ACCOUNT.to_owned()),
                );
            }
        }
        providers.insert(provider, Value::Object(pricing));
    }
    json!({
        "exchangeRate": exchange,
        "providers": Value::Object(providers),
    })
}

// ── Subscription Tiers ────────────────────────────────────────────────────

pub fn normalize_subscription_tiers(value: &Value) -> Result<Map<String, Value>, OAuthError> {
    routing::normalize_subscription_tiers(value)
        .map_err(|err| OAuthError::model_routing(err.message).with_field(err.field))
}

pub fn tier_selections(document: &Value) -> Map<String, Value> {
    document
        .as_object()
        .and_then(|doc| doc.get(TIER_FIELD))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

pub fn retain_private_tiers(
    candidate: &Value,
    current: &Value,
    tier_mutation: bool,
) -> Result<Value, OAuthError> {
    if tier_mutation {
        return Ok(candidate.clone());
    }
    let Some(cand_obj) = candidate.as_object() else {
        return Ok(candidate.clone());
    };
    let cur_obj = current.as_object();
    let empty_map = Value::Object(Map::new());
    let cur_tiers = cur_obj
        .and_then(|c| c.get(TIER_FIELD))
        .unwrap_or(&empty_map);
    if let Some(cand_tiers) = cand_obj.get(TIER_FIELD) {
        if cand_tiers != cur_tiers {
            return Err(OAuthError::model_routing(
                "Subscription tier selections require their lifecycle service",
            )
            .with_kind("subscription_tier_lifecycle_required"));
        }
    }
    if let Some(actual_cur) = cur_obj.and_then(|c| c.get(TIER_FIELD)) {
        let mut merged = cand_obj.clone();
        merged.insert(TIER_FIELD.to_owned(), actual_cur.clone());
        return Ok(Value::Object(merged));
    }
    Ok(candidate.clone())
}

pub fn selectable_tier_names(provider: &str) -> Result<Vec<&'static str>, OAuthError> {
    let tiers = subscription_price_tiers(provider);
    if tiers.len() < 2 {
        return Err(
            OAuthError::model_routing("This subscription publishes no selectable tier")
                .with_kind("subscription_tier_invalid")
                .with_field("tier"),
        );
    }
    Ok(tiers.iter().map(|t| t.name).collect())
}

pub fn validate_tier(provider: &str, tier: Option<&str>) -> Result<String, OAuthError> {
    let names = selectable_tier_names(provider)?;
    if let Some(t) = tier {
        if names.contains(&t) {
            return Ok(t.to_owned());
        }
    }
    Err(OAuthError::model_routing("Unknown subscription tier")
        .with_kind("subscription_tier_invalid")
        .with_field("tier"))
}

pub fn detect_codex_tier(subscriptions: &[Value], codex_token: Option<&Value>) -> Value {
    let codex_row = subscriptions.iter().find(|row| {
        row.as_object()
            .and_then(|o| o.get("provider"))
            .and_then(Value::as_str)
            == Some("codex")
    });
    let Some(codex_obj) = codex_row.and_then(Value::as_object) else {
        return json!({});
    };
    let connected = codex_obj
        .get("connected")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let account_count = codex_obj
        .get("account_count")
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        .unwrap_or(0);
    if !connected || account_count != 1 {
        return json!({});
    }
    let plan_type = codex_token
        .and_then(Value::as_object)
        .map(|t| {
            py_str_or_empty(t.get("plan_type"))
                .trim()
                .to_ascii_lowercase()
        })
        .unwrap_or_default();
    if plan_type.is_empty() {
        return json!({});
    }
    let names: Vec<&str> = subscription_price_tiers("codex")
        .iter()
        .map(|t| t.name)
        .collect();
    if plan_type == "plus" && names.contains(&"Plus") {
        return json!({
            "codex": {
                "tier": "Plus",
                "basis": "Codex token chatgpt_plan_type=plus",
            }
        });
    }
    if plan_type == "pro" {
        let candidates: Vec<&str> = names
            .iter()
            .copied()
            .filter(|n| n.starts_with("Pro "))
            .collect();
        if !candidates.is_empty() {
            return json!({
                "codex": {
                    "tier": null,
                    "note": format!(
                        "Codex token reports chatgpt_plan_type=pro, which matches {}; select the purchased one.",
                        candidates.join(", ")
                    ),
                }
            });
        }
    }
    json!({
        "codex": {
            "tier": null,
            "note": format!(
                "Codex token reports chatgpt_plan_type={plan_type}, which has no single published individual tier in the price catalogue."
            ),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn companion_projection_keeps_aliases_roles_and_character_limit() {
        let preset = companion_api_preset(" sub_credit_ sub_credit_oauth_codex ");
        assert_eq!(preset["provider_id"], "sub_credit_codex");
        assert_eq!(preset["default_base_url"], "https://api.openai.com/v1");
        assert_eq!(
            companion_api_preset("custom")["requires_custom_base_url"],
            true
        );
        let plans = BTreeSet::new();
        assert_eq!(
            classify_provider("local_cli:opencode", &plans),
            ("subscription_primary", Some("opencode_go".to_owned()))
        );
        assert_eq!(
            preferred_provider_rank("sub_credit_kimi", "kimi_code", &plans),
            1
        );
        let url = format!("https://x/{}", "界".repeat(2048 - "https://x/".len()));
        assert_eq!(resolve_companion_base_url("", Some(&url)).unwrap(), url);
        let err = resolve_companion_base_url("", Some(&format!("{url}a"))).unwrap_err();
        assert_eq!(err.message(), "base_url_invalid");
    }

    #[test]
    fn pricing_and_tier_validation_work() {
        let single = subscription_price("bailian_coding_plan", Some(7.2), None, false);
        assert_eq!(single["status"], "known");
        assert_eq!(single["selectionSource"], "published");

        let ambig = subscription_price("codex", Some(7.2), None, false);
        assert_eq!(ambig["status"], "ambiguous");
        assert_eq!(ambig["missing"], MISSING_TIER_UNKNOWN);

        let plus = subscription_price("codex", None, Some("Plus"), false);
        assert_eq!(plus["status"], "known");
        assert_eq!(plus["selected"]["amountUsd"], 20.0);

        assert_eq!(validate_tier("codex", Some("Pro 200")).unwrap(), "Pro 200");
        let bogus_err = validate_tier("codex", Some("Bogus")).unwrap_err();
        assert_eq!(bogus_err.error_type(), "ModelRoutingError");
        assert_eq!(bogus_err.message(), "Unknown subscription tier");
        assert_eq!(
            bogus_err.to_response_map().get("kind"),
            Some(&json!("subscription_tier_invalid"))
        );
        assert_eq!(
            bogus_err.to_response_map().get("field"),
            Some(&json!("tier"))
        );

        let single_tier_err = validate_tier("bailian_coding_plan", Some("Pro")).unwrap_err();
        assert_eq!(
            single_tier_err.message(),
            "This subscription publishes no selectable tier"
        );
        assert_eq!(
            single_tier_err.to_response_map().get("kind"),
            Some(&json!("subscription_tier_invalid"))
        );
    }

    #[test]
    fn detect_codex_tier_handles_plus_ambiguous_pro_team_and_multi_account_guard() {
        let subs = vec![json!({"provider": "codex", "connected": true, "account_count": 1})];
        let plus = detect_codex_tier(&subs, Some(&json!({"plan_type": "plus"})));
        assert_eq!(plus["codex"]["tier"], "Plus");
        let pro = detect_codex_tier(&subs, Some(&json!({"plan_type": "pro"})));
        assert!(pro["codex"]["tier"].is_null());
        assert!(pro["codex"]["note"].as_str().unwrap().contains("Pro 100"));
        let team = detect_codex_tier(&subs, Some(&json!({"plan_type": "team"})));
        assert!(team["codex"]["tier"].is_null());
        assert!(team["codex"]["note"]
            .as_str()
            .unwrap()
            .contains("chatgpt_plan_type=team"));

        // Multi-account or disconnected codex never guesses a single tier.
        let multi = vec![json!({"provider": "codex", "connected": true, "account_count": 2})];
        assert_eq!(
            detect_codex_tier(&multi, Some(&json!({"plan_type": "plus"}))),
            json!({})
        );
        let disconnected =
            vec![json!({"provider": "codex", "connected": false, "account_count": 1})];
        assert_eq!(
            detect_codex_tier(&disconnected, Some(&json!({"plan_type": "plus"}))),
            json!({})
        );
    }

    #[test]
    fn pricing_fallback_multi_account_aggregation_and_tier_mutation_guards() {
        // Missing exchange rate marks CNY-denominated plan as exchange_rate_unavailable.
        let no_fx = subscription_price("bailian_coding_plan", None, None, false);
        assert_eq!(no_fx["status"], "unknown");
        assert_eq!(no_fx["missing"], MISSING_EXCHANGE_RATE);

        // Cleared selection overrides provider detection and sets tier_cleared.
        let cleared = subscription_price("codex", None, Some("Plus"), true);
        assert_eq!(cleared["status"], "unknown");
        assert_eq!(cleared["missing"], MISSING_TIER_CLEARED);

        // Invalid owner selection surfaces tier_selection_invalid.
        let invalid_sel = subscription_price("codex", None, Some("Enterprise"), false);
        assert_eq!(invalid_sel["status"], "unknown");
        assert_eq!(invalid_sel["missing"], MISSING_TIER_SELECTION_INVALID);

        // Unpublished provider surfaces not_published.
        let unpublished = subscription_price("unknown_vendor", Some(7.2), None, false);
        assert_eq!(unpublished["missing"], MISSING_NOT_PUBLISHED);

        // build_subscription_pricing aggregates monthlyPriceUsd across multiple accounts,
        // applies owner > provider detection precedence, and flags account_not_connected when 0.
        let exchange = extract_exchange_rate(Some(&json!({
            "usdRates": {"CNY": 7.2},
            "exchangeRateSource": "ecb",
            "exchangeRateUpdated": 1_700_000_000
        })));
        assert_eq!(exchange["usdToCny"], 7.2);
        let selections = json!({"codex": "Pro 100", "claude": null})
            .as_object()
            .unwrap()
            .clone();
        let detected = json!({
            "codex": {"tier": "Plus", "basis": "ignored because owner selected"},
            "claude": {"tier": "Pro", "note": "cleared suppresses detection"}
        })
        .as_object()
        .unwrap()
        .clone();
        let subs = vec![
            json!({"provider": "codex", "account_count": 3}),
            json!({"provider": "claude", "account_count": 1}),
            json!({"provider": "bailian_coding_plan", "account_count": 0}),
        ];
        let pricing =
            build_subscription_pricing(&subs, &exchange, Some(&selections), Some(&detected));
        assert_eq!(pricing["providers"]["codex"]["monthlyPriceUsd"], 300.0);
        assert_eq!(pricing["providers"]["codex"]["selectionSource"], "owner");
        assert_eq!(
            pricing["providers"]["claude"]["missing"],
            MISSING_TIER_CLEARED
        );
        assert!(pricing["providers"]["claude"]
            .get("detectionNote")
            .is_none());
        assert_eq!(
            pricing["providers"]["bailian_coding_plan"]["missing"],
            MISSING_ACCOUNT
        );

        // Private tier guard blocks direct mutation outside tier lifecycle service.
        let cur = json!({"subscription_tiers": {"codex": "Plus"}});
        let tampered = json!({"subscription_tiers": {"codex": "Pro 200"}});
        let guard_err = retain_private_tiers(&tampered, &cur, false).unwrap_err();
        assert_eq!(
            guard_err.to_response_map().get("kind"),
            Some(&json!("subscription_tier_lifecycle_required"))
        );
        // Omitting subscription_tiers in candidate restores current private tiers.
        let restored = retain_private_tiers(&json!({"other": 1}), &cur, false).unwrap();
        assert_eq!(restored["subscription_tiers"]["codex"], "Plus");

        // Provider classification and channel ranking.
        let plan_ids = BTreeSet::from(["opencode_go".to_owned()]);
        assert_eq!(
            classify_provider("oauth_codex", &plan_ids),
            ("subscription_primary", Some("codex".to_owned()))
        );
        assert_eq!(
            classify_provider("sub_credit_codex", &plan_ids),
            ("subscription_api_credit", Some("codex".to_owned()))
        );
        assert_eq!(
            preferred_provider_rank("sub_credit_codex", "oauth_codex", &plan_ids),
            1
        );
        assert_eq!(channel_tier("oauth_codex", &plan_ids), 0);
        assert_eq!(channel_tier("sub_credit_codex", &plan_ids), 1);
        assert_eq!(channel_tier("openrouter", &plan_ids), 2);

        // normalize_subscription_tiers rejects bad provider pattern and control chars.
        assert_eq!(
            normalize_subscription_tiers(&json!({"BAD_PROVIDER": "Plus"}))
                .unwrap_err()
                .to_response_map()
                .get("field"),
            Some(&json!(TIER_FIELD))
        );
        assert_eq!(
            normalize_subscription_tiers(&json!({"codex": "Plus\n"}))
                .unwrap_err()
                .to_response_map()
                .get("field"),
            Some(&json!(TIER_FIELD))
        );
    }
}
