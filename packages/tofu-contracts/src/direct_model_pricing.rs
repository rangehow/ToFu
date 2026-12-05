//! Verified USD pricing and an exact hold for one direct model exchange.

use serde_json::Value;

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
