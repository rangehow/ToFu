/**
 * Interactive Files Changed Review Drawer v2 — lazy declarative lit-html surface.
 *
 * Full functional superset over T3 Code:
 * - 4 authoritative diff scopes: Shadow-Git Turn Snapshots / Uncommitted / Branch vs Base / Commits
 * - Unified & Side-by-Side Split diff modes (shortcut `s`, persisted preference)
 * - Multi-file Line-Level Inline Review Comments -> Composer Context Chips
 * - Per-file Stage/Unstage, Shadow-Git Revert File, Branch & Rewind + 1-click Undo
 * - Isolated Git Worktree creation + One-Click Commit / Push / GitHub PR
 *
 * Zero startup bundle cost.
 */
import './surface.css';
import { defineSurface, type SurfaceHandle } from '../runtime';
import { copyTextToClipboard } from '../../core/clipboard';
import { buildStructuredDiffHunks } from '../../conversation/presentation/diff-highlight';
import {
  checkpointDiffToReviewEntries,
  createHttpCheckpointClient,
  resolveActiveConvId,
  type CheckpointCompareMode,
  type WorkspaceCheckpointClient,
  type WorkspaceCheckpointRecord,
} from './checkpoints';
import {
  createHttpDiffWorkbenchClient,
  formatInlineReviewCommentsForComposer,
  workbenchDiffToReviewEntries,
  type DiffDrawerScope,
  type DiffInlineComment,
  type DiffLayoutMode,
  type DiffWorkbenchClient,
  type WorkbenchGitStatusResponse,
} from './workbench-client';
import {
  renderDiffReviewDrawerView,
  type CommentDraftTarget,
  type DiffFileReviewEntry,
  type DiffReviewDrawerViewPorts,
  type DiffReviewDrawerViewProps,
  type DrawerFeedbackBanner,
  type DrawerProblem,
  type GitCommitDraftState,
  type PendingCheckpointAction,
} from './view';

export type { DiffFileReviewEntry } from './view';
export type {
  CheckpointCompareMode,
  WorkspaceCheckpointClient,
  WorkspaceCheckpointDiffFile,
  WorkspaceCheckpointDiffResponse,
  WorkspaceCheckpointFileStat,
  WorkspaceCheckpointListResponse,
  WorkspaceCheckpointRecord,
  WorkspaceRevertFileResponse,
  WorkspaceRewindResponse,
} from './checkpoints';
export type {
  DiffDrawerScope,
  DiffInlineComment,
  DiffLayoutMode,
  DiffSplitPairRow,
  DiffWorkbenchClient,
  WorkbenchGitBranchResponse,
  WorkbenchGitCommitResponse,
  WorkbenchGitDiffResponse,
  WorkbenchGitDiffScope,
  WorkbenchGitStatusResponse,
} from './workbench-client';
export {
  checkpointDiffToReviewEntries,
  createHttpCheckpointClient,
  parseUnifiedPatchToHunkItems,
  resolveActiveConvId,
} from './checkpoints';
export {
  buildSplitDiffPairs,
  createHttpDiffWorkbenchClient,
  formatInlineReviewCommentsForComposer,
  workbenchDiffToReviewEntries,
} from './workbench-client';

const LAYOUT_STORAGE_KEY = 'tofu_diff_layout_mode';

export interface DiffReviewDrawerPorts {
  readonly document?: Document;
  readonly lang?: () => string;
  readonly convId?: string;
  readonly turnId?: string;
  readonly initialScope?: DiffDrawerScope;
  readonly files?: readonly DiffFileReviewEntry[];
  readonly checkpointClient?: WorkspaceCheckpointClient;
  readonly workbenchClient?: DiffWorkbenchClient;
  readonly fetchImpl?: typeof fetch;
  readonly copyText?: (text: string) => Promise<void> | void;
  readonly onSendReviewComments?: (formattedPrompt: string, comments: readonly DiffInlineComment[]) => void;
  readonly onBindWorktreePath?: (worktreePath: string, branch: string) => Promise<void> | void;
  readonly onClose?: () => void;
}

function readStoredLayout(doc: Document): DiffLayoutMode {
  try {
    const raw = doc.defaultView?.localStorage?.getItem(LAYOUT_STORAGE_KEY);
    if (raw === 'split' || raw === 'unified') return raw;
  } catch { /* ignore */ }
  return 'unified';
}

function writeStoredLayout(doc: Document, mode: DiffLayoutMode): void {
  try {
    doc.defaultView?.localStorage?.setItem(LAYOUT_STORAGE_KEY, mode);
  } catch { /* ignore */ }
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
  const escapedTurnId = turnId
    ? (typeof CSS !== 'undefined' && typeof CSS.escape === 'function'
        ? CSS.escape(turnId)
        : turnId.replace(/["\\]/g, '\\$&'))
    : '';
  const scopeRoot: ParentNode = turnId
    ? (doc.querySelector<HTMLElement>(`[data-turn-id="${escapedTurnId}"]`) ?? doc)
    : doc;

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
      patchStatus: diffData ? 'ready' : 'recorded',
    });
  }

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
      patchStatus: 'ready',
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

function describeLoadProblem(
  error: unknown,
  isZh: boolean,
  kind: 'diff' | 'file',
): DrawerProblem {
  const detail = error instanceof Error ? error.message : String(error);
  const lower = detail.toLowerCase();
  if (lower.includes('truncat') || lower.includes('too large') || lower.includes('exceeds')) {
    return {
      message: kind === 'file'
        ? (isZh ? '这个文件的差异过大，无法内联显示。' : 'This file is too large to display inline.')
        : (isZh ? '这份快照的差异内容过大，无法一次性加载。' : 'This snapshot diff is too large to load at once.'),
      detail,
    };
  }
  if (lower.includes('timeout') || lower.includes('timed out')) {
    return {
      message: isZh ? '加载超时，请重试。' : 'Loading timed out. Please retry.',
      detail,
    };
  }
  return {
    message: kind === 'file'
      ? (isZh ? '无法加载这个文件的差异。' : 'Could not load this file diff.')
      : (isZh ? '无法加载快照差异。' : 'Could not load the snapshot diff.'),
    detail,
  };
}

const diffReviewDrawerSurface = defineSurface<
  DiffReviewDrawerViewProps,
  DiffReviewDrawerViewPorts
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
  const isZh = lang === 'zh';
  const domFiles = ports.files ? Array.from(ports.files) : collectChangedFilesFromDocument(doc, ports.turnId);
  const convId = ports.convId?.trim() || resolveActiveConvId(doc) || null;
  const checkpointClient = convId
    ? (ports.checkpointClient ?? createHttpCheckpointClient(ports.fetchImpl))
    : null;
  const workbenchClient = convId
    ? (ports.workbenchClient ?? (ports.checkpointClient && !ports.fetchImpl ? null : createHttpDiffWorkbenchClient(ports.fetchImpl)))
    : null;

  const dialog = doc.createElement('dialog');
  dialog.className = 'drd-dialog';
  dialog.setAttribute('aria-label', isZh ? '变更文件审查' : 'Files Changed Review');
  const host = doc.createElement('div');
  host.className = 'drd-host';
  dialog.appendChild(host);
  doc.body.appendChild(dialog);

  let files: DiffFileReviewEntry[] = domFiles;
  let filterQuery = '';
  let filteredFiles = filterReviewFiles(files, filterQuery);
  let activeFileId = filteredFiles[0]?.id ?? '';
  let expandAllContext = false;
  let copiedPath: string | null = null;
  let closed = false;

  // v2 state
  let diffScope: DiffDrawerScope = ports.initialScope ?? 'snapshot';
  let layoutMode: DiffLayoutMode = readStoredLayout(doc);
  let gitStatus: WorkbenchGitStatusResponse | null = null;
  let selectedCommitSha: string | null = null;
  let selectedBaseBranch: string | null = null;
  let commitDraft: GitCommitDraftState = {
    open: false,
    message: '',
    stageAll: true,
    prDraft: false,
    prBase: '',
  };
  let worktreePromptOpen = false;
  let worktreeBranchInput = '';
  let commentDraft: CommentDraftTarget | null = null;
  let reviewComments: DiffInlineComment[] = [];
  let commentSeq = 0;

  // Shadow-git checkpoint timeline state
  let checkpointsEnabled = false;
  let checkpointsLoading = Boolean(checkpointClient);
  let snapshotListFailed = false;
  let diffLoading = false;
  let actionBusy = false;
  let checkpoints: WorkspaceCheckpointRecord[] = [];
  let selectedCheckpointId: string | null = null;
  let compareMode: CheckpointCompareMode = 'parent';
  let diffFromLabel: string | null = null;
  let diffToLabel: string | null = null;
  let diffError: DrawerProblem | null = null;
  let filePatchLoadingId: string | null = null;
  let filePatchError: DrawerProblem | null = null;
  let filePatchEpoch = 0;
  let filePatchAbort: AbortController | null = null;
  let pendingAction: PendingCheckpointAction | null = null;
  let feedback: DrawerFeedbackBanner | null = null;

  let loadEpoch = 0;
  let activeAbort: AbortController | null = null;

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
      diffScope,
      layoutMode,
      gitStatus,
      selectedCommitSha,
      selectedBaseBranch,
      commitDraft,
      worktreePromptOpen,
      worktreeBranchInput,
      commentDraft,
      reviewComments,
      checkpointsEnabled,
      checkpointsLoading,
      diffLoading,
      actionBusy,
      checkpoints,
      selectedCheckpointId,
      hasChatFiles: domFiles.length > 0,
      compareMode,
      diffFromLabel,
      diffToLabel,
      diffError,
      filePatchLoading: Boolean(activeFileId && filePatchLoadingId === activeFileId),
      filePatchError,
      pendingAction,
      feedback,
    });
  };

  const applyFiles = (nextFiles: DiffFileReviewEntry[]): void => {
    files = nextFiles;
    filteredFiles = filterReviewFiles(files, filterQuery);
    if (!filteredFiles.some((f) => f.id === activeFileId)) {
      activeFileId = filteredFiles[0]?.id ?? '';
    }
  };

  const resetFilePatch = (): void => {
    filePatchAbort?.abort();
    filePatchAbort = null;
    filePatchLoadingId = null;
    filePatchError = null;
    filePatchEpoch += 1;
  };

  const loadFilePatch = async (entry: DiffFileReviewEntry): Promise<void> => {
    if (!checkpointClient || !convId || !selectedCheckpointId || closed) return;
    if ((entry.patchStatus ?? 'ready') !== 'omitted') return;
    if (filePatchLoadingId === entry.id) return;
    filePatchAbort?.abort();
    filePatchAbort = typeof AbortController !== 'undefined' ? new AbortController() : null;
    const epoch = ++filePatchEpoch;
    const cpId = selectedCheckpointId;
    const mode = compareMode;
    filePatchLoadingId = entry.id;
    filePatchError = null;
    paint();
    try {
      const diff = await checkpointClient.getCheckpointDiff(
        convId,
        cpId,
        mode,
        filePatchAbort?.signal,
        [entry.path],
      );
      if (closed || epoch !== filePatchEpoch) return;
      filePatchLoadingId = null;
      const updated = checkpointDiffToReviewEntries(diff, entry.turnId)[0];
      const idx = files.findIndex((f) => f.id === entry.id);
      if (idx >= 0) {
        files = files.slice();
        files[idx] = updated
          ? { ...entry, ...updated, id: entry.id, sourceEl: entry.sourceEl }
          : { ...entry, patchStatus: 'ready' };
        filteredFiles = filterReviewFiles(files, filterQuery);
      }
      paint();
    } catch (error: unknown) {
      if (closed || epoch !== filePatchEpoch) return;
      filePatchLoadingId = null;
      filePatchError = describeLoadProblem(error, isZh, 'file');
      paint();
    }
  };

  const maybeLoadActivePatch = (): void => {
    if (diffScope !== 'snapshot') return;
    const active = filteredFiles.find((f) => f.id === activeFileId) ?? filteredFiles[0] ?? null;
    if (active && active.patchStatus === 'omitted' && !filePatchLoadingId && !filePatchError) {
      void loadFilePatch(active);
    }
  };

  const selectFile = (id: string): void => {
    if (id !== activeFileId) {
      resetFilePatch();
    }
    activeFileId = id;
    copiedPath = null;
    commentDraft = null;
    paint();
    maybeLoadActivePatch();
  };

  const loadGitStatus = async (): Promise<void> => {
    if (!workbenchClient || !convId || closed) return;
    try {
      const st = await workbenchClient.gitStatus(convId, activeAbort?.signal);
      if (closed) return;
      gitStatus = st;
      if (!selectedBaseBranch && st.baseBranch) selectedBaseBranch = st.baseBranch;
      if (!selectedCommitSha && st.recentCommits[0]?.sha) selectedCommitSha = st.recentCommits[0].sha;
      if (!commitDraft.prBase && st.baseBranch) commitDraft = { ...commitDraft, prBase: st.baseBranch };
      paint();
    } catch {
      // Silently preserve snapshot/DOM review when git workbench isn't available.
    }
  };

  const loadGitScopedDiff = async (scope: 'uncommitted' | 'branch' | 'commit', epoch: number): Promise<void> => {
    if (!workbenchClient || !convId || closed) return;
    diffLoading = true;
    diffError = null;
    resetFilePatch();
    paint();
    try {
      const diff = await workbenchClient.gitDiff(
        convId,
        {
          scope,
          base: scope === 'branch' ? (selectedBaseBranch || gitStatus?.baseBranch || undefined) : undefined,
          sha: scope === 'commit' ? (selectedCommitSha || gitStatus?.recentCommits[0]?.sha || undefined) : undefined,
        },
        activeAbort?.signal,
      );
      if (closed || epoch !== loadEpoch) return;
      diffLoading = false;
      diffFromLabel = diff.fromLabel;
      diffToLabel = diff.toLabel;
      applyFiles(workbenchDiffToReviewEntries(diff));
      paint();
    } catch (error: unknown) {
      if (closed || epoch !== loadEpoch) return;
      diffLoading = false;
      const msg = error instanceof Error ? error.message : String(error);
      feedback = {
        tone: 'error',
        message: isZh ? `加载 Git 差异失败：${msg}` : `Failed to load git diff: ${msg}`,
      };
      paint();
    }
  };
  const loadCheckpointDiff = async (
    checkpointId: string,
    mode: CheckpointCompareMode,
    epoch: number,
  ): Promise<void> => {
    if (!checkpointClient || !convId || closed) return;
    diffLoading = true;
    selectedCheckpointId = checkpointId;
    compareMode = mode;
    diffError = null;
    resetFilePatch();
    paint();
    try {
      const cp = checkpoints.find((c) => c.id === checkpointId);
      const diff = await checkpointClient.getCheckpointDiff(
        convId,
        checkpointId,
        mode,
        activeAbort?.signal,
      );
      if (closed || epoch !== loadEpoch) return;
      diffLoading = false;
      diffFromLabel = diff.fromId;
      diffToLabel = diff.toLabel;
      applyFiles(checkpointDiffToReviewEntries(diff, cp?.turnId));
      paint();
      const active = files.find((f) => f.id === activeFileId);
      if (active && active.patchStatus === 'omitted') {
        void loadFilePatch(active);
      }
    } catch (error: unknown) {
      if (closed || epoch !== loadEpoch) return;
      diffLoading = false;
      diffError = describeLoadProblem(error, isZh, 'diff');
      files = [];
      filteredFiles = [];
      activeFileId = '';
      paint();
    }
  };

  const loadCheckpoints = async (preferCheckpointId?: string | null): Promise<void> => {
    if (!checkpointClient || !convId || closed) return;
    activeAbort?.abort();
    activeAbort = typeof AbortController !== 'undefined' ? new AbortController() : null;
    loadEpoch += 1;
    const epoch = loadEpoch;
    checkpointsLoading = true;
    paint();

    try {
      const list = await checkpointClient.listCheckpoints(convId, activeAbort?.signal);
      if (closed || epoch !== loadEpoch) return;
      checkpointsLoading = false;
      snapshotListFailed = false;
      if (feedback?.retry === 'checkpoints') feedback = null;
      checkpoints = Array.from(list.checkpoints ?? []);
      checkpointsEnabled = Boolean(list.hasWorkspace && checkpoints.length > 0);
      if (!checkpointsEnabled) {
        selectedCheckpointId = null;
        if (diffScope === 'snapshot') {
          diffFromLabel = null;
          diffToLabel = null;
          diffError = null;
          resetFilePatch();
          applyFiles(domFiles);
        }
        paint();
        return;
      }

      const turnMatched = ports.turnId
        ? checkpoints.slice().reverse().find((c) => c.turnId === ports.turnId)?.id
        : undefined;
      const preferred = (preferCheckpointId && checkpoints.find((c) => c.id === preferCheckpointId)?.id)
        || (selectedCheckpointId && checkpoints.find((c) => c.id === selectedCheckpointId)?.id)
        || turnMatched
        || (!ports.turnId ? checkpoints[checkpoints.length - 1]?.id : undefined)
        || null;

      if (preferred && diffScope === 'snapshot') {
        await loadCheckpointDiff(preferred, compareMode, epoch);
      } else if (diffScope === 'snapshot') {
        selectedCheckpointId = null;
        diffFromLabel = null;
        diffToLabel = null;
        diffError = null;
        resetFilePatch();
        applyFiles(domFiles);
        paint();
      } else {
        selectedCheckpointId = preferred;
        paint();
      }
    } catch (error: unknown) {
      if (closed || epoch !== loadEpoch) return;
      const wasEnabled = checkpointsEnabled;
      checkpointsLoading = false;
      snapshotListFailed = true;
      if (!wasEnabled && diffScope === 'snapshot') {
        applyFiles(domFiles);
      }
      const detail = (error instanceof Error ? error.message : String(error)).trim();
      const cause = detail ? (isZh ? `：${detail}` : `: ${detail}`) : '';
      feedback = {
        tone: 'error',
        message: wasEnabled
          ? (isZh ? `刷新快照列表失败${cause}` : `Failed to refresh snapshots${cause}`)
          : diffScope === 'snapshot'
            ? (isZh
                ? `快照列表暂不可用，已显示对话记录的文件变更${cause}`
                : `Snapshots are unavailable; showing files recorded in the chat${cause}`)
            : (isZh ? `快照列表暂不可用${cause}` : `Snapshots are unavailable${cause}`),
        retry: 'checkpoints',
      };
      paint();
    }
  };

  const executeRevertFile = async (checkpointId: string, path: string): Promise<void> => {
    if (!checkpointClient || !convId || closed) return;
    actionBusy = true;
    feedback = null;
    paint();
    try {
      const result = await checkpointClient.revertFile(convId, checkpointId, path, { branch: true });
      if (closed) return;
      actionBusy = false;
      pendingAction = null;
      const safety = result.safetyCheckpoint;
      feedback = {
        tone: 'success',
        message: isZh
          ? `已将 ${result.path} 恢复至检查点 ${result.checkpointId}。`
          : `Reverted ${result.path} to checkpoint ${result.checkpointId}.`,
        undoCheckpointId: safety?.id ?? null,
        undoCheckpointLabel: safety?.label ?? null,
      };
      await loadCheckpoints(checkpointId);
      void loadGitStatus();
    } catch (error: unknown) {
      if (closed) return;
      actionBusy = false;
      const msg = error instanceof Error ? error.message : String(error);
      feedback = {
        tone: 'error',
        message: isZh ? `恢复文件失败：${msg}` : `Revert file failed: ${msg}`,
      };
      paint();
    }
  };

  const executeRewind = async (
    checkpointId: string,
    branch: boolean,
    branchLabel?: string,
    isUndo = false,
  ): Promise<void> => {
    if (!checkpointClient || !convId || closed) return;
    actionBusy = true;
    feedback = null;
    paint();
    try {
      const result = await checkpointClient.rewind(convId, checkpointId, {
        branch,
        branchLabel,
      });
      if (closed) return;
      actionBusy = false;
      pendingAction = null;
      const branchCp = result.branchCheckpoint;
      const touched = result.restored.length + result.removed.length;
      feedback = {
        tone: 'success',
        message: isUndo
          ? (isZh
              ? `已撤销并恢复至安全快照 ${result.checkpointId}（更新 ${touched} 个文件）。`
              : `Restored safety snapshot ${result.checkpointId} (${touched} file${touched === 1 ? '' : 's'} updated).`)
          : branch && branchCp
            ? (isZh
                ? `已分支保存 ${branchCp.label} 并回退至 ${result.checkpointId}（更新 ${touched} 个文件）。`
                : `Branched ${branchCp.label} and rewound to ${result.checkpointId} (${touched} file${touched === 1 ? '' : 's'} updated).`)
            : (isZh
                ? `已回退工作区至 ${result.checkpointId}（更新 ${touched} 个文件）。`
                : `Rewound workspace to ${result.checkpointId} (${touched} file${touched === 1 ? '' : 's'} updated).`),
        undoCheckpointId: isUndo ? null : (branchCp?.id ?? null),
        undoCheckpointLabel: isUndo ? null : (branchCp?.label ?? null),
      };
      await loadCheckpoints(result.checkpointId);
      void loadGitStatus();
    } catch (error: unknown) {
      if (closed) return;
      actionBusy = false;
      const msg = error instanceof Error ? error.message : String(error);
      feedback = {
        tone: 'error',
        message: isZh ? `回退工作区失败：${msg}` : `Rewind failed: ${msg}`,
      };
      paint();
    }
  };

  const copyPath = (path: string): void => {
    if (ports.copyText) {
      void ports.copyText(path);
    } else {
      void copyTextToClipboard(path);
    }
    copiedPath = path;
    paint();
  };

  const cleanup = (): void => {
    if (closed) return;
    closed = true;
    activeAbort?.abort();
    filePatchAbort?.abort();
    dialog.removeEventListener('keydown', onKeyDown);
    dialog.removeEventListener('cancel', onNativeCancel);
    dialog.removeEventListener('click', onBackdropClick);
    dialog.removeEventListener('close', onNativeClose);
    handle.dispose();
    if (dialog.open && typeof dialog.close === 'function') dialog.close();
    dialog.remove();
    if (activeDrawer?.dialog === dialog) activeDrawer = null;
    ports.onClose?.();
  };

  const onNativeClose = (): void => cleanup();
  const onNativeCancel = (e: Event): void => {
    e.preventDefault();
    if (commentDraft) {
      commentDraft = null;
      paint();
      return;
    }
    if (pendingAction && !actionBusy) {
      pendingAction = null;
      paint();
      return;
    }
    cleanup();
  };
  const onBackdropClick = (e: MouseEvent): void => {
    if (e.target === dialog) cleanup();
  };

  const onKeyDown = (e: KeyboardEvent): void => {
    const target = e.target as HTMLElement | null;
    const inInput = target?.tagName === 'INPUT'
      || target?.tagName === 'TEXTAREA'
      || target?.tagName === 'SELECT';

    if (e.key === 'Escape') {
      e.preventDefault();
      if (commentDraft) {
        commentDraft = null;
        paint();
        return;
      }
      if (pendingAction && !actionBusy) {
        pendingAction = null;
        paint();
        return;
      }
      cleanup();
      return;
    }
    if (e.key === '/' && !inInput) {
      e.preventDefault();
      dialog.querySelector<HTMLInputElement>('.drd-filter-input')?.focus();
      return;
    }
    if (e.key === 's' && !inInput && !e.metaKey && !e.ctrlKey && !e.altKey) {
      e.preventDefault();
      layoutMode = layoutMode === 'unified' ? 'split' : 'unified';
      writeStoredLayout(doc, layoutMode);
      paint();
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
      selectFile(next.id);
      return;
    }
    if ((e.key === 'ArrowUp' || (!inInput && e.key === 'k')) && filteredFiles.length > 0) {
      e.preventDefault();
      const idx = filteredFiles.findIndex((f) => f.id === activeFileId);
      const prev = filteredFiles[(idx - 1 + filteredFiles.length) % filteredFiles.length];
      selectFile(prev.id);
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
      diffScope,
      layoutMode,
      gitStatus,
      selectedCommitSha,
      selectedBaseBranch,
      commitDraft,
      worktreePromptOpen,
      worktreeBranchInput,
      commentDraft,
      reviewComments,
      checkpointsEnabled,
      checkpointsLoading,
      diffLoading,
      actionBusy,
      checkpoints,
      selectedCheckpointId,
      hasChatFiles: domFiles.length > 0,
      compareMode,
      diffFromLabel,
      diffToLabel,
      diffError,
      filePatchLoading: false,
      filePatchError,
      pendingAction,
      feedback,
    },
    {
      onFilterInput: (value) => {
        filterQuery = value;
        filteredFiles = filterReviewFiles(files, filterQuery);
        if (!filteredFiles.some((f) => f.id === activeFileId)) {
          resetFilePatch();
          activeFileId = filteredFiles[0]?.id ?? '';
        }
        paint();
        maybeLoadActivePatch();
      },
      onClearFilter: () => {
        if (!filterQuery) return;
        filterQuery = '';
        filteredFiles = filterReviewFiles(files, filterQuery);
        resetFilePatch();
        activeFileId = filteredFiles[0]?.id ?? '';
        paint();
        maybeLoadActivePatch();
      },
      onSelectFile: (id) => {
        selectFile(id);
      },
      onCopyPath: copyPath,
      onToggleExpandContext: () => {
        expandAllContext = !expandAllContext;
        paint();
      },
      onChangeLayoutMode: (mode) => {
        if (layoutMode === mode) return;
        layoutMode = mode;
        writeStoredLayout(doc, mode);
        paint();
      },
      onChangeDiffScope: (scope) => {
        if (diffScope === scope) return;
        diffScope = scope;
        pendingAction = null;
        commentDraft = null;
        loadEpoch += 1;
        const epoch = loadEpoch;
        if (scope === 'snapshot') {
          if (selectedCheckpointId && checkpointClient) {
            void loadCheckpointDiff(selectedCheckpointId, compareMode, epoch);
          } else if (checkpointClient && snapshotListFailed) {
            void loadCheckpoints();
          } else {
            applyFiles(domFiles);
            paint();
          }
        } else {
          void loadGitScopedDiff(scope, epoch);
        }
      },
      onSelectCommitSha: (sha) => {
        selectedCommitSha = sha;
        if (diffScope === 'commit') {
          loadEpoch += 1;
          void loadGitScopedDiff('commit', loadEpoch);
        }
      },
      onSelectBaseBranch: (branch) => {
        selectedBaseBranch = branch;
        if (diffScope === 'branch') {
          loadEpoch += 1;
          void loadGitScopedDiff('branch', loadEpoch);
        }
      },
      onToggleStageFile: (path, currentlyStaged) => {
        if (!workbenchClient || !convId || actionBusy) return;
        actionBusy = true;
        paint();
        void workbenchClient.gitStage(convId, { paths: [path], unstage: currentlyStaged })
          .then((st) => {
            if (closed) return;
            actionBusy = false;
            gitStatus = st;
            paint();
          })
          .catch((error: unknown) => {
            if (closed) return;
            actionBusy = false;
            const msg = error instanceof Error ? error.message : String(error);
            feedback = { tone: 'error', message: msg };
            paint();
          });
      },
      onToggleCommitPanel: () => {
        commitDraft = { ...commitDraft, open: !commitDraft.open };
        if (commitDraft.open) worktreePromptOpen = false;
        paint();
      },
      onCommitMessageInput: (value) => {
        commitDraft = { ...commitDraft, message: value };
        paint();
      },
      onToggleCommitStageAll: () => {
        commitDraft = { ...commitDraft, stageAll: !commitDraft.stageAll };
        paint();
      },
      onTogglePrDraft: () => {
        commitDraft = { ...commitDraft, prDraft: !commitDraft.prDraft };
        paint();
      },
      onExecuteGitCommit: (mode) => {
        if (!workbenchClient || !convId || actionBusy) return;
        actionBusy = true;
        feedback = null;
        paint();
        void workbenchClient.gitCommit(convId, {
          message: commitDraft.message.trim() || undefined,
          stageAll: commitDraft.stageAll,
          push: mode === 'push' || mode === 'pr',
          createPr: mode === 'pr',
          prBase: commitDraft.prBase || undefined,
          prDraft: commitDraft.prDraft,
        })
          .then((res) => {
            if (closed) return;
            actionBusy = false;
            gitStatus = res.status;
            commitDraft = { ...commitDraft, open: false, message: '' };
            const shaPart = res.shortSha ? ` (${res.shortSha})` : '';
            const prNotice = res.prError ? ` · PR: ${res.prError}` : '';
            feedback = {
              tone: res.prError ? 'error' : 'success',
              message: isZh
                ? `已完成${res.committed ? `提交${shaPart}` : ''}${res.pushed ? '并推送' : ''}${res.prUrl ? '，PR 已创建' : ''}${prNotice}`
                : `${res.committed ? `Committed${shaPart}` : 'Synced'}${res.pushed ? ' & pushed' : ''}${res.prUrl ? ' · PR opened' : ''}${prNotice}`,
              linkUrl: res.prUrl ?? null,
              linkLabel: res.prUrl ? (isZh ? '查看 Pull Request' : 'Open Pull Request') : null,
            };
            if (diffScope === 'uncommitted') {
              loadEpoch += 1;
              void loadGitScopedDiff('uncommitted', loadEpoch);
            } else {
              paint();
            }
          })
          .catch((error: unknown) => {
            if (closed) return;
            actionBusy = false;
            const msg = error instanceof Error ? error.message : String(error);
            feedback = {
              tone: 'error',
              message: isZh ? `Git 操作失败：${msg}` : `Git action failed: ${msg}`,
            };
            paint();
          });
      },
      onToggleWorktreePrompt: () => {
        worktreePromptOpen = !worktreePromptOpen;
        if (worktreePromptOpen) commitDraft = { ...commitDraft, open: false };
        paint();
      },
      onWorktreeBranchInput: (value) => {
        worktreeBranchInput = value;
        paint();
      },
      onConfirmCreateWorktree: () => {
        if (!workbenchClient || !convId || actionBusy) return;
        actionBusy = true;
        feedback = null;
        paint();
        void workbenchClient.gitBranch(convId, {
          action: 'create_worktree',
          branch: worktreeBranchInput.trim() || undefined,
        })
          .then(async (res) => {
            if (closed) return;
            if (res.worktreePath && ports.onBindWorktreePath) {
              await ports.onBindWorktreePath(res.worktreePath, res.branch || '');
            }
            if (closed) return;
            actionBusy = false;
            worktreePromptOpen = false;
            worktreeBranchInput = '';
            gitStatus = res.status;
            feedback = {
              tone: 'success',
              message: isZh
                ? `已创建隔离 Worktree 分支 ${res.branch ?? ''}（${res.worktreePath ?? ''}）`
                : `Created isolated worktree branch ${res.branch ?? ''} (${res.worktreePath ?? ''})`,
            };
            paint();
          })
          .catch((error: unknown) => {
            if (closed) return;
            actionBusy = false;
            const msg = error instanceof Error ? error.message : String(error);
            feedback = {
              tone: 'error',
              message: isZh ? `创建 Worktree 失败：${msg}` : `Worktree creation failed: ${msg}`,
            };
            paint();
          });
      },
      onOpenCommentDraft: (target) => {
        commentDraft = { ...target, text: '' };
        paint();
        queueMicrotask(() => {
          dialog.querySelector<HTMLTextAreaElement>('.drd-comment-textarea')?.focus();
        });
      },
      onCommentDraftInput: (value) => {
        if (!commentDraft) return;
        commentDraft = { ...commentDraft, text: value };
        paint();
      },
      onSubmitCommentDraft: () => {
        if (!commentDraft || !commentDraft.text.trim()) return;
        commentSeq += 1;
        reviewComments = [
          ...reviewComments,
          {
            id: `rc-${commentSeq}`,
            path: commentDraft.path,
            lineNumber: commentDraft.lineNumber,
            side: commentDraft.side,
            codeLine: commentDraft.codeLine,
            comment: commentDraft.text.trim(),
          },
        ];
        commentDraft = null;
        paint();
      },
      onCancelCommentDraft: () => {
        commentDraft = null;
        paint();
      },
      onRemoveReviewComment: (id) => {
        reviewComments = reviewComments.filter((c) => c.id !== id);
        paint();
      },
      onClearReviewComments: () => {
        reviewComments = [];
        paint();
      },
      onSendReviewComments: () => {
        if (reviewComments.length === 0) return;
        const formatted = formatInlineReviewCommentsForComposer(reviewComments, isZh);
        const snapshot = reviewComments.slice();
        cleanup();
        if (ports.onSendReviewComments) {
          ports.onSendReviewComments(formatted, snapshot);
        } else {
          const input = doc.getElementById('userInput') as HTMLTextAreaElement | null;
          if (input) {
            input.value = input.value.trim() ? `${input.value.trim()}\n\n${formatted}` : formatted;
            input.dispatchEvent(new Event('input', { bubbles: true }));
            input.focus();
          }
        }
      },
      onJumpToTurn: (entry) => {
        const targetEl = entry.sourceEl;
        cleanup();
        if (targetEl?.isConnected && typeof targetEl.scrollIntoView === 'function') {
          targetEl.scrollIntoView({ behavior: 'smooth', block: 'center' });
        }
      },
      onClose: cleanup,
      onSelectCheckpoint: (checkpointId) => {
        if (!checkpointId) {
          diffScope = 'snapshot';
          pendingAction = null;
          selectedCheckpointId = null;
          diffFromLabel = null;
          diffToLabel = null;
          diffError = null;
          resetFilePatch();
          applyFiles(domFiles);
          paint();
          return;
        }
        if (checkpointId === selectedCheckpointId && diffScope === 'snapshot' && !diffLoading) return;
        diffScope = 'snapshot';
        pendingAction = null;
        loadEpoch += 1;
        void loadCheckpointDiff(checkpointId, compareMode, loadEpoch);
      },
      onChangeCompareMode: (mode) => {
        if (mode === compareMode) return;
        compareMode = mode;
        if (selectedCheckpointId) {
          loadEpoch += 1;
          void loadCheckpointDiff(selectedCheckpointId, compareMode, loadEpoch);
        } else {
          paint();
        }
      },
      onRefreshCheckpoints: () => {
        void loadCheckpoints(selectedCheckpointId);
        void loadGitStatus();
      },
      onRetryDiff: () => {
        if (!selectedCheckpointId) return;
        loadEpoch += 1;
        void loadCheckpointDiff(selectedCheckpointId, compareMode, loadEpoch);
      },
      onRetryFilePatch: () => {
        const active = filteredFiles.find((f) => f.id === activeFileId) ?? null;
        if (!active) return;
        resetFilePatch();
        paint();
        void loadFilePatch(active);
      },
      onRequestRevertFile: (path) => {
        if (!selectedCheckpointId) return;
        const cp = checkpoints.find((c) => c.id === selectedCheckpointId);
        pendingAction = {
          kind: 'revert-file',
          checkpointId: selectedCheckpointId,
          checkpointLabel: cp?.label || selectedCheckpointId,
          path,
        };
        paint();
      },
      onRequestRewind: (branch) => {
        if (!selectedCheckpointId) return;
        const cp = checkpoints.find((c) => c.id === selectedCheckpointId);
        pendingAction = {
          kind: 'rewind',
          checkpointId: selectedCheckpointId,
          checkpointLabel: cp?.label || selectedCheckpointId,
          branch,
          branchLabel: branch ? `before-rewind-${selectedCheckpointId}` : '',
        };
        paint();
      },
      onBranchLabelInput: (value) => {
        if (pendingAction?.kind === 'rewind') {
          pendingAction = { ...pendingAction, branchLabel: value };
          paint();
        }
      },
      onConfirmPendingAction: () => {
        if (!pendingAction || actionBusy) return;
        if (pendingAction.kind === 'revert-file') {
          void executeRevertFile(pendingAction.checkpointId, pendingAction.path);
        } else {
          void executeRewind(
            pendingAction.checkpointId,
            pendingAction.branch,
            pendingAction.branchLabel || undefined,
            false,
          );
        }
      },
      onCancelPendingAction: () => {
        pendingAction = null;
        paint();
      },
      onUndoSafetyCheckpoint: (checkpointId) => {
        if (actionBusy) return;
        void executeRewind(checkpointId, false, undefined, true);
      },
      onDismissFeedback: () => {
        feedback = null;
        paint();
      },
    },
  );

  dialog.addEventListener('keydown', onKeyDown);
  dialog.addEventListener('cancel', onNativeCancel);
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

  if (checkpointClient && convId) {
    void loadCheckpoints();
  }
  if (workbenchClient && convId) {
    void loadGitStatus().then(() => {
      if (!closed && diffScope !== 'snapshot') {
        loadEpoch += 1;
        void loadGitScopedDiff(diffScope, loadEpoch);
      }
    });
  }

  return cleanup;
}
