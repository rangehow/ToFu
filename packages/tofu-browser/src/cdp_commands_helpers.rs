//! Security, frame-targeting, script-compile, and cookie-redaction helpers
//! for `cdp_commands`.

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Map, Value};

use crate::bridge::CommandError;
use crate::cdp_backend::precheck_error;
use crate::cdp_pipe::{CancelSignal, CdpError, CdpPipeClient};

pub(crate) const BATCH_FORBIDDEN_STEP_FIELDS: &[&str] = &[
    "tabId",
    "frameId",
    "expectedDomain",
    "expectedDocumentId",
    "filePath",
    "filePaths",
    "files",
    "data",
    "workspaceRoot",
    "workspace_root",
];

pub(crate) fn merge_batch_step_params(base: &Map<String, Value>, step: &Value) -> Value {
    let mut merged = Map::new();
    if let Some(obj) = step.as_object() {
        for (k, v) in obj {
            if !BATCH_FORBIDDEN_STEP_FIELDS.contains(&k.as_str()) {
                merged.insert(k.clone(), v.clone());
            }
        }
    }
    for (k, v) in base {
        merged.insert(k.clone(), v.clone());
    }
    Value::Object(merged)
}

/// Resolve the CDP execution context ID for a tab/frame handle.
///
/// Fails closed when a subframe (`frame_id != 0`) has no active execution
/// context so `Runtime.evaluate` / `Runtime.compileScript` can never silently
/// default to the main frame (`frame 0`).
pub(crate) fn resolve_eval_context_id(
    frame_id: i64,
    execution_context_id: Option<i64>,
) -> Result<Option<i64>, CdpError> {
    if frame_id == 0 {
        Ok(None)
    } else if let Some(ctx_id) = execution_context_id {
        Ok(Some(ctx_id))
    } else {
        Err(CdpError::Protocol(format!(
            "Subframe {frame_id} has no active execution context; refusing to target main frame"
        )))
    }
}

pub(crate) fn apply_frame_offset(x: f64, y: f64, offset: (f64, f64)) -> (f64, f64) {
    (x + offset.0, y + offset.1)
}

/// Compute top-level viewport `(offset_x, offset_y)` for a subframe by walking
/// enclosing iframe elements (via CDP `DOM.getFrameOwner` + `getBoundingClientRect`
/// with border/padding content-box adjustment, working for both same-origin and
/// cross-origin iframes).
pub(crate) fn resolve_frame_viewport_offset(
    client: &Arc<CdpPipeClient>,
    session_id: &str,
    frame_id: i64,
    ancestor_cdp_frame_ids: &[String],
    execution_context_id: Option<i64>,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<(f64, f64), CdpError> {
    if frame_id == 0 {
        return Ok((0.0, 0.0));
    }
    if !ancestor_cdp_frame_ids.is_empty() {
        let mut total_x = 0.0f64;
        let mut total_y = 0.0f64;
        let mut all_resolved = true;
        for cdp_fid in ancestor_cdp_frame_ids {
            let owner_res = client.call(
                Some(session_id),
                "DOM.getFrameOwner",
                json!({ "frameId": cdp_fid }),
                deadline,
                cancel,
            );
            let Ok(owner) = owner_res else {
                if let Err(
                    err @ (CdpError::Cancelled | CdpError::Disconnected | CdpError::Timeout),
                ) = owner_res
                {
                    return Err(err);
                }
                all_resolved = false;
                break;
            };
            let Some(backend_node_id) = owner["backendNodeId"].as_i64() else {
                all_resolved = false;
                break;
            };
            let resolved = client.call(
                Some(session_id),
                "DOM.resolveNode",
                json!({ "backendNodeId": backend_node_id }),
                deadline,
                cancel,
            )?;
            let Some(object_id) = resolved["object"]["objectId"]
                .as_str()
                .filter(|s| !s.is_empty())
            else {
                all_resolved = false;
                break;
            };
            let rect_res = client.call(
                Some(session_id),
                "Runtime.callFunctionOn",
                json!({
                    "objectId": object_id,
                    "returnByValue": true,
                    "functionDeclaration": "function() { const r = this.getBoundingClientRect(); const cs = getComputedStyle(this); const bl = parseFloat(cs.borderLeftWidth) || 0; const bt = parseFloat(cs.borderTopWidth) || 0; const pl = parseFloat(cs.paddingLeft) || 0; const pt = parseFloat(cs.paddingTop) || 0; return { x: r.left + bl + pl, y: r.top + bt + pt }; }",
                }),
                deadline,
                cancel,
            );
            client.send_best_effort(
                Some(session_id),
                "Runtime.releaseObject",
                json!({ "objectId": object_id }),
            );
            let rect_reply = rect_res?;
            let val = &rect_reply["result"]["value"];
            let (Some(dx), Some(dy)) = (val["x"].as_f64(), val["y"].as_f64()) else {
                all_resolved = false;
                break;
            };
            if !dx.is_finite() || !dy.is_finite() {
                all_resolved = false;
                break;
            }
            total_x += dx;
            total_y += dy;
        }
        if all_resolved {
            return Ok((total_x, total_y));
        }
    }

    // Fallback for same-origin iframes if DOM.getFrameOwner was unavailable:
    // walk window.frameElement ancestors strictly inside the target subframe's
    // own execution context (never main frame).
    let ctx_id = resolve_eval_context_id(frame_id, execution_context_id)?;
    let mut eval_args = json!({
        "expression": r#"(() => {
            let x = 0, y = 0, w = window;
            for (let depth = 0; depth < 32 && w && w !== w.top; depth++) {
                let fe = null;
                try { fe = w.frameElement; } catch (_) { return { error: 'cross_origin_frame_offset_unavailable' }; }
                if (!fe) return { error: 'frame_element_unavailable' };
                const r = fe.getBoundingClientRect();
                const cs = w.parent.getComputedStyle(fe);
                x += r.left + (parseFloat(cs.borderLeftWidth) || 0) + (parseFloat(cs.paddingLeft) || 0);
                y += r.top + (parseFloat(cs.borderTopWidth) || 0) + (parseFloat(cs.paddingTop) || 0);
                w = w.parent;
            }
            return { ok: true, x, y };
        })()"#,
        "returnByValue": true,
        "awaitPromise": false,
    });
    if let Some(cid) = ctx_id {
        eval_args["contextId"] = json!(cid);
    }
    let reply = client.call(
        Some(session_id),
        "Runtime.evaluate",
        eval_args,
        deadline,
        cancel,
    )?;
    let val = &reply["result"]["value"];
    if val["ok"] == true {
        if let (Some(x), Some(y)) = (val["x"].as_f64(), val["y"].as_f64()) {
            if x.is_finite() && y.is_finite() {
                return Ok((x, y));
            }
        }
    }
    Err(CdpError::Protocol(format!(
        "Unable to resolve enclosing iframe viewport offset for subframe {frame_id}"
    )))
}

/// Compile-check a JS source string via `Runtime.compileScript` (`persistScript: false`)
/// without executing any side effects. Returns `Ok(None)` when syntax is valid or
/// `Ok(Some(exceptionDetails))` on a parse/compile error.
pub(crate) fn compile_check_script(
    client: &Arc<CdpPipeClient>,
    session_id: &str,
    source: &str,
    ctx_id: Option<i64>,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<Option<Value>, CdpError> {
    let mut args = json!({
        "expression": source,
        "sourceURL": "",
        "persistScript": false,
    });
    if let Some(cid) = ctx_id {
        args["executionContextId"] = json!(cid);
    }
    let reply = client.call(
        Some(session_id),
        "Runtime.compileScript",
        args,
        deadline,
        cancel,
    )?;
    Ok(reply
        .get("exceptionDetails")
        .filter(|v| !v.is_null())
        .cloned())
}

/// Redact raw cookie values at the CDP boundary while preserving cookie metadata.
pub(crate) fn redact_cdp_cookie(c: &Value) -> Value {
    let has_value = c["value"].as_str().is_some_and(|s| !s.is_empty());
    json!({
        "name": c["name"],
        "domain": c["domain"],
        "path": c["path"],
        "secure": c["secure"],
        "httpOnly": c["httpOnly"],
        "sameSite": c["sameSite"],
        "session": c["session"],
        "expirationDate": c["expires"],
        "size": c["size"],
        "valuePresent": has_value,
        "value_redacted": true,
    })
}

/// Enforce defense-in-depth workspace confinement for local-path `page_upload`.
/// Fails closed if `workspaceRoot` / `workspace_root` is missing, empty,
/// non-directory, or if any canonicalized upload path lies outside it.
pub(crate) fn confine_local_upload_paths(
    params: &Value,
    local_paths: &[String],
    page_summary: &Value,
) -> Result<(Vec<String>, Vec<Value>), CommandError> {
    let raw_root = params
        .get("workspaceRoot")
        .or_else(|| params.get("workspace_root"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            precheck_error(
                "page_upload with local file paths requires a non-empty workspaceRoot",
                "upload_confinement_required",
                Some(page_summary.clone()),
            )
        })?;
    let root_canon = std::fs::canonicalize(Path::new(raw_root)).map_err(|e| {
        precheck_error(
            format!("Invalid page_upload workspaceRoot '{raw_root}': {e}"),
            "invalid_workspace_root",
            Some(page_summary.clone()),
        )
    })?;
    if !root_canon.is_dir() {
        return Err(precheck_error(
            format!("page_upload workspaceRoot '{raw_root}' is not a directory"),
            "invalid_workspace_root",
            Some(page_summary.clone()),
        ));
    }

    let mut canonical_paths = Vec::with_capacity(local_paths.len());
    let mut file_meta = Vec::with_capacity(local_paths.len());
    for raw in local_paths {
        let path = Path::new(raw);
        let canon = std::fs::canonicalize(path).map_err(|e| {
            precheck_error(
                format!("Upload file '{}' cannot be resolved: {e}", path.display()),
                "invalid_upload",
                Some(page_summary.clone()),
            )
        })?;
        if !canon.starts_with(&root_canon) {
            return Err(precheck_error(
                format!(
                    "Upload file '{}' is outside the confined workspace root",
                    path.display()
                ),
                "upload_outside_workspace",
                Some(page_summary.clone()),
            ));
        }
        let meta = std::fs::metadata(&canon).map_err(|e| {
            precheck_error(
                format!("Upload file '{}' cannot be read: {e}", path.display()),
                "invalid_upload",
                Some(page_summary.clone()),
            )
        })?;
        if !meta.is_file() {
            return Err(precheck_error(
                format!("Upload path '{}' is not a regular file", path.display()),
                "invalid_upload",
                Some(page_summary.clone()),
            ));
        }
        let name = canon
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("upload.bin")
            .to_owned();
        file_meta.push(json!({ "filename": name, "size": meta.len() }));
        canonical_paths.push(canon.to_string_lossy().into_owned());
    }
    Ok((canonical_paths, file_meta))
}

pub(crate) fn checked_history_target_index(
    current_index: i64,
    delta: isize,
    len: usize,
) -> Option<usize> {
    let target = current_index.checked_add(delta as i64)?;
    let idx = usize::try_from(target).ok()?;
    (idx < len).then_some(idx)
}

fn key_definition(key: &str) -> (&str, &str, i64, Option<&str>) {
    match key {
        "Enter" | "Return" => ("Enter", "Enter", 13, Some("\r")),
        "Tab" => ("Tab", "Tab", 9, None),
        "Escape" | "Esc" => ("Escape", "Escape", 27, None),
        "Backspace" => ("Backspace", "Backspace", 8, None),
        "Delete" => ("Delete", "Delete", 46, None),
        "Space" | " " => (" ", "Space", 32, Some(" ")),
        "ArrowUp" => ("ArrowUp", "ArrowUp", 38, None),
        "ArrowDown" => ("ArrowDown", "ArrowDown", 40, None),
        "ArrowLeft" => ("ArrowLeft", "ArrowLeft", 37, None),
        "ArrowRight" => ("ArrowRight", "ArrowRight", 39, None),
        "Home" => ("Home", "Home", 36, None),
        "End" => ("End", "End", 35, None),
        "PageUp" => ("PageUp", "PageUp", 33, None),
        "PageDown" => ("PageDown", "PageDown", 34, None),
        "+" => ("+", "Equal", 187, None),
        other => (other, other, 0, None),
    }
}

fn modifier_flag(mod_key: &str) -> i64 {
    match mod_key.to_ascii_lowercase().as_str() {
        "alt" => 1,
        "control" | "ctrl" => 2,
        "meta" | "cmd" | "command" => 4,
        "shift" => 8,
        _ => 0,
    }
}

pub(crate) fn parse_key_chord(keys: &str) -> Option<(i64, &str)> {
    if keys == " " {
        return Some((0, " "));
    }
    let trimmed = keys.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (mod_slice, main_key) = if trimmed == "+" {
        ("", "+")
    } else if let Some(before_plus) = trimmed.strip_suffix('+') {
        let before_trimmed = before_plus.trim_end();
        if let Some(mods_part) = before_trimmed.strip_suffix('+') {
            (mods_part, "+")
        } else {
            let parts: Vec<&str> = trimmed
                .split('+')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            let (&last, mods) = parts.split_last()?;
            let mut modifiers = 0i64;
            for &mod_key in mods {
                modifiers |= modifier_flag(mod_key);
            }
            return Some((modifiers, last));
        }
    } else {
        let parts: Vec<&str> = trimmed
            .split('+')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        let (&last, mods) = parts.split_last()?;
        let mut modifiers = 0i64;
        for &mod_key in mods {
            modifiers |= modifier_flag(mod_key);
        }
        return Some((modifiers, last));
    };
    let mut modifiers = 0i64;
    for mod_key in mod_slice
        .split('+')
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        modifiers |= modifier_flag(mod_key);
    }
    Some((modifiers, main_key))
}

pub(crate) fn dispatch_key_chord(
    client: &Arc<CdpPipeClient>,
    session_id: &str,
    keys: &str,
    deadline: Instant,
    cancel: &CancelSignal,
) -> Result<(), CdpError> {
    let Some((modifiers, main_key)) = parse_key_chord(keys) else {
        return Ok(());
    };
    let (key_name, code, vk, default_text) = key_definition(main_key);
    let single_char_text =
        if default_text.is_none() && modifiers == 0 && main_key.chars().count() == 1 {
            Some(main_key)
        } else {
            default_text
        };
    let effective_vk = if vk != 0 {
        vk
    } else if main_key.len() == 1 {
        main_key.as_bytes()[0].to_ascii_uppercase() as i64
    } else {
        0
    };
    let mut down = json!({
        "type": if single_char_text.is_some() { "keyDown" } else { "rawKeyDown" },
        "modifiers": modifiers,
        "key": key_name,
        "code": code,
        "windowsVirtualKeyCode": effective_vk,
        "nativeVirtualKeyCode": effective_vk,
    });
    if let Some(txt) = single_char_text {
        down["text"] = json!(txt);
        down["unmodifiedText"] = json!(txt);
    }
    client.call(
        Some(session_id),
        "Input.dispatchKeyEvent",
        down,
        deadline,
        cancel,
    )?;
    client.call(
        Some(session_id),
        "Input.dispatchKeyEvent",
        json!({
            "type": "keyUp",
            "modifiers": modifiers,
            "key": key_name,
            "code": code,
            "windowsVirtualKeyCode": effective_vk,
            "nativeVirtualKeyCode": effective_vk,
        }),
        deadline,
        cancel,
    )?;
    Ok(())
}
