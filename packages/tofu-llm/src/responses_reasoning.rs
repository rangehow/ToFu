//! Readable Responses reasoning reconciliation (`lib/llm/responses_outbound/_reasoning.py`).

use std::collections::{BTreeMap, HashMap};

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::sse_framer::MAX_SSE_EVENT_BYTES;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Channel {
    Summary = 0,
    Content = 1,
}

impl Channel {
    fn from_name(name: &str) -> Self {
        if name == "content" {
            Self::Content
        } else {
            Self::Summary
        }
    }
}

struct Part {
    chars: usize,
    digest: Sha256,
    pending: Vec<String>,
    closed: bool,
    started: bool,
    emitted_order: Option<usize>,
}

impl Part {
    fn new() -> Self {
        Self {
            chars: 0,
            digest: Sha256::new(),
            pending: Vec::new(),
            closed: false,
            started: false,
            emitted_order: None,
        }
    }
}

struct Item {
    output_index: Option<usize>,
    item_id: Option<String>,
    implicit: bool,
    closed: bool,
    parts: BTreeMap<(Channel, usize), Part>,
    current_parts: HashMap<Channel, usize>,
}

impl Item {
    fn new(implicit: bool) -> Self {
        Self {
            output_index: None,
            item_id: None,
            implicit,
            closed: false,
            parts: BTreeMap::new(),
            current_parts: HashMap::new(),
        }
    }
}

pub struct ReasoningSummaryReconciler {
    max_index: usize,
    max_id_chars: usize,
    items: Vec<Item>,
    by_index: HashMap<usize, usize>,
    by_id: HashMap<String, Vec<usize>>,
    current_item: Option<usize>,
    part_count: usize,
    pending_bytes: usize,
    emitted_part_count: usize,
    last_emitted: Option<(usize, (Channel, usize))>,
}

impl ReasoningSummaryReconciler {
    pub fn new(max_output_index: usize, max_item_id_chars: usize) -> Self {
        Self {
            max_index: max_output_index,
            max_id_chars: max_item_id_chars,
            items: Vec::new(),
            by_index: HashMap::new(),
            by_id: HashMap::new(),
            current_item: None,
            part_count: 0,
            pending_bytes: 0,
            emitted_part_count: 0,
            last_emitted: None,
        }
    }

    fn parse_index(
        &self,
        value: Option<&Value>,
        field_name: &str,
    ) -> Result<Option<usize>, String> {
        let Some(v) = value else {
            return Ok(None);
        };
        if v.is_null() {
            return Ok(None);
        }
        if v.is_boolean() {
            return Err(format!(
                "reasoning {field_name} must be a bounded integer or null"
            ));
        }
        let Some(n) = v.as_i64() else {
            return Err(format!(
                "reasoning {field_name} must be a bounded integer or null"
            ));
        };
        if n < 0 || (n as usize) > self.max_index {
            return Err(format!(
                "reasoning {field_name} must be a bounded integer or null"
            ));
        }
        Ok(Some(n as usize))
    }

    fn parse_identity(&self, value: Option<&Value>) -> Result<Option<String>, String> {
        let Some(v) = value else {
            return Ok(None);
        };
        if v.is_null() {
            return Ok(None);
        }
        let Some(s) = v.as_str() else {
            return Err("reasoning item_id must be bounded text or null".to_owned());
        };
        if s.is_empty() {
            return Ok(None);
        }
        if s.chars().count() > self.max_id_chars {
            return Err("reasoning item_id must be bounded text or null".to_owned());
        }
        Ok(Some(s.to_owned()))
    }

    fn parse_text(value: Option<&Value>) -> Result<Option<String>, String> {
        match value {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            _ => Err("reasoning text must be text or null".to_owned()),
        }
    }

    fn bind(
        &mut self,
        item_slot: usize,
        item_id: Option<&str>,
        index: Option<usize>,
    ) -> Result<usize, String> {
        if let Some(idx) = index {
            if let Some(existing) = self.items[item_slot].output_index {
                if existing != idx {
                    return Err("reasoning output_index changed its identity".to_owned());
                }
            }
            self.items[item_slot].output_index = Some(idx);
            self.by_index.insert(idx, item_slot);
        }
        if let Some(iid) = item_id {
            if let Some(ref existing) = self.items[item_slot].item_id {
                if existing != iid {
                    return Err(
                        "reasoning item_id and output_index identify different items".to_owned(),
                    );
                }
            } else {
                self.items[item_slot].item_id = Some(iid.to_owned());
                self.by_id
                    .entry(iid.to_owned())
                    .or_default()
                    .push(item_slot);
            }
        }
        Ok(item_slot)
    }

    fn new_item(&mut self, implicit: bool) -> Result<usize, String> {
        if self.items.len() > self.max_index {
            return Err("reasoning item state exceeds the response-position bound".to_owned());
        }
        let slot = self.items.len();
        self.items.push(Item::new(implicit));
        Ok(slot)
    }

    fn resolve_item(
        &mut self,
        output_index_val: Option<&Value>,
        item_id_val: Option<&Value>,
        source: &str,
    ) -> Result<usize, String> {
        let index = self.parse_index(output_index_val, "output_index")?;
        let item_id = self.parse_identity(item_id_val)?;
        let candidates: Vec<usize> = item_id
            .as_deref()
            .and_then(|id| self.by_id.get(id))
            .cloned()
            .unwrap_or_default();
        let indexed = index.and_then(|i| self.by_index.get(&i).copied());
        let lifecycle = matches!(source, "added" | "item_done" | "terminal");

        if let Some(idx_slot) = indexed {
            if let Some(ref iid) = item_id {
                if let Some(ref existing_id) = self.items[idx_slot].item_id {
                    if existing_id != iid {
                        return Err(
                            "reasoning item_id and output_index identify different items"
                                .to_owned(),
                        );
                    }
                } else if !candidates.is_empty() && !candidates.contains(&idx_slot) && !lifecycle {
                    return Err(
                        "reasoning routing identities resolve to different items".to_owned()
                    );
                }
            }
            return self.bind(idx_slot, item_id.as_deref(), index);
        }

        if !candidates.is_empty() {
            if index.is_none() {
                if candidates.len() != 1 {
                    return Err("ambiguous reasoning item_id; output_index is required".to_owned());
                }
                return Ok(candidates[0]);
            }
            let unindexed: Vec<usize> = candidates
                .iter()
                .copied()
                .filter(|&s| self.items[s].output_index.is_none())
                .collect();
            if unindexed.len() == 1 {
                return self.bind(unindexed[0], item_id.as_deref(), index);
            }
            if !lifecycle {
                return Err(
                    "reasoning item_id and output_index resolve to different identities".to_owned(),
                );
            }
        } else {
            let unbound: Vec<usize> = (0..self.items.len())
                .filter(|&s| {
                    self.items[s].output_index.is_none()
                        && (item_id.is_none() || self.items[s].item_id.is_none())
                })
                .collect();
            if source == "terminal" && !unbound.is_empty() {
                return self.bind(unbound[0], item_id.as_deref(), index);
            }
            let compatible: Vec<usize> = (0..self.items.len())
                .filter(|&s| {
                    let it = &self.items[s];
                    !it.closed
                        && it.implicit
                        && (index.is_none()
                            || it.output_index.is_none()
                            || it.output_index == index)
                        && (item_id.is_none() || it.item_id.is_none() || it.item_id == item_id)
                })
                .collect();
            if compatible.len() == 1 && (index.is_some() || item_id.is_some()) {
                return self.bind(compatible[0], item_id.as_deref(), index);
            }
        }

        if index.is_none() && item_id.is_none() && source != "terminal" {
            if let Some(cur) = self.current_item {
                if (!matches!(source, "added" | "item_done") || !self.items[cur].closed)
                    && (source != "added" || self.items[cur].implicit)
                {
                    return Ok(cur);
                }
            }
        }

        let slot = self.new_item(!lifecycle)?;
        let bound = self.bind(slot, item_id.as_deref(), index)?;
        if self.current_item.is_none() || source != "terminal" {
            self.current_item = Some(bound);
        }
        Ok(bound)
    }

    fn ordered_item_slots(&self) -> Vec<usize> {
        let mut slots: Vec<usize> = (0..self.items.len()).collect();
        if self.items.iter().all(|it| it.output_index.is_some()) {
            slots.sort_by_key(|&s| self.items[s].output_index.unwrap());
        }
        slots
    }

    fn validate_emitted_order(&self) -> Result<(), String> {
        let mut indexed: Vec<(usize, usize)> = self
            .by_index
            .iter()
            .map(|(&out_idx, &slot)| (out_idx, slot))
            .collect();
        indexed.sort_by_key(|&(out_idx, _)| out_idx);
        let indexed_slots: Vec<usize> = indexed.into_iter().map(|(_, s)| s).collect();

        for view in [self.ordered_item_slots(), indexed_slots] {
            let mut previous: isize = -1;
            for slot in view {
                for part in self.items[slot].parts.values() {
                    if let Some(order) = part.emitted_order {
                        if (order as isize) <= previous {
                            return Err(
                                "reasoning terminal order contradicts the emitted paragraph prefix"
                                    .to_owned(),
                            );
                        }
                        previous = order as isize;
                    }
                }
            }
        }
        Ok(())
    }

    fn ensure_part(&mut self, slot: usize, channel: Channel, index: usize) -> Result<(), String> {
        for prec in 0..=index {
            let key = (channel, prec);
            if !self.items[slot].parts.contains_key(&key) {
                if self.part_count > self.max_index {
                    return Err(
                        "reasoning part state exceeds the response-position bound".to_owned()
                    );
                }
                self.items[slot].parts.insert(key, Part::new());
                self.part_count += 1;
            }
        }
        Ok(())
    }

    fn resolve_part(
        &mut self,
        slot: usize,
        event: &Map<String, Value>,
        channel: Channel,
        added: bool,
    ) -> Result<(Channel, usize), String> {
        let field_name = if channel == Channel::Summary {
            "summary_index"
        } else {
            "content_index"
        };
        let mut idx = self.parse_index(event.get(field_name), field_name)?;
        if idx.is_none() {
            let cur_idx = self.items[slot]
                .current_parts
                .get(&channel)
                .copied()
                .unwrap_or(0);
            let mut chosen = cur_idx;
            let bump = self.items[slot]
                .parts
                .get(&(channel, cur_idx))
                .is_some_and(|p| added && (p.started || p.chars > 0 || p.closed));
            if bump {
                if let Some(p) = self.items[slot].parts.get_mut(&(channel, cur_idx)) {
                    p.closed = true;
                }
                chosen += 1;
                if chosen > self.max_index {
                    return Err(format!(
                        "reasoning {field_name} must be a bounded integer or null"
                    ));
                }
            }
            idx = Some(chosen);
        }
        let index = idx.unwrap();
        self.ensure_part(slot, channel, index)?;
        self.items[slot].current_parts.insert(channel, index);
        if added {
            if let Some(p) = self.items[slot].parts.get_mut(&(channel, index)) {
                p.started = true;
            }
        }
        Ok((channel, index))
    }

    fn can_emit(&self, target_slot: usize, target_key: (Channel, usize)) -> bool {
        for slot in self.ordered_item_slots() {
            for (&key, part) in &self.items[slot].parts {
                if slot == target_slot && key == target_key {
                    return true;
                }
                if !part.closed {
                    return false;
                }
            }
            if !self.items[slot].closed {
                return false;
            }
        }
        false
    }

    fn append(&mut self, slot: usize, key: (Channel, usize), text: &str) -> Result<(), String> {
        if text.is_empty() {
            return Ok(());
        }
        if let Some((last_slot, last_key)) = self.last_emitted {
            let ordered = self.ordered_item_slots();
            let pos_cur = ordered
                .iter()
                .position(|&s| s == slot)
                .unwrap_or(usize::MAX);
            let pos_last = ordered
                .iter()
                .position(|&s| s == last_slot)
                .unwrap_or(usize::MAX);
            if pos_cur < pos_last || (slot == last_slot && key < last_key) {
                return Err(
                    "reasoning snapshot extends a prefix before an already emitted paragraph"
                        .to_owned(),
                );
            }
        }
        if let Some(my_idx) = self.items[slot].output_index {
            let earlier_than_emitted = self.by_index.iter().any(|(&other_idx, &other_slot)| {
                other_idx > my_idx
                    && self.items[other_slot]
                        .parts
                        .values()
                        .any(|p| p.emitted_order.is_some())
            });
            if earlier_than_emitted {
                return Err(
                    "reasoning snapshot inserts text before an emitted indexed paragraph prefix"
                        .to_owned(),
                );
            }
        }
        let encoded = text.as_bytes();
        if self.pending_bytes + encoded.len() > MAX_SSE_EVENT_BYTES && !self.can_emit(slot, key) {
            return Err("reasoning pending text exceeds the SSE byte bound".to_owned());
        }
        let part = self.items[slot].parts.get_mut(&key).unwrap();
        part.chars += text.chars().count();
        part.digest.update(encoded);
        part.pending.push(text.to_owned());
        self.pending_bytes += encoded.len();
        Ok(())
    }

    fn complete(
        &mut self,
        slot: usize,
        key: (Channel, usize),
        text: Option<&str>,
    ) -> Result<(), String> {
        let Some(full) = text else {
            return Ok(());
        };
        let (part_chars, expected_digest) = {
            let part = self.items[slot].parts.get(&key).unwrap();
            (part.chars, part.digest.clone().finalize())
        };
        let mut char_iter = full.char_indices();
        let split_byte = if part_chars == 0 {
            0
        } else {
            match char_iter.nth(part_chars - 1) {
                Some((i, ch)) => i + ch.len_utf8(),
                None => {
                    return Err(
                        "reasoning snapshot contradicts its streamed text prefix".to_owned()
                    );
                }
            }
        };
        let prefix = &full[..split_byte];
        if Sha256::digest(prefix.as_bytes()) != expected_digest {
            return Err("reasoning snapshot contradicts its streamed text prefix".to_owned());
        }
        let suffix = &full[split_byte..];
        self.append(slot, key, suffix)
    }

    fn drain(&mut self) -> Vec<String> {
        let mut emitted = Vec::new();
        let ordered = self.ordered_item_slots();
        for slot in ordered {
            let keys: Vec<(Channel, usize)> = self.items[slot].parts.keys().copied().collect();
            for key in keys {
                let (has_pending, closed) = {
                    let p = &self.items[slot].parts[&key];
                    (!p.pending.is_empty(), p.closed)
                };
                if has_pending {
                    if self.last_emitted.is_some() && self.last_emitted != Some((slot, key)) {
                        emitted.push("\n\n".to_owned());
                    }
                    let text = {
                        let p = self.items[slot].parts.get_mut(&key).unwrap();
                        let joined = p.pending.concat();
                        p.pending.clear();
                        if p.emitted_order.is_none() {
                            p.emitted_order = Some(self.emitted_part_count);
                            self.emitted_part_count += 1;
                        }
                        joined
                    };
                    self.pending_bytes = self.pending_bytes.saturating_sub(text.len());
                    emitted.push(text);
                    self.last_emitted = Some((slot, key));
                }
                if !closed {
                    return emitted;
                }
            }
            if !self.items[slot].closed {
                return emitted;
            }
        }
        emitted
    }

    fn finish_event(&mut self) -> Result<Vec<String>, String> {
        self.validate_emitted_order()?;
        let emitted = self.drain();
        self.validate_emitted_order()?;
        if self.pending_bytes > MAX_SSE_EVENT_BYTES {
            return Err("reasoning pending text exceeds the SSE byte bound".to_owned());
        }
        Ok(emitted)
    }

    pub fn event(&mut self, event: &Map<String, Value>) -> Result<Vec<String>, String> {
        let event_type = event
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing event type".to_owned())?;
        let channel = if event_type.starts_with("response.reasoning_text.") {
            Channel::Content
        } else {
            Channel::Summary
        };
        let slot = self.resolve_item(event.get("output_index"), event.get("item_id"), "event")?;
        let is_part = event_type.starts_with("response.reasoning_summary_part.");
        let added = is_part && event_type.ends_with(".added");
        let key = self.resolve_part(slot, event, channel, added)?;

        if is_part {
            if let Some(snapshot) = event.get("part") {
                let Some(sobj) = snapshot.as_object() else {
                    return Err("reasoning summary part must be an object".to_owned());
                };
                let text = Self::parse_text(sobj.get("text"))?;
                if !added || text.as_deref().is_some_and(|s| !s.is_empty()) {
                    self.complete(slot, key, text.as_deref())?;
                }
            }
        } else if event_type.ends_with(".delta") {
            let text = Self::parse_text(event.get("delta"))?;
            self.append(slot, key, text.as_deref().unwrap_or(""))?;
        } else {
            let text = Self::parse_text(event.get("text"))?;
            self.complete(slot, key, text.as_deref())?;
        }

        if event_type.ends_with(".done") {
            if let Some(p) = self.items[slot].parts.get_mut(&key) {
                p.closed = true;
            }
        }
        self.finish_event()
    }

    #[allow(clippy::type_complexity)]
    fn snapshot_parts(
        &self,
        item: &Map<String, Value>,
    ) -> Result<Vec<(Channel, Vec<Option<String>>)>, String> {
        let mut snapshots = Vec::new();
        for ch_name in ["summary", "content"] {
            let Some(parts_val) = item.get(ch_name) else {
                continue;
            };
            if parts_val.is_null() {
                continue;
            }
            let Some(parts) = parts_val.as_array() else {
                return Err(format!("reasoning {ch_name} must be an array or null"));
            };
            if parts.len() > self.max_index + 1 {
                return Err(
                    "reasoning snapshot parts exceed the response-position bound".to_owned(),
                );
            }
            let mut texts = Vec::with_capacity(parts.len());
            for part in parts {
                let Some(pobj) = part.as_object() else {
                    return Err("reasoning snapshot part must be an object".to_owned());
                };
                texts.push(Self::parse_text(pobj.get("text"))?);
            }
            snapshots.push((Channel::from_name(ch_name), texts));
        }
        Ok(snapshots)
    }

    fn apply_snapshot(
        &mut self,
        slot: usize,
        snapshots: &[(Channel, Vec<Option<String>>)],
        done: bool,
    ) -> Result<(), String> {
        for (channel, texts) in snapshots {
            if !texts.is_empty() && texts.iter().all(Option::is_some) {
                let omitted = self.items[slot]
                    .parts
                    .iter()
                    .any(|(&(ch, idx), p)| ch == *channel && idx >= texts.len() && p.chars > 0);
                if omitted {
                    return Err("reasoning snapshot omitted a streamed part prefix".to_owned());
                }
            }
            for (index, text_opt) in texts.iter().enumerate() {
                let key = (*channel, index);
                self.ensure_part(slot, *channel, index)?;
                if done || text_opt.as_deref().is_some_and(|s| !s.is_empty()) {
                    self.complete(slot, key, text_opt.as_deref())?;
                }
                if done {
                    if let Some(p) = self.items[slot].parts.get_mut(&key) {
                        p.closed = true;
                    }
                }
            }
        }
        if done {
            self.items[slot].closed = true;
            for p in self.items[slot].parts.values_mut() {
                p.closed = true;
            }
        }
        Ok(())
    }

    pub fn item(
        &mut self,
        item: &Map<String, Value>,
        output_index: Option<&Value>,
        added: bool,
    ) -> Result<Vec<String>, String> {
        let snapshots = self.snapshot_parts(item)?;
        let slot = self.resolve_item(
            output_index,
            item.get("id"),
            if added { "added" } else { "item_done" },
        )?;
        if added {
            self.items[slot].implicit = false;
            self.current_item = Some(slot);
        }
        self.apply_snapshot(slot, &snapshots, !added)?;
        self.finish_event()
    }

    pub fn terminal(&mut self, output: &[Value]) -> Result<Vec<String>, String> {
        let mut parsed = Vec::new();
        for (index, item_val) in output.iter().enumerate() {
            let Some(item) = item_val.as_object() else {
                continue;
            };
            if item.get("type").and_then(Value::as_str) != Some("reasoning") {
                continue;
            }
            let parts = self.snapshot_parts(item)?;
            parsed.push((index, item.get("id").cloned(), parts));
        }
        for (index, id_opt, parts) in parsed {
            let idx_val = Value::Number((index as u64).into());
            let slot = self.resolve_item(Some(&idx_val), id_opt.as_ref(), "terminal")?;
            self.apply_snapshot(slot, &parts, true)?;
        }
        for it in &mut self.items {
            it.closed = true;
            for p in it.parts.values_mut() {
                p.closed = true;
            }
        }
        self.finish_event()
    }
}
