/**
 * Pure edit-outcome parsing, closed edit-error taxonomy, and repair-kind badge
 * rendering for settled edit tool rounds.
 */

import { escapeHtmlText } from '../../html-safety';
import { record, type UnknownRecord } from './tool-result-primitives';

/* Batch-edit tools whose settled failure verdict renders as one compact
   outcome card instead of a raw log dump. */
export const EDIT_FAILURE_TOOL_NAMES: ReadonlySet<string> = new Set([
  'edit_file',
  'apply_diff',
  'apply_diffs',
  'insert_content',
  'insert_contents',
]);

/* Mirror of the edit-failure taxonomy stamped server-side
   (packages/tofu-project/src EK_*): every edit-surface failure
   carries one of these kinds as a bracketed tag on its `[N] FAIL` line. The
   card renders the tag as a per-category chip so the repair move is visible
   at a glance; the full model-facing reason stays on the row tooltip and in
   the expanded detail block. Kinds are closed — an unrecognized bracket
   stays part of the message rather than minting a chip. */
export const EDIT_ERROR_KINDS: Readonly<Record<string, Readonly<{
  className: string;
  explanation: string;
}>>> = Object.freeze({
  'match-not-found': Object.freeze({
    className: 'ptool-edit-kind--missing',
    explanation: 'Search/anchor text is absent from the file — re-read the file, then widen or fix the anchor.',
  }),
  'file-not-found': Object.freeze({
    className: 'ptool-edit-kind--missing',
    explanation: 'The target file does not exist — verify the path first.',
  }),
  'ambiguous-match': Object.freeze({
    className: 'ptool-edit-kind--input',
    explanation: 'The anchor matches more than one location — add surrounding lines or set replace_all.',
  }),
  'invalid-edit': Object.freeze({
    className: 'ptool-edit-kind--input',
    explanation: 'The edit entry itself is malformed (missing field or unknown operation).',
  }),
  'echo-content': Object.freeze({
    className: 'ptool-edit-kind--input',
    explanation: 'The inserted content merely repeats the anchor/context — supply the new text only.',
  }),
  'path-invalid': Object.freeze({
    className: 'ptool-edit-kind--system',
    explanation: 'The path was rejected (outside roots, readonly, …).',
  }),
  'read-failed': Object.freeze({
    className: 'ptool-edit-kind--system',
    explanation: 'The file exists but could not be read.',
  }),
  'write-failed': Object.freeze({
    className: 'ptool-edit-kind--system',
    explanation: 'The computed edit could not be persisted.',
  }),
  'mapping-failed': Object.freeze({
    className: 'ptool-edit-kind--system',
    explanation: 'A normalized match lost its line mapping.',
  }),
});

export const EDIT_FAILURE_LIMITS = Object.freeze({
  rows: 30,
  tooltipChars: 4000,
  detailChars: 2000,
});

export type EditOutcomeEntry = Readonly<{
  body?: string;
  index: number;
  ok: boolean;
  path: string;
  operation: string;
  kind: string;
  message: string;
}>;

/* A settled error round carries the sparse model projection
   (``{"status":"error","summary":"Applied 0/1 edits…"}``), never the internal
   envelope. Unwrap that one semantic field so outcome lines parse the same
   as the legacy plain-text form. Anything else stays byte-verbatim. */
export function unwrapEditResultProjection(text: string): string {
  const trimmed = text.trim();
  if (!trimmed.startsWith('{') || trimmed.length > 200_000) return text;
  try {
    const parsed = JSON.parse(trimmed) as unknown;
    if (parsed !== null && typeof parsed === 'object' && !Array.isArray(parsed)) {
      const value = parsed as UnknownRecord;
      const status = typeof value.status === 'string' ? value.status : '';
      if (
        (status === 'error' || status === 'partial'
          || typeof value.contractVersion === 'string')
        && typeof value.summary === 'string'
      ) {
        return value.summary;
      }
    }
  } catch {
    // The prefix resembled JSON; verbatim display remains authoritative.
  }
  return text;
}

export function knownEditErrorKind(value: string): string {
  return Object.prototype.hasOwnProperty.call(EDIT_ERROR_KINDS, value)
    ? value
    : '';
}

/** Split a leading ``[kind]`` tag off an outcome body; closed taxonomy. */
export function splitEditErrorKind(rest: string): Readonly<{
  kind: string;
  message: string;
}> {
  const match = rest.match(/^\[([a-z][a-z0-9-]*)\]\s*:?\s*([\s\S]*)$/);
  if (match && knownEditErrorKind(match[1])) {
    return Object.freeze({ kind: match[1], message: match[2].trim() });
  }
  return Object.freeze({ kind: '', message: rest.trim() });
}

export function parseEditOutcomeBody(body: string): Readonly<{
  path: string;
  operation: string;
  kind: string;
  message: string;
}> {
  // Kind-only, no path: ``[invalid-edit] Missing required field …``.
  if (body.startsWith('[')) {
    const tagged = splitEditErrorKind(body);
    if (tagged.kind) {
      return Object.freeze({
        path: '', operation: '', kind: tagged.kind, message: tagged.message,
      });
    }
  }
  // edit_file shape: ``path [operation] [kind]: message`` (kind optional).
  const operationMatch = body.match(
    /^(\S+)\s+\[(replace|insert_after|insert_before)\]\s*([\s\S]*)$/,
  );
  if (operationMatch) {
    const tagged = splitEditErrorKind(operationMatch[3]);
    return Object.freeze({
      path: operationMatch[1],
      operation: operationMatch[2],
      kind: tagged.kind,
      message: tagged.message,
    });
  }
  // Legacy batch shape: ``path: message``. The token must look path-like —
  // a free-text gate refusal (``Refusing to write …``) stays whole.
  const legacyMatch = body.match(/^(\S+?):\s+([\s\S]*)$/);
  if (legacyMatch && /[./\\]/.test(legacyMatch[1])) {
    return Object.freeze({
      path: legacyMatch[1],
      operation: '',
      kind: '',
      message: legacyMatch[2].trim(),
    });
  }
  return Object.freeze({
    path: '', operation: '', kind: '', message: body.trim(),
  });
}

/* Parse the model-facing batch outcome text into per-edit entries. Lines
   that do not open a new ``[N] OK/FAIL/SKIP`` marker continue the previous
   entry's message (multi-line hints such as the "Most similar block"
   excerpt ride the same failure). */
export function parseEditOutcomeEntries(text: string): EditOutcomeEntry[] {
  const entries: Array<{
    body: string;
    index: number;
    ok: boolean;
    path: string;
    operation: string;
    kind: string;
    message: string;
  }> = [];
  for (const line of text.split('\n')) {
    const head = line.match(/^\[(\d+)\]\s+(OK|FAIL|SKIP)\b\s*:?\s*([\s\S]*)$/);
    if (head) {
      const parsed = parseEditOutcomeBody(head[3]);
      entries.push({
        body: head[3],
        index: Number(head[1]),
        ok: head[2] === 'OK',
        path: parsed.path,
        operation: parsed.operation,
        kind: parsed.kind,
        message: parsed.message,
      });
    } else if (entries.length) {
      const last = entries[entries.length - 1];
      last.message = `${last.message}\n${line}`;
      last.body = `${last.body}\n${line}`;
    }
  }
  return entries.slice(0, EDIT_FAILURE_LIMITS.rows).map((entry) => {
    let message = entry.message.replace(/\s+$/, '');
    if (message.length > EDIT_FAILURE_LIMITS.tooltipChars) {
      message = `${message.slice(0, EDIT_FAILURE_LIMITS.tooltipChars)}…`;
    }
    const body = entry.body.replace(/\s+$/, '').slice(0, EDIT_FAILURE_LIMITS.tooltipChars);
    return Object.freeze({ ...entry, message, body });
  });
}

export function renderRepairKindsHtml(value: unknown): string {
  const round = record(value), repair = record(round._repaired);
  if (!Array.isArray(repair.patterns)) return '';
  const patterns = [...new Set(repair.patterns.filter((item): item is string => typeof item === 'string' && !!item))];
  const labels: Readonly<Record<string, string>> = {
    json_repaired: 'recovered JSON', stringified_primitive: 'coerced primitive',
    stringified_json: 'parsed string JSON', null_omission: 'omitted null',
    schema_default: 'applied default', param_alias: 'renamed arg',
  };
  const failed = Array.isArray(round.results) && record(round.results[0]).writeOk === false;
  const classes = 'ptool-badge ptool-repair-kind ' + (failed ? 'ptool-badge-warn ptool-repair-kind--warn' : 'ptool-badge-info');
  const chip = (label: string, title: string) => `<code class="${classes}" title="${escapeHtmlText(title)}">${escapeHtmlText(label)}</code>`;
  const visible = patterns.slice(0, 3).map(pattern => chip(labels[pattern] || pattern, pattern));
  if (patterns.length > 3) visible.push(chip(`+${patterns.length - 3}`, patterns.slice(3).map(pattern => labels[pattern] || pattern).join(', ')));
  return visible.join('');
}
