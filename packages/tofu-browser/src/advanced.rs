//! Compound browser interactions: menu selection, single-pass form fill scripts,
//! tool schema definitions, upload validation, result reconciliation, and snapshot naming
//! (`lib/browser/advanced.py`).

use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use crate::url_util::{py_json_dumps, val_to_str};

pub const SNAPSHOT_KEEP: usize = 10;
pub const SNAPSHOT_MAX_BYTES: usize = 1_000_000;
pub const SNAPSHOT_PAGE_CHARS: usize = 240_000;
pub const MAX_UPLOAD_BYTES: u64 = 20 * 1024 * 1024;

static OWNER_SAFE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^0-9A-Za-z_-]").expect("owner safe regex"));

pub const FILL_FORM_HELPERS_JS: &str = r#"
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  const norm = (s) => String(s == null ? '' : s).replace(/\s+/g, ' ').trim().toLowerCase();
  const preview = (s, n) => { const t = String(s == null ? '' : s); return t.length > n ? t.slice(0, n) + '…' : t; };
  const visible = (el) => {
    if (!el || !el.isConnected) return false;
    const r = el.getBoundingClientRect();
    if (r.width <= 0 || r.height <= 0) return false;
    const st = getComputedStyle(el);
    return st.visibility !== 'hidden' && st.display !== 'none';
  };
  const SETTERS = {
    INPUT: Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set,
    TEXTAREA: Object.getOwnPropertyDescriptor(window.HTMLTextAreaElement.prototype, 'value').set,
  };
  function setValue(el, v) {
    (SETTERS[el.tagName] || SETTERS.INPUT).call(el, v);
    el.dispatchEvent(new Event('input', {bubbles: true}));
    el.dispatchEvent(new Event('change', {bubbles: true}));
  }
  function pressClick(el) {
    el.scrollIntoView({block: 'center'});
    for (const t of ['mousedown', 'mouseup', 'click']) {
      el.dispatchEvent(new MouseEvent(t, {bubbles: true, cancelable: true, view: window}));
    }
  }
  const FOCUSABLE = 'input:not([type=hidden]):not([type=file]), textarea, select, [role=combobox], button';
  function containerOf(el) {
    let node = el;
    for (let i = 0; i < 6 && node && node !== document.body; i += 1) {
      if (node.querySelector && node.querySelector(FOCUSABLE)) return node;
      node = node.parentElement;
    }
    return el.parentElement || el;
  }
  function findContainer(query) {
    const q = norm(query);
    if (!q) return null;
    let best = null;
    for (const el of document.querySelectorAll('h1,h2,h3,h4,h5,h6,label,legend,[class*=title],[class*=Title],[class*=label],[class*=Label]')) {
      const t = norm(el.textContent).replace(/[\s*]+$/, '');
      if (!t) continue;
      let score = 0;
      if (t === q) score = 4;
      else if (t.startsWith(q)) score = 3;
      else if (q.startsWith(t) && t.length >= 4) score = 2;
      else if (t.includes(q) && q.length >= 4) score = 1;
      if (!score) continue;
      const c = containerOf(el);
      if (!c) continue;
      if (!best || score > best.score) best = {score, container: c, label: t};
    }
    return best;
  }
  function findInputByAttr(query) {
    const q = norm(query);
    if (!q) return null;
    for (const el of document.querySelectorAll('input:not([type=hidden]):not([type=file]), textarea')) {
      if (!visible(el)) continue;
      const attrs = [el.placeholder, el.getAttribute('aria-label'), el.name, el.id];
      if (attrs.some((a) => a && norm(a).includes(q))) return el;
    }
    return null;
  }
  function resolveField(f) {
    if (f.selector) {
      const el = document.querySelector(f.selector);
      if (el) {
        return {el, container: el.closest('form, [class*=fieldContainer], [class*=FieldContainer], .form-group') || el.parentElement};
      }
      return null;
    }
    if (f.kind === 'checkbox') {
      const hit = findContainer(f.text || f.value);
      if (hit) {
        const boxes = [...hit.container.querySelectorAll('input[type=checkbox]')].filter(visible);
        if (boxes.length === 1) return {el: boxes[0], container: hit.container};
      }
      const q = norm(f.text || f.value);
      let best = null;
      for (const b of document.querySelectorAll('input[type=checkbox]')) {
        if (!visible(b)) continue;
        const wrap = b.closest('label') || b.parentElement;
        const t = norm(wrap ? wrap.textContent : '');
        if (q && t.includes(q)) { best = b; if (t.startsWith(q)) break; }
      }
      return best ? {el: best, container: best.closest('.checkbox, label, div') || best.parentElement} : null;
    }
    if (f.kind === 'click') {
      const q = norm(f.text || f.value);
      let best = null;
      for (const el of document.querySelectorAll('button, a, [role=button], input[type=submit], [class*=btn]')) {
        if (!visible(el)) continue;
        const t = norm(el.textContent || el.value);
        if (!t) continue;
        if (t === q) return {el, container: el.parentElement};
        if (q && t.includes(q) && !best) best = el;
      }
      return best ? {el: best, container: best.parentElement} : null;
    }
    const hit = findContainer(f.text);
    if (hit) {
      if (f.kind === 'select' || f.kind === 'combobox') {
        const combo = hit.container.querySelector('input[role=combobox], [class*=dropdown-select] input, select');
        if (combo) return {el: combo, container: hit.container};
      }
      const el = hit.container.querySelector('textarea, input:not([type=hidden]):not([type=file]):not([type=checkbox]):not([type=radio])');
      if (el) return {el, container: hit.container};
    }
    const byAttr = findInputByAttr(f.text);
    if (byAttr) return {el: byAttr, container: byAttr.parentElement};
    return null;
  }
  // File inputs are usually visually hidden behind a "Choose file" button —
  // no visibility filter, and the attribute fallback covers aria-labeled
  // widgets (e.g. OpenReview's aria-label="pdf").
  function resolveFileInput(f) {
    if (f.selector) {
      const el = document.querySelector(f.selector);
      return (el && el.type === 'file') ? {el, container: el.parentElement} : null;
    }
    const hit = findContainer(f.text);
    if (hit) {
      const el = hit.container.querySelector('input[type=file]');
      if (el) return {el, container: hit.container};
    }
    const q = norm(f.text);
    if (q) {
      for (const el of document.querySelectorAll('input[type=file]')) {
        const attrs = [el.getAttribute('aria-label'), el.name, el.id, el.accept];
        if (attrs.some((a) => a && norm(a).includes(q))) return {el, container: el.parentElement};
      }
    }
    return null;
  }
  function fillNativeSelect(sel, value) {
    const q = norm(value);
    let best = null;
    for (const o of sel.options) {
      const t = norm(o.textContent); const v = norm(o.value);
      if (t === q || v === q) { best = o; break; }
      if ((t.includes(q) || v.includes(q)) && !best) best = o;
    }
    if (!best) {
      return {ok: false, error: `no option matching '${preview(value, 40)}'`,
              options: [...sel.options].map((o) => preview(o.textContent, 40)).filter(Boolean).slice(0, 12)};
    }
    sel.value = best.value;
    sel.dispatchEvent(new Event('input', {bubbles: true}));
    sel.dispatchEvent(new Event('change', {bubbles: true}));
    return {ok: true, matched: preview(best.textContent, 80), verified: sel.value === best.value};
  }
  const OPTION_SEL = '[role=option], [id*="-option-"], [class*="__option"], [class*="select-item-option"]';
  async function waitOptions(maxMs) {
    const t0 = Date.now();
    while (Date.now() - t0 < maxMs) {
      const opts = [...document.querySelectorAll(OPTION_SEL)]
        .filter((o) => visible(o) && norm(o.textContent) && norm(o.textContent).length <= 200);
      if (opts.length) return opts;
      await sleep(120);
    }
    return [];
  }
  async function fillCombobox(el, container, value) {
    if (el.tagName === 'SELECT') return fillNativeSelect(el, value);
    el.scrollIntoView({block: 'center'});
    el.focus();
    const control = el.closest('[class*=control]') || el;
    pressClick(control);
    el.focus();
    setValue(el, value);
    let opts = await waitOptions(2400);
    if (!opts.length) { setValue(el, ''); pressClick(control); opts = await waitOptions(1600); }
    const q = norm(value);
    let best = null; let bestScore = 0;
    for (const o of opts) {
      const t = norm(o.textContent);
      let s = 0;
      if (t === q) s = 4;
      else if (t.startsWith(q)) s = 3;
      else if (q.startsWith(t) && t.length >= 3) s = 2;
      else if (t.includes(q)) s = 1;
      if (s > bestScore) { best = o; bestScore = s; }
    }
    if (!best) {
      return {ok: false,
              error: opts.length ? `no option matching '${preview(value, 40)}'` : 'option menu did not open',
              options: opts.map((o) => preview(o.textContent, 40)).slice(0, 12)};
    }
    const matched = preview(best.textContent, 80);
    pressClick(best);
    await sleep(200);
    const scope = container || document;
    const pill = scope.querySelector('[class*=single-value], [class*=multi-value__label], [class*=selection-item]');
    const placeholder = scope.querySelector('[class*=placeholder]');
    const pillText = norm(pill ? pill.textContent : '');
    const verified = Boolean(
      (pillText && (pillText.includes(q.slice(0, 20)) || q.includes(pillText))) ||
      (!placeholder && norm(el.value) === ''));
    return {ok: true, matched, verified, actual: pillText ? preview(pill.textContent, 30) : ''};
  }
  async function fillCheckbox(el, value) {
    const want = !/^(false|0|no|off|uncheck)$/.test(norm(value));
    if (el.checked !== want) { pressClick(el); await sleep(80); }
    return {ok: true, verified: el.checked === want, actual: el.checked ? 'checked' : 'unchecked'};
  }
  async function fillText(el, value) {
    el.scrollIntoView({block: 'center'});
    el.focus();
    setValue(el, '');
    setValue(el, value);
    const verified = el.value === value;
    const isSecret = el.getAttribute && el.getAttribute('type') === 'password';
    return {ok: true, verified, actual: isSecret ? '[password]' : preview(el.value, 30)};
  }
  async function fillClick(el) { pressClick(el); await sleep(120); return {ok: true, verified: null}; }

  // ── search-then-pick widgets (OpenReview Authors, assignee/tag pickers) ──
  // Generic algorithm, no site selectors: type one exact query → submit the
  // search → match the result exactly (href param > text) → click the row's
  // add control (plus icon, else the row's sole non-search button) → wait
  // for the selection to materialize. Per-item stage errors name the FIRST
  // failing stage so repairs stay local; already-selected items are skipped.
  function widgetInput(container) {
    return container.querySelector(
      'input:not([type=hidden]):not([type=checkbox]):not([type=radio]):not([type=file]), textarea');
  }
  function searchButton(container, input) {
    const btns = [...container.querySelectorAll('button, [role=button], input[type=submit]')].filter(visible);
    const named = btns.find((x) => /^(search|搜索|查找|find)$/i.test(norm(x.textContent || x.value)));
    if (named) return named;
    const scope = (input && input.closest('form')) || container;
    return scope.querySelector('button[type=submit]');
  }
  function linkMatches(a, query) {
    const href = a.href || '';
    if (href.includes(query)) return true;
    try {
      const u = new URL(href, location.href);
      for (const v of u.searchParams.values()) if (v === query) return true;
    } catch (e) { /* not a URL */ }
    return false;
  }
  function selectedHit(container, query) {
    const q = norm(query);
    for (const zone of container.querySelectorAll('[class*=selected], [class*=Selected], [class*=card], [class*=Card], [class*=pill], [class*=Pill], [class*=tag], [class*=Tag]')) {
      if (q && norm(zone.textContent).includes(q)) return zone;
      for (const a of zone.querySelectorAll('a[href]')) if (linkMatches(a, query)) return zone;
    }
    return null;
  }
  function findResultMatch(container, query, knownHrefs) {
    const q = norm(query);
    for (const a of container.querySelectorAll('a[href]')) {
      if (knownHrefs.has(a.href)) continue;
      if (linkMatches(a, query)) return a;
    }
    if (q.length >= 2) {
      for (const el of container.querySelectorAll('[role=option], [class*=result], [class*=Result], [class*=suggest], [class*=Suggest], li, tr')) {
        if (!visible(el)) continue;
        const t = norm(el.textContent);
        if (!t || t.length > 300) continue;
        if (t === q || t.startsWith(q) || (q.length >= 4 && t.includes(q))) return el;
      }
    }
    return null;
  }
  function findAddControl(match) {
    let node = match;
    for (let i = 0; i < 8 && node; i += 1, node = node.parentElement) {
      const icon = node.querySelector && node.querySelector(
        ".glyphicon-plus, .fa-plus, [class*='plus'], [aria-label*='add' i], [title*='add' i]");
      if (icon) {
        const btn = icon.closest("button, a, [role='button']");
        if (btn && visible(btn)) return btn;
      }
      const buttons = [...(node.querySelectorAll ? node.querySelectorAll('button, [role=button]') : [])]
        .filter(visible)
        .filter((b) => !/^(search|搜索|查找|find)$/i.test(norm(b.textContent || b.value)));
      if (buttons.length === 1 && /^(add|\+|添加)?$/i.test(norm(buttons[0].textContent || ''))) {
        return buttons[0];
      }
    }
    return null;
  }
  async function fillMultiSearch(f) {
    const items = String(f.value || '').split(/[,\n;]+/).map((s) => s.trim()).filter(Boolean).slice(0, 30);
    const outItems = [];
    let container = null;
    for (const item of items) {
      const rec = {value: item, ok: false, stage: 'resolve'};
      outItems.push(rec);
      if (Date.now() > DEADLINE) { rec.error = 'deadline exceeded'; rec.stage = 'deadline'; continue; }
      try {
        const hit = findContainer(f.text);
        container = (hit && hit.container) || container;
        if (!container) { rec.error = `no widget matches label "${preview(f.text, 40)}"`; continue; }
        if (selectedHit(container, item)) {
          rec.ok = true; rec.skipped = true; rec.stage = 'already-added';
          continue;
        }
        const input = widgetInput(container);
        if (!input) { rec.error = 'search input not found'; rec.stage = 'search-input'; continue; }
        const knownHrefs = new Set([...container.querySelectorAll('a[href]')].map((a) => a.href));
        input.scrollIntoView({block: 'center'});
        input.focus();
        setValue(input, '');
        await sleep(120);
        setValue(input, item);
        rec.stage = 'search';
        const btn = searchButton(container, input);
        let submittedSearch = false;
        if (btn) {
          const tWait = Date.now();
          while (btn.disabled && Date.now() - tWait < 1500) await sleep(120);
          if (!btn.disabled) { pressClick(btn); submittedSearch = true; }
        }
        if (!submittedSearch) {
          input.dispatchEvent(new KeyboardEvent('keydown', {bubbles: true, key: 'Enter', keyCode: 13}));
          input.dispatchEvent(new KeyboardEvent('keyup', {bubbles: true, key: 'Enter', keyCode: 13}));
        }
        rec.stage = 'result-match';
        const t0 = Date.now();
        let match = null;
        while (Date.now() - t0 < 8000) {
          match = findResultMatch(container, item, knownHrefs);
          if (!match && Date.now() - t0 > 4000) {
            // Some pickers render results in a body-level portal.
            match = findResultMatch(document.body, item, knownHrefs);
          }
          if (match) break;
          await sleep(200);
        }
        if (!match) { rec.error = `no result matched '${preview(item, 40)}'`; continue; }
        rec.stage = 'add-button';
        const addBtn = findAddControl(match);
        if (!addBtn) { rec.error = 'result found but its add (+) control was not'; continue; }
        pressClick(addBtn);
        rec.stage = 'confirm';
        const t1 = Date.now();
        let confirmed = false;
        while (Date.now() - t1 < 6000) {
          if (selectedHit(container, item) || !match.isConnected) { confirmed = true; break; }
          await sleep(200);
        }
        if (!confirmed) { rec.error = 'clicked add but the selection did not appear'; continue; }
        rec.ok = true; rec.stage = 'added';
        await sleep(300);
      } catch (e) {
        rec.error = 'exception: ' + (e && e.message ? e.message : String(e));
      }
    }
    const failed = outItems.filter((x) => !x.ok);
    const first = failed[0];
    return {
      ok: failed.length === 0,
      verified: failed.length === 0,
      items: outItems,
      error: first
        ? `${first.value}: ${first.error} (stage: ${first.stage})${failed.length > 1 ? ` +${failed.length - 1} more` : ''}`
        : '',
    };
  }
"#;

const FILL_FORM_HEAD_JS: &str = r#"
(async () => {
  'use strict';
  const PLAN = __FILL_FORM_PLAN__;
  const DEADLINE = Date.now() + PLAN.deadlineMs;
"#;

const FILL_FORM_TAIL_JS: &str = r#"
  const out = {ok: true, results: [], submitted: false, deadlineExceeded: false,
               url: location.href, title: document.title, formHtml: ''};
  let firstContainer = null;
  for (const f of PLAN.fields) {
    const r = {index: f.index, kind: f.kind, ok: false, verified: null};
    if (Date.now() > DEADLINE) {
      out.deadlineExceeded = true;
      r.error = 'deadline exceeded before this field';
      out.results.push(r);
      continue;
    }
    try {
      if (f.kind === 'file') {
        // Server already streamed the file into this input via page_upload;
        // here we only verify the attachment landed (name must match).
        const foundFile = resolveFileInput(f);
        if (!foundFile) {
          r.error = `no file input matches ${f.selector ? 'selector ' + f.selector : 'label "' + preview(f.text, 40) + '"'}`;
        } else {
          if (!firstContainer) firstContainer = foundFile.container;
          const files = foundFile.el.files;
          if (files && files.length && files[0].name === f.expectFile) {
            r.ok = true; r.verified = true; r.actual = preview(files[0].name, 40);
          } else {
            r.error = files && files.length
              ? `file input holds '${preview(files[0].name, 40)}', expected '${preview(f.expectFile, 40)}'`
              : 'no file attached to the input';
          }
        }
        out.results.push(r);
        if (PLAN.fieldDelayMs) await sleep(PLAN.fieldDelayMs);
        continue;
      }
      const found = resolveField(f);
      if (!found) {
        r.error = `no field matches ${f.selector ? 'selector ' + f.selector : 'label "' + preview(f.text || f.value, 40) + '"'}`;
      } else {
        if (!firstContainer) firstContainer = found.container;
        let sub;
        if (f.kind === 'type' || f.kind === 'text') sub = await fillText(found.el, f.value);
        else if (f.kind === 'checkbox') sub = await fillCheckbox(found.el, f.value);
        else if (f.kind === 'select' || f.kind === 'combobox') sub = await fillCombobox(found.el, found.container, f.value);
        else if (f.kind === 'click') sub = await fillClick(found.el);
        else if (f.kind === 'multi_search') sub = await fillMultiSearch(f);
        else sub = {ok: false, error: `unknown field type '${f.kind}'`};
        if (sub.options) { r.available_options = sub.options; delete sub.options; }
        Object.assign(r, sub);
        if (sub.verified === false) {
          r.ok = false;
          r.error = r.error || `readback mismatch${sub.actual ? ' (page shows: ' + sub.actual + ')' : ''}`;
        }
      }
    } catch (e) {
      r.error = 'exception: ' + (e && e.message ? e.message : String(e));
    }
    out.results.push(r);
    if (PLAN.fieldDelayMs) await sleep(PLAN.fieldDelayMs);
  }
  out.ok = out.results.every((r) => r.ok) && !out.deadlineExceeded;
  if (out.ok && (PLAN.submitSelector || PLAN.submitText)) {
    let btn = PLAN.submitSelector ? document.querySelector(PLAN.submitSelector) : null;
    if (!btn && PLAN.submitText) {
      const q = norm(PLAN.submitText);
      for (const el of document.querySelectorAll('button, [role=button], input[type=submit]')) {
        if (visible(el) && norm(el.textContent || el.value).includes(q)) { btn = el; break; }
      }
    }
    if (btn) { pressClick(btn); await sleep(600); out.submitted = true; }
    else { out.ok = false; out.submitError = 'submit button not found'; }
  }
  try {
    const root = (firstContainer && firstContainer.closest('form, [class*=NoteEditor], [class*=note-editor], main')) ||
                 document.querySelector('form') || document.body;
    let html = (root && root.outerHTML) || '';
    out.snapshotTruncated = html.length > PLAN.snapshotChars;
    if (out.snapshotTruncated) html = html.slice(0, PLAN.snapshotChars);
    out.formHtml = html;
  } catch (e) { /* snapshot is advisory */ }
  return out;
})()
"#;

const TAG_FILE_HEAD_JS: &str = r#"
(async () => {
  'use strict';
  const PLAN = __FILL_FORM_PLAN__;
"#;

const TAG_FILE_TAIL_JS: &str = r#"
  const out = {ok: true, results: []};
  for (const f of PLAN.fields) {
    const r = {index: f.index, ok: false};
    try {
      const found = resolveFileInput(f);
      if (!found) {
        r.error = `no file input matches label "${preview(f.text, 40)}"`;
      } else {
        found.el.setAttribute('data-tofu-ref', f.ref);
        r.ok = true;
      }
    } catch (e) {
      r.error = 'exception: ' + (e && e.message ? e.message : String(e));
    }
    out.results.push(r);
  }
  out.ok = out.results.every((r) => r.ok);
  return out;
})()
"#;

pub fn fill_form_page_script_template() -> String {
    format!("{FILL_FORM_HEAD_JS}{FILL_FORM_HELPERS_JS}{FILL_FORM_TAIL_JS}")
}

pub fn tag_file_inputs_script_template() -> String {
    format!("{TAG_FILE_HEAD_JS}{FILL_FORM_HELPERS_JS}{TAG_FILE_TAIL_JS}")
}

pub fn compile_plan_fields(fields: &[Value]) -> Vec<Value> {
    fields
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let empty = Map::new();
            let obj = f.as_object().unwrap_or(&empty);
            let kind_raw = val_to_str(obj.get("type"));
            let kind = if kind_raw.trim().is_empty() {
                "type".to_owned()
            } else {
                kind_raw.trim().to_ascii_lowercase()
            };
            let value_str = match obj.get("value") {
                None | Some(Value::Null) => String::new(),
                Some(v) => val_to_str(Some(v)),
            };
            json!({
                "index": i,
                "kind": kind,
                "selector": val_to_str(obj.get("selector")),
                "text": val_to_str(obj.get("text")),
                "value": value_str,
            })
        })
        .collect()
}

pub fn build_tag_file_script(tag_targets: &[Value]) -> String {
    let fields: Vec<Value> = tag_targets
        .iter()
        .map(|f| {
            let idx = f.get("index").and_then(Value::as_i64).unwrap_or(0);
            json!({
                "index": idx,
                "text": val_to_str(f.get("text")),
                "ref": format!("tofu-upload-{idx}"),
            })
        })
        .collect();
    let plan = json!({"fields": fields});
    tag_file_inputs_script_template().replace("__FILL_FORM_PLAN__", &py_json_dumps(&plan))
}

pub fn build_fill_form_script(
    script_fields: &[Value],
    field_delay: f64,
    timeout: f64,
    submit_selector: &str,
    submit_text: &str,
    has_pre_failures: bool,
) -> Value {
    let deadline_ms = ((timeout * 1000.0) as i64).clamp(10_000, 90_000);
    let field_delay_ms = ((field_delay * 1000.0) as i64).max(0);
    let plan = json!({
        "fields": script_fields,
        "fieldDelayMs": field_delay_ms,
        "submitSelector": if has_pre_failures { "" } else { submit_selector },
        "submitText": if has_pre_failures { "" } else { submit_text },
        "deadlineMs": deadline_ms,
        "snapshotChars": SNAPSHOT_PAGE_CHARS,
    });
    let code =
        fill_form_page_script_template().replace("__FILL_FORM_PLAN__", &py_json_dumps(&plan));
    let send_timeout = (deadline_ms / 1000 + 15).clamp(20, 100);
    json!({
        "code": code,
        "send_timeout": send_timeout,
        "deadline_ms": deadline_ms,
    })
}

pub fn reconcile_fill_form_result(
    plan_fields: &[Value],
    page: &Value,
    pre_failures: &HashMap<i64, String>,
    submit_selector: &str,
    submit_text: &str,
    snapshot_path: Option<&str>,
    elapsed_ms: f64,
) -> Value {
    let total = plan_fields.len();
    let Some(results) = page.get("results").and_then(Value::as_array) else {
        return json!({
            "success": false,
            "fields_filled": 0,
            "fields_failed": total,
            "field_results": [],
            "submitted": false,
            "steps_completed": 0,
            "error": "page returned no field results",
        });
    };

    let mut field_results: Vec<Map<String, Value>> = Vec::new();
    let mut seen: HashSet<i64> = HashSet::new();
    for r in results {
        let empty = Map::new();
        let rm = match r.as_object() {
            Some(m) => m,
            None => &empty,
        };
        let is_malformed = !r.is_object();
        let idx_opt = rm.get("index").and_then(Value::as_i64);
        let mut entry = Map::new();
        entry.insert(
            "index".into(),
            idx_opt.map(|i| json!(i)).unwrap_or(Value::Null),
        );
        entry.insert(
            "type".into(),
            rm.get("kind").cloned().unwrap_or(Value::Null),
        );
        entry.insert(
            "ok".into(),
            Value::Bool(rm.get("ok").and_then(Value::as_bool).unwrap_or(false)),
        );
        entry.insert(
            "verified".into(),
            rm.get("verified").cloned().unwrap_or(Value::Null),
        );
        if let Some(idx) = idx_opt {
            if idx >= 0 && (idx as usize) < plan_fields.len() {
                if let Some(pf) = plan_fields[idx as usize].as_object() {
                    let sel = val_to_str(pf.get("selector"));
                    if !sel.is_empty() {
                        entry.insert("selector".into(), Value::String(sel));
                    }
                    let txt = val_to_str(pf.get("text"));
                    if !txt.is_empty() {
                        entry.insert("text".into(), Value::String(txt));
                    }
                }
            }
            seen.insert(idx);
        }
        for key in ["matched", "actual", "error", "available_options", "items"] {
            if let Some(v) = rm.get(key) {
                let truthy = match v {
                    Value::Null => false,
                    Value::Bool(b) => *b,
                    Value::String(s) => !s.is_empty(),
                    Value::Array(a) => !a.is_empty(),
                    Value::Object(m) => !m.is_empty(),
                    Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
                };
                if truthy {
                    entry.insert(key.into(), v.clone());
                }
            }
        }
        if is_malformed {
            entry.insert("error".into(), Value::String("malformed result".to_owned()));
        }
        field_results.push(entry);
    }

    for f in plan_fields {
        if let Some(fm) = f.as_object() {
            let idx = fm.get("index").and_then(Value::as_i64).unwrap_or(-1);
            if let Some(err) = pre_failures.get(&idx) {
                if !seen.contains(&idx) {
                    let mut entry = Map::new();
                    entry.insert("index".into(), json!(idx));
                    entry.insert(
                        "type".into(),
                        fm.get("kind").cloned().unwrap_or(Value::Null),
                    );
                    entry.insert("ok".into(), Value::Bool(false));
                    entry.insert("verified".into(), Value::Bool(false));
                    entry.insert("error".into(), Value::String(err.clone()));
                    let sel = val_to_str(fm.get("selector"));
                    if !sel.is_empty() {
                        entry.insert("selector".into(), Value::String(sel));
                    }
                    let txt = val_to_str(fm.get("text"));
                    if !txt.is_empty() {
                        entry.insert("text".into(), Value::String(txt));
                    }
                    field_results.push(entry);
                }
            }
        }
    }

    field_results.sort_by(|a, b| {
        let ai = a.get("index").and_then(Value::as_i64);
        let bi = b.get("index").and_then(Value::as_i64);
        ai.is_none().cmp(&bi.is_none()).then_with(|| ai.cmp(&bi))
    });

    let fields_filled = field_results
        .iter()
        .filter(|r| r.get("ok").and_then(Value::as_bool).unwrap_or(false))
        .count();
    let fields_failed = total.saturating_sub(fields_filled);
    let deadline_exceeded = page
        .get("deadlineExceeded")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let all_ok = fields_failed == 0 && !deadline_exceeded;
    let submit_error = page
        .get("submitError")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let submitted = page
        .get("submitted")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && all_ok
        && submit_error.is_none();

    let mut result_out = Map::new();
    result_out.insert(
        "success".into(),
        Value::Bool(all_ok && submit_error.is_none()),
    );
    result_out.insert("fields_filled".into(), json!(fields_filled));
    result_out.insert("fields_failed".into(), json!(fields_failed));
    result_out.insert(
        "field_results".into(),
        Value::Array(field_results.iter().cloned().map(Value::Object).collect()),
    );
    result_out.insert("submitted".into(), Value::Bool(submitted));
    result_out.insert("steps_completed".into(), json!(fields_filled));
    result_out.insert(
        "elapsed_ms".into(),
        json!((elapsed_ms * 100.0).round() / 100.0),
    );
    if let Some(sp) = snapshot_path {
        if !sp.is_empty() {
            result_out.insert("snapshot_path".into(), Value::String(sp.to_owned()));
        }
    }

    if all_ok && submit_error.is_none() {
        let mut details = Map::new();
        details.insert(
            "verified".into(),
            Value::String(format!("{fields_filled}/{total} fields verified")),
        );
        details.insert("submitted".into(), Value::Bool(submitted));
        if let Some(sp) = snapshot_path {
            if !sp.is_empty() {
                details.insert("snapshot".into(), Value::String(sp.to_owned()));
            }
        }
        result_out.insert("details".into(), Value::Object(details));
        return Value::Object(result_out);
    }

    let failures: Vec<&Map<String, Value>> = field_results
        .iter()
        .filter(|r| !r.get("ok").and_then(Value::as_bool).unwrap_or(false))
        .collect();
    let mut lines = Vec::new();
    for r in failures.iter().take(3) {
        let txt = val_to_str(r.get("text"));
        let sel = val_to_str(r.get("selector"));
        let label = if !txt.is_empty() {
            txt
        } else if !sel.is_empty() {
            sel
        } else {
            format!(
                "#{}",
                r.get("index").and_then(Value::as_i64).unwrap_or(0) + 1
            )
        };
        let err_s = r
            .get("error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("failed");
        let mut line = format!("{label}: {err_s}");
        if let Some(opts) = r.get("available_options").and_then(Value::as_array) {
            if !opts.is_empty() {
                let joined = opts
                    .iter()
                    .take(8)
                    .map(|o| val_to_str(Some(o)))
                    .collect::<Vec<_>>()
                    .join(", ");
                line.push_str(&format!(" (options: {joined})"));
            }
        }
        lines.push(line);
    }
    let more = if failures.len() > 3 {
        format!(" +{} more", failures.len() - 3)
    } else {
        String::new()
    };
    let mut parts = vec![format!(
        "{fields_failed} of {total} field(s) failed ({}{more}). Repair by re-calling browser_fill_form with ONLY the failed field(s); filled fields are replaced cleanly.",
        lines.join("; ")
    )];
    if !submit_selector.is_empty() || !submit_text.is_empty() {
        parts.push("Submit skipped.".to_owned());
    }
    if let Some(se) = submit_error {
        parts.push(format!("Submit failed: {se}."));
    }
    if let Some(sp) = snapshot_path {
        if !sp.is_empty() {
            parts.push(format!("Page snapshot: {sp}"));
        }
    }
    result_out.insert("error".into(), Value::String(parts.join(" ")));
    Value::Object(result_out)
}

pub fn match_menu_item(elements: &[Value], needle: &str) -> Value {
    let needle_l = needle.to_lowercase();
    for el in elements {
        if let Some(m) = el.as_object() {
            let text = val_to_str(m.get("text"));
            if text.trim().to_lowercase().contains(&needle_l) {
                return json!({"found": true, "element": el});
            }
        }
    }
    let avail: Vec<String> = elements
        .iter()
        .take(20)
        .map(|e| val_to_str(e.get("text")))
        .collect();
    json!({"found": false, "available_items": avail})
}

pub fn sanitize_snapshot_owner(owner: &str) -> String {
    let base = if owner.is_empty() { "unknown" } else { owner };
    OWNER_SAFE_RE.replace_all(base, "_").into_owned()
}

pub fn advanced_tool_definitions() -> Value {
    let menu_click = json!({
        "type": "function",
        "function": {
            "name": "browser_menu_click",
            "description": "Open a menu and click an item, in ONE call. via='hover' (default) opens dropdown/nav menus; via='right_click' opens context menus. Name the target by target_text (fuzzy-matched, e.g. 'File') or target_selector; the item is clicked by visible-text match (item_text, case-insensitive substring). submenu_text handles nested menus. If the item is not found, the available menu items are returned so you can retry with the right text. If the item opens a new tab, the result says so and that tab becomes the working tab.",
            "parameters": {
                "type": "object",
                "properties": {
                    "tab_id": {"type": "integer", "description": "Tab ID (omit to use the current working tab)"},
                    "target_text": {"type": "string", "description": "Visible text of the element that opens the menu (preferred over target_selector)"},
                    "target_selector": {"type": "string", "description": "CSS selector of the element that opens the menu"},
                    "item_text": {"type": "string", "description": "Text of the menu item to click (case-insensitive substring match)"},
                    "via": {"type": "string", "enum": ["hover", "right_click"], "description": "How the menu opens (default: hover)"},
                    "submenu_text": {"type": "string", "description": "(Optional) Text of a nested submenu item to click after item_text"},
                    "menu_wait": {"type": "number", "description": "Seconds to wait for the menu to appear (default: 0.5)"},
                    "timeout": {"type": "number", "description": "Total timeout in seconds (default: 5.0)"}
                },
                "required": ["item_text"]
            }
        }
    });
    let fill_form = json!({
        "type": "function",
        "function": {
            "name": "browser_fill_form",
            "description": "Fill MULTIPLE form fields in ONE call (one page-side pass), verify each by read-back, optionally submit. PREFER THIS for 2+ fields — never loop per-field tools.\nTarget fields by visible LABEL (text=, fuzzy) or selector=. types: 'type' (text/textarea; CLEARED first — replaces, never appends), 'checkbox' (label text; value true/false), 'select' (combobox/native; value = option text; options listed if unmatched), 'click' (button by visible text), 'file' (attach local file; value = workspace/absolute path, ≤20 MB), 'multi_search' (search-then-pick widget, e.g. OpenReview Authors: value = comma-separated exact queries — IDs beat names; added via the row's +; already-added skipped; stage errors per item).\nSubmit fires ONLY when all fields verify — never post a half-filled form. Failures name the exact field(s): repair with ONLY the failed one(s). Filled-form HTML lands in a snapshot file (path returned) — grep it, don't re-read.",
            "parameters": {
                "type": "object",
                "properties": {
                    "tab_id": {"type": "integer", "description": "Tab ID (omit for working tab)"},
                    "fields": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "selector": {"type": "string", "description": "CSS selector of the field"},
                                "text": {"type": "string", "description": "Visible field label (fuzzy; preferred over selector)"},
                                "value": {"type": "string", "description": "Value (true/false for checkbox; option text for select; path for file)"},
                                "type": {"type": "string", "enum": ["type", "checkbox", "select", "click", "file", "multi_search"], "description": "Kind (default: type)"}
                            },
                            "required": ["value"]
                        },
                        "description": "List of fields to fill"
                    },
                    "submit_selector": {"type": "string", "description": "CSS selector of submit button"},
                    "submit_text": {"type": "string", "description": "Submit button text"},
                    "field_delay": {"type": "number", "description": "Delay between fields (s, default 0.2)"}
                },
                "required": ["fields"]
            }
        }
    });
    json!({
        "ADVANCED_BROWSER_TOOL_MENU_CLICK": menu_click,
        "ADVANCED_BROWSER_TOOL_FILL_FORM": fill_form,
        "ADVANCED_BROWSER_TOOLS": [menu_click, fill_form],
        "ADVANCED_BROWSER_TOOL_NAMES": ["browser_menu_click", "browser_fill_form"],
    })
}

pub fn validate_upload_size(basename: &str, size: i64) -> Option<String> {
    if size > MAX_UPLOAD_BYTES as i64 {
        Some(format!(
            "'{basename}' is {:.1} MB — over the 20 MB browser upload limit; attach it manually or compress it",
            (size as f64) / 1_048_576.0
        ))
    } else {
        None
    }
}

pub fn classify_tag_results(
    tag_targets: &[Value],
    tag_page: &Value,
    tag_error: Option<&str>,
) -> Map<String, Value> {
    let mut failures = Map::new();
    let target_indices: Vec<i64> = tag_targets
        .iter()
        .filter_map(|f| f.get("index").and_then(Value::as_i64))
        .collect();
    if let Some(err) = tag_error.filter(|s| !s.is_empty()) {
        for idx in &target_indices {
            failures.insert(
                idx.to_string(),
                Value::String(format!("could not locate the file input: {err}")),
            );
        }
        return failures;
    }
    let mut tagged = std::collections::HashSet::new();
    if let Some(m) = tag_page.as_object() {
        if m.get("__error")
            .is_some_and(|v| !v.is_null() && v != &json!(false))
        {
            let msg = m
                .get("message")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown");
            for idx in &target_indices {
                failures.insert(
                    idx.to_string(),
                    Value::String(format!("could not locate the file input: {msg}")),
                );
            }
            return failures;
        }
        if let Some(rows) = m.get("results").and_then(Value::as_array) {
            for r in rows {
                if let Some(idx) = r.get("index").and_then(Value::as_i64) {
                    if r.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                        tagged.insert(idx);
                    } else {
                        let msg = r
                            .get("error")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("file input not found");
                        failures.insert(idx.to_string(), Value::String(msg.to_owned()));
                    }
                }
            }
        }
    }
    for idx in &target_indices {
        let key = idx.to_string();
        if !tagged.contains(idx) && !failures.contains_key(&key) {
            failures.insert(key, Value::String("file input not tagged".to_owned()));
        }
    }
    failures
}

pub fn fill_failure(shape: &str, total: usize, elapsed_ms: Option<f64>) -> Value {
    let mut out = json!({
        "success": false,
        "fields_filled": 0,
        "fields_failed": total,
        "field_results": [],
        "submitted": false,
        "steps_completed": 0,
        "error": shape,
    });
    if let Some(ms) = elapsed_ms {
        out["elapsed_ms"] = json!((ms * 100.0).round() / 100.0);
    }
    out
}

pub fn format_menu_step_error(
    kind: &str,
    label: &str,
    detail: &str,
    needle: &str,
    avail: Option<&[Value]>,
    step: Option<i64>,
) -> Value {
    let mut cap_label = String::new();
    let mut chars = label.chars();
    if let Some(first) = chars.next() {
        for ch in first.to_uppercase() {
            cap_label.push(ch);
        }
        cap_label.push_str(chars.as_str());
    }
    let error = match kind {
        "enum_rc" => format!("Failed to get {label} elements: {detail}"),
        "enum_hover" => format!("Failed to enumerate revealed menu: {detail}"),
        "not_found" => format!("{cap_label} item '{needle}' not found"),
        "click_fail" => format!("Click {label} item failed: {detail}"),
        _ => detail.to_owned(),
    };
    let mut out = Map::new();
    out.insert("success".into(), Value::Bool(false));
    if let Some(s) = step {
        out.insert("steps_completed".into(), json!(s));
    }
    out.insert("error".into(), Value::String(error));
    if let Some(items) = avail {
        out.insert("available_items".into(), Value::Array(items.to_vec()));
    }
    Value::Object(out)
}

pub fn format_menu_success(
    via: Option<&str>,
    target: &str,
    menu_item: &str,
    submenu_item: Option<&str>,
    elapsed_ms: f64,
    steps: Option<i64>,
) -> Value {
    let mut details = Map::new();
    if let Some(v) = via {
        details.insert("via".into(), Value::String(v.to_owned()));
    }
    details.insert("target".into(), Value::String(target.to_owned()));
    details.insert("menu_item".into(), Value::String(menu_item.to_owned()));
    details.insert(
        "submenu_item".into(),
        submenu_item
            .map(|s| Value::String(s.to_owned()))
            .unwrap_or(Value::Null),
    );
    let mut out = Map::new();
    out.insert("success".into(), Value::Bool(true));
    if let Some(s) = steps {
        out.insert("steps_completed".into(), json!(s));
    }
    out.insert(
        "elapsed_ms".into(),
        json!((elapsed_ms * 100.0).round() / 100.0),
    );
    out.insert("details".into(), Value::Object(details));
    Value::Object(out)
}

pub fn validate_fill_page_result(page: &Value, error: Option<&str>, total: usize) -> Option<Value> {
    if let Some(err) = error.filter(|s| !s.is_empty()) {
        return Some(fill_failure(
            &format!("form fill command failed: {err}"),
            total,
            None,
        ));
    }
    if let Some(m) = page.as_object() {
        if m.get("__error")
            .is_some_and(|v| !v.is_null() && *v != Value::Bool(false))
        {
            let msg = m
                .get("message")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown");
            return Some(fill_failure(
                &format!("page script error: {msg}"),
                total,
                None,
            ));
        }
        if m.get("results").is_some_and(Value::is_array) {
            return None;
        }
    }
    Some(fill_failure("page returned no field results", total, None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_upload_size_and_tag_results() {
        assert!(validate_upload_size("small.pdf", 1024).is_none());
        assert!(validate_upload_size("big.bin", MAX_UPLOAD_BYTES as i64 + 1)
            .unwrap()
            .contains("over the 20 MB"));
        let fails = classify_tag_results(
            &[json!({"index": 0}), json!({"index": 1})],
            &json!({"results": [{"index": 0, "ok": true}]}),
            None,
        );
        assert!(!fails.contains_key("0"));
        assert_eq!(fails["1"], "file input not tagged");
        let me = format_menu_step_error(
            "not_found",
            "menu",
            "",
            "Save",
            Some(&[json!("Open")]),
            Some(5),
        );
        assert_eq!(me["error"], "Menu item 'Save' not found");
        assert_eq!(me["steps_completed"], 5);
        let ms = format_menu_success(Some("hover"), "#btn", "Save", None, 12.345, None);
        assert_eq!(ms["success"], true);
        assert_eq!(ms["details"]["via"], "hover");
        assert!(validate_fill_page_result(&json!({"results": []}), None, 1).is_none());
        assert!(
            validate_fill_page_result(&json!({"__error": true, "message": "boom"}), None, 1)
                .is_some()
        );
    }
}
