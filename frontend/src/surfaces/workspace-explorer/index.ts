/**
 * Workspace Explorer Surface (`⌘P` File Picker, Workspace Code Search, and
 * Auto-Discovered Project Scripts) — lazy declarative `lit-html` modal surface.
 *
 * Zero startup bundle cost. Talks to contracted `/api/v4/conversations/{id}/workbench/*`.
 */
import './surface.css';
import { defineSurface, type SurfaceHandle } from '../runtime';
import { asRecord } from '../../core/value-guards';
import { resolveActiveConvId } from '../diff-review-drawer/checkpoints';
import type {
  WorkbenchFileEntry,
  WorkbenchFileReadResponse,
  WorkbenchFilesResponse,
  WorkbenchScriptEntry,
  WorkbenchScriptsResponse,
  WorkbenchSearchFileGroup,
  WorkbenchSearchResponse,
} from '../../api/endpoint-registry/workbench';
import {
  renderWorkspaceExplorerView,
  type WorkspaceExplorerTab,
  type WorkspaceExplorerViewPorts,
  type WorkspaceExplorerViewProps,
} from './view';

export type { WorkspaceExplorerTab } from './view';

export interface WorkspaceExplorerClient {
  listFiles(
    convId: string,
    opts?: { readonly q?: string; readonly limit?: number },
    signal?: AbortSignal,
  ): Promise<WorkbenchFilesResponse>;
  readFile(
    convId: string,
    path: string,
    opts?: { readonly startLine?: number; readonly endLine?: number },
    signal?: AbortSignal,
  ): Promise<WorkbenchFileReadResponse>;
  searchCode(
    convId: string,
    opts: { readonly q: string; readonly caseSensitive?: boolean; readonly regex?: boolean; readonly glob?: string },
    signal?: AbortSignal,
  ): Promise<WorkbenchSearchResponse>;
  listScripts(convId: string, signal?: AbortSignal): Promise<WorkbenchScriptsResponse>;
}

export interface WorkspaceExplorerPorts {
  readonly document?: Document;
  readonly lang?: () => string;
  readonly convId?: string;
  readonly initialTab?: WorkspaceExplorerTab;
  readonly client?: WorkspaceExplorerClient;
  readonly fetchImpl?: typeof fetch;
  readonly onAttachToComposer?: (snippet: string) => void;
  readonly onRunScript?: (script: WorkbenchScriptEntry) => void;
  readonly onClose?: () => void;
}

function unwrapEnvelope<T>(raw: unknown): T {
  if (raw && typeof raw === 'object' && 'data' in (raw as Record<string, unknown>)) {
    return (raw as { data: T }).data;
  }
  return raw as T;
}

export function createHttpWorkspaceExplorerClient(fetchImpl?: typeof fetch): WorkspaceExplorerClient {
  const runFetch = fetchImpl ?? (typeof fetch === 'function' ? fetch.bind(globalThis) : undefined);

  const getJson = async <T>(url: string, signal?: AbortSignal): Promise<T> => {
    if (!runFetch) throw new Error('Fetch API is unavailable');
    const resp = await runFetch(url, {
      method: 'GET',
      credentials: 'same-origin',
      headers: { Accept: 'application/json' },
      signal,
    });
    const parsed = await resp.json().catch(() => null);
    if (!resp.ok) {
      const record = asRecord(parsed);
      const msg = (record && ('detail' in record || 'message' in record))
        ? String(record.detail ?? record.message)
        : `HTTP ${resp.status}`;
      throw new Error(msg);
    }
    const unwrapped = unwrapEnvelope<unknown>(parsed);
    if (unwrapped === null || typeof unwrapped !== 'object') {
      throw new Error(`Invalid response payload (HTTP ${resp.status})`);
    }
    return unwrapped as T;
  };

  return {
    listFiles(convId, opts = {}, signal) {
      const qs = new URLSearchParams();
      if (opts.q) qs.set('q', opts.q);
      if (opts.limit) qs.set('limit', String(opts.limit));
      const suffix = qs.toString() ? `?${qs.toString()}` : '';
      return getJson<WorkbenchFilesResponse>(
        `/api/v4/conversations/${encodeURIComponent(convId)}/workbench/files${suffix}`,
        signal,
      );
    },
    readFile(convId, path, opts = {}, signal) {
      const qs = new URLSearchParams({ path });
      if (opts.startLine) qs.set('startLine', String(opts.startLine));
      if (opts.endLine) qs.set('endLine', String(opts.endLine));
      return getJson<WorkbenchFileReadResponse>(
        `/api/v4/conversations/${encodeURIComponent(convId)}/workbench/file?${qs.toString()}`,
        signal,
      );
    },
    searchCode(convId, opts, signal) {
      const qs = new URLSearchParams({ q: opts.q });
      if (opts.caseSensitive) qs.set('caseSensitive', '1');
      if (opts.regex) qs.set('regex', '1');
      if (opts.glob) qs.set('glob', opts.glob);
      return getJson<WorkbenchSearchResponse>(
        `/api/v4/conversations/${encodeURIComponent(convId)}/workbench/search?${qs.toString()}`,
        signal,
      );
    },
    listScripts(convId, signal) {
      return getJson<WorkbenchScriptsResponse>(
        `/api/v4/conversations/${encodeURIComponent(convId)}/workbench/scripts`,
        signal,
      );
    },
  };
}

const explorerSurface = defineSurface<WorkspaceExplorerViewProps, WorkspaceExplorerViewPorts>({
  id: 'workspace-explorer',
  owner: 'frontend/src/surfaces/workspace-explorer/index.ts',
  render: renderWorkspaceExplorerView,
});

let activeExplorer: { dialog: HTMLDialogElement; cleanup: () => void } | null = null;

export function closeWorkspaceExplorer(): void {
  if (!activeExplorer) return;
  const cur = activeExplorer;
  activeExplorer = null;
  cur.cleanup();
}

export function openWorkspaceExplorer(ports: WorkspaceExplorerPorts = {}): () => void {
  const doc = ports.document ?? document;
  closeWorkspaceExplorer();

  const lang = ports.lang?.() || (doc.documentElement.lang?.startsWith('zh') ? 'zh' : 'en');
  const convId = ports.convId?.trim() || resolveActiveConvId(doc) || null;
  const client = convId ? (ports.client ?? createHttpWorkspaceExplorerClient(ports.fetchImpl)) : null;

  const dialog = doc.createElement('dialog');
  dialog.className = 'we-dialog';
  dialog.setAttribute('aria-label', lang === 'zh' ? '工作区文件与代码检索' : 'Workspace Files & Code Search');
  const host = doc.createElement('div');
  dialog.appendChild(host);
  doc.body.appendChild(dialog);

  let closed = false;
  let activeTab: WorkspaceExplorerTab = ports.initialTab ?? 'files';
  let hasWorkspace = Boolean(convId);
  let workspacePath: string | null = null;

  let fileQuery = '';
  let files: WorkbenchFileEntry[] = [];
  let totalFileCount = 0;
  let filesLoading = Boolean(client);
  let activeFileIndex = 0;

  let previewPath: string | null = null;
  let preview: WorkbenchFileReadResponse | null = null;
  let previewLoading = false;
  let previewError: string | null = null;
  let selectedStartLine: number | null = null;
  let selectedEndLine: number | null = null;

  let searchQuery = '';
  let searchCaseSensitive = false;
  let searchRegex = false;
  let searchGlob = '';
  let searchResults: WorkbenchSearchFileGroup[] = [];
  let searchTotalMatches = 0;
  let searchTruncated = false;
  let searchLoading = false;

  let scripts: WorkbenchScriptEntry[] = [];
  let scriptsLoading = false;
  let scriptsLoaded = false;
  let scriptFilter = '';
  let error: string | null = null;

  let filesAbort: AbortController | null = null;
  let previewAbort: AbortController | null = null;
  let searchAbort: AbortController | null = null;
  let scriptsAbort: AbortController | null = null;

  const paint = (): void => {
    if (closed) return;
    handle.update({
      lang,
      activeTab,
      hasWorkspace,
      workspacePath,
      fileQuery,
      files,
      totalFileCount,
      filesLoading,
      activeFileIndex,
      previewPath,
      preview,
      previewLoading,
      previewError,
      selectedStartLine,
      selectedEndLine,
      searchQuery,
      searchCaseSensitive,
      searchRegex,
      searchGlob,
      searchResults,
      searchTotalMatches,
      searchTruncated,
      searchLoading,
      scripts,
      scriptsLoading,
      scriptFilter,
      error,
    });
  };

  const injectIntoComposer = (snippet: string): void => {
    cleanup();
    if (ports.onAttachToComposer) {
      ports.onAttachToComposer(snippet);
      return;
    }
    const input = doc.getElementById('userInput') as HTMLTextAreaElement | null;
    if (input) {
      const existing = input.value;
      const sep = existing && !existing.endsWith(' ') && !existing.endsWith('\n') ? ' ' : '';
      input.value = `${existing}${sep}${snippet}`;
      input.dispatchEvent(new Event('input', { bubbles: true }));
      input.focus();
    }
  };

  const loadPreview = async (path: string, focusLine?: number): Promise<void> => {
    if (!client || !convId || closed) return;
    previewAbort?.abort();
    previewAbort = typeof AbortController !== 'undefined' ? new AbortController() : null;
    previewPath = path;
    previewLoading = true;
    previewError = null;
    selectedStartLine = focusLine ?? null;
    selectedEndLine = focusLine ?? null;
    paint();
    try {
      const startLine = focusLine ? Math.max(1, focusLine - 40) : 1;
      const endLine = focusLine ? focusLine + 80 : 240;
      const res = await client.readFile(convId, path, { startLine, endLine }, previewAbort?.signal);
      if (closed || previewPath !== path) return;
      previewLoading = false;
      preview = res;
      paint();
      if (focusLine) {
        queueMicrotask(() => {
          dialog.querySelector<HTMLElement>(`.we-code-line[data-line="${focusLine}"]`)
            ?.scrollIntoView?.({ block: 'center' });
        });
      }
    } catch (err: unknown) {
      if (closed || previewPath !== path) return;
      if (err instanceof DOMException && err.name === 'AbortError') return;
      previewLoading = false;
      previewError = err instanceof Error ? err.message : String(err);
      paint();
    }
  };

  const loadFiles = async (q: string): Promise<void> => {
    if (!client || !convId || closed) return;
    filesAbort?.abort();
    filesAbort = typeof AbortController !== 'undefined' ? new AbortController() : null;
    filesLoading = true;
    paint();
    try {
      const res = await client.listFiles(convId, { q, limit: 150 }, filesAbort?.signal);
      if (closed) return;
      filesLoading = false;
      hasWorkspace = Boolean(res?.hasWorkspace);
      workspacePath = res?.workspacePath ?? null;
      totalFileCount = typeof res?.totalCount === 'number' && Number.isFinite(res.totalCount) ? res.totalCount : 0;
      files = Array.isArray(res?.files) ? Array.from(res.files) : [];
      activeFileIndex = 0;
      paint();
      if (files[0] && previewPath !== files[0].path) {
        void loadPreview(files[0].path);
      }
    } catch (err: unknown) {
      if (closed) return;
      if (err instanceof DOMException && err.name === 'AbortError') return;
      filesLoading = false;
      error = err instanceof Error ? err.message : String(err);
      paint();
    }
  };

  const runSearch = async (): Promise<void> => {
    if (!client || !convId || closed) return;
    const q = searchQuery.trim();
    if (!q) {
      searchResults = [];
      searchTotalMatches = 0;
      paint();
      return;
    }
    searchAbort?.abort();
    searchAbort = typeof AbortController !== 'undefined' ? new AbortController() : null;
    searchLoading = true;
    paint();
    try {
      const res = await client.searchCode(
        convId,
        { q, caseSensitive: searchCaseSensitive, regex: searchRegex, glob: searchGlob.trim() || undefined },
        searchAbort?.signal,
      );
      if (closed) return;
      searchLoading = false;
      searchResults = Array.isArray(res?.files) ? Array.from(res.files) : [];
      searchTotalMatches = typeof res?.totalMatches === 'number' && Number.isFinite(res.totalMatches) ? res.totalMatches : 0;
      searchTruncated = Boolean(res?.truncated);
      paint();
    } catch (err: unknown) {
      if (closed) return;
      if (err instanceof DOMException && err.name === 'AbortError') return;
      searchLoading = false;
      error = err instanceof Error ? err.message : String(err);
      paint();
    }
  };

  const loadScripts = async (): Promise<void> => {
    if (!client || !convId || closed || scriptsLoaded) return;
    scriptsAbort?.abort();
    scriptsAbort = typeof AbortController !== 'undefined' ? new AbortController() : null;
    scriptsLoading = true;
    paint();
    try {
      const res = await client.listScripts(convId, scriptsAbort?.signal);
      if (closed) return;
      scriptsLoading = false;
      scriptsLoaded = true;
      hasWorkspace = Boolean(res?.hasWorkspace);
      workspacePath = res?.workspacePath ?? null;
      scripts = Array.isArray(res?.scripts) ? Array.from(res.scripts) : [];
      paint();
    } catch (err: unknown) {
      if (closed) return;
      if (err instanceof DOMException && err.name === 'AbortError') return;
      scriptsLoading = false;
      paint();
    }
  };

  const focusTabInput = (): void => {
    queueMicrotask(() => {
      if (activeTab === 'files') dialog.querySelector<HTMLInputElement>('#weFileInput')?.focus();
      else if (activeTab === 'search') dialog.querySelector<HTMLInputElement>('#weSearchInput')?.focus();
      else dialog.querySelector<HTMLInputElement>('[data-we-script-filter]')?.focus();
    });
  };

  const cleanup = (): void => {
    if (closed) return;
    closed = true;
    filesAbort?.abort();
    previewAbort?.abort();
    searchAbort?.abort();
    scriptsAbort?.abort();
    dialog.removeEventListener('keydown', onKeyDown);
    dialog.removeEventListener('click', onBackdropClick);
    dialog.removeEventListener('close', onNativeClose);
    handle.dispose();
    if (dialog.open && typeof dialog.close === 'function') dialog.close();
    dialog.remove();
    if (activeExplorer?.dialog === dialog) activeExplorer = null;
    ports.onClose?.();
  };

  const onNativeClose = (): void => cleanup();
  const onBackdropClick = (e: MouseEvent): void => {
    if (e.target === dialog) cleanup();
  };

  const onKeyDown = (e: KeyboardEvent): void => {
    if (e.key === 'Escape') {
      e.preventDefault();
      cleanup();
      return;
    }
    if (activeTab === 'files' && files.length > 0) {
      if (e.key === 'ArrowDown') {
        e.preventDefault();
        activeFileIndex = (activeFileIndex + 1) % files.length;
        paint();
        void loadPreview(files[activeFileIndex].path);
      } else if (e.key === 'ArrowUp') {
        e.preventDefault();
        activeFileIndex = (activeFileIndex - 1 + files.length) % files.length;
        paint();
        void loadPreview(files[activeFileIndex].path);
      } else if (e.key === 'Enter' && (e.target as HTMLElement | null)?.id === 'weFileInput') {
        e.preventDefault();
        const chosen = files[activeFileIndex];
        if (chosen) injectIntoComposer(`@${chosen.path}`);
      }
    }
  };

  const handle: SurfaceHandle<WorkspaceExplorerViewProps> = explorerSurface.mount(
    host,
    {
      lang,
      activeTab,
      hasWorkspace,
      workspacePath,
      fileQuery,
      files,
      totalFileCount,
      filesLoading,
      activeFileIndex,
      previewPath,
      preview,
      previewLoading,
      previewError,
      selectedStartLine,
      selectedEndLine,
      searchQuery,
      searchCaseSensitive,
      searchRegex,
      searchGlob,
      searchResults,
      searchTotalMatches,
      searchTruncated,
      searchLoading,
      scripts,
      scriptsLoading,
      scriptFilter,
      error,
    },
    {
      onSelectTab: (tab) => {
        activeTab = tab;
        paint();
        if (tab === 'scripts' && !scriptsLoaded) void loadScripts();
        focusTabInput();
      },
      onFileQueryInput: (q) => {
        fileQuery = q;
        paint();
        void loadFiles(q);
      },
      onSelectFileIndex: (idx) => {
        activeFileIndex = idx;
        paint();
        const target = files[idx];
        if (target) void loadPreview(target.path);
      },
      onAttachFileMention: (path) => {
        injectIntoComposer(`@${path}`);
      },
      onClickPreviewLine: (lineNo, shiftKey) => {
        if (shiftKey && selectedStartLine !== null) {
          selectedEndLine = lineNo;
        } else {
          selectedStartLine = lineNo;
          selectedEndLine = lineNo;
        }
        paint();
      },
      onQuoteSelectedLines: () => {
        if (!preview || selectedStartLine === null) return;
        const minL = Math.min(selectedStartLine, selectedEndLine ?? selectedStartLine);
        const maxL = Math.max(selectedStartLine, selectedEndLine ?? selectedStartLine);
        const allLines = preview.content.split('\n');
        const slice = allLines
          .slice(Math.max(0, minL - preview.startLine), Math.max(0, maxL - preview.startLine + 1))
          .join('\n');
        injectIntoComposer(`@${preview.path}#L${minL}${maxL > minL ? `-L${maxL}` : ''}\n\`\`\`\n${slice}\n\`\`\``);
      },
      onSearchQueryInput: (q) => {
        searchQuery = q;
        paint();
      },
      onSearchGlobInput: (g) => {
        searchGlob = g;
        paint();
      },
      onToggleCaseSensitive: () => {
        searchCaseSensitive = !searchCaseSensitive;
        paint();
        if (searchQuery.trim()) void runSearch();
      },
      onToggleRegex: () => {
        searchRegex = !searchRegex;
        paint();
        if (searchQuery.trim()) void runSearch();
      },
      onRunSearch: () => { void runSearch(); },
      onOpenSearchMatch: (path, lineNo) => {
        void loadPreview(path, lineNo);
      },
      onScriptFilterInput: (q) => {
        scriptFilter = q;
        paint();
      },
      onRunScript: (script) => {
        cleanup();
        ports.onRunScript?.(script);
      },
      onClose: cleanup,
    },
  );

  dialog.addEventListener('keydown', onKeyDown);
  dialog.addEventListener('click', onBackdropClick);
  dialog.addEventListener('close', onNativeClose);

  if (typeof dialog.showModal === 'function') {
    try { dialog.showModal(); } catch { dialog.setAttribute('open', ''); }
  } else {
    dialog.setAttribute('open', '');
  }

  activeExplorer = { dialog, cleanup };

  if (client && convId) {
    void loadFiles('');
    void loadScripts();
  }
  focusTabInput();

  return cleanup;
}
