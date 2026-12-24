/**
 * Objective Proof-of-Work & Verification Receipt derived strictly from
 * authoritative Turn tool rounds, file-change receipts, and route metadata.
 *
 * Pure module: zero DOM, zero network/storage side effects, WeakMap-memoized
 * per immutable ConversationTurnViewModel.
 *
 * Honesty contract:
 *   - Never claims a turn is "verified" from prose alone.
 *   - Edits followed by zero post-edit checks with exit evidence surface as
 *     `unverified` (with `needsVerification: true` on completed turns).
 *   - Any unresolved diagnostic or failed verification command surfaces as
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
  'error', 'failed', 'timeout', 'rejected', 'blocked', 'aborted', 'cancelled', 'canceled', 'interrupted',
]);

/** Match executable positions, never mentions in arguments, source text or output. */
const CHECK_PATTERNS = [
  /^cargo\s+(?:test|check|clippy|build|nextest\s+run|fmt\s+(?:--\s+)?--check)(?:\s|$)/,
  /^(?:npm|pnpm|yarn|bun)\s+(?:run\s+)?(?:test|check|build|lint|typecheck|verify)(?::[\w:-]+)?(?:\s|$)/,
  /^(?:(?:npx|(?:npm|pnpm|yarn|bun)\s+exec)\s+)?(?:vitest|jest|tsc|eslint|playwright\s+test|biome\s+(?:lint|check|ci))(?:\s|$)/,
  /^(?:pytest|unittest|mypy|pyright|ruff\s+check|flake8|pylint|rspec|phpunit)(?:\s|$)/,
  /^(?:go\s+(?:test|vet|build)|make\s+(?:test|check|ci|lint|verify|smoke|build)|rustc|gcc|g\+\+|clang|cmake\s+--build|ctest)(?:\s|$)/,
  /^(?:mvn\s+(?:test|verify|compile)|gradle\s+(?:test|check|build)|dotnet\s+(?:test|build)|mix\s+test|zig\s+(?:test|build))(?:\s|$)/,
  /^python3?\s+(?:-[BIOqsu]+\s+)*-m\s+(?:pytest|unittest|py_compile)(?:\s|$)/,
  /^(?:node\s+(?:--test|--check)|(?:sh|bash|zsh)\s+-n)(?:\s|$)/,
];

function isExplicitCheck(command: string): boolean {
  // Only admit simple checks and success-dependent chains. A pipeline, fallback,
  // or trailing command can mask the check's actual exit code.
  if (/[|;\r\n`#$]/.test(command)) return false;
  const parts = command.split('&&').map(part => part.trim());
  if (/^cd\s+(?:"[^"]+"|'[^']+'|[^\s&]+)$/.test(parts[0])) parts.shift();
  return parts.length > 0 && parts.every(part => {
    const check = part.replace(/^(?:[A-Za-z_]\w*=\S+\s+)+/, '');
    if (part.includes('&') || /\s(?:--help|--version|-h|--dry-run|--list|--collect-only)(?:\s|$)/.test(check)) return false;
    return CHECK_PATTERNS.some(pattern => pattern.test(check));
  });
}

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
): { passed: boolean; exitCode: number | null } | null {
  const round = record(block.round);
  const attention = toolRoundAttention(round);
  const results = Array.isArray(round.results) ? round.results : [];
  const candidates = [round, ...results];
  if (block.kind === 'tool') candidates.push(record(block.result));
  let exitCode: number | null = null;
  let failed = attention === 'error';
  if (attention === 'active') return null;
  for (const item of candidates) {
    const r = record(item);
    const status = text(r.status).toLowerCase();
    const rawCode = r.exitCode ?? r.exit_code;
    if (ACTIVE_STATUSES.has(status) || r.backgrounded === true || r.background === true
        || rawCode === 'background') return null;
    const code = typeof rawCode === 'string' && /^-?\d+$/.test(rawCode.trim())
      ? Number(rawCode) : rawCode;
    // Preserve the first failing exit even if another result reports zero.
    if (typeof code === 'number' && Number.isSafeInteger(code) && !exitCode) exitCode = code;
    if (FAILED_STATUSES.has(status) || FAILED_STATUSES.has(text(r.badge).toLowerCase())
        || text(r.type).toLowerCase() === 'error' || r.is_error === true || r.isError === true
        || r.rejected === true || r.notRun === true || r.timed_out === true || Boolean(r.error)) failed = true;
  }
  // Tool completion alone says nothing about the process exit status.
  if (exitCode === null && !failed) return null;
  return { passed: !failed && exitCode === 0, exitCode };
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
    key: string;
    passed: boolean;
    exitCode: number | null;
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
      if (!isExplicitCheck(cmd)) return;
      const outcome = evaluateCommandOutcome(block);
      if (!outcome) return;
      const key = JSON.stringify([args.workspace, args.cwd, cmd]);
      rawCommands.push({ index, command: cmd, key, ...outcome });
    } else if (cat === 'read' || cat === 'search' || cat === 'web') {
      readCount += 1;
    }
  });

  const editCount = Math.max(fileChangesCount, editedPathSet.size, editToolCount);
  const verificationCommands: VerificationCommandEvidence[] = [];
  // Keep the full history for display. Only a settled retry of the same check
  // in the same location can supersede a failure, even across edits.
  const failures = new Set<string>();
  let hasPassingCheck = false;
  for (const entry of rawCommands) {
    const afterLastEdit = lastEditIndex >= 0 && entry.index > lastEditIndex;
    if (entry.passed) {
      failures.delete(entry.key);
      if (!editCount || afterLastEdit) hasPassingCheck = true;
    } else {
      failures.add(entry.key);
    }
    verificationCommands.push(Object.freeze({
      command: entry.command,
      label: compactCommandLabel(entry.command),
      passed: entry.passed,
      exitCode: entry.exitCode,
      afterLastEdit,
    }));
  }

  const unresolvedSyntaxError = lastSyntaxErrorIndex >= 0 && lastSyntaxErrorIndex >= lastEditIndex;
  let status: VerificationStatus;
  if (unresolvedSyntaxError || failures.size > 0) {
    status = 'failed';
  } else if (hasPassingCheck) {
    status = 'verified';
  } else {
    status = editCount > 0 ? 'unverified' : 'inspected';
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
