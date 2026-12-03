//! Server-side target resolution: route key normalization, intent-based element scoring & ranking,
//! new-tab detection, and action receipt diffing (`lib/browser/_resolve.py`).

use serde_json::{json, Value};
use std::collections::HashSet;

use crate::error::BrowserError;
use crate::url_util::{char_len, collapse_ws, is_valid_positive_owner, val_to_str};

const CLICK_TAGS: &[&str] = &["a", "button"];
const CLICK_ROLES: &[&str] = &[
    "button", "checkbox", "link", "menuitem", "option", "radio", "switch", "tab",
];
const INPUT_TAGS: &[&str] = &["input", "select", "textarea"];
const INPUT_ROLES: &[&str] = &["combobox", "searchbox", "spinbutton", "textbox"];

pub fn normalize_route_key(parts: &[Value]) -> Result<Vec<String>, BrowserError> {
    if parts.len() != 2 && parts.len() != 3 {
        return Err(BrowserError::value_error(
            "browser route_key must carry owner, device and optional work context",
        ));
    }
    let owner = val_to_str(Some(&parts[0])).trim().to_owned();
    let client = val_to_str(Some(&parts[1])).trim().to_owned();
    if !is_valid_positive_owner(&owner) {
        return Err(BrowserError::value_error(
            "owner_user_id must be a positive integer",
        ));
    }
    if client.is_empty() {
        return Err(BrowserError::value_error("client_id is required"));
    }
    if parts.len() == 3 {
        let work_key = val_to_str(Some(&parts[2])).trim().to_owned();
        if work_key.is_empty() || char_len(&work_key) > 128 {
            return Err(BrowserError::value_error("browser work context is invalid"));
        }
        return Ok(vec![owner, client, work_key]);
    }
    Ok(vec![owner, client])
}

fn norm(s: &str) -> String {
    collapse_ws(s).to_lowercase()
}

pub fn score_element(el: &Value, query: &str, kinds: &str) -> i64 {
    let q = norm(query);
    let Some(map) = el.as_object() else {
        return 0;
    };
    if q.is_empty()
        || map
            .get("disabled")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        return 0;
    }
    let tag = norm(&val_to_str(map.get("tag")));
    let role = norm(&val_to_str(map.get("role")));

    let (fields, boost): (Vec<(String, i64)>, i64) = if kinds == "input" {
        let is_input = INPUT_TAGS.binary_search(&tag.as_str()).is_ok()
            || INPUT_ROLES.binary_search(&role.as_str()).is_ok();
        if !is_input {
            return 0;
        }
        (
            vec![
                (val_to_str(map.get("placeholder")), 0),
                (val_to_str(map.get("ariaLabel")), 0),
                (val_to_str(map.get("title")), 0),
                (val_to_str(map.get("text")), -10),
            ],
            15,
        )
    } else {
        let is_click = CLICK_TAGS.binary_search(&tag.as_str()).is_ok()
            || CLICK_ROLES.binary_search(&role.as_str()).is_ok();
        let pointer = map.get("pointer").and_then(Value::as_bool).unwrap_or(false);
        let boost = if is_click {
            15
        } else if pointer {
            10
        } else {
            0
        };
        (
            vec![
                (val_to_str(map.get("text")), 0),
                (val_to_str(map.get("ariaLabel")), -5),
                (val_to_str(map.get("title")), -5),
            ],
            boost,
        )
    };

    let mut best = 0_i64;
    for (value, penalty) in fields {
        let v = norm(&value);
        if v.is_empty() {
            continue;
        }
        if v == q {
            best = best.max(100 + penalty);
        } else if v.starts_with(&q) {
            best = best.max(75 + penalty);
        } else if v.contains(&q) {
            best = best.max(55 + penalty);
        }
    }
    if best > 0 {
        best + boost
    } else {
        0
    }
}

pub fn candidate_line(el: &Value) -> String {
    let tag = el
        .get("tag")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("?");
    let mut text = String::new();
    for key in ["text", "ariaLabel", "placeholder", "title"] {
        let v = val_to_str(el.get(key));
        if !v.is_empty() {
            text = v;
            break;
        }
    }
    let sel = val_to_str(el.get("selector"));
    format!("  <{tag}> \"{text}\" selector: {sel}")
}

pub fn rank_elements(elements: &[Value], query: &str, kinds: &str) -> Value {
    let mut scored: Vec<(i64, usize, &Value)> = elements
        .iter()
        .enumerate()
        .filter_map(|(i, el)| {
            let s = score_element(el, query, kinds);
            if s > 0 {
                Some((s, i, el))
            } else {
                None
            }
        })
        .collect();
    // Stable descending sort by score (preserving element order on ties like Python `sort(reverse=True)`)
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    if scored.is_empty() {
        let fallback: Vec<String> = elements.iter().take(6).map(candidate_line).collect();
        return json!({
            "element": null,
            "note": format!("no element matches \"{query}\""),
            "candidates": fallback,
        });
    }
    let best_score = scored[0].0;
    let second_score = if scored.len() > 1 { scored[1].0 } else { 0 };
    if best_score >= 55 && best_score - second_score >= 10 {
        return json!({
            "element": scored[0].2,
            "note": null,
            "candidates": [],
        });
    }
    let candidates: Vec<String> = scored
        .iter()
        .take(6)
        .map(|(_, _, el)| candidate_line(el))
        .collect();
    json!({
        "element": null,
        "note": format!("\"{query}\" is ambiguous ({} matches)", scored.len()),
        "candidates": candidates,
    })
}

pub fn is_unsettled_tab(tab: &Value) -> bool {
    let url = val_to_str(tab.get("url")).trim().to_owned();
    url.is_empty() || url == "about:blank" || url.starts_with("chrome://")
}

pub fn pick_new_tabs(before_ids: &[Value], tabs: &[Value]) -> Value {
    let known: HashSet<String> = before_ids
        .iter()
        .filter(|v| !v.is_null())
        .map(|v| val_to_str(Some(v)))
        .collect();
    let new_tabs: Vec<&Value> = tabs
        .iter()
        .filter(|t| {
            t.get("id")
                .is_some_and(|id| !id.is_null() && !known.contains(&val_to_str(Some(id))))
        })
        .collect();
    if new_tabs.is_empty() {
        return json!({"chosen": null, "extras": 0});
    }
    let chosen = new_tabs
        .iter()
        .copied()
        .find(|t| t.get("active").and_then(Value::as_bool).unwrap_or(false))
        .unwrap_or_else(|| *new_tabs.last().unwrap());
    json!({"chosen": chosen, "extras": new_tabs.len() - 1})
}

pub fn pick_seed_automation_tab(tabs: &[Value]) -> Option<i64> {
    tabs.iter()
        .filter(|t| {
            t.get("automation")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                && !t.get("isClient").and_then(Value::as_bool).unwrap_or(false)
                && t.get("id").is_some_and(|id| !id.is_null())
        })
        .filter_map(|t| match t.get("id") {
            Some(Value::Number(n)) => n.as_i64(),
            Some(Value::String(s)) => s.parse::<i64>().ok(),
            _ => None,
        })
        .max()
}

#[allow(clippy::too_many_arguments)]
pub fn format_action_receipt(
    tab_id: i64,
    before_title: Option<&str>,
    before_url: Option<&str>,
    new_tab_info: Option<&Value>,
    current_tab: Option<&Value>,
    displayed_new: Option<&str>,
    displayed_current: Option<&str>,
    displayed_current_title: Option<&str>,
) -> Value {
    let mut parts: Vec<String> = Vec::new();
    let mut remember_tab: Option<i64> = None;
    let mut forget_tab: Option<i64> = None;

    if let Some(nt) = new_tab_info.and_then(Value::as_object) {
        let new_id = nt.get("id").and_then(Value::as_i64);
        remember_tab = new_id;
        let new_title = val_to_str(nt.get("title"));
        let new_url = val_to_str(nt.get("url"));
        let extras = nt.get("extras").and_then(Value::as_i64).unwrap_or(0);
        let where_s = if !new_title.is_empty() || !new_url.is_empty() {
            format!(
                " — {}",
                displayed_new.unwrap_or("[destination withheld by policy]")
            )
        } else {
            String::new()
        };
        let more = if extras > 0 {
            format!(" (+{extras} more new tabs)")
        } else {
            String::new()
        };
        let new_id_str = new_id
            .map(|i| i.to_string())
            .unwrap_or_else(|| "None".to_owned());
        parts.push(format!(
            "→ the action opened a NEW TAB #{new_id_str}{where_s}{more}. It is now the working tab; tab #{tab_id} stays open."
        ));
    }

    let Some(cur) = current_tab.and_then(Value::as_object) else {
        forget_tab = Some(tab_id);
        parts.push("→ note: the tab no longer exists (closed or crashed)".to_owned());
        return json!({
            "text": format!("\n{}", parts.join("\n")),
            "remember_tab": remember_tab,
            "forget_tab": forget_tab,
        });
    };

    let title = val_to_str(cur.get("title"));
    let url = val_to_str(cur.get("url"));
    let b_url = before_url.unwrap_or("");
    let b_title = before_title.unwrap_or("");

    if !b_url.is_empty() && !url.is_empty() && url != b_url {
        parts.push(format!(
            "→ page navigated: {}",
            displayed_current.unwrap_or("[destination withheld by policy]")
        ));
    } else if !b_url.is_empty() && url == b_url {
        if !title.is_empty() && !b_title.is_empty() && title != b_title {
            parts.push(format!(
                "→ same URL, new title: {}",
                displayed_current_title.unwrap_or("[destination withheld by policy]")
            ));
        } else if parts.is_empty() {
            parts.push("→ same page (URL unchanged)".to_owned());
        }
    } else if !url.is_empty() {
        parts.push(format!(
            "→ now on: {}",
            displayed_current.unwrap_or("[destination withheld by policy]")
        ));
    }
    let text = if parts.is_empty() {
        String::new()
    } else {
        format!("\n{}", parts.join("\n"))
    };
    json!({
        "text": text,
        "remember_tab": remember_tab,
        "forget_tab": forget_tab,
    })
}

pub fn extract_tab_snapshot(tabs: &Value, tab_id: i64) -> Value {
    let Some(arr) = tabs.as_array() else {
        return json!({"title": null, "url": null, "ids": null});
    };
    let target = tab_id.to_string();
    let mut title: Option<Value> = None;
    let mut url: Option<Value> = None;
    let mut ids: Vec<Value> = Vec::new();
    for t in arr {
        if let Some(id_val) = t.get("id").filter(|v| !v.is_null()) {
            ids.push(id_val.clone());
            if title.is_none() && url.is_none() && val_to_str(Some(id_val)) == target {
                if let Some(tv) = t.get("title").filter(|v| !v.is_null() && *v != &json!("")) {
                    title = Some(tv.clone());
                }
                if let Some(uv) = t.get("url").filter(|v| !v.is_null() && *v != &json!("")) {
                    url = Some(uv.clone());
                }
            }
        }
    }
    json!({"title": title, "url": url, "ids": ids})
}

pub fn format_auto_wait(result: &Value, error: Option<&str>, timeout_ms: i64) -> String {
    if let Some(err) = error.filter(|s| !s.is_empty()) {
        return format!(" [pre-action wait failed: {err}]");
    }
    if let Some(m) = result.as_object() {
        let ok = m.get("found").and_then(Value::as_bool).unwrap_or(false)
            || m.get("success").and_then(Value::as_bool).unwrap_or(false);
        if ok {
            return String::new();
        }
    }
    format!(" [element not present after {timeout_ms}ms wait — acted anyway]")
}

pub const WORK_TAB_TTL_S: f64 = 1800.0;

#[derive(Default)]
pub struct WorkTabCache {
    entries: Vec<(Vec<String>, i64, f64)>,
}

impl WorkTabCache {
    pub fn new() -> Self {
        Self::default()
    }

    fn prune_expired(&mut self, now: f64) {
        while let Some((_, _, last_action_at)) = self.entries.first() {
            if now - *last_action_at < WORK_TAB_TTL_S {
                break;
            }
            self.entries.remove(0);
        }
    }

    pub fn remember(&mut self, key: Vec<String>, tab_id: i64, now: f64, capacity: usize) {
        self.prune_expired(now);
        self.entries.retain(|(k, _, _)| k != &key);
        self.entries.push((key, tab_id, now));
        let cap = capacity.max(1);
        while self.entries.len() > cap {
            self.entries.remove(0);
        }
    }

    pub fn forget(&mut self, key: &[String], tab_id: i64) {
        self.entries
            .retain(|(k, tid, _)| !(k.as_slice() == key && *tid == tab_id));
    }

    pub fn lookup(&mut self, key: &[String], now: f64, touch_action: bool) -> Option<i64> {
        let pos = self
            .entries
            .iter()
            .position(|(k, _, _)| k.as_slice() == key)?;
        let (k, tid, last_action_at) = self.entries[pos].clone();
        if now - last_action_at >= WORK_TAB_TTL_S {
            self.entries.remove(pos);
            return None;
        }
        if touch_action {
            self.entries.remove(pos);
            self.entries.push((k, tid, now));
        }
        Some(tid)
    }

    pub fn clear(&mut self) -> usize {
        let n = self.entries.len();
        self.entries.clear();
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_work_tab_cache_lru_and_ttl() {
        let mut c = WorkTabCache::new();
        let k1 = vec!["101".into(), "d1".into()];
        let k2 = vec!["101".into(), "d2".into()];
        let k3 = vec!["202".into(), "d3".into()];
        c.remember(k1.clone(), 1, 1.0, 2);
        c.remember(k2.clone(), 2, 2.0, 2);
        assert_eq!(c.lookup(&k1, 3.0, true), Some(1));
        c.remember(k3.clone(), 3, 4.0, 2);
        assert_eq!(c.lookup(&k1, 5.0, false), Some(1));
        assert_eq!(c.lookup(&k2, 5.0, false), None);
        assert_eq!(c.lookup(&k3, 5.0, false), Some(3));
        assert_eq!(c.lookup(&k1, 5.0 + WORK_TAB_TTL_S, false), None);
        assert_eq!(c.clear(), 1);
    }

    #[test]
    fn test_snapshot_and_auto_wait() {
        let snap = extract_tab_snapshot(
            &json!([{"id": 1, "title": "A", "url": "https://a.test"}, {"id": 2, "title": "B", "url": "https://b.test"}]),
            2,
        );
        assert_eq!(snap["title"], "B");
        assert_eq!(snap["ids"].as_array().unwrap().len(), 2);
        assert_eq!(format_auto_wait(&json!({"found": true}), None, 3000), "");
        assert!(format_auto_wait(&json!({}), None, 3000).contains("3000ms"));
    }

    #[test]
    fn test_score_and_rank_elements() {
        let els = vec![
            json!({"tag": "button", "text": "Submit", "selector": "#sub"}),
            json!({"tag": "div", "text": "Submit form details", "selector": ".d"}),
        ];
        let res = rank_elements(&els, "Submit", "clickable");
        assert_eq!(res["element"]["selector"], "#sub");
    }
}
