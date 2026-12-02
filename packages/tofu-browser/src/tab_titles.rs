//! Display-side cache of browser tab titles (`lib/browser/tab_titles.py`).

use serde_json::{json, Value};
use std::collections::HashMap;

use crate::url_util::{is_valid_positive_owner, val_to_str};

const ROUTE_CAP: usize = 64;
const PER_ROUTE_CAP: usize = 200;
const ENTRY_TTL_SEC: f64 = 1800.0;

#[derive(Debug, Clone)]
struct TabRow {
    title: String,
    url: String,
    seen_at: f64,
}

#[derive(Default)]
pub struct TabTitleCache {
    routes: HashMap<(String, String), HashMap<i64, TabRow>>,
}

impl TabTitleCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn ingest(&mut self, owner_user_id: &str, client_id: &str, tabs: &[Value], now: f64) {
        let owner = owner_user_id.trim();
        let client = client_id.trim();
        if !is_valid_positive_owner(owner) || client.is_empty() {
            return;
        }
        let mut rows: HashMap<i64, TabRow> = HashMap::new();
        for t in tabs {
            let Some(m) = t.as_object() else { continue };
            let tab_id = match m.get("id") {
                Some(Value::Number(n)) => match n.as_i64() {
                    Some(i) => i,
                    None => continue,
                },
                Some(Value::String(s)) => match s.trim().parse::<i64>() {
                    Ok(i) => i,
                    Err(_) => continue,
                },
                _ => continue,
            };
            let title = val_to_str(m.get("title")).trim().to_owned();
            let url = val_to_str(m.get("url")).trim().to_owned();
            if !title.is_empty() || !url.is_empty() {
                rows.insert(
                    tab_id,
                    TabRow {
                        title,
                        url,
                        seen_at: now,
                    },
                );
            }
        }
        let route = (owner.to_owned(), client.to_owned());
        if rows.is_empty() {
            self.routes.remove(&route);
            return;
        }
        if rows.len() > PER_ROUTE_CAP {
            let mut entries: Vec<(i64, f64)> =
                rows.iter().map(|(id, r)| (*id, r.seen_at)).collect();
            entries.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
            let drop_n = rows.len() - PER_ROUTE_CAP;
            for (old_id, _) in entries.into_iter().take(drop_n) {
                rows.remove(&old_id);
            }
        }
        self.routes.insert(route.clone(), rows);
        if self.routes.len() > ROUTE_CAP {
            if let Some(oldest_route) = self
                .routes
                .iter()
                .min_by(|a, b| {
                    let ma = a.1.values().map(|r| r.seen_at).fold(0.0_f64, f64::max);
                    let mb = b.1.values().map(|r| r.seen_at).fold(0.0_f64, f64::max);
                    ma.total_cmp(&mb)
                })
                .map(|(k, _)| k.clone())
            {
                if oldest_route != route {
                    self.routes.remove(&oldest_route);
                }
            }
        }
    }

    pub fn lookup_tab_candidates(
        &self,
        owner_user_id: &str,
        tab_id: i64,
        client_ids: &[String],
        now: f64,
    ) -> Vec<Value> {
        let owner = owner_user_id.trim();
        if !is_valid_positive_owner(owner) {
            return Vec::new();
        }
        let mut out = Vec::new();
        for cid in client_ids {
            let route = (owner.to_owned(), cid.trim().to_owned());
            if let Some(table) = self.routes.get(&route) {
                if let Some(row) = table.get(&tab_id) {
                    if !row.title.is_empty() && now - row.seen_at < ENTRY_TTL_SEC {
                        out.push(json!({
                            "tab_id": tab_id,
                            "title": row.title,
                            "url": row.url,
                        }));
                    }
                }
            }
        }
        out
    }

    pub fn lookup_work_tab_candidates(
        &self,
        owner_user_id: &str,
        client_tabs: &[(String, i64)],
        now: f64,
    ) -> Vec<Value> {
        let owner = owner_user_id.trim();
        if !is_valid_positive_owner(owner) {
            return Vec::new();
        }
        let mut out = Vec::new();
        for (cid, tab_id) in client_tabs {
            let route = (owner.to_owned(), cid.trim().to_owned());
            if let Some(table) = self.routes.get(&route) {
                if let Some(row) = table.get(tab_id) {
                    if !row.title.is_empty() && now - row.seen_at < ENTRY_TTL_SEC {
                        out.push(json!({
                            "tab_id": tab_id,
                            "title": row.title,
                            "url": row.url,
                        }));
                    }
                }
            }
        }
        out
    }

    pub fn replace_all(&mut self, entries: &[Value]) {
        self.routes.clear();
        for item in entries {
            let Some(m) = item.as_object() else { continue };
            let owner = val_to_str(m.get("owner")).trim().to_owned();
            let client = val_to_str(m.get("client_id")).trim().to_owned();
            if owner.is_empty() || client.is_empty() {
                continue;
            }
            let Some(tab_id) = m.get("tab_id").and_then(Value::as_i64) else {
                continue;
            };
            let title = match m.get("title") {
                Some(Value::String(s)) => s.clone(),
                _ => String::new(),
            };
            let url = match m.get("url") {
                Some(Value::String(s)) => s.clone(),
                _ => String::new(),
            };
            let seen_at = m.get("seen_at").and_then(Value::as_f64).unwrap_or(0.0);
            self.routes.entry((owner, client)).or_default().insert(
                tab_id,
                TabRow {
                    title,
                    url,
                    seen_at,
                },
            );
        }
    }

    pub fn reset(&mut self) {
        self.routes.clear();
    }
}
