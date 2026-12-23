/**
 * Objective Proof-of-Work & Verification Receipt derived strictly from
 * authoritative Turn tool rounds, file-change receipts, and route metadata.
 *
 * Pure module: zero DOM, zero network/storage side effects, WeakMap-memoized
 * per immutable ConversationTurnViewModel.
 *
 * Honesty contract:
 *   - Never claims a turn is "verified" from prose alone.
 *   - Edits followed by zero post-edit verification/command checks surface as
 *     `unverified` (with `needsVerification: true` on completed turns).
 *   - Any failed post-edit check or failing verification command surfaces as
 *     `failed`.
 *   - Read-only turns with tool/search activity surface as `inspected`.
 *   - Pure prose turns with zero tool calls and zero file changes return `null`
 *     so casual chat stays completely uncluttered.
 */
import { asRecordOrEmpty as record, asString as text } from '../../core/value-guards';
import { toolCategoryOf } from './tool-summary-identity';
import { toolRoundAttention } from './tool-execution-groups';
import type { ConversationBlockViewModel, ConversationTurnViewModel } from './view-model/types';

export type VerificationStatus = 'verified' | 'failed' | 'unverified' | 'inspected';

export interface VerificationCommandEvidence {
  readonly command: string;
  readonly label: string;
  readonly passed: boolean;
  readonly exitCode: number | null;
  readonly afterLastEdit: boolean;
}

export interface TurnVerificationReceipt {
  readonly status: VerificationStatus;
  readonly readCount: number;
  readonly editCount: number;
  readonly commandCount: number;
  readonly errorCount: number;
  readonly verificationCommands: readonly VerificationCommandEvidence[];
  readonly editedPaths: readonly string[];
  readonly syntaxErrorsDetected: boolean;
  readonly rerouted: boolean;
  readonly rerouteSummary?: string;
  readonly needsVerification: boolean;
}

const SHELL_TOOLS = new Set([
  'run_command', 'code_exec', 'bash_exec', 'shell', 'bash',
  'exec_command', 'desktop_run_command',
]);

const FILE_EDIT_TOOLS = new Set([
  'edit_file', 'multi_edit', 'write_file', 'desktop_write_file',
  'apply_diff', 'apply_diffs', 'apply_patch', 'patch_file',
  'insert_content', 'insert_contents', 'delete_file', 'move_file',
  'create_file',
]);

const ACTIVE_STATUSES = new Set([
  'pending', 'running', 'executing', 'searching', 'queued', 'active', 'background',
]);

const FAILED_STATUSES = new Set([
  'error', 'failed', 'timeout', 'rejected', 'blocked',
]);

/** Patterns identifying explicit build, test, lint, typecheck, or syntax verification commands. */
const VERIFICATION_CMD_RE = /\b(?:cargo\s+(?:test|check|clippy|build|fmt|nextest)|(?:npm|pnpm|yarn|bun)\s+(?:test|run\s+(?:test|check|build|lint|typecheck|verify)|exec\s+(?:vitest|jest|tsc|eslint))|npx\s+(?:vitest|jest|tsc|eslint|playwright)|vitest|jest|pytest|unittest|mypy|pyright|ruff|flake8|pylint|eslint|biome|tsc\b|go\s+(?:test|vet|build)|make\s+(?:test|check|ci|lint|fmt|verify|smoke|build)|rustc|gcc|g\+\+|clang|cmake|ctest|mvn\s+(?:test|verify|compile)|gradle\s+(?:test|check|build)|dotnet\s+(?:test|build)|rspec|phpunit|mix\s+test|zig\s+(?:test|build)|python3?\s+(?:-\w+\s+)*-m\s+(?:pytest|unittest|py_compile)|node\s+(?:--test|--check)|(?:sh|bash|zsh)\s+-n)\b/i;

/** Commands that only inspect state without verifying code/build/tests. */
const PURE_INSPECT_CMD_RE = /^(?:(?:[A-Za-z_][A-Za-z0-9_]*=\S+\s+)*(?:cd|pwd|ls|cat|head|tail|nl|wc|stat|file|find|rg|grep|egrep|fgrep|fd|tree|which|echo|printf|date|uname|id|whoami|env|printenv|git\s+(?:status|diff|log|show|branch|rev-parse|ls-files|grep|worktree\s+list))\b)/i;

const DIAGNOSTIC_HEADERS = [
  '[Diagnostics for ',
  '[LSP Diagnostics for ',
  '[LSP Cross-File Diagnostics ',
] as const;

const LEGACY_SYNTAX_ERROR_RE = /SyntaxError:|error\[E\d{4}\]:/;

/**
 * Exact protocol check matching ToFu's post-edit diagnostic blocks emitted by
 * `packages/tofu-core-rs/src/engine/tools/lsp.rs` (`[Diagnostics for …]`,
 * `[LSP Diagnostics for …]`, `[LSP Cross-File Diagnostics …]`).
 * Returns true only when an `[error]` diagnostic line is present (warnings-only
 * blocks never trigger a false failure).
 */
export function hasPostEditDiagnosticError(output: string): boolean {
  if (!output) return false;
  let inDiagnosticBlock = false;
  for (const rawLine of output.split('\n')) {
    const line = rawLine.replace(/\r$/, '');
    if (DIAGNOSTIC_HEADERS.some(prefix => line.startsWith(prefix))) {
      inDiagnosticBlock = true;
      continue;
    }
    if (inDiagnosticBlock) {
      if (line.startsWith('  ')) {
        if (line.includes('[error]')) return true;
      } else {
        inDiagnosticBlock = false;
      }
    }
  }
  return LEGACY_SYNTAX_ERROR_RE.test(output);
}

function parseArgs(raw: unknown): Record<string, unknown> {
  if (typeof raw === 'string' && raw.length <= 120_000) {
    try { return record(JSON.parse(raw)); } catch { return {}; }
  }
  return record(raw);
}

function compactCommandLabel(raw: string): string {
  const singleLine = raw.replace(/\s+/g, ' ').trim();
  if (!singleLine) return 'command';
  // Strip leading `cd <dir> &&` boilerplate to reveal the actual check command.
  const withoutCd = singleLine.replace(/^cd\s+(?:"[^"]+"|'[^']+'|\S+)\s*&&\s*/, '');
  const candidate = withoutCd || singleLine;
  return candidate.length > 48 ? `${candidate.slice(0, 47)}…` : candidate;
}

function isPureReadCommand(cmd: string): boolean {
  const parts = cmd.split(/&&|\|\||[|;\n]/).map(s => s.trim()).filter(Boolean);
  if (!parts.length) return true;
  return parts.every(part => PURE_INSPECT_CMD_RE.test(part) && !VERIFICATION_CMD_RE.test(part));
}

function extractEditedPathsFromBlock(block: Extract<ConversationBlockViewModel, { kind: 'tool' | 'program' }>): string[] {
  const round = record(block.round);
  const args = parseArgs(block.kind === 'tool' ? (block.input ?? round.toolArgs) : round.toolArgs);
  const paths: string[] = [];
  const push = (val: unknown): void => {
    const clean = text(val).trim();
    if (clean) paths.push(clean);
  };
  push(args.path);
  push(args.file_path);
  push(args.destination);
  push(args.to);
  if (Array.isArray(args.edits)) {
    for (const item of args.edits) push(record(item).path);
  }
  const results = Array.isArray(round.results) ? round.results : [];
  for (const res of results) {
    const r = record(res);
    push(r.path);
    if (Array.isArray(r.editSummaries)) {
      for (const s of r.editSummaries) push(record(s).path);
    }
  }
  return paths;
}

function evaluateCommandOutcome(
  block: Extract<ConversationBlockViewModel, { kind: 'tool' | 'program' }>,
): { settled: boolean; passed: boolean; exitCode: number | null } {
  const round = record(block.round);
  const status = (
    text(round.status)
    || (block.kind === 'tool' ? text(block.result?.status) : '')
  ).toLowerCase();
  if (ACTIVE_STATUSES.has(status)) {
    return { settled: false, passed: false, exitCode: null };
  }
  const results = Array.isArray(round.results) ? round.results : [];
  let exitCode: number | null = null;
  let resultFailed = false;
  for (const item of results) {
    const r = record(item);
    if (r.backgrounded === true || r.background === true) {
      return { settled: false, passed: false, exitCode: null };
    }
    if (r.exitCode !== undefined && r.exitCode !== null && r.exitCode !== '' && r.exitCode !== 'background') {
      const code = Number(r.exitCode);
      if (Number.isFinite(code)) {
        exitCode = code;
        if (code !== 0) resultFailed = true;
      }
    }
    if (r.is_error === true || r.isError === true || r.rejected === true || r.notRun === true) {
      resultFailed = true;
    }
    const badge = text(r.badge).toLowerCase();
    if (FAILED_STATUSES.has(badge) || text(r.type).toLowerCase() === 'error') {
      resultFailed = true;
    }
  }
  const attention = toolRoundAttention(round);
  const failed = resultFailed || FAILED_STATUSES.has(status) || attention === 'error';
  return {
    settled: true,
    passed: !failed,
    exitCode: exitCode ?? (failed ? null : 0),
  };
}

function toolResultText(block: Extract<ConversationBlockViewModel, { kind: 'tool' | 'program' }>): string {
  const round = record(block.round);
  const parts: string[] = [];
  if (typeof round.toolContent === 'string') parts.push(round.toolContent);
  if (block.kind === 'tool' && typeof block.result?.content === 'string') {
    parts.push(block.result.content);
  }
  return parts.join('\n');
}

const receiptCache = new WeakMap<ConversationTurnViewModel, TurnVerificationReceipt | null>();

/** Compute a deterministic, memoized Proof-of-Work & Verification Receipt for one Turn. */
export function summarizeTurnVerification(
  turn: ConversationTurnViewModel,
): TurnVerificationReceipt | null {
  if (receiptCache.has(turn)) return receiptCache.get(turn)!;

  let readCount = 0;
  let editToolCount = 0;
  let commandCount = 0;
  let errorCount = 0;
  let lastEditIndex = -1;
  let lastSyntaxErrorIndex = -1;
  let syntaxErrorsDetected = false;
  const editedPathSet = new Set<string>();
  const toolBlocks: Array<Extract<ConversationBlockViewModel, { kind: 'tool' | 'program' }>> = [];
  let fileChangesCount = 0;

  const blocks = Array.isArray(turn?.blocks) ? turn.blocks : [];
  for (const block of blocks) {
    if (block.kind === 'file-changes') {
      fileChangesCount = Math.max(fileChangesCount, block.count || block.files.length);
      for (const file of block.files) {
        if (typeof file.path === 'string' && file.path.trim()) {
          editedPathSet.add(file.path.trim());
        }
      }
    } else if (block.kind === 'tool' || block.kind === 'program') {
      toolBlocks.push(block);
    }
  }

  if (toolBlocks.length === 0 && fileChangesCount === 0) {
    receiptCache.set(turn, null);
    return null;
  }

  const rawCommands: Array<{
    index: number;
    command: string;
    isExplicitCheck: boolean;
    isPureRead: boolean;
    passed: boolean;
    exitCode: number | null;
    settled: boolean;
  }> = [];

  toolBlocks.forEach((block, index) => {
    const round = record(block.round);
    const rawName = text(round.toolName)
      || (block.kind === 'tool' ? block.name : '')
      || text(record(block.source).name);
    const leaf = (rawName.split('__').pop() ?? rawName).toLowerCase();
    const cat = toolCategoryOf(rawName);
    const attention = toolRoundAttention(round);
    if (attention === 'error') errorCount += 1;

    if (FILE_EDIT_TOOLS.has(leaf) || cat === 'edit') {
      const status = (
        text(round.status)
        || (block.kind === 'tool' ? text(block.result?.status) : '')
      ).toLowerCase();
      if (!FAILED_STATUSES.has(status) && attention !== 'error') {
        editToolCount += 1;
        lastEditIndex = index;
        for (const p of extractEditedPathsFromBlock(block)) editedPathSet.add(p);
      }
      if (hasPostEditDiagnosticError(toolResultText(block))) {
        syntaxErrorsDetected = true;
        lastSyntaxErrorIndex = index;
      }
    } else if (SHELL_TOOLS.has(leaf)) {
      commandCount += 1;
      const args = parseArgs(block.kind === 'tool' ? (block.input ?? round.toolArgs) : round.toolArgs);
      const cmd = (text(args.command) || text(args.cmd) || text(round.command)).trim();
      const outcome = evaluateCommandOutcome(block);
      rawCommands.push({
        index,
        command: cmd,
        isExplicitCheck: VERIFICATION_CMD_RE.test(cmd),
        isPureRead: isPureReadCommand(cmd),
        passed: outcome.passed,
        exitCode: outcome.exitCode,
        settled: outcome.settled,
      });
    } else if (cat === 'read' || cat === 'search' || cat === 'web') {
      readCount += 1;
    }
  });

  const editCount = Math.max(fileChangesCount, editedPathSet.size, editToolCount);
  const verificationCommands: VerificationCommandEvidence[] = [];
  for (const entry of rawCommands) {
    if (!entry.settled) continue;
    const afterLastEdit = lastEditIndex >= 0 && entry.index > lastEditIndex;
    // Admit explicit verification commands anywhere, plus any non-read-only command
    // executed after the final file edit as post-edit verification evidence.
    if (entry.isExplicitCheck || (afterLastEdit && !entry.isPureRead) || !entry.passed) {
      verificationCommands.push(Object.freeze({
        command: entry.command,
        label: compactCommandLabel(entry.command),
        passed: entry.passed,
        exitCode: entry.exitCode,
        afterLastEdit,
      }));
    }
  }

  const postEditChecks = verificationCommands.filter(cmd => cmd.afterLastEdit);
  const anyExplicitPassed = verificationCommands.some(cmd => cmd.passed);
  const anyCheckFailed = verificationCommands.some(cmd => !cmd.passed);

  const unresolvedSyntaxError = lastSyntaxErrorIndex >= 0
    && lastSyntaxErrorIndex >= lastEditIndex
    && !postEditChecks.some(cmd => cmd.passed);

  let status: VerificationStatus;
  if (editCount > 0) {
    if (unresolvedSyntaxError
        || postEditChecks.some(cmd => !cmd.passed)
        || (postEditChecks.length === 0 && anyCheckFailed)) {
      status = 'failed';
    } else if (postEditChecks.length > 0 && postEditChecks.every(cmd => cmd.passed)) {
      status = 'verified';
    } else {
      status = 'unverified';
    }
  } else if (anyCheckFailed) {
    status = 'failed';
  } else if (anyExplicitPassed) {
    status = 'verified';
  } else {
    status = 'inspected';
  }

  const modelRoute = turn.metadata?.orchestration?.modelRoute;
  const fallback = turn.metadata?.fallback;
  let rerouted = false;
  let rerouteSummary: string | undefined;
  if (modelRoute?.selectedModel && modelRoute.resolvedModel
      && modelRoute.selectedModel !== modelRoute.resolvedModel) {
    rerouted = true;
    rerouteSummary = `${modelRoute.selectedModel} → ${modelRoute.resolvedModel}`;
  } else if (fallback?.model) {
    rerouted = true;
    rerouteSummary = fallback.from
      ? `${fallback.from} → ${fallback.model}`
      : fallback.model;
  }

  const receipt: TurnVerificationReceipt = Object.freeze({
    status,
    readCount,
    editCount,
    commandCount,
    errorCount,
    verificationCommands: Object.freeze(verificationCommands),
    editedPaths: Object.freeze([...editedPathSet]),
    syntaxErrorsDetected,
    rerouted,
    ...(rerouteSummary ? { rerouteSummary } : {}),
    needsVerification: status === 'unverified' && turn.status === 'completed',
  });
  receiptCache.set(turn, receipt);
  return receipt;
}
