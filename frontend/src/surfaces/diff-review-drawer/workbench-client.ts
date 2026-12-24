/**
 * Workbench Git & Diff client + Split-Diff Pair Builder + Inline Review Comment
 * formatter for the Diff Review Drawer v2 surface.
 *
 * Keeps all diff-scope projection (Uncommitted / Branch / Commit), side-by-side
 * pairing, and review-comment compilation pure and unit-testable.
 */
import type {
  WorkbenchGitBranchResponse,
  WorkbenchGitCommitResponse,
  WorkbenchGitDiffResponse,
  WorkbenchGitDiffScope,
  WorkbenchGitStatusResponse,
} from '../../api/endpoint-registry/workbench';
import type { DiffHunkItem, DiffRowModel } from '../../conversation/presentation/diff-highlight';
import { parseUnifiedPatchToHunkItems } from './checkpoints';
import type { DiffFileReviewEntry } from './view';

export type {
  WorkbenchGitBranchResponse,
  WorkbenchGitCommitResponse,
  WorkbenchGitDiffResponse,
  WorkbenchGitDiffScope,
  WorkbenchGitStatusResponse,
};

export type DiffDrawerScope = 'snapshot' | 'uncommitted' | 'branch' | 'commit';
export type DiffLayoutMode = 'unified' | 'split';

export interface DiffInlineComment {
  readonly id: string;
  readonly path: string;
  readonly lineNumber: number;
  readonly side: 'old' | 'new';
  readonly codeLine: string;
  readonly comment: string;
}

export interface DiffSplitPairRow {
  readonly left: DiffRowModel | null;
  readonly right: DiffRowModel | null;
}

export interface DiffWorkbenchClient {
  gitStatus(convId: string, signal?: AbortSignal): Promise<WorkbenchGitStatusResponse>;
  gitDiff(
    convId: string,
    opts: {
      readonly scope: WorkbenchGitDiffScope;
      readonly base?: string;
      readonly sha?: string;
      readonly paths?: readonly string[];
    },
    signal?: AbortSignal,
  ): Promise<WorkbenchGitDiffResponse>;
  gitStage(
    convId: string,
    body: { readonly paths?: readonly string[]; readonly all?: boolean; readonly unstage?: boolean },
  ): Promise<WorkbenchGitStatusResponse>;
  gitBranch(
    convId: string,
    body: {
      readonly action: 'checkout' | 'create' | 'create_worktree' | 'remove_worktree';
      readonly branch?: string;
      readonly base?: string;
      readonly path?: string;
      readonly force?: boolean;
    },
  ): Promise<WorkbenchGitBranchResponse>;
  gitCommit(
    convId: string,
    body: {
      readonly message?: string;
      readonly stageAll?: boolean;
      readonly push?: boolean;
      readonly createPr?: boolean;
      readonly prTitle?: string;
      readonly prBody?: string;
      readonly prBase?: string;
      readonly prDraft?: boolean;
    },
  ): Promise<WorkbenchGitCommitResponse>;
}

function unwrapEnvelope<T>(raw: unknown): T {
  if (raw && typeof raw === 'object' && 'data' in (raw as Record<string, unknown>)) {
    return (raw as { data: T }).data;
  }
  return raw as T;
}

function extractError(body: unknown, fallback: string): string {
  if (body && typeof body === 'object') {
    const obj = body as Record<string, unknown>;
    for (const k of ['detail', 'message', 'title', 'error']) {
      if (typeof obj[k] === 'string' && obj[k].trim()) return obj[k].trim();
    }
  }
  return fallback;
}

export function createHttpDiffWorkbenchClient(
  fetchImpl?: typeof fetch,
): DiffWorkbenchClient {
  const runFetch = fetchImpl ?? (typeof fetch === 'function' ? fetch.bind(globalThis) : undefined);

  const callJson = async <T>(url: string, init: RequestInit): Promise<T> => {
    if (!runFetch) throw new Error('Fetch API is unavailable');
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
    if (!resp.ok) throw new Error(extractError(parsed, `HTTP ${resp.status}`));
    return unwrapEnvelope<T>(parsed);
  };

  return {
    gitStatus(convId, signal) {
      const enc = encodeURIComponent(convId);
      return callJson<WorkbenchGitStatusResponse>(
        `/api/v4/conversations/${enc}/workbench/git/status`,
        { method: 'GET', signal },
      );
    },
    gitDiff(convId, opts, signal) {
      const enc = encodeURIComponent(convId);
      const qs = new URLSearchParams({ scope: opts.scope });
      if (opts.base) qs.set('base', opts.base);
      if (opts.sha) qs.set('sha', opts.sha);
      if (opts.paths && opts.paths.length > 0) qs.set('paths', opts.paths.join(','));
      return callJson<WorkbenchGitDiffResponse>(
        `/api/v4/conversations/${enc}/workbench/git/diff?${qs.toString()}`,
        { method: 'GET', signal },
      );
    },
    gitStage(convId, body) {
      const enc = encodeURIComponent(convId);
      return callJson<WorkbenchGitStatusResponse>(
        `/api/v4/conversations/${enc}/workbench/git/stage`,
        { method: 'POST', body: JSON.stringify(body) },
      );
    },
    gitBranch(convId, body) {
      const enc = encodeURIComponent(convId);
      return callJson<WorkbenchGitBranchResponse>(
        `/api/v4/conversations/${enc}/workbench/git/branch`,
        { method: 'POST', body: JSON.stringify(body) },
      );
    },
    gitCommit(convId, body) {
      const enc = encodeURIComponent(convId);
      return callJson<WorkbenchGitCommitResponse>(
        `/api/v4/conversations/${enc}/workbench/git/commit`,
        { method: 'POST', body: JSON.stringify(body) },
      );
    },
  };
}

export function workbenchDiffToReviewEntries(
  diff: WorkbenchGitDiffResponse,
): DiffFileReviewEntry[] {
  return diff.files.map((file) => ({
    id: `git:${diff.scope}:${file.path}`,
    path: file.path,
    action: file.status || 'modified',
    additions: file.additions,
    deletions: file.deletions,
    items: parseUnifiedPatchToHunkItems(file.patch),
    sourceEl: null,
  }));
}

/** Pair consecutive deletions & additions into aligned side-by-side rows. */
export function buildSplitDiffPairs(items: readonly DiffHunkItem[]): DiffSplitPairRow[] {
  const flatRows: DiffRowModel[] = [];
  for (const item of items) {
    if (item.kind === 'line') {
      flatRows.push(item.row);
    } else {
      for (const r of item.rows) flatRows.push(r);
    }
  }
  const pairs: DiffSplitPairRow[] = [];
  let idx = 0;
  while (idx < flatRows.length) {
    const row = flatRows[idx];
    if (row.type === 'ctx') {
      pairs.push({ left: row, right: row });
      idx += 1;
      continue;
    }
    const dels: DiffRowModel[] = [];
    const adds: DiffRowModel[] = [];
    while (idx < flatRows.length && flatRows[idx].type === 'del') {
      dels.push(flatRows[idx]);
      idx += 1;
    }
    while (idx < flatRows.length && flatRows[idx].type === 'add') {
      adds.push(flatRows[idx]);
      idx += 1;
    }
    const len = Math.max(dels.length, adds.length);
    for (let i = 0; i < len; i += 1) {
      pairs.push({
        left: dels[i] ?? null,
        right: adds[i] ?? null,
      });
    }
  }
  return pairs;
}

/** Compile multi-file inline review comments into a crisp prompt block for the composer. */
export function formatInlineReviewCommentsForComposer(
  comments: readonly DiffInlineComment[],
  isZh: boolean,
): string {
  if (comments.length === 0) return '';
  const header = isZh
    ? `请根据以下 ${comments.length} 条代码审查意见修改对应位置：`
    : `Please address these ${comments.length} inline code review comment${comments.length === 1 ? '' : 's'}:`;
  const lines = comments.map((c, idx) => {
    const loc = `${c.path}:L${c.lineNumber}`;
    const excerpt = c.codeLine.trim()
      ? `\n   \`${c.codeLine.trim().slice(0, 140)}\``
      : '';
    return `${idx + 1}. **${loc}** — ${c.comment.trim()}${excerpt}`;
  });
  return `${header}\n\n${lines.join('\n')}`;
}
