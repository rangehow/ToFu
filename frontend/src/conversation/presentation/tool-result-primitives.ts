/**
 * Pure presentation primitives, contracts, diff rendering, and record helpers
 * shared across settled tool-result presentation modules.
 */

import { escapeHtmlText } from '../../html-safety';
import { resolveToolResultText } from './tool-result-surfaces';
import type { Translator } from '../../i18n';
import type { WriteGateRefusalPresentation } from './write-gate-refusal';

export type UnknownRecord = Readonly<Record<string, unknown>>;

export type ToolResultHeaderHtml = Readonly<{
  iconHtml: string;
  queryHtml: string;
  rootPillHtml: string;
  badgeHtml: string;
  repairedBadgeHtml?: string;
  rightControlsHtml?: string;
  toolDisplayLabel?: string;
  /** A registered presenter's plain-language reason for this failed round. */
  failureText?: string;
}>;

export type ToolResultPresentation = Readonly<{
  renderRepairKindsHtml(round: unknown): string;
  renderCompactionLabelHtml(round: unknown): string;
  renderWriteResultHtml(
    round: unknown,
    resultMetadata: unknown,
    header: ToolResultHeaderHtml,
  ): string;
  renderGenericResultHtml(
    round: unknown,
    resultMetadata: unknown,
    header: ToolResultHeaderHtml,
  ): string;
}>;

export type ToolResultPresentationDependencies = Readonly<{
  translate: Translator;
  renderMarkdown?: (source: string) => string;
  writeGateRefusal: Pick<
    WriteGateRefusalPresentation,
    'resolveRefusal' | 'renderNoticeHtml'
  >;
}>;

export const EMPTY_RECORD: UnknownRecord = Object.freeze({});
export const RESULT_VIEW_MAX_CHARS = 120_000;
export const COMPACTION_LAYER_EXPLANATIONS: Readonly<Record<string, string>> =
  Object.freeze({
    L0: 'Result exceeded its token budget — the model received a bounded preview plus re-read instructions; the full text never entered context.',
    L1: 'Aged out of the hot tail (60 most-recent tool calls) — replaced with a short marker on the next LLM call.',
    L3: 'Replaced by an LLM-generated summary in the transcript archive.',
  });
export const OPERATION_PILL_KINDS: Readonly<Record<string, Readonly<{
  className: string;
  iconHtml: string;
}>>> = Object.freeze({
  replace: Object.freeze({
    className: 'ptool-op--replace',
    iconHtml: '<svg width="10" height="10" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><path d="M16 3l4 4-4 4"/><path d="M20 7H4"/><path d="M8 21l-4-4 4-4"/><path d="M4 17h16"/></svg>',
  }),
  insert_after: Object.freeze({
    className: 'ptool-op--insert',
    iconHtml: '<svg width="10" height="10" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><line x1="12" y1="3" x2="12" y2="15"/><polyline points="6 9 12 15 18 9"/><line x1="4" y1="21" x2="20" y2="21"/></svg>',
  }),
  insert_before: Object.freeze({
    className: 'ptool-op--insert',
    iconHtml: '<svg width="10" height="10" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><line x1="12" y1="21" x2="12" y2="9"/><polyline points="6 15 12 9 18 15"/><line x1="4" y1="3" x2="20" y2="3"/></svg>',
  }),
});

export function record(value: unknown): UnknownRecord {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
    ? value as UnknownRecord
    : EMPTY_RECORD;
}

/* Track B: the `paper_propose_edits` agent tool answers with a first-line
 * `proposal_id: <32hex>` marker followed by the model-authored summary. The
 * marker mints an interactive review card skeleton; the proposal-card owner
 * hydrates it (fetch + per-hunk accept/reject) once it mounts. */
export const PAPER_PROPOSAL_TOOL_NAME = 'paper_propose_edits';
export const PAPER_PROPOSAL_ID_PATTERN = /proposal_id:\s*([0-9a-f]{32})\b/;
export const PAPER_PROPOSAL_SUMMARY_MAX_CHARS = 2000;

/** Parse the proposal id off the tool result's first line; '' when absent. */
export function extractPaperProposalId(content: string): string {
  const firstLine = content.split('\n', 1)[0] ?? '';
  return PAPER_PROPOSAL_ID_PATTERN.exec(firstLine)?.[1] ?? '';
}

export function owns(value: object, field: PropertyKey): boolean {
  return Object.prototype.hasOwnProperty.call(value, field);
}

/* await_agents: the generic viewer renders the settled JSON verbatim, and the
 * count badge (`done N/M`) only ever counts the AWAITED ids. A narrow
 * ids=[...] wait therefore read as the whole swarm state ("0/1 done" while 2
 * other agents ran). When the backend's self-describing fields are present
 * (`swarm_status`), derive a scope badge that names the awaited set and the
 * full in-flight roster so the header row is truthful on its own. Older
 * backends without the roster simply render no extra badge. */
type AwaitScope = Readonly<{ awaited: readonly string[]; running: number }>;

export function _awaitScope(round: UnknownRecord): AwaitScope | null {
  if (stringField(round, 'toolName') !== 'await_agents') return null;
  const authoritative = authoritativeResultText(round);
  if (!authoritative) return null;
  const text = authoritative.text.trim();
  if (!text.startsWith('{') || text.length > 200_000) return null;
  let parsed: UnknownRecord;
  try { parsed = record(JSON.parse(text)); } catch { return null; }
  const roster = Array.isArray(parsed.swarm_status) ? parsed.swarm_status : null;
  if (!roster || !roster.length) return null;
  const running = roster.filter(
    (entry) => stringField(entry, 'status') === 'running').length;
  const awaited = Array.isArray(parsed.awaited_ids)
    ? parsed.awaited_ids.map((id) => stringField({ id }, 'id')).filter(Boolean)
    : [];
  return Object.freeze({ awaited, running });
}

export function renderAwaitScopeBadgeHtml(
  round: UnknownRecord, translate: Translator,
): string {
  const scope = _awaitScope(round);
  if (!scope) return '';
  const label = scope.awaited.length
    ? translate('tool.awaitScope', {
      ids: scope.awaited.join(', '), count: scope.running })
    : translate('tool.awaitScopeAll', { count: scope.running });
  const title = translate('tool.awaitScopeTip');
  return `<span class="ptool-badge ptool-badge-info" title="${
    escapeHtmlText(title)}">${escapeHtmlText(label)}</span>`;
}

type AuthoritativeResultText = Readonly<{
  source: 'toolContent' | 'roundResult';
  text: string;
}>;

/**
 * Resolve only fields owned by the projected tool round itself.
 *
 * `round.results[0]` is presentation metadata. It may be a useful secondary
 * projection, but it is not allowed to replace the result the backend settled
 * for this call. Property presence is deliberate: an explicit empty/null
 * result remains authoritative and must not fall through to unrelated metadata.
 */
export function authoritativeResultText(
  round: UnknownRecord,
): AuthoritativeResultText | null {
  return resolveToolResultText(round);
}

export function stringField(value: unknown, field: string): string {
  const candidate = record(value)[field];
  return typeof candidate === 'string' ? candidate : '';
}

export function positiveFiniteNumber(value: unknown): number | null {
  return typeof value === 'number' && Number.isFinite(value) && value > 0
    ? value
    : null;
}

export function parseToolArguments(value: unknown): UnknownRecord | null {
  let parsed = value;
  if (typeof value === 'string') {
    try {
      parsed = JSON.parse(value) as unknown;
    } catch {
      return null;
    }
  }
  if (parsed === null || typeof parsed !== 'object' || Array.isArray(parsed)) {
    return null;
  }
  return parsed as UnknownRecord;
}

export function formatTokenCount(value: number): string {
  if (!Number.isFinite(value) || value <= 0) return '0';
  if (value >= 1e6) {
    return `${(value / 1e6).toFixed(value >= 1e7 ? 0 : 1)}M`;
  }
  if (value >= 1e3) {
    return `${(value / 1e3).toFixed(value >= 1e4 ? 0 : 1)}k`;
  }
  return String(value | 0);
}

export function stripDuplicatePathPrefix(description: string, path: string): string {
  if (!description) return '';
  const match = description.match(/^([^\s:]{1,80}):\s+(.+)$/);
  if (!match || !path) return description;
  const prefix = match[1];
  const segments = path.split('/').filter(Boolean);
  const basename = segments[segments.length - 1] || '';
  const stem = basename.replace(/\.[^./]+$/, '');
  const candidates = new Set([path, basename, stem, ...segments]);
  return candidates.has(prefix) ? match[2] : description;
}

/** Render a bounded, git-style line diff without reading browser state.
 * Exported for the paper proposal review card, which renders the same
 * search/replace hunks through this exact diff presentation. */
export function renderLineDiffHtml(oldText: string, newText: string): string {
  const oldLines = oldText ? oldText.split('\n') : [];
  const newLines = newText ? newText.split('\n') : [];
  if (!oldLines.length && !newLines.length) return '';

  if (!newLines.length || (newLines.length === 1 && newLines[0] === '')) {
    const linesHtml = oldLines.map((line) => (
      '<div class="bdiff-line bdiff-del"><span class="bdiff-sign">-</span>'
      + `<code>${escapeHtmlText(line)}</code></div>`
    )).join('');
    return `<div class="bdiff-block">${linesHtml}</div>`;
  }
  if (!oldLines.length || (oldLines.length === 1 && oldLines[0] === '')) {
    const linesHtml = newLines.map((line) => (
      '<div class="bdiff-line bdiff-add"><span class="bdiff-sign">+</span>'
      + `<code>${escapeHtmlText(line)}</code></div>`
    )).join('');
    return `<div class="bdiff-block">${linesHtml}</div>`;
  }

  const oldCount = oldLines.length;
  const newCount = newLines.length;
  if (oldCount + newCount > 300) {
    const deletedHtml = oldLines.map((line) => (
      '<div class="bdiff-line bdiff-del"><span class="bdiff-sign">-</span>'
      + `<code>${escapeHtmlText(line)}</code></div>`
    )).join('');
    const addedHtml = newLines.map((line) => (
      '<div class="bdiff-line bdiff-add"><span class="bdiff-sign">+</span>'
      + `<code>${escapeHtmlText(line)}</code></div>`
    )).join('');
    return `<div class="bdiff-block">${deletedHtml}`
      + `<div class="bdiff-sep"></div>${addedHtml}</div>`;
  }

  const longestCommonSubsequence = Array.from(
    { length: oldCount + 1 },
    () => new Uint16Array(newCount + 1),
  );
  for (let oldIndex = 1; oldIndex <= oldCount; oldIndex += 1) {
    for (let newIndex = 1; newIndex <= newCount; newIndex += 1) {
      longestCommonSubsequence[oldIndex][newIndex] = (
        oldLines[oldIndex - 1] === newLines[newIndex - 1]
          ? longestCommonSubsequence[oldIndex - 1][newIndex - 1] + 1
          : Math.max(
            longestCommonSubsequence[oldIndex - 1][newIndex],
            longestCommonSubsequence[oldIndex][newIndex - 1],
          )
      );
    }
  }

  const operations: Array<Readonly<{
    type: 'ctx' | 'add' | 'del';
    text: string;
  }>> = [];
  let oldIndex = oldCount;
  let newIndex = newCount;
  while (oldIndex > 0 || newIndex > 0) {
    if (
      oldIndex > 0
      && newIndex > 0
      && oldLines[oldIndex - 1] === newLines[newIndex - 1]
    ) {
      operations.push({ type: 'ctx', text: oldLines[oldIndex - 1] });
      oldIndex -= 1;
      newIndex -= 1;
    } else if (
      newIndex > 0
      && (
        oldIndex === 0
        || longestCommonSubsequence[oldIndex][newIndex - 1]
          >= longestCommonSubsequence[oldIndex - 1][newIndex]
      )
    ) {
      operations.push({ type: 'add', text: newLines[newIndex - 1] });
      newIndex -= 1;
    } else {
      operations.push({ type: 'del', text: oldLines[oldIndex - 1] });
      oldIndex -= 1;
    }
  }
  operations.reverse();
  const linesHtml = operations.map((operation) => {
    const sign = operation.type === 'del'
      ? '-'
      : operation.type === 'add' ? '+' : ' ';
    return `<div class="bdiff-line bdiff-${operation.type}">`
      + `<span class="bdiff-sign">${sign}</span>`
      + `<code>${escapeHtmlText(operation.text)}</code></div>`;
  }).join('');
  return `<div class="bdiff-block">${linesHtml}</div>`;
}

export function renderOperationPillHtml(operationName: string): string {
  const kind = OPERATION_PILL_KINDS[operationName];
  if (!kind) return '';
  return `<span class="ptool-op ${kind.className}" title="operation: ${
    operationName
  }">${kind.iconHtml}${operationName}</span>`;
}

export function renderWriteCardHtml(
  round: UnknownRecord,
  header: ToolResultHeaderHtml,
  diffHtml: string,
  gateNoticeHtml: string,
  compactionLabelHtml: string,
  failureReasonHtml = '',
): string {
  return `<details class="ptool-batch-done-block" data-rn="${
    escapeHtmlText(round.roundNum)
  }">
             <summary class="ptool-line ptool-batch-done-header">
               <span class="ptool-icon">${header.iconHtml}</span>
               ${compactionLabelHtml}
               ${header.rootPillHtml}
               <span class="ptool-text">${header.queryHtml}</span>
               ${header.badgeHtml}
               ${failureReasonHtml}
             </summary>${gateNoticeHtml}
             <div class="ptool-batch-done-list">
               <div class="ptool-batch-done-single">${diffHtml}</div>
             </div>
           </details>`;
}
