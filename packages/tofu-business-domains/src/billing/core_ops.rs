//! Pure-Rust core billing operations:
//! deterministic IDs, cost math, pricing lookup & margin validation, wallet/ledger/redeem
//! command preparation, users validation + PBKDF2-HMAC-SHA256, request_flow helpers, janitor TTL.

use std::sync::OnceLock;

use hmac::{Hmac, Mac};
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::error::{RpcError, RpcResult};
use crate::schema::{
    as_strict_i64, canonical_json_utf8, canonical_sha256_utf8, compact_json_ascii, sha256_hex,
};

type HmacSha256 = Hmac<Sha256>;

pub const MICRO_PER_USD: i64 = 1_000_000;
const DEFAULT_RESERVE_TTL_S: i64 = 1800;

const LEDGER_KINDS: &[&str] = &[
    "adjust_credit",
    "adjust_debit",
    "bonus",
    "debit",
    "native_admission",
    "redeem",
    "refund",
    "request_admission",
    "request_invoice",
    "reserve",
    "reserve_release",
    "topup",
];

const DEPOSIT_KINDS: &[&str] = &[
    "topup",
    "redeem",
    "bonus",
    "refund",
    "adjust_credit",
    "reserve_release",
];

const DEBIT_KINDS: &[&str] = &["debit", "reserve", "adjust_debit"];
const USER_ROLES: &[&str] = &["user", "admin"];
const USER_STATUSES: &[&str] = &["active", "suspended", "deleted"];

fn email_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[^@\s]+@[^@\s]+\.[^@\s]+$").expect("valid static regex: email_re")
    })
}

/// Deterministic `_stable_id(prefix, *parts)` identical to `sha256('\0'.join(parts))[:32]`.
pub fn stable_id(prefix: &str, parts: &[String]) -> String {
    let joined = parts.join("\0");
    let digest = sha256_hex(joined.as_bytes());
    format!("{prefix}{}", &digest[..32])
}

/// Deterministic `_command_id(operation, payload)` matching `payments/_common`.
pub fn command_id(operation: &str, payload: &Value) -> RpcResult<String> {
    let digest = canonical_sha256_utf8(payload).map_err(RpcError::value_error)?;
    Ok(stable_id("cmd_", &[operation.to_owned(), digest]))
}

/// Python-exact `json.dumps(val, ensure_ascii=..., sort_keys=..., separators=(item_sep, key_sep))`.
pub fn py_json_dumps(
    value: &Value,
    ensure_ascii: bool,
    sort_keys: bool,
    item_sep: &str,
    key_sep: &str,
) -> Result<String, String> {
    let mut out = String::new();
    write_py_json(value, ensure_ascii, sort_keys, item_sep, key_sep, &mut out)?;
    Ok(out)
}

fn write_py_str(s: &str, ensure_ascii: bool, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c if ensure_ascii && (c as u32) >= 0x80 => {
                let code = c as u32;
                if code <= 0xFFFF {
                    out.push_str(&format!("\\u{code:04x}"));
                } else {
                    let mut buf = [0u16; 2];
                    for unit in c.encode_utf16(&mut buf) {
                        out.push_str(&format!("\\u{unit:04x}"));
                    }
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn format_py_float(f: f64, raw: &serde_json::Number) -> Result<String, String> {
    if !f.is_finite() {
        return Err("Out of range float values are not JSON compliant".to_owned());
    }
    let s = serde_json::to_string(raw).map_err(|e| e.to_string())?;
    // Normalize scientific notation exponents to Python's `e-05` / `e+21` format if present.
    if let Some(pos) = s.find(['e', 'E']) {
        let mantissa = &s[..pos];
        let exp = &s[pos + 1..];
        let (sign, digits) = if let Some(rest) = exp.strip_prefix('-') {
            ('-', rest)
        } else if let Some(rest) = exp.strip_prefix('+') {
            ('+', rest)
        } else {
            ('+', exp)
        };
        if digits.len() == 1 {
            return Ok(format!("{mantissa}e{sign}0{digits}"));
        }
        return Ok(format!("{mantissa}e{sign}{digits}"));
    }
    // Python formats very small non-zero floats (< 1e-4) in scientific notation (`1e-05`),
    // while Rust serde_json formats `0.00001` as decimal `0.00001`.
    let abs = f.abs();
    if abs > 0.0 && abs < 1e-4 {
        // Reformat via shortest scientific string matching Python repr(float).
        let neg = if f.is_sign_negative() { "-" } else { "" };
        let stripped = s.strip_prefix('-').unwrap_or(&s);
        if let Some(after_dot) = stripped.strip_prefix("0.") {
            let zeros = after_dot.bytes().take_while(|&b| b == b'0').count();
            let sig = &after_dot[zeros..];
            let exp_val = zeros + 1;
            let mant = if sig.len() == 1 {
                sig.to_owned()
            } else {
                format!("{}.{}", &sig[..1], &sig[1..])
            };
            return Ok(format!("{neg}{mant}e-{exp_val:02}"));
        }
    }
    Ok(s)
}

fn write_py_json(
    value: &Value,
    ensure_ascii: bool,
    sort_keys: bool,
    item_sep: &str,
    key_sep: &str,
    out: &mut String,
) -> Result<(), String> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                out.push_str(&i.to_string());
            } else if let Some(u) = n.as_u64() {
                out.push_str(&u.to_string());
            } else if let Some(f) = n.as_f64() {
                out.push_str(&format_py_float(f, n)?);
            } else {
                out.push_str(&n.to_string());
            }
        }
        Value::String(s) => write_py_str(s, ensure_ascii, out),
        Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push_str(item_sep);
                }
                write_py_json(item, ensure_ascii, sort_keys, item_sep, key_sep, out)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            if sort_keys {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                for (i, k) in keys.into_iter().enumerate() {
                    if i > 0 {
                        out.push_str(item_sep);
                    }
                    write_py_str(k, ensure_ascii, out);
                    out.push_str(key_sep);
                    write_py_json(&map[k], ensure_ascii, sort_keys, item_sep, key_sep, out)?;
                }
            } else {
                for (i, (k, v)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push_str(item_sep);
                    }
                    write_py_str(k, ensure_ascii, out);
                    out.push_str(key_sep);
                    write_py_json(v, ensure_ascii, sort_keys, item_sep, key_sep, out)?;
                }
            }
            out.push('}');
        }
    }
    Ok(())
}

pub fn py_round_i64(x: f64) -> i64 {
    x.round_ties_even() as i64
}

fn money_decimal(value: Option<&Value>, default: f64) -> RpcResult<f64> {
    match value {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value
            .as_f64()
            .filter(|value| value.is_finite() && *value >= 0.0)
            .ok_or_else(|| RpcError::value_error("Invalid wallet cost or multiplier")),
    }
}

fn checked_money_integer(amount: f64) -> RpcResult<i64> {
    // i64::MAX rounds up to 2^63 as a float. Equality is also out of range.
    if !amount.is_finite() || amount < 0.0 || amount >= i64::MAX as f64 {
        return Err(RpcError::value_error(
            "Wallet cost exceeds the signed microcredit range",
        ));
    }
    Ok(amount as i64)
}

fn usd_to_micro(v: Option<&Value>) -> RpcResult<i64> {
    let usd = money_decimal(v, 0.0)?;
    checked_money_integer((usd * MICRO_PER_USD as f64).round_ties_even())
}

pub fn stable_id_op(payload: &Value) -> RpcResult<Value> {
    let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
    let parts: Vec<String> = payload
        .get("parts")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    Value::Null => "None".to_owned(),
                    Value::Bool(true) => "True".to_owned(),
                    Value::Bool(false) => "False".to_owned(),
                    other => other.to_string(),
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(Value::String(stable_id(prefix, &parts)))
}

pub fn command_id_op(payload: &Value) -> RpcResult<Value> {
    let op = payload
        .get("operation")
        .and_then(Value::as_str)
        .unwrap_or("");
    let body = payload.get("payload").unwrap_or(&Value::Null);
    Ok(Value::String(command_id(op, body)?))
}

pub fn cost_breakdown_op(payload: &Value) -> RpcResult<Value> {
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let margin = money_decimal(payload.get("margin"), 0.0)?;
    let cc = match payload.get("cc") {
        None | Some(Value::Null) => None,
        Some(Value::Object(costs)) => Some(costs),
        Some(_) => {
            return Err(RpcError::value_error(
                "Wallet cost components must be an object",
            ))
        }
    };
    let component = |key| usd_to_micro(cc.and_then(|costs| costs.get(key)));
    let inp = component("inputCostUsd")?;
    let out = component("outputCostUsd")?;
    let cr = component("cacheReadCostUsd")?;
    let cw = component("cacheWriteCostUsd")?;
    let overflow = || RpcError::value_error("Wallet cost exceeds the signed microcredit range");
    let base = [inp, out, cr, cw]
        .into_iter()
        .try_fold(0_i64, |sum, amount| {
            sum.checked_add(amount).ok_or_else(overflow)
        })?;
    let margin_micro = checked_money_integer((base as f64) * margin)?;
    let total = base.checked_add(margin_micro).ok_or_else(overflow)?;
    let mut components = Map::new();
    components.insert("input".to_owned(), json!(inp));
    components.insert("output".to_owned(), json!(out));
    components.insert("cache_read".to_owned(), json!(cr));
    components.insert("cache_write".to_owned(), json!(cw));

    let mut snapshot = Map::new();
    if let Some(ps) = cc
        .and_then(|m| m.get("pricingSnapshot"))
        .and_then(Value::as_object)
    {
        for (k, v) in ps {
            snapshot.insert(k.clone(), v.clone());
        }
    }
    snapshot.insert(
        "componentsMicro".to_owned(),
        Value::Object(components.clone()),
    );
    snapshot.insert("baseMicro".to_owned(), json!(base));
    snapshot.insert("marginMicro".to_owned(), json!(margin_micro));
    snapshot.insert("totalMicro".to_owned(), json!(total));

    Ok(json!({
        "micro": total,
        "base_micro": base,
        "margin_micro": margin_micro,
        "matched_model": model,
        "components": components,
        "snapshot": snapshot,
    }))
}

pub fn cost_estimate_op(payload: &Value) -> RpcResult<Value> {
    let micro = match payload.get("micro") {
        None | Some(Value::Null) => 0,
        Some(value) => value
            .as_i64()
            .filter(|amount| *amount >= 0)
            .ok_or_else(|| RpcError::value_error("Invalid wallet cost estimate"))?,
    };
    let headroom = money_decimal(payload.get("headroom"), 1.5)?;
    let estimate = if headroom == 1.0 {
        micro
    } else {
        checked_money_integer((micro as f64) * headroom)?
    };
    Ok(json!(estimate))
}

pub fn cost_display_op(payload: &Value) -> RpcResult<Value> {
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
    match kind {
        "micro_to_credits" => {
            let micro = payload.get("micro").and_then(Value::as_f64).unwrap_or(0.0);
            Ok(json!(micro / (MICRO_PER_USD as f64)))
        }
        "credits_to_micro" => {
            let credits = payload
                .get("credits")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            Ok(json!(py_round_i64(credits * (MICRO_PER_USD as f64))))
        }
        "format_credits" => {
            let micro = payload.get("micro").and_then(Value::as_f64).unwrap_or(0.0);
            let precision = payload
                .get("precision")
                .and_then(Value::as_u64)
                .unwrap_or(4) as usize;
            let val = micro / (MICRO_PER_USD as f64);
            Ok(Value::String(format!("{val:.precision$}")))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown cost display kind: {kind}"
        ))),
    }
}

fn coerce_price_row(model: &str, row: &Map<String, Value>, matched: &str) -> Value {
    let get_i = |k: &str| -> i64 {
        row.get(k)
            .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
            .unwrap_or(0)
    };
    json!({
        "model": model,
        "input_per_mtok_micro": get_i("input_per_mtok_micro"),
        "output_per_mtok_micro": get_i("output_per_mtok_micro"),
        "cache_read_per_mtok_micro": get_i("cache_read_per_mtok_micro"),
        "cache_write_per_mtok_micro": get_i("cache_write_per_mtok_micro"),
        "matched": matched,
    })
}

pub fn pricing_lookup_op(payload: &Value) -> RpcResult<Value> {
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let cfg = payload.get("cfg").and_then(Value::as_object);
    let empty = Map::new();
    let cfg = cfg.unwrap_or(&empty);
    let models = cfg
        .get("models")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    if let Some(row) = models.get(model).and_then(Value::as_object) {
        return Ok(json!({
            "price": coerce_price_row(model, row, model),
            "used_default": false,
        }));
    }
    let mut best_key = "";
    for key in models.keys() {
        let delimiter_match = !key.is_empty()
            && model.starts_with(key.as_str())
            && (model.len() == key.len()
                || matches!(
                    model.as_bytes()[key.len()],
                    b'-' | b'@' | b':' | b'/' | b'.' | b'_'
                ));
        if delimiter_match && key.len() > best_key.len() {
            best_key = key.as_str();
        }
    }
    if !best_key.is_empty() {
        if let Some(row) = models.get(best_key).and_then(Value::as_object) {
            return Ok(json!({
                "price": coerce_price_row(model, row, best_key),
                "used_default": false,
            }));
        }
    }
    let default_row = cfg
        .get("default_model")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    Ok(json!({
        "price": coerce_price_row(model, default_row, "default_model"),
        "used_default": true,
    }))
}

pub fn pricing_validate_margin_op(payload: &Value) -> RpcResult<Value> {
    let raw = payload.get("margin").unwrap_or(&Value::Null);
    let margin = match raw {
        Value::Number(n) => n
            .as_f64()
            .ok_or_else(|| RpcError::custom("PricingError", "default_margin: must be a number"))?,
        Value::String(s) => s
            .trim()
            .parse::<f64>()
            .map_err(|_| RpcError::custom("PricingError", "default_margin: must be a number"))?,
        _ => {
            return Err(RpcError::custom(
                "PricingError",
                "default_margin: must be a number",
            ))
        }
    };
    if !margin.is_finite() || !(0.0..=100.0).contains(&margin) {
        return Err(RpcError::custom(
            "PricingError",
            "default_margin: must be between 0 and 100",
        ));
    }
    Ok(json!({"margin": margin}))
}

pub fn wallet_prepare_apply_op(payload: &Value) -> RpcResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("signed");
    let user_id = payload.get("user_id").and_then(Value::as_str).unwrap_or("");
    let amount_micro = payload
        .get("amount_micro")
        .and_then(Value::as_i64)
        .ok_or_else(|| RpcError::value_error("amount_micro must be an integer"))?;
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
    let ref_type = payload
        .get("ref_type")
        .and_then(Value::as_str)
        .unwrap_or("");
    let ref_id = payload.get("ref_id").and_then(Value::as_str).unwrap_or("");
    let note = payload.get("note").and_then(Value::as_str).unwrap_or("");
    let allow_negative = payload
        .get("allow_negative")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let fallback_ledger_id = payload
        .get("fallback_ledger_id")
        .and_then(Value::as_str)
        .unwrap_or("");

    let signed_amount = match mode {
        "deposit" => {
            if amount_micro <= 0 {
                return Err(RpcError::value_error(
                    "amount_micro must be positive for deposit",
                ));
            }
            if !DEPOSIT_KINDS.contains(&kind) {
                return Err(RpcError::value_error(format!(
                    "Invalid deposit kind: '{kind}'"
                )));
            }
            amount_micro
        }
        "debit" => {
            if amount_micro <= 0 {
                return Err(RpcError::value_error(
                    "amount_micro must be positive for debit",
                ));
            }
            if !DEBIT_KINDS.contains(&kind) {
                return Err(RpcError::value_error(format!(
                    "Invalid debit kind: '{kind}'"
                )));
            }
            -amount_micro
        }
        _ => amount_micro,
    };

    if user_id.is_empty() {
        return Err(RpcError::value_error("user_id required"));
    }

    let (ledger_id, cmd_id) = if !ref_type.is_empty() && !ref_id.is_empty() {
        let parts = vec![
            user_id.to_owned(),
            kind.to_owned(),
            ref_type.to_owned(),
            ref_id.to_owned(),
        ];
        let mut cmd_parts = vec!["billing.apply".to_owned()];
        cmd_parts.extend(parts.iter().cloned());
        (stable_id("led_", &parts), stable_id("cmd_", &cmd_parts))
    } else {
        let lid = fallback_ledger_id.to_owned();
        let cid = stable_id("cmd_", &["billing.apply".to_owned(), lid.clone()]);
        (lid, cid)
    };

    Ok(json!({
        "command_id": cmd_id,
        "payload": {
            "user_id": user_id,
            "amount_micro": signed_amount,
            "kind": kind,
            "ref_type": ref_type,
            "ref_id": ref_id,
            "note": note,
            "allow_negative": allow_negative,
            "ledger_id": ledger_id,
        }
    }))
}

pub fn wallet_prepare_settle_op(payload: &Value) -> RpcResult<Value> {
    let user_id = payload.get("user_id").and_then(Value::as_str).unwrap_or("");
    let ref_id = payload.get("ref_id").and_then(Value::as_str).unwrap_or("");
    if user_id.is_empty() || ref_id.is_empty() {
        return Err(RpcError::value_error("user_id and ref_id are required"));
    }
    let reserved_micro = payload
        .get("reserved_micro")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    let actual_micro = payload
        .get("actual_micro")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    if reserved_micro < 0 || actual_micro < 0 {
        return Err(RpcError::value_error("amounts must be non-negative"));
    }
    let note = payload.get("note").and_then(Value::as_str).unwrap_or("");
    let release_id = stable_id(
        "led_",
        &["release".to_owned(), user_id.to_owned(), ref_id.to_owned()],
    );
    let debit_id = stable_id(
        "led_",
        &["debit".to_owned(), user_id.to_owned(), ref_id.to_owned()],
    );
    let cmd_id = stable_id(
        "cmd_",
        &[
            "billing.settle".to_owned(),
            user_id.to_owned(),
            ref_id.to_owned(),
        ],
    );
    Ok(json!({
        "command_id": cmd_id,
        "payload": {
            "user_id": user_id,
            "reserved_micro": reserved_micro,
            "actual_micro": actual_micro,
            "ref_id": ref_id,
            "note": note,
            "release_id": release_id,
            "debit_id": debit_id,
        }
    }))
}

pub fn wallet_interpret_apply_op(payload: &Value) -> RpcResult<Value> {
    let user_id = payload.get("user_id").and_then(Value::as_str).unwrap_or("");
    let result = payload.get("result").and_then(Value::as_object);
    let Some(res) = result else {
        return Err(RpcError::value_error("wallet apply result missing"));
    };
    if res
        .get("insufficient")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let balance = res
            .get("balance_micro")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let needed = res.get("needed_micro").and_then(Value::as_i64).unwrap_or(0);
        let mut extra = Map::new();
        extra.insert("user_id".to_owned(), Value::String(user_id.to_owned()));
        extra.insert("balance_micro".to_owned(), json!(balance));
        extra.insert("needed_micro".to_owned(), json!(needed));
        return Err(RpcError::custom(
            "InsufficientFunds",
            format!(
                "Insufficient funds for user={user_id}: balance={balance} µ, needed={needed} µ"
            ),
        )
        .with_extra(extra));
    }
    Ok(json!({
        "applied": res.get("applied").and_then(Value::as_bool).unwrap_or(false),
    }))
}

pub fn ledger_prepare_append_op(payload: &Value) -> RpcResult<Value> {
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
    if !LEDGER_KINDS.contains(&kind) {
        return Err(RpcError::value_error(format!(
            "Unknown ledger kind: '{kind}'"
        )));
    }
    let user_id = payload.get("user_id").and_then(Value::as_str).unwrap_or("");
    if user_id.is_empty() {
        return Err(RpcError::value_error("user_id required"));
    }
    let ledger_id = payload
        .get("ledger_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let ts = payload.get("ts").and_then(Value::as_i64).unwrap_or(0);
    let amount_micro = payload
        .get("amount_micro")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let balance_after_micro = payload
        .get("balance_after_micro")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let ref_type = payload
        .get("ref_type")
        .and_then(Value::as_str)
        .unwrap_or("");
    let ref_id = payload.get("ref_id").and_then(Value::as_str).unwrap_or("");
    let note = payload.get("note").and_then(Value::as_str).unwrap_or("");
    Ok(json!({
        "command_id": format!("billing:ledger:append:{ledger_id}"),
        "payload": {
            "id": ledger_id,
            "user_id": user_id,
            "ts": ts,
            "amount_micro": amount_micro,
            "kind": kind,
            "ref_type": ref_type,
            "ref_id": ref_id,
            "balance_after_micro": balance_after_micro,
            "note": note,
        }
    }))
}

pub fn admission_validate_entry_op(payload: &Value) -> RpcResult<Value> {
    let entry = payload.get("entry").unwrap_or(&Value::Null);
    let wallet = payload.get("wallet").and_then(Value::as_str).unwrap_or("");
    let request_id = payload
        .get("request_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
    let err_msg = payload
        .get("error_message")
        .and_then(Value::as_str)
        .unwrap_or("Reservation admission evidence differs");
    let valid = entry.as_object().is_some_and(|m| {
        m.get("user_id").and_then(Value::as_str) == Some(wallet)
            && m.get("kind").and_then(Value::as_str) == Some(kind)
            && m.get("ref_type").and_then(Value::as_str) == Some("reserve")
            && m.get("ref_id").and_then(Value::as_str) == Some(request_id)
            && m.get("amount_micro").and_then(as_strict_i64) == Some(0)
    });
    if !valid {
        return Err(RpcError::value_error(err_msg));
    }
    Ok(json!({"ok": true}))
}

pub fn admission_validate_reservation_op(payload: &Value) -> RpcResult<Value> {
    let kind = payload.get("kind").and_then(Value::as_str).unwrap_or("");
    if kind != "native_admission" && kind != "request_admission" {
        return Err(RpcError::value_error("Unknown reservation admission kind"));
    }
    let held = payload.get("held").and_then(as_strict_i64);
    let Some(held) = held.filter(|&v| v > 0) else {
        return Err(RpcError::value_error(
            "Reservation requires an exact positive original hold",
        ));
    };
    let wallet = payload.get("wallet").and_then(Value::as_str).unwrap_or("");
    let request_id = payload
        .get("request_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if let Some(reservation) = payload.get("reservation") {
        let valid = reservation.as_object().is_some_and(|m| {
            m.get("user_id").and_then(Value::as_str) == Some(wallet)
                && m.get("ref_id").and_then(Value::as_str) == Some(request_id)
                && m.get("amount_micro").and_then(as_strict_i64) == Some(-held)
        });
        if !valid {
            return Err(RpcError::value_error(
                "Reservation differs from its original durable hold",
            ));
        }
    }
    let ledger_id = stable_id(
        "led_",
        &[
            wallet.to_owned(),
            kind.to_owned(),
            "reserve".to_owned(),
            request_id.to_owned(),
        ],
    );
    Ok(json!({"ledger_id": ledger_id}))
}

fn redeem_stable_id(prefix: &str, body: &Value) -> RpcResult<String> {
    let encoded = canonical_json_utf8(body).map_err(RpcError::value_error)?;
    Ok(format!("{prefix}{}", sha256_hex(encoded.as_bytes())))
}

pub fn redeem_prepare_mint_op(payload: &Value) -> RpcResult<Value> {
    let body = payload.get("payload").unwrap_or(&Value::Null);
    let cmd_id = redeem_stable_id("billing:redeem:mint:", body)?;
    Ok(json!({"command_id": cmd_id}))
}

pub fn redeem_prepare_apply_op(payload: &Value) -> RpcResult<Value> {
    let code = payload.get("code").and_then(Value::as_str).unwrap_or("");
    let user_id = payload.get("user_id").and_then(Value::as_str).unwrap_or("");
    let now = payload
        .get("redeemed_at")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let identity = json!({"code": code, "user_id": user_id});
    let full_id = redeem_stable_id("led_", &identity)?;
    let ledger_id = full_id[..36.min(full_id.len())].to_owned();
    Ok(json!({
        "payload": {
            "code": code,
            "user_id": user_id,
            "redeemed_at": now,
            "ledger_id": ledger_id,
        }
    }))
}

pub fn redeem_interpret_op(payload: &Value) -> RpcResult<Value> {
    let status = payload.get("status").and_then(Value::as_str).unwrap_or("");
    match status {
        "not_found" => Err(RpcError::custom(
            "RedeemCodeNotFound",
            "No such redemption code",
        )),
        "expired" => Err(RpcError::custom(
            "RedeemCodeExpired",
            "Redemption code expired",
        )),
        "already_redeemed" => Err(RpcError::custom(
            "RedeemCodeAlreadyUsed",
            "Redemption code was already used",
        )),
        "redeemed" => Ok(json!({"ok": true})),
        _ => Err(RpcError::runtime_error("Unexpected redemption result")),
    }
}

pub fn users_validate_create_op(payload: &Value) -> RpcResult<Value> {
    let raw_email = payload.get("email").and_then(Value::as_str).unwrap_or("");
    let email = raw_email.trim().to_lowercase();
    if !email_re().is_match(&email) {
        return Err(RpcError::bad_request(
            format!("Invalid email: '{email}'"),
            Some("email".to_owned()),
        ));
    }
    let role = payload
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("user");
    if !USER_ROLES.contains(&role) {
        return Err(RpcError::bad_request(
            format!("Invalid role: '{role}'"),
            Some("role".to_owned()),
        ));
    }
    if let Some(meta) = payload.get("metadata") {
        if !meta.is_null() && !meta.is_object() {
            return Err(RpcError::value_error("metadata must be an object"));
        }
    }
    Ok(json!({"email": email, "role": role}))
}

pub fn users_validate_status_op(payload: &Value) -> RpcResult<Value> {
    let status = payload.get("status").and_then(Value::as_str).unwrap_or("");
    if !USER_STATUSES.contains(&status) {
        return Err(RpcError::bad_request(
            format!("Invalid status: '{status}'"),
            Some("status".to_owned()),
        ));
    }
    Ok(json!({"status": status}))
}

pub fn users_validate_role_op(payload: &Value) -> RpcResult<Value> {
    let role = payload.get("role").and_then(Value::as_str).unwrap_or("");
    if !USER_ROLES.contains(&role) {
        return Err(RpcError::bad_request(
            format!("Invalid role: '{role}'"),
            Some("role".to_owned()),
        ));
    }
    Ok(json!({"role": role}))
}

pub fn users_list_query_op(payload: &Value) -> RpcResult<Value> {
    let status = payload.get("status").and_then(Value::as_str).unwrap_or("");
    if !status.is_empty() && !USER_STATUSES.contains(&status) {
        return Err(RpcError::value_error(format!("Invalid status: '{status}'")));
    }
    let limit = payload
        .get("limit")
        .and_then(Value::as_i64)
        .unwrap_or(100)
        .clamp(1, 1000);
    let offset = payload
        .get("offset")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    Ok(json!({"limit": limit, "offset": offset, "status": status}))
}

pub fn users_normalize_email_op(payload: &Value) -> RpcResult<Value> {
    let raw = payload.get("email").and_then(Value::as_str).unwrap_or("");
    let normalized = raw.trim().to_lowercase();
    let fp = if normalized.is_empty() {
        String::new()
    } else {
        sha256_hex(normalized.as_bytes())[..16].to_owned()
    };
    Ok(json!({"email": normalized, "fingerprint": fp}))
}

/// Pure-Rust PBKDF2-HMAC-SHA256 (RFC 2898) producing a 32-byte derived key.
fn pbkdf2_hmac_sha256_32(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(password).expect("HMAC accepts any key size");
    mac.update(salt);
    mac.update(&1u32.to_be_bytes());
    let mut u: [u8; 32] = mac.finalize().into_bytes().into();
    let mut out = u;
    for _ in 1..iterations {
        let mut m = HmacSha256::new_from_slice(password).expect("HMAC accepts any key size");
        m.update(&u);
        u = m.finalize().into_bytes().into();
        for (o, b) in out.iter_mut().zip(u.iter()) {
            *o ^= *b;
        }
    }
    out
}

pub fn users_pbkdf2_hash_op(payload: &Value) -> RpcResult<Value> {
    let plaintext = payload
        .get("plaintext")
        .and_then(Value::as_str)
        .unwrap_or("");
    let salt_hex = payload
        .get("salt_hex")
        .and_then(Value::as_str)
        .unwrap_or("");
    let salt =
        hex::decode(salt_hex).map_err(|_| RpcError::value_error("invalid pbkdf2 salt hex"))?;
    let dk = pbkdf2_hmac_sha256_32(plaintext.as_bytes(), &salt, 200_000);
    Ok(Value::String(format!(
        "pbkdf2${salt_hex}${}",
        hex::encode(dk)
    )))
}

pub fn users_pbkdf2_verify_op(payload: &Value) -> RpcResult<Value> {
    let plaintext = payload
        .get("plaintext")
        .and_then(Value::as_str)
        .unwrap_or("");
    let rest = payload.get("rest").and_then(Value::as_str).unwrap_or("");
    let Some((salt_hex, dk_hex)) = rest.split_once('$') else {
        return Ok(Value::Bool(false));
    };
    let Ok(salt) = hex::decode(salt_hex) else {
        return Ok(Value::Bool(false));
    };
    let dk = pbkdf2_hmac_sha256_32(plaintext.as_bytes(), &salt, 200_000);
    let computed_hex = hex::encode(dk);
    let eq = computed_hex.len() == dk_hex.len()
        && bool::from(computed_hex.as_bytes().ct_eq(dk_hex.as_bytes()));
    Ok(Value::Bool(eq))
}

pub fn request_estimate_prompt_tokens_op(payload: &Value) -> RpcResult<Value> {
    let mut prompt_chars: usize = 0;
    if let Some(messages) = payload.get("messages").and_then(Value::as_array) {
        for m in messages {
            let Some(obj) = m.as_object() else {
                continue;
            };
            match obj.get("content") {
                Some(Value::String(s)) => prompt_chars += s.chars().count(),
                Some(Value::Array(parts)) => {
                    for part in parts {
                        if let Some(po) = part.as_object() {
                            if po.get("type").and_then(Value::as_str) == Some("text") {
                                if let Some(t) = po.get("text").and_then(Value::as_str) {
                                    prompt_chars += t.chars().count();
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
            if let Some(tc) = obj.get("tool_calls") {
                let truthy = match tc {
                    Value::Null => false,
                    Value::Bool(b) => *b,
                    Value::Array(a) => !a.is_empty(),
                    Value::Object(m) => !m.is_empty(),
                    Value::String(s) => !s.is_empty(),
                    Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
                };
                if truthy {
                    if let Ok(dumped) = py_json_dumps(tc, false, false, ", ", ": ") {
                        prompt_chars += dumped.chars().count();
                    }
                }
            }
        }
    }
    if let Some(tools) = payload.get("tools") {
        let truthy = match tools {
            Value::Null => false,
            Value::Array(a) => !a.is_empty(),
            Value::Object(m) => !m.is_empty(),
            _ => false,
        };
        if truthy {
            if let Ok(dumped) = py_json_dumps(tools, false, false, ", ", ": ") {
                prompt_chars += dumped.chars().count();
            }
        }
    }
    let est = (prompt_chars / 4).max(1);
    Ok(json!(est))
}

pub fn request_build_settle_note_op(payload: &Value) -> RpcResult<Value> {
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let snapshot = payload.get("snapshot").and_then(Value::as_object);
    let total = payload.get("total").and_then(Value::as_i64).unwrap_or(0);
    let mut note_obj = Map::new();
    note_obj.insert("v".to_owned(), json!(1));
    note_obj.insert("m".to_owned(), Value::String(model.to_owned()));
    note_obj.insert(
        "src".to_owned(),
        snapshot
            .and_then(|s| s.get("source"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    note_obj.insert(
        "p".to_owned(),
        snapshot
            .and_then(|s| s.get("selectedPromptTokens"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    note_obj.insert(
        "t".to_owned(),
        snapshot
            .and_then(|s| s.get("tierId"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    note_obj.insert(
        "lim".to_owned(),
        snapshot
            .and_then(|s| s.get("maxPromptTokens"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    note_obj.insert(
        "r".to_owned(),
        snapshot
            .and_then(|s| s.get("rates"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    note_obj.insert(
        "c".to_owned(),
        snapshot
            .and_then(|s| s.get("componentsMicro"))
            .cloned()
            .unwrap_or(Value::Null),
    );
    note_obj.insert("total".to_owned(), json!(total));
    let encoded = compact_json_ascii(&Value::Object(note_obj)).map_err(RpcError::value_error)?;
    let truncated: String = encoded.chars().take(900).collect();
    Ok(Value::String(truncated))
}

pub fn janitor_resolve_ttl_op(payload: &Value) -> RpcResult<Value> {
    if let Some(v) = payload.get("ttl_seconds") {
        if !v.is_null() {
            if let Some(i) = v.as_i64() {
                return Ok(json!({"ttl": i, "invalid_env": false}));
            }
            if let Some(f) = v.as_f64() {
                return Ok(json!({"ttl": f as i64, "invalid_env": false}));
            }
            if let Some(s) = v.as_str() {
                if let Ok(i) = s.trim().parse::<i64>() {
                    return Ok(json!({"ttl": i, "invalid_env": false}));
                }
            }
            return Err(RpcError::value_error("invalid ttl_seconds"));
        }
    }
    let raw = payload.get("env_raw").and_then(Value::as_str).unwrap_or("");
    if !raw.is_empty() {
        if let Ok(i) = raw.trim().parse::<i64>() {
            return Ok(json!({"ttl": i, "invalid_env": false}));
        }
        return Ok(json!({"ttl": DEFAULT_RESERVE_TTL_S, "invalid_env": true}));
    }
    Ok(json!({"ttl": DEFAULT_RESERVE_TTL_S, "invalid_env": false}))
}

#[cfg(test)]
mod checked_cost_tests {
    use super::*;

    #[test]
    fn billing_cost_rejects_overflow_and_invalid_components() {
        let too_large_component = json!({"cc":{"inputCostUsd":9_223_372_036_855.0}});
        let too_large_total =
            json!({"cc":{"inputCostUsd":6_000_000_000_000.0,"outputCostUsd":6_000_000_000_000.0}});
        let too_large_margin = json!({"cc":{"inputCostUsd":6_000_000_000_000.0},"margin":1.0});
        for payload in [too_large_component, too_large_total, too_large_margin] {
            let err = cost_breakdown_op(&payload).unwrap_err();
            assert_eq!(err.error_type, "ValueError", "{payload}");
            assert_eq!(
                err.message, "Wallet cost exceeds the signed microcredit range",
                "{payload}"
            );
        }

        let invalid = cost_breakdown_op(&json!({"cc":{"inputCostUsd":"unknown"}})).unwrap_err();
        assert_eq!(invalid.error_type, "ValueError");
        assert_eq!(invalid.message, "Invalid wallet cost or multiplier");

        let overflow_estimate =
            cost_estimate_op(&json!({"micro":i64::MAX, "headroom":1.5})).unwrap_err();
        assert_eq!(overflow_estimate.error_type, "ValueError");
        assert_eq!(
            overflow_estimate.message,
            "Wallet cost exceeds the signed microcredit range"
        );
    }

    #[test]
    fn billing_cost_keeps_component_and_margin_rounding() {
        let breakdown = cost_breakdown_op(&json!({
            "model":"fixture",
            "cc":{"inputCostUsd":0.0000025,"outputCostUsd":0.0000035,"cacheReadCostUsd":0.000001},
            "margin":0.2,
        }))
        .unwrap();
        assert_eq!(
            breakdown["components"],
            json!({"input":2,"output":4,"cache_read":1,"cache_write":0})
        );
        assert_eq!(breakdown["base_micro"], 7);
        assert_eq!(breakdown["margin_micro"], 1);
        assert_eq!(breakdown["micro"], 8);
        assert_eq!(cost_estimate_op(&json!({"micro":7})).unwrap(), 10);
    }
}
