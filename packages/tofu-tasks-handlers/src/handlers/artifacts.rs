use crate::error::{RpcError, RpcResult};
use serde_json::{json, Map, Value};

const MEDIA_REF_PREFIX: &str = "tofu-media:";

pub fn mime_ext(mime: &str) -> &'static str {
    match mime {
        "image/jpeg" => "jpeg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        _ => "img",
    }
}

pub fn media_descriptors_of(read_result: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Some(items) = read_result
        .as_object()
        .and_then(|o| o.get("media"))
        .and_then(Value::as_array)
    else {
        return out;
    };
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let r = obj.get("reference").and_then(Value::as_str).unwrap_or("");
        if r.starts_with(MEDIA_REF_PREFIX) {
            let mime = obj
                .get("mimeType")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("image/*");
            out.push((r.to_string(), mime.to_string()));
        }
    }
    out
}

pub fn metadata_refusal(result: Option<&Value>) -> Value {
    let mut out = Map::new();
    if let Some(obj) = result.and_then(Value::as_object) {
        for key in ["index", "artifactRef", "query"] {
            if let Some(v) = obj.get(key) {
                out.insert(key.to_string(), v.clone());
            }
        }
    }
    out.insert("status".to_string(), Value::String("error".to_string()));
    out.insert(
        "error".to_string(),
        json!({
            "code": "response_metadata_too_large",
            "retryable": false,
            "nextAction": "Use fewer references or a narrower source query.",
        }),
    );
    Value::Object(out)
}

pub fn parse_cursor(
    raw_cursor: Option<&Value>,
    signed_prefixes: &[String],
    invalid_next_action: &str,
) -> RpcResult<Value> {
    if let Some(Value::String(s)) = raw_cursor {
        if !s.is_empty() && signed_prefixes.iter().any(|p| s.starts_with(p.as_str())) {
            return Ok(Value::String(s.clone()));
        }
    }
    let parsed = match raw_cursor {
        None | Some(Value::Null) => Ok(0i64),
        Some(Value::Bool(b)) => Ok(i64::from(*b)),
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .ok_or(()),
        Some(Value::String(s)) if s.is_empty() => Ok(0i64),
        Some(Value::String(s)) => s.trim().parse::<i64>().map_err(|_| ()),
        _ => Err(()),
    };
    let cursor = match parsed {
        Ok(v) => v,
        Err(()) => {
            return Err(RpcError::tool_contract(
                "invalid_cursor",
                "cursor must be a non-negative integer or a returned continuation cursor",
                Some("$.cursor"),
                false,
                Some(invalid_next_action),
            ));
        }
    };
    if cursor < 0 {
        return Err(RpcError::tool_contract(
            "invalid_cursor",
            "cursor must be non-negative",
            Some("$.cursor"),
            false,
            Some(invalid_next_action),
        ));
    }
    Ok(Value::from(cursor))
}

pub fn normalize_artifact_calls(
    fn_name: &str,
    arguments: &Value,
    batch_key: &str,
) -> RpcResult<Value> {
    let obj = arguments.as_object();
    if let Some(batch) = obj.and_then(|m| m.get(batch_key)).and_then(Value::as_array) {
        if !batch.is_empty() {
            return Ok(json!({
                "calls": batch,
                "isBatch": true,
            }));
        }
    }
    let required: &[&str] = if fn_name == "search_tool_artifact" {
        &["artifact_ref", "query"]
    } else {
        &["artifact_ref"]
    };
    let mut missing = Vec::new();
    for key in required {
        let present = obj.and_then(|m| m.get(*key)).is_some_and(|v| match v {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::String(s) => !s.is_empty(),
            Value::Array(a) => !a.is_empty(),
            Value::Object(o) => !o.is_empty(),
            Value::Number(n) => n.as_i64().is_none_or(|i| i != 0),
        });
        if !present {
            missing.push(*key);
        }
    }
    if !missing.is_empty() {
        return Err(RpcError::tool_contract(
            "missing_required_arguments",
            format!("Missing required arguments: {}", missing.join(", ")),
            Some("$"),
            false,
            None,
        ));
    }
    Ok(json!({
        "calls": [arguments],
        "isBatch": false,
    }))
}

pub fn allocate_batch_token_budgets(
    results: &[Value],
    demands: &[i64],
    total: i64,
    response_token_budget: i64,
) -> Vec<Value> {
    let demands_sum: i64 = demands.iter().sum();
    let mut remaining = response_token_budget - (total - demands_sum).max(0) - 64;
    for (item, &demand) in results.iter().zip(demands.iter()) {
        if item
            .as_object()
            .and_then(|o| o.get("status"))
            .and_then(Value::as_str)
            != Some("ok")
        {
            remaining -= demand;
        }
    }
    let mut pending: Vec<usize> = results
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            item.as_object()
                .and_then(|o| o.get("status"))
                .and_then(Value::as_str)
                == Some("ok")
        })
        .map(|(i, _)| i)
        .collect();
    pending.sort_by_key(|&i| demands.get(i).copied().unwrap_or(0));

    let mut requests = Vec::new();
    let n = pending.len();
    for (position, index) in pending.into_iter().enumerate() {
        let denom = (n - position) as i64;
        let share = (remaining.div_euclid(denom)).max(1);
        let demand = demands.get(index).copied().unwrap_or(0);
        let granted = demand.min(share);
        remaining -= granted;
        if granted < demand {
            requests.push(json!({
                "index": index,
                "budget": granted,
            }));
        }
    }
    requests
}

pub fn validate_provenance_spans(spans: &Value, utf8_len: usize) -> bool {
    let Some(arr) = spans.as_array() else {
        return false;
    };
    let mut total: i64 = 0;
    for span in arr {
        let Some(obj) = span.as_object() else {
            return false;
        };
        let Some(start) = obj
            .get("start")
            .filter(|v| !v.is_boolean())
            .and_then(Value::as_i64)
        else {
            return false;
        };
        let Some(end) = obj
            .get("end")
            .filter(|v| !v.is_boolean())
            .and_then(Value::as_i64)
        else {
            return false;
        };
        if start < 0 || end < start {
            return false;
        }
        total += end - start;
    }
    total == utf8_len as i64
}

pub fn build_prefix_candidate(
    partial: &Map<String, Value>,
    is_read: bool,
    values: &Value,
    count: usize,
    spans: Option<&[Value]>,
) -> Value {
    let mut candidate = partial.clone();
    let extent = if is_read {
        let s = values.as_str().unwrap_or("");
        let selected: String = s.chars().take(count).collect();
        let bytes = selected.len();
        candidate.insert("content".to_string(), Value::String(selected));
        bytes
    } else {
        let arr = values.as_array().map(Vec::as_slice).unwrap_or(&[]);
        let take_n = count.min(arr.len());
        candidate.insert("items".to_string(), Value::Array(arr[..take_n].to_vec()));
        take_n
    };
    if let Some(span_list) = spans {
        let mut remaining = extent as i64;
        let mut selected_spans = Vec::new();
        for span in span_list {
            if remaining <= 0 {
                break;
            }
            if let Some(so) = span.as_object() {
                let start = so.get("start").and_then(Value::as_i64).unwrap_or(0);
                let end = so.get("end").and_then(Value::as_i64).unwrap_or(start);
                let taken = remaining.min(end - start);
                if taken > 0 {
                    let mut copy = so.clone();
                    copy.insert("end".to_string(), Value::from(start + taken));
                    selected_spans.push(Value::Object(copy));
                    remaining -= taken;
                }
            }
        }
        candidate.insert("provenance".to_string(), Value::Array(selected_spans));
    }
    json!({
        "candidate": Value::Object(candidate),
        "extent": extent,
    })
}

pub fn build_artifact_error_result(
    storage_code: Option<&str>,
    storage_transient: bool,
    storage_retry_after_ms: Option<i64>,
    contract_failures: &Map<String, Value>,
) -> Value {
    if let Some(sc) = storage_code {
        for (code, failure) in contract_failures {
            if let Some(fobj) = failure.as_object() {
                if fobj.get("storageCode").and_then(Value::as_str) == Some(sc) {
                    return json!({
                        "status": "error",
                        "error": {
                            "code": code,
                            "retryable": fobj.get("retryable").and_then(Value::as_bool).unwrap_or(false),
                            "nextAction": fobj.get("nextAction").and_then(Value::as_str).unwrap_or(""),
                        },
                    });
                }
            }
        }
    }
    let retryable = storage_code.is_some() && storage_transient;
    let retry_delay = if retryable {
        if let Some(ms) = storage_retry_after_ms {
            format!("Wait at least {ms} milliseconds before retrying. ")
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    let next_action = if retryable {
        format!(
            "{retry_delay}Retry this read once; do not re-execute the source tool to recover historical evidence."
        )
    } else {
        "The artifact store could not complete this read. Continue independent work and report the storage failure; do not repeat the source tool to recover historical evidence.".to_string()
    };
    json!({
        "status": "error",
        "error": {
            "code": "artifact_store_unavailable",
            "retryable": retryable,
            "nextAction": next_action,
        },
    })
}

// ── RPC entry points ─────────────────────────────────────────

pub fn rpc_media_descriptors_of(payload: &Value) -> RpcResult<Value> {
    let pairs = media_descriptors_of(payload.get("read_result").unwrap_or(&Value::Null));
    Ok(Value::Array(
        pairs.into_iter().map(|(r, m)| json!([r, m])).collect(),
    ))
}

pub fn rpc_mime_ext(payload: &Value) -> RpcResult<Value> {
    Ok(Value::String(
        mime_ext(payload.get("mime").and_then(Value::as_str).unwrap_or("")).to_string(),
    ))
}

pub fn rpc_metadata_refusal(payload: &Value) -> RpcResult<Value> {
    Ok(metadata_refusal(
        payload.get("result").filter(|v| !v.is_null()),
    ))
}

pub fn rpc_parse_cursor(payload: &Value) -> RpcResult<Value> {
    let prefixes: Vec<String> = payload
        .get("signed_prefixes")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let next_action = payload
        .get("invalid_next_action")
        .and_then(Value::as_str)
        .unwrap_or("");
    parse_cursor(payload.get("cursor"), &prefixes, next_action)
}

pub fn rpc_normalize_artifact_calls(payload: &Value) -> RpcResult<Value> {
    normalize_artifact_calls(
        payload.get("fn_name").and_then(Value::as_str).unwrap_or(""),
        payload.get("arguments").unwrap_or(&Value::Null),
        payload
            .get("batch_key")
            .and_then(Value::as_str)
            .unwrap_or(""),
    )
}

pub fn rpc_allocate_batch_token_budgets(payload: &Value) -> RpcResult<Value> {
    let empty = Vec::new();
    let results = payload
        .get("results")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let demands: Vec<i64> = payload
        .get("demands")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    let total = payload.get("total").and_then(Value::as_i64).unwrap_or(0);
    let budget = payload
        .get("response_token_budget")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    Ok(Value::Array(allocate_batch_token_budgets(
        results, &demands, total, budget,
    )))
}

pub fn rpc_validate_provenance_spans(payload: &Value) -> RpcResult<Value> {
    let utf8_len = payload.get("utf8_len").and_then(Value::as_u64).unwrap_or(0) as usize;
    Ok(Value::Bool(validate_provenance_spans(
        payload.get("spans").unwrap_or(&Value::Null),
        utf8_len,
    )))
}

pub fn rpc_build_prefix_candidate(payload: &Value) -> RpcResult<Value> {
    let partial = payload
        .get("partial")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::invalid_input("partial must be an object"))?;
    let is_read = payload
        .get("is_read")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let values = payload.get("values").unwrap_or(&Value::Null);
    let count = payload.get("count").and_then(Value::as_u64).unwrap_or(0) as usize;
    let spans = payload
        .get("spans")
        .and_then(Value::as_array)
        .map(Vec::as_slice);
    Ok(build_prefix_candidate(
        partial, is_read, values, count, spans,
    ))
}

pub fn rpc_build_artifact_error_result(payload: &Value) -> RpcResult<Value> {
    let empty_map = Map::new();
    let failures = payload
        .get("contract_failures")
        .and_then(Value::as_object)
        .unwrap_or(&empty_map);
    Ok(build_artifact_error_result(
        payload.get("storage_code").and_then(Value::as_str),
        payload
            .get("storage_transient")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        payload
            .get("storage_retry_after_ms")
            .and_then(Value::as_i64),
        failures,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_parses_signed_and_rejects_negative() {
        let signed =
            parse_cursor(Some(&json!("v1:abc")), &["v1:".to_string()], "fix cursor").unwrap();
        assert_eq!(signed, json!("v1:abc"));

        let err = parse_cursor(Some(&json!(-1)), &[], "fix cursor").unwrap_err();
        assert_eq!(err.code.as_deref(), Some("invalid_cursor"));
    }

    #[test]
    fn allocate_budgets_grants_small_pages_first() {
        let results = vec![json!({"status": "ok"}), json!({"status": "ok"})];
        let reqs = allocate_batch_token_budgets(&results, &[50, 500], 600, 300);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0]["index"], 1);
    }
}
