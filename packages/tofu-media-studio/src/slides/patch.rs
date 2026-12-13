use crate::common::{py_round, py_str, py_str_or_empty};
use regex::Regex;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::OnceLock;

use super::pptd::{py_repr, py_repr_str, resolve_media};

pub const PATCH_OPS: &[&str] = &[
    "delete",
    "duplicate",
    "set_bounds",
    "set_style",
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
                        match op_obj.get("props").and_then(Value::as_object) {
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
                                    if let Some(e) = err {
                                        Err(e)
                                    } else if !item.get("content").is_some_and(Value::is_object) {
                                        Err("text element has no content object".to_string())
                                    } else {
                                        let mut before_map = serde_json::Map::new();
                                        if let Some(c) =
                                            item.get_mut("content").and_then(Value::as_object_mut)
                                        {
                                            for (k, v) in props {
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
                                            "after": compact_change(&Value::Object(props.clone()), 120),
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
            _ => unreachable!(),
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
