//! Semantic PPTD components expanded into editable native primitives
//! (`packages/tofu-media-studio/src`).

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::common::{compact_ws, html_escape, py_round, py_str_or_empty, RpcError, RpcResult};

pub const COMPONENT_TYPES: [&str; 6] = [
    "metric",
    "quote",
    "comparison",
    "timeline",
    "process",
    "code",
];

fn id_sanitize_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[^A-Za-z0-9_-]+").expect("valid regex"))
}

fn parse_bounds(component: &Map<String, Value>) -> RpcResult<(f64, f64, f64, f64)> {
    let Some(values) = component.get("bounds").and_then(Value::as_array) else {
        return Err(RpcError::value_error(
            "component bounds must be [x,y,w,h] positive numbers",
        ));
    };
    if values.len() != 4 {
        return Err(RpcError::value_error(
            "component bounds must be [x,y,w,h] positive numbers",
        ));
    }
    let mut nums = [0.0_f64; 4];
    for (i, v) in values.iter().enumerate() {
        // Python: isinstance(value, (int, float)) — note bool is subclass of int in Python,
        // but real bounds are numbers. Accept numbers (not strings/nulls).
        let n = match v {
            Value::Number(num) => num.as_f64(),
            Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
            _ => None,
        };
        let Some(f) = n else {
            return Err(RpcError::value_error(
                "component bounds must be [x,y,w,h] positive numbers",
            ));
        };
        nums[i] = f;
    }
    if nums[2] <= 0.0 || nums[3] <= 0.0 {
        return Err(RpcError::value_error(
            "component bounds must be [x,y,w,h] positive numbers",
        ));
    }
    Ok((nums[0], nums[1], nums[2], nums[3]))
}

fn rounded_bounds(b: (f64, f64, f64, f64)) -> Value {
    json!([
        py_round(b.0, 2),
        py_round(b.1, 2),
        py_round(b.2, 2),
        py_round(b.3, 2)
    ])
}

fn make_text(
    element_id: String,
    bounds: (f64, f64, f64, f64),
    value: String,
    style: &str,
    align: (&str, &str),
    overrides: &[(&str, Value)],
) -> Value {
    let mut content = Map::new();
    content.insert("style".into(), Value::String(style.to_owned()));
    content.insert("align".into(), json!([align.0, align.1]));
    content.insert("wrap".into(), Value::Bool(true));
    content.insert("fit".into(), Value::String("shrink".to_owned()));
    content.insert("text".into(), Value::String(value));
    for (k, v) in overrides {
        content.insert((*k).to_owned(), v.clone());
    }
    json!({
        "elementId": element_id,
        "elementType": "text",
        "bounds": rounded_bounds(bounds),
        "content": Value::Object(content),
    })
}

fn make_shape(
    element_id: String,
    bounds: (f64, f64, f64, f64),
    fill: &str,
    border: &str,
    shape: &str,
    adjustments: Option<&[i64]>,
) -> Value {
    let mut out = Map::new();
    out.insert("elementId".into(), Value::String(element_id));
    out.insert("elementType".into(), Value::String("shape".to_owned()));
    out.insert("bounds".into(), rounded_bounds(bounds));
    out.insert("shapeName".into(), Value::String(shape.to_owned()));
    out.insert("fill".into(), json!({ "type": "solid", "color": fill }));
    if !border.is_empty() {
        out.insert(
            "border".into(),
            json!({ "style": "solid", "width": 1, "color": border }),
        );
    }
    if let Some(adj) = adjustments {
        out.insert("adjustments".into(), json!(adj));
    }
    Value::Object(out)
}

fn expand_metric(
    component: &Map<String, Value>,
    cid: &str,
    bounds: (f64, f64, f64, f64),
) -> RpcResult<Vec<Value>> {
    let (x, y, width, height) = bounds;
    let value = compact_ws(&py_str_or_empty(component.get("value")), 120);
    let label = compact_ws(&py_str_or_empty(component.get("label")), 240);
    if value.is_empty() || label.is_empty() {
        return Err(RpcError::value_error(
            "metric component needs value and label",
        ));
    }
    let support = compact_ws(&py_str_or_empty(component.get("support")), 500);
    let source = compact_ws(&py_str_or_empty(component.get("source")), 240);
    let value_height = height * 0.42;
    let char_span = value
        .chars()
        .map(|c| if c.is_ascii() { 0.62 } else { 1.05 })
        .sum::<f64>()
        .max(1.0);
    let max_by_width = width / char_span;
    let value_font_size = (height * 0.24).min(max_by_width).clamp(28.0, 80.0);
    let mut out = vec![
        make_text(
            format!("{cid}--value"),
            (x, y, width, value_height),
            value,
            "$bignum",
            ("left", "middle"),
            &[("fontSize", json!(py_round(value_font_size, 1)))],
        ),
        make_text(
            format!("{cid}--label"),
            (x, y + height * 0.45, width, height * 0.16),
            label,
            "$body",
            ("left", "top"),
            &[("fontSize", json!(22)), ("bold", json!(true))],
        ),
    ];
    if !support.is_empty() {
        out.push(make_text(
            format!("{cid}--support"),
            (x, y + height * 0.64, width, height * 0.23),
            support,
            "$body",
            ("left", "top"),
            &[("fontSize", json!(15))],
        ));
    }
    if !source.is_empty() {
        out.push(make_text(
            format!("{cid}--source"),
            (x, y + height * 0.90, width, height * 0.10),
            source,
            "$caption",
            ("left", "bottom"),
            &[("fontSize", json!(10))],
        ));
    }
    Ok(out)
}

fn expand_quote(
    component: &Map<String, Value>,
    cid: &str,
    bounds: (f64, f64, f64, f64),
) -> RpcResult<Vec<Value>> {
    let (x, y, width, height) = bounds;
    let q_primary = py_str_or_empty(component.get("quote"));
    let q_src = if !q_primary.is_empty() {
        q_primary
    } else {
        py_str_or_empty(component.get("text"))
    };
    let quote = compact_ws(&q_src, 1200);
    if quote.is_empty() {
        return Err(RpcError::value_error("quote component needs quote"));
    }
    let attribution = compact_ws(&py_str_or_empty(component.get("attribution")), 300);
    Ok(vec![
        make_shape(
            format!("{cid}--rule"),
            (x, y, (width * 0.012).max(5.0), height),
            "$accent",
            "",
            "roundRect",
            None,
        ),
        make_text(
            format!("{cid}--quote"),
            (x + width * 0.05, y, width * 0.95, height * 0.76),
            format!("<p><strong>“{}”</strong></p>", html_escape(&quote, true)),
            "$title",
            ("left", "middle"),
            &[],
        ),
        make_text(
            format!("{cid}--attribution"),
            (
                x + width * 0.05,
                y + height * 0.78,
                width * 0.95,
                height * 0.22,
            ),
            if attribution.is_empty() {
                "—".to_owned()
            } else {
                attribution
            },
            "$caption",
            ("left", "top"),
            &[],
        ),
    ])
}

fn expand_comparison(
    component: &Map<String, Value>,
    cid: &str,
    bounds: (f64, f64, f64, f64),
) -> RpcResult<Vec<Value>> {
    let (x, y, width, height) = bounds;
    let gap = (width * 0.025).max(12.0);
    let panel_width = (width - gap) / 2.0;
    let mut out = Vec::new();
    for (side_index, side_name) in ["left", "right"].iter().enumerate() {
        let Some(side) = component.get(*side_name).and_then(Value::as_object) else {
            return Err(RpcError::value_error(
                "comparison component needs left and right objects",
            ));
        };
        let heading = compact_ws(&py_str_or_empty(side.get("heading")), 180);
        let points: Vec<String> = side
            .get("points")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|p| compact_ws(&py_str_or_empty(Some(p)), 300))
                    .filter(|s| !s.is_empty())
                    .take(6)
                    .collect()
            })
            .unwrap_or_default();
        if heading.is_empty() || points.is_empty() {
            return Err(RpcError::value_error(
                "comparison sides need heading and points",
            ));
        }
        let px = x + (side_index as f64) * (panel_width + gap);
        let prefix = format!("{cid}--{side_name}");
        out.push(make_shape(
            format!("{prefix}-panel"),
            (px, y, panel_width, height),
            "$bg",
            "$hairline",
            "roundRect",
            None,
        ));
        out.push(make_text(
            format!("{prefix}-heading"),
            (
                px + panel_width * 0.08,
                y + height * 0.07,
                panel_width * 0.84,
                height * 0.18,
            ),
            heading,
            "$body",
            ("left", "middle"),
            &[("fontSize", json!(24)), ("bold", json!(true))],
        ));
        let body = points
            .iter()
            .map(|pt| format!("<p>• {}</p>", html_escape(pt, true)))
            .collect::<Vec<_>>()
            .join("");
        out.push(make_text(
            format!("{prefix}-points"),
            (
                px + panel_width * 0.08,
                y + height * 0.29,
                panel_width * 0.84,
                height * 0.64,
            ),
            body,
            "$body",
            ("left", "top"),
            &[],
        ));
    }
    Ok(out)
}

fn expand_sequence(
    component: &Map<String, Value>,
    cid: &str,
    bounds: (f64, f64, f64, f64),
    process: bool,
) -> RpcResult<Vec<Value>> {
    let (x, y, width, height) = bounds;
    let items: Vec<&Map<String, Value>> = component
        .get("items")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_object).take(6).collect())
        .unwrap_or_default();
    if items.len() < 2 {
        return Err(RpcError::value_error(
            "timeline/process component needs at least two items",
        ));
    }
    let count = items.len();
    let slot = width / (count as f64);
    let center_y = y + height * if process { 0.32 } else { 0.42 };
    let mut out = Vec::new();
    if !process {
        let span_w = py_round(width - slot, 2);
        out.push(json!({
            "elementId": format!("{cid}--rail"),
            "elementType": "line",
            "bounds": [py_round(x + slot / 2.0, 2), py_round(center_y - 1.0, 2), span_w, 2],
            "viewBox": [span_w, 2],
            "points": format!("0,1 {span_w},1"),
            "border": { "style": "solid", "width": 2, "color": "$hairline" },
        }));
    }
    for (index, item) in items.iter().enumerate() {
        let item_x = x + (index as f64) * slot;
        let label = compact_ws(&py_str_or_empty(item.get("label")), 120);
        let detail = compact_ws(&py_str_or_empty(item.get("detail")), 280);
        if label.is_empty() {
            return Err(RpcError::value_error("timeline/process item needs label"));
        }
        let prefix = format!("{cid}--item-{}", index + 1);
        if process {
            out.push(make_shape(
                format!("{prefix}-shape"),
                (
                    item_x + slot * 0.04,
                    y + height * 0.10,
                    slot * 0.88,
                    height * 0.48,
                ),
                "$bg",
                "$primary",
                "chevron",
                Some(&[25000]),
            ));
        } else {
            let diameter = (height * 0.12).min(24.0);
            out.push(make_shape(
                format!("{prefix}-dot"),
                (
                    item_x + slot / 2.0 - diameter / 2.0,
                    center_y - diameter / 2.0,
                    diameter,
                    diameter,
                ),
                "$accent",
                "",
                "ellipse",
                None,
            ));
        }
        out.push(make_text(
            format!("{prefix}-label"),
            if process {
                (
                    item_x + slot * 0.14,
                    y + height * 0.10,
                    slot * 0.66,
                    height * 0.48,
                )
            } else {
                (
                    item_x + slot * 0.07,
                    y + height * 0.02,
                    slot * 0.78,
                    height * 0.20,
                )
            },
            label,
            "$body",
            ("center", "middle"),
            &[("bold", json!(true)), ("color", json!("$ink"))],
        ));
        if !detail.is_empty() {
            out.push(make_text(
                format!("{prefix}-detail"),
                (
                    item_x + slot * 0.07,
                    y + height * 0.61,
                    slot * 0.82,
                    height * 0.34,
                ),
                detail,
                "$caption",
                ("center", "middle"),
                &[],
            ));
        }
    }
    Ok(out)
}

fn expand_code(
    component: &Map<String, Value>,
    cid: &str,
    bounds: (f64, f64, f64, f64),
) -> RpcResult<Vec<Value>> {
    let (x, y, width, height) = bounds;
    let raw_code = py_str_or_empty(component.get("code"));
    let code: String = raw_code.trim().chars().take(4000).collect();
    if code.is_empty() {
        return Err(RpcError::value_error("code component needs code"));
    }
    let t_primary = py_str_or_empty(component.get("title"));
    let t_src = if !t_primary.is_empty() {
        t_primary
    } else {
        py_str_or_empty(component.get("language"))
    };
    let title = compact_ws(&t_src, 120);
    Ok(vec![
        make_shape(
            format!("{cid}--panel"),
            bounds,
            "$ink",
            "",
            "roundRect",
            None,
        ),
        make_text(
            format!("{cid}--title"),
            (
                x + width * 0.05,
                y + height * 0.04,
                width * 0.90,
                height * 0.10,
            ),
            if title.is_empty() {
                "CODE".to_owned()
            } else {
                title
            },
            "$caption",
            ("left", "middle"),
            &[("color", json!("$accent"))],
        ),
        make_text(
            format!("{cid}--code"),
            (
                x + width * 0.05,
                y + height * 0.16,
                width * 0.90,
                height * 0.78,
            ),
            html_escape(&code, true),
            "$body",
            ("left", "top"),
            &[
                ("color", json!("$bg")),
                ("fontFamily", json!("Aptos Mono")),
                ("lineHeight", json!(1.15)),
            ],
        ),
    ])
}

pub fn expand_page_components(page: &Value) -> RpcResult<Vec<Value>> {
    let empty_map = Map::new();
    let page_obj = page.as_object().unwrap_or(&empty_map);
    let mut elements: Vec<Value> = match page_obj.get("elements") {
        Some(Value::Array(arr)) => arr.clone(),
        _ => Vec::new(),
    };
    let components = match page_obj.get("components") {
        None | Some(Value::Null) => return Ok(elements),
        Some(Value::Array(arr)) if arr.is_empty() => return Ok(elements),
        Some(Value::Array(arr)) => arr,
        _ => return Err(RpcError::value_error("page components must be an array")),
    };

    let mut seen_ids: HashSet<String> = HashSet::new();
    for (idx0, component_val) in components.iter().enumerate() {
        let index = idx0 + 1;
        let Some(component) = component_val.as_object() else {
            return Err(RpcError::value_error(format!(
                "component {index} must be an object"
            )));
        };
        let ctype = py_str_or_empty(component.get("componentType"))
            .trim()
            .to_owned();
        if !COMPONENT_TYPES.contains(&ctype.as_str()) {
            return Err(RpcError::value_error(format!(
                "component {index} has unsupported componentType '{ctype}'"
            )));
        }
        let raw_id = {
            let s = py_str_or_empty(component.get("componentId"));
            if s.is_empty() {
                format!("component-{index}")
            } else {
                s
            }
        };
        let cid = id_sanitize_re()
            .replace_all(&raw_id, "-")
            .trim_matches('-')
            .to_owned();
        if cid.is_empty() || !seen_ids.insert(cid.clone()) {
            return Err(RpcError::value_error(format!(
                "component {index} needs a unique componentId"
            )));
        }
        let bounds = parse_bounds(component)?;
        let expanded = match ctype.as_str() {
            "metric" => expand_metric(component, &cid, bounds)?,
            "quote" => expand_quote(component, &cid, bounds)?,
            "comparison" => expand_comparison(component, &cid, bounds)?,
            "timeline" => expand_sequence(component, &cid, bounds, false)?,
            "process" => expand_sequence(component, &cid, bounds, true)?,
            "code" => expand_code(component, &cid, bounds)?,
            other => {
                return Err(RpcError::value_error(format!(
                    "unsupported componentType: {other}"
                )));
            }
        };
        elements.extend(expanded);
    }
    Ok(elements)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_all_semantic_components_and_escapes_code_html() {
        let page = json!({
            "elements": [{
                "elementId": "existing",
                "elementType": "text",
                "bounds": [40, 20, 400, 60],
                "content": {"text": "Title"}
            }],
            "components": [
                {
                    "componentId": "kpi-1",
                    "componentType": "metric",
                    "bounds": [40, 100, 300, 180],
                    "value": "94.2%",
                    "label": "Accuracy",
                    "support": "+3.1 pts vs baseline"
                },
                {
                    "componentId": "q-1",
                    "componentType": "quote",
                    "bounds": [360, 100, 400, 180],
                    "quote": "Simplicity scales.",
                    "attribution": "Author 2025"
                },
                {
                    "componentId": "cmp-1",
                    "componentType": "comparison",
                    "bounds": [40, 300, 600, 220],
                    "left": {"heading": "Before", "points": ["Slow", "Dense"]},
                    "right": {"heading": "After", "points": ["Fast", "Sparse"]}
                },
                {
                    "componentId": "tl-1",
                    "componentType": "timeline",
                    "bounds": [40, 540, 600, 140],
                    "items": [
                        {"label": "2024", "detail": "Prototype"},
                        {"label": "2025", "detail": "Release"}
                    ]
                },
                {
                    "componentId": "proc-1",
                    "componentType": "process",
                    "bounds": [660, 300, 560, 180],
                    "items": [
                        {"label": "Ingest", "detail": "Parse"},
                        {"label": "Verify", "detail": "Check"}
                    ]
                },
                {
                    "componentId": "code-1",
                    "componentType": "code",
                    "bounds": [660, 500, 560, 180],
                    "title": "Rust",
                    "code": "if a < b && c > 0 {}"
                }
            ]
        });
        let expanded = expand_page_components(&page).unwrap();
        assert_eq!(expanded[0]["elementId"], "existing");
        assert!(expanded
            .iter()
            .any(|e| e["elementId"] == "kpi-1--value" && e["content"]["text"] == "94.2%"));
        assert!(expanded.iter().any(|e| e["elementId"] == "q-1--quote"));
        assert!(expanded.iter().any(|e| e["elementId"] == "tl-1--rail"));
        assert!(expanded
            .iter()
            .any(|e| e["elementId"] == "proc-1--item-1-shape"));
        let code_el = expanded
            .iter()
            .find(|e| e["elementId"] == "code-1--code")
            .unwrap();
        assert_eq!(
            code_el["content"]["text"],
            "if a &lt; b &amp;&amp; c &gt; 0 {}"
        );
    }

    #[test]
    fn rejects_invalid_component_types_duplicate_ids_and_bad_bounds() {
        let non_arr = expand_page_components(&json!({"components": "bad"})).unwrap_err();
        assert_eq!(non_arr.error_type, "ValueError");
        assert_eq!(non_arr.message, "page components must be an array");

        let bad_type = expand_page_components(&json!({
            "components": [{"componentId": "c1", "componentType": "carousel", "bounds": [0, 0, 100, 100]}]
        }))
        .unwrap_err();
        assert_eq!(bad_type.error_type, "ValueError");
        assert!(bad_type
            .message
            .contains("unsupported componentType 'carousel'"));

        let dup_id = expand_page_components(&json!({
            "components": [
                {"componentId": "m1", "componentType": "metric", "bounds": [0, 0, 100, 100], "value": "1", "label": "A"},
                {"componentId": "m1", "componentType": "metric", "bounds": [120, 0, 100, 100], "value": "2", "label": "B"}
            ]
        }))
        .unwrap_err();
        assert_eq!(dup_id.error_type, "ValueError");
        assert!(dup_id.message.contains("unique componentId"));

        let bad_bounds = expand_page_components(&json!({
            "components": [{"componentId": "m1", "componentType": "metric", "bounds": [0, 0, -10, 50], "value": "1", "label": "A"}]
        }))
        .unwrap_err();
        assert_eq!(bad_bounds.error_type, "ValueError");
        assert_eq!(
            bad_bounds.message,
            "component bounds must be [x,y,w,h] positive numbers"
        );
    }
}
