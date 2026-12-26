/**
 * Authoritative shadow-git checkpoint API client & unified-diff hunk parser
 * for the Diff Review Drawer surface.
 *
 * Talks strictly to the contracted API v4 routes:
 * - GET  /api/v4/conversations/:conv_id/checkpoints
 * - GET  /api/v4/conversations/:conv_id/checkpoints/:checkpoint_id/diff
 * - POST /api/v4/conversations/:conv_id/checkpoints/:checkpoint_id/revert-file
 * - POST /api/v4/conversations/:conv_id/checkpoints/:checkpoint_id/rewind
 */
import {
  buildWordDiffSpansPair,
  type DiffHunkItem,
  type DiffRowModel,
  type DiffTextSpan,
} from '../../conversation/presentation/diff-highlight';
import type { DiffFileReviewEntry } from './view';

export type CheckpointCompareMode = 'parent' | 'workspace';

export interface WorkspaceCheckpointFileStat {
  readonly path: string;
  readonly status: string;
  readonly insertions: number;
  readonly deletions: number;
}

export interface WorkspaceCheckpointRecord {
  readonly id: string;
  readonly seq: number;
  readonly label: string;
  readonly turnId: string | null;
  readonly parentId: string | null;
  readonly summary: string | null;
  readonly timestampMs: number;
  readonly treeOid: string;
  readonly commitOid: string;
  readonly fileCount: number;
  readonly changedFiles: number;
  readonly insertions: number;
  readonly deletions: number;
  readonly files: readonly WorkspaceCheckpointFileStat[];
}

export interface WorkspaceCheckpointListResponse {
  readonly conversationId: string;
  readonly workspace: string | null;
  readonly hasWorkspace: boolean;
  readonly count: number;
  readonly checkpoints: readonly WorkspaceCheckpointRecord[];
}

export interface WorkspaceCheckpointDiffFile {
  readonly path: string;
  readonly status: string;
  readonly additions: number;
  readonly deletions: number;
  readonly patch: string;
  readonly patchOmitted?: boolean;
  readonly patchTruncated?: boolean;
}

export interface WorkspaceCheckpointDiffResponse {
  readonly conversationId: string;
  readonly checkpointId: string;
  readonly fromId: string;
  readonly toLabel: string;
  readonly compare: string;
  readonly stat: string;
  readonly unifiedPatch: string;
  readonly unifiedPatchTruncated?: boolean;
  readonly hasChanges: boolean;
  readonly totalAdditions: number;
  readonly totalDeletions: number;
  readonly files: readonly WorkspaceCheckpointDiffFile[];
}

export interface WorkspaceRevertFileResponse {
  readonly status: string;
  readonly conversationId: string;
  readonly checkpointId: string;
  readonly path: string;
  readonly restored: readonly string[];
  readonly removed: readonly string[];
  readonly unchangedCount: number;
  readonly safetyCheckpoint: WorkspaceCheckpointRecord | null;
}

export interface WorkspaceRewindResponse {
  readonly status: string;
  readonly conversationId: string;
  readonly checkpointId: string;
  readonly treeOid: string;
  readonly branch: boolean;
  readonly branchCheckpoint: WorkspaceCheckpointRecord | null;
  readonly restored: readonly string[];
  readonly removed: readonly string[];
  readonly unchangedCount: number;
  readonly dryRun: boolean;
}

export interface WorkspaceCheckpointClient {
  listCheckpoints(
    convId: string,
    signal?: AbortSignal,
  ): Promise<WorkspaceCheckpointListResponse>;
  getCheckpointDiff(
    convId: string,
    checkpointId: string,
    compare: CheckpointCompareMode,
    signal?: AbortSignal,
    paths?: readonly string[],
  ): Promise<WorkspaceCheckpointDiffResponse>;
  revertFile(
    convId: string,
    checkpointId: string,
    path: string,
    opts?: { readonly branch?: boolean; readonly branchLabel?: string },
  ): Promise<WorkspaceRevertFileResponse>;
  rewind(
    convId: string,
    checkpointId: string,
    opts?: {
      readonly branch?: boolean;
      readonly branchLabel?: string;
      readonly paths?: readonly string[];
      readonly dryRun?: boolean;
    },
  ): Promise<WorkspaceRewindResponse>;
}

function extractErrorMessage(body: unknown, fallback: string): string {
  if (body && typeof body === 'object') {
    const obj = body as Record<string, unknown>;
    for (const key of ['detail', 'message', 'title', 'error']) {
      if (typeof obj[key] === 'string' && obj[key].trim()) {
        return obj[key].trim();
      }
    }
  }
  return fallback;
}

function unwrapEnvelope<T>(raw: unknown): T {
  if (raw && typeof raw === 'object' && 'data' in (raw as Record<string, unknown>)) {
    return (raw as { data: T }).data;
  }
  return raw as T;
}

/** Build the default browser HTTP client against the v4 checkpoints routes. */
export function createHttpCheckpointClient(
  fetchImpl?: typeof fetch,
): WorkspaceCheckpointClient {
  const runFetch = fetchImpl ?? (typeof fetch === 'function' ? fetch.bind(globalThis) : undefined);

  const callJson = async <T>(
    url: string,
    init: RequestInit,
  ): Promise<T> => {
    if (!runFetch) {
      throw new Error('Fetch API is unavailable in this environment');
    }
    const resp = await runFetch(url, {
      credentials: 'same-origin',
      ...init,
      headers: {
        Accept: 'application/json',
        ...(init.body ? { 'Content-Type': 'application/json' } : {}),
        ...(init.headers ?? {}),
      },
    });
    let parsed: unknown = null;
    try {
      parsed = await resp.json();
    } catch {
      parsed = null;
    }
    if (!resp.ok) {
      throw new Error(extractErrorMessage(parsed, `HTTP ${resp.status}`));
    }
    return unwrapEnvelope<T>(parsed);
  };

  return {
    listCheckpoints(convId, signal) {
      const encoded = encodeURIComponent(convId);
      return callJson<WorkspaceCheckpointListResponse>(
        `/api/v4/conversations/${encoded}/checkpoints`,
        { method: 'GET', signal },
      );
    },
    getCheckpointDiff(convId, checkpointId, compare, signal, paths) {
      const encConv = encodeURIComponent(convId);
      const encCp = encodeURIComponent(checkpointId);
      const encCompare = encodeURIComponent(compare);
      const params = new URLSearchParams({ compare: encCompare });
      if (paths) {
        for (const p of paths) params.append('path', p);
      }
      return callJson<WorkspaceCheckpointDiffResponse>(
        `/api/v4/conversations/${encConv}/checkpoints/${encCp}/diff?${params.toString()}`,
        { method: 'GET', signal },
      );
    },
    revertFile(convId, checkpointId, path, opts = {}) {
      const encConv = encodeURIComponent(convId);
      const encCp = encodeURIComponent(checkpointId);
      const payload: Record<string, unknown> = {
        path,
        branch: opts.branch ?? true,
      };
      if (opts.branchLabel && opts.branchLabel.trim()) {
        payload.branchLabel = opts.branchLabel.trim();
      }
      return callJson<WorkspaceRevertFileResponse>(
        `/api/v4/conversations/${encConv}/checkpoints/${encCp}/revert-file`,
        { method: 'POST', body: JSON.stringify(payload) },
      );
    },
    rewind(convId, checkpointId, opts = {}) {
      const encConv = encodeURIComponent(convId);
      const encCp = encodeURIComponent(checkpointId);
      const payload: Record<string, unknown> = {
        branch: opts.branch ?? false,
        dryRun: opts.dryRun ?? false,
      };
      if (opts.branchLabel && opts.branchLabel.trim()) {
        payload.branchLabel = opts.branchLabel.trim();
      }
      if (opts.paths && opts.paths.length > 0) {
        payload.paths = Array.from(opts.paths);
      }
      return callJson<WorkspaceRewindResponse>(
        `/api/v4/conversations/${encConv}/checkpoints/${encCp}/rewind`,
        { method: 'POST', body: JSON.stringify(payload) },
      );
    },
  };
}

/** Resolve the currently active conversation ID from DOM or session storage without touching app shell. */
export function resolveActiveConvId(doc: Document): string | null {
  const activeNode = doc.querySelector<HTMLElement>(
    '#convList .conv-item.active[data-conv-id], #convList .conv-item[aria-current="page"][data-conv-id], #convList .conv-item[aria-current="true"][data-conv-id]',
  );
  const fromDom = activeNode?.dataset.convId?.trim();
  if (fromDom) return fromDom;
  try {
    const win = doc.defaultView;
    const fromSession = win?.sessionStorage?.getItem('tofu_activeConvId')?.trim();
    if (fromSession) return fromSession;
    const fromLocal = win?.localStorage?.getItem('tofu_lastActiveConvId')?.trim();
    if (fromLocal) return fromLocal;
  } catch {
    // Storage may be inaccessible in restricted sandboxes.
  }
  return null;
}

const HUNK_HEADER_RE = /^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@/;

function syntaxOnlySpans(line: string): DiffTextSpan[] {
  return buildWordDiffSpansPair(line, line).oldSpans;
}

/**
 * Parse an authoritative git unified diff patch into typed `DiffHunkItem[]`
 * with real file line numbers, intra-line word-level highlighting, and lexical
 * syntax coloring (zero `innerHTML`).
 */
export function parseUnifiedPatchToHunkItems(patch: string): DiffHunkItem[] {
  if (!patch.trim()) return [];
  const rawLines = patch.split('\n');
  // Strip only the single trailing empty element produced by a final newline so
  // we never invent a phantom blank context row at EOF.
  if (rawLines.length > 0 && rawLines[rawLines.length - 1] === '') {
    rawLines.pop();
  }
  const rows: DiffRowModel[] = [];

  let inHunk = false;
  let oldLine = 0;
  let newLine = 0;
  let oldRemaining = 0;
  let newRemaining = 0;
  let idx = 0;

  while (idx < rawLines.length) {
    const line = rawLines[idx];
    if (!inHunk || (oldRemaining <= 0 && newRemaining <= 0)) {
      const headerMatch = HUNK_HEADER_RE.exec(line);
      if (headerMatch) {
        inHunk = true;
        oldLine = Number.parseInt(headerMatch[1], 10);
        oldRemaining = headerMatch[2] !== undefined ? Number.parseInt(headerMatch[2], 10) : 1;
        newLine = Number.parseInt(headerMatch[3], 10);
        newRemaining = headerMatch[4] !== undefined ? Number.parseInt(headerMatch[4], 10) : 1;
        idx += 1;
        continue;
      }
      if (oldRemaining <= 0 && newRemaining <= 0) {
        inHunk = false;
      }
      idx += 1;
      continue;
    }
    if (line.startsWith('\\ No newline at end of file')) {
      idx += 1;
      continue;
    }
    if (line.startsWith('diff --git ')) {
      inHunk = false;
      oldRemaining = 0;
      newRemaining = 0;
      idx += 1;
      continue;
    }
    if (line.startsWith(' ') || line === '') {
      const content = line.startsWith(' ') ? line.slice(1) : '';
      rows.push({
        type: 'ctx',
        oldLineNumber: oldLine,
        newLineNumber: newLine,
        rawText: content,
        spans: syntaxOnlySpans(content),
      });
      oldLine += 1;
      newLine += 1;
      oldRemaining = Math.max(0, oldRemaining - 1);
      newRemaining = Math.max(0, newRemaining - 1);
      idx += 1;
      continue;
    }
    if ((line.startsWith('-') && oldRemaining > 0) || (line.startsWith('+') && newRemaining > 0)) {
      const delLines: string[] = [];
      const addLines: string[] = [];
      while (idx < rawLines.length && oldRemaining > 0 && rawLines[idx].startsWith('-')) {
        delLines.push(rawLines[idx].slice(1));
        oldRemaining -= 1;
        idx += 1;
      }
      while (idx < rawLines.length && newRemaining > 0 && rawLines[idx].startsWith('+')) {
        addLines.push(rawLines[idx].slice(1));
        newRemaining -= 1;
        idx += 1;
      }
      const pairCount = Math.min(delLines.length, addLines.length);
      const delSpans: DiffTextSpan[][] = [];
      const addSpans: DiffTextSpan[][] = [];
      for (let p = 0; p < pairCount; p += 1) {
        const pair = buildWordDiffSpansPair(delLines[p], addLines[p]);
        delSpans.push(pair.oldSpans);
        addSpans.push(pair.newSpans);
      }
      for (let d = pairCount; d < delLines.length; d += 1) {
        delSpans.push(syntaxOnlySpans(delLines[d]));
      }
      for (let a = pairCount; a < addLines.length; a += 1) {
        addSpans.push(syntaxOnlySpans(addLines[a]));
      }
      for (let d = 0; d < delLines.length; d += 1) {
        rows.push({
          type: 'del',
          oldLineNumber: oldLine,
          newLineNumber: null,
          rawText: delLines[d],
          spans: delSpans[d],
        });
        oldLine += 1;
      }
      for (let a = 0; a < addLines.length; a += 1) {
        rows.push({
          type: 'add',
          oldLineNumber: null,
          newLineNumber: newLine,
          rawText: addLines[a],
          spans: addSpans[a],
        });
        newLine += 1;
      }
      continue;
    }
    idx += 1;
  }

  return rows.map((row) => ({ kind: 'line' as const, row }));
}

/** Convert an authoritative `WorkspaceCheckpointDiffResponse` into drawer file entries. */
export function checkpointDiffToReviewEntries(
  diff: WorkspaceCheckpointDiffResponse,
  turnId?: string | null,
): DiffFileReviewEntry[] {
  return diff.files.map((file) => {
    const patchStatus = file.patchTruncated
      ? 'truncated'
      : file.patchOmitted
        ? 'omitted'
        : 'ready';
    return {
      id: `cp:${diff.checkpointId}:${file.path}`,
      path: file.path,
      action: file.status || 'modified',
      turnId: turnId ?? undefined,
      additions: file.additions,
      deletions: file.deletions,
      items: parseUnifiedPatchToHunkItems(file.patch),
      sourceEl: null,
      patchStatus,
    };
  });
}

/** Human-friendly one-line label for a checkpoint option. */
export function checkpointDisplayLabel(cp: WorkspaceCheckpointRecord, lang: string): string {
  const isZh = lang === 'zh';
  const label = (cp.label || '').trim();
  const summary = (cp.summary || '')
    .split('\n')
    .map((line) => line.trim())
    .find(Boolean);
  if (label.startsWith('before-turn-')) {
    if (summary && !summary.toLowerCase().startsWith('pre-turn baseline')) return summary;
    return isZh ? '本轮开始前' : 'Before turn';
  }
  if (label.startsWith('turn-')) {
    if (summary && !summary.toLowerCase().startsWith('workspace updated via')) return summary;
    return isZh ? '本轮结束后' : 'After turn';
  }
  if (label.startsWith('before-revert-')) return isZh ? '恢复前备份' : 'Before revert';
  if (label.startsWith('branch-before-rewind-') || label.startsWith('before-rewind-')) {
    return isZh ? '回退前备份' : 'Before rewind';
  }
  return summary || label || cp.id;
}

export function truncateLabel(text: string, maxChars: number): string {
  const chars = Array.from(text);
  if (chars.length <= maxChars) return text;
  return `${chars.slice(0, maxChars).join('')}…`;
}

/** Format a Unix millisecond timestamp concisely for the checkpoint timeline. */
export function formatCheckpointTime(timestampMs: number, lang: string): string {
  if (!Number.isFinite(timestampMs) || timestampMs <= 0) return '';
  const date = new Date(timestampMs);
  if (Number.isNaN(date.getTime())) return '';
  const hh = String(date.getHours()).padStart(2, '0');
  const mm = String(date.getMinutes()).padStart(2, '0');
  const ss = String(date.getSeconds()).padStart(2, '0');
  const month = String(date.getMonth() + 1).padStart(2, '0');
  const day = String(date.getDate()).padStart(2, '0');
  return lang === 'zh' ? `${month}-${day} ${hh}:${mm}:${ss}` : `${month}/${day} ${hh}:${mm}:${ss}`;
}
