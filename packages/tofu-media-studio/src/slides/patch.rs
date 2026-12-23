use crate::common::{py_round, py_str, py_str_or_empty};
use regex::Regex;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::OnceLock;

use super::pptd::{py_repr, py_repr_str, resolve_media};

pub const PATCH_OPS: &[&str] = &[
    "add_element",
    "delete",
    "duplicate",
    "set_bounds",
    "set_chart",
    "set_image",
    "set_shape",
    "set_style",
    "set_table",
    "set_text",
    "swap_image",
];

const STYLE_KEYS: &[&str] = &[
    "align",
    "backgroundColor",
    "bold",
    "color",
    "fontFamily",
    "fontSize",
    "italic",
    "letterSpacing",
    "lineHeight",
];

const MAX_TEXT_CHARS: usize = 4000;

fn remote_url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:https?://|data:)").expect("valid regex"))
}

fn component_text_fields(ctype: &str) -> Option<(&'static str, &'static [&'static str])> {
    match ctype {
        "metric" => Some(("value", &["value", "label", "support", "source"])),
        "quote" => Some(("text", &["text", "source"])),
        "code" => Some(("code", &["code"])),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetKind {
    Element,
    Component,
}

fn find_target_pos(raw: &Value, target: &str) -> Option<(TargetKind, usize)> {
    if let Some(elements) = raw.get("elements").and_then(Value::as_array) {
        for (i, el) in elements.iter().enumerate() {
            if el.is_object() && py_str_or_empty(el.get("elementId")) == target {
                return Some((TargetKind::Element, i));
            }
        }
    }
    if let Some(components) = raw.get("components").and_then(Value::as_array) {
        for (i, comp) in components.iter().enumerate() {
            if comp.is_object() && py_str_or_empty(comp.get("componentId")) == target {
                return Some((TargetKind::Component, i));
            }
        }
    }
    None
}

fn compact_change(value: &Value, limit: usize) -> String {
    let text = match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Object(_) | Value::Array(_) => py_repr(value),
        other => py_str(other),
    };
    let count = text.chars().count();
    if count <= limit {
        text
    } else {
        let mut out: String = text.chars().take(limit.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn is_strict_number(v: &Value) -> bool {
    v.is_number()
}

pub fn apply_ops(deck_root: &str, raw_in: &Value, ops: &[Value]) -> Value {
    let mut raw = raw_in.clone();
    let mut changes: Vec<Value> = Vec::new();
    let mut errors: Vec<String> = Vec::new();

    for (pos_zero, op) in ops.iter().enumerate() {
        let position = pos_zero + 1;
        let Some(op_obj) = op.as_object() else {
            errors.push(format!("op {position}: not an object"));
            continue;
        };
        let name = py_str_or_empty(op_obj.get("op"));
        if !PATCH_OPS.contains(&name.as_str()) {
            let vocab = format!(
                "[{}]",
                PATCH_OPS
                    .iter()
                    .map(|s| format!("'{s}'"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            errors.push(format!(
                "op {position}: unknown op {} (vocabulary: {vocab})",
                py_repr_str(&name)
            ));
            continue;
        }
        if name == "add_element" {
            match apply_add_element(&mut raw, op_obj, deck_root) {
                Err(e) => errors.push(format!("op {position} (add_element): {e}")),
                Ok(change) => changes.push(change),
            }
            continue;
        }
        let target = py_str_or_empty(op_obj.get("target")).trim().to_string();
        if target.is_empty() {
            errors.push(format!("op {position} ({name}): target is required"));
            continue;
        }
        let Some((kind, index)) = find_target_pos(&raw, &target) else {
            errors.push(format!(
                "op {position} ({name}): no element or component with id {} on this page",
                py_repr_str(&target)
            ));
            continue;
        };

        let result: Result<Value, String> = match name.as_str() {
            "set_text" => {
                let text_opt = op_obj.get("text").and_then(Value::as_str);
                match text_opt {
                    None => Err("set_text needs a non-empty text string".to_string()),
                    Some(t) if t.trim().is_empty() => {
                        Err("set_text needs a non-empty text string".to_string())
                    }
                    Some(t) if t.chars().count() > MAX_TEXT_CHARS => {
                        Err(format!("set_text text exceeds {MAX_TEXT_CHARS} chars"))
                    }
                    Some(t) => {
                        let coll_key = match kind {
                            TargetKind::Element => "elements",
                            TargetKind::Component => "components",
                        };
                        let item = &mut raw[coll_key][index];
                        if kind == TargetKind::Element {
                            let etype = py_str_or_empty(item.get("elementType"));
                            if etype != "text" {
                                Err(format!(
                                    "set_text only writes text elements; {} needs edit_slides",
                                    py_repr(item.get("elementType").unwrap_or(&Value::Null))
                                ))
                            } else if !item.get("content").is_some_and(Value::is_object) {
                                Err("text element has no content object".to_string())
                            } else {
                                let before =
                                    item["content"].get("text").cloned().unwrap_or(Value::Null);
                                item["content"]["text"] = Value::String(t.to_string());
                                Ok(json!({
                                    "op": "set_text",
                                    "target": item.get("elementId").cloned().unwrap_or(Value::Null),
                                    "kind": "text",
                                    "before": compact_change(&before, 120),
                                    "after": compact_change(&Value::String(t.to_string()), 120),
                                }))
                            }
                        } else {
                            let ctype = py_str_or_empty(item.get("componentType"));
                            match component_text_fields(&ctype) {
                                None => Err(format!(
                                    "component {} has no patchable text field; use edit_slides for structural changes",
                                    py_repr_str(&ctype)
                                )),
                                Some((default_field, allowed)) => {
                                    let field_raw = py_str_or_empty(op_obj.get("field"));
                                    let field = if field_raw.is_empty() {
                                        default_field.to_string()
                                    } else {
                                        field_raw
                                    };
                                    if !allowed.contains(&field.as_str()) {
                                        let allowed_tuple = if allowed.len() == 1 {
                                            format!("('{}',)", allowed[0])
                                        } else {
                                            format!(
                                                "({})",
                                                allowed
                                                    .iter()
                                                    .map(|s| format!("'{s}'"))
                                                    .collect::<Vec<_>>()
                                                    .join(", ")
                                            )
                                        };
                                        Err(format!(
                                            "component {} text field must be one of {allowed_tuple}, got {}",
                                            py_repr_str(&ctype),
                                            py_repr_str(&field)
                                        ))
                                    } else {
                                        let before = item
                                            .get(&field)
                                            .cloned()
                                            .unwrap_or(Value::Null);
                                        item[&field] = Value::String(t.to_string());
                                        Ok(json!({
                                            "op": "set_text",
                                            "target": item.get("componentId").cloned().unwrap_or(Value::Null),
                                            "kind": format!("{ctype}.{field}"),
                                            "before": compact_change(&before, 120),
                                            "after": compact_change(&Value::String(t.to_string()), 120),
                                        }))
                                    }
                                }
                            }
                        }
                    }
                }
            }
            "set_style" => {
                if kind != TargetKind::Element {
                    Err("set_style only styles text elements".to_string())
                } else {
                    let item = &mut raw["elements"][index];
                    let etype = py_str_or_empty(item.get("elementType"));
                    if etype != "text" {
                        Err("set_style only styles text elements".to_string())
                    } else {
                        match op_obj
                            .get("props")
                            .or_else(|| op_obj.get("style"))
                            .and_then(Value::as_object)
                        {
                            None => Err("set_style needs a non-empty props object".to_string()),
                            Some(props) if props.is_empty() => {
                                Err("set_style needs a non-empty props object".to_string())
                            }
                            Some(props) => {
                                let mut unknown: Vec<String> = props
                                    .keys()
                                    .filter(|k| !STYLE_KEYS.contains(&k.as_str()))
                                    .cloned()
                                    .collect();
                                unknown.sort();
                                if !unknown.is_empty() {
                                    let u_str = format!(
                                        "[{}]",
                                        unknown
                                            .iter()
                                            .map(|s| py_repr_str(s))
                                            .collect::<Vec<_>>()
                                            .join(", ")
                                    );
                                    let a_str = format!(
                                        "[{}]",
                                        STYLE_KEYS
                                            .iter()
                                            .map(|s| format!("'{s}'"))
                                            .collect::<Vec<_>>()
                                            .join(", ")
                                    );
                                    Err(format!("unknown style keys {u_str}; allowed: {a_str}"))
                                } else {
                                    let mut err: Option<String> = None;
                                    let mut normalized_props = props.clone();
                                    if let Some(fs) = props.get("fontSize") {
                                        if !fs.is_null() {
                                            let bad = match fs.as_f64() {
                                                Some(v) if is_strict_number(fs) => {
                                                    v <= 0.0 || v > 400.0
                                                }
                                                _ => true,
                                            };
                                            if bad {
                                                err = Some(format!(
                                                    "fontSize {} out of range (0, 400]",
                                                    py_repr(fs)
                                                ));
                                            }
                                        }
                                    }
                                    if err.is_none() {
                                        for flag in ["bold", "italic"] {
                                            if let Some(v) = props.get(flag) {
                                                if !v.is_boolean() {
                                                    err = Some(format!("{flag} must be boolean"));
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                    if err.is_none() {
                                        if let Some(align) = props.get("align") {
                                            if !align.is_null() {
                                                if let Some(h_str) = align.as_str() {
                                                    if matches!(h_str, "left" | "center" | "right")
                                                    {
                                                        let prev_v = item
                                                            .get("content")
                                                            .and_then(|c| c.get("align"))
                                                            .and_then(Value::as_array)
                                                            .and_then(|a| a.get(1))
                                                            .and_then(Value::as_str)
                                                            .filter(|v| {
                                                                matches!(
                                                                    *v,
                                                                    "top" | "middle" | "bottom"
                                                                )
                                                            })
                                                            .unwrap_or("top");
                                                        normalized_props.insert(
                                                            "align".into(),
                                                            json!([h_str, prev_v]),
                                                        );
                                                    } else {
                                                        err = Some(
                                                            "align must be left|center|right or [left|center|right, top|middle|bottom]"
                                                                .to_string(),
                                                        );
                                                    }
                                                } else {
                                                    let ok = align.as_array().is_some_and(|a| {
                                                        a.len() == 2
                                                            && matches!(
                                                                a[0].as_str(),
                                                                Some("left" | "center" | "right")
                                                            )
                                                            && matches!(
                                                                a[1].as_str(),
                                                                Some("top" | "middle" | "bottom")
                                                            )
                                                    });
                                                    if !ok {
                                                        err = Some(
                                                            "align must be [left|center|right, top|middle|bottom]"
                                                                .to_string(),
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    if let Some(e) = err {
                                        Err(e)
                                    } else if !item.get("content").is_some_and(Value::is_object) {
                                        Err("text element has no content object".to_string())
                                    } else {
                                        let mut before_map = serde_json::Map::new();
                                        if let Some(c) =
                                            item.get_mut("content").and_then(Value::as_object_mut)
                                        {
                                            for (k, v) in &normalized_props {
                                                before_map.insert(
                                                    k.clone(),
                                                    c.get(k).cloned().unwrap_or(Value::Null),
                                                );
                                                c.insert(k.clone(), v.clone());
                                            }
                                        }
                                        Ok(json!({
                                            "op": "set_style",
                                            "target": item.get("elementId").cloned().unwrap_or(Value::Null),
                                            "kind": "style",
                                            "before": compact_change(&Value::Object(before_map), 120),
                                            "after": compact_change(&Value::Object(normalized_props), 120),
                                        }))
                                    }
                                }
                            }
                        }
                    }
                }
            }
            "set_bounds" => match op_obj.get("bounds").and_then(Value::as_array) {
                Some(b) if b.len() == 4 && b.iter().all(is_strict_number) => {
                    let vals: Vec<f64> = b.iter().filter_map(Value::as_f64).collect();
                    if vals[2] <= 0.0 || vals[3] <= 0.0 {
                        Err("bounds w/h must be positive".to_string())
                    } else {
                        let coll_key = match kind {
                            TargetKind::Element => "elements",
                            TargetKind::Component => "components",
                        };
                        let item = &mut raw[coll_key][index];
                        let before = item.get("bounds").cloned().unwrap_or(Value::Null);
                        let new_b: Vec<Value> =
                            vals.iter().map(|&v| json!(py_round(v, 2))).collect();
                        let new_b_val = Value::Array(new_b);
                        item["bounds"] = new_b_val.clone();
                        let tgt = if kind == TargetKind::Element {
                            item.get("elementId").cloned().unwrap_or(Value::Null)
                        } else {
                            item.get("componentId").cloned().unwrap_or(Value::Null)
                        };
                        Ok(json!({
                            "op": "set_bounds",
                            "target": tgt,
                            "kind": "geometry",
                            "before": compact_change(&before, 120),
                            "after": compact_change(&new_b_val, 120),
                        }))
                    }
                }
                _ => Err("set_bounds needs [x, y, w, h] numbers".to_string()),
            },
            "swap_image" => {
                if kind != TargetKind::Element {
                    Err("swap_image only retargets image elements".to_string())
                } else {
                    let item = &mut raw["elements"][index];
                    let etype = py_str_or_empty(item.get("elementType"));
                    if etype != "image" {
                        Err("swap_image only retargets image elements".to_string())
                    } else {
                        let src = py_str_or_empty(op_obj.get("src")).trim().to_string();
                        if src.is_empty() {
                            Err("swap_image needs a non-empty src".to_string())
                        } else {
                            let mut check_err: Option<String> = None;
                            if !remote_url_re().is_match(&src) {
                                match resolve_media(deck_root, &Value::String(src.clone())) {
                                    Ok(local) => {
                                        if !Path::new(&local).is_file() {
                                            check_err = Some(format!(
                                                "swap_image media file missing: {src}"
                                            ));
                                        }
                                    }
                                    Err(e) => {
                                        check_err =
                                            Some(format!("swap_image src rejected: {}", e.message));
                                    }
                                }
                            }
                            if let Some(e) = check_err {
                                Err(e)
                            } else {
                                let before = item.get("src").cloned().unwrap_or(Value::Null);
                                item["src"] = Value::String(src.clone());
                                Ok(json!({
                                    "op": "swap_image",
                                    "target": item.get("elementId").cloned().unwrap_or(Value::Null),
                                    "kind": "media",
                                    "before": compact_change(&before, 120),
                                    "after": compact_change(&Value::String(src), 120),
                                }))
                            }
                        }
                    }
                }
            }
            "set_chart" => {
                if kind != TargetKind::Element {
                    Err("set_chart only edits chart elements".to_string())
                } else {
                    apply_set_chart(&mut raw["elements"][index], op_obj)
                }
            }
            "set_table" => {
                if kind != TargetKind::Element {
                    Err("set_table only edits table elements".to_string())
                } else {
                    apply_set_table(&mut raw["elements"][index], op_obj)
                }
            }
            "set_shape" => {
                if kind != TargetKind::Element {
                    Err("set_shape only edits shape elements".to_string())
                } else {
                    apply_set_shape(&mut raw["elements"][index], op_obj)
                }
            }
            "set_image" => {
                if kind != TargetKind::Element {
                    Err("set_image only edits image elements".to_string())
                } else {
                    apply_set_image(&mut raw["elements"][index], op_obj, deck_root)
                }
            }
            "delete" => {
                let coll_key = match kind {
                    TargetKind::Element => "elements",
                    TargetKind::Component => "components",
                };
                if let Some(arr) = raw.get_mut(coll_key).and_then(Value::as_array_mut) {
                    arr.remove(index);
                }
                let kind_str = match kind {
                    TargetKind::Element => "element",
                    TargetKind::Component => "component",
                };
                Ok(json!({
                    "op": "delete",
                    "target": target,
                    "kind": kind_str,
                    "before": "",
                    "after": "",
                }))
            }
            "duplicate" => {
                let coll_key = match kind {
                    TargetKind::Element => "elements",
                    TargetKind::Component => "components",
                };
                let id_key = match kind {
                    TargetKind::Element => "elementId",
                    TargetKind::Component => "componentId",
                };
                let orig = raw[coll_key][index].clone();
                let mut clone = orig.clone();
                let base_raw = py_str_or_empty(orig.get(id_key));
                let base = if base_raw.is_empty() {
                    "el".to_string()
                } else {
                    base_raw
                };
                let requested = py_str_or_empty(op_obj.get("newId")).trim().to_string();
                let new_id_res: Result<String, String> = if requested.is_empty() {
                    let mut minted = None;
                    for suffix in 2..=99 {
                        let cand = format!("{base}-copy{suffix}");
                        if find_target_pos(&raw, &cand).is_none() {
                            minted = Some(cand);
                            break;
                        }
                    }
                    minted.ok_or_else(|| "duplicate could not mint a unique id".to_string())
                } else if find_target_pos(&raw, &requested).is_some() {
                    Err(format!(
                        "duplicate id {} already exists on this page",
                        py_repr_str(&requested)
                    ))
                } else {
                    Ok(requested)
                };
                match new_id_res {
                    Err(e) => Err(e),
                    Ok(new_id) => {
                        clone[id_key] = Value::String(new_id.clone());
                        let mut dx_dy_err: Option<String> = None;
                        if let Some(bounds) = clone.get("bounds").and_then(Value::as_array) {
                            if bounds.len() == 4 {
                                let parse_delta = |key: &str| -> Result<f64, ()> {
                                    match op_obj.get(key) {
                                        None => Ok(24.0),
                                        Some(Value::Number(n)) => n.as_f64().ok_or(()),
                                        Some(Value::String(s)) => {
                                            s.trim().parse::<f64>().map_err(|_| ())
                                        }
                                        Some(Value::Bool(b)) => Ok(if *b { 1.0 } else { 0.0 }),
                                        _ => Err(()),
                                    }
                                };
                                match (parse_delta("dx"), parse_delta("dy")) {
                                    (Ok(dx), Ok(dy)) => {
                                        let x0 = bounds[0].as_f64().unwrap_or(0.0);
                                        let y0 = bounds[1].as_f64().unwrap_or(0.0);
                                        clone["bounds"] = json!([
                                            py_round(x0 + dx, 2),
                                            py_round(y0 + dy, 2),
                                            bounds[2].clone(),
                                            bounds[3].clone()
                                        ]);
                                    }
                                    _ => {
                                        dx_dy_err =
                                            Some("duplicate dx/dy must be numbers".to_string());
                                    }
                                }
                            }
                        }
                        if let Some(e) = dx_dy_err {
                            Err(e)
                        } else {
                            if let Some(arr) = raw.get_mut(coll_key).and_then(Value::as_array_mut) {
                                arr.insert(index + 1, clone);
                            }
                            Ok(json!({
                                "op": "duplicate",
                                "target": orig.get(id_key).cloned().unwrap_or(Value::Null),
                                "kind": "create",
                                "before": "",
                                "after": new_id,
                            }))
                        }
                    }
                }
            }
            other => Err(format!("unsupported patch operation: {other}")),
        };

        match result {
            Err(e) => errors.push(format!("op {position} ({name}): {e}")),
            Ok(mut change) => {
                change["page_target"] = Value::String(target);
                changes.push(change);
            }
        }
    }

    json!({
        "raw": raw,
        "changes": changes,
        "errors": errors,
    })
}

fn mint_unique_element_id(
    raw: &Value,
    prefix: &str,
    requested: Option<&str>,
) -> Result<String, String> {
    if let Some(req) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        if find_target_pos(raw, req).is_some() {
            return Err(format!(
                "element id {} already exists on this page",
                py_repr_str(req)
            ));
        }
        return Ok(req.to_owned());
    }
    for idx in 1..=999 {
        let cand = format!("{prefix}-{idx}");
        if find_target_pos(raw, &cand).is_none() {
            return Ok(cand);
        }
    }
    Err("could not mint a unique element id".to_string())
}

fn parse_valid_bounds(val: Option<&Value>, default: [f64; 4]) -> Result<Value, String> {
    match val {
        None => Ok(json!(default)),
        Some(Value::Array(b)) if b.len() == 4 && b.iter().all(is_strict_number) => {
            let vals: Vec<f64> = b.iter().filter_map(Value::as_f64).collect();
            if vals[2] <= 0.0 || vals[3] <= 0.0 {
                return Err("bounds w/h must be positive".to_string());
            }
            Ok(Value::Array(
                vals.iter().map(|&v| json!(py_round(v, 2))).collect(),
            ))
        }
        _ => Err("bounds must be [x, y, w, h] numbers".to_string()),
    }
}

fn apply_add_element(
    raw: &mut Value,
    op_obj: &serde_json::Map<String, Value>,
    deck_root: &str,
) -> Result<Value, String> {
    let el_spec = op_obj
        .get("element")
        .and_then(Value::as_object)
        .unwrap_or(op_obj);
    let etype = py_str_or_empty(
        el_spec
            .get("elementType")
            .or_else(|| el_spec.get("type"))
            .or_else(|| op_obj.get("elementType")),
    )
    .trim()
    .to_ascii_lowercase();
    let requested_id = el_spec
        .get("elementId")
        .or_else(|| op_obj.get("newId"))
        .and_then(Value::as_str);

    let new_el = match etype.as_str() {
        "text" => {
            let id = mint_unique_element_id(raw, "added-text", requested_id)?;
            let b = parse_valid_bounds(el_spec.get("bounds"), [120.0, 220.0, 460.0, 120.0])?;
            let text = el_spec
                .get("text")
                .or_else(|| el_spec.get("content").and_then(|c| c.get("text")))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("New text block");
            let mut content = el_spec
                .get("content")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            content.entry("style").or_insert_with(|| json!("$body"));
            content
                .entry("align")
                .or_insert_with(|| json!(["left", "top"]));
            content.entry("wrap").or_insert_with(|| json!(true));
            content.entry("fit").or_insert_with(|| json!("shrink"));
            content.insert("text".into(), json!(text));
            if let Some(fs) = el_spec.get("fontSize").filter(|v| v.is_number()) {
                content.insert("fontSize".into(), fs.clone());
            }
            if let Some(col) = el_spec.get("color").and_then(Value::as_str) {
                content.insert("color".into(), json!(col));
            }
            json!({
                "elementId": id,
                "elementType": "text",
                "bounds": b,
                "content": Value::Object(content),
            })
        }
        "shape" => {
            let id = mint_unique_element_id(raw, "added-shape", requested_id)?;
            let b = parse_valid_bounds(el_spec.get("bounds"), [140.0, 240.0, 280.0, 140.0])?;
            let shape_name = el_spec
                .get("shapeName")
                .or_else(|| el_spec.get("shapeType"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("roundRect");
            let fill = match el_spec.get("fill") {
                Some(Value::String(c)) if !c.trim().is_empty() => {
                    json!({"type": "solid", "color": c.trim()})
                }
                Some(Value::Object(m)) => Value::Object(m.clone()),
                _ => json!({"type": "solid", "color": "$primary"}),
            };
            let mut obj = serde_json::Map::new();
            obj.insert("elementId".into(), json!(id));
            obj.insert("elementType".into(), json!("shape"));
            obj.insert("bounds".into(), b);
            obj.insert("shapeName".into(), json!(shape_name));
            obj.insert("fill".into(), fill);
            if let Some(border) = el_spec.get("border") {
                obj.insert("border".into(), border.clone());
            } else {
                obj.insert(
                    "border".into(),
                    json!({"style": "solid", "width": 1, "color": "$hairline"}),
                );
            }
            if let Some(op) = el_spec.get("opacity").and_then(Value::as_f64) {
                obj.insert("opacity".into(), json!(op.clamp(0.0, 1.0)));
            }
            if let Some(txt) = el_spec
                .get("text")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                obj.insert(
                    "content".into(),
                    json!({
                        "style": "$body",
                        "align": ["center", "middle"],
                        "color": "$bg",
                        "text": txt,
                    }),
                );
            }
            Value::Object(obj)
        }
        "table" => {
            let id = mint_unique_element_id(raw, "added-table", requested_id)?;
            let b = parse_valid_bounds(el_spec.get("bounds"), [96.0, 210.0, 620.0, 280.0])?;
            let raw_rows = el_spec
                .get("rows")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_else(|| {
                    vec![
                        json!(["Column A", "Column B", "Column C"]),
                        json!(["Item 1", "100", "+12%"]),
                        json!(["Item 2", "140", "+24%"]),
                    ]
                });
            let norm = normalize_table_rows(&raw_rows)?;
            let (cw, rh) = equal_table_dims(&norm);
            json!({
                "elementId": id,
                "elementType": "table",
                "bounds": b,
                "style": "default",
                "columnWidths": cw,
                "rowHeights": rh,
                "rows": norm,
            })
        }
        "chart" => {
            let id = mint_unique_element_id(raw, "added-chart", requested_id)?;
            let b = parse_valid_bounds(el_spec.get("bounds"), [96.0, 200.0, 640.0, 360.0])?;
            let chart_type = el_spec
                .get("chartType")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("column");
            let data = if let Some(d) = el_spec.get("data").filter(|v| v.is_object()) {
                d.clone()
            } else {
                json!({
                    "categories": el_spec.get("categories").cloned().unwrap_or_else(|| json!(["Q1", "Q2", "Q3", "Q4"])),
                    "series": el_spec.get("series").cloned().unwrap_or_else(|| json!([{"name": "Series 1", "values": [28, 42, 56, 74]}])),
                })
            };
            let mut obj = serde_json::Map::new();
            obj.insert("elementId".into(), json!(id));
            obj.insert("elementType".into(), json!("chart"));
            obj.insert("bounds".into(), b);
            obj.insert("chartType".into(), json!(chart_type));
            if let Some(t) = el_spec.get("title").and_then(Value::as_str) {
                obj.insert("title".into(), json!(t));
            }
            obj.insert("data".into(), data);
            obj.insert(
                "showLegend".into(),
                json!(el_spec
                    .get("showLegend")
                    .and_then(Value::as_bool)
                    .unwrap_or(true)),
            );
            obj.insert(
                "showValues".into(),
                json!(el_spec
                    .get("showValues")
                    .and_then(Value::as_bool)
                    .unwrap_or(true)),
            );
            Value::Object(obj)
        }
        "image" => {
            let id = mint_unique_element_id(raw, "added-image", requested_id)?;
            let b = parse_valid_bounds(el_spec.get("bounds"), [120.0, 190.0, 480.0, 320.0])?;
            let src = py_str_or_empty(el_spec.get("src")).trim().to_string();
            if src.is_empty() {
                return Err("add_element image requires a non-empty src".to_string());
            }
            if !remote_url_re().is_match(&src) {
                let local = resolve_media(deck_root, &Value::String(src.clone()))
                    .map_err(|e| format!("image src rejected: {}", e.message))?;
                if !Path::new(&local).is_file() {
                    return Err(format!("image media file missing: {src}"));
                }
            }
            json!({
                "elementId": id,
                "elementType": "image",
                "bounds": b,
                "src": src,
                "fit": el_spec.get("fit").and_then(Value::as_str).unwrap_or("cover"),
                "borderRadius": el_spec.get("borderRadius").and_then(Value::as_f64).unwrap_or(8.0),
            })
        }
        other => {
            return Err(format!(
                "unsupported elementType '{}' (expected text|shape|table|chart|image)",
                other
            ));
        }
    };

    let created_id = py_str_or_empty(new_el.get("elementId"));
    if !raw.get("elements").is_some_and(Value::is_array) {
        raw["elements"] = Value::Array(Vec::new());
    }
    if let Some(arr) = raw.get_mut("elements").and_then(Value::as_array_mut) {
        arr.push(new_el);
    }
    Ok(json!({
        "op": "add_element",
        "target": created_id,
        "page_target": created_id,
        "kind": etype,
        "before": "",
        "after": created_id,
    }))
}

fn normalize_table_rows(raw_rows: &[Value]) -> Result<Vec<Value>, String> {
    let mut norm = Vec::with_capacity(raw_rows.len());
    for row in raw_rows {
        let Some(cells) = row.as_array() else {
            return Err("each table row must be an array of cells".to_string());
        };
        let norm_cells: Vec<Value> = cells
            .iter()
            .map(|c| {
                if c.is_object() {
                    c.clone()
                } else {
                    json!({"text": py_str_or_empty(Some(c))})
                }
            })
            .collect();
        if !norm_cells.is_empty() {
            norm.push(Value::Array(norm_cells));
        }
    }
    if norm.is_empty() {
        return Err("table must have at least one non-empty row".to_string());
    }
    let max_cols = norm
        .iter()
        .filter_map(|r| r.as_array().map(Vec::len))
        .max()
        .unwrap_or(1)
        .max(1);
    for r in &mut norm {
        if let Some(arr) = r.as_array_mut() {
            while arr.len() < max_cols {
                arr.push(json!({"text": ""}));
            }
        }
    }
    Ok(norm)
}

fn equal_table_dims(rows: &[Value]) -> (Vec<f64>, Vec<f64>) {
    let cols = rows
        .iter()
        .filter_map(|r| r.as_array().map(Vec::len))
        .max()
        .unwrap_or(1)
        .max(1);
    let rcount = rows.len().max(1);
    (
        vec![py_round(1.0 / cols as f64, 4); cols],
        vec![py_round(1.0 / rcount as f64, 4); rcount],
    )
}

fn apply_set_chart(
    item: &mut Value,
    op_obj: &serde_json::Map<String, Value>,
) -> Result<Value, String> {
    if py_str_or_empty(item.get("elementType")) != "chart" {
        return Err("set_chart only edits chart elements".to_string());
    }
    let patch = op_obj
        .get("chart")
        .and_then(Value::as_object)
        .unwrap_or(op_obj);
    let mut touched = Vec::new();
    if let Some(ct) = patch
        .get("chartType")
        .or_else(|| patch.get("type"))
        .and_then(Value::as_str)
    {
        let clean = ct.trim().to_ascii_lowercase();
        if !matches!(
            clean.as_str(),
            "column" | "bar" | "line" | "pie" | "doughnut" | "area" | "radar"
        ) {
            return Err(format!("unsupported chartType '{clean}'"));
        }
        item["chartType"] = json!(clean);
        touched.push("chartType");
    }
    if let Some(title) = patch.get("title").and_then(Value::as_str) {
        item["title"] = json!(title);
        touched.push("title");
    }
    if let Some(sl) = patch.get("showLegend").and_then(Value::as_bool) {
        item["showLegend"] = json!(sl);
        touched.push("showLegend");
    }
    if let Some(sv) = patch.get("showValues").and_then(Value::as_bool) {
        item["showValues"] = json!(sv);
        touched.push("showValues");
    }
    let data_src = patch
        .get("data")
        .and_then(Value::as_object)
        .unwrap_or(patch);
    let has_cats = data_src.get("categories").is_some_and(Value::is_array);
    let has_series = data_src.get("series").is_some_and(Value::is_array);
    if has_cats || has_series {
        if !item.get("data").is_some_and(Value::is_object) {
            item["data"] = json!({});
        }
        if let Some(cats) = data_src.get("categories").and_then(Value::as_array) {
            let norm_cats: Vec<Value> = cats
                .iter()
                .map(|c| json!(py_str_or_empty(Some(c))))
                .collect();
            item["data"]["categories"] = Value::Array(norm_cats);
            touched.push("categories");
        }
        if let Some(series) = data_src.get("series").and_then(Value::as_array) {
            let mut norm_series = Vec::with_capacity(series.len());
            for (idx, s) in series.iter().enumerate() {
                let Some(so) = s.as_object() else {
                    return Err(format!("chart series[{idx}] must be an object"));
                };
                let name = so
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|v| !v.trim().is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("Series {}", idx + 1));
                let vals = so
                    .get("values")
                    .and_then(Value::as_array)
                    .ok_or_else(|| format!("chart series[{idx}] requires numeric values array"))?;
                let norm_vals: Vec<Value> = vals
                    .iter()
                    .map(|v| {
                        let num = v
                            .as_f64()
                            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
                            .unwrap_or(0.0);
                        json!(py_round(num, 4))
                    })
                    .collect();
                let mut out_s = serde_json::Map::new();
                out_s.insert("name".into(), json!(name));
                out_s.insert("values".into(), Value::Array(norm_vals));
                if let Some(c) = so.get("color").and_then(Value::as_str) {
                    out_s.insert("color".into(), json!(c));
                }
                norm_series.push(Value::Object(out_s));
            }
            if norm_series.is_empty() {
                return Err("chart series must be non-empty".to_string());
            }
            item["data"]["series"] = Value::Array(norm_series);
            touched.push("series");
        }
    }
    if touched.is_empty() {
        return Err(
            "set_chart requires chartType, title, categories, series, showLegend, or showValues"
                .to_string(),
        );
    }
    Ok(json!({
        "op": "set_chart",
        "target": item.get("elementId").cloned().unwrap_or(Value::Null),
        "kind": "chart",
        "before": "",
        "after": touched.join(","),
    }))
}

fn apply_set_table(
    item: &mut Value,
    op_obj: &serde_json::Map<String, Value>,
) -> Result<Value, String> {
    if py_str_or_empty(item.get("elementType")) != "table" {
        return Err("set_table only edits table elements".to_string());
    }
    let patch = op_obj
        .get("table")
        .and_then(Value::as_object)
        .unwrap_or(op_obj);
    if let Some(raw_rows) = patch.get("rows").and_then(Value::as_array) {
        let mut combined = Vec::new();
        if let Some(hdrs) = patch.get("headers").and_then(Value::as_array) {
            if !hdrs.is_empty() {
                combined.push(Value::Array(hdrs.clone()));
            }
        }
        combined.extend(raw_rows.iter().cloned());
        let norm = normalize_table_rows(&combined)?;
        let (cw, rh) = equal_table_dims(&norm);
        item["rows"] = Value::Array(norm);
        item["columnWidths"] = json!(cw);
        item["rowHeights"] = json!(rh);
        return Ok(json!({
            "op": "set_table",
            "target": item.get("elementId").cloned().unwrap_or(Value::Null),
            "kind": "table",
            "before": "",
            "after": format!("{}x{}", rh.len(), cw.len()),
        }));
    }
    if let (Some(r), Some(c)) = (
        patch.get("row").and_then(Value::as_u64).map(|v| v as usize),
        patch.get("col").and_then(Value::as_u64).map(|v| v as usize),
    ) {
        let txt = patch
            .get("text")
            .or_else(|| patch.get("value"))
            .and_then(Value::as_str)
            .ok_or_else(|| "set_table cell update requires text".to_string())?;
        let rows = item
            .get_mut("rows")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| "table element missing rows".to_string())?;
        let row = rows
            .get_mut(r)
            .and_then(Value::as_array_mut)
            .ok_or_else(|| format!("table row {r} out of bounds"))?;
        let cell = row
            .get_mut(c)
            .ok_or_else(|| format!("table col {c} out of bounds"))?;
        let before = if cell.is_object() {
            py_str_or_empty(cell.get("text"))
        } else {
            py_str_or_empty(Some(cell))
        };
        if let Some(co) = cell.as_object_mut() {
            co.insert("text".into(), json!(txt));
        } else {
            *cell = json!({"text": txt});
        }
        return Ok(json!({
            "op": "set_table",
            "target": item.get("elementId").cloned().unwrap_or(Value::Null),
            "kind": format!("table.cell[{r},{c}]"),
            "before": compact_change(&json!(before), 80),
            "after": compact_change(&json!(txt), 80),
        }));
    }
    Err("set_table requires 'rows' array or {row, col, text}".to_string())
}

fn apply_set_shape(
    item: &mut Value,
    op_obj: &serde_json::Map<String, Value>,
) -> Result<Value, String> {
    if py_str_or_empty(item.get("elementType")) != "shape" {
        return Err("set_shape only edits shape elements".to_string());
    }
    let patch = op_obj
        .get("shape")
        .and_then(Value::as_object)
        .unwrap_or(op_obj);
    let mut touched = Vec::new();
    if let Some(sn) = patch
        .get("shapeName")
        .or_else(|| patch.get("shapeType"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        item["shapeName"] = json!(sn.trim());
        touched.push("shapeName");
    }
    if let Some(fill) = patch.get("fill") {
        if let Some(c) = fill.as_str().filter(|s| !s.trim().is_empty()) {
            item["fill"] = json!({"type": "solid", "color": c.trim()});
            touched.push("fill");
        } else if fill.is_object() {
            item["fill"] = fill.clone();
            touched.push("fill");
        }
    }
    if let Some(border) = patch.get("border") {
        if let Some(c) = border.as_str() {
            if c.trim().is_empty() {
                if let Some(obj) = item.as_object_mut() {
                    obj.remove("border");
                }
            } else {
                let width = patch
                    .get("borderWidth")
                    .and_then(Value::as_f64)
                    .unwrap_or(1.5)
                    .clamp(0.5, 16.0);
                item["border"] = json!({"style": "solid", "width": width, "color": c.trim()});
            }
            touched.push("border");
        } else if border.is_object() {
            item["border"] = border.clone();
            touched.push("border");
        }
    }
    if let Some(op) = patch.get("opacity").and_then(Value::as_f64) {
        item["opacity"] = json!(op.clamp(0.0, 1.0));
        touched.push("opacity");
    }
    if let Some(txt) = patch.get("text").and_then(Value::as_str) {
        if txt.trim().is_empty() {
            if let Some(obj) = item.as_object_mut() {
                obj.remove("content");
            }
        } else {
            if !item.get("content").is_some_and(Value::is_object) {
                item["content"] = json!({"style": "$body", "align": ["center", "middle"]});
            }
            item["content"]["text"] = json!(txt);
        }
        touched.push("text");
    }
    if touched.is_empty() {
        return Err("set_shape requires shapeName, fill, border, opacity, or text".to_string());
    }
    Ok(json!({
        "op": "set_shape",
        "target": item.get("elementId").cloned().unwrap_or(Value::Null),
        "kind": "shape",
        "before": "",
        "after": touched.join(","),
    }))
}

fn apply_set_image(
    item: &mut Value,
    op_obj: &serde_json::Map<String, Value>,
    deck_root: &str,
) -> Result<Value, String> {
    if py_str_or_empty(item.get("elementType")) != "image" {
        return Err("set_image only edits image elements".to_string());
    }
    let patch = op_obj
        .get("image")
        .and_then(Value::as_object)
        .unwrap_or(op_obj);
    let mut touched = Vec::new();
    if let Some(src) = patch
        .get("src")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !remote_url_re().is_match(src) {
            let local = resolve_media(deck_root, &Value::String(src.to_owned()))
                .map_err(|e| format!("set_image src rejected: {}", e.message))?;
            if !Path::new(&local).is_file() {
                return Err(format!("set_image media file missing: {src}"));
            }
        }
        item["src"] = json!(src);
        touched.push("src");
    }
    if let Some(fit) = patch.get("fit").and_then(Value::as_str) {
        let clean = fit.trim().to_ascii_lowercase();
        if !matches!(clean.as_str(), "cover" | "contain" | "fill") {
            return Err(format!("unsupported image fit '{clean}'"));
        }
        item["fit"] = json!(clean);
        touched.push("fit");
    }
    if let Some(br) = patch.get("borderRadius").and_then(Value::as_f64) {
        item["borderRadius"] = json!(br.clamp(0.0, 200.0));
        touched.push("borderRadius");
    }
    if let Some(op) = patch.get("opacity").and_then(Value::as_f64) {
        item["opacity"] = json!(op.clamp(0.0, 1.0));
        touched.push("opacity");
    }
    if let Some(alt) = patch.get("alt").and_then(Value::as_str) {
        item["alt"] = json!(alt);
        touched.push("alt");
    }
    if touched.is_empty() {
        return Err("set_image requires src, fit, borderRadius, opacity, or alt".to_string());
    }
    Ok(json!({
        "op": "set_image",
        "target": item.get("elementId").cloned().unwrap_or(Value::Null),
        "kind": "image",
        "before": "",
        "after": touched.join(","),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_ops_mutate_idempotently_and_refuse_missing_targets_bad_props_and_path_escapes() {
        let dir = std::env::temp_dir().join(format!(
            "tofu-patch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("assets/new.png"), b"png").unwrap();
        let root = dir.to_string_lossy().to_string();

        let page = json!({
            "elements": [
                {
                    "elementId": "title",
                    "elementType": "text",
                    "bounds": [40, 40, 600, 80],
                    "content": {"text": "Old Title", "fontSize": 32}
                },
                {
                    "elementId": "hero",
                    "elementType": "image",
                    "bounds": [40, 140, 400, 300],
                    "src": "assets/old.png"
                }
            ],
            "components": [{
                "componentId": "kpi",
                "componentType": "metric",
                "bounds": [500, 140, 300, 160],
                "value": "80%",
                "label": "Old Label"
            }]
        });

        let ops = vec![
            json!({"op": "set_text", "target": "title", "text": "New Title"}),
            json!({"op": "set_text", "target": "kpi", "field": "label", "text": "New Label"}),
            json!({"op": "set_style", "target": "title", "props": {"bold": true, "fontSize": 36}}),
            json!({"op": "set_bounds", "target": "title", "bounds": [60, 50, 640, 90]}),
            json!({"op": "swap_image", "target": "hero", "src": "assets/new.png"}),
            json!({"op": "duplicate", "target": "title", "newId": "title-copy", "dx": 10, "dy": 20}),
            json!({"op": "delete", "target": "title-copy"}),
        ];
        let res = apply_ops(&root, &page, &ops);
        assert!(
            res["errors"].as_array().unwrap().is_empty(),
            "errors={}",
            res["errors"]
        );
        assert_eq!(res["changes"].as_array().unwrap().len(), 7);
        assert_eq!(res["raw"]["elements"][0]["content"]["text"], "New Title");
        assert_eq!(res["raw"]["elements"][0]["content"]["bold"], true);
        assert_eq!(
            res["raw"]["elements"][0]["bounds"],
            json!([60.0, 50.0, 640.0, 90.0])
        );
        assert_eq!(res["raw"]["elements"][1]["src"], "assets/new.png");
        assert_eq!(res["raw"]["components"][0]["label"], "New Label");
        assert_eq!(res["raw"]["elements"].as_array().unwrap().len(), 2);

        // Re-applying set_text + set_style + set_bounds is idempotent.
        let idempotent_ops = vec![
            json!({"op": "set_text", "target": "title", "text": "New Title"}),
            json!({"op": "set_style", "target": "title", "props": {"bold": true, "fontSize": 36}}),
            json!({"op": "set_bounds", "target": "title", "bounds": [60, 50, 640, 90]}),
        ];
        let res2 = apply_ops(&root, &res["raw"], &idempotent_ops);
        assert!(res2["errors"].as_array().unwrap().is_empty());
        assert_eq!(res2["raw"], res["raw"]);

        // Error refusals: unknown op, missing target, deleted target, unknown style key, image traversal.
        let bad = apply_ops(
            &root,
            &page,
            &[
                json!({"op": "teleport", "target": "title"}),
                json!({"op": "set_text", "target": "nonexistent", "text": "x"}),
                json!({"op": "set_text", "target": "hero", "text": "not text"}),
                json!({"op": "set_style", "target": "title", "props": {"evilProp": 1}}),
                json!({"op": "swap_image", "target": "hero", "src": "../escape.png"}),
                json!({"op": "delete", "target": "title"}),
                json!({"op": "set_text", "target": "title", "text": "after delete"}),
            ],
        );
        let errs = bad["errors"].as_array().unwrap();
        assert_eq!(errs.len(), 6, "errs={errs:?}");
        assert!(errs[0].as_str().unwrap().contains("unknown op 'teleport'"));
        assert!(errs[1]
            .as_str()
            .unwrap()
            .contains("no element or component with id 'nonexistent'"));
        assert!(errs[2]
            .as_str()
            .unwrap()
            .contains("only writes text elements"));
        assert!(errs[3].as_str().unwrap().contains("evilProp"));
        assert!(errs[4]
            .as_str()
            .unwrap()
            .contains("escapes the deck directory"));
        assert!(errs[5]
            .as_str()
            .unwrap()
            .contains("no element or component with id 'title'"));

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
