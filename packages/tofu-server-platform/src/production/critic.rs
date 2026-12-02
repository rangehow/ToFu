#![forbid(unsafe_code)]
//! Shared candidate critic: prompt contract, reply parsing, and blind A/B
//! aggregation (`lib/production/critic.py`).

use crate::error::{RpcError, RpcResult};
use crate::production::util::{
    compact_ws, payload_obj, py_int, py_str, py_str_or_empty, slice_chars,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const DEFAULT_DIGEST_CHARS: usize = 28_000;

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "production.critic.prompt" => op_prompt(payload),
        "production.critic.parse_choice" => op_parse_choice(payload),
        "production.critic.blind_label_order" => op_blind_label_order(payload),
        "production.critic.aggregate_blind_pairwise" => op_aggregate_blind_pairwise(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown production op: {op}"
        ))),
    }
}

fn op_prompt(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let instruction = obj
        .get("instruction")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let score_keys: Vec<String> = obj
        .get("score_keys")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(py_str).collect())
        .unwrap_or_default();
    let digests = obj.get("digests").unwrap_or(&Value::Null);
    let digest_chars: Option<usize> = match obj.get("digest_chars") {
        Some(Value::Null) => None,
        Some(v) => Some(py_int(Some(v), DEFAULT_DIGEST_CHARS as i64).max(0) as usize),
        None => Some(DEFAULT_DIGEST_CHARS),
    };
    let score = format!(
        "{{{}}}",
        score_keys
            .iter()
            .map(|k| format!("\"{k}\":0"))
            .collect::<Vec<_>>()
            .join(",")
    );
    let candidates =
        serde_json::to_string(digests).map_err(|e| RpcError::value_error(e.to_string()))?;
    let tail = match digest_chars {
        None => candidates,
        Some(limit) => slice_chars(&candidates, limit),
    };
    let out = format!(
        "{instruction} Output ONLY JSON: {{\"winner\":1,\"reason\":\"specific concise reason\",\"scores\":[{score},{score}]}}. Scores are integers 0..10. Candidates:\n{tail}"
    );
    Ok(Value::String(out))
}

fn op_parse_choice(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let content = py_str_or_empty(obj.get("content"));
    let count = py_int(obj.get("count"), 0);
    let label = obj.get("label").and_then(Value::as_str).unwrap_or_default();
    let default_reason = obj
        .get("default_reason")
        .and_then(Value::as_str)
        .unwrap_or_default();

    // Greedy DOTALL `\{.*\}` is identical to first '{' through last '}'.
    let Some(start) = content.find('{') else {
        return Err(RpcError::value_error(format!(
            "{label} reply has no JSON object"
        )));
    };
    let Some(end) = content.rfind('}') else {
        return Err(RpcError::value_error(format!(
            "{label} reply has no JSON object"
        )));
    };
    if end < start {
        return Err(RpcError::value_error(format!(
            "{label} reply has no JSON object"
        )));
    }
    let slice = &content[start..=end];
    let raw: Value =
        serde_json::from_str(slice).map_err(|e| RpcError::value_error(e.to_string()))?;
    let raw_obj = raw
        .as_object()
        .ok_or_else(|| RpcError::value_error(format!("{label} reply has no JSON object")))?;

    // Python: `winner = int(raw.get('winner') or 0) - 1`
    let raw_winner = raw_obj.get("winner");
    let winner_one_based: i64 = match raw_winner {
        None | Some(Value::Null) | Some(Value::Bool(false)) => 0,
        Some(Value::Bool(true)) => 1,
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    f.trunc() as i64
                } else {
                    return Err(RpcError::value_error("invalid winner"));
                }
            } else {
                return Err(RpcError::value_error("invalid winner"));
            }
        }
        Some(Value::String(s)) => {
            if s.is_empty() {
                0
            } else {
                s.trim()
                    .parse::<i64>()
                    .map_err(|e| RpcError::value_error(e.to_string()))?
            }
        }
        Some(Value::Array(a)) if a.is_empty() => 0,
        Some(Value::Object(m)) if m.is_empty() => 0,
        _ => return Err(RpcError::value_error("invalid winner")),
    };
    let winner = winner_one_based - 1;
    if winner < 0 || winner >= count {
        return Err(RpcError::value_error(format!(
            "{label} selected an invalid candidate"
        )));
    }
    let reason_clean = compact_ws(&py_str_or_empty(raw_obj.get("reason")), 500);
    let reason = if reason_clean.is_empty() {
        default_reason.to_string()
    } else {
        reason_clean
    };
    let scores = raw_obj
        .get("scores")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(json!({
        "winner": winner,
        "reason": reason,
        "scores": scores,
    }))
}

fn blind_label_order(seed: &str) -> bool {
    let mut hasher = Sha256::new();
    hasher.update(seed.as_bytes());
    let digest = hasher.finalize();
    digest[0] % 2 == 0
}

fn op_blind_label_order(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let seed = obj.get("seed").and_then(Value::as_str).unwrap_or_default();
    Ok(Value::Bool(blind_label_order(seed)))
}

fn op_aggregate_blind_pairwise(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let inputs = obj
        .get("round_results")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("round_results must be a list"))?;

    let mut rounds: Vec<Value> = Vec::with_capacity(inputs.len());
    let mut wins: usize = 0;
    let mut candidate_total: i64 = 0;
    let mut baseline_total: i64 = 0;

    let sum_strict_ints = |val: &Value| -> i64 {
        let Some(map) = val.as_object() else {
            return 0;
        };
        map.values()
            .filter_map(|v| match v {
                Value::Number(n) => n.as_i64(),
                _ => None,
            })
            .sum()
    };

    for row in inputs {
        let map = row
            .as_object()
            .ok_or_else(|| RpcError::value_error("round entry must be an object"))?;
        let candidate_first = map
            .get("candidate_first")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let winner = py_int(map.get("winner"), 0);
        let reason = map
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let scores = map
            .get("scores")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let candidate_index: i64 = if candidate_first { 0 } else { 1 };
        let candidate_won = winner == candidate_index;
        if candidate_won {
            wins += 1;
        }
        let (candidate_scores, baseline_scores) = if scores.len() == 2 {
            (
                scores[candidate_index as usize].clone(),
                scores[(1 - candidate_index) as usize].clone(),
            )
        } else {
            (json!({}), json!({}))
        };
        candidate_total += sum_strict_ints(&candidate_scores);
        baseline_total += sum_strict_ints(&baseline_scores);
        rounds.push(json!({
            "candidate_position": candidate_index + 1,
            "winner_position": winner + 1,
            "candidate_won": candidate_won,
            "reason": reason,
            "candidate_scores": candidate_scores,
            "baseline_scores": baseline_scores,
        }));
    }

    let verdict = match wins {
        2 => "candidate",
        0 => "baseline",
        _ => "no preference",
    };
    let position_bias =
        rounds.len() >= 2 && rounds[0].get("winner_position") == rounds[1].get("winner_position");

    Ok(json!({
        "verdict": verdict,
        "preferred": verdict == "candidate",
        "position_bias": position_bias,
        "totals": {
            "candidate": candidate_total,
            "baseline": baseline_total,
        },
        "rounds": rounds,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_matches_slides_bytes() {
        let out = dispatch(
            "production.critic.prompt",
            &json!({
                "instruction": "Judge X.",
                "score_keys": ["content", "evidence"],
                "digests": [{"title": "a"}, {"title": "b"}],
                "digest_chars": 28000,
            }),
        )
        .unwrap();
        assert_eq!(
            out.as_str().unwrap(),
            "Judge X. Output ONLY JSON: {\"winner\":1,\"reason\":\"specific concise reason\",\"scores\":[{\"content\":0,\"evidence\":0},{\"content\":0,\"evidence\":0}]}. Scores are integers 0..10. Candidates:\n[{\"title\":\"a\"},{\"title\":\"b\"}]"
        );
    }

    #[test]
    fn parse_choice_validates_bounds() {
        let ok = dispatch(
            "production.critic.parse_choice",
            &json!({"content": "{\"winner\":2,\"reason\":\" r \",\"scores\":[]}", "count": 2, "label": "t", "default_reason": "d"}),
        )
        .unwrap();
        assert_eq!(ok, json!({"winner": 1, "reason": "r", "scores": []}));

        let err = dispatch(
            "production.critic.parse_choice",
            &json!({"content": "{\"winner\":3}", "count": 2, "label": "t", "default_reason": "d"}),
        )
        .unwrap_err();
        assert_eq!(err.error_type, "ValueError");
    }
}
