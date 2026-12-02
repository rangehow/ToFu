#![forbid(unsafe_code)]
//! WorkUnit projection for production tasks (`lib/production/work_unit.py`).

use crate::error::{RpcError, RpcResult};
use crate::production::util::{
    payload_obj, py_float, py_int, py_str, py_str_or_empty, py_truthy, round_ties_even, slice_chars,
};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};

const MAX_PROJECTED_PAGES: i64 = 99;

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "production.work_unit.project_stages" => op_project_stages(payload),
        "production.work_unit.project_work_unit" => op_project_work_unit(payload),
        _ => Err(RpcError::value_error(format!(
            "unknown production op: {op}"
        ))),
    }
}

fn map_status(task: &Map<String, Value>) -> &'static str {
    let status = py_str_or_empty(task.get("status"));
    let mapped = match status.as_str() {
        "" | "pending" => "queued",
        "running" => "running",
        "done" => "done",
        "error" => "failed",
        "aborted" => "aborted",
        _ => "failed",
    };
    if mapped == "done" {
        if let Some(q) = task.get("artifact_quality").and_then(Value::as_object) {
            if q.get("degraded").is_some_and(py_truthy) {
                return "degraded";
            }
        }
    }
    mapped
}

fn is_stage_event(etype: &str) -> bool {
    matches!(
        etype,
        "stage_started" | "stage_done" | "stage_retry" | "stage_skipped" | "stage_failed"
    )
}

fn project_stages_inner(events: Option<&Vec<Value>>) -> (Vec<Map<String, Value>>, i64) {
    let mut order: Vec<String> = Vec::new();
    let mut by_name: HashMap<String, Map<String, Value>> = HashMap::new();
    let mut total: i64 = 0;

    if let Some(ev_list) = events {
        for event in ev_list {
            let Some(ev) = event.as_object() else {
                continue;
            };
            let Some(etype) = ev.get("type").and_then(Value::as_str) else {
                continue;
            };
            if !is_stage_event(etype) {
                continue;
            }
            let name = slice_chars(&py_str_or_empty(ev.get("stage")), 80);
            if name.is_empty() {
                continue;
            }
            let index = py_int(ev.get("index"), 0);
            total = total.max(index).max(py_int(ev.get("total"), 0));
            if !by_name.contains_key(&name) {
                let mut stage = Map::new();
                stage.insert("name".to_string(), Value::String(name.clone()));
                stage.insert(
                    "index".to_string(),
                    Value::Number(
                        (if index != 0 {
                            index
                        } else {
                            (order.len() + 1) as i64
                        })
                        .into(),
                    ),
                );
                stage.insert("state".to_string(), Value::String("pending".to_string()));
                by_name.insert(name.clone(), stage);
                order.push(name.clone());
            }
            let stage = by_name.get_mut(&name).expect("inserted above");
            match etype {
                "stage_skipped" => {
                    stage.insert("state".to_string(), Value::String("skipped".to_string()));
                    let resumed = ev.get("resumed").is_some_and(py_truthy);
                    stage.insert("resumed".to_string(), Value::Bool(resumed));
                }
                "stage_started" => {
                    stage.insert("state".to_string(), Value::String("active".to_string()));
                    let attempt = py_int(ev.get("attempt"), 1).max(1);
                    stage.insert("attempt".to_string(), Value::Number(attempt.into()));
                }
                "stage_retry" => {
                    stage.insert("state".to_string(), Value::String("active".to_string()));
                    let attempt = py_int(ev.get("attempt"), 1) + 1;
                    stage.insert("attempt".to_string(), Value::Number(attempt.into()));
                    if let Some(errors) = ev.get("errors").and_then(Value::as_array) {
                        let clipped: Vec<Value> = errors
                            .iter()
                            .take(4)
                            .map(|e| Value::String(slice_chars(&py_str(e), 160)))
                            .collect();
                        stage.insert("lastErrors".to_string(), Value::Array(clipped));
                    }
                }
                "stage_failed" => {
                    stage.insert("state".to_string(), Value::String("failed".to_string()));
                    stage.insert(
                        "detail".to_string(),
                        Value::String(slice_chars(&py_str_or_empty(ev.get("detail")), 240)),
                    );
                    if let Some(errors) = ev.get("errors").and_then(Value::as_array) {
                        let clipped: Vec<Value> = errors
                            .iter()
                            .take(4)
                            .map(|e| Value::String(slice_chars(&py_str(e), 160)))
                            .collect();
                        stage.insert("lastErrors".to_string(), Value::Array(clipped));
                    }
                }
                _ => {
                    // stage_done
                    stage.insert("state".to_string(), Value::String("done".to_string()));
                    stage.remove("lastErrors");
                    if let Some(f) = py_float(ev.get("elapsed_s")) {
                        let rounded = round_ties_even(f, 2);
                        if let Some(num) = serde_json::Number::from_f64(rounded) {
                            stage.insert("elapsedS".to_string(), Value::Number(num));
                        }
                    }
                }
            }
        }
    }

    let mut stages: Vec<Map<String, Value>> = order
        .into_iter()
        .filter_map(|n| by_name.remove(&n))
        .collect();
    stages.sort_by_key(|s| s.get("index").and_then(Value::as_i64).unwrap_or(0));
    (stages, total)
}

fn settle_leftover_stages(stages: &mut [Map<String, Value>], unit_status: &str) {
    if !matches!(unit_status, "failed" | "done" | "degraded" | "aborted") {
        return;
    }
    let replacement = if unit_status == "failed" {
        "failed"
    } else {
        "skipped"
    };
    for stage in stages.iter_mut() {
        if stage.get("state").and_then(Value::as_str) == Some("active") {
            stage.insert("state".to_string(), Value::String(replacement.to_string()));
        }
    }
}

fn project_pages(
    task_id: &str,
    kind: &str,
    status: &str,
    result: Option<&Value>,
    events: Option<&Vec<Value>>,
) -> Option<Value> {
    let template = match kind {
        "slides-deck" => "/api/v4/slides/{id}/pages/{n}.png",
        _ => return None,
    };
    let mut rendered: BTreeSet<i64> = BTreeSet::new();
    let mut rev: BTreeMap<i64, i64> = BTreeMap::new();
    let mut total: i64 = 0;

    if let Some(ev_list) = events {
        for event in ev_list {
            let Some(ev) = event.as_object() else {
                continue;
            };
            if ev.get("type").and_then(Value::as_str) != Some("page_rendered") {
                continue;
            }
            let page = py_int(ev.get("page"), 0);
            if !(1..=MAX_PROJECTED_PAGES).contains(&page) {
                continue;
            }
            rendered.insert(page);
            *rev.entry(page).or_insert(0) += 1;
            total = total.max(py_int(ev.get("total"), 0));
        }
    }

    let result_pages = result
        .and_then(Value::as_object)
        .map(|m| py_int(m.get("pages"), 0))
        .unwrap_or(0);
    total = total.max(result_pages).min(MAX_PROJECTED_PAGES);
    if matches!(status, "done" | "degraded") && result_pages != 0 {
        let cap = result_pages.min(MAX_PROJECTED_PAGES);
        for page in 1..=cap {
            rendered.insert(page);
            rev.entry(page).or_insert(1);
        }
    }
    if rendered.is_empty() && total == 0 {
        return None;
    }
    let mut rev_map = Map::new();
    for (page, count) in rev {
        rev_map.insert(page.to_string(), Value::Number(count.into()));
    }
    Some(json!({
        "total": total,
        "rendered": rendered.into_iter().collect::<Vec<_>>(),
        "rev": Value::Object(rev_map),
        "href": template.replace("{id}", task_id),
    }))
}

fn project_pending_gate(events: Option<&Vec<Value>>) -> Option<Value> {
    let mut gate: Option<&Map<String, Value>> = None;
    if let Some(ev_list) = events {
        for event in ev_list {
            let Some(ev) = event.as_object() else {
                continue;
            };
            let Some(etype) = ev.get("type").and_then(Value::as_str) else {
                continue;
            };
            if matches!(etype, "outline_gate" | "storyboard_gate") {
                gate = Some(ev);
            } else if matches!(etype, "outline_gate_resolved" | "storyboard_gate_resolved") {
                gate = None;
            }
        }
    }
    let gate = gate?;
    let guidance_id = slice_chars(&py_str_or_empty(gate.get("guidance_id")), 80);
    if guidance_id.is_empty() {
        return None;
    }
    let mut pages: Vec<Value> = Vec::new();
    if let Some(raw_pages) = gate.get("pages").and_then(Value::as_array) {
        for p in raw_pages.iter().take(24) {
            let Some(pm) = p.as_object() else {
                continue;
            };
            pages.push(json!({
                "page": py_int(pm.get("page"), 0),
                "pageType": slice_chars(&py_str_or_empty(pm.get("pageType")), 40),
                "key_message": slice_chars(&py_str_or_empty(pm.get("key_message")), 200),
            }));
        }
    }
    Some(json!({
        "guidanceId": guidance_id,
        "title": slice_chars(&py_str_or_empty(gate.get("title")), 200),
        "pages": pages,
    }))
}

fn op_project_stages(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let events = obj.get("events").and_then(Value::as_array);
    let (stages, total) = project_stages_inner(events);
    Ok(json!({
        "stages": stages.into_iter().map(Value::Object).collect::<Vec<_>>(),
        "total": total,
    }))
}

fn op_project_work_unit(payload: &Value) -> RpcResult<Value> {
    let obj = payload_obj(payload)?;
    let Some(task) = obj.get("task").and_then(Value::as_object) else {
        return Ok(Value::Null);
    };
    let kind = py_str_or_empty(task.get("kind"));
    if kind.is_empty() || kind == "chat" {
        return Ok(Value::Null);
    }
    let status = map_status(task);
    let meta = task.get("meta").and_then(Value::as_object);
    let title_candidates = [
        meta.and_then(|m| m.get("topic")),
        task.get("topic"),
        meta.and_then(|m| m.get("title")),
        meta.and_then(|m| m.get("direction")),
        task.get("direction"),
    ];
    let title = title_candidates
        .into_iter()
        .flatten()
        .find(|v| py_truthy(v))
        .map(py_str)
        .unwrap_or_default();

    let mut unit = Map::new();
    unit.insert("kind".to_string(), Value::String(kind.clone()));
    unit.insert("title".to_string(), Value::String(slice_chars(&title, 200)));
    unit.insert("status".to_string(), Value::String(status.to_string()));
    unit.insert("failureKind".to_string(), Value::Null);

    if let Some(quality) = task.get("artifact_quality").and_then(Value::as_object) {
        if quality.get("degraded").is_some_and(py_truthy) {
            unit.insert(
                "quality".to_string(),
                json!({
                    "degraded": true,
                    "reason": slice_chars(&py_str_or_empty(quality.get("reason")), 400),
                }),
            );
        }
    }
    if status == "failed" {
        if let Some(error) = task.get("error").and_then(Value::as_object) {
            let fk = slice_chars(&py_str_or_empty(error.get("kind")), 80);
            unit.insert(
                "failureKind".to_string(),
                if fk.is_empty() {
                    Value::Null
                } else {
                    Value::String(fk)
                },
            );
            unit.insert(
                "failure".to_string(),
                json!({
                    "message": slice_chars(&py_str_or_empty(error.get("message")), 400),
                    "detail": slice_chars(&py_str_or_empty(error.get("detail")), 600),
                    "hint": slice_chars(&py_str_or_empty(error.get("hint")), 400),
                }),
            );
        }
    }

    let compact = obj.get("compact").and_then(Value::as_bool).unwrap_or(false);
    if compact {
        return Ok(Value::Object(unit));
    }

    let task_id = py_str_or_empty(task.get("id"));
    let explicit_events = match obj.get("has_events").and_then(Value::as_bool) {
        Some(true) => obj.get("events").and_then(Value::as_array),
        _ => task.get("events").and_then(Value::as_array),
    };
    let (mut stages, total) = project_stages_inner(explicit_events);
    settle_leftover_stages(&mut stages, status);
    let retrying = stages.iter().any(|s| {
        s.get("state").and_then(Value::as_str) == Some("active")
            && s.get("attempt").and_then(Value::as_i64).unwrap_or(1) > 1
    });
    unit.insert(
        "stages".to_string(),
        Value::Array(stages.into_iter().map(Value::Object).collect()),
    );
    unit.insert("stageTotal".to_string(), Value::Number(total.into()));
    if retrying {
        unit.insert(
            "status".to_string(),
            Value::String(if status == "running" {
                "retrying".to_string()
            } else {
                status.to_string()
            }),
        );
    }

    let links = json!({
        "events": format!("/api/v4/tasks/{task_id}/events"),
        "abort": format!("/api/v4/tasks/{task_id}/abort"),
    });

    let mut artifacts: Vec<Value> = Vec::new();
    let download = match kind.as_str() {
        "slides-deck" => Some(("/api/v4/slides/{id}/file", "pptx")),
        "motion-video" => Some(("/api/v4/motion/videos/{id}/file", "mp4")),
        _ => None,
    };
    let result = task.get("result");
    let published = kind != "motion-video"
        || result
            .and_then(Value::as_object)
            .and_then(|r| r.get("final_path"))
            .is_some_and(py_truthy);
    if let Some((path, label)) = download {
        if matches!(status, "done" | "degraded") && published {
            let mut artifact = Map::new();
            artifact.insert("label".to_string(), Value::String(label.to_string()));
            artifact.insert(
                "href".to_string(),
                Value::String(path.replace("{id}", &task_id)),
            );
            if let Some(res_obj) = result.and_then(Value::as_object) {
                if res_obj.get("bytes").is_some_and(py_truthy) {
                    artifact.insert(
                        "bytes".to_string(),
                        Value::Number(py_int(res_obj.get("bytes"), 0).into()),
                    );
                }
                if res_obj.get("pages").is_some_and(py_truthy) {
                    artifact.insert(
                        "pages".to_string(),
                        Value::Number(py_int(res_obj.get("pages"), 0).into()),
                    );
                }
            }
            artifacts.push(Value::Object(artifact));
        }
    }
    unit.insert("artifacts".to_string(), Value::Array(artifacts));
    unit.insert("links".to_string(), links);

    if let Some(pages) = project_pages(&task_id, &kind, status, result, explicit_events) {
        unit.insert("pages".to_string(), pages);
    }
    if matches!(status, "queued" | "running" | "retrying") {
        if let Some(gate) = project_pending_gate(explicit_events) {
            unit.insert("pendingGate".to_string(), gate);
        }
    }
    let conv_id = slice_chars(&py_str_or_empty(task.get("conv_id")), 120);
    if !conv_id.is_empty() {
        unit.insert("convId".to_string(), Value::String(conv_id));
    }
    Ok(Value::Object(unit))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_stages_and_work_unit() {
        let res = dispatch(
            "production.work_unit.project_work_unit",
            &json!({
                "task": {
                    "id": "slides_1",
                    "kind": "slides-deck",
                    "status": "done",
                    "meta": {"topic": "Demo"},
                    "result": {"bytes": 100, "pages": 2}
                },
                "has_events": true,
                "events": [
                    {"type": "stage_started", "stage": "outline", "index": 1, "total": 2},
                    {"type": "stage_done", "stage": "outline", "index": 1, "total": 2, "elapsed_s": 4.236}
                ],
                "compact": false,
            }),
        )
        .unwrap();
        assert_eq!(res["status"], "done");
        assert_eq!(res["stages"][0]["elapsedS"], 4.24);
        assert_eq!(res["pages"]["rendered"], json!([1, 2]));
        assert_eq!(res["artifacts"][0]["href"], "/api/v4/slides/slides_1/file");
    }
}
