//! Frame-bounded Turn projection paging planner and reassembler.

use std::collections::HashMap;

use serde_json::{json, Map, Value};

use crate::rpc::{RpcError, RpcResult};

const CONTRACT: &str = "tofu.turn-projection-page/v1";
const PAGED_SEQUENCE_MEMBERS: &[&str] = &["toolRounds", "segments", "apiRounds"];
const PAGED_TEXT_MEMBERS: &[&str] = &["content", "thinking"];

fn proto_err(msg: impl Into<String>) -> RpcError {
    RpcError::storage("database_protocol_error", msg)
}

fn encoded_bytes(v: &Value) -> usize {
    serde_json::to_string(v).map(|s| s.len()).unwrap_or(0)
}

fn encoded_str_body_bytes(s: &str) -> usize {
    serde_json::to_string(s)
        .map(|e| e.len().saturating_sub(2))
        .unwrap_or(0)
}

fn envelope(revision: &Value, page_bound: usize) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("contract".into(), Value::String(CONTRACT.into()));
    m.insert("stale".into(), Value::Bool(false));
    m.insert("projectionRevision".into(), revision.clone());
    m.insert("page".into(), json!(page_bound));
    m.insert("pageCount".into(), json!(page_bound));
    m
}

fn slice_opening_bytes(name: &str, start: usize, is_text: bool) -> usize {
    let mut inner = Map::new();
    inner.insert("start".into(), json!(start));
    if is_text {
        inner.insert("text".into(), Value::String(String::new()));
    } else {
        inner.insert("items".into(), Value::Array(Vec::new()));
    }
    let mut outer = Map::new();
    outer.insert(name.into(), Value::Object(inner));
    encoded_bytes(&Value::Object(outer)).saturating_sub(2)
}

struct Planner {
    max_frame: usize,
    page_bytes: usize,
    pages: Vec<Vec<(String, usize, usize)>>,
    slices: Vec<(String, usize, usize)>,
    used: usize,
    units: usize,
}

impl Planner {
    fn new(first_page_bytes: usize, page_bytes: usize, max_frame: usize) -> Self {
        Self {
            max_frame,
            page_bytes,
            pages: Vec::new(),
            slices: Vec::new(),
            used: first_page_bytes,
            units: 0,
        }
    }

    fn fits(&self, cost: usize) -> bool {
        self.used.saturating_add(cost) <= self.max_frame
    }

    fn must_close(&self) -> bool {
        self.units > 0 || self.pages.is_empty()
    }

    fn close(&mut self) {
        self.pages.push(std::mem::take(&mut self.slices));
        self.used = self.page_bytes;
        self.units = 0;
    }

    fn opening(&self, name: &str, start: usize, is_text: bool) -> usize {
        slice_opening_bytes(name, start, is_text) + usize::from(!self.slices.is_empty())
    }

    fn add_item(&mut self, name: &str, index: usize, item_bytes: usize) {
        let same_tail = self.slices.last().is_some_and(|s| s.0 == name);
        let mut cost = if same_tail {
            item_bytes + 1
        } else {
            self.opening(name, index, false) + item_bytes
        };
        if !self.fits(cost) && self.must_close() {
            self.close();
            cost = self.opening(name, index, false) + item_bytes;
        }
        if let Some(last) = self.slices.last_mut().filter(|s| s.0 == name) {
            last.2 = index + 1;
        } else {
            self.slices.push((name.to_owned(), index, index + 1));
        }
        self.used += cost;
        self.units += 1;
    }

    fn largest_fitting_end(chars: &[char], start: usize, budget: isize) -> usize {
        if budget <= 0 {
            return start;
        }
        let budget_u = budget as usize;
        let mut low = start;
        let mut high = chars.len().min(start.saturating_add(budget_u));
        let mut scratch = String::new();
        while low < high {
            let mid = (low + high).div_ceil(2);
            scratch.clear();
            scratch.extend(&chars[start..mid]);
            if encoded_str_body_bytes(&scratch) <= budget_u {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        low
    }

    fn add_text(&mut self, name: &str, text: &str) {
        let chars: Vec<char> = text.chars().collect();
        let mut start = 0usize;
        while start < chars.len() {
            let opening = self.opening(name, start, true);
            let budget = (self.max_frame as isize) - (self.used as isize) - (opening as isize);
            let mut end = Self::largest_fitting_end(&chars, start, budget);
            if end == start && self.must_close() {
                self.close();
                continue;
            }
            if end < start + 1 {
                end = start + 1;
            }
            let slice_str: String = chars[start..end].iter().collect();
            self.slices.push((name.to_owned(), start, end));
            self.used += opening + encoded_str_body_bytes(&slice_str);
            self.units += end - start;
            if end < chars.len() {
                self.close();
            }
            start = end;
        }
    }

    fn finish(mut self) -> Vec<Vec<(String, usize, usize)>> {
        self.pages.push(self.slices);
        self.pages
    }
}

pub fn op_page(payload: &Value) -> RpcResult<Value> {
    let Some(turn) = payload.get("turn").and_then(Value::as_object) else {
        return Err(RpcError::value("turn object is required"));
    };
    let page = payload.get("page").and_then(Value::as_u64).unwrap_or(0) as usize;
    let max_frame = payload
        .get("max_frame_payload_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(16 * 1024 * 1024) as usize;
    let revision = turn
        .get("projectionRevision")
        .ok_or_else(|| RpcError::value("turn projectionRevision is required"))?;

    let mut head = turn.clone();
    let mut members: Vec<(String, Value)> = Vec::new();
    if let Some(Value::Object(proj)) = turn.get("projection") {
        let mut head_proj = proj.clone();
        for &name in PAGED_SEQUENCE_MEMBERS {
            if head_proj.get(name).is_some_and(Value::is_array) {
                if let Some(v) = head_proj.shift_remove(name) {
                    members.push((name.to_owned(), v));
                }
            }
        }
        for &name in PAGED_TEXT_MEMBERS {
            if head_proj.get(name).is_some_and(Value::is_string) {
                if let Some(v) = head_proj.shift_remove(name) {
                    members.push((name.to_owned(), v));
                }
            }
        }
        head.insert("projection".into(), Value::Object(head_proj));
    }

    let mut lengths = Map::new();
    let mut total_units = 0usize;
    for (name, val) in &members {
        let len = match val {
            Value::Array(a) => a.len(),
            Value::String(s) => s.chars().count(),
            _ => 0,
        };
        lengths.insert(name.clone(), json!(len));
        total_units += len;
    }
    let page_bound = total_units + 1;
    let mut later = envelope(revision, page_bound);
    later.insert("members".into(), json!({}));
    let mut first = envelope(revision, page_bound);
    first.insert("turn".into(), Value::Object(head.clone()));
    first.insert("pagedMembers".into(), Value::Object(lengths.clone()));
    first.insert("members".into(), json!({}));

    let mut planner = Planner::new(
        encoded_bytes(&Value::Object(first)),
        encoded_bytes(&Value::Object(later)),
        max_frame,
    );
    for (name, val) in &members {
        match val {
            Value::String(s) => planner.add_text(name, s),
            Value::Array(items) => {
                for (idx, item) in items.iter().enumerate() {
                    planner.add_item(name, idx, encoded_bytes(item));
                }
            }
            _ => {}
        }
    }
    let pages = planner.finish();
    if page >= pages.len() {
        return Ok(Value::Null);
    }
    let mut val_map: HashMap<String, Value> = members.into_iter().collect();
    let mut response = envelope(revision, page);
    response.insert("pageCount".into(), json!(pages.len()));
    if page == 0 {
        response.insert("turn".into(), Value::Object(head));
        response.insert("pagedMembers".into(), Value::Object(lengths));
    }
    let mut mem_out = Map::new();
    for (name, start, end) in &pages[page] {
        if let Some(val) = val_map.get(name) {
            match val {
                Value::String(s) => {
                    let text: String = s.chars().skip(*start).take(end - start).collect();
                    mem_out.insert(name.clone(), json!({"start": start, "text": text}));
                }
                Value::Array(a) => {
                    mem_out.insert(
                        name.clone(),
                        json!({"start": start, "items": &a[*start..*end]}),
                    );
                }
                _ => {}
            }
        }
    }
    let _ = val_map.drain();
    response.insert("members".into(), Value::Object(mem_out));
    Ok(Value::Object(response))
}

pub fn op_check_page(payload: &Value) -> RpcResult<Value> {
    let page = payload.get("page").unwrap_or(&Value::Null);
    let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as i64;
    let Some(obj) = page.as_object() else {
        return Err(proto_err(format!(
            "Turn projection page {index} has another contract"
        )));
    };
    if obj.get("contract").and_then(Value::as_str) != Some(CONTRACT) {
        return Err(proto_err(format!(
            "Turn projection page {index} has another contract"
        )));
    }
    let count = obj.get("pageCount").and_then(Value::as_i64);
    if obj.get("stale") != Some(&Value::Bool(false))
        || obj.get("page").and_then(Value::as_i64) != Some(index)
        || !count.is_some_and(|c| c > index)
        || !obj.get("members").is_some_and(Value::is_object)
    {
        return Err(proto_err(format!(
            "Turn projection page {index} is not that page"
        )));
    }
    if index == 0
        && (!obj.get("turn").is_some_and(Value::is_object)
            || !obj.get("pagedMembers").is_some_and(Value::is_object))
    {
        return Err(proto_err("Turn projection page 0 carries no Turn head"));
    }
    Ok(json!({"ok": true}))
}

pub fn op_page_revisions(payload: &Value) -> RpcResult<Value> {
    let Some(head) = payload.get("head").and_then(Value::as_object) else {
        return Err(proto_err(
            "Turn projection page 0 has malformed page revisions",
        ));
    };
    let Some(revs_val) = head.get("pageRevisions") else {
        return Ok(Value::Null);
    };
    if revs_val.is_null() {
        return Ok(Value::Null);
    }
    let page_count = head.get("pageCount").and_then(Value::as_u64).unwrap_or(0) as usize;
    let Some(revs) = revs_val.as_array() else {
        return Err(proto_err(
            "Turn projection page 0 has malformed page revisions",
        ));
    };
    if revs.len() != page_count || revs.iter().any(|v| v.as_i64().is_none()) {
        return Err(proto_err(
            "Turn projection page 0 has malformed page revisions",
        ));
    }
    if head.get("pageRevision") != revs.first() {
        return Err(proto_err(
            "Turn projection page 0 has malformed page revisions",
        ));
    }
    Ok(revs_val.clone())
}

pub fn op_reassemble(payload: &Value) -> RpcResult<Value> {
    let Some(pages) = payload.get("pages").and_then(Value::as_array) else {
        return Err(proto_err("Turn projection pages are required"));
    };
    let Some(head) = pages.first().and_then(Value::as_object) else {
        return Err(proto_err("Turn projection page 0 carries no Turn head"));
    };
    let Some(lengths_obj) = head.get("pagedMembers").and_then(Value::as_object) else {
        return Err(proto_err("Turn projection page 0 carries no Turn head"));
    };

    let mut expected_lengths: HashMap<String, usize> = HashMap::new();
    let mut seq_pieces: HashMap<String, Vec<Value>> = HashMap::new();
    let mut text_pieces: HashMap<String, String> = HashMap::new();
    let mut filled: HashMap<String, usize> = HashMap::new();

    for (name, len_val) in lengths_obj {
        let is_seq = PAGED_SEQUENCE_MEMBERS.contains(&name.as_str());
        let is_txt = PAGED_TEXT_MEMBERS.contains(&name.as_str());
        let Some(len_i) = len_val.as_i64() else {
            return Err(proto_err(format!(
                "Turn projection page 0 names no paged member '{name}'"
            )));
        };
        if (!is_seq && !is_txt) || len_i < 0 {
            return Err(proto_err(format!(
                "Turn projection page 0 names no paged member '{name}'"
            )));
        }
        expected_lengths.insert(name.clone(), len_i as usize);
        filled.insert(name.clone(), 0);
        if is_txt {
            text_pieces.insert(name.clone(), String::new());
        } else {
            seq_pieces.insert(name.clone(), Vec::new());
        }
    }

    for page_val in pages {
        let Some(page) = page_val.as_object() else {
            return Err(proto_err("Turn projection page is malformed"));
        };
        let pnum = page.get("page").and_then(Value::as_i64).unwrap_or(0);
        let Some(members) = page.get("members").and_then(Value::as_object) else {
            return Err(proto_err(format!(
                "Turn projection page {pnum} is not that page"
            )));
        };
        for (name, piece_val) in members {
            let is_txt = PAGED_TEXT_MEMBERS.contains(&name.as_str());
            let Some(&cur_filled) = filled.get(name) else {
                return Err(proto_err(format!(
                    "Turn projection page {pnum} does not continue '{name}'"
                )));
            };
            let Some(piece) = piece_val.as_object() else {
                return Err(proto_err(format!(
                    "Turn projection page {pnum} does not continue '{name}'"
                )));
            };
            if piece.get("start").and_then(Value::as_u64) != Some(cur_filled as u64) {
                return Err(proto_err(format!(
                    "Turn projection page {pnum} does not continue '{name}'"
                )));
            }
            if is_txt {
                let Some(t) = piece.get("text").and_then(Value::as_str) else {
                    return Err(proto_err(format!(
                        "Turn projection page {pnum} does not continue '{name}'"
                    )));
                };
                text_pieces.get_mut(name).unwrap().push_str(t);
                *filled.get_mut(name).unwrap() += t.chars().count();
            } else {
                let Some(items) = piece.get("items").and_then(Value::as_array) else {
                    return Err(proto_err(format!(
                        "Turn projection page {pnum} does not continue '{name}'"
                    )));
                };
                seq_pieces
                    .get_mut(name)
                    .unwrap()
                    .extend(items.iter().cloned());
                *filled.get_mut(name).unwrap() += items.len();
            }
        }
    }

    if filled != expected_lengths {
        return Err(proto_err(
            "Turn projection pages do not cover every paged member",
        ));
    }

    let Some(head_turn) = head.get("turn").and_then(Value::as_object) else {
        return Err(proto_err("Turn projection page 0 carries no Turn head"));
    };
    let mut turn = head_turn.clone();
    if expected_lengths.is_empty() {
        return Ok(Value::Object(turn));
    }
    let Some(Value::Object(proj)) = turn.get("projection") else {
        return Err(proto_err(
            "Turn projection page 0 keeps a paged member in its head",
        ));
    };
    for name in expected_lengths.keys() {
        if proj.contains_key(name) {
            return Err(proto_err(
                "Turn projection page 0 keeps a paged member in its head",
            ));
        }
    }
    let mut merged_proj = proj.clone();
    for (name, _) in lengths_obj {
        if let Some(txt) = text_pieces.remove(name) {
            merged_proj.insert(name.clone(), Value::String(txt));
        } else if let Some(items) = seq_pieces.remove(name) {
            merged_proj.insert(name.clone(), Value::Array(items));
        }
    }
    turn.insert("projection".into(), Value::Object(merged_proj));
    Ok(Value::Object(turn))
}
