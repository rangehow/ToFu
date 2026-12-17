//! Admin-initiated Afdian order verification. Only the merchant server queries
//! the provider. No callback, browser assertion or checkout redirect can issue a key.
use super::{plans_catalog, AdminMintRequest, CommercialTier};
use crate::licensing::admin::{Currency, Payment, PaymentSource};
use crate::routes::{billing, execution, http_client, now_seconds, NativeRoutes};
use http::StatusCode;
use serde::Deserialize;
use serde_json::{json, Value};
use tofu_resource_fabric::cloud_drive::md5_hex;

#[derive(Deserialize)]
struct Merchant {
    #[serde(default)]
    user_id: String,
    #[serde(default)]
    token: String,
    #[serde(default)]
    early_bird_sku: String,
}

impl Merchant {
    fn configuration(&self) -> (bool, bool) {
        // Only check local mistakes. A syntactically plausible value is not proof
        // that an order belongs to this shop or SKU.
        let filled = |value: &str| {
            !value.is_empty()
                && !value.contains(['<', '>'])
                && !value.chars().any(|c| c.is_whitespace() || c.is_control())
                && !value.contains("://")
        };
        let sku = &self.early_bird_sku;
        (
            filled(&self.user_id) && filled(&self.token),
            filled(sku) && !sku.contains(['/', '?', '#']),
        )
    }
}

type Failure = (StatusCode, &'static str, &'static str);
const UNAVAILABLE: Failure = (
    StatusCode::BAD_GATEWAY,
    "afdian_unavailable",
    "Afdian order lookup failed. Check merchant credentials and retry.",
);
const MISMATCH: Failure = (
    StatusCode::UNPROCESSABLE_ENTITY,
    "afdian_order_mismatch",
    "Expected one paid Early Bird Pro item at the listed CNY price.",
);

fn signed_body(merchant: &Merchant, params: &str, ts: u64) -> Vec<u8> {
    // Afdian /api/open/query-order requires its legacy MD5 request signature.
    let sign = md5_hex(
        format!(
            "{}params{params}ts{ts}user_id{}",
            merchant.token, merchant.user_id
        )
        .as_bytes(),
    );
    json!({"user_id":merchant.user_id, "params":params, "ts":ts, "sign":sign})
        .to_string()
        .into_bytes()
}

fn parse_fen(value: &str) -> Option<u64> {
    let (units, fraction) = value.split_once('.').unwrap_or((value, ""));
    if units.is_empty()
        || fraction.len() > 2
        || !units
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let fen = match fraction.len() {
        0 => 0,
        1 => fraction.parse::<u64>().ok()? * 10,
        _ => fraction.parse::<u64>().ok()?,
    };
    units
        .parse::<u64>()
        .ok()?
        .checked_mul(100)?
        .checked_add(fen)
}

fn verified_request(reply: &Value, sku: &str, number: &str) -> Result<AdminMintRequest, Failure> {
    if reply["ec"] != 200 {
        return Err(UNAVAILABLE);
    }
    let [order] = reply["data"]["list"]
        .as_array()
        .ok_or(UNAVAILABLE)?
        .as_slice()
    else {
        return Err(MISMATCH);
    };
    let [item] = order["sku_detail"].as_array().ok_or(MISMATCH)?.as_slice() else {
        return Err(MISMATCH);
    };
    let amount_minor = plans_catalog()
        .as_array()
        .and_then(|plans| plans.iter().find(|plan| plan["tier"] == "pro"))
        .and_then(|plan| plan["earlyBirdCny"].as_u64())
        .and_then(|price| price.checked_mul(100))
        .ok_or(UNAVAILABLE)?;
    if order["out_trade_no"] != number
        || order["status"] != 2
        || order["product_type"] != 1
        || item["sku_id"] != sku
        || item["count"] != 1
        || order["total_amount"].as_str().and_then(parse_fen) != Some(amount_minor)
    {
        return Err(MISMATCH);
    }
    Ok(AdminMintRequest {
        tier: CommercialTier::Pro,
        owner_prefix: "pro_earlybird".to_owned(),
        tenant_id: None,
        display_name: None,
        billing_email: None,
        seats: Some(1),
        max_devices: None,
        days: Some(365),
        grace_days: Some(0),
        order_ref: Some(number.to_owned()),
        note: None,
        count: Some(1),
        payment: Some(Payment {
            currency: Currency::Cny,
            amount_minor,
            cost_minor: None,
        }),
        payment_source: PaymentSource::Afdian,
    })
}

async fn settings(routes: &NativeRoutes) -> Option<Merchant> {
    let mut config = billing::read_payments_settings_async(routes.config_dir()).await;
    config
        .remove("afdian")
        .and_then(|value| serde_json::from_value::<Merchant>(value).ok())
}

pub(super) async fn configuration(routes: &NativeRoutes) -> (bool, bool) {
    settings(routes)
        .await
        .map(|m| m.configuration())
        .unwrap_or_default()
}

pub(super) async fn lookup(
    routes: &NativeRoutes,
    number: &str,
) -> Result<AdminMintRequest, Failure> {
    if number.is_empty() || number.len() > 120 || !number.bytes().all(|b| b.is_ascii_digit()) {
        return Err((
            StatusCode::BAD_REQUEST,
            "invalid_afdian_order",
            "Expected one numeric Afdian order number.",
        ));
    }
    let merchant = settings(routes)
        .await
        .filter(|m| m.configuration() == (true, true))
        .ok_or((
            StatusCode::SERVICE_UNAVAILABLE,
            "afdian_not_configured",
            "Configure payments.json afdian.user_id, token and early_bird_sku on the issuer.",
        ))?;
    let params = json!({"out_trade_no":number}).to_string();
    let body = signed_body(&merchant, &params, now_seconds() as u64);
    let response = http_client::request_bytes(
        "POST",
        "https://afdian.com/api/open/query-order",
        &[("Content-Type".into(), "application/json".into())],
        Some(body),
        execution::AUXILIARY_TIMEOUT_SECS,
        false,
        execution::MAX_AUXILIARY_RESPONSE_BYTES,
    )
    .await
    .map_err(|_| UNAVAILABLE)?;
    if response.status != 200 {
        return Err(UNAVAILABLE);
    }
    let reply = serde_json::from_slice(&response.body).map_err(|_| UNAVAILABLE)?;
    verified_request(&reply, &merchant.early_bird_sku, number)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preflight_distinguishes_missing_credentials_and_sku() {
        for (fields, status) in [
            (json!({"early_bird_sku":"demo"}), (false, true)),
            (
                json!({"user_id":"demo","token":"<merchant-api-token>","early_bird_sku":"demo"}),
                (false, true),
            ),
            (
                json!({"user_id":"demo","token":"fixture","early_bird_sku":"  "}),
                (true, false),
            ),
            (json!({"user_id":"demo","token":"fixture"}), (true, false)),
        ] {
            let settings: Merchant = serde_json::from_value(fields).unwrap();
            assert_eq!(settings.configuration(), status);
        }
    }

    #[test]
    fn provider_signature_matches_published_vector_without_exposing_token() {
        let merchant = Merchant {
            user_id: "abc".into(),
            token: "123".into(),
            early_bird_sku: "sku".into(),
        };
        let body: Value =
            serde_json::from_slice(&signed_body(&merchant, r#"{"a":333}"#, 1624339905)).unwrap();
        assert_eq!(body["sign"], "a4acc28b81598b7e5d84ebdc3e91710c");
        assert!(body.get("token").is_none());
    }

    #[test]
    fn only_exact_single_paid_digital_product_mints_a_personal_annual_license() {
        let reply = json!({"ec":200,"data":{"list":[{
            "out_trade_no":"123","status":2,"product_type":1,
            "total_amount":"199.00","show_amount":"199.00","remark":"lab",
            "sku_detail":[{"sku_id":"annual","count":1}]
        }]}});
        let req = verified_request(&reply, "annual", "123").unwrap();
        assert_eq!(req.tier, CommercialTier::Pro);
        assert_eq!(req.days, Some(365));
        assert_eq!(req.grace_days, Some(0));
        assert_eq!(req.payment.unwrap().amount_minor, 19900);
        for (field, value) in [
            ("out_trade_no", json!("124")),
            ("status", json!(1)),
            ("product_type", json!(0)),
            ("total_amount", json!("0.00")),
            ("total_amount", json!("199.001")),
            ("sku_detail", json!([{"sku_id":"other","count":1}])),
            ("sku_detail", json!([{"sku_id":"annual","count":2}])),
            ("sku_detail", json!([{"sku_id":"annual","count":1},{}])),
        ] {
            let mut wrong = reply.clone();
            wrong["data"]["list"][0][field] = value;
            assert_eq!(
                verified_request(&wrong, "annual", "123").unwrap_err(),
                MISMATCH
            );
        }
        assert_eq!(
            verified_request(&json!({"ec":400005}), "annual", "123").unwrap_err(),
            UNAVAILABLE
        );
    }
}
