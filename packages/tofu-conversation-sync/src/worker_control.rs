//! Conversation cancellation attribution envelope, ported from
//! `lib/conversation_sync/worker_control.py`.
//!
//! The durable worker-job authority retains the first opaque reason. This
//! versioned envelope preserves the local cancellation cause/provenance
//! without adding a second cancellation authority.

pub const CONTRACT: &str = "tofu.conversation-cancel/v1";

/// `encode_cancellation`: empty reason collapses to the legacy `user_stop`.
pub fn encode_cancellation(reason: &str, detail: &str) -> String {
    if reason.is_empty() {
        return "user_stop".to_owned();
    }
    let reason = serde_json::to_string(reason).expect("a string always encodes");
    let detail = serde_json::to_string(detail).expect("a string always encodes");
    format!("{{\"contract\":\"{CONTRACT}\",\"reason\":{reason},\"detail\":{detail}}}")
}

/// `decode_cancellation`: legacy values and non-envelope reasons pass through.
pub fn decode_cancellation(value: &str) -> Result<(String, String), String> {
    if value.is_empty() || value == "user_stop" {
        return Ok((String::new(), String::new()));
    }
    if !value.starts_with('{') {
        return Ok((value.to_owned(), String::new()));
    }
    let payload: serde_json::Value = serde_json::from_str(value)
        .map_err(|_| "invalid conversation cancellation envelope".to_owned())?;
    let object = payload
        .as_object()
        .ok_or_else(|| "invalid conversation cancellation envelope".to_owned())?;
    let reason = object
        .get("reason")
        .and_then(serde_json::Value::as_str)
        .filter(|reason| !reason.is_empty())
        .ok_or_else(|| "invalid conversation cancellation envelope".to_owned())?;
    let detail = object
        .get("detail")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "invalid conversation cancellation envelope".to_owned())?;
    if object.get("contract").and_then(serde_json::Value::as_str) != Some(CONTRACT) {
        return Err("invalid conversation cancellation envelope".to_owned());
    }
    Ok((reason.to_owned(), detail.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_and_empty_reasons_keep_the_wire_shape() {
        assert_eq!(encode_cancellation("", "ignored"), "user_stop");
        assert_eq!(
            decode_cancellation("user_stop"),
            Ok((String::new(), String::new()))
        );
        assert_eq!(decode_cancellation(""), Ok((String::new(), String::new())));
        assert_eq!(
            decode_cancellation("worker_exit"),
            Ok(("worker_exit".to_owned(), String::new()))
        );
    }

    #[test]
    fn envelope_round_trips_with_python_key_order() {
        let encoded = encode_cancellation("user_stop", "steer 中文");
        assert_eq!(
            encoded,
            "{\"contract\":\"tofu.conversation-cancel/v1\",\"reason\":\"user_stop\",\"detail\":\"steer 中文\"}"
        );
        assert_eq!(
            decode_cancellation(&encoded),
            Ok(("user_stop".to_owned(), "steer 中文".to_owned()))
        );
    }

    #[test]
    fn malformed_envelopes_fail_closed() {
        for value in [
            "{",
            "{}",
            "{\"contract\":\"other\",\"reason\":\"x\",\"detail\":\"\"}",
            "{\"contract\":\"tofu.conversation-cancel/v1\",\"reason\":\"\",\"detail\":\"\"}",
            "{\"contract\":\"tofu.conversation-cancel/v1\",\"reason\":1,\"detail\":\"\"}",
        ] {
            assert_eq!(
                decode_cancellation(value),
                Err("invalid conversation cancellation envelope".to_owned()),
                "{value}"
            );
        }
    }
}
