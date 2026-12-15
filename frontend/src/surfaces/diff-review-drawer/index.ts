/**
 * Interactive Files Changed Review Drawer — lazy declarative lit-html surface.
 *
 * Responsibility: right-docked top-layer review drawer aggregating changed
 * files and inline diffs across the active conversation (or a specific turn),
 * with fuzzy file-tree filtering, word-level + syntax-highlighted hunks,
 * collapsible context folds, and one-click path copy. Zero startup bundle cost.
 */
import './surface.css';
import { defineSurface, type SurfaceHandle } from '../runtime';
import { buildStructuredDiffHunks } from '../../conversation/presentation/diff-highlight';
import {
  renderDiffReviewDrawerView,
  type DiffFileReviewEntry,
  type DiffReviewDrawerViewProps,
} from './view';

export type { DiffFileReviewEntry } from './view';

export interface DiffReviewDrawerPorts {
  readonly document?: Document;
  readonly lang?: () => string;
  readonly turnId?: string;
  readonly files?: readonly DiffFileReviewEntry[];
  readonly copyText?: (text: string) => Promise<void> | void;
  readonly onClose?: () => void;
}

function extractLinesFromDiffBlock(diffBlock: HTMLElement): { oldText: string; newText: string } {
  const oldLines: string[] = [];
  const newLines: string[] = [];
  const rows = diffBlock.querySelectorAll<HTMLElement>('.bdiff-line');
  for (const row of rows) {
    const code = row.querySelector('code');
    const text = code?.textContent ?? '';
    if (row.classList.contains('bdiff-del')) {
      oldLines.push(text);
    } else if (row.classList.contains('bdiff-add')) {
      newLines.push(text);
    } else {
      oldLines.push(text);
      newLines.push(text);
    }
  }
  return {
    oldText: oldLines.join('\n'),
    newText: newLines.join('\n'),
  };
}

function normalizePathKey(path: string): string {
  return path.trim().replace(/^[^:]+:/, '').replace(/^\.\//, '');
}

/** Collect changed files & rendered inline diffs from the mounted conversation DOM. */
export function collectChangedFilesFromDocument(
  doc: Document,
  turnId?: string,
): DiffFileReviewEntry[] {
  const scopeRoot: ParentNode = turnId
    ? (doc.querySelector<HTMLElement>(`[data-turn-id="${CSS.escape ? CSS.escape(turnId) : turnId}"]`) ?? doc)
    : doc;

  // 1. Gather inline diffs indexed by normalized path.
  const diffsByKey = new Map<string, { oldChunks: string[]; newChunks: string[]; el: HTMLElement }>();
  const diffBlocks = scopeRoot.querySelectorAll<HTMLElement>('.bdiff-block');
  for (const diff of diffBlocks) {
    const batchRow = diff.closest<HTMLElement>('.ptool-batch-done-edit');
    const pathEl = batchRow?.querySelector<HTMLElement>('.ptool-batch-path')
      ?? diff.closest<HTMLElement>('.ptool-card, .ptool-group, .conversation-block')
        ?.querySelector<HTMLElement>('.ptool-query, .ptool-batch-path, .fc-path');
    const rawPath = pathEl?.textContent?.trim() || '';
    if (!rawPath) continue;
    const key = normalizePathKey(rawPath);
    const extracted = extractLinesFromDiffBlock(diff);
    const existing = diffsByKey.get(key);
    if (existing) {
      if (extracted.oldText) existing.oldChunks.push(extracted.oldText);
      if (extracted.newText) existing.newChunks.push(extracted.newText);
    } else {
      diffsByKey.set(key, {
        oldChunks: extracted.oldText ? [extracted.oldText] : [],
        newChunks: extracted.newText ? [extracted.newText] : [],
        el: diff,
      });
    }
  }

  // 2. Gather file-change receipt entries and merge with inline diffs.
  const entriesByKey = new Map<string, DiffFileReviewEntry>();
  const orderedKeys: string[] = [];

  const fileRows = scopeRoot.querySelectorAll<HTMLElement>('.conversation-block--file-changes .fc-file');
  for (const row of fileRows) {
    const rawPath = row.querySelector<HTMLElement>('.fc-path')?.textContent?.trim() || row.title?.trim() || '';
    if (!rawPath) continue;
    const action = row.querySelector<HTMLElement>('.fc-action')?.textContent?.trim() || 'modified';
    const colonIdx = rawPath.indexOf(':');
    const hasRoot = colonIdx > 0 && !rawPath.slice(0, colonIdx).includes('/');
    const root = hasRoot ? rawPath.slice(0, colonIdx) : undefined;
    const path = hasRoot ? rawPath.slice(colonIdx + 1) : rawPath;
    const key = normalizePathKey(path);
    const turnEl = row.closest<HTMLElement>('[data-turn-id]');
    const diffData = diffsByKey.get(key);
    const built = diffData
      ? buildStructuredDiffHunks(diffData.oldChunks.join('\n'), diffData.newChunks.join('\n'))
      : { items: [], additions: 0, deletions: 0 };

    if (!entriesByKey.has(key)) orderedKeys.push(key);
    entriesByKey.set(key, {
      id: `file:${key}`,
      path,
      root,
      action,
      turnId: turnEl?.dataset.turnId,
      additions: built.additions,
      deletions: built.deletions,
      items: built.items,
      sourceEl: diffData?.el ?? row,
    });
  }

  // 3. Include any inline diffs whose files weren't in a file-changes receipt block yet.
  for (const [key, diffData] of diffsByKey.entries()) {
    if (entriesByKey.has(key)) continue;
    const built = buildStructuredDiffHunks(
      diffData.oldChunks.join('\n'),
      diffData.newChunks.join('\n'),
    );
    const turnEl = diffData.el.closest<HTMLElement>('[data-turn-id]');
    orderedKeys.push(key);
    entriesByKey.set(key, {
      id: `diff:${key}`,
      path: key,
      action: built.deletions === 0 && built.additions > 0 ? 'created' : 'modified',
      turnId: turnEl?.dataset.turnId,
      additions: built.additions,
      deletions: built.deletions,
      items: built.items,
      sourceEl: diffData.el,
    });
  }

  return orderedKeys.map((k) => entriesByKey.get(k)!);
}

export function filterReviewFiles(
  files: readonly DiffFileReviewEntry[],
  rawQuery: string,
): DiffFileReviewEntry[] {
  const q = rawQuery.trim().toLowerCase();
  if (!q) return files.slice();
  const tokens = q.split(/\s+/).filter(Boolean);
  return files.filter((file) => {
    const hay = `${file.root ?? ''} ${file.path} ${file.action}`.toLowerCase();
    return tokens.every((tok) => hay.includes(tok));
  });
}

const diffReviewDrawerSurface = defineSurface<
  DiffReviewDrawerViewProps,
  {
    onFilterInput: (value: string) => void;
    onSelectFile: (id: string) => void;
    onCopyPath: (path: string) => void;
    onToggleExpandContext: () => void;
    onJumpToTurn: (entry: DiffFileReviewEntry) => void;
    onClose: () => void;
  }
>({
  id: 'diff-review-drawer',
  owner: 'frontend/src/surfaces/diff-review-drawer/index.ts',
  render: renderDiffReviewDrawerView,
});

interface ActiveDrawer {
  dialog: HTMLDialogElement;
  handle: SurfaceHandle<DiffReviewDrawerViewProps>;
  cleanup: () => void;
}

let activeDrawer: ActiveDrawer | null = null;

export function closeDiffReviewDrawer(): void {
  if (!activeDrawer) return;
  const current = activeDrawer;
  activeDrawer = null;
  current.cleanup();
}

export function openDiffReviewDrawer(ports: DiffReviewDrawerPorts = {}): () => void {
  const doc = ports.document ?? document;
  closeDiffReviewDrawer();

  const lang = ports.lang?.() || (typeof doc !== 'undefined' ? doc.documentElement.lang : '') || 'en';
  const files = ports.files ? Array.from(ports.files) : collectChangedFilesFromDocument(doc, ports.turnId);

  const dialog = doc.createElement('dialog');
  dialog.className = 'drd-dialog';
  dialog.setAttribute('aria-label', lang === 'zh' ? '变更文件审查' : 'Files Changed Review');
  const host = doc.createElement('div');
  dialog.appendChild(host);
  doc.body.appendChild(dialog);

  let filterQuery = '';
  let filteredFiles = filterReviewFiles(files, filterQuery);
  let activeFileId = filteredFiles[0]?.id ?? '';
  let expandAllContext = false;
  let copiedPath: string | null = null;
  let closed = false;

  const paint = (): void => {
    if (closed) return;
    handle.update({
      lang,
      files,
      filteredFiles,
      filterQuery,
      activeFileId,
      expandAllContext,
      copiedPath,
    });
  };

  const copyPath = (path: string): void => {
    if (ports.copyText) {
      void ports.copyText(path);
    } else if (typeof navigator !== 'undefined' && navigator.clipboard?.writeText) {
      void navigator.clipboard.writeText(path).catch(() => {});
    }
    copiedPath = path;
    paint();
  };

  const cleanup = (): void => {
    if (closed) return;
    closed = true;
    dialog.removeEventListener('keydown', onKeyDown);
    dialog.removeEventListener('click', onBackdropClick);
    dialog.removeEventListener('close', onNativeClose);
    handle.dispose();
    if (dialog.open && typeof dialog.close === 'function') dialog.close();
    dialog.remove();
    if (activeDrawer?.dialog === dialog) activeDrawer = null;
    ports.onClose?.();
  };

  const onNativeClose = (): void => cleanup();
  const onBackdropClick = (e: MouseEvent): void => {
    if (e.target === dialog) cleanup();
  };

  const onKeyDown = (e: KeyboardEvent): void => {
    const target = e.target as HTMLElement | null;
    const inInput = target?.tagName === 'INPUT' || target?.tagName === 'TEXTAREA';

    if (e.key === 'Escape') {
      e.preventDefault();
      cleanup();
      return;
    }
    if (e.key === '/' && !inInput) {
      e.preventDefault();
      dialog.querySelector<HTMLInputElement>('.drd-filter-input')?.focus();
      return;
    }
    if (e.key === 'c' && !inInput && !e.metaKey && !e.ctrlKey && !e.altKey) {
      const current = filteredFiles.find((f) => f.id === activeFileId) ?? filteredFiles[0];
      if (current) {
        e.preventDefault();
        copyPath(current.root ? `${current.root}:${current.path}` : current.path);
      }
      return;
    }
    if ((e.key === 'ArrowDown' || (!inInput && e.key === 'j')) && filteredFiles.length > 0) {
      e.preventDefault();
      const idx = filteredFiles.findIndex((f) => f.id === activeFileId);
      const next = filteredFiles[(idx + 1 + filteredFiles.length) % filteredFiles.length];
      activeFileId = next.id;
      paint();
      return;
    }
    if ((e.key === 'ArrowUp' || (!inInput && e.key === 'k')) && filteredFiles.length > 0) {
      e.preventDefault();
      const idx = filteredFiles.findIndex((f) => f.id === activeFileId);
      const prev = filteredFiles[(idx - 1 + filteredFiles.length) % filteredFiles.length];
      activeFileId = prev.id;
      paint();
    }
  };

  const handle = diffReviewDrawerSurface.mount(
    host,
    {
      lang,
      files,
      filteredFiles,
      filterQuery,
      activeFileId,
      expandAllContext,
      copiedPath,
    },
    {
      onFilterInput: (value) => {
        filterQuery = value;
        filteredFiles = filterReviewFiles(files, filterQuery);
        if (!filteredFiles.some((f) => f.id === activeFileId)) {
          activeFileId = filteredFiles[0]?.id ?? '';
        }
        paint();
      },
      onSelectFile: (id) => {
        activeFileId = id;
        copiedPath = null;
        paint();
      },
      onCopyPath: copyPath,
      onToggleExpandContext: () => {
        expandAllContext = !expandAllContext;
        paint();
      },
      onJumpToTurn: (entry) => {
        const targetEl = entry.sourceEl;
        cleanup();
        if (targetEl?.isConnected && typeof targetEl.scrollIntoView === 'function') {
          targetEl.scrollIntoView({ behavior: 'smooth', block: 'center' });
        }
      },
      onClose: cleanup,
    },
  );

  dialog.addEventListener('keydown', onKeyDown);
  dialog.addEventListener('click', onBackdropClick);
  dialog.addEventListener('close', onNativeClose);

  if (typeof dialog.showModal === 'function') {
    try {
      dialog.showModal();
    } catch {
      dialog.setAttribute('open', '');
    }
  } else {
    dialog.setAttribute('open', '');
  }

  activeDrawer = { dialog, handle, cleanup };
  return cleanup;
}
