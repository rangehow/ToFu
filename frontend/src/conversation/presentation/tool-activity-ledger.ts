/**
 * Pure activity classification for tool rows.
 *
 * Responsibility: decide which settled read-only calls may fold into one
 * quiet row, and summarize panel activity into read/search, command and edit
 * counts. Entry points: `selectInspectionRuns`, `summarizeToolActivity`,
 * `inspectionCategoryOfRound`. Dependencies: shared value readers plus
 * `toolRoundAttention`/`hasAcceptedWorkUnit` from the tool execution owner.
 * A shell command only counts as inspection when every pipeline segment is a
 * known read-only program with no writing redirection, substitution,
 * background operator or dangerous flag; anything unknown stays visible.
 * No DOM, state or transport.
 */
import { hasAcceptedWorkUnit, toolRoundAttention } from './tool-execution-groups';
import type { ConversationBlockViewModel } from './conversation-view-model';

type UnknownRecord = Readonly<Record<string, unknown>>;

function record(value: unknown): UnknownRecord {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
    ? value as UnknownRecord : {};
}

function text(value: unknown): string {
  return typeof value === 'string' ? value : '';
}

function argsRecord(value: unknown): UnknownRecord {
  if (typeof value === 'string') {
    try {
      return record(JSON.parse(value));
    } catch {
      return {};
    }
  }
  return record(value);
}

function commandText(value: unknown): string {
  const round = record(value);
  const args = argsRecord(round.toolArgs);
  return text(args.command) || text(args.cmd) || text(round.command);
}

function roundValue(block: Extract<ConversationBlockViewModel, { kind: 'tool' | 'program' }>): unknown {
  if (block.round) return block.round;
  const source = block.source as UnknownRecord;
  const origin = record(source._round);
  const result = record(source.result);
  return {
    ...origin,
    ...source,
    status: source.status ?? result.status ?? origin.status,
  };
}

function leafToolName(value: unknown): string {
  const raw = text(record(value).toolName);
  return raw.split('__').pop() ?? raw;
}

function explicitlyRejected(round: UnknownRecord): boolean {
  const args = argsRecord(round.toolArgs);
  return round._programSynthetic === true
    || Boolean(round.parentToolCallId)
    || Boolean(round._artifactOrigin)
    || round._peerInject === true
    || round._background === true
    || round.background === true
    || round.backgrounded === true
    || round.detached === true
    || args.background === true
    || args.run_in_background === true
    || args.detached === true
    || Boolean(args.backgroundCommandId)
    || Boolean(round.backgroundCommandId)
    || Boolean(round.bgId);
}

function failedResult(value: unknown): boolean {
  const round = record(value);
  const results = Array.isArray(round.results) ? round.results : [];
  const candidates = results.length ? results : [round.metadata, round.result].filter(Boolean);
  return candidates.some(candidate => {
    const result = record(candidate);
    if (!result || !Object.keys(result).length) return false;
    if (result.is_error === true || result.isError === true) return true;
    if (result.error !== undefined && result.error !== null && result.error !== false && result.error !== '') {
      return true;
    }
    for (const field of ['exitCode', 'exit_code']) {
      if (result[field] !== undefined && result[field] !== null
          && Number(result[field]) !== 0) return true;
    }
    const status = text(result.status).toLowerCase();
    if (['error', 'failed', 'rejected', 'aborted', 'interrupted', 'cancelled', 'canceled'].includes(status)) {
      return true;
    }
    const metadata = record(result.metadata);
    if (metadata.background === true || metadata.backgrounded === true
        || Boolean(metadata.backgroundCommandId) || Boolean(metadata.bgId)) return true;
    return Object.keys(metadata).length ? failedResult({ results: [metadata] }) : false;
  });
}

const TERMINAL_DONE = new Set(['done', 'completed', 'complete', 'success', 'succeeded', 'ok', 'settled']);
const ACTIVE_STATUS = new Set(['searching', 'executing', 'running', 'pending', 'queued', 'active', 'background']);

function terminalStatus(value: unknown): boolean {
  const round = record(value);
  const status = text(round.status).toLowerCase()
    || text(record(round.metadata).status).toLowerCase();
  return Boolean(status) && !ACTIVE_STATUS.has(status) && TERMINAL_DONE.has(status);
}

function isRunCommand(value: unknown): boolean {
  const name = leafToolName(value);
  return name === 'run_command' || name === 'shell' || name === 'bash'
    || name === 'exec_command' || name === 'desktop_run_command';
}

function categoryName(value: unknown): 'read' | 'search' | null {
  const name = leafToolName(value).toLowerCase();
  if (!name) return null;
  if (/search|grep|find|lookup/.test(name)) return 'search';
  if (/^(list|ls)_|^list|directory/.test(name)) return 'read';
  if (/read|recall|inspect|fetch|view|status|query|get|load|show|describe|screenshot|preview|memory|knowledge/.test(name)) {
    return 'read';
  }
  return null;
}

/* ---- Read-only shell classification ----------------------------------- */

const READ_COMMANDS = new Set([
  'cat', 'head', 'tail', 'nl', 'wc', 'cut', 'uniq', 'tr', 'column', 'fold',
  'ls', 'tree', 'stat', 'file', 'pwd', 'realpath', 'readlink', 'dirname',
  'basename', 'which', 'echo', 'printf', 'date', 'uname', 'id', 'whoami',
  'hostname', 'ps', 'pgrep', 'ss', 'lsof', 'df', 'du', 'free', 'uptime',
  'env', 'printenv', 'jq', 'yq', 'true', ':',
]);
const SEARCH_COMMANDS = new Set(['grep', 'egrep', 'fgrep', 'rg', 'ag', 'ack', 'fd']);
const GIT_READ_SUBCOMMANDS = new Set([
  'status', 'diff', 'log', 'show', 'grep', 'ls-files', 'rev-parse', 'describe',
  'blame', 'shortlog', 'reflog', 'ls-tree', 'cat-file', 'show-ref',
  'for-each-ref', 'diff-tree', 'whatchanged', 'branch', 'tag', 'remote', 'config',
]);

type SegmentKind = 'read' | 'search' | 'command';

/** Split outside quotes and reject any shell construct that can write or execute. */
function splitSegments(command: string): string[] | null {
  const segments: string[] = [];
  let current = '';
  let quote = '';
  let escaped = false;
  for (let index = 0; index < command.length; index += 1) {
    const char = command[index];
    if (quote) {
      current += char;
      if (escaped) { escaped = false; continue; }
      if (char === '\\' && quote === '"') { escaped = true; continue; }
      if (char === quote) quote = '';
      continue;
    }
    if (char === '\\') {
      if (index + 1 >= command.length) return null;
      current += char + command[index + 1];
      index += 1;
      continue;
    }
    if (char === '\'' || char === '"') { quote = char; current += char; continue; }
    if (char === '`') return null;
    if (char === '&' && command[index + 1] === '&') {
      segments.push(current); current = ''; index += 1; continue;
    }
    if (char === '|' && command[index + 1] === '|') {
      segments.push(current); current = ''; index += 1; continue;
    }
    if (char === '|' || char === ';' || char === '\n') {
      segments.push(current); current = ''; continue;
    }
    if (char === '&' && command[index + 1] === '>') {
      const rest = command.slice(index);
      const allowed = /^&>\s*\/dev\/null(?:\s|$)/.exec(rest);
      if (!allowed) return null;
      current += allowed[0];
      index += allowed[0].length - 1;
      continue;
    }
    if (char === '&') return null;
    if (char === '$' && command[index + 1] === '(') return null;
    if (char === '<' && (command[index + 1] === '(' || command[index + 1] === '<')) return null;
    if (char === '>') {
      if (command[index - 1] === '>') return null;
      const rest = command.slice(index);
      const allowed = /^(?:2>&1(?:\s|$)|&>\s*\/dev\/null(?:\s|$)|>&1(?:\s|$)|(?:2|1)?>\s*\/dev\/null(?:\s|$))/.exec(rest);
      if (!allowed) return null;
      current += allowed[0];
      index += allowed[0].length - 1;
      continue;
    }
    current += char;
  }
  if (quote) return null;
  segments.push(current);
  return segments.map(segment => segment.trim()).filter(Boolean);
}

function tokenize(segment: string): string[] | null {
  const tokens: string[] = [];
  let current = '';
  let quote = '';
  let escaped = false;
  let hasToken = false;
  for (const char of segment) {
    if (escaped) {
      current += char; escaped = false; hasToken = true; continue;
    }
    if (quote) {
      if (char === '\\' && quote === '"') { escaped = true; continue; }
      if (char === quote) { quote = ''; continue; }
      current += char; hasToken = true; continue;
    }
    if (char === '\\') { escaped = true; hasToken = true; continue; }
    if (char === '\'' || char === '"') { quote = char; hasToken = true; continue; }
    if (/\s/.test(char)) {
      if (hasToken) { tokens.push(current); current = ''; hasToken = false; }
      continue;
    }
    current += char; hasToken = true;
  }
  if (quote) return null;
  if (hasToken) tokens.push(current);
  return tokens;
}

function hasFlag(tokens: readonly string[], pattern: RegExp): boolean {
  return tokens.some(token => pattern.test(token));
}

function safeGit(tokens: readonly string[]): SegmentKind | null {
  let index = 1;
  while (index < tokens.length) {
    const token = tokens[index];
    if (token === '-C' || token === '-c' || token === '--git-dir' || token === '--work-tree') {
      index += 2; continue;
    }
    if (token.startsWith('--git-dir=') || token.startsWith('--work-tree=')
        || token === '--no-pager' || token === '-P') { index += 1; continue; }
    if (token.startsWith('-')) return null;
    break;
  }
  const subcommand = tokens[index];
  if (!subcommand) return 'read';
  const args = tokens.slice(index + 1);
  if (!GIT_READ_SUBCOMMANDS.has(subcommand)) return null;
  if (hasFlag(args, /^--output(?:=|$)/)) return null;
  if (subcommand === 'grep') return 'search';
  if (subcommand === 'branch') {
    if (hasFlag(args, /^(?:-d|-D|-m|-M|-c|-C|-f|--delete|--move|--copy|--force|--edit-description|--set-upstream-to|--unset-upstream|--track|--create-reflog)$/)) {
      return null;
    }
    const positional = args.filter(token => !token.startsWith('-'));
    return positional.length && !hasFlag(args, /^(?:-l|--list)$/) ? null : 'read';
  }
  if (subcommand === 'tag') {
    if (hasFlag(args, /^(?:-d|-a|-s|-f|--delete|--annotate|--sign|--force|--create-reflog)$/)) return null;
    const positional = args.filter(token => !token.startsWith('-'));
    return positional.length && !hasFlag(args, /^(?:-l|--list)$/) ? null : 'read';
  }
  if (subcommand === 'remote') {
    const first = args.find(token => !token.startsWith('-'));
    return first && !['show', 'get-url'].includes(first) ? null : 'read';
  }
  if (subcommand === 'config') {
    if (hasFlag(args, /^(?:--set|--unset|--unset-all|--add|--replace-all|--remove-section|--rename-section|--edit|-e)$/)) {
      return null;
    }
    const listing = hasFlag(args, /^(?:-l|--list|--get|--get-all|--get-regexp|--name-only)$/);
    const positional = args.filter(token => !token.startsWith('-'));
    return !listing && positional.length > 1 ? null : 'read';
  }
  if (subcommand === 'reflog') {
    const first = args.find(token => !token.startsWith('-'));
    if (first && ['expire', 'delete', 'drop'].includes(first)) return null;
  }
  if (subcommand === 'show-ref' && hasFlag(args, /^(?:-d|--delete)$/)) return null;
  return 'read';
}

function classifySegment(tokens: string[]): SegmentKind | null {
  let index = 0;
  while (index < tokens.length && /^[A-Za-z_][A-Za-z0-9_]*=/.test(tokens[index])) index += 1;
  if (index >= tokens.length) return null;

  for (let guard = 0; guard < 4; guard += 1) {
    const base = tokens[index].split('/').pop() ?? '';
    if (base === 'timeout') {
      let cursor = index + 1;
      while (cursor < tokens.length && tokens[cursor].startsWith('-')) {
        cursor += ['-k', '-s', '--kill-after', '--signal'].includes(tokens[cursor]) ? 2 : 1;
      }
      cursor += 1;
      if (cursor >= tokens.length) return null;
      index = cursor;
      continue;
    }
    if (base === 'env') {
      let cursor = index + 1;
      while (cursor < tokens.length && (tokens[cursor].startsWith('-') || /^[A-Za-z_][A-Za-z0-9_]*=/.test(tokens[cursor]))) {
        cursor += tokens[cursor] === '-u' ? 2 : 1;
      }
      if (cursor >= tokens.length) return 'read';
      index = cursor;
      continue;
    }
    if (base === 'nice' || base === 'command') {
      let cursor = index + 1;
      while (cursor < tokens.length && tokens[cursor].startsWith('-')) cursor += 1;
      if (cursor >= tokens.length) return base === 'command' ? 'read' : null;
      index = cursor;
      continue;
    }
    break;
  }

  const base = tokens[index].split('/').pop() ?? '';
  const args = tokens.slice(index + 1);
  if (!base) return null;
  if (base === 'cd') {
    if (args.length > 1) return null;
    return args.some(arg => arg.startsWith('-') && arg !== '-' && arg !== '--') ? null : 'read';
  }
  if (base === 'sed') {
    if (hasFlag(args, /^(?:-i|-i.*|--in-place)(?:=.*)?$/) || hasFlag(args, /^-[A-Za-z]*i[A-Za-z]*$/)) return null;
    const bounded = args.some(arg => arg === '-n' || /^-[A-Za-z]*n[A-Za-z]*$/.test(arg));
    if (!bounded) return null;
    if (args.some(arg => /(?:^|;)[^;]*\b[weW]\b/.test(arg))) return null;
    if (args.some(arg => /(?:^|[;\n])\s*[0-9$,~+!/]*[wWe](?:\s|$)/.test(arg))) return null;
    return 'read';
  }
  if (base === 'find') {
    if (hasFlag(args, /^(?:-delete|-exec|-execdir|-ok|-okdir|-fprint|-fprint0|-fprintf|-fls)$/)) return null;
    return 'read';
  }
  if (base === 'sort') {
    if (hasFlag(args, /^(?:-o|--output|--compress-program)(?:=|$)/)) return null;
    return 'read';
  }
  if (base === 'date') {
    if (hasFlag(args, /^(?:-s|--set)(?:=|$)/)) return null;
    if (args.some(arg => !arg.startsWith('-') && !arg.startsWith('+'))) return null;
    return 'read';
  }
  if (base === 'hostname') {
    if (hasFlag(args, /^(?:-F|--file|-b)$/)) return null;
    return args.some(arg => !arg.startsWith('-')) ? null : 'read';
  }
  if (base === 'yq') {
    if (hasFlag(args, /^(?:-i|--inplace)(?:=|$)/)) return null;
    return 'read';
  }
  if (SEARCH_COMMANDS.has(base)) {
    if (base === 'rg' && hasFlag(args, /^(?:--pre|--pre-glob)(?:=|$)/)) return null;
    if (base === 'fd' && hasFlag(args, /^(?:-x|-X|--exec)(?:=|$)/)) return null;
    return 'search';
  }
  if (base === 'git') {
    const nested = safeGit(tokens.slice(index));
    if (!nested) return null;
    return nested === 'search' ? 'search' : 'read';
  }
  if (READ_COMMANDS.has(base)) return 'read';
  return null;
}

/** Classify a shell one-liner as read-only inspection; null leaves it visible. */
export function inspectionCommandKind(command: string): 'search' | 'command' | null {
  if (!command || command.length > 8000) return null;
  const segments = splitSegments(command);
  if (!segments || !segments.length) return null;
  let kind: 'search' | 'command' = 'command';
  for (const segment of segments) {
    const tokens = tokenize(segment);
    if (!tokens || !tokens.length) return null;
    const classified = classifySegment(tokens);
    if (!classified) return null;
    if (classified === 'search') kind = 'search';
  }
  return kind;
}

/* ---- Row and batch predicates ----------------------------------------- */

export type InspectionCategory = 'read' | 'search' | 'command';

export interface InspectionRun {
  readonly id: string;
  readonly blockIds: readonly string[];
  readonly readCount: number;
  readonly searchCount: number;
  readonly commandCount: number;
}

export interface ToolActivitySummary {
  readonly inspect: number;
  readonly run: number;
  readonly edit: number;
}

const EDIT_TOOL_NAMES = new Set([
  'write_file', 'edit_file', 'apply_diff', 'apply_diffs', 'insert_content',
  'insert_contents', 'delete_file', 'move_file', 'create_file', 'apply_patch',
  'patch_file', 'create_directory', 'mkdir', 'project_commit',
]);

function isEditRound(value: unknown): boolean {
  const name = leafToolName(value).toLowerCase();
  return EDIT_TOOL_NAMES.has(name)
    || /^(?:write|edit|apply_diff|apply_patch|patch_|delete_file|move_file|create_file|insert_content|replace_file)/.test(name);
}

function isExecutionRound(value: unknown): boolean {
  if (isRunCommand(value)) return true;
  const name = leafToolName(value).toLowerCase();
  return name === 'code_exec' || name === 'browser_execute_js';
}

/**
 * The settled read-only category of one tool round, or null when the call
 * must stay visible as its own row. Fail closed: any write, active/interactive
 * state, failure, accepted work unit, background command, artifact replay,
 * program/gateway member or unrecognized command returns null.
 */
export function inspectionCategoryOfRound(value: unknown): InspectionCategory | null {
  const round = record(value);
  if (!Object.keys(round).length || explicitlyRejected(round)) return null;
  if (hasAcceptedWorkUnit(round) || failedResult(round) || !terminalStatus(round)) return null;
  const attention = toolRoundAttention(round);
  if (attention === 'error' || attention === 'active' || attention === 'interactive') return null;
  if (isRunCommand(round)) {
    const kind = inspectionCommandKind(commandText(round));
    return kind === 'search' ? 'search' : kind === 'command' ? 'command' : null;
  }
  if (isExecutionRound(round)) return null;
  if (attention === 'routine') return categoryName(round) ?? 'read';
  return null;
}

function inspectionCategoryOfBlock(block: Extract<ConversationBlockViewModel, { kind: 'tool' }>): InspectionCategory | null {
  return inspectionCategoryOfRound(roundValue(block));
}

/** Calls fold only inside one producing model round and attempt. */
function inspectionGroupKey(value: unknown, source: unknown = {}): string | null {
  const round = record(value);
  const origin = record(record(source)._round);
  const originSource = record(source);
  const llmRound = round.llmRound ?? originSource.llmRound ?? origin.llmRound;
  if (typeof llmRound !== 'number' && typeof llmRound !== 'string') return null;
  const taskId = round.taskId ?? originSource.taskId ?? origin.taskId;
  const attemptId = round.attemptId ?? originSource.attemptId ?? origin.attemptId;
  return `${text(taskId)}|${text(attemptId)}|${String(llmRound)}`;
}

/**
 * Consecutive settled read-only tool rows of one mounted order. An underline
 * block (prose, reasoning, failure, program, accepted work, any other tool)
 * ends the run; a run needs at least two members.
 */
export function selectInspectionRuns(
  blocks: ReadonlyArray<{ readonly kind: string; readonly blockId?: string; readonly round?: unknown; readonly source?: unknown }>,
): readonly InspectionRun[] {
  const runs: InspectionRun[] = [];
  let current: {
    id: string; groupKey: string; blockIds: string[];
    readCount: number; searchCount: number; commandCount: number;
  } | null = null;
  const flush = (): void => {
    if (current && current.blockIds.length >= 2) {
      runs.push(Object.freeze({
        id: current.id,
        blockIds: Object.freeze([...current.blockIds]),
        readCount: current.readCount,
        searchCount: current.searchCount,
        commandCount: current.commandCount,
      }));
    }
    current = null;
  };
  for (const entry of blocks) {
    if (entry.kind !== 'tool' || typeof entry.blockId !== 'string' || !entry.blockId) {
      flush();
      continue;
    }
    const category = inspectionCategoryOfBlock(entry as Extract<ConversationBlockViewModel, { kind: 'tool' }>);
    if (!category) {
      flush();
      continue;
    }
    const groupKey = inspectionGroupKey(
      roundValue(entry as Extract<ConversationBlockViewModel, { kind: 'tool' }>), entry.source);
    if (!groupKey) { flush(); continue; }
    if (current && current.groupKey !== groupKey) flush();
    current ??= {
      id: `inspection:${entry.blockId}`, groupKey,
      blockIds: [],
      readCount: 0,
      searchCount: 0,
      commandCount: 0,
    };
    current.blockIds.push(entry.blockId);
    if (category === 'read') current.readCount += 1;
    else if (category === 'search') current.searchCount += 1;
    else current.commandCount += 1;
  }
  flush();
  return runs;
}

function activityBucket(value: unknown): keyof ToolActivitySummary | null {
  const round = record(value);
  if (!Object.keys(round).length) return null;
  if (isExecutionRound(round)) {
    return isRunCommand(round) && inspectionCommandKind(commandText(round)) ? 'inspect' : 'run';
  }
  if (isEditRound(round)) return 'edit';
  const name = leafToolName(round).toLowerCase();
  if (categoryName(round) || name === 'read_files' || name === 'read_tool_artifact'
      || name === 'list_dir' || name === 'search_tool_artifact') return 'inspect';
  return toolRoundAttention(round) === 'routine' ? 'inspect' : null;
}

/** Semantic panel breakdown over the panel's tool rounds. */
export function summarizeToolActivity(values: ReadonlyArray<unknown>): ToolActivitySummary {
  let inspect = 0;
  let run = 0;
  let edit = 0;
  for (const value of values) {
    const bucket = activityBucket(value);
    if (bucket === 'inspect') inspect += 1;
    else if (bucket === 'run') run += 1;
    else if (bucket === 'edit') edit += 1;
  }
  return Object.freeze({ inspect, run, edit });
}
