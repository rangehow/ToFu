/**
 * Tool-card header policy over immutable projected rounds.
 *
 * Entry point: createToolHeaderPresentation. Backend title/meta producers stay
 * separate; this owner selects visible copy and badges, including old saved
 * batch counts. It never rewrites history, parses execution output, or owns
 * settlement. Dependencies: shared escaping, translator, tool predicates, and the
 * existing write-gate refusal port. No DOM, browser globals, or retained state.
 */
import { EMPTY_RECORD, asRecordOrEmpty as record, asString as text } from '../../core/value-guards';
import { escapeHtmlText } from '../../html-safety';

import type { Translator } from '../../i18n';

import { renderToolArtifactHeaderHtml } from './tool-artifact-presentation';
import { renderRepoMapHeaderHtml } from './tool-repo-map-presentation';
import { toolEffectOutcome, toolEffectReturned } from './tool-effect-presentation';
import { commandFromQuery, recordedCommandText, shellPromptOnly } from './tool-payload-values';
import type { WriteGateRefusalPresentation } from './write-gate-refusal';

type UnknownRecord = Readonly<Record<string, unknown>>;

export type ToolHeaderPresentation = Readonly<{
  queryText(round: unknown): string;
  artifactHeaderHtml(round: unknown): string;
  repoMapHeaderHtml(round: unknown): string;
  renderBadgeHtml(round: unknown, metadata: unknown): string;
}>;

export type ToolHeaderPresentationDependencies = Readonly<{

  translate: Translator;
  writeGateRefusal: Pick<
    WriteGateRefusalPresentation, 'resolveRefusal' | 'renderBadgeHtml'
  >;
}>;

export const TOOL_HEADER_PRESENTATION_LIMITS = Object.freeze({
  normalizationUnits: 8192,
  argumentsUnits: 120_000,
  edits: 128,
  badgeUnits: 2000,
});
const BATCH_EDIT_PREFIXES: Readonly<Record<string, string>> = Object.freeze({
  edit_file: 'Edit',
  apply_diffs: 'Patch',
  insert_contents: 'Insert into',
});
const SINGLE_WRITE_NAMES = new Set(['write_file', 'apply_diff', 'insert_content']);
const COUNT_BADGE = /^(\d+)(?:\/(\d+))? (?:edits|insertions|inserted)$/;

function positiveNumber(value: unknown): number {
  return typeof value === 'number' && Number.isFinite(value) && value > 0
    ? value : 0;
}

function batchPrefix(name: string): string {
  return Object.prototype.hasOwnProperty.call(BATCH_EDIT_PREFIXES, name)
    ? BATCH_EDIT_PREFIXES[name] : '';
}

function firstMetadata(round: UnknownRecord): UnknownRecord {
  return Array.isArray(round.results) ? record(round.results[0]) : EMPTY_RECORD;
}

/** Oversized/malformed historical inputs remain verbatim, not partly rewritten. */
function historicalEdits(round: UnknownRecord): readonly unknown[] | null {
  let args = round.toolArgs;
  if (typeof args === 'string') {
    if (args.length > TOOL_HEADER_PRESENTATION_LIMITS.argumentsUnits) return null;
    try { args = JSON.parse(args) as unknown; } catch { args = null; }
  }
  const edits = record(args).edits;
  const candidate = Array.isArray(edits)
    ? edits : firstMetadata(round).editSummaries;
  return Array.isArray(candidate) && candidate.length > 0
    && candidate.length <= TOOL_HEADER_PRESENTATION_LIMITS.edits
    ? candidate : null;
}

function integerField(obj: UnknownRecord, ...keys: string[]): number | null {
  for (const key of keys) {
    const val = obj[key];
    if (typeof val === 'number' && Number.isFinite(val)) return Math.trunc(val);
  }
  return null;
}

function formatReadRange(obj: UnknownRecord): string {
  let start = integerField(obj, 'start_line', 'offset');
  let end = integerField(obj, 'end_line');
  const limit = integerField(obj, 'limit');
  if (start !== null) start = Math.max(1, start);
  if (end !== null) end = Math.max(1, end);
  if (end !== null) {
    if (start !== null && start > end) [start, end] = [end, start];
    else if (start === null) start = 1;
    return `L${start}-${end}`;
  }
  if (limit !== null && limit > 0) {
    const s = start ?? 1;
    return `L${s}-${s + limit - 1}`;
  }
  if (start !== null) return `L${start}+`;
  return '';
}

function splitRootPrefix(path: string): readonly [string, string] {
  const idx = path.indexOf(':');
  if (idx <= 0) return ['', path];
  const head = path.slice(0, idx);
  if (head.includes('/') || head.includes('\\') || (head.length === 1 && /[A-Za-z]/.test(head))) {
    return ['', path];
  }
  return [path.slice(0, idx + 1), path.slice(idx + 1)];
}

/** Recover file paths & line ranges for historical `read_file`/`read_files` calls whose query was saved bare. */
function recoverReadFileQuery(round: UnknownRecord, singleFullPath: boolean): string {
  let args = round.toolArgs;
  if (typeof args === 'string') {
    if (args.length > TOOL_HEADER_PRESENTATION_LIMITS.argumentsUnits) return '';
    try { args = JSON.parse(args) as unknown; } catch { return ''; }
  }
  const fields = record(args);
  let readsVal = fields.reads;
  if (typeof readsVal === 'string' && readsVal.length <= TOOL_HEADER_PRESENTATION_LIMITS.argumentsUnits) {
    try { readsVal = JSON.parse(readsVal) as unknown; } catch { readsVal = null; }
  }
  let pathsVal = fields.paths;
  if (typeof pathsVal === 'string' && pathsVal.length <= TOOL_HEADER_PRESENTATION_LIMITS.argumentsUnits) {
    try { pathsVal = JSON.parse(pathsVal) as unknown; } catch { pathsVal = null; }
  }
  const rawList: unknown[] | null = Array.isArray(readsVal) && readsVal.length
    ? readsVal
    : Array.isArray(pathsVal) && pathsVal.length
      ? pathsVal
      : (text(fields.path).trim() || text(fields.file_path).trim())
        ? [fields]
        : null;
  if (!rawList) return '';
  const topRange = formatReadRange(fields);
  const order: string[] = [];
  const grouped = new Map<string, string[]>();
  for (const item of rawList.slice(0, 64)) {
    if (typeof item === 'string') {
      const p = item.trim();
      if (!p) continue;
      if (!grouped.has(p)) { order.push(p); grouped.set(p, []); }
      if (topRange && !grouped.get(p)!.includes(topRange)) grouped.get(p)!.push(topRange);
      continue;
    }
    const entry = record(item);
    const p = text(entry.path).trim() || text(entry.file_path).trim();
    if (!p) continue;
    if (!grouped.has(p)) { order.push(p); grouped.set(p, []); }
    const range = formatReadRange(entry);
    if (range && !grouped.get(p)!.includes(range)) grouped.get(p)!.push(range);
  }
  if (!order.length) return '';
  if (singleFullPath && order.length === 1) {
    const p = order[0];
    const ranges = grouped.get(p)!;
    return ranges.length ? `Read ${p} ${ranges.join(', ')}` : `Read ${p}`;
  }
  const baseCounts = new Map<string, number>();
  for (const p of order) {
    const [, bare] = splitRootPrefix(p);
    const base = bare.split('/').pop() || bare;
    baseCounts.set(base, (baseCounts.get(base) ?? 0) + 1);
  }
  const parts = order.slice(0, 4).map((p) => {
    let display: string;
    if (p.startsWith('att_media_') || p.startsWith('att_txt_')) {
      display = `uploaded attachment ${p}`;
    } else {
      const [prefix, bare] = splitRootPrefix(p);
      const segments = bare.split('/').filter(Boolean);
      const base = segments.at(-1) || bare;
      const name = (baseCounts.get(base) ?? 0) > 1 && segments.length >= 2
        ? `${segments.at(-2)}/${base}` : base;
      display = `${prefix}${name}`;
    }
    const ranges = grouped.get(p)!;
    return ranges.length ? `${display} ${ranges.join(', ')}` : display;
  });
  const suffix = order.length > 4 ? ` +${order.length - 4} more` : '';
  return `Read ${order.length} file${order.length === 1 ? '' : 's'}: ${parts.join('; ')}${suffix}`;
}

/** Recorded command evidence from the tool's own arguments, if any. */
function recordedCommandFromArgs(round: UnknownRecord): string {
  let args: unknown = round.toolArgs;
  if (typeof args === 'string') {
    if (args.length > TOOL_HEADER_PRESENTATION_LIMITS.argumentsUnits) return '';
    try { args = JSON.parse(args) as unknown; } catch { return ''; }
  }
  const fields = record(args);
  return recordedCommandText(text(fields.command)) || recordedCommandText(text(fields.code));
}

/** Recognize the old producer's complete heading, never regex-edit a user path. */
function queryText(roundValue: unknown, translate: Translator): string {
  const round = record(roundValue);
  const query = text(round.query);
  const name = text(round.toolName);
  if (name === 'run_command' || name === 'code_exec') {
    if (!commandFromQuery(query)) {
      const argsCommand = recordedCommandFromArgs(round);
      return argsCommand
        ? `$ ${argsCommand}`
        : translate('toolCommandExecution.commandUnavailable');
    }
  }
  if (shellPromptOnly(query)) return translate('tool.detailsUnavailable');
  if (name === 'external_tool' && !query.trim()) return translate('tool.detailsUnavailable');
  if ((name === 'read_file' && (!query || query === 'Read file'))
    || (name === 'read_files' && (!query || query === 'Read files (empty)'))) {
    const recovered = recoverReadFileQuery(round, name === 'read_file');
    if (recovered) return recovered;
  }
  if (name === 'read_skill_resource') {
    if (!query.startsWith('Read skill resource:')
      || query.length > TOOL_HEADER_PRESENTATION_LIMITS.normalizationUnits) return query;
    let args = round.toolArgs;
    if (typeof args === 'string') {
      if (args.length > TOOL_HEADER_PRESENTATION_LIMITS.argumentsUnits) return query;
      try { args = JSON.parse(args) as unknown; } catch { return query; }
    }
    const fields = record(args);
    const skill = text(fields.skill_id).trim();
    const resource = text(fields.resource).trim();
    if (!skill || !resource) return query;
    const prefix = `skill://${skill}/`;
    const relative = resource.startsWith(prefix) ? resource.slice(prefix.length) : resource;
    if (query !== `Read skill resource: ${resource.slice(0, 100)}`
      && query !== `Read skill resource: ${relative.slice(0, 100)}`) return query;
    return `Read ${skill}: ${relative.slice(0, 100)}`;
  }
  if (name === 'search_tools' && (!query || query === 'Search tools')) {
    let args = round.toolArgs;
    if (typeof args === 'string') {
      if (args.length > TOOL_HEADER_PRESENTATION_LIMITS.argumentsUnits) return query;
      try { args = JSON.parse(args) as unknown; } catch { return query; }
    }
    const fields = record(args);
    const describe = text(fields.describe).trim();
    const names = Array.isArray(fields.names)
      ? fields.names.map((entry) => text(entry).trim()).filter(Boolean).join(', ')
      : '';
    const target = describe || names || text(fields.query).trim();
    if (target) return `Search tools: ${target.slice(0, 80)}`;
    const namespace = text(fields.namespace).trim();
    if (namespace) return `Search tools: ${namespace}`;
    return query;
  }
  const prefix = batchPrefix(name);
  if (!prefix || query.length > TOOL_HEADER_PRESENTATION_LIMITS.normalizationUnits
    || !/ \(\d+ (?:edits|insertions)\)(?: — |$)/.test(query)) return query;

  const edits = historicalEdits(round);
  if (!edits) return query;
  const paths = new Set<string>();
  let pathUnits = 0;
  for (const edit of edits) {
    const path = text(record(edit).path);
    pathUnits += path.length;
    if (!path || pathUnits > TOOL_HEADER_PRESENTATION_LIMITS.normalizationUnits) {
      return query;
    }
    paths.add(path);
  }
  // This is a closed legacy signature, not a new title builder. Unrecognized
  // labels (localized, partial, or custom) are deliberately left untouched.
  const target = paths.size === 1 || (name !== 'edit_file' && paths.size <= 3)
    ? [...paths].join(', ') : `${paths.size} files`;
  const heading = `${prefix} ${target}`;
  const unit = name === 'insert_contents' ? 'insertions' : 'edits';
  const oldHeading = `${heading} (${edits.length} ${unit})`;
  return query === oldHeading || query.startsWith(`${oldHeading} — `)
    ? heading + query.slice(oldHeading.length) : query;
}

function badgeHtml(label: string, className: string, title = '', effectOutcome = ''): string {
  const limit = TOOL_HEADER_PRESENTATION_LIMITS.badgeUnits;
  const shown = label.length > limit ? `${label.slice(0, limit)}…` : label;
  const titleAttribute = title ? ` title="${escapeHtmlText(title)}"` : '';
  const outcomeAttribute = effectOutcome ? ` data-tool-effect-outcome="${effectOutcome}"` : '';
  return `<span class="ptool-badge ${className}"${titleAttribute}${outcomeAttribute}>${
    escapeHtmlText(shown)
  }</span>`;
}

export function createToolHeaderPresentation(
  dependencies: ToolHeaderPresentationDependencies,
): ToolHeaderPresentation {
  const { translate, writeGateRefusal } = dependencies;

  function renderBadgeHtml(roundValue: unknown, metadataValue: unknown): string {
    const round = record(roundValue);
    const meta = record(metadataValue);
    const name = text(round.toolName);
    const effectOutcome = toolEffectOutcome(round.executionEffect, text(round.status));
    if (effectOutcome === 'not_started') return badgeHtml(translate('tool.notStarted'), 'ptool-badge-info');
    if (effectOutcome === 'unknown') {
      return badgeHtml(translate('tool.effectUnknown'), 'ptool-badge-warn', '', 'unknown');
    }
    const batch = Boolean(batchPrefix(name));
    const write = batch || SINGLE_WRITE_NAMES.has(name);
    const refusal = writeGateRefusal.resolveRefusal(round, meta);
    if (batch) {
      // Counts are presentation facts, never inferred from token telemetry or
      // requested edits alone. Refusal/error evidence still prevents green.
      const failed = Boolean(refusal) || meta.writeOk === false || meta.type === 'error'
        || ['error', 'failed', 'rejected', 'aborted', 'unanswerable'].includes(text(round.status));
      const summaries = Array.isArray(meta.editSummaries) ? meta.editSummaries : [];
      if (summaries.length > 0 && summaries.length <= TOOL_HEADER_PRESENTATION_LIMITS.edits) {
        const completed = summaries.filter((summary) => record(summary).status === 'ok').length;
        return badgeHtml(`${completed}/${summaries.length}`,
          !failed && completed === summaries.length ? 'ptool-badge-ok' : 'ptool-badge-err');
      }
      const label = text(meta.badge);
      const counted = label.length <= TOOL_HEADER_PRESENTATION_LIMITS.badgeUnits
        ? COUNT_BADGE.exec(label) : null;
      if (counted) {
        const completed = Number(counted[1]);
        const total = Number(counted[2] ?? counted[1]);
        if (Number.isSafeInteger(completed) && Number.isSafeInteger(total)
          && total > 0 && completed <= total) {
          return badgeHtml(`${completed}/${total}`,
            !failed && completed === total ? 'ptool-badge-ok' : 'ptool-badge-err');
        }
      }
      const edits = historicalEdits(round);
      if (failed && edits) return badgeHtml(`0/${edits.length}`, 'ptool-badge-err');
      // Sparse history cannot invent a denominator or claim completion.
      return failed ? badgeHtml(translate('tool.failed'), 'ptool-badge-err') : '';
    }
    // Non-batch refusal badges preserve their established semantic copy.
    if (refusal) return writeGateRefusal.renderBadgeHtml(refusal);

    // A returned effect means the handler ran and captured a result, so an
    // error status reports the operation's own outcome rather than a failed
    // tool execution. When the producer stamped an outcome badge (a
    // command's `exit 1`), it outranks the generic failure badge; without
    // one the generic badge remains the honest verdict.
    const label = text(meta.badge);
    if (!(toolEffectReturned(round.executionEffect) && label)
      && (round.status === 'error'
        || (round.status === 'failed' && (name === 'read_tool_artifact' || name === 'search_tool_artifact'))
        || (name === 'write_file' && meta.writeOk === false && !label))) {
      return badgeHtml(translate('tool.failed'), 'ptool-badge-err');
    }
    const isSettledSkillResult = ['load_skill', 'read_skill_resource'].includes(name)
      && ['done', 'completed'].includes(text(round.status));
    if (label && !isSettledSkillResult) {
      const className = meta.awaitTimedOut ? 'ptool-badge-warn'
        : write ? (meta.writeOk === false ? 'ptool-badge-err' : 'ptool-badge-ok')
          : meta.memoryOk === true ? 'ptool-badge-ok' : 'ptool-badge-info';
      return badgeHtml(label, className);
    }
    // Batch edits and settled skill results suppress redundant success labels.
    // Other tools keep the established explicit -> tokens -> chars precedence.
    const tokens = positiveNumber(round.toolTokens);
    const chars = positiveNumber(meta.fetchedChars);
    if (tokens) {
      const label = tokens >= 1000
        ? `${(tokens / 1000).toFixed(tokens >= 10000 ? 0 : 1)}k tok` : `${tokens} tok`;
      const charsTitle = chars ? ` (${chars.toLocaleString()} chars)` : '';
      return badgeHtml(label, 'ptool-badge-info',
        `Tokens consumed by this tool result${charsTitle}`);
    }
    if (chars) {
      return badgeHtml(chars > 1000 ? `${Math.round(chars / 1000)}k chars` : `${chars} chars`,
        'ptool-badge-info');
    }
    return '';
  }

  return Object.freeze({
    queryText: (round: unknown) => queryText(round, translate),
    artifactHeaderHtml: (round: unknown) => renderToolArtifactHeaderHtml(round, translate),
    repoMapHeaderHtml: (round: unknown) => renderRepoMapHeaderHtml(round, translate),
    renderBadgeHtml,
  });
}
