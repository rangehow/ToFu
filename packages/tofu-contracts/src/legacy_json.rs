//! Number encodings for existing storage and dispatch receipts.

/// Shortest round-trip decimal digits and exponent: `value = 0.d1d2.. * 10^(exponent+1)`
/// expressed as (digits, exponent) where the first digit has weight 10^exponent.
fn shortest_digits(value: f64) -> (String, i32) {
    // Rust's `{:e}` is shortest round-trip: "1.2345e-7", "1e16".
    let formatted = format!("{:e}", value.abs());
    let (mantissa, exponent) = formatted.split_once('e').expect("LowerExp has an exponent");
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    (
        digits,
        exponent.parse().expect("LowerExp exponent is an integer"),
    )
}

fn fixed_notation(digits: &str, exponent: i32) -> String {
    let count = digits.len() as i32;
    if exponent < 0 {
        let zeros = (-exponent - 1) as usize;
        format!("0.{}{}", "0".repeat(zeros), digits)
    } else if exponent + 1 >= count {
        format!(
            "{}{}.0",
            digits,
            "0".repeat((exponent + 1 - count) as usize)
        )
    } else {
        let split = (exponent + 1) as usize;
        format!("{}.{}", &digits[..split], &digits[split..])
    }
}

/// orjson's float text.
pub fn orjson_float(value: f64) -> String {
    // orjson serializes non-finite floats as `null` (JSON has no NaN/Inf
    // literal); never panic on values a JSON Number cannot even hold.
    if !value.is_finite() {
        return "null".into();
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0.0".into()
        } else {
            "0.0".into()
        };
    }
    let sign = if value < 0.0 { "-" } else { "" };
    let (digits, exponent) = shortest_digits(value);
    if (-5..16).contains(&exponent) {
        return format!("{sign}{}", fixed_notation(&digits, exponent));
    }
    let mantissa = if digits.len() == 1 {
        digits.clone()
    } else {
        format!("{}.{}", &digits[..1], &digits[1..])
    };
    let exponent_sign = if exponent < 0 { '-' } else { '+' };
    format!("{sign}{mantissa}e{exponent_sign}{}", exponent.abs())
}

/// Python `repr(float)` (also `str(float)`).
pub fn python_float_repr(value: f64) -> String {
    if value.is_nan() {
        return "nan".into();
    }
    if value.is_infinite() {
        return if value > 0.0 {
            "inf".into()
        } else {
            "-inf".into()
        };
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0.0".into()
        } else {
            "0.0".into()
        };
    }
    let sign = if value < 0.0 { "-" } else { "" };
    let (digits, exponent) = shortest_digits(value);
    if (-4..16).contains(&exponent) {
        return format!("{sign}{}", fixed_notation(&digits, exponent));
    }
    let mantissa = if digits.len() == 1 {
        digits.clone()
    } else {
        format!("{}.{}", &digits[..1], &digits[1..])
    };
    let exponent_sign = if exponent < 0 { '-' } else { '+' };
    format!("{sign}{mantissa}e{exponent_sign}{:02}", exponent.abs())
}

pub fn canonical_json_str(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Null => "null".to_owned(),
        serde_json::Value::Bool(b) => if *b { "true" } else { "false" }.to_owned(),
        serde_json::Value::Number(n) => match n.as_f64().filter(|_| n.is_f64()) {
            Some(f) => python_float_repr(f),
            None => n.to_string(),
        },
        serde_json::Value::String(s) => {
            serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_owned())
        }
        serde_json::Value::Array(arr) => {
            let parts: Vec<String> = arr.iter().map(canonical_json_str).collect();
            format!("[{}]", parts.join(","))
        }
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .into_iter()
                .map(|k| {
                    let ks = serde_json::to_string(k).unwrap_or_else(|_| "\"\"".to_owned());
                    format!("{ks}:{}", canonical_json_str(&map[k]))
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orjson_float_never_panics_on_non_finite_values() {
        // orjson serializes non-finite floats as `null`; the Python-repr
        // spelling is a different encoding used for Python-side digests.
        assert_eq!(orjson_float(f64::NAN), "null");
        assert_eq!(orjson_float(f64::INFINITY), "null");
        assert_eq!(orjson_float(f64::NEG_INFINITY), "null");
        assert_eq!(python_float_repr(f64::NAN), "nan");
        assert_eq!(python_float_repr(f64::INFINITY), "inf");
        assert_eq!(python_float_repr(f64::NEG_INFINITY), "-inf");
    }

    #[test]
    fn float_encodings_round_trip_to_the_same_value() {
        for value in [
            0.0,
            -0.0,
            1.0,
            -1.5,
            1e-9,
            1e20,
            123456789.25,
            5e-324,
            1.7976931348623157e308,
        ] {
            for encoded in [orjson_float(value), python_float_repr(value)] {
                let parsed: f64 = encoded.parse().expect("encoded float parses");
                assert_eq!(parsed.to_bits(), value.to_bits(), "{value} via {encoded}");
            }
        }
        // Negative zero keeps its sign in both encodings.
        assert_eq!(orjson_float(-0.0), "-0.0");
        assert_eq!(python_float_repr(-0.0), "-0.0");
    }
}
