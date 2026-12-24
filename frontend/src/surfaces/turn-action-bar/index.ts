/**
 * Developer Workbench & Busy-Delivery Action Bar + `@file` Composer Mention
 * Autocomplete controller (`turn-action-bar`).
 *
 * Zero polling timers: refreshes strictly on conversation switch, workspace
 * attachment change, or turn settlement via `refresh()`.
 */
import './surface.css';
import { isMacPlatform } from '../../core/platform-shortcut';
import {
  oppositeBusyDeliveryMode,
  readBusyDeliveryMode,
  writeBusyDeliveryMode,
  type BusyDeliveryMode,
} from '../../core/composer-delivery-mode';
import type {
  WorkbenchFileEntry,
  WorkbenchGitStatusResponse,
} from '../../api/endpoint-registry/workbench';
import { defineSurface, type SurfaceHandle } from '../runtime';
import {
  renderTurnActionBarView,
  type TurnActionBarViewPorts,
  type TurnActionBarViewProps,
} from './view';

export interface TurnActionBarHostPorts {
  readonly document?: Document;
  readonly window?: Window;
  readonly textarea?: HTMLTextAreaElement | null;
  readonly lang?: () => string;
  readonly isMac?: boolean;
  readonly readContext: () => {
    readonly convId: string | null;
    readonly isStreaming: boolean;
    readonly hasWorkspace: boolean;
  };
  readonly fetchGitStatus?: (convId: string, signal?: AbortSignal) => Promise<WorkbenchGitStatusResponse | null>;
  readonly fetchScriptCount?: (convId: string, signal?: AbortSignal) => Promise<number>;
  readonly searchMentionFiles?: (convId: string, q: string, signal?: AbortSignal) => Promise<readonly WorkbenchFileEntry[]>;
  readonly onOpenDiff?: (scope: 'snapshot' | 'uncommitted') => void;
  readonly onOpenFiles?: () => void;
  readonly onOpenSearch?: () => void;
  readonly onOpenScripts?: () => void;
  readonly onToggleTerminal?: () => void;
  readonly onTogglePreview?: () => void;
}

export interface TurnActionBarController {
  refresh(opts?: { readonly forceGit?: boolean }): void;
  dispose(): void;
}

const surface = defineSurface<TurnActionBarViewProps, TurnActionBarViewPorts>({
  id: 'turn-action-bar',
  owner: 'frontend/src/surfaces/turn-action-bar/index.ts',
  render: renderTurnActionBarView,
});

/** Extract active `@mention` token immediately before the caret, if any. */
export function extractActiveAtMention(
  text: string,
  caret: number,
): { readonly start: number; readonly end: number; readonly query: string } | null {
  if (caret <= 0 || caret > text.length) return null;
  const before = text.slice(0, caret);
  const match = /(?:^|[\s([{"'])@([^\s@]*)$/.exec(before);
  if (!match) return null;
  const query = match[1];
  const start = caret - query.length - 1;
  return { start, end: caret, query };
}

export function mountTurnActionBar(
  host: HTMLElement,
  ports: TurnActionBarHostPorts,
): TurnActionBarController {
  const doc = ports.document ?? host.ownerDocument;
  const win = ports.window ?? doc.defaultView ?? window;
  const isMac = ports.isMac ?? isMacPlatform();
  const readLang = () => ports.lang?.() || (doc.documentElement.lang?.startsWith('zh') ? 'zh' : 'en');
  const textarea = ports.textarea ?? doc.getElementById('userInput') as HTMLTextAreaElement | null;

  let disposed = false;
  let busyDeliveryMode: BusyDeliveryMode = readBusyDeliveryMode(win.localStorage);
  let lastConvId: string | null = null;
  let lastHasWorkspace = false;
  let isStreaming = false;
  let hasWorkspace = false;
  let gitStatus: WorkbenchGitStatusResponse | null = null;
  let scriptCount = 0;

  let mentionRange: { start: number; end: number; query: string } | null = null;
  let mentionFiles: readonly WorkbenchFileEntry[] = [];
  let mentionActiveIndex = 0;
  let gitAbort: AbortController | null = null;
  let mentionAbort: AbortController | null = null;
  let handle: SurfaceHandle<TurnActionBarViewProps> | null = null;

  const paint = (): void => {
    if (disposed || !handle) return;
    handle.update({
      lang: readLang(),
      isMac,
      isStreaming,
      busyDeliveryMode,
      hasWorkspace,
      gitStatus,
      scriptCount,
      mentionQuery: mentionRange ? mentionRange.query : null,
      mentionFiles,
      mentionActiveIndex,
    });
  };

  const fetchWorkspaceMeta = (convId: string): void => {
    gitAbort?.abort();
    gitAbort = typeof AbortController !== 'undefined' ? new AbortController() : null;
    const signal = gitAbort?.signal;

    const loadGit = ports.fetchGitStatus
      ? ports.fetchGitStatus(convId, signal)
      : (typeof fetch === 'function'
          ? fetch(`/api/v4/conversations/${encodeURIComponent(convId)}/workbench/git/status`, {
              credentials: 'same-origin',
              signal,
            }).then((r) => (r.ok ? r.json() : null)).then((j) => (j?.data ?? null) as WorkbenchGitStatusResponse | null)
          : Promise.resolve(null));

    const loadScripts = ports.fetchScriptCount
      ? ports.fetchScriptCount(convId, signal)
      : (typeof fetch === 'function'
          ? fetch(`/api/v4/conversations/${encodeURIComponent(convId)}/workbench/scripts`, {
              credentials: 'same-origin',
              signal,
            }).then((r) => (r.ok ? r.json() : null)).then((j) => (Array.isArray(j?.data?.scripts) ? j.data.scripts.length : 0))
          : Promise.resolve(0));

    void Promise.all([loadGit.catch(() => null), loadScripts.catch(() => 0)]).then(([st, count]) => {
      if (disposed || lastConvId !== convId) return;
      gitStatus = st;
      scriptCount = count;
      paint();
    });
  };

  const applyMentionPick = (path: string): void => {
    if (!textarea || !mentionRange) return;
    const before = textarea.value.slice(0, mentionRange.start);
    const after = textarea.value.slice(mentionRange.end);
    const inserted = `@${path} `;
    textarea.value = `${before}${inserted}${after}`;
    const nextPos = before.length + inserted.length;
    textarea.selectionStart = nextPos;
    textarea.selectionEnd = nextPos;
    mentionRange = null;
    mentionFiles = [];
    mentionActiveIndex = 0;
    textarea.dispatchEvent(new Event('input', { bubbles: true }));
    textarea.focus();
    paint();
  };

  const onInput = (): void => {
    if (!textarea || !hasWorkspace || !lastConvId) {
      if (mentionRange) {
        mentionRange = null;
        mentionFiles = [];
        paint();
      }
      return;
    }
    const caret = textarea.selectionStart ?? textarea.value.length;
    const detected = extractActiveAtMention(textarea.value, caret);
    if (!detected) {
      if (mentionRange) {
        mentionRange = null;
        mentionFiles = [];
        paint();
      }
      return;
    }
    mentionRange = detected;
    mentionActiveIndex = 0;
    const convId = lastConvId;
    mentionAbort?.abort();
    mentionAbort = typeof AbortController !== 'undefined' ? new AbortController() : null;
    const signal = mentionAbort?.signal;

    const loader = ports.searchMentionFiles
      ? ports.searchMentionFiles(convId, detected.query, signal)
      : (typeof fetch === 'function'
          ? fetch(
              `/api/v4/conversations/${encodeURIComponent(convId)}/workbench/files?q=${encodeURIComponent(detected.query)}&limit=8`,
              { credentials: 'same-origin', signal },
            )
              .then((r) => (r.ok ? r.json().catch(() => null) : null))
              .then((j) => (Array.isArray(j?.data?.files) ? j.data.files : []) as WorkbenchFileEntry[])
          : Promise.resolve([]));

    void loader.then((list) => {
      if (disposed || lastConvId !== convId || !mentionRange || mentionRange.query !== detected.query) return;
      mentionFiles = Array.isArray(list) ? list.slice(0, 8) : [];
      mentionActiveIndex = 0;
      paint();
    }).catch(() => {});
  };

  const onKeyDown = (e: KeyboardEvent): void => {
    if (!mentionRange || mentionFiles.length === 0) return;
    if (e.key === 'ArrowDown') {
      e.preventDefault();
      e.stopPropagation();
      mentionActiveIndex = (mentionActiveIndex + 1) % mentionFiles.length;
      paint();
    } else if (e.key === 'ArrowUp') {
      e.preventDefault();
      e.stopPropagation();
      mentionActiveIndex = (mentionActiveIndex - 1 + mentionFiles.length) % mentionFiles.length;
      paint();
    } else if (e.key === 'Tab' || (e.key === 'Enter' && !e.shiftKey && !e.metaKey && !e.ctrlKey)) {
      e.preventDefault();
      e.stopPropagation();
      const chosen = mentionFiles[mentionActiveIndex];
      if (chosen) applyMentionPick(chosen.path);
    } else if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      mentionRange = null;
      mentionFiles = [];
      paint();
    }
  };

  textarea?.addEventListener('input', onInput);
  textarea?.addEventListener('keydown', onKeyDown, true);

  handle = surface.mount(
    host,
    {
      lang: readLang(),
      isMac,
      isStreaming,
      busyDeliveryMode,
      hasWorkspace,
      gitStatus,
      scriptCount,
      mentionQuery: null,
      mentionFiles: [],
      mentionActiveIndex: 0,
    },
    {
      onToggleBusyDeliveryMode: () => {
        busyDeliveryMode = writeBusyDeliveryMode(
          oppositeBusyDeliveryMode(busyDeliveryMode),
          win.localStorage,
        );
        paint();
      },
      onOpenDiff: (scope) => { ports.onOpenDiff?.(scope); },
      onOpenFiles: () => { ports.onOpenFiles?.(); },
      onOpenSearch: () => { ports.onOpenSearch?.(); },
      onOpenScripts: () => { ports.onOpenScripts?.(); },
      onToggleTerminal: () => { ports.onToggleTerminal?.(); },
      onTogglePreview: () => { ports.onTogglePreview?.(); },
      onPickMentionFile: applyMentionPick,
      onDismissMention: () => {
        mentionRange = null;
        mentionFiles = [];
        paint();
      },
    },
  );

  const refresh = (opts: { readonly forceGit?: boolean } = {}): void => {
    if (disposed) return;
    const ctx = ports.readContext();
    const convChanged = ctx.convId !== lastConvId;
    const wsChanged = ctx.hasWorkspace !== lastHasWorkspace;
    const settledNow = isStreaming && !ctx.isStreaming;

    isStreaming = ctx.isStreaming;
    hasWorkspace = ctx.hasWorkspace;
    lastConvId = ctx.convId;
    lastHasWorkspace = ctx.hasWorkspace;
    busyDeliveryMode = readBusyDeliveryMode(win.localStorage);

    if (!hasWorkspace || !ctx.convId) {
      gitStatus = null;
      scriptCount = 0;
      mentionRange = null;
      mentionFiles = [];
      paint();
      return;
    }

    paint();
    if (convChanged || wsChanged || settledNow || opts.forceGit) {
      fetchWorkspaceMeta(ctx.convId);
    }
  };

  refresh();

  return {
    refresh,
    dispose() {
      if (disposed) return;
      disposed = true;
      gitAbort?.abort();
      mentionAbort?.abort();
      textarea?.removeEventListener('input', onInput);
      textarea?.removeEventListener('keydown', onKeyDown, true);
      handle?.dispose();
      handle = null;
    },
  };
}
