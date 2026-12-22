/**
 * Pure presentation helpers for the redesigned tool list & tool rows.
 *
 * Responsibility:
 *   1. Parse a tool row's intent string into semantic typographic parts
 *      (verb, directory prefix, filename, line range, code target, scope)
 *      without misclassifying bare fallbacks like `Read file`.
 *   2. Summarize tool-panel activity into the 4 filter buckets (read/run/edit/other).
 *   3. Group bursts of >=3 consecutive settled read-only calls inside one round
 *      into a single quiet exploration fold, with a short preview of targets.
 *
 * Pure module: no DOM, browser globals, transport, or retained state.
 */
import { hasAcceptedWorkUnit, toolRoundAttention } from './tool-execution-groups';
import { toolFilterBucketOf, toolSummaryIdentity, type ToolFilterBucket } from './tool-summary-identity';
import type { ConversationBlockViewModel } from './view-model/types';

type UnknownRecord = Readonly<Record<string, unknown>>;

function record(value: unknown): UnknownRecord {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
    ? value as UnknownRecord : {};
}

function text(value: unknown): string {
  return typeof value === 'string' ? value : '';
}

function parseArgs(value: unknown): UnknownRecord {
  if (typeof value === 'string' && value.length <= 120_000) {
    try { return record(JSON.parse(value)); } catch { return {}; }
  }
  return record(value);
}

/* ---- Structured row intent parsing ------------------------------------ */

export interface ToolRowIntentParts {
  readonly verb: string;
  readonly separator: string;
  /** Optional split path (muted dir + crisp basename) for single-file calls. */
  readonly pathDir?: string;
  readonly pathFile?: string;
  /** Optional trailing line-range tag (e.g. `L10-50`, `L1-40, L90-120`). */
  readonly range?: string;
  /** Primary target when not rendered as a split single path. */
  readonly target?: string;
  readonly targetKind?: 'code' | 'path' | 'text';
  /** Trailing muted scope/qualifier (e.g. ` in frontend/src`, ` — fix bug`). */
  readonly scope?: string;
  readonly isCommand?: boolean;
}

const BARE_PHRASES = new Set([
  'read file', 'read files', 'read files (empty)', 'read local file',
  'delete file', 'move file', 'apply patch', 'edit (empty)', 'patch (empty)',
  'insert (empty)', 'run command', 'run code', 'web search', 'fetch url',
  'search tools', 'git status', 'git diff', 'git diff --staged', 'git log',
  'repo map', 'code symbols', 'list files', 'list projects', 'read project info',
  'list git worktrees', 'read checklist', 'updating checklist', 'ask human',
  'request approval', 'poll background handles', 'kill background handle',
]);

const SINGLE_PATH_TOOLS = /^(Read|Write|Edit|Patch|Delete|List|Read local file|Write local file|Open on desktop|List local files|Apply patch|Insert into)$/i;
const RANGE_TAIL = /\s+(L\d+(?:-\d+|\+)?(?:,\s*L\d+(?:-\d+|\+)?)*)$/;
const DESC_TAIL = /(\s+[—–]\s+[\s\S]+)$/;
const SCOPE_TAIL = /(\s+in\s+\S[\s\S]*)$/;

function splitPathDisplay(raw: string): { pathDir: string; pathFile: string } | null {
  const trimmed = raw.trim();
  if (!trimmed || trimmed.includes(' ') || trimmed.includes(';')) return null;
  const slash = trimmed.lastIndexOf('/');
  if (slash < 0) return { pathDir: '', pathFile: trimmed };
  return {
    pathDir: trimmed.slice(0, slash + 1),
    pathFile: trimmed.slice(slash + 1),
  };
}

function compactUrlHost(raw: string): string {
  const cleaned = raw.trim().replace(/^•\s*/, '');
  try {
    const parsed = new URL(cleaned);
    const path = parsed.pathname && parsed.pathname !== '/'
      ? parsed.pathname.slice(0, 28) + (parsed.pathname.length > 28 ? '…' : '')
      : '';
    return `${parsed.hostname.replace(/^www\./, '')}${path}`;
  } catch {
    return cleaned.slice(0, 48);
  }
}

/**
 * Parse a tool row's visible intent into structured typographic segments.
 * Returns null when the label should remain untouched plain text.
 */
export function parseToolRowIntent(
  rawLabel: string,
  options: { readonly command?: boolean; readonly toolName?: string } = {},
): ToolRowIntentParts | null {
  const trimmed = rawLabel.trim();
  if (!trimmed) return null;

  // Shell commands: strip any redundant leading `$ ` (the `>_` icon already
  // denotes a shell command) and highlight the executable token.
  const isShellTool = options.command === true
    || options.toolName === 'run_command'
    || options.toolName === 'code_exec';
  if (isShellTool && (options.command || trimmed.startsWith('$ '))) {
    const clean = trimmed.replace(/^\$\s+/, '');
    if (!clean || BARE_PHRASES.has(clean.toLowerCase())) return null;
    const match = /^([A-Za-z0-9_./-]+)(\s+)([\s\S]+)$/.exec(clean);
    if (!match) {
      return { verb: clean, separator: '', isCommand: true };
    }
    return {
      verb: match[1],
      separator: match[2],
      target: match[3],
      targetKind: 'code',
      isCommand: true,
    };
  }

  // Multi-line batch URL fetches (`2 URLs:\n• https://...`) -> one clean row.
  const batchUrls = /^(\d+\s+URLs?):\s*\n([\s\S]+)$/i.exec(trimmed);
  if (batchUrls) {
    const items = batchUrls[2].split('\n').map(compactUrlHost).filter(Boolean);
    if (items.length) {
      const shown = items.slice(0, 3).join(', ');
      const more = items.length > 3 ? ` +${items.length - 3}` : '';
      return {
        verb: batchUrls[1],
        separator: ' · ',
        target: `${shown}${more}`,
        targetKind: 'code',
      };
    }
  }

  // Multi-line batch web searches (`3 searches:\n• q1\n• q2`) -> one clean row.
  const batchSearches = /^(\d+\s+searches?):\s*\n([\s\S]+)$/i.exec(trimmed);
  if (batchSearches) {
    const items = batchSearches[2]
      .split('\n')
      .map(line => line.trim().replace(/^•\s*/, ''))
      .filter(Boolean);
    if (items.length) {
      const shown = items.slice(0, 3).join(' · ');
      const more = items.length > 3 ? ` +${items.length - 3}` : '';
      return {
        verb: batchSearches[1],
        separator: ' · ',
        target: `${shown}${more}`,
        targetKind: 'text',
      };
    }
  }

  if (BARE_PHRASES.has(trimmed.toLowerCase())) return null;

  // Multi-file reads / batch pattern searches (`Read 3 files: ...`, `Search 4 patterns: ...`).
  const multiMatch = /^(Read\s+\d+\s+files?|Search\s+\d+\s+patterns?|Find\s+\d+\s+patterns?|Search\s+tools|Repo\s+map|Code\s+symbols|Git\s+diff(?:\s+--staged)?|Git\s+log|Poll(?:\s+\d+\s+handles)?|Kill|Apply\s+patch|Download\s+to\s+server|Create\s+worktree|Remove\s+worktree)(:\s*|\s+)([\s\S]+)$/i.exec(trimmed);
  if (multiMatch && multiMatch[3].trim()) {
    const verb = multiMatch[1];
    const separator = multiMatch[2];
    const rest = multiMatch[3].trim();
    if (/^Apply\s+patch$/i.test(verb)) {
      const path = splitPathDisplay(rest);
      if (path) {
        return { verb, separator, pathDir: path.pathDir, pathFile: path.pathFile };
      }
    }
    return { verb, separator, target: rest, targetKind: 'code' };
  }

  // Move: `Move src → dst`
  const moveMatch = /^(Move)(\s+)(\S+\s*→\s*\S+)$/i.exec(trimmed);
  if (moveMatch) {
    return { verb: moveMatch[1], separator: moveMatch[2], target: moveMatch[3], targetKind: 'code' };
  }

  // Single-verb filesystem calls: Read / Write / Edit / Patch / Delete / List / Insert into
  const fsMatch = /^(Insert\s+into|Read\s+local\s+file|Write\s+local\s+file|List\s+local\s+files|Open\s+on\s+desktop|Read|Write|Edit|Patch|Delete|List)(:\s*|\s+)([\s\S]+)$/i.exec(trimmed);
  if (fsMatch && SINGLE_PATH_TOOLS.test(fsMatch[1])) {
    const verb = fsMatch[1];
    const separator = fsMatch[2];
    let rest = fsMatch[3].trim();
    let scope = '';
    let range = '';
    const descMatch = DESC_TAIL.exec(rest);
    if (descMatch) {
      scope = descMatch[1];
      rest = rest.slice(0, descMatch.index).trim();
    }
    const rangeMatch = RANGE_TAIL.exec(rest);
    if (rangeMatch) {
      range = rangeMatch[1];
      rest = rest.slice(0, rangeMatch.index).trim();
    }
    const split = splitPathDisplay(rest);
    if (split) {
      return {
        verb,
        separator,
        pathDir: split.pathDir,
        pathFile: split.pathFile,
        range: range || undefined,
        scope: scope || undefined,
      };
    }
    if (rest) {
      return {
        verb,
        separator,
        target: rest,
        targetKind: 'code',
        range: range || undefined,
        scope: scope || undefined,
      };
    }
  }

  // Search / Find single pattern: `Search /foo/ in src`, `Find **/*.ts in frontend`
  const searchMatch = /^(Search|Find|Grep)(\s+)([\s\S]+)$/i.exec(trimmed);
  if (searchMatch && searchMatch[3].trim()) {
    const verb = searchMatch[1];
    const separator = searchMatch[2];
    let rest = searchMatch[3].trim();
    let scope = '';
    const scopeMatch = SCOPE_TAIL.exec(rest);
    if (scopeMatch) {
      scope = scopeMatch[1];
      rest = rest.slice(0, scopeMatch.index).trim();
    }
    if (rest) {
      return {
        verb,
        separator,
        target: rest,
        targetKind: 'code',
        scope: scope || undefined,
      };
    }
  }

  // Chinese leading verbs: 读取 / 搜索 / 查找 / 列表 / 编辑 / 写入 / 应用补丁 / 删除 / 运行 / 执行 / 查看 / 获取
  const zhMatch = /^(读取|搜索|查找|列表|编辑|写入|应用补丁|删除|运行|执行|查看|获取)([\s:：]+)([\s\S]+)$/.exec(trimmed);
  if (zhMatch && zhMatch[3].trim()) {
    const rest = zhMatch[3].trim();
    const split = splitPathDisplay(rest);
    if (split) {
      return { verb: zhMatch[1], separator: zhMatch[2], pathDir: split.pathDir, pathFile: split.pathFile };
    }
    return { verb: zhMatch[1], separator: zhMatch[2], target: rest, targetKind: 'code' };
  }

  return null;
}

/* ---- Panel activity breakdown ----------------------------------------- */

export interface ToolPanelActivityBreakdown {
  readonly read: number;
  readonly run: number;
  readonly edit: number;
  readonly other: number;
}

export function summarizePanelActivity(
  tools: ReadonlyArray<{ readonly name?: string; readonly round?: unknown; readonly source?: unknown }>,
): ToolPanelActivityBreakdown {
  let read = 0;
  let run = 0;
  let edit = 0;
  let other = 0;
  for (const item of tools) {
    const round = record(item.round);
    const source = record(item.source);
    const toolName = text(round.toolName) || text(item.name) || text(source.name) || text(source.toolName);
    const bucket: ToolFilterBucket = toolFilterBucketOf(toolName);
    if (bucket === 'read') read += 1;
    else if (bucket === 'run') run += 1;
    else if (bucket === 'edit') edit += 1;
    else other += 1;
  }
  return Object.freeze({ read, run, edit, other });
}

/* ---- Burst read-only exploration grouping (>=3 consecutive in 1 round) - */

const TERMINAL_DONE = new Set(['done', 'completed', 'complete', 'success', 'succeeded', 'ok', 'settled']);
const ACTIVE_STATUS = new Set(['searching', 'executing', 'running', 'pending', 'queued', 'active', 'background']);

const READ_SHELL_CMDS = new Set([
  'cat', 'head', 'tail', 'nl', 'wc', 'cut', 'uniq', 'tr', 'ls', 'tree', 'stat',
  'file', 'pwd', 'realpath', 'readlink', 'dirname', 'basename', 'which', 'echo',
  'printf', 'date', 'uname', 'id', 'whoami', 'ps', 'pgrep', 'df', 'du', 'free',
  'env', 'printenv', 'jq', 'true', ':',
]);
const SEARCH_SHELL_CMDS = new Set(['grep', 'egrep', 'fgrep', 'rg', 'ag', 'ack', 'fd']);
const SAFE_GIT_SUBS = new Set([
  'status', 'diff', 'log', 'show', 'grep', 'ls-files', 'rev-parse', 'describe',
  'blame', 'shortlog', 'ls-tree', 'cat-file', 'show-ref', 'for-each-ref', 'branch',
  'tag', 'worktree',
]);

function isSafeReadOnlyShell(cmd: string): 'read' | 'search' | null {
  if (!cmd || cmd.length > 4000) return null;
  if (/[`]|[$]\(|<\(|<<|>>|&(?!&|>\s*\/dev\/null)|(?<![12&])>(?!\s*\/dev\/null|&1)/.test(cmd)) {
    return null;
  }
  const parts = cmd.split(/&&|\|\||[|;\n]/).map(s => s.trim()).filter(Boolean);
  if (!parts.length) return null;
  let kind: 'read' | 'search' = 'read';
  for (const part of parts) {
    const tokens = part.split(/\s+/).filter(Boolean);
    if (!tokens.length) return null;
    let i = 0;
    while (i < tokens.length && /^[A-Za-z_][A-Za-z0-9_]*=/.test(tokens[i])) i += 1;
    if (i >= tokens.length) return null;
    const base = tokens[i].split('/').pop() ?? '';
    const args = tokens.slice(i + 1);
    if (SEARCH_SHELL_CMDS.has(base)) {
      if (base === 'rg' && args.some(a => /^--pre/.test(a))) return null;
      if (base === 'fd' && args.some(a => /^(?:-x|-X|--exec)$/.test(a))) return null;
      kind = 'search';
      continue;
    }
    if (base === 'git') {
      let j = 0;
      while (j < args.length && (args[j] === '-C' || args[j] === '-c' || args[j] === '--no-pager' || args[j] === '-P')) {
        j += args[j] === '-C' || args[j] === '-c' ? 2 : 1;
      }
      const sub = args[j] ?? '';
      if (!SAFE_GIT_SUBS.has(sub)) return null;
      if (sub === 'worktree' && args[j + 1] !== 'list') return null;
      if (sub === 'branch' && args.slice(j + 1).some(a => /^-[dDmMcCf]|^--(delete|move|copy|force)/.test(a))) return null;
      if (sub === 'tag' && args.slice(j + 1).some(a => /^-[dasf]|^--(delete|annotate|sign|force)/.test(a))) return null;
      if (sub === 'grep') kind = 'search';
      continue;
    }
    if (base === 'sed') {
      if (args.some(a => /^-i|^--in-place/.test(a)) || !args.some(a => a === '-n')) return null;
      continue;
    }
    if (base === 'find') {
      if (args.some(a => /^-(?:delete|exec|execdir|ok|okdir|fprint)/.test(a))) return null;
      continue;
    }
    if (base === 'cd' || READ_SHELL_CMDS.has(base)) continue;
    return null;
  }
  return kind;
}

export type ExplorationCategory = 'read' | 'search' | 'command';

export interface ExplorationRun {
  readonly id: string;
  readonly blockIds: readonly string[];
  readonly readCount: number;
  readonly searchCount: number;
  readonly commandCount: number;
  readonly previewTargets: readonly string[];
}

function roundOfBlock(block: { readonly round?: unknown; readonly source?: unknown }): UnknownRecord {
  if (block.round && typeof block.round === 'object') return record(block.round);
  const source = record(block.source);
  const origin = record(source._round);
  const result = record(source.result);
  return { ...origin, ...source, status: source.status ?? result.status ?? origin.status };
}

function explorationCategory(block: { readonly round?: unknown; readonly source?: unknown }): ExplorationCategory | null {
  const round = roundOfBlock(block);
  if (!Object.keys(round).length) return null;
  if (round._programSynthetic === true || Boolean(round.parentToolCallId)
    || Boolean(round._artifactOrigin) || round._peerInject === true
    || round._background === true || round.background === true
    || round.backgrounded === true || round.detached === true) {
    return null;
  }
  if (hasAcceptedWorkUnit(round)) return null;
  const status = text(round.status).toLowerCase() || text(record(round.metadata).status).toLowerCase();
  if (!status || ACTIVE_STATUS.has(status) || !TERMINAL_DONE.has(status)) return null;
  const attention = toolRoundAttention(round);
  if (attention === 'error' || attention === 'active' || attention === 'interactive') return null;
  const results = Array.isArray(round.results) ? round.results : [];
  for (const res of results) {
    const r = record(res);
    if (r.is_error === true || r.isError === true) return null;
    if (r.exitCode !== undefined && r.exitCode !== null && Number(r.exitCode) !== 0) return null;
    if (r.backgrounded === true || r.background === true) return null;
  }
  const rawName = text(round.toolName);
  const leaf = (rawName.split('__').pop() ?? rawName).toLowerCase();
  if (leaf === 'run_command' || leaf === 'shell' || leaf === 'bash' || leaf === 'exec_command') {
    const args = parseArgs(round.toolArgs);
    const cmd = text(args.command) || text(args.cmd) || text(round.command);
    const kind = isSafeReadOnlyShell(cmd);
    return kind === 'search' ? 'search' : kind === 'read' ? 'command' : null;
  }
  if (attention !== 'routine') return null;
  if (/search|grep|find|glob|lookup/.test(leaf)) return 'search';
  return 'read';
}

function roundScopeKey(block: { readonly round?: unknown; readonly source?: unknown }): string | null {
  const round = roundOfBlock(block);
  const source = record(block.source);
  const origin = record(source._round);
  const llmRound = round.llmRound ?? source.llmRound ?? origin.llmRound;
  if (typeof llmRound !== 'number' && typeof llmRound !== 'string') return null;
  const taskId = text(round.taskId ?? source.taskId ?? origin.taskId);
  const attemptId = text(round.attemptId ?? source.attemptId ?? origin.attemptId);
  return `${taskId}|${attemptId}|${String(llmRound)}`;
}

function shortPreviewTarget(block: ConversationBlockViewModel): string {
  const identity = toolSummaryIdentity(block);
  const raw = identity.target.trim();
  if (!raw) return '';
  const first = raw.split(/[,;\n]/, 1)[0].trim();
  if (!first) return '';
  const withoutRange = first.replace(/\s+L\d+(?:-\d+|\+)?$/, '');
  const base = withoutRange.includes('/') ? (withoutRange.split('/').pop() || withoutRange) : withoutRange;
  return base.length > 28 ? `${base.slice(0, 27)}…` : base;
}

/**
 * Fold only genuine parallel read-only bursts (>=3 consecutive settled
 * read-only calls inside one model round). Keeps 1-2 call steps directly
 * visible so the list never fragments into tiny 2-item folds.
 */
export function selectExplorationRuns(
  blocks: ReadonlyArray<{ readonly kind: string; readonly blockId?: string; readonly round?: unknown; readonly source?: unknown }>,
): readonly ExplorationRun[] {
  const runs: ExplorationRun[] = [];
  let current: {
    id: string;
    scopeKey: string;
    blockIds: string[];
    readCount: number;
    searchCount: number;
    commandCount: number;
    previews: string[];
  } | null = null;
  const flush = (): void => {
    if (current && current.blockIds.length >= 3) {
      runs.push(Object.freeze({
        id: current.id,
        blockIds: Object.freeze([...current.blockIds]),
        readCount: current.readCount,
        searchCount: current.searchCount,
        commandCount: current.commandCount,
        previewTargets: Object.freeze([...current.previews]),
      }));
    }
    current = null;
  };
  for (const entry of blocks) {
    if (entry.kind !== 'tool' || typeof entry.blockId !== 'string' || !entry.blockId) {
      flush();
      continue;
    }
    const cat = explorationCategory(entry);
    if (!cat) { flush(); continue; }
    const scopeKey = roundScopeKey(entry);
    if (!scopeKey) { flush(); continue; }
    if (current && current.scopeKey !== scopeKey) flush();
    current ??= {
      id: `inspection:${entry.blockId}`,
      scopeKey,
      blockIds: [],
      readCount: 0,
      searchCount: 0,
      commandCount: 0,
      previews: [],
    };
    current.blockIds.push(entry.blockId);
    if (cat === 'read') current.readCount += 1;
    else if (cat === 'search') current.searchCount += 1;
    else current.commandCount += 1;
    if (current.previews.length < 3) {
      const preview = shortPreviewTarget(entry as ConversationBlockViewModel);
      if (preview && !current.previews.includes(preview)) current.previews.push(preview);
    }
  }
  flush();
  return runs;
}
