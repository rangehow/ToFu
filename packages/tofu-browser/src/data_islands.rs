//! Embedded page data islands: fixed page script, React Flight stream parser,
//! island deduplication, and coverage/shape reporting (`lib/browser/data_islands.py`).

use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;

use crate::content::{
    clean_text, WorkBudget, CLEAN_MAX_DEPTH, HYDRATED_STATE_MAX_SOURCES, SOURCE_TEXT_MAX_CHARS,
    WORK_BUDGET_CHARS,
};
use crate::content_contract::ReadTarget;
use crate::network_evidence::{infer_shape, render_shape};
use crate::url_util::{
    canonical_json_compact, char_len, char_slice, collapse_ws, py_json_dumps, unquote_lossy,
    PyUrlSplit,
};

const NAME_MAX_CHARS: usize = 512;

static ROW_START_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([A-Z]?)([0-9a-f]*):").expect("row start regex"));
static TEXT_ROW_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^T([0-9a-fA-F]+),").expect("text row regex"));
static REFERENCE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\$([0-9a-f]+)$").expect("ref regex"));
static LAZY_REFERENCE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^@([0-9a-f]+)$").expect("lazy ref regex"));

const PAGE_SCRIPT_TEMPLATE: &str = r#"(() => {
  const bounds = __BOUNDS__;
  const jsonType = /^(?:application\/json|[\w!#$&^.+-]+\/[\w!#$&^.+-]*\+json)$/;
  const scriptType = /^(?:|module|(?:text|application)\/(?:x-)?(?:java|ecma)script)$/;
  const pushCall = /^\s*(?:self|window|globalThis)\.([A-Za-z_$][\w$]*)\.push\(([\s\S]*)\)\s*;?\s*$/;
  const assignment = /(?:^|[;{}\n])\s*(?:window|self|globalThis)\s*(?:\.\s*([A-Za-z_$][\w$]*)|\[\s*(["'])([^"'\\\n]+)\2\s*\])\s*=(?![=>])/g;
  const ownData = (name) => {
    try {
      const descriptor = Object.getOwnPropertyDescriptor(window, name);
      return descriptor && 'value' in descriptor ? descriptor : null;
    } catch (_error) {
      return null;
    }
  };
  const isChunk = (entry) => Array.isArray(entry) && Number.isInteger(entry[0])
    && typeof entry[1] === 'string';
  const isHost = (value) => {
    try {
      return value === window || value.window === value || value instanceof Node
        || (typeof value.nodeType === 'number' && typeof value.nodeName === 'string')
        || value instanceof ArrayBuffer || ArrayBuffer.isView(value);
    } catch (_error) {
      return true;
    }
  };
  // Vue 3 isRef() is an own __v_isRef === true; ref() and shallowRef() keep
  // the raw value in own _rawValue (_value is its reactive proxy and dep its
  // subscriber graph), so such a ref is read as that raw value.
  const unref = (value) => {
    if (value === null || typeof value !== 'object') return value;
    const marker = Object.getOwnPropertyDescriptor(value, '__v_isRef');
    const raw = marker && marker.value === true
      ? Object.getOwnPropertyDescriptor(value, '_rawValue') : undefined;
    return raw && 'value' in raw ? raw.value : value;
  };
  // Plain data: arrays and objects whose prototype is Object.prototype or null
  // (a Proxy reports its target's); a Date is data as its ISO text.
  const isData = (value) => {
    if (Array.isArray(value) || value instanceof Date) return true;
    const prototype = Object.getPrototypeOf(value);
    return prototype === Object.prototype || prototype === null;
  };
  // Depth-first in key order through plain data, from any object. A class
  // instance (framework runtime state, Map/Set, components, ...) waits until
  // the island's plain data is projected; deferred instances then fill their
  // places tier by tier with the budget the data left.
  const project = (root, limit) => {
    let remaining = limit;
    let truncated = false;
    let tier = 0;
    let deferred = [];
    const visited = new Set();
    const reserved = new Set();
    // Only a cut of plain data truncates the island; runtime objects are
    // projected best-effort.
    const cut = () => {
      truncated = truncated || tier === 0;
    };
    // The collector cuts every value deeper than maxDepth, scalars included.
    const visit = (value, depth) => {
      const type = value === null ? 'null' : typeof value;
      if (type === 'object' ? visited.has(value) || isHost(value)
        : !['null', 'boolean', 'number', 'string'].includes(type)) return undefined;
      if (depth > bounds.maxDepth) {
        cut();
        return undefined;
      }
      if (type === 'string') {
        const text = value.slice(0, Math.max(0, remaining));
        if (text.length < value.length) cut();
        remaining -= text.length + 2;
        return text;
      }
      if (type !== 'object') {
        remaining -= String(value).length;
        return type === 'number' && !Number.isFinite(value) ? null : value;
      }
      try {
        if (value instanceof Date) {
          const iso = value.toISOString();
          remaining -= iso.length + 2;
          return iso;
        }
        visited.add(value);
        const array = Array.isArray(value);
        const keys = array ? null : Object.keys(value);
        const count = array ? value.length : keys.length;
        const out = array ? [] : {};
        remaining -= 2;
        for (let index = 0; index < count; index += 1) {
          if (remaining <= 0) {
            cut();
            break;
          }
          const key = array ? index : keys[index];
          // Every array slot costs its separator, so holes cannot spin unbounded.
          if (array) remaining -= 1;
          let child;
          let later;
          try {
            child = unref(value[key]);
            later = child !== null && typeof child === 'object' && !isData(child);
          } catch (_error) {
            continue;
          }
          if (later) {
            if (visited.has(child) || isHost(child)) continue;
            if (array) {
              reserved.add(out);
              out.push(undefined);
            }
            deferred.push({holder: out, key: array ? out.length - 1 : key, value: child,
              depth: depth + 1});
            continue;
          }
          const projected = visit(child, depth + 1);
          if (projected === undefined) continue;
          if (array) {
            out.push(projected);
          } else {
            out[key] = projected;
            remaining -= String(key).length + 4;
          }
        }
        return out;
      } catch (_error) {
        return undefined;
      }
    };
    let value;
    try {
      value = visit(unref(root), 0);
    } catch (_error) {
      value = undefined;
    }
    while (deferred.length > 0 && remaining > 0) {
      const batch = deferred;
      deferred = [];
      tier += 1;
      for (const entry of batch) {
        if (remaining <= 0) break;
        const projected = visit(entry.value, entry.depth);
        if (projected === undefined) continue;
        entry.holder[entry.key] = projected;
        if (typeof entry.key !== 'number') remaining -= String(entry.key).length + 4;
      }
    }
    for (const array of reserved) {
      let kept = 0;
      for (let index = 0; index < array.length; index += 1) {
        if (array[index] !== undefined) {
          array[kept] = array[index];
          kept += 1;
        }
      }
      array.length = kept;
    }
    return {value, truncated, used: Math.min(limit, limit - remaining)};
  };
  const json = [];
  const streams = new Map();
  const assigned = new Map();
  Array.from(document.scripts).forEach((script, position) => {
    if (script.hasAttribute('src')) return;
    const type = (script.getAttribute('type') || '').split(';')[0].trim().toLowerCase();
    const text = script.textContent || '';
    if (jsonType.test(type)) {
      if (text.trim()) {
        json.push({kind: 'json', name: script.id || type, type, text, position,
          first: type === 'application/ld+json'});
      }
      return;
    }
    if (!scriptType.test(type)) return;
    const push = pushCall.exec(text);
    if (push) {
      const stream = streams.get(push[1]) || {name: push[1], position, markup: []};
      streams.set(push[1], stream);
      let entry = null;
      try {
        entry = JSON.parse(push[2]);
      } catch (_error) {
        stream.markup.push(null);
        return;
      }
      if (isChunk(entry)) stream.markup.push(entry[1]);
      return;
    }
    assignment.lastIndex = 0;
    for (let match = assignment.exec(text); match; match = assignment.exec(text)) {
      const name = match[1] || match[3];
      if (!assigned.has(name)) assigned.set(name, position);
    }
  });
  let world = 'page';
  try {
    if (typeof chrome === 'object' && chrome && chrome.runtime && chrome.runtime.id) {
      world = 'isolated';
    }
  } catch (_error) {
    world = 'page';
  }
  const candidates = json.slice();
  for (const stream of streams.values()) {
    const own = ownData(stream.name);
    const live = [];
    if (own && Array.isArray(own.value)) {
      for (const entry of own.value) {
        if (isChunk(entry)) live.push(entry[1]);
      }
    }
    // The live array is complete only when it accounts for every push in
    // the markup; runtimes that replace push() keep just a prefix of it.
    const aligned = live.length > 0 && stream.markup.every((chunk, index) =>
      chunk === null || index >= live.length || chunk === live[index]);
    let chunks = stream.markup;
    let origin = 'markup';
    if (aligned && live.length >= stream.markup.length) {
      chunks = live;
      origin = 'live';
    } else if (aligned) {
      chunks = stream.markup.map((chunk, index) =>
        chunk === null && index < live.length ? live[index] : chunk);
    }
    const present = chunks.filter((chunk) => chunk !== null);
    if (present.length) {
      candidates.push({kind: 'flight', name: stream.name, position: stream.position,
        first: false, chunks: present, origin, missing: chunks.length - present.length});
    }
  }
  for (const [name, position] of assigned) {
    if (streams.has(name)) continue;
    const own = ownData(name);
    const value = own ? own.value : null;
    if (typeof value === 'string' || (value && typeof value === 'object' && !isHost(value))) {
      candidates.push({kind: 'global', name, position, first: false, value});
    }
  }
  candidates.sort((a, b) => (b.first - a.first) || (a.position - b.position));
  let remaining = bounds.maxTotalChars;
  const islands = candidates.slice(0, bounds.maxSources).map((candidate) => {
    // A flight stream is a sequence of independent rows; the server bounds
    // each row, so the stream itself is bounded only by the total.
    const limit = Math.max(0, candidate.kind === 'flight' ? remaining
      : Math.min(bounds.maxSourceChars, remaining));
    const island = {kind: candidate.kind, name: String(candidate.name).slice(0, bounds.maxName)};
    if (candidate.kind === 'json') {
      island.type = candidate.type;
      island.text = candidate.text.slice(0, limit);
      island.length = candidate.text.length;
      island.truncated = island.text.length < candidate.text.length;
      remaining -= island.text.length;
    } else if (candidate.kind === 'flight') {
      island.origin = candidate.origin;
      island.missing = candidate.missing;
      island.chunks = [];
      island.length = 0;
      let used = 0;
      for (const chunk of candidate.chunks) {
        island.length += chunk.length;
        const piece = chunk.slice(0, limit - used);
        used += piece.length;
        if (piece) island.chunks.push(piece);
      }
      island.truncated = used < island.length;
      remaining -= used;
    } else {
      const projected = project(candidate.value, limit);
      island.value = projected.value;
      island.truncated = projected.truncated;
      remaining -= projected.used;
    }
    return island;
  });
  return {url: location.href, title: document.title, world, total: candidates.length, islands};
})()"#;

pub fn data_islands_script() -> String {
    let bounds = py_json_dumps(&json!({
        "maxSources": HYDRATED_STATE_MAX_SOURCES,
        "maxSourceChars": SOURCE_TEXT_MAX_CHARS,
        "maxTotalChars": WORK_BUDGET_CHARS,
        "maxDepth": CLEAN_MAX_DEPTH,
        "maxName": NAME_MAX_CHARS,
    }));
    PAGE_SCRIPT_TEMPLATE.replace("__BOUNDS__", &bounds)
}

fn looks_like_json(text: &str) -> bool {
    let trimmed = text.trim_start();
    let head = char_slice(trimmed, 3).to_ascii_lowercase();
    head.starts_with('{') || head.starts_with('[') || head == "%7b" || head == "%5b"
}

fn decode_json_text(text: &str) -> Option<Value> {
    let mut t = text.trim().to_owned();
    let head = char_slice(&t, 3).to_ascii_lowercase();
    if head == "%7b" || head == "%5b" {
        t = unquote_lossy(&t).trim().to_owned();
    }
    serde_json::from_str::<Value>(&t).ok()
}

fn utf8_byte_end(text: &str, start_byte: usize, byte_size: usize) -> Option<usize> {
    let end = start_byte.checked_add(byte_size)?;
    if end > text.len() {
        return None;
    }
    if text.is_char_boundary(end) {
        Some(end)
    } else {
        // Advance past partial multi-byte char just like Python's char loop (size -= utf8_len)
        let mut pos = start_byte;
        let mut rem = byte_size as isize;
        while rem > 0 {
            if pos >= text.len() {
                return None;
            }
            let ch = text[pos..].chars().next()?;
            rem -= ch.len_utf8() as isize;
            pos += ch.len_utf8();
        }
        Some(pos)
    }
}

fn json_row(row_id: &str, kind: &str, payload: &str) -> Option<(String, String, Value)> {
    if char_len(payload) > SOURCE_TEXT_MAX_CHARS {
        return Some((row_id.to_owned(), "cut".to_owned(), Value::Null));
    }
    serde_json::from_str::<Value>(payload)
        .ok()
        .map(|v| (row_id.to_owned(), kind.to_owned(), v))
}

pub fn parse_flight_rows(text: &str) -> Vec<(String, String, Value)> {
    let mut rows = Vec::new();
    let mut pos = 0usize;
    let len = text.len();
    while pos < len {
        if text.as_bytes()[pos] == b'\n' {
            pos += 1;
            continue;
        }
        let slice = &text[pos..];
        let line_end = slice.find('\n').map(|i| pos + i).unwrap_or(len);
        let Some(caps) = ROW_START_RE.captures(slice) else {
            pos = (line_end + 1).min(len);
            continue;
        };
        let full = caps.get(0).unwrap();
        let tag = caps.get(1).unwrap().as_str();
        let row_id = caps.get(2).unwrap().as_str();
        let after_start = pos + full.end();
        if tag.is_empty() {
            if let Some(tcaps) = TEXT_ROW_RE.captures(&text[after_start..]) {
                let tfull = tcaps.get(0).unwrap();
                let hex_len = tcaps.get(1).unwrap().as_str();
                if let Ok(byte_len) = usize::from_str_radix(hex_len, 16) {
                    let body_start = after_start + tfull.end();
                    let Some(body_end) = utf8_byte_end(text, body_start, byte_len) else {
                        break;
                    };
                    let body = &text[body_start..body_end];
                    if char_len(body) > SOURCE_TEXT_MAX_CHARS {
                        rows.push((row_id.to_owned(), "cut".to_owned(), Value::Null));
                    } else {
                        rows.push((
                            row_id.to_owned(),
                            "text".to_owned(),
                            Value::String(body.to_owned()),
                        ));
                    }
                    pos = body_end;
                    continue;
                }
            }
        }
        let payload = &text[after_start..line_end];
        pos = (line_end + 1).min(len);
        let first_byte = payload.as_bytes().first().copied();
        let is_json_start =
            first_byte.is_some_and(|b| matches!(b, b'[' | b'{' | b'"' | b'-' | b'0'..=b'9'));
        let is_json_lit = matches!(payload, "true" | "false" | "null");
        if tag == "J" || (tag.is_empty() && (is_json_start || is_json_lit)) {
            let kind = if tag.is_empty() { "model" } else { "legacy" };
            if let Some(row) = json_row(row_id, kind, payload) {
                rows.push(row);
            }
        }
    }
    rows
}

enum FlightValue {
    Keep(Value),
    Drop,
}

fn flight_string(text: &str, strings: &HashMap<String, String>, legacy: bool) -> FlightValue {
    if !(text.starts_with('$') || (legacy && text.starts_with('@'))) || text == "$" {
        return FlightValue::Keep(Value::String(text.to_owned()));
    }
    if text.starts_with("$$") || (legacy && text.starts_with("$@")) {
        return FlightValue::Keep(Value::String(text[1..].to_owned()));
    }
    if let Some(caps) = REFERENCE_RE.captures(text).or_else(|| {
        if legacy {
            LAZY_REFERENCE_RE.captures(text)
        } else {
            None
        }
    }) {
        let id = caps.get(1).unwrap().as_str();
        return match strings.get(id) {
            Some(s) => FlightValue::Keep(Value::String(s.clone())),
            None => FlightValue::Drop,
        };
    }
    if matches!(text, "$NaN" | "$Infinity" | "$-Infinity") {
        return FlightValue::Keep(Value::Null);
    }
    if text == "$-0" {
        return FlightValue::Keep(Value::Number(0.into()));
    }
    if let Some(rest) = text.strip_prefix("$D").or_else(|| text.strip_prefix("$n")) {
        return FlightValue::Keep(Value::String(rest.to_owned()));
    }
    FlightValue::Drop
}

fn decode_flight_values(val: &mut Value, strings: &HashMap<String, String>, legacy: bool) {
    match val {
        Value::Object(map) => {
            let keys: Vec<String> = map.keys().cloned().collect();
            for k in keys {
                let mut remove = false;
                if let Some(child) = map.get_mut(&k) {
                    if let Value::String(s) = child {
                        match flight_string(s, strings, legacy) {
                            FlightValue::Drop => remove = true,
                            FlightValue::Keep(new_v) => *child = new_v,
                        }
                    } else if child.is_object() || child.is_array() {
                        decode_flight_values(child, strings, legacy);
                    }
                }
                if remove {
                    map.remove(&k);
                }
            }
        }
        Value::Array(arr) => {
            let mut kept = Vec::with_capacity(arr.len());
            for mut item in arr.drain(..) {
                if let Value::String(s) = &item {
                    match flight_string(s, strings, legacy) {
                        FlightValue::Drop => continue,
                        FlightValue::Keep(new_v) => item = new_v,
                    }
                } else if item.is_object() || item.is_array() {
                    decode_flight_values(&mut item, strings, legacy);
                }
                kept.push(item);
            }
            *arr = kept;
        }
        _ => {}
    }
}

fn flight_payloads(name: &str, text: &str) -> (Vec<(String, Value)>, usize) {
    if looks_like_json(text) {
        if char_len(text) > SOURCE_TEXT_MAX_CHARS {
            return (Vec::new(), 1);
        }
        if let Some(v) = decode_json_text(text) {
            return (vec![(name.to_owned(), v)], 0);
        }
    }
    let rows = parse_flight_rows(text);
    let legacy = rows.iter().any(|(_, kind, _)| kind == "legacy");
    let mut payloads: Vec<(String, Value)> = Vec::new();
    let mut models: Vec<Value> = Vec::new();
    let mut strings: HashMap<String, String> = HashMap::new();
    let mut cut = 0usize;
    let empty_strings = HashMap::new();
    for (row_id, kind, value) in rows {
        if kind == "cut" {
            cut += 1;
        }
        if let Value::String(ref s) = value {
            if looks_like_json(s) {
                if let Some(decoded) = decode_json_text(s) {
                    payloads.push((format!("{name}#{row_id}"), decoded));
                    continue;
                }
            }
        }
        if kind == "text" {
            if let Value::String(s) = value {
                strings.insert(row_id, s);
            }
        } else if let Value::String(ref s) = value {
            if let FlightValue::Keep(Value::String(plain)) =
                flight_string(s, &empty_strings, legacy)
            {
                strings.insert(row_id, plain);
            }
        } else if value.is_object() || value.is_array() {
            models.push(value);
        }
    }
    if !models.is_empty() {
        let mut arr_val = Value::Array(models);
        decode_flight_values(&mut arr_val, &strings, legacy);
        payloads.insert(0, (name.to_owned(), arr_val));
    }
    (payloads, cut)
}

fn same_document(url: Option<&Value>, page_url: &str) -> bool {
    let Some(Value::String(u)) = url else {
        return false;
    };
    if u.is_empty() || page_url.is_empty() {
        return false;
    }
    let (Ok(a), Ok(b)) = (PyUrlSplit::parse(u), PyUrlSplit::parse(page_url)) else {
        return false;
    };
    a.without_fragment() == b.without_fragment()
}

fn clean_name(val: Option<&Value>) -> String {
    let Some(Value::String(s)) = val else {
        return String::new();
    };
    collapse_ws(&clean_text(char_slice(s, NAME_MAX_CHARS)))
}

fn payload_digest(val: &Value) -> [u8; 32] {
    let canonical = canonical_json_compact(val);
    let mut hasher = Sha256::new();
    hasher.update(canonical.as_bytes());
    let res = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&res);
    out
}

pub fn parse_islands(result: &Value, page_url: &str) -> Value {
    let Some(obj) = result.as_object() else {
        return unavailable_island_read(page_url, "the reader returned no result");
    };
    if !same_document(obj.get("url"), page_url) {
        return unavailable_island_read(page_url, "the page changed between reads");
    }
    let entries = obj
        .get("islands")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let reported = match obj.get("total") {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0).max(0) as usize,
        _ => 0,
    };
    let found = reported.max(entries.len());
    let mut kinds: BTreeMap<String, usize> = BTreeMap::new();
    let mut truncated_cnt = 0usize;
    let mut malformed_cnt = 0usize;
    let mut duplicates_cnt = 0usize;
    let mut missing_chunks_cnt = 0usize;
    let mut payloads: Vec<Value> = Vec::new();
    let mut digests: HashSet<[u8; 32]> = HashSet::new();
    let mut remaining = WORK_BUDGET_CHARS;

    for entry in entries.iter().take(HYDRATED_STATE_MAX_SOURCES) {
        let Some(em) = entry.as_object() else {
            continue;
        };
        let Some(kind) = em.get("kind").and_then(Value::as_str) else {
            continue;
        };
        if !matches!(kind, "json" | "flight" | "global") {
            continue;
        }
        let n = clean_name(em.get("name"));
        let name = if n.is_empty() { kind.to_owned() } else { n };
        let mut cut = em.get("truncated").and_then(Value::as_bool) == Some(true);
        let value_opt = em.get("value");

        let text_opt: Option<String> = if kind == "flight" {
            let chunks = em
                .get("chunks")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut joined = String::new();
            for c in chunks {
                if let Some(s) = c.as_str() {
                    joined.push_str(s);
                }
            }
            if let Some(Value::Number(m)) = em.get("missing") {
                if let Some(mi) = m.as_i64() {
                    if mi > 0 {
                        missing_chunks_cnt += mi as usize;
                    }
                }
            }
            Some(joined)
        } else if kind == "json" {
            Some(
                em.get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
            )
        } else if let Some(Value::String(s)) = value_opt {
            if !looks_like_json(s) {
                continue;
            }
            Some(s.clone())
        } else if value_opt.is_some_and(|v| v.is_object() || v.is_array()) {
            None
        } else {
            continue;
        };

        let decoded: Vec<(String, Value)> = if let Some(raw_text) = text_opt {
            let limit = if kind == "flight" {
                remaining
            } else {
                SOURCE_TEXT_MAX_CHARS.min(remaining)
            };
            let raw_len = char_len(&raw_text);
            if raw_len > limit {
                cut = true;
            }
            let sliced = char_slice(&raw_text, limit);
            remaining = remaining.saturating_sub(char_len(sliced));
            if kind == "flight" {
                let (dec, oversized) = flight_payloads(&name, sliced);
                if oversized > 0 {
                    cut = true;
                }
                dec
            } else {
                match decode_json_text(sliced) {
                    Some(v) => vec![(name.clone(), v)],
                    None => Vec::new(),
                }
            }
        } else {
            vec![(name.clone(), value_opt.unwrap().clone())]
        };

        if decoded.is_empty() {
            if cut {
                truncated_cnt += 1;
            } else {
                malformed_cnt += 1;
            }
            continue;
        }
        *kinds.entry(kind.to_owned()).or_insert(0) += 1;
        if cut {
            truncated_cnt += 1;
        }
        for (payload_name, payload_val) in decoded {
            let digest = payload_digest(&payload_val);
            if !digests.insert(digest) {
                duplicates_cnt += 1;
                continue;
            }
            payloads.push(json!({
                "kind": kind,
                "name": payload_name,
                "value": payload_val,
                "truncated": cut,
            }));
        }
    }

    let omitted = found.saturating_sub(entries.len().min(HYDRATED_STATE_MAX_SOURCES))
        + payloads.len().saturating_sub(HYDRATED_STATE_MAX_SOURCES);
    payloads.truncate(HYDRATED_STATE_MAX_SOURCES);
    let kinds_arr: Vec<Value> = kinds.into_iter().map(|(k, c)| json!([k, c])).collect();
    let isolated = obj.get("world").and_then(Value::as_str) == Some("isolated");
    json!({
        "page_url": page_url,
        "available": true,
        "reason": "",
        "payloads": payloads,
        "found": found,
        "kinds": kinds_arr,
        "truncated": truncated_cnt,
        "malformed": malformed_cnt,
        "duplicates": duplicates_cnt,
        "omitted": omitted,
        "missing_chunks": missing_chunks_cnt,
        "isolated": isolated,
    })
}

fn unavailable_island_read(page_url: &str, reason: &str) -> Value {
    json!({
        "page_url": page_url,
        "available": false,
        "reason": reason,
        "payloads": [],
        "found": 0,
        "kinds": [],
        "truncated": 0,
        "malformed": 0,
        "duplicates": 0,
        "omitted": 0,
        "missing_chunks": 0,
        "isolated": false,
    })
}

pub fn with_islands(payload: &Value, read: &Value) -> Value {
    let payloads = read
        .get("payloads")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if payloads.is_empty() {
        return payload.clone();
    }
    let mut merged = payload.as_object().cloned().unwrap_or_default();
    let mut states: Vec<Value> = match merged.get("initialStatePayloads") {
        Some(Value::Object(m)) => m.values().cloned().collect(),
        Some(Value::Array(a)) => a.clone(),
        _ => Vec::new(),
    };
    for island in payloads {
        states.push(json!({"value": island.get("value").cloned().unwrap_or(Value::Null)}));
    }
    merged.insert("initialStatePayloads".into(), Value::Array(states));
    let any_cut = read.get("truncated").and_then(Value::as_u64).unwrap_or(0) > 0
        || read.get("omitted").and_then(Value::as_u64).unwrap_or(0) > 0
        || read
            .get("missing_chunks")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            > 0;
    if any_cut {
        merged.insert("truncated".into(), Value::Bool(true));
    }
    Value::Object(merged)
}

pub fn render_islands_note(read: &Value) -> String {
    let available = read
        .get("available")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if !available {
        let reason = read.get("reason").and_then(Value::as_str).unwrap_or("");
        return format!("Embedded data islands unavailable: {reason}.");
    }
    let found = read.get("found").and_then(Value::as_u64).unwrap_or(0);
    if found == 0 {
        return "Embedded data islands: none found.".to_owned();
    }
    let kinds_arr = read
        .get("kinds")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut kind_parts = Vec::new();
    let mut total_read = 0u64;
    for pair in kinds_arr {
        if let Some(a) = pair.as_array() {
            if a.len() == 2 {
                let k = a[0].as_str().unwrap_or("");
                let c = a[1].as_u64().unwrap_or(0);
                total_read += c;
                kind_parts.push(format!("{k} {c}"));
            }
        }
    }
    let kinds_suffix = if kind_parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", kind_parts.join(", "))
    };
    let mut parts = vec![format!("{total_read} read{kinds_suffix}")];
    let dups = read.get("duplicates").and_then(Value::as_u64).unwrap_or(0);
    if dups > 0 {
        parts.push(format!("{dups} duplicate payload(s) skipped"));
    }
    let trunc = read.get("truncated").and_then(Value::as_u64).unwrap_or(0);
    if trunc > 0 {
        parts.push(format!(
            "{trunc} cut at the {SOURCE_TEXT_MAX_CHARS}-character per-source or {WORK_BUDGET_CHARS}-character total bound"
        ));
    }
    let mal = read.get("malformed").and_then(Value::as_u64).unwrap_or(0);
    if mal > 0 {
        parts.push(format!("{mal} not parseable as JSON or flight rows"));
    }
    let omit = read.get("omitted").and_then(Value::as_u64).unwrap_or(0);
    if omit > 0 {
        parts.push(format!(
            "{omit} beyond the {HYDRATED_STATE_MAX_SOURCES}-source bound"
        ));
    }
    let miss = read
        .get("missing_chunks")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if miss > 0 {
        parts.push(format!("{miss} flight chunk(s) unreadable"));
    }
    if read
        .get("isolated")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        parts.push(
            "page globals unreadable (the reader ran in the extension isolated world)".to_owned(),
        );
    }
    format!("Embedded data islands: {}.", parts.join("; "))
}

pub fn render_islands_report(read: &Value, receipt: &Value, target: &ReadTarget) -> String {
    let note = render_islands_note(read);
    let payloads = read
        .get("payloads")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let has_records = receipt
        .get("records")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    let has_content = receipt
        .get("content")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    if payloads.is_empty() || has_records || has_content {
        return note;
    }
    let page_url = read.get("page_url").and_then(Value::as_str).unwrap_or("");
    let mut lines = vec![
        note,
        "Island shapes (types only; no island supplied records for this target):".to_owned(),
    ];
    for island in payloads {
        let kind = island.get("kind").and_then(Value::as_str).unwrap_or("");
        let name = island.get("name").and_then(Value::as_str).unwrap_or("");
        let val = island.get("value").unwrap_or(&Value::Null);
        let mut budget = WorkBudget::new();
        let cleaned = budget.clean(val, target, page_url, 0);
        let shape = Value::Object(infer_shape(&cleaned));
        lines.push(format!("- {kind} {name}: {}", render_shape(Some(&shape))));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_flight_stream_parsing() {
        let body = "line one\nline two";
        let text = format!(
            "1:I[\"chunks/page.js\",[],\"Page\"]\n3:T{:x},{body}4:{{\"title\":\"Cabin\",\"content\":\"$3\",\"price\":\"$$120\",\"ref\":\"$L5\"}}\n",
            body.len()
        );
        let rows = parse_flight_rows(&text);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, "3");
        assert_eq!(rows[0].1, "text");
        assert_eq!(rows[0].2, json!(body));
        let res = parse_islands(
            &json!({
                "url": "https://example.test/p",
                "total": 1,
                "world": "page",
                "islands": [{"kind": "flight", "name": "__next_f", "chunks": [text], "missing": 0}]
            }),
            "https://example.test/p",
        );
        assert_eq!(res["payloads"][0]["value"][0]["content"], body);
        assert_eq!(res["payloads"][0]["value"][0]["price"], "$120");
        assert!(res["payloads"][0]["value"][0].get("ref").is_none());
    }
}
