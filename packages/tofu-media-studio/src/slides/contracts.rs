//! Request-shape contract for slide production jobs (`packages/tofu-media-studio/src`).

use serde_json::{json, Map, Value};

use crate::common::{py_str_or_empty, RpcError, RpcResult};

pub const DEFAULT_SLIDE_PAGES: i64 = 12;
pub const MIN_SLIDE_PAGES: i64 = 3;
pub const MAX_SLIDE_PAGES: i64 = 20;
pub const DEFAULT_SLIDE_SIZE: (i64, i64) = (1280, 720);
pub const ALLOWED_SLIDE_SIZES: [(i64, i64); 3] = [(1280, 720), (960, 540), (720, 540)];
pub const MAX_SLIDE_TOPIC_CHARS: usize = 4000;
pub const MAX_SLIDE_STYLE_CHARS: usize = 2000;
pub const MAX_SLIDE_MODEL_CHARS: usize = 256;
pub const MAX_SLIDE_IMAGE_REFERENCES: usize = 64;
pub const MAX_SLIDE_IMAGE_REFERENCE_CHARS: usize = 4096;

const PAGE_TYPES: [&str; 5] = ["cover", "table_of_contents", "chapter", "content", "final"];

const BRIEF_TEXT_LIMITS: [(&str, usize); 10] = [
    ("purpose", 600),
    ("key_message", 600),
    ("layout_hint", 600),
    ("content_notes", 4000),
    ("asset_prompt", 1200),
    ("asset_semantic_target", 280),
    ("layout_archetype", 64),
    ("visual_modality", 64),
    ("visual_anchor", 280),
    ("handoff", 280),
];

pub fn normalise_slide_page_count(value: Option<&Value>) -> i64 {
    let parsed = match value {
        None | Some(Value::Null) => DEFAULT_SLIDE_PAGES,
        Some(Value::Bool(b)) => {
            if *b {
                1
            } else {
                DEFAULT_SLIDE_PAGES
            }
        }
        Some(Value::Number(n)) => {
            let v = n
                .as_i64()
                .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))
                .unwrap_or(DEFAULT_SLIDE_PAGES);
            if v == 0 {
                DEFAULT_SLIDE_PAGES
            } else {
                v
            }
        }
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                DEFAULT_SLIDE_PAGES
            } else {
                t.parse::<i64>().unwrap_or(DEFAULT_SLIDE_PAGES)
            }
        }
        _ => DEFAULT_SLIDE_PAGES,
    };
    parsed.clamp(MIN_SLIDE_PAGES, MAX_SLIDE_PAGES)
}

pub fn normalise_slide_size(value: Option<&Value>) -> RpcResult<(i64, i64)> {
    let size = match value {
        None | Some(Value::Null) => return Ok(DEFAULT_SLIDE_SIZE),
        Some(Value::String(s)) => {
            let lower = s.trim().to_ascii_lowercase();
            ALLOWED_SLIDE_SIZES
                .iter()
                .copied()
                .find(|(w, h)| format!("{w}x{h}") == lower)
        }
        Some(Value::Array(arr)) if arr.len() == 2 => {
            let a = parse_int_strict(&arr[0]);
            let b = parse_int_strict(&arr[1]);
            match (a, b) {
                (Some(w), Some(h)) => Some((w, h)),
                _ => None,
            }
        }
        _ => None,
    };
    match size {
        Some(pair) if ALLOWED_SLIDE_SIZES.contains(&pair) => Ok(pair),
        _ => {
            let allowed = ALLOWED_SLIDE_SIZES
                .iter()
                .map(|(w, h)| format!("{w}x{h}"))
                .collect::<Vec<_>>()
                .join(", ");
            Err(RpcError::bad_request(
                format!("unsupported slide size; expected one of {allowed}"),
                "size",
            ))
        }
    }
}

fn parse_int_strict(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64)),
        Value::Bool(b) => Some(i64::from(*b)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

pub fn bounded_request_text(
    value: Option<&Value>,
    name: &str,
    maximum: usize,
    required: bool,
) -> RpcResult<String> {
    let text = py_str_or_empty(value).trim().to_owned();
    if required && text.is_empty() {
        return Err(RpcError::bad_request(
            format!("slide {name} is required"),
            name,
        ));
    }
    if text.chars().count() > maximum {
        return Err(RpcError::bad_request(
            format!("slide {name} exceeds the {maximum}-character limit"),
            name,
        ));
    }
    Ok(text)
}

pub fn normalise_slide_topic(value: Option<&Value>) -> RpcResult<String> {
    bounded_request_text(value, "topic", MAX_SLIDE_TOPIC_CHARS, true)
}

pub fn normalise_slide_material(value: Option<&Value>) -> String {
    py_str_or_empty(value).trim().to_owned()
}

pub fn normalise_slide_style(value: Option<&Value>) -> RpcResult<String> {
    bounded_request_text(value, "style", MAX_SLIDE_STYLE_CHARS, false)
}

pub fn normalise_slide_model(value: Option<&Value>) -> RpcResult<String> {
    bounded_request_text(value, "model", MAX_SLIDE_MODEL_CHARS, false)
}

pub fn normalise_slide_briefs(values: Option<&Value>, maximum: usize) -> Vec<Value> {
    let arr = match values {
        Some(Value::Array(a)) => a,
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    for raw in arr.iter().take(maximum) {
        let Some(obj) = raw.as_object() else {
            continue;
        };
        let mut page: Map<String, Value> = obj.clone();
        let raw_pt = py_str_or_empty(page.get("pageType"))
            .trim()
            .to_ascii_lowercase();
        let pt = if PAGE_TYPES.contains(&raw_pt.as_str()) {
            raw_pt
        } else {
            "content".to_owned()
        };
        page.insert("pageType".into(), Value::String(pt));
        for (field, limit) in BRIEF_TEXT_LIMITS {
            if page.contains_key(field) {
                let s = py_str_or_empty(page.get(field));
                let trimmed = s.trim();
                let clipped: String = trimmed.chars().take(limit).collect();
                page.insert(field.into(), Value::String(clipped));
            }
        }
        out.push(Value::Object(page));
    }
    out
}

pub fn normalise_slide_image_references(
    values: Option<&Value>,
) -> RpcResult<(Vec<String>, Vec<String>)> {
    let Some(v) = values else {
        return Ok((Vec::new(), Vec::new()));
    };
    if v.is_null() {
        return Ok((Vec::new(), Vec::new()));
    }
    let items: Vec<&Value> = match v {
        Value::String(_) => vec![v],
        Value::Array(arr) => arr.iter().collect(),
        _ => {
            return Err(RpcError::value_error(
                "slide image references must be iterable",
            ))
        }
    };
    let mut findings = Vec::new();
    let take_len = if items.len() > MAX_SLIDE_IMAGE_REFERENCES {
        findings.push(format!(
            "caller image reference limit {MAX_SLIDE_IMAGE_REFERENCES} reached; remaining references were omitted"
        ));
        MAX_SLIDE_IMAGE_REFERENCES
    } else {
        items.len()
    };
    let mut out = Vec::new();
    for raw in items.into_iter().take(take_len) {
        let reference = py_str_or_empty(Some(raw)).trim().to_owned();
        if reference.is_empty() {
            continue;
        }
        if reference.chars().count() > MAX_SLIDE_IMAGE_REFERENCE_CHARS {
            findings.push(
                "caller image reference exceeded the 4096-character limit and was omitted"
                    .to_owned(),
            );
            continue;
        }
        out.push(reference);
    }
    Ok((out, findings))
}

pub fn normalise_image_refs_json(values: Option<&Value>) -> RpcResult<Value> {
    let (refs, findings) = normalise_slide_image_references(values)?;
    Ok(json!({ "references": refs, "findings": findings }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalise_slide_page_count_and_size_enforce_bounds_and_allowlist() {
        assert_eq!(normalise_slide_page_count(None), DEFAULT_SLIDE_PAGES);
        assert_eq!(
            normalise_slide_page_count(Some(&json!(0))),
            DEFAULT_SLIDE_PAGES
        );
        assert_eq!(normalise_slide_page_count(Some(&json!(1))), MIN_SLIDE_PAGES);
        assert_eq!(
            normalise_slide_page_count(Some(&json!(99))),
            MAX_SLIDE_PAGES
        );
        assert_eq!(normalise_slide_page_count(Some(&json!(" 8 "))), 8);
        assert_eq!(
            normalise_slide_page_count(Some(&json!("bad"))),
            DEFAULT_SLIDE_PAGES
        );

        assert_eq!(normalise_slide_size(None).unwrap(), (1280, 720));
        assert_eq!(
            normalise_slide_size(Some(&json!("960X540"))).unwrap(),
            (960, 540)
        );
        assert_eq!(
            normalise_slide_size(Some(&json!([720, "540"]))).unwrap(),
            (720, 540)
        );

        let bad = normalise_slide_size(Some(&json!("1920x1080"))).unwrap_err();
        assert_eq!(bad.error_type, "BadRequest");
        assert_eq!(bad.field.as_deref(), Some("size"));
        assert!(
            bad.message.contains("unsupported slide size"),
            "{}",
            bad.message
        );
    }

    #[test]
    fn request_text_briefs_and_image_references_enforce_limits_and_fail_closed() {
        let missing = normalise_slide_topic(Some(&json!("   "))).unwrap_err();
        assert_eq!(missing.error_type, "BadRequest");
        assert_eq!(missing.field.as_deref(), Some("topic"));
        assert_eq!(missing.message, "slide topic is required");

        let too_long =
            normalise_slide_model(Some(&json!("m".repeat(MAX_SLIDE_MODEL_CHARS + 1)))).unwrap_err();
        assert_eq!(too_long.error_type, "BadRequest");
        assert_eq!(too_long.field.as_deref(), Some("model"));
        assert!(too_long.message.contains("exceeds the 256-character limit"));

        assert_eq!(normalise_slide_style(None).unwrap(), "");
        assert_eq!(
            normalise_slide_topic(Some(&json!("  Rust Q4  "))).unwrap(),
            "Rust Q4"
        );

        let briefs = normalise_slide_briefs(
            Some(&json!([
                {"pageType": "COVER", "purpose": "  open  ", "layout_archetype": "a".repeat(80)},
                {"pageType": "bogus", "key_message": "ok"},
                "ignored-non-object"
            ])),
            2,
        );
        assert_eq!(briefs.len(), 2);
        assert_eq!(briefs[0]["pageType"], json!("cover"));
        assert_eq!(briefs[0]["purpose"], json!("open"));
        assert_eq!(briefs[0]["layout_archetype"].as_str().unwrap().len(), 64);
        assert_eq!(briefs[1]["pageType"], json!("content"));

        // Non-iterable image references fail with ValueError.
        let bad_refs = normalise_slide_image_references(Some(&json!(123))).unwrap_err();
        assert_eq!(bad_refs.error_type, "ValueError");
        assert_eq!(bad_refs.message, "slide image references must be iterable");

        // Exceeding count and char cap emits findings and omits excess items.
        let mut refs: Vec<Value> = (0..=MAX_SLIDE_IMAGE_REFERENCES)
            .map(|i| json!(format!("https://example.com/{i}.png")))
            .collect();
        refs[0] = json!(
            "https://example.com/".to_string() + &"a".repeat(MAX_SLIDE_IMAGE_REFERENCE_CHARS)
        );
        let (kept, findings) = normalise_slide_image_references(Some(&Value::Array(refs))).unwrap();
        assert_eq!(kept.len(), MAX_SLIDE_IMAGE_REFERENCES - 1);
        assert_eq!(findings.len(), 2);
        assert!(findings[0].contains("limit 64 reached"), "{}", findings[0]);
        assert!(
            findings[1].contains("4096-character limit"),
            "{}",
            findings[1]
        );
    }
}
