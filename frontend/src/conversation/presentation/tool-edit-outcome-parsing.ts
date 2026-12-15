/**
 * Structured edit-outcome projection reader, display taxonomy, and repair-kind
 * badge rendering for settled edit tool rounds.
 *
 * Raw `[N] OK/FAIL/SKIP` text parsing lives in Rust (`tofu-turn-lifecycle::
 * structured_projection::parse_edit_outcomes_for_round`) and is delivered on
 * `round.editOutcomes[]`. This module performs zero text regex parsing.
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

/* Closed display map for Rust-stamped `TurnToolEditOutcome.errorKind` chips. */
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

export function knownEditErrorKind(value: string): string {
  return Object.prototype.hasOwnProperty.call(EDIT_ERROR_KINDS, value)
    ? value
    : '';
}

/** Read Rust-projected `round.editOutcomes[]` (`TurnToolEditOutcome[]`) directly. */
export function readStructuredEditOutcomes(round: UnknownRecord): EditOutcomeEntry[] {
  const raw = round.editOutcomes;
  if (!Array.isArray(raw) || raw.length === 0) return [];
  const entries: EditOutcomeEntry[] = [];
  for (const item of raw.slice(0, EDIT_FAILURE_LIMITS.rows)) {
    const row = record(item);
    const index = typeof row.index === 'number' && Number.isFinite(row.index)
      ? Math.max(0, Math.floor(row.index)) : entries.length + 1;
    const rawKind = typeof row.errorKind === 'string' ? row.errorKind : '';
    const kind = knownEditErrorKind(rawKind);
    const rawMessage = typeof row.message === 'string' ? row.message.trimEnd() : '';
    const message = rawMessage.length > EDIT_FAILURE_LIMITS.tooltipChars
      ? `${rawMessage.slice(0, EDIT_FAILURE_LIMITS.tooltipChars)}…`
      : rawMessage;
    const rawBody = typeof row.body === 'string' ? row.body.trimEnd() : message;
    const body = rawBody.slice(0, EDIT_FAILURE_LIMITS.tooltipChars);
    entries.push(Object.freeze({
      index,
      ok: row.ok === true,
      path: typeof row.path === 'string' ? row.path : '',
      operation: typeof row.operation === 'string' ? row.operation : '',
      kind,
      message,
      body,
    }));
  }
  return entries;
}

/** Minimal unwrap for non-batch whole-call JSON error summaries (e.g. workspace-busy). */
export function unwrapEditResultSummary(text: string): string {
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
    // Keep verbatim text when JSON-looking string is not valid JSON.
  }
  return text;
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
