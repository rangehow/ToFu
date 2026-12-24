//! Sidecar I/O, durable undo/redo history, live element/page editing,
//! deck restyling, rich browser manifest projection, and visual contact-sheet
//! rendering for editable PPTX decks.

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::layouts::compile_semantic_page;
use super::primitives::{
    ensure_unique_element_ids, extract_page_title, inline_local_page_images, renumber_deck_pages,
};
use super::{pptx_path_for_deck, sidecar_path_for_pptx};
use crate::common::{compact_ws, py_str_or_empty, RpcError, RpcResult};
use crate::motion::cinema::image_ops::{compose_grid, draw_label, save_rgb_f32, RgbF32};
use crate::slides::author::raise_to_legibility_floor_data;
use crate::slides::components::expand_page_components;
use crate::slides::export_pptx::write_pptx_package;
use crate::slides::import_pptx::{pptx_geometry, pptx_template_metadata};
use crate::slides::ooxml::atomic_write_bytes;
use crate::slides::patch::apply_ops;
use crate::slides::pptx_qa::inspect_pptx_package;
use crate::slides::render_html::render_page_html;
use crate::slides::theme_ops::{
    apply_manifest_theme_mutation, find_theme_preset, list_theme_presets, preset_to_theme_tokens,
    validate_font_roles, validate_palette_colors,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
struct HistoryEntry {
    version: u64,
    label: String,
    timestamp_ms: u64,
    file: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct HistoryIndex {
    cursor: usize,
    next_version: u64,
    entries: Vec<HistoryEntry>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn history_dir_for_sidecar(sidecar_path: &Path) -> PathBuf {
    let s = sidecar_path.to_string_lossy();
    if let Some(stem) = s.strip_suffix(".pptd.json") {
        PathBuf::from(format!("{stem}.pptd.history"))
    } else {
        sidecar_path.with_extension("pptd.history")
    }
}

fn load_history_index(sidecar_path: &Path) -> HistoryIndex {
    let idx_path = history_dir_for_sidecar(sidecar_path).join("index.json");
    std::fs::read_to_string(&idx_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<HistoryIndex>(&raw).ok())
        .unwrap_or_default()
}

fn save_history_index(sidecar_path: &Path, index: &HistoryIndex) -> RpcResult<()> {
    let dir = history_dir_for_sidecar(sidecar_path);
    std::fs::create_dir_all(&dir).map_err(|e| RpcError::runtime_error(e.to_string()))?;
    let bytes =
        serde_json::to_vec_pretty(index).map_err(|e| RpcError::runtime_error(e.to_string()))?;
    atomic_write_bytes(&dir.join("index.json"), &bytes).map_err(RpcError::runtime_error)
}

pub(super) fn seed_initial_history_if_missing(sidecar_path: &Path, deck: &Value) -> RpcResult<()> {
    let mut index = load_history_index(sidecar_path);
    if !index.entries.is_empty() {
        return Ok(());
    }
    let dir = history_dir_for_sidecar(sidecar_path);
    std::fs::create_dir_all(&dir).map_err(|e| RpcError::runtime_error(e.to_string()))?;
    let file = "v1.json".to_owned();
    let bytes =
        serde_json::to_vec_pretty(deck).map_err(|e| RpcError::runtime_error(e.to_string()))?;
    atomic_write_bytes(&dir.join(&file), &bytes).map_err(RpcError::runtime_error)?;
    index.cursor = 0;
    index.next_version = 2;
    index.entries.push(HistoryEntry {
        version: 1,
        label: "initial".to_owned(),
        timestamp_ms: now_ms(),
        file,
    });
    save_history_index(sidecar_path, &index)
}

fn record_history_transition(
    sidecar_path: &Path,
    before_deck: &Value,
    after_deck: &Value,
    label: &str,
) -> RpcResult<Value> {
    seed_initial_history_if_missing(sidecar_path, before_deck)?;
    let mut index = load_history_index(sidecar_path);
    let dir = history_dir_for_sidecar(sidecar_path);
    std::fs::create_dir_all(&dir).map_err(|e| RpcError::runtime_error(e.to_string()))?;

    // Drop redo tail when branching from an earlier cursor position.
    if index.cursor + 1 < index.entries.len() {
        index.entries.truncate(index.cursor + 1);
    }
    let ver = index.next_version.max(index.entries.len() as u64 + 1);
    index.next_version = ver + 1;
    let file = format!("v{ver}.json");
    let bytes = serde_json::to_vec_pretty(after_deck)
        .map_err(|e| RpcError::runtime_error(e.to_string()))?;
    atomic_write_bytes(&dir.join(&file), &bytes).map_err(RpcError::runtime_error)?;
    index.entries.push(HistoryEntry {
        version: ver,
        label: compact_ws(label, 80),
        timestamp_ms: now_ms(),
        file,
    });
    index.cursor = index.entries.len() - 1;
    save_history_index(sidecar_path, &index)?;
    Ok(history_summary_json(&index))
}

fn history_summary_json(index: &HistoryIndex) -> Value {
    if index.entries.is_empty() {
        return json!({
            "version": 1,
            "cursor": 0,
            "total": 1,
            "can_undo": false,
            "can_redo": false,
            "versions": [],
        });
    }
    let cur = index.cursor.min(index.entries.len() - 1);
    let current_ver = index.entries[cur].version;
    let versions: Vec<Value> = index
        .entries
        .iter()
        .rev()
        .take(24)
        .map(|e| {
            json!({
                "version": e.version,
                "label": e.label,
                "timestamp_ms": e.timestamp_ms,
                "current": e.version == current_ver,
            })
        })
        .collect();
    json!({
        "version": current_ver,
        "cursor": cur,
        "total": index.entries.len(),
        "can_undo": cur > 0,
        "can_redo": cur + 1 < index.entries.len(),
        "versions": versions,
    })
}

pub fn load_sidecar_deck(path: &Path) -> RpcResult<(PathBuf, PathBuf, Value)> {
    let sidecar = sidecar_path_for_pptx(path);
    let pptx = pptx_path_for_deck(path);
    let raw = std::fs::read_to_string(&sidecar).map_err(|e| {
        RpcError::runtime_error(format!(
            "editable deck source not found at '{}': {e}",
            sidecar.display()
        ))
    })?;
    let parsed: Value = serde_json::from_str(&raw)
        .map_err(|e| RpcError::value_error(format!("invalid .pptd.json sidecar: {e}")))?;
    let deck = parsed
        .get("deck")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or(parsed);
    Ok((pptx, sidecar, deck))
}

// Fractional point sizes are valid in PPTD and OOXML. Only the browser viewport
// needs integer dimensions; enclose the entire page without padding to 16:9.
fn deck_viewport(deck: &Value) -> (i64, i64) {
    use crate::slides::pptd::{DEFAULT_HEIGHT, DEFAULT_WIDTH};
    let edge = |key: &str, fallback| {
        deck.get(key)
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
            .map_or(fallback, |v| v.ceil() as i64)
    };
    (edge("width", DEFAULT_WIDTH), edge("height", DEFAULT_HEIGHT))
}

fn media_root(deck: &Value, path: &Path) -> String {
    deck.get("root")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            path.parent()
                .filter(|dir| !dir.as_os_str().is_empty())
                .unwrap_or(Path::new("."))
                .to_string_lossy()
                .into_owned()
        })
}

pub(super) fn reexport_sidecar_deck(
    pptx_path: &Path,
    sidecar_path: &Path,
    deck: &Value,
) -> RpcResult<(Value, Value)> {
    let existing_assets = std::fs::read_to_string(sidecar_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|doc| doc.get("resolved_assets").cloned())
        .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()));

    let mut export_payload = json!({
        "out_path": pptx_path.to_string_lossy(),
        "deck": deck,
        "transition": deck.get("transition").and_then(Value::as_str).unwrap_or("fade"),
    });
    // Resolve local pictures relative to this copy, without persisting a machine path.
    export_payload["deck"]["root"] = json!(media_root(deck, sidecar_path));
    if let Some(ref assets) = existing_assets {
        export_payload["resolved_assets"] = assets.clone();
    }
    let export_res = write_pptx_package(&export_payload)?;
    let expected = deck.get("pages").and_then(Value::as_array).map(Vec::len);
    let qa = inspect_pptx_package(&pptx_path.to_string_lossy(), expected);
    let mut sidecar_doc = json!({
        "contract_version": "tofu.pptd/v1",
        "pptx_path": pptx_path.to_string_lossy(),
        "deck": deck,
        "pptx_qa": qa,
    });
    if let Some(assets) = existing_assets {
        sidecar_doc["resolved_assets"] = assets;
    }
    let bytes = serde_json::to_vec_pretty(&sidecar_doc)
        .map_err(|e| RpcError::runtime_error(e.to_string()))?;
    atomic_write_bytes(sidecar_path, &bytes).map_err(RpcError::runtime_error)?;
    Ok((export_res, qa))
}

/// Undo, redo, or restore a specific snapshot version from `<stem>.pptd.history/`.
pub fn navigate_deck_history(
    path: &Path,
    action: Option<&str>,
    restore_version: Option<u64>,
) -> RpcResult<Value> {
    let (pptx_path, sidecar_path, _current) = load_sidecar_deck(path)?;
    let mut index = load_history_index(&sidecar_path);
    if index.entries.is_empty() {
        return Ok(json!({
            "ok": false,
            "errors": ["no revision history recorded yet"],
            "history": history_summary_json(&index),
        }));
    }
    let target_cursor = if let Some(ver) = restore_version {
        let Some(pos) = index.entries.iter().position(|e| e.version == ver) else {
            return Ok(json!({
                "ok": false,
                "errors": [format!("version v{ver} not found in deck history")],
                "history": history_summary_json(&index),
            }));
        };
        pos
    } else {
        match action.map(str::trim).unwrap_or("") {
            "undo" => {
                if index.cursor == 0 {
                    return Ok(json!({
                        "ok": false,
                        "errors": ["already at earliest revision (nothing to undo)"],
                        "history": history_summary_json(&index),
                    }));
                }
                index.cursor - 1
            }
            "redo" => {
                if index.cursor + 1 >= index.entries.len() {
                    return Ok(json!({
                        "ok": false,
                        "errors": ["already at latest revision (nothing to redo)"],
                        "history": history_summary_json(&index),
                    }));
                }
                index.cursor + 1
            }
            other => {
                return Err(RpcError::value_error(format!(
                    "unsupported history_action '{other}' (expected undo|redo)"
                )));
            }
        }
    };

    let entry = index.entries[target_cursor].clone();
    let snap_path = history_dir_for_sidecar(&sidecar_path).join(&entry.file);
    let raw = std::fs::read_to_string(&snap_path).map_err(|e| {
        RpcError::runtime_error(format!(
            "failed reading history snapshot {}: {e}",
            entry.file
        ))
    })?;
    let restored_deck: Value = serde_json::from_str(&raw)
        .map_err(|e| RpcError::value_error(format!("corrupt history snapshot: {e}")))?;

    let (export_res, qa) = reexport_sidecar_deck(&pptx_path, &sidecar_path, &restored_deck)?;
    index.cursor = target_cursor;
    save_history_index(&sidecar_path, &index)?;
    let slide_count = restored_deck
        .get("pages")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);

    Ok(json!({
        "ok": qa.get("ok").and_then(Value::as_bool).unwrap_or(true),
        "action": action.unwrap_or("restore"),
        "restored_version": entry.version,
        "out_path": pptx_path.to_string_lossy(),
        "pptx_path": pptx_path.to_string_lossy(),
        "source_path": sidecar_path.to_string_lossy(),
        "slide_count": slide_count,
        "history": history_summary_json(&index),
        "pptx_qa": qa,
        "bytes": export_res.get("bytes").cloned().unwrap_or(Value::Null),
    }))
}

fn is_page_level_op(name: &str) -> bool {
    matches!(
        name,
        "add_page"
            | "duplicate_page"
            | "delete_page"
            | "move_page"
            | "reorder_pages"
            | "set_page_background"
    )
}

fn apply_page_level_ops(
    deck: &mut Value,
    ops: &[Value],
) -> Result<(Vec<Value>, Option<usize>), String> {
    let (w_i64, h_i64) = deck_viewport(deck);
    let w = w_i64 as f64;
    let h = h_i64 as f64;
    let theme = deck.get("theme").cloned().unwrap_or_else(|| json!({}));

    let mut changes = Vec::new();
    let mut focus_page: Option<usize> = None;

    for (idx, op) in ops.iter().enumerate() {
        let Some(obj) = op.as_object() else {
            return Err(format!("page op {} must be an object", idx + 1));
        };
        let name = py_str_or_empty(obj.get("op"));
        let pages = deck
            .get_mut("pages")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| "deck missing pages array".to_string())?;
        let total = pages.len();

        match name.as_str() {
            "add_page" => {
                let after = obj
                    .get("after_page")
                    .or_else(|| obj.get("page"))
                    .and_then(Value::as_u64)
                    .map(|n| (n as usize).min(total))
                    .unwrap_or(total);
                let mut page_spec = Map::new();
                page_spec.insert(
                    "layout".into(),
                    json!(obj
                        .get("layout")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or("content")),
                );
                page_spec.insert(
                    "title".into(),
                    json!(obj
                        .get("title")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or("New Slide")),
                );
                if let Some(sub) = obj.get("subtitle").and_then(Value::as_str) {
                    page_spec.insert("subtitle".into(), json!(sub));
                }
                if let Some(b) = obj.get("bullets") {
                    page_spec.insert("bullets".into(), b.clone());
                } else {
                    page_spec.insert("bullets".into(), json!(["Key point 1", "Key point 2"]));
                }
                if let Some(notes) = obj.get("notes").and_then(Value::as_str) {
                    page_spec.insert("notes".into(), json!(notes));
                }
                let mut compiled = compile_semantic_page(&page_spec, after, total + 1, w, h, true);
                let mut expanded = expand_page_components(&compiled)
                    .map_err(|e| format!("add_page component expansion failed: {e}"))?;
                ensure_unique_element_ids(&mut expanded, after + 1);
                if let Some(po) = compiled.as_object_mut() {
                    po.insert("elements".into(), Value::Array(expanded));
                    po.remove("components");
                    let derived = extract_page_title(&Value::Object(po.clone()), after);
                    po.insert("title".into(), json!(derived));
                }
                let raised = raise_to_legibility_floor_data(w_i64, &theme, &compiled);
                let final_page = raised.get("data").cloned().unwrap_or(compiled);
                pages.insert(after, final_page);
                focus_page = Some(after + 1);
                changes.push(json!({
                    "op": "add_page",
                    "page": after + 1,
                    "after": format!("page-{}", after + 1),
                }));
            }
            "duplicate_page" => {
                let p = obj
                    .get("page")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .unwrap_or(1);
                if p == 0 || p > total {
                    return Err(format!("duplicate_page: page {p} out of range 1..={total}"));
                }
                let mut cloned = pages[p - 1].clone();
                if let Some(els) = cloned.get_mut("elements").and_then(Value::as_array_mut) {
                    for el in els.iter_mut() {
                        if let Some(eid) = el
                            .get("elementId")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                        {
                            if eid != "chrome-bar"
                                && eid != "chrome-divider"
                                && eid != "slide-pagenum"
                            {
                                el["elementId"] = json!(format!("{eid}-dup"));
                            }
                        }
                    }
                    ensure_unique_element_ids(els, p + 1);
                }
                pages.insert(p, cloned);
                focus_page = Some(p + 1);
                changes.push(json!({
                    "op": "duplicate_page",
                    "from_page": p,
                    "page": p + 1,
                }));
            }
            "delete_page" => {
                if total <= 1 {
                    return Err("cannot delete the last remaining slide".to_string());
                }
                let p = obj
                    .get("page")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .unwrap_or(1);
                if p == 0 || p > total {
                    return Err(format!("delete_page: page {p} out of range 1..={total}"));
                }
                pages.remove(p - 1);
                focus_page = Some(p.min(pages.len()));
                changes.push(json!({
                    "op": "delete_page",
                    "page": p,
                }));
            }
            "move_page" => {
                let from = obj
                    .get("from_page")
                    .or_else(|| obj.get("page"))
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .unwrap_or(0);
                let to = obj
                    .get("to_page")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .unwrap_or(0);
                if from == 0 || from > total || to == 0 || to > total {
                    return Err(format!(
                        "move_page: from_page={from}, to_page={to} out of range 1..={total}"
                    ));
                }
                if from != to {
                    let moved = pages.remove(from - 1);
                    pages.insert(to - 1, moved);
                }
                focus_page = Some(to);
                changes.push(json!({
                    "op": "move_page",
                    "from_page": from,
                    "to_page": to,
                }));
            }
            "reorder_pages" => {
                let Some(order_arr) = obj.get("order").and_then(Value::as_array) else {
                    return Err(
                        "reorder_pages requires an 'order' array of 1-based page numbers"
                            .to_string(),
                    );
                };
                if order_arr.len() != total {
                    return Err(format!(
                        "reorder_pages length {} must match slide_count {total}",
                        order_arr.len()
                    ));
                }
                let mut seen = HashSet::new();
                let mut indices = Vec::with_capacity(total);
                for v in order_arr {
                    let p = v.as_u64().map(|n| n as usize).unwrap_or(0);
                    if p == 0 || p > total || !seen.insert(p) {
                        return Err(format!(
                            "reorder_pages must be a valid permutation of 1..={total}"
                        ));
                    }
                    indices.push(p - 1);
                }
                let old = pages.clone();
                pages.clear();
                for i in indices {
                    pages.push(old[i].clone());
                }
                changes.push(json!({
                    "op": "reorder_pages",
                    "order": order_arr,
                }));
            }
            "set_page_background" => {
                let p = obj
                    .get("page")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .unwrap_or(1);
                if p == 0 || p > total {
                    return Err(format!(
                        "set_page_background: page {p} out of range 1..={total}"
                    ));
                }
                let color = obj
                    .get("color")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "set_page_background requires non-empty color".to_string())?;
                pages[p - 1]["background"] = json!({"type": "solid", "color": color});
                focus_page = Some(p);
                changes.push(json!({
                    "op": "set_page_background",
                    "page": p,
                    "after": color,
                }));
            }
            other => {
                return Err(format!("unsupported page op '{other}'"));
            }
        }
    }

    renumber_deck_pages(deck);
    Ok((changes, focus_page))
}

/// Deterministically patch one slide in `<deck>.pptd.json`, re-export `.pptx`, record
/// durable undo history, and run `pptx_qa`.
pub fn patch_deck_on_disk(
    path: &Path,
    page_num: usize,
    ops: &[Value],
    notes_override: Option<&str>,
) -> RpcResult<Value> {
    let (pptx_path, sidecar_path, before_deck) = load_sidecar_deck(path)?;
    let mut deck = before_deck.clone();
    let deck_root = media_root(&deck, &sidecar_path);
    let total = deck
        .get("pages")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    if page_num == 0 || page_num > total {
        return Err(RpcError::value_error(format!(
            "page {page_num} out of range (1..={total})"
        )));
    }
    let page_idx = page_num - 1;
    let current_page = deck["pages"][page_idx].clone();

    let mut all_changes: Vec<Value> = Vec::new();
    let mut updated_page = current_page;

    if !ops.is_empty() {
        let patch_res = apply_ops(&deck_root, &updated_page, ops);
        let patch_errs = patch_res
            .get("errors")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if !patch_errs.is_empty() {
            return Ok(json!({
                "ok": false,
                "page": page_num,
                "errors": patch_errs,
                "changes": [],
            }));
        }
        updated_page = patch_res
            .get("raw")
            .or_else(|| patch_res.get("data"))
            .cloned()
            .unwrap_or(updated_page);
        if let Some(arr) = patch_res.get("changes").and_then(Value::as_array) {
            all_changes.extend(arr.iter().cloned());
        }
    }

    if let Some(notes) = notes_override {
        let before = py_str_or_empty(updated_page.get("notes"));
        if let Some(obj) = updated_page.as_object_mut() {
            obj.insert("notes".into(), json!(notes));
        }
        all_changes.push(json!({
            "op": "set_notes",
            "target": format!("page-{page_num}"),
            "before": compact_ws(&before, 120),
            "after": compact_ws(notes, 120),
        }));
    }

    if all_changes.is_empty() {
        return Ok(json!({
            "ok": false,
            "page": page_num,
            "errors": ["no patch operations or notes provided"],
            "changes": [],
        }));
    }

    let derived_title = extract_page_title(&updated_page, page_idx);
    if let Some(obj) = updated_page.as_object_mut() {
        obj.insert("title".into(), json!(derived_title));
    }
    deck["pages"][page_idx] = updated_page;

    let (export_res, qa) = reexport_sidecar_deck(&pptx_path, &sidecar_path, &deck)?;
    let history = record_history_transition(
        &sidecar_path,
        &before_deck,
        &deck,
        &format!("patch page {page_num}"),
    )?;

    Ok(json!({
        "ok": qa.get("ok").and_then(Value::as_bool).unwrap_or(true),
        "out_path": pptx_path.to_string_lossy(),
        "pptx_path": pptx_path.to_string_lossy(),
        "source_path": sidecar_path.to_string_lossy(),
        "page": page_num,
        "slide_count": total,
        "changes": all_changes,
        "history": history,
        "pptx_qa": qa,
        "bytes": export_res.get("bytes").cloned().unwrap_or(Value::Null),
    }))
}

/// Swap deck-level theme preset, palette colors, or font roles with zero LLM calls,
/// re-exporting `.pptx` atomically, recording undo history, and re-running `pptx_qa`.
pub fn restyle_deck_on_disk(
    path: &Path,
    preset: Option<&str>,
    colors: Option<&Map<String, Value>>,
    fonts: Option<&Map<String, Value>>,
) -> RpcResult<Value> {
    let (pptx_path, sidecar_path, before_deck) = load_sidecar_deck(path)?;
    let mut errors = Vec::new();
    let mut changes = Vec::new();

    let theme_tokens = if let Some(p_name) = preset.map(str::trim).filter(|s| !s.is_empty()) {
        match find_theme_preset(p_name) {
            Some(found) => {
                changes.push(json!({"op": "set_theme_preset", "after": found.id}));
                Some(preset_to_theme_tokens(found))
            }
            None => {
                return Ok(json!({
                    "ok": false,
                    "errors": [format!("unknown theme preset '{p_name}'")],
                    "available_themes": list_theme_presets().iter().filter_map(|t| t["id"].as_str().map(str::to_owned)).collect::<Vec<_>>(),
                }));
            }
        }
    } else {
        None
    };

    if let Some(cmap) = colors {
        if !cmap.is_empty() {
            errors.extend(validate_palette_colors(
                Some(&Value::Object(cmap.clone())),
                true,
            ));
            changes.push(json!({"op": "set_colors", "after": cmap}));
        }
    }
    if let Some(fmap) = fonts {
        if !fmap.is_empty() {
            errors.extend(validate_font_roles(
                Some(&Value::Object(fmap.clone())),
                true,
            ));
            changes.push(json!({"op": "set_fonts", "after": fmap}));
        }
    }
    if !errors.is_empty() {
        return Ok(json!({
            "ok": false,
            "errors": errors,
            "available_themes": list_theme_presets().iter().filter_map(|t| t["id"].as_str().map(str::to_owned)).collect::<Vec<_>>(),
        }));
    }
    if changes.is_empty() {
        return Ok(json!({
            "ok": false,
            "errors": ["provide theme_preset, colors, or fonts to restyle"],
            "available_themes": list_theme_presets().iter().filter_map(|t| t["id"].as_str().map(str::to_owned)).collect::<Vec<_>>(),
        }));
    }

    let mut mutated =
        apply_manifest_theme_mutation(&before_deck, theme_tokens.as_ref(), colors, fonts);
    if let Some(p_name) = preset.and_then(find_theme_preset).map(|p| p.id) {
        if let Some(obj) = mutated.as_object_mut() {
            obj.insert("theme_preset".into(), json!(p_name));
        }
    }
    if let Some(bg_hex) = mutated["theme"]["colors"]["bg"].as_str().map(str::to_owned) {
        if let Some(first_row) = mutated
            .get_mut("theme")
            .and_then(|t| t.get_mut("tableStyles"))
            .and_then(|ts| ts.get_mut("default"))
            .and_then(|d| d.get_mut("firstRowStyle"))
            .and_then(Value::as_object_mut)
        {
            first_row.insert("color".into(), json!(bg_hex));
        }
    }

    let (export_res, qa) = reexport_sidecar_deck(&pptx_path, &sidecar_path, &mutated)?;
    let history = record_history_transition(
        &sidecar_path,
        &before_deck,
        &mutated,
        &format!("restyle {}", preset.unwrap_or("custom")),
    )?;
    let slide_count = mutated
        .get("pages")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    Ok(json!({
        "ok": qa.get("ok").and_then(Value::as_bool).unwrap_or(true),
        "out_path": pptx_path.to_string_lossy(),
        "pptx_path": pptx_path.to_string_lossy(),
        "source_path": sidecar_path.to_string_lossy(),
        "slide_count": slide_count,
        "theme_preset": mutated.get("theme_preset").cloned().unwrap_or(Value::Null),
        "theme_colors": mutated["theme"]["colors"].clone(),
        "changes": changes,
        "history": history,
        "pptx_qa": qa,
        "bytes": export_res.get("bytes").cloned().unwrap_or(Value::Null),
    }))
}

/// JSON-payload wrapper supporting element ops, page-level ops (`add_page`, `duplicate_page`,
/// `delete_page`, `move_page`, `reorder_pages`, `set_page_background`), notes updates, and
/// undo/redo/version restore (`history_action`, `restore_version`).
pub fn patch_deck_from_payload(payload: &Value) -> RpcResult<Value> {
    let raw_path = payload
        .get("path")
        .or_else(|| payload.get("pptx_path"))
        .or_else(|| payload.get("source_path"))
        .or_else(|| payload.get("out_path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::value_error("patch_slides requires 'path'"))?;
    let target = Path::new(raw_path);

    if payload
        .get("history_action")
        .and_then(Value::as_str)
        .is_some()
        || payload
            .get("restore_version")
            .and_then(Value::as_u64)
            .is_some()
    {
        return navigate_deck_history(
            target,
            payload.get("history_action").and_then(Value::as_str),
            payload.get("restore_version").and_then(Value::as_u64),
        );
    }

    let default_page = payload
        .get("page")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .filter(|&n| n >= 1)
        .unwrap_or(1);

    let mut page_level_ops: Vec<Value> = Vec::new();
    let mut element_ops: Vec<Value> = Vec::new();
    let mut notes_override = payload
        .get("notes")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut effective_page = default_page;

    if let Some(arr) = payload.get("page_ops").and_then(Value::as_array) {
        page_level_ops.extend(arr.iter().cloned());
    }
    if let Some(ops) = payload.get("ops").and_then(Value::as_array) {
        for op in ops {
            let op_name = op.get("op").and_then(Value::as_str).unwrap_or("");
            if is_page_level_op(op_name) {
                page_level_ops.push(op.clone());
                continue;
            }
            if let Some(p) = op
                .get("page")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .filter(|&n| n >= 1)
            {
                effective_page = p;
            }
            if op_name == "set_notes" {
                if let Some(n) = op
                    .get("notes")
                    .or_else(|| op.get("text"))
                    .and_then(Value::as_str)
                {
                    notes_override = Some(n.to_owned());
                }
            } else {
                element_ops.push(op.clone());
            }
        }
    }

    if !page_level_ops.is_empty() && element_ops.is_empty() && notes_override.is_none() {
        let (pptx_path, sidecar_path, before_deck) = load_sidecar_deck(target)?;
        let mut deck = before_deck.clone();
        let (changes, focus_page) =
            apply_page_level_ops(&mut deck, &page_level_ops).map_err(RpcError::value_error)?;
        let (export_res, qa) = reexport_sidecar_deck(&pptx_path, &sidecar_path, &deck)?;
        let label = page_level_ops
            .first()
            .and_then(|o| o.get("op"))
            .and_then(Value::as_str)
            .unwrap_or("page_ops");
        let history = record_history_transition(&sidecar_path, &before_deck, &deck, label)?;
        let slide_count = deck
            .get("pages")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        return Ok(json!({
            "ok": qa.get("ok").and_then(Value::as_bool).unwrap_or(true),
            "out_path": pptx_path.to_string_lossy(),
            "pptx_path": pptx_path.to_string_lossy(),
            "source_path": sidecar_path.to_string_lossy(),
            "page": focus_page.unwrap_or(1),
            "slide_count": slide_count,
            "changes": changes,
            "history": history,
            "pptx_qa": qa,
            "bytes": export_res.get("bytes").cloned().unwrap_or(Value::Null),
        }));
    }

    if !page_level_ops.is_empty() {
        let (pptx_path, sidecar_path, before_deck) = load_sidecar_deck(target)?;
        let mut deck = before_deck.clone();
        let (_, focus) =
            apply_page_level_ops(&mut deck, &page_level_ops).map_err(RpcError::value_error)?;
        reexport_sidecar_deck(&pptx_path, &sidecar_path, &deck)?;
        if let Some(fp) = focus {
            effective_page = fp;
        }
    }

    patch_deck_on_disk(
        target,
        effective_page,
        &element_ops,
        notes_override.as_deref(),
    )
}

/// JSON-payload wrapper for [`restyle_deck_on_disk`].
pub fn restyle_deck_from_payload(payload: &Value) -> RpcResult<Value> {
    let raw_path = payload
        .get("path")
        .or_else(|| payload.get("pptx_path"))
        .or_else(|| payload.get("source_path"))
        .or_else(|| payload.get("out_path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::value_error("restyle_slides requires 'path'"))?;
    let preset = payload
        .get("theme_preset")
        .or_else(|| payload.get("preset"))
        .and_then(Value::as_str)
        .or_else(|| payload.get("theme").and_then(Value::as_str));
    let colors = payload
        .get("colors")
        .or_else(|| payload.get("theme").and_then(|t| t.get("colors")))
        .and_then(Value::as_object);
    let fonts = payload
        .get("fonts")
        .or_else(|| payload.get("theme").and_then(|t| t.get("fonts")))
        .and_then(Value::as_object);
    restyle_deck_on_disk(Path::new(raw_path), preset, colors, fonts)
}

fn project_element_manifest(el: &Value) -> Option<Value> {
    let eid = el.get("elementId").and_then(Value::as_str)?;
    let etype = el.get("elementType").and_then(Value::as_str)?;
    let content = el.get("content");

    let align_h = content
        .and_then(|c| c.get("align"))
        .and_then(|a| {
            a.as_str().or_else(|| {
                a.as_array()
                    .and_then(|arr| arr.first())
                    .and_then(Value::as_str)
            })
        })
        .unwrap_or("left");

    let mut out = json!({
        "elementId": eid,
        "elementType": etype,
        "bounds": el.get("bounds").cloned().unwrap_or(Value::Null),
        "text": content.and_then(|c| c.get("text")).and_then(Value::as_str),
        "style": content.map(|c| json!({
            "style": c.get("style").cloned().unwrap_or(Value::Null),
            "fontSize": c.get("fontSize").cloned().unwrap_or(Value::Null),
            "color": c.get("color").cloned().unwrap_or(Value::Null),
            "bold": c.get("bold").cloned().unwrap_or(Value::Null),
            "italic": c.get("italic").cloned().unwrap_or(Value::Null),
            "lineHeight": c.get("lineHeight").cloned().unwrap_or(Value::Null),
            "align": align_h,
            "alignPair": c.get("align").cloned().unwrap_or(Value::Null),
        })),
    });

    match etype {
        "chart" => {
            let data = el.get("data");
            out["chart"] = json!({
                "chartType": el.get("chartType").and_then(Value::as_str).unwrap_or("column"),
                "title": el.get("title").and_then(Value::as_str).unwrap_or(""),
                "categories": data.and_then(|d| d.get("categories")).cloned().unwrap_or_else(|| json!([])),
                "series": data.and_then(|d| d.get("series")).cloned().unwrap_or_else(|| json!([])),
                "showLegend": el.get("showLegend").and_then(Value::as_bool).unwrap_or(true),
                "showValues": el.get("showValues").and_then(Value::as_bool).unwrap_or(true),
            });
        }
        "table" => {
            let rows: Vec<Vec<String>> = el
                .get("rows")
                .and_then(Value::as_array)
                .map(|rs| {
                    rs.iter()
                        .map(|r| {
                            r.as_array()
                                .map(|cells| {
                                    cells
                                        .iter()
                                        .map(|c| {
                                            if c.is_object() {
                                                py_str_or_empty(c.get("text"))
                                            } else {
                                                py_str_or_empty(Some(c))
                                            }
                                        })
                                        .collect()
                                })
                                .unwrap_or_default()
                        })
                        .collect()
                })
                .unwrap_or_default();
            out["table"] = json!({
                "rows": rows,
            });
        }
        "shape" => {
            let fill_color = el
                .get("fill")
                .and_then(|f| {
                    f.as_str()
                        .or_else(|| f.get("color").and_then(Value::as_str))
                })
                .unwrap_or("");
            let border_color = el
                .get("border")
                .and_then(|b| {
                    b.as_str()
                        .or_else(|| b.get("color").and_then(Value::as_str))
                })
                .unwrap_or("");
            let border_width = el
                .get("border")
                .and_then(|b| b.get("width"))
                .and_then(Value::as_f64)
                .unwrap_or(1.0);
            out["shape"] = json!({
                "shapeName": el.get("shapeName").and_then(Value::as_str).unwrap_or("roundRect"),
                "fill": fill_color,
                "border": border_color,
                "borderWidth": border_width,
                "opacity": el.get("opacity").and_then(Value::as_f64).unwrap_or(1.0),
                "text": content.and_then(|c| c.get("text")).and_then(Value::as_str).unwrap_or(""),
            });
        }
        "image" => {
            out["image"] = json!({
                "src": el.get("src").and_then(Value::as_str).unwrap_or(""),
                "fit": el.get("fit").and_then(Value::as_str).unwrap_or("cover"),
                "borderRadius": el.get("borderRadius").and_then(Value::as_f64).unwrap_or(0.0),
                "opacity": el.get("opacity").and_then(Value::as_f64).unwrap_or(1.0),
                "alt": el.get("alt").and_then(Value::as_str).unwrap_or(""),
            });
        }
        _ => {}
    }

    Some(out)
}

/// Inspect a deck manifest for browser Deck Studio preview + full online editing
/// (text, charts, tables, shapes, images, bounds, pages, speaker notes, undo/redo history).
pub fn inspect_deck_manifest(path: &Path) -> RpcResult<Value> {
    let sidecar = sidecar_path_for_pptx(path);
    let pptx = pptx_path_for_deck(path);
    if sidecar.is_file() {
        let (_, _, deck) = load_sidecar_deck(path)?;
        let pages = deck
            .get("pages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let page_entries: Vec<Value> = pages
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let elements: Vec<Value> = p
                    .get("elements")
                    .and_then(Value::as_array)
                    .map(|els| els.iter().filter_map(project_element_manifest).collect())
                    .unwrap_or_default();
                let bg_color = p
                    .get("background")
                    .and_then(|b| {
                        b.as_str()
                            .or_else(|| b.get("color").and_then(Value::as_str))
                    })
                    .unwrap_or("$bg");
                json!({
                    "page": i + 1,
                    "title": extract_page_title(p, i),
                    "layout": py_str_or_empty(p.get("pageType")),
                    "background": bg_color,
                    "notes": py_str_or_empty(p.get("notes")),
                    "motion": p.get("motion").cloned().unwrap_or(Value::Null),
                    "elements": elements,
                })
            })
            .collect();
        let qa = if pptx.is_file() {
            inspect_pptx_package(&pptx.to_string_lossy(), Some(pages.len()))
        } else {
            Value::Null
        };
        let history_idx = load_history_index(&sidecar);
        let (width, height) = deck_viewport(&deck);
        return Ok(json!({
            "ok": true,
            "editable": true,
            "title": deck.get("title").cloned().unwrap_or_else(|| json!("Presentation")),
            "width": width,
            "height": height,
            "slide_count": pages.len(),
            "theme_preset": deck.get("theme_preset").cloned().unwrap_or(Value::Null),
            "theme_colors": deck["theme"]["colors"].clone(),
            "available_themes": list_theme_presets(),
            "history": history_summary_json(&history_idx),
            "pages": page_entries,
            "pptx_qa": qa,
        }));
    }

    if pptx.is_file() {
        let pstr = pptx.to_string_lossy().into_owned();
        let meta = pptx_template_metadata(&pstr)?;
        let geom = pptx_geometry(&pstr)?;
        let qa = inspect_pptx_package(&pstr, None);
        return Ok(json!({
            "ok": true,
            "editable": false,
            "title": pptx.file_stem().and_then(|s| s.to_str()).unwrap_or("Presentation"),
            "slide_count": qa.get("slides").cloned().unwrap_or(json!(0)),
            "metadata": meta,
            "geometry": geom,
            "available_themes": list_theme_presets(),
            "history": { "version": 1, "cursor": 0, "total": 1, "can_undo": false, "can_redo": false, "versions": [] },
            "pages": [],
            "pptx_qa": qa,
        }));
    }

    Err(RpcError::runtime_error(format!(
        "presentation not found: {}",
        path.display()
    )))
}

/// Render slide `page_num` (1-based) from `<deck>.pptd.json` to self-contained HTML+SVG.
pub fn render_deck_page_html_from_disk(path: &Path, page_num: usize) -> RpcResult<Option<String>> {
    let (_, _, deck) = load_sidecar_deck(path)?;
    let pages = deck
        .get("pages")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("deck missing pages"))?;
    if page_num == 0 || page_num > pages.len() {
        return Ok(None);
    }
    let (width, height) = deck_viewport(&deck);
    let root = media_root(&deck, path);
    let theme = &deck["theme"];
    let page = inline_local_page_images(&pages[page_num - 1], &root);
    let font_map = HashMap::new();
    let rendered = render_page_html(width, height, &root, theme, &page, &font_map, "MiSans", "");
    Ok(rendered
        .get("html")
        .and_then(Value::as_str)
        .map(str::to_owned))
}

/// Render all slides of an editable deck to PNGs using a caller-supplied batch HTML
/// rasterizer (e.g. `tofu-browser::pdf_print::capture_html_batch`) and compose a crisp
/// annotated visual contact sheet (`<stem>_contact_sheet.jpg`) for Coordinator/Worker QA.
pub fn render_deck_contact_sheet_with<F>(
    path: &Path,
    sheet_out: &Path,
    pages_dir: Option<&Path>,
    tile_width: u32,
    rasterize_batch: F,
) -> RpcResult<Value>
where
    F: Fn(&[(String, u32, u32, bool)]) -> std::io::Result<Vec<Vec<u8>>>,
{
    let (_, _, deck) = load_sidecar_deck(path)?;
    let pages = deck
        .get("pages")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("deck missing pages"))?;
    if pages.is_empty() {
        return Err(RpcError::value_error("deck has zero pages"));
    }
    let (deck_w, deck_h) = deck_viewport(&deck);
    let tw = tile_width.clamp(320, 1280) as usize;
    let th = ((tw as f64) * (deck_h as f64) / (deck_w as f64))
        .round()
        .max(1.0) as usize;
    if deck_w > u32::MAX as i64 || deck_h > u32::MAX as i64 || th > u32::MAX as usize {
        return Err(RpcError::value_error("invalid slide viewport dimensions"));
    }
    let root = media_root(&deck, path);
    let theme = &deck["theme"];
    let font_map = HashMap::new();

    let mut batch_inputs = Vec::with_capacity(pages.len());
    for page in pages {
        let inlined = inline_local_page_images(page, &root);
        let rendered = render_page_html(
            deck_w, deck_h, &root, theme, &inlined, &font_map, "MiSans", "",
        );
        let html = rendered
            .get("html")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::runtime_error("failed rendering slide HTML"))?
            .to_owned();
        batch_inputs.push((html, deck_w as u32, deck_h as u32, false));
    }

    let pngs = rasterize_batch(&batch_inputs)
        .map_err(|e| RpcError::runtime_error(format!("slide batch rasterization failed: {e}")))?;
    if pngs.len() != pages.len() {
        return Err(RpcError::runtime_error(format!(
            "rasterizer returned {} PNGs for {} slides",
            pngs.len(),
            pages.len()
        )));
    }

    if let Some(dir) = pages_dir {
        std::fs::create_dir_all(dir).map_err(|e| RpcError::runtime_error(e.to_string()))?;
    }

    let mut tiles = Vec::with_capacity(pngs.len());
    let mut page_png_paths = Vec::new();

    for (idx, png_bytes) in pngs.iter().enumerate() {
        if let Some(dir) = pages_dir {
            let p = dir.join(format!("slide-{:02}.png", idx + 1));
            std::fs::write(&p, png_bytes).map_err(|e| RpcError::runtime_error(e.to_string()))?;
            page_png_paths.push(p.to_string_lossy().into_owned());
        }
        let img = image::load_from_memory(png_bytes)
            .map_err(|e| RpcError::runtime_error(format!("invalid slide PNG {}: {e}", idx + 1)))?
            .to_rgb8();
        let mut rgb = RgbF32::zeros(img.width() as usize, img.height() as usize);
        for (i, px) in img.pixels().enumerate() {
            rgb.data[i * 3] = px[0] as f32 / 255.0;
            rgb.data[i * 3 + 1] = px[1] as f32 / 255.0;
            rgb.data[i * 3 + 2] = px[2] as f32 / 255.0;
        }
        let mut tile = crate::motion::cinema::image_ops::resize_rgb(&rgb, tw, th);
        if pages.len() > 1 {
            let layout = py_str_or_empty(pages[idx].get("pageType"));
            let badge = format!("P{:02} {}", idx + 1, layout.to_ascii_uppercase());
            draw_label(&mut tile, 10, 10, &badge, 2, [0.98, 0.86, 0.32]);
        }
        tiles.push(tile);
    }

    let cols = if tiles.len() <= 2 {
        tiles.len().max(1)
    } else if tiles.len() <= 6 {
        3
    } else {
        4
    };
    let grid = compose_grid(&tiles, cols);
    save_rgb_f32(&grid, sheet_out, 90)
        .map_err(|e| RpcError::runtime_error(format!("failed saving contact sheet: {e}")))?;

    Ok(json!({
        "ok": true,
        "contact_sheet": sheet_out.to_string_lossy(),
        "slide_count": tiles.len(),
        "page_pngs": page_png_paths,
        "grid_width": grid.width,
        "grid_height": grid.height,
    }))
}
