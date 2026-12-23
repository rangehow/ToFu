/**
 * Typed Developer Workbench API v4 endpoint domain (`Api.workbench`).
 *
 * Covers Git status/diff/stage/branch/worktree/commit/PR, fuzzy workspace file
 * listing, confined file slice reading, code search, project script discovery,
 * and interactive workspace terminal WebSocket URL resolution.
 *
 * Loaded lazily through `createLazyAsyncDomain` so startup pays zero bytes.
 */
import type { EndpointPorts } from './contracts';

export interface WorkbenchGitChangeItem {
  readonly path: string;
  readonly status: string;
  readonly origPath?: string | null;
}

export interface WorkbenchWorktreeEntry {
  readonly path: string;
  readonly branch: string | null;
  readonly head: string | null;
  readonly detached: boolean;
  readonly isMain: boolean;
  readonly isCurrent: boolean;
}

export interface WorkbenchCommitSummary {
  readonly sha: string;
  readonly shortSha: string;
  readonly subject: string;
  readonly author: string;
  readonly timestampMs: number;
}

export interface WorkbenchPrSummary {
  readonly number: number;
  readonly title: string;
  readonly url: string;
  readonly state: string;
  readonly isDraft?: boolean;
}

export interface WorkbenchGitStatusResponse {
  readonly hasWorkspace: boolean;
  readonly workspacePath: string | null;
  readonly isGitRepo: boolean;
  readonly branch: string | null;
  readonly baseBranch: string | null;
  readonly headSha: string | null;
  readonly ahead: number;
  readonly behind: number;
  readonly isWorktree: boolean;
  readonly mainWorktreePath: string | null;
  readonly branches: readonly string[];
  readonly worktrees: readonly WorkbenchWorktreeEntry[];
  readonly staged: readonly WorkbenchGitChangeItem[];
  readonly unstaged: readonly WorkbenchGitChangeItem[];
  readonly untracked: readonly WorkbenchGitChangeItem[];
  readonly recentCommits: readonly WorkbenchCommitSummary[];
  readonly hasRemote?: boolean;
  readonly ghAvailable?: boolean;
  readonly openPr?: WorkbenchPrSummary | null;
}

export type WorkbenchGitDiffScope = 'uncommitted' | 'branch' | 'commit';

export interface WorkbenchGitDiffFile {
  readonly path: string;
  readonly status: string;
  readonly additions: number;
  readonly deletions: number;
  readonly patch: string;
  readonly patchOmitted?: boolean;
  readonly patchTruncated?: boolean;
}

export interface WorkbenchGitDiffResponse {
  readonly scope: WorkbenchGitDiffScope;
  readonly fromLabel: string;
  readonly toLabel: string;
  readonly hasChanges: boolean;
  readonly totalAdditions: number;
  readonly totalDeletions: number;
  readonly files: readonly WorkbenchGitDiffFile[];
}

export interface WorkbenchGitCommitResponse {
  readonly committed: boolean;
  readonly commitSha: string | null;
  readonly shortSha: string | null;
  readonly message: string;
  readonly branch: string;
  readonly pushed: boolean;
  readonly pushOutput?: string;
  readonly prUrl?: string | null;
  readonly prError?: string | null;
  readonly status: WorkbenchGitStatusResponse;
}

export interface WorkbenchGitBranchResponse {
  readonly action: string;
  readonly branch?: string;
  readonly worktreePath?: string;
  readonly removedPath?: string;
  readonly status: WorkbenchGitStatusResponse;
}

export interface WorkbenchFileEntry {
  readonly path: string;
  readonly name: string;
  readonly dir: string;
  readonly ext: string;
}

export interface WorkbenchFilesResponse {
  readonly hasWorkspace: boolean;
  readonly workspacePath: string | null;
  readonly totalCount: number;
  readonly files: readonly WorkbenchFileEntry[];
}

export interface WorkbenchFileReadResponse {
  readonly path: string;
  readonly truncated: boolean;
  readonly isBinary: boolean;
  readonly totalLines: number;
  readonly startLine: number;
  readonly endLine: number;
  readonly content: string;
}

export interface WorkbenchSearchMatch {
  readonly line: number;
  readonly column: number;
  readonly text: string;
}

export interface WorkbenchSearchFileGroup {
  readonly path: string;
  readonly matches: readonly WorkbenchSearchMatch[];
}

export interface WorkbenchSearchResponse {
  readonly query: string;
  readonly totalMatches: number;
  readonly totalFiles: number;
  readonly truncated: boolean;
  readonly files: readonly WorkbenchSearchFileGroup[];
}

export interface WorkbenchScriptEntry {
  readonly id: string;
  readonly name: string;
  readonly command: string;
  readonly source: string;
  readonly category: 'test' | 'dev' | 'check' | 'build' | 'task';
  readonly description?: string | null;
}

export interface WorkbenchScriptsResponse {
  readonly hasWorkspace: boolean;
  readonly workspacePath: string | null;
  readonly scripts: readonly WorkbenchScriptEntry[];
}

function unwrapV4<T>(raw: unknown): T {
  if (raw && typeof raw === 'object' && 'data' in (raw as Record<string, unknown>)) {
    return (raw as { data: T }).data;
  }
  return raw as T;
}

export function buildTerminalWsUrl(
  convId: string,
  cols = 120,
  rows = 30,
  loc: Pick<Location, 'protocol' | 'host'> = window.location,
): string {
  const proto = loc.protocol === 'https:' ? 'wss:' : 'ws:';
  const enc = encodeURIComponent(convId);
  return `${proto}//${loc.host}/api/v4/conversations/${enc}/terminal/ws?cols=${Math.round(cols)}&rows=${Math.round(rows)}`;
}

export function createWorkbenchEndpoints(ports: EndpointPorts) {
  return {
    async gitStatus(convId: string, signal?: AbortSignal): Promise<WorkbenchGitStatusResponse> {
      const enc = encodeURIComponent(convId);
      const raw = await ports.get(`/api/v4/conversations/${enc}/workbench/git/status`, { signal });
      return unwrapV4<WorkbenchGitStatusResponse>(raw);
    },

    async gitDiff(
      convId: string,
      opts: {
        readonly scope: WorkbenchGitDiffScope;
        readonly base?: string;
        readonly sha?: string;
        readonly paths?: readonly string[];
      },
      signal?: AbortSignal,
    ): Promise<WorkbenchGitDiffResponse> {
      const enc = encodeURIComponent(convId);
      const qs = new URLSearchParams({ scope: opts.scope });
      if (opts.base) qs.set('base', opts.base);
      if (opts.sha) qs.set('sha', opts.sha);
      if (opts.paths && opts.paths.length > 0) qs.set('paths', opts.paths.join(','));
      const raw = await ports.get(
        `/api/v4/conversations/${enc}/workbench/git/diff?${qs.toString()}`,
        { signal },
      );
      return unwrapV4<WorkbenchGitDiffResponse>(raw);
    },

    async gitStage(
      convId: string,
      body: { readonly paths?: readonly string[]; readonly all?: boolean; readonly unstage?: boolean },
    ): Promise<WorkbenchGitStatusResponse> {
      const enc = encodeURIComponent(convId);
      const raw = await ports.post(`/api/v4/conversations/${enc}/workbench/git/stage`, body);
      return unwrapV4<WorkbenchGitStatusResponse>(raw);
    },

    async gitBranch(
      convId: string,
      body: {
        readonly action: 'checkout' | 'create' | 'create_worktree' | 'remove_worktree';
        readonly branch?: string;
        readonly base?: string;
        readonly path?: string;
        readonly force?: boolean;
      },
    ): Promise<WorkbenchGitBranchResponse> {
      const enc = encodeURIComponent(convId);
      const raw = await ports.post(`/api/v4/conversations/${enc}/workbench/git/branch`, body);
      return unwrapV4<WorkbenchGitBranchResponse>(raw);
    },

    async gitCommit(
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
    ): Promise<WorkbenchGitCommitResponse> {
      const enc = encodeURIComponent(convId);
      const raw = await ports.post(`/api/v4/conversations/${enc}/workbench/git/commit`, body);
      return unwrapV4<WorkbenchGitCommitResponse>(raw);
    },

    async listFiles(
      convId: string,
      opts: { readonly q?: string; readonly limit?: number } = {},
      signal?: AbortSignal,
    ): Promise<WorkbenchFilesResponse> {
      const enc = encodeURIComponent(convId);
      const qs = new URLSearchParams();
      if (opts.q) qs.set('q', opts.q);
      if (opts.limit) qs.set('limit', String(opts.limit));
      const suffix = qs.toString() ? `?${qs.toString()}` : '';
      const raw = await ports.get(`/api/v4/conversations/${enc}/workbench/files${suffix}`, { signal });
      return unwrapV4<WorkbenchFilesResponse>(raw);
    },

    async readFile(
      convId: string,
      path: string,
      opts: { readonly startLine?: number; readonly endLine?: number } = {},
      signal?: AbortSignal,
    ): Promise<WorkbenchFileReadResponse> {
      const enc = encodeURIComponent(convId);
      const qs = new URLSearchParams({ path });
      if (opts.startLine) qs.set('startLine', String(opts.startLine));
      if (opts.endLine) qs.set('endLine', String(opts.endLine));
      const raw = await ports.get(
        `/api/v4/conversations/${enc}/workbench/file?${qs.toString()}`,
        { signal },
      );
      return unwrapV4<WorkbenchFileReadResponse>(raw);
    },

    async searchCode(
      convId: string,
      opts: {
        readonly q: string;
        readonly caseSensitive?: boolean;
        readonly regex?: boolean;
        readonly glob?: string;
      },
      signal?: AbortSignal,
    ): Promise<WorkbenchSearchResponse> {
      const enc = encodeURIComponent(convId);
      const qs = new URLSearchParams({ q: opts.q });
      if (opts.caseSensitive) qs.set('caseSensitive', '1');
      if (opts.regex) qs.set('regex', '1');
      if (opts.glob) qs.set('glob', opts.glob);
      const raw = await ports.get(
        `/api/v4/conversations/${enc}/workbench/search?${qs.toString()}`,
        { signal },
      );
      return unwrapV4<WorkbenchSearchResponse>(raw);
    },

    async listScripts(convId: string, signal?: AbortSignal): Promise<WorkbenchScriptsResponse> {
      const enc = encodeURIComponent(convId);
      const raw = await ports.get(`/api/v4/conversations/${enc}/workbench/scripts`, { signal });
      return unwrapV4<WorkbenchScriptsResponse>(raw);
    },

    terminalWsUrl(convId: string, cols = 120, rows = 30): string {
      return buildTerminalWsUrl(convId, cols, rows);
    },
  };
}
