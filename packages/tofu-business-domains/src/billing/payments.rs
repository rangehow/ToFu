//! Pure-Rust payment amount arithmetic (arbitrary-precision decimal + ROUND_HALF_EVEN),
//! Stripe HMAC-SHA256 signature & event admission, Alipay protocol admission, and
//! payment record command preparation.

use std::sync::OnceLock;

use base64::Engine as _;
use hmac::{Hmac, Mac};
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::billing::core_ops::{command_id, py_json_dumps, stable_id, MICRO_PER_USD};
use crate::error::{RpcError, RpcResult};
use crate::schema::{as_strict_i64, canonical_sha256_utf8, sha256_hex};

type HmacSha256 = Hmac<Sha256>;

const MAX_PAYMENT_INTEGER: i64 = i64::MAX;

fn alipay_amount_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9]+(?:\.[0-9]{1,2})?$").unwrap())
}

// ── Arbitrary-precision positive decimal (value = digits * 10^exp) ───────────

#[derive(Debug, Clone)]
struct PositiveDec {
    /// Base-10 digits (most-significant first), stripped of leading zeros, non-empty, nonzero.
    digits: Vec<u8>,
    /// Decimal exponent (so value = int(digits) * 10^exp).
    exp: i64,
}

fn parse_positive_decimal(raw: &str, field: &str) -> RpcResult<PositiveDec> {
    let err = || RpcError::value_error(format!("{field} must be a finite positive decimal"));
    let s = raw.trim();
    if s.is_empty() {
        return Err(err());
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut neg = false;
    if bytes[i] == b'+' {
        i += 1;
    } else if bytes[i] == b'-' {
        neg = true;
        i += 1;
    }
    if i >= bytes.len() {
        return Err(err());
    }
    let rest = &s[i..];
    // Reject NaN, Infinity, etc.
    let lower = rest.to_ascii_lowercase();
    if lower.starts_with("inf") || lower.starts_with("nan") || lower.starts_with("snan") {
        return Err(err());
    }
    let (mantissa, exp_part) = match rest.find(['e', 'E']) {
        Some(pos) => (&rest[..pos], Some(&rest[pos + 1..])),
        None => (rest, None),
    };
    if mantissa.is_empty() {
        return Err(err());
    }
    let mut digits: Vec<u8> = Vec::with_capacity(mantissa.len());
    let mut seen_dot = false;
    let mut frac_digits: i64 = 0;
    let mut seen_digit = false;
    for b in mantissa.bytes() {
        if b == b'.' {
            if seen_dot {
                return Err(err());
            }
            seen_dot = true;
        } else if b.is_ascii_digit() {
            seen_digit = true;
            if seen_dot {
                frac_digits += 1;
            }
            if !digits.is_empty() || b != b'0' {
                digits.push(b - b'0');
            }
        } else {
            return Err(err());
        }
    }
    if !seen_digit {
        return Err(err());
    }
    let exp_parsed: i64 = match exp_part {
        None => 0,
        Some(ep) => {
            if ep.is_empty() {
                return Err(err());
            }
            let (esign, edigits) = if let Some(r) = ep.strip_prefix('+') {
                (1i64, r)
            } else if let Some(r) = ep.strip_prefix('-') {
                (-1i64, r)
            } else {
                (1i64, ep)
            };
            if edigits.is_empty() || !edigits.bytes().all(|b| b.is_ascii_digit()) {
                return Err(err());
            }
            // Clamp huge exponents to sentinel so overflow is cleanly detected as out-of-range.
            let mag = edigits.parse::<i64>().unwrap_or(i64::MAX / 4);
            esign.saturating_mul(mag)
        }
    };
    if neg || digits.is_empty() {
        return Err(err());
    }
    // Strip trailing zeros from digits while adjusting exponent.
    let mut exp = exp_parsed.saturating_sub(frac_digits);
    while digits.len() > 1 && *digits.last().unwrap() == 0 {
        digits.pop();
        exp = exp.saturating_add(1);
    }
    Ok(PositiveDec { digits, exp })
}

/// Multiply big-endian decimal `digits` by `u128` multiplier, returning big-endian decimal digits.
fn mul_digits_u128(digits: &[u8], mult: u128) -> Vec<u8> {
    if mult == 0 {
        return vec![0];
    }
    let mut rev: Vec<u8> = Vec::with_capacity(digits.len() + 40);
    let mut carry: u128 = 0;
    for &d in digits.iter().rev() {
        let prod = (d as u128) * mult + carry;
        rev.push((prod % 10) as u8);
        carry = prod / 10;
    }
    while carry > 0 {
        rev.push((carry % 10) as u8);
        carry /= 10;
    }
    rev.reverse();
    while rev.len() > 1 && rev[0] == 0 {
        rev.remove(0);
    }
    rev
}

/// Scale positive decimal `dec` by `multiplier > 0`, apply ROUND_HALF_EVEN to integral value,
/// check `exact` if requested, and verify `0 < result <= i64::MAX`.
fn scaled_integer(dec: &PositiveDec, multiplier: u128, field: &str, exact: bool) -> RpcResult<i64> {
    let prod = mul_digits_u128(&dec.digits, multiplier);
    let exp = dec.exp;

    // Effective order of magnitude = prod.len() + exp (number of integer digits).
    // MAX_PAYMENT_INTEGER = 9_223_372_036_854_775_807 has 19 digits.
    let int_digits_est: i128 = (prod.len() as i128) + (exp as i128);
    if int_digits_est > 20 {
        return Err(RpcError::value_error(format!(
            "{field} must fit a positive signed 64-bit integer"
        )));
    }
    if int_digits_est < 0 {
        // Value < 0.1 — rounds to 0, or non-integer if exact.
        if exact {
            return Err(RpcError::value_error(format!(
                "{field} must contain whole minor units"
            )));
        }
        return Err(RpcError::value_error(format!(
            "{field} must fit a positive signed 64-bit integer"
        )));
    }

    let integer: i128 = if exp >= 0 {
        let mut v: i128 = 0;
        for &d in &prod {
            v = v * 10 + (d as i128);
            if v > MAX_PAYMENT_INTEGER as i128 {
                return Err(RpcError::value_error(format!(
                    "{field} must fit a positive signed 64-bit integer"
                )));
            }
        }
        for _ in 0..exp {
            v = v.saturating_mul(10);
            if v > MAX_PAYMENT_INTEGER as i128 {
                return Err(RpcError::value_error(format!(
                    "{field} must fit a positive signed 64-bit integer"
                )));
            }
        }
        v
    } else {
        // Fractional digits = (-exp) as usize.
        let frac_len = (-exp) as usize;
        let (int_slice, frac_first, frac_rest_nonzero): (&[u8], u8, bool) = if frac_len < prod.len()
        {
            let split = prod.len() - frac_len;
            let int_s = &prod[..split];
            let f0 = prod[split];
            let rest_nz = prod[split + 1..].iter().any(|&d| d != 0);
            (int_s, f0, rest_nz)
        } else if frac_len == prod.len() {
            (&[], prod[0], prod[1..].iter().any(|&d| d != 0))
        } else {
            // Leading zeros after decimal point: first fractional digit is 0, rest nonzero.
            (&[], 0, true)
        };

        let has_frac = frac_first != 0 || frac_rest_nonzero;
        if exact && has_frac {
            return Err(RpcError::value_error(format!(
                "{field} must contain whole minor units"
            )));
        }
        let mut base: i128 = 0;
        for &d in int_slice {
            base = base * 10 + (d as i128);
        }
        let round_up = if frac_first > 5 {
            true
        } else if frac_first < 5 {
            false
        } else if frac_rest_nonzero {
            true
        } else {
            // Exact halfway: ROUND_HALF_EVEN rounds up iff base is odd.
            (base & 1) == 1
        };
        if round_up {
            base + 1
        } else {
            base
        }
    };

    if integer <= 0 || integer > MAX_PAYMENT_INTEGER as i128 {
        return Err(RpcError::value_error(format!(
            "{field} must fit a positive signed 64-bit integer"
        )));
    }
    Ok(integer as i64)
}

fn value_to_decimal_str(v: &Value, field: &str) -> RpcResult<String> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        _ => Err(RpcError::value_error(format!(
            "{field} must be a finite positive decimal"
        ))),
    }
}

pub fn positive_decimal_op(payload: &Value) -> RpcResult<Value> {
    let field = payload
        .get("field")
        .and_then(Value::as_str)
        .unwrap_or("value");
    let raw = payload.get("value").unwrap_or(&Value::Null);
    let s = value_to_decimal_str(raw, field)?;
    let _ = parse_positive_decimal(&s, field)?;
    Ok(Value::String(s.trim().to_owned()))
}

pub fn credit_micro_op(payload: &Value) -> RpcResult<Value> {
    let amount_minor = payload.get("amount_minor").and_then(as_strict_i64);
    let Some(amount_minor) = amount_minor.filter(|&v| v > 0) else {
        return Err(RpcError::value_error(
            "amount_minor must be a positive signed 64-bit integer",
        ));
    };
    let rate_raw = payload.get("rate").unwrap_or(&Value::Null);
    let rate_str = value_to_decimal_str(rate_raw, "credit_micro")?;
    let dec = parse_positive_decimal(&rate_str, "credit_micro")?;
    let mult = (amount_minor as u128) * (MICRO_PER_USD as u128);
    let out = scaled_integer(&dec, mult, "credit_micro", false)?;
    Ok(json!(out))
}

pub fn yuan_to_minor_op(payload: &Value) -> RpcResult<Value> {
    let raw = payload.get("value").unwrap_or(&Value::Null);
    let s = value_to_decimal_str(raw, "amount_yuan")?;
    let dec = parse_positive_decimal(&s, "amount_yuan")?;
    let out = scaled_integer(&dec, 100u128, "amount_minor", true)?;
    Ok(json!(out))
}

// ── Payment record command preparation (`payments/_common.py`) ───────────────

pub fn prepare_record_op(payload: &Value) -> RpcResult<Value> {
    let status = payload
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("pending");
    if status != "pending" && status != "settled" && status != "failed" {
        return Err(RpcError::value_error("invalid payment status"));
    }
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("");
    let provider_id = payload
        .get("provider_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let require_provider_id = payload
        .get("require_provider_id")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if require_provider_id && provider_id.is_empty() {
        return Err(RpcError::value_error(
            "provider_id is required for an idempotent payment",
        ));
    }
    let payment_id = match payload.get("payment_id").and_then(Value::as_str) {
        Some(pid) if !pid.is_empty() => pid.to_owned(),
        _ => stable_id("pay_", &[provider.to_owned(), provider_id.to_owned()]),
    };
    let amount_minor = payload
        .get("amount_minor")
        .and_then(as_strict_i64)
        .ok_or_else(|| {
            RpcError::value_error("amount_minor must be a positive signed 64-bit integer")
        })?;
    let rate_raw = payload.get("rate").unwrap_or(&Value::Null);
    let rate_str = value_to_decimal_str(rate_raw, "credit_per_minor_unit")?;
    let dec = parse_positive_decimal(&rate_str, "credit_per_minor_unit")?;
    if amount_minor <= 0 {
        return Err(RpcError::value_error(
            "amount_minor must be a positive signed 64-bit integer",
        ));
    }
    let credit = scaled_integer(
        &dec,
        (amount_minor as u128) * (MICRO_PER_USD as u128),
        "credit_micro",
        false,
    )?;
    let user_id = payload.get("user_id").and_then(Value::as_str).unwrap_or("");
    let currency = payload
        .get("currency")
        .and_then(Value::as_str)
        .unwrap_or("");
    let raw = payload
        .get("raw")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let cmd_payload = json!({
        "id": payment_id,
        "user_id": user_id,
        "provider": provider,
        "provider_id": provider_id,
        "amount_minor": amount_minor,
        "currency": currency,
        "credit_micro": credit,
        "status": status,
        "raw": Value::Object(raw),
    });
    let cmd_id = command_id("billing.payment.record", &cmd_payload)?;
    Ok(json!({
        "command_id": cmd_id,
        "payload": cmd_payload,
    }))
}

pub fn prepare_bind_op(payload: &Value) -> RpcResult<Value> {
    let mut body = Map::new();
    for k in [
        "payment_id",
        "user_id",
        "provider",
        "provider_id",
        "amount_minor",
        "currency",
    ] {
        if let Some(v) = payload.get(k) {
            body.insert(k.to_owned(), v.clone());
        }
    }
    if let Some(ls) = payload.get("legacy_session_id").and_then(Value::as_str) {
        if !ls.is_empty() {
            body.insert("legacy_session_id".to_owned(), Value::String(ls.to_owned()));
        }
    }
    let val = Value::Object(body);
    let cmd_id = command_id("billing.payment.bind", &val)?;
    Ok(json!({
        "command_id": cmd_id,
        "payload": val,
    }))
}

pub fn prepare_settle_op(payload: &Value) -> RpcResult<Value> {
    let payment_id = payload
        .get("payment_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if payment_id.is_empty() {
        return Err(RpcError::value_error("payment_id required"));
    }
    let raw = payload.get("raw").cloned().unwrap_or(Value::Null);
    let raw_digest_full = if raw.is_null() {
        sha256_hex(b"")
    } else {
        canonical_sha256_utf8(&raw).map_err(RpcError::value_error)?
    };
    let raw_digest = raw_digest_full[..16].to_owned();
    let ledger_id = stable_id("led_", &["payment".to_owned(), payment_id.to_owned()]);
    let cmd_id = stable_id(
        "cmd_",
        &[
            "billing.payment.settle".to_owned(),
            payment_id.to_owned(),
            raw_digest,
        ],
    );
    Ok(json!({
        "command_id": cmd_id,
        "payload": {
            "payment_id": payment_id,
            "raw": raw,
            "ledger_id": ledger_id,
        }
    }))
}

// ── Stripe signature verification & payment facts ────────────────────────────

pub fn stripe_verify_signature_op(payload: &Value) -> RpcResult<Value> {
    let sig_header = payload
        .get("sig_header")
        .and_then(Value::as_str)
        .unwrap_or("");
    let secret = payload.get("secret").and_then(Value::as_str).unwrap_or("");
    if sig_header.is_empty() || secret.is_empty() {
        return Ok(Value::Bool(false));
    }
    let payload_b64 = payload
        .get("payload_b64")
        .and_then(Value::as_str)
        .unwrap_or("");
    let raw_bytes = base64::engine::general_purpose::STANDARD
        .decode(payload_b64)
        .unwrap_or_default();
    let now_ts = payload.get("now_ts").and_then(Value::as_i64).unwrap_or(0);
    let tolerance = payload
        .get("tolerance")
        .and_then(Value::as_i64)
        .unwrap_or(300);

    let mut timestamps: Vec<&str> = Vec::new();
    let mut signatures: Vec<&str> = Vec::new();
    for item in sig_header.split(',') {
        let trimmed = item.trim();
        let Some((name, val)) = trimmed.split_once('=') else {
            return Ok(Value::Bool(false));
        };
        if name == "t" {
            timestamps.push(val);
        } else if name == "v1" {
            signatures.push(val);
        }
    }
    if timestamps.len() != 1 || signatures.is_empty() {
        return Ok(Value::Bool(false));
    }
    let ts_str = timestamps[0];
    if !ts_str.is_ascii() || ts_str.is_empty() || !ts_str.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(Value::Bool(false));
    }
    let Ok(ts_val) = ts_str.parse::<i128>() else {
        return Ok(Value::Bool(false));
    };
    if (ts_val - (now_ts as i128)).abs() > (tolerance as i128) {
        return Ok(Value::Bool(false));
    }

    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key size");
    mac.update(ts_str.as_bytes());
    mac.update(b".");
    mac.update(&raw_bytes);
    let expected = hex::encode(mac.finalize().into_bytes());

    let matched = signatures.iter().any(|sig| {
        sig.is_ascii()
            && sig.len() == expected.len()
            && bool::from(expected.as_bytes().ct_eq(sig.as_bytes()))
    });
    Ok(Value::Bool(matched))
}

pub fn validate_currency_code(v: &Value) -> RpcResult<String> {
    let Some(s) = v.as_str() else {
        return Err(RpcError::value_error("expected currency code"));
    };
    if s.len() != 3 || !s.is_ascii() || !s.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Err(RpcError::value_error("expected currency code"));
    }
    Ok(s.to_ascii_uppercase())
}

pub fn stripe_currency_code_op(payload: &Value) -> RpcResult<Value> {
    let v = payload.get("value").unwrap_or(&Value::Null);
    Ok(Value::String(validate_currency_code(v)?))
}

pub fn stripe_payment_facts_op(payload: &Value) -> RpcResult<Value> {
    let event = payload.get("event").unwrap_or(&Value::Null);
    let Some(ev_obj) = event.as_object() else {
        return Err(RpcError::value_error(
            "expected an event object with a string type",
        ));
    };
    let Some(event_type) = ev_obj.get("type").and_then(Value::as_str) else {
        return Err(RpcError::value_error(
            "expected an event object with a string type",
        ));
    };
    let checkout = event_type == "checkout.session.completed"
        || event_type == "checkout.session.async_payment_succeeded";
    if event_type != "payment_intent.succeeded" && !checkout {
        return Ok(json!({"kind": "note", "note": "unhandled_event"}));
    }
    let obj = ev_obj
        .get("data")
        .and_then(Value::as_object)
        .and_then(|d| d.get("object"))
        .and_then(Value::as_object);
    let Some(obj) = obj else {
        return Err(RpcError::value_error("expected a payment object"));
    };
    if checkout {
        if obj.get("mode").and_then(Value::as_str) != Some("payment") {
            return Ok(json!({"kind": "note", "note": "unsupported_checkout_mode"}));
        }
        if obj.get("payment_status").and_then(Value::as_str) != Some("paid") {
            return Ok(json!({"kind": "note", "note": "payment_not_paid"}));
        }
    }
    let session_id = if checkout {
        match obj.get("id").and_then(Value::as_str) {
            Some(s) if s.starts_with("cs_") && s.len() > 3 => s.to_owned(),
            _ => return Err(RpcError::value_error("expected Checkout Session identity")),
        }
    } else {
        String::new()
    };
    let empty_map = Map::new();
    let metadata = match obj.get("metadata") {
        None | Some(Value::Null) => &empty_map,
        Some(Value::Object(m)) => m,
        Some(_) => return Err(RpcError::value_error("expected metadata object")),
    };
    let user_id_val = match metadata.get("user_id") {
        Some(Value::String(s)) if !s.is_empty() => Value::String(s.clone()),
        Some(Value::Null) | None => match metadata.get("tofu_user_id") {
            Some(Value::String(s)) if !s.is_empty() => Value::String(s.clone()),
            Some(Value::Null) | None => Value::String(String::new()),
            Some(Value::String(_)) => Value::String(String::new()),
            Some(other) => other.clone(),
        },
        Some(Value::String(_)) => match metadata.get("tofu_user_id") {
            Some(Value::String(s)) if !s.is_empty() => Value::String(s.clone()),
            Some(Value::Null) | None | Some(Value::String(_)) => Value::String(String::new()),
            Some(other) => other.clone(),
        },
        Some(other) => other.clone(),
    };
    let Some(user_id) = user_id_val.as_str() else {
        return Err(RpcError::value_error("expected string user identity"));
    };
    if user_id.is_empty() {
        return Ok(json!({"kind": "note", "note": "no_user_id"}));
    }
    let payment_id = match metadata.get("tofu_payment_id") {
        None => "",
        Some(Value::String(s)) if s.chars().count() <= 200 => s.as_str(),
        _ => return Err(RpcError::value_error("expected local payment identity")),
    };
    let provider_id_val = if checkout {
        match obj.get("payment_intent") {
            Some(Value::Object(pi)) => pi.get("id"),
            other => other,
        }
    } else {
        obj.get("id")
    };
    let provider_id = match provider_id_val.and_then(Value::as_str) {
        Some(s) if s.starts_with("pi_") && s.len() > 3 => s,
        _ => return Err(RpcError::value_error("expected PaymentIntent identity")),
    };
    let amount_key = if checkout {
        "amount_total"
    } else {
        "amount_received"
    };
    let Some(amount) = obj
        .get(amount_key)
        .and_then(as_strict_i64)
        .filter(|&a| a >= 0)
    else {
        return Err(RpcError::value_error(
            "expected nonnegative integer received amount",
        ));
    };
    if amount == 0 {
        return Ok(json!({"kind": "note", "note": "no_payment_received"}));
    }
    let currency = validate_currency_code(obj.get("currency").unwrap_or(&Value::Null))?;
    Ok(json!({
        "kind": "payment",
        "payment": {
            "user_id": user_id,
            "provider_id": provider_id,
            "amount_minor": amount,
            "currency": currency,
            "payment_id": payment_id,
            "checkout_session_id": session_id,
        }
    }))
}

pub fn stripe_build_checkout_form_op(payload: &Value) -> RpcResult<Value> {
    let settings = payload.get("settings").and_then(Value::as_object);
    let secret_key = settings
        .and_then(|s| s.get("secret_key"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let webhook_secret = settings
        .and_then(|s| s.get("webhook_secret"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if secret_key.trim().is_empty() || webhook_secret.trim().is_empty() {
        return Err(RpcError::bad_request(
            "Stripe not configured — populate data/config/payments.json:stripe.secret_key and stripe.webhook_secret",
            Some("provider".to_owned()),
        ));
    }
    let success_url = payload
        .get("success_url")
        .and_then(Value::as_str)
        .unwrap_or("");
    if success_url.is_empty() {
        return Err(RpcError::runtime_error(
            "success_url is required for Stripe Checkout",
        ));
    }
    let currency = validate_currency_code(payload.get("currency").unwrap_or(&Value::Null))
        .map_err(|e| RpcError::bad_request(e.message, Some("currency".to_owned())))?;
    let phase = payload
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("validate");
    if phase == "validate" {
        return Ok(json!({
            "currency": currency,
            "secret_key": secret_key,
        }));
    }
    let quote_id = payload
        .get("quote_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let user_id = payload.get("user_id").and_then(Value::as_str).unwrap_or("");
    let amount_minor = payload
        .get("amount_minor")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let product_name: String = payload
        .get("product_name")
        .and_then(Value::as_str)
        .unwrap_or("Tofu Relay credit top-up")
        .chars()
        .take(127)
        .collect();
    let cancel_url = payload
        .get("cancel_url")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut form = Map::new();
    form.insert("mode".to_owned(), Value::String("payment".to_owned()));
    form.insert(
        "success_url".to_owned(),
        Value::String(success_url.to_owned()),
    );
    form.insert(
        "client_reference_id".to_owned(),
        Value::String(user_id.to_owned()),
    );
    form.insert(
        "metadata[user_id]".to_owned(),
        Value::String(user_id.to_owned()),
    );
    form.insert(
        "payment_intent_data[metadata][user_id]".to_owned(),
        Value::String(user_id.to_owned()),
    );
    form.insert(
        "metadata[tofu_payment_id]".to_owned(),
        Value::String(quote_id.to_owned()),
    );
    form.insert(
        "payment_intent_data[metadata][tofu_payment_id]".to_owned(),
        Value::String(quote_id.to_owned()),
    );
    form.insert(
        "line_items[0][quantity]".to_owned(),
        Value::String("1".to_owned()),
    );
    form.insert(
        "line_items[0][price_data][currency]".to_owned(),
        Value::String(currency.to_ascii_lowercase()),
    );
    form.insert(
        "line_items[0][price_data][unit_amount]".to_owned(),
        Value::String(amount_minor.to_string()),
    );
    form.insert(
        "line_items[0][price_data][product_data][name]".to_owned(),
        Value::String(product_name),
    );
    if !cancel_url.is_empty() {
        form.insert(
            "cancel_url".to_owned(),
            Value::String(cancel_url.to_owned()),
        );
    }
    Ok(json!({"form": Value::Object(form)}))
}

pub fn stripe_validate_checkout_response_op(payload: &Value) -> RpcResult<Value> {
    let body = payload.get("body").and_then(Value::as_object);
    let session_id = body.and_then(|b| b.get("id")).and_then(Value::as_str);
    let url = body.and_then(|b| b.get("url")).and_then(Value::as_str);
    match (session_id, url) {
        (Some(sid), Some(u))
            if sid.starts_with("cs_") && sid.len() > 3 && u.starts_with("https://") =>
        {
            Ok(json!({"session_id": sid, "url": u}))
        }
        _ => Err(RpcError::runtime_error(
            "Stripe returned an invalid checkout identity or URL",
        )),
    }
}

pub fn stripe_match_legacy_record_op(payload: &Value) -> RpcResult<Value> {
    let rec = payload.get("record").and_then(Value::as_object);
    let pay = payload.get("payment").and_then(Value::as_object);
    let (Some(r), Some(p)) = (rec, pay) else {
        return Ok(Value::Bool(false));
    };
    let status = r.get("status").and_then(Value::as_str).unwrap_or("");
    let ok = r.get("user_id") == p.get("user_id")
        && r.get("amount_minor") == p.get("amount_minor")
        && r.get("currency") == p.get("currency")
        && (status == "pending" || status == "settled");
    Ok(Value::Bool(ok))
}

// ── Alipay protocol admission & order creation ───────────────────────────────

pub fn alipay_signing_content(params: &Map<String, Value>, notification: bool) -> String {
    let mut items: Vec<(&str, String)> = Vec::new();
    for (k, v) in params {
        if k == "sign" || (notification && k == "sign_type") {
            continue;
        }
        match v {
            Value::Null => continue,
            Value::String(s) if s.is_empty() => continue,
            Value::String(s) => items.push((k.as_str(), s.clone())),
            other => items.push((k.as_str(), other.to_string())),
        }
    }
    items.sort_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(&b.1)));
    items
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

pub fn alipay_signing_content_op(payload: &Value) -> RpcResult<Value> {
    let params = payload
        .get("params")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("params must be an object"))?;
    let notification = payload
        .get("notification")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    Ok(Value::String(alipay_signing_content(params, notification)))
}

pub fn alipay_build_order_params_op(payload: &Value) -> RpcResult<Value> {
    let settings = payload.get("settings").and_then(Value::as_object);
    let required = [
        "app_id",
        "seller_id",
        "private_key_pem",
        "alipay_public_key_pem",
    ];
    for key in required {
        let valid = settings
            .and_then(|s| s.get(key))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if !valid {
            return Err(RpcError::bad_request(
                format!(
                    "Alipay not configured — populate data/config/payments.json:alipay.{{{}}}",
                    required.join(",")
                ),
                Some("provider".to_owned()),
            ));
        }
    }
    let settings = settings.unwrap();
    let app_id = settings["app_id"].as_str().unwrap();
    let seller_id = settings["seller_id"].as_str().unwrap();
    let gateway = settings
        .get("gateway")
        .and_then(Value::as_str)
        .unwrap_or("https://openapi.alipay.com/gateway.do");

    let amount_str = value_to_decimal_str(
        payload.get("amount_yuan").unwrap_or(&Value::Null),
        "amount_yuan",
    )?;
    let dec = parse_positive_decimal(&amount_str, "amount_yuan")?;
    let amount_minor = scaled_integer(&dec, 100u128, "amount_minor", true)?;

    let out_trade_no = payload
        .get("out_trade_no")
        .and_then(Value::as_str)
        .unwrap_or("");
    let subject: String = payload
        .get("subject")
        .and_then(Value::as_str)
        .unwrap_or("Tofu Relay credit top-up")
        .chars()
        .take(80)
        .collect();
    let notify_url = payload
        .get("notify_url")
        .and_then(Value::as_str)
        .unwrap_or("");
    let return_url = payload
        .get("return_url")
        .and_then(Value::as_str)
        .unwrap_or("");
    let timestamp = payload
        .get("timestamp")
        .and_then(Value::as_str)
        .unwrap_or("");

    let biz_obj = json!({
        "out_trade_no": out_trade_no,
        "product_code": "FAST_INSTANT_TRADE_PAY",
        "total_amount": format!("{}.{:02}", amount_minor / 100, amount_minor % 100),
        "seller_id": seller_id,
        "subject": subject,
    });
    let biz_content =
        py_json_dumps(&biz_obj, false, true, ", ", ": ").map_err(RpcError::value_error)?;

    let mut params = Map::new();
    params.insert("app_id".to_owned(), Value::String(app_id.to_owned()));
    params.insert(
        "method".to_owned(),
        Value::String("alipay.trade.page.pay".to_owned()),
    );
    params.insert("format".to_owned(), Value::String("JSON".to_owned()));
    params.insert("charset".to_owned(), Value::String("utf-8".to_owned()));
    params.insert("sign_type".to_owned(), Value::String("RSA2".to_owned()));
    params.insert("timestamp".to_owned(), Value::String(timestamp.to_owned()));
    params.insert("version".to_owned(), Value::String("1.0".to_owned()));
    params.insert(
        "notify_url".to_owned(),
        Value::String(notify_url.to_owned()),
    );
    params.insert("biz_content".to_owned(), Value::String(biz_content));
    if !return_url.is_empty() {
        params.insert(
            "return_url".to_owned(),
            Value::String(return_url.to_owned()),
        );
    }

    Ok(json!({
        "app_id": app_id,
        "seller_id": seller_id,
        "gateway": gateway,
        "amount_minor": amount_minor,
        "params": Value::Object(params),
    }))
}

pub fn alipay_validate_notify_pre_op(payload: &Value) -> RpcResult<Value> {
    let form = payload.get("form").unwrap_or(&Value::Null);
    let Some(map) = form.as_object() else {
        return Err(RpcError::value_error(
            "notification fields must be scalar strings",
        ));
    };
    for v in map.values() {
        if !v.is_string() {
            return Err(RpcError::value_error(
                "notification fields must be scalar strings",
            ));
        }
    }
    let sign = map.get("sign").and_then(Value::as_str).unwrap_or("");
    let sign_type = map.get("sign_type").and_then(Value::as_str).unwrap_or("");
    if sign.is_empty() || sign_type != "RSA2" {
        return Err(RpcError::value_error("RSA2 signature required"));
    }
    let content = alipay_signing_content(map, true);
    Ok(json!({
        "sign": sign,
        "signing_content": content,
    }))
}

pub fn alipay_admit_notify_post_op(payload: &Value) -> RpcResult<Value> {
    let form = payload
        .get("form")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value_error("notification fields must be scalar strings"))?;
    let app_id = payload.get("app_id").and_then(Value::as_str).unwrap_or("");
    let seller_id = payload
        .get("seller_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if form.get("app_id").and_then(Value::as_str) != Some(app_id)
        || form.get("seller_id").and_then(Value::as_str) != Some(seller_id)
    {
        return Err(RpcError::value_error("notification merchant mismatch"));
    }
    let trade_status = form
        .get("trade_status")
        .and_then(Value::as_str)
        .unwrap_or("");
    if trade_status != "TRADE_SUCCESS" && trade_status != "TRADE_FINISHED" {
        return Ok(json!({"paid": false}));
    }
    let out_trade_no = form
        .get("out_trade_no")
        .and_then(Value::as_str)
        .unwrap_or("");
    let trade_no = form.get("trade_no").and_then(Value::as_str).unwrap_or("");
    let total_amount = form
        .get("total_amount")
        .and_then(Value::as_str)
        .unwrap_or("");
    if out_trade_no.is_empty()
        || out_trade_no.chars().count() > 64
        || trade_no.is_empty()
        || trade_no.chars().count() > 64
    {
        return Err(RpcError::value_error(
            "paid notification requires order and trade IDs",
        ));
    }
    if !alipay_amount_re().is_match(total_amount) {
        return Err(RpcError::value_error(
            "total_amount must contain whole CNY cents",
        ));
    }
    let dec = parse_positive_decimal(total_amount, "amount_yuan")?;
    let amount_minor = scaled_integer(&dec, 100u128, "amount_minor", true)?;
    Ok(json!({
        "paid": true,
        "provider_id": out_trade_no,
        "amount_minor": amount_minor,
        "app_id": app_id,
        "seller_id": seller_id,
    }))
}

pub fn alipay_match_order_op(payload: &Value) -> RpcResult<Value> {
    let rec = payload.get("record").and_then(Value::as_object);
    let pay = payload.get("payment").and_then(Value::as_object);
    let (Some(r), Some(p)) = (rec, pay) else {
        return Ok(Value::Bool(false));
    };
    let status = r.get("status").and_then(Value::as_str).unwrap_or("");
    let raw = r.get("raw").and_then(Value::as_object);
    let ok = r.get("currency").and_then(Value::as_str) == Some("CNY")
        && r.get("amount_minor") == p.get("amount_minor")
        && (status == "pending" || status == "settled")
        && raw.and_then(|m| m.get("app_id")) == p.get("app_id")
        && raw.and_then(|m| m.get("seller_id")) == p.get("seller_id");
    Ok(Value::Bool(ok))
}
