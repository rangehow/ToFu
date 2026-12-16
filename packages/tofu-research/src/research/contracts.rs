//! Canonical input and resource budgets for automated research jobs
//! (ports `packages/tofu-research/src/research` and `normalize_arxiv_id`).

use crate::error::{ResearchError, ResearchResult};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::OnceLock;

pub const DEFAULT_RESEARCH_IDEAS: i64 = 6;
pub const MIN_RESEARCH_IDEAS: i64 = 3;
pub const MAX_RESEARCH_IDEAS: i64 = 12;
pub const DEFAULT_RESEARCH_HARVEST_PAPERS: i64 = 60;
pub const MIN_RESEARCH_HARVEST_PAPERS: i64 = 3;
pub const MAX_RESEARCH_SEED_PAPERS: usize = 200;
pub const MAX_RESEARCH_DISCOVERY_QUERIES: usize = 6;
pub const MAX_RESEARCH_DISCOVERY_RESULTS_PER_QUERY: usize = 40;
pub const RESEARCH_DISCOVERY_STALE_ROUNDS: usize = 2;
pub const MAX_RESEARCH_DIRECTION_CHARS: usize = 2_000;
pub const MAX_RESEARCH_MODEL_CHARS: usize = 256;

fn re_arxiv_modern() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(\d{4}\.\d{4,5})(v\d+)?$").expect("valid static regex: arxiv_modern")
    })
}

fn re_arxiv_legacy() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^([a-z-]+/\d{7})(v\d+)?$").expect("valid static regex: arxiv_legacy")
    })
}

fn re_arxiv_prefixed() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^arxiv\s*:\s*([a-z-]+/\d{7}|\d{4}\.\d{4,5})(v\d+)?$")
            .expect("valid static regex: arxiv_prefixed")
    })
}

fn re_arxiv_url_modern() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"arxiv\.org/(?:abs|pdf)/(\d{4}\.\d{4,5}(?:v\d+)?)")
            .expect("valid static regex: arxiv_url_modern")
    })
}

fn re_arxiv_url_legacy() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"arxiv\.org/(?:abs|pdf)/([a-z-]+/\d{7}(?:v\d+)?)")
            .expect("valid static regex: arxiv_url_legacy")
    })
}

fn re_trailing_version() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)v\d+$").expect("valid static regex: trailing_version"))
}

pub fn extract_arxiv_id(url_or_id: &str) -> Option<String> {
    let s = url_or_id.trim();
    if let Some(c) = re_arxiv_modern().captures(s) {
        return Some(format!(
            "{}{}",
            &c[1],
            c.get(2).map(|m| m.as_str()).unwrap_or("")
        ));
    }
    if let Some(c) = re_arxiv_legacy().captures(s) {
        return Some(format!(
            "{}{}",
            &c[1],
            c.get(2).map(|m| m.as_str()).unwrap_or("")
        ));
    }
    if let Some(c) = re_arxiv_prefixed().captures(s) {
        return Some(format!(
            "{}{}",
            &c[1],
            c.get(2).map(|m| m.as_str()).unwrap_or("")
        ));
    }
    if let Some(c) = re_arxiv_url_modern().captures(s) {
        return Some(c[1].to_owned());
    }
    if let Some(c) = re_arxiv_url_legacy().captures(s) {
        return Some(c[1].to_owned());
    }
    None
}

pub fn normalize_arxiv_id(value: &Value) -> String {
    let text_opt: Option<&str> = match value {
        Value::String(s) => Some(s.as_str()),
        Value::Object(map) => ["arxiv_id", "id", "paper"].iter().find_map(|k| {
            map.get(*k)
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
        }),
        _ => None,
    };
    let Some(text) = text_opt else {
        return String::new();
    };
    let Some(extracted) = extract_arxiv_id(text) else {
        return String::new();
    };
    re_trailing_version()
        .replace(&extracted, "")
        .trim()
        .to_owned()
}

pub fn bounded_integer(
    value: &Value,
    default: i64,
    minimum: i64,
    maximum: i64,
    label: &str,
) -> ResearchResult<i64> {
    match value {
        Value::Null => Ok(default),
        Value::Bool(_) => Err(ResearchError::bad_request(
            format!("{label} must be an integer, not a boolean"),
            label,
        )),
        Value::Number(n) => {
            let parsed = if let Some(i) = n.as_i64() {
                i
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).unwrap_or(maximum)
            } else if let Some(f) = n.as_f64() {
                if !f.is_finite() {
                    return Err(ResearchError::bad_request(
                        format!("{label} must be an integer"),
                        label,
                    ));
                }
                f.trunc() as i64
            } else {
                return Err(ResearchError::bad_request(
                    format!("{label} must be an integer"),
                    label,
                ));
            };
            Ok(parsed.clamp(minimum, maximum))
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if let Ok(parsed) = trimmed.parse::<i64>() {
                Ok(parsed.clamp(minimum, maximum))
            } else if let Ok(parsed) = trimmed.parse::<i128>() {
                if parsed < minimum as i128 {
                    Ok(minimum)
                } else if parsed > maximum as i128 {
                    Ok(maximum)
                } else {
                    Ok(parsed as i64)
                }
            } else {
                Err(ResearchError::bad_request(
                    format!("{label} must be an integer"),
                    label,
                ))
            }
        }
        _ => Err(ResearchError::bad_request(
            format!("{label} must be an integer"),
            label,
        )),
    }
}

pub fn normalize_research_idea_count(value: &Value) -> ResearchResult<i64> {
    bounded_integer(
        value,
        DEFAULT_RESEARCH_IDEAS,
        MIN_RESEARCH_IDEAS,
        MAX_RESEARCH_IDEAS,
        "n_ideas",
    )
}

pub fn normalize_research_harvest_count(value: &Value) -> ResearchResult<i64> {
    bounded_integer(
        value,
        DEFAULT_RESEARCH_HARVEST_PAPERS,
        MIN_RESEARCH_HARVEST_PAPERS,
        MAX_RESEARCH_SEED_PAPERS as i64,
        "harvest_n",
    )
}

pub fn normalize_research_seed_arxiv_ids(value: &Value) -> ResearchResult<Vec<String>> {
    if value.is_null() {
        return Ok(Vec::new());
    }
    let Some(arr) = value.as_array() else {
        return Err(ResearchError::bad_request(
            "seed_arxiv_ids must be an array of arXiv ids",
            "seed_arxiv_ids",
        ));
    };
    if arr.len() > MAX_RESEARCH_SEED_PAPERS {
        return Err(ResearchError::bad_request(
            format!("seed_arxiv_ids accepts at most {MAX_RESEARCH_SEED_PAPERS} papers"),
            "seed_arxiv_ids",
        ));
    }
    let mut normalized = Vec::new();
    let mut seen = HashSet::new();
    for (index, item) in arr.iter().enumerate() {
        let aid = normalize_arxiv_id(item);
        if aid.is_empty() {
            return Err(ResearchError::bad_request(
                format!("seed_arxiv_ids[{index}] is not a valid arXiv id"),
                "seed_arxiv_ids",
            ));
        }
        if seen.insert(aid.clone()) {
            normalized.push(aid);
        }
    }
    Ok(normalized)
}

pub fn normalize_discovered_arxiv_ids(value: &Value) -> Vec<String> {
    let Some(arr) = value.as_array() else {
        return Vec::new();
    };
    let mut normalized = Vec::new();
    let mut seen = HashSet::new();
    for item in arr.iter().take(MAX_RESEARCH_SEED_PAPERS) {
        let aid = normalize_arxiv_id(item);
        if !aid.is_empty() && seen.insert(aid.clone()) {
            normalized.push(aid);
        }
    }
    normalized
}

pub fn normalize_research_request(
    direction: &Value,
    lang: &Value,
    n_ideas: &Value,
    seed_arxiv_ids: &Value,
    model: &Value,
) -> ResearchResult<Value> {
    let Some(dir_str) = direction.as_str() else {
        return Err(ResearchError::bad_request(
            "direction must be a string",
            "direction",
        ));
    };
    let normalized_direction = dir_str.trim();
    if normalized_direction.is_empty() {
        return Err(ResearchError::bad_request(
            "direction is required",
            "direction",
        ));
    }
    if normalized_direction.chars().count() > MAX_RESEARCH_DIRECTION_CHARS {
        return Err(ResearchError::bad_request(
            format!("direction exceeds {MAX_RESEARCH_DIRECTION_CHARS} characters"),
            "direction",
        ));
    }

    let normalized_lang = match lang {
        Value::Null => "en".to_string(),
        Value::String(s) => {
            let t = s.trim().to_ascii_lowercase();
            if t.is_empty() {
                "en".to_string()
            } else {
                t
            }
        }
        _ => return Err(ResearchError::bad_request("lang must be a string", "lang")),
    };
    if normalized_lang != "en" && normalized_lang != "zh" {
        return Err(ResearchError::bad_request(
            "lang must be 'en' or 'zh'",
            "lang",
        ));
    }

    let normalized_model = match model {
        Value::Null => String::new(),
        Value::String(s) => s.trim().to_string(),
        _ => {
            return Err(ResearchError::bad_request(
                "model must be a string",
                "model",
            ))
        }
    };
    if normalized_model.chars().count() > MAX_RESEARCH_MODEL_CHARS {
        return Err(ResearchError::bad_request(
            format!("model exceeds {MAX_RESEARCH_MODEL_CHARS} characters"),
            "model",
        ));
    }

    let ideas = normalize_research_idea_count(n_ideas)?;
    let seeds = normalize_research_seed_arxiv_ids(seed_arxiv_ids)?;

    Ok(json!({
        "direction": normalized_direction,
        "lang": normalized_lang,
        "n_ideas": ideas,
        "seed_arxiv_ids": seeds,
        "model": normalized_model,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_research_request_basic() {
        let res = normalize_research_request(
            &json!("  KV cache compression "),
            &json!("EN"),
            &json!(20),
            &json!(["2401.12345v2", "https://arxiv.org/abs/2401.12345"]),
            &json!(" gpt-5 "),
        )
        .unwrap();
        assert_eq!(res["direction"], "KV cache compression");
        assert_eq!(res["lang"], "en");
        assert_eq!(res["n_ideas"], 12);
        assert_eq!(res["seed_arxiv_ids"], json!(["2401.12345"]));
        assert_eq!(res["model"], "gpt-5");
    }

    #[test]
    fn test_bool_rejected() {
        let err = normalize_research_idea_count(&json!(true)).unwrap_err();
        assert_eq!(err.error_type, "BadRequest");
        assert_eq!(err.field.as_deref(), Some("n_ideas"));
    }
}
