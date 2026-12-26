/**
 * Pure declarative lit-html view for the Interactive Files Changed Review Drawer v2:
 * - 4 authoritative diff scopes: Turn Snapshots (Shadow-Git) / Uncommitted / Branch vs Base / Commits
 * - Unified & Side-by-Side Split diff modes (zero innerHTML; typed syntax + word-diff spans)
 * - Line-level Inline Review Comments compiling into multi-file Composer context chips
 * - Per-file Stage/Unstage, Shadow-Git Revert File, Branch & Rewind + 1-click safety Undo
 * - Integrated Git & PR Control Bar (Branch, Isolated Worktree, Commit, Push, Open PR)
 */
import { html, nothing, type TemplateResult } from '../runtime';
import type {
  DiffHunkItem,
  DiffRowModel,
  DiffTextSpan,
} from '../../conversation/presentation/diff-highlight';
import {
  checkpointDisplayLabel,
  formatCheckpointTime,
  truncateLabel,
  type CheckpointCompareMode,
  type WorkspaceCheckpointRecord,
} from './checkpoints';
import {
  buildSplitDiffPairs,
  type DiffDrawerScope,
  type DiffInlineComment,
  type DiffLayoutMode,
  type WorkbenchGitStatusResponse,
} from './workbench-client';

export type DiffPatchStatus = 'ready' | 'omitted' | 'truncated' | 'recorded';

export interface DiffFileReviewEntry {
  readonly id: string;
  readonly path: string;
  readonly root?: string;
  readonly action: string;
  readonly turnId?: string;
  readonly additions: number;
  readonly deletions: number;
  readonly items: readonly DiffHunkItem[];
  readonly sourceEl?: HTMLElement | null;
  readonly patchStatus?: DiffPatchStatus;
}

export interface DrawerProblem {
  readonly message: string;
  readonly detail?: string | null;
}

export type PendingCheckpointAction =
  | {
      readonly kind: 'revert-file';
      readonly checkpointId: string;
      readonly checkpointLabel: string;
      readonly path: string;
    }
  | {
      readonly kind: 'rewind';
      readonly checkpointId: string;
      readonly checkpointLabel: string;
      readonly branch: boolean;
      readonly branchLabel: string;
    };

export interface DrawerFeedbackBanner {
  readonly tone: 'success' | 'error';
  readonly message: string;
  readonly linkUrl?: string | null;
  readonly linkLabel?: string | null;
  readonly undoCheckpointId?: string | null;
  readonly undoCheckpointLabel?: string | null;
  readonly retry?: 'checkpoints' | null;
}

export interface CommentDraftTarget {
  readonly path: string;
  readonly lineNumber: number;
  readonly side: 'old' | 'new';
  readonly codeLine: string;
  readonly text: string;
}

export interface GitCommitDraftState {
  readonly open: boolean;
  readonly message: string;
  readonly stageAll: boolean;
  readonly prDraft: boolean;
  readonly prBase: string;
}

export interface DiffReviewDrawerViewProps {
  readonly lang: string;
  readonly files: readonly DiffFileReviewEntry[];
  readonly filteredFiles: readonly DiffFileReviewEntry[];
  readonly filterQuery: string;
  readonly activeFileId: string;
  readonly expandAllContext: boolean;
  readonly copiedPath: string | null;
  // v2 Scope, Layout & Git Workbench state
  readonly diffScope: DiffDrawerScope;
  readonly layoutMode: DiffLayoutMode;
  readonly gitStatus: WorkbenchGitStatusResponse | null;
  readonly selectedCommitSha: string | null;
  readonly selectedBaseBranch: string | null;
  readonly commitDraft: GitCommitDraftState;
  readonly worktreePromptOpen: boolean;
  readonly worktreeBranchInput: string;
  // Inline line review comments
  readonly commentDraft: CommentDraftTarget | null;
  readonly reviewComments: readonly DiffInlineComment[];
  // Shadow-git checkpoint timeline state
  readonly checkpointsEnabled: boolean;
  readonly checkpointsLoading: boolean;
  readonly diffLoading: boolean;
  readonly actionBusy: boolean;
  readonly checkpoints: readonly WorkspaceCheckpointRecord[];
  readonly selectedCheckpointId: string | null;
  readonly hasChatFiles: boolean;
  readonly compareMode: CheckpointCompareMode;
  readonly diffFromLabel: string | null;
  readonly diffToLabel: string | null;
  readonly diffError: DrawerProblem | null;
  readonly filePatchLoading: boolean;
  readonly filePatchError: DrawerProblem | null;
  readonly pendingAction: PendingCheckpointAction | null;
  readonly feedback: DrawerFeedbackBanner | null;
}

export interface DiffReviewDrawerViewPorts {
  readonly onFilterInput: (value: string) => void;
  readonly onClearFilter: () => void;
  readonly onSelectFile: (id: string) => void;
  readonly onCopyPath: (path: string) => void;
  readonly onToggleExpandContext: () => void;
  readonly onChangeLayoutMode: (mode: DiffLayoutMode) => void;
  readonly onChangeDiffScope: (scope: DiffDrawerScope) => void;
  readonly onSelectCommitSha: (sha: string) => void;
  readonly onSelectBaseBranch: (branch: string) => void;
  readonly onToggleStageFile: (path: string, currentlyStaged: boolean) => void;
  readonly onToggleCommitPanel: () => void;
  readonly onCommitMessageInput: (value: string) => void;
  readonly onToggleCommitStageAll: () => void;
  readonly onTogglePrDraft: () => void;
  readonly onExecuteGitCommit: (mode: 'commit' | 'push' | 'pr') => void;
  readonly onToggleWorktreePrompt: () => void;
  readonly onWorktreeBranchInput: (value: string) => void;
  readonly onConfirmCreateWorktree: () => void;
  readonly onOpenCommentDraft: (target: Omit<CommentDraftTarget, 'text'>) => void;
  readonly onCommentDraftInput: (value: string) => void;
  readonly onSubmitCommentDraft: () => void;
  readonly onCancelCommentDraft: () => void;
  readonly onRemoveReviewComment: (id: string) => void;
  readonly onClearReviewComments: () => void;
  readonly onSendReviewComments: () => void;
  readonly onJumpToTurn: (entry: DiffFileReviewEntry) => void;
  readonly onClose: () => void;
  readonly onSelectCheckpoint: (checkpointId: string) => void;
  readonly onChangeCompareMode: (mode: CheckpointCompareMode) => void;
  readonly onRefreshCheckpoints: () => void;
  readonly onRetryDiff: () => void;
  readonly onRetryFilePatch: () => void;
  readonly onRequestRevertFile: (path: string) => void;
  readonly onRequestRewind: (branch: boolean) => void;
  readonly onBranchLabelInput: (value: string) => void;
  readonly onConfirmPendingAction: () => void;
  readonly onCancelPendingAction: () => void;
  readonly onUndoSafetyCheckpoint: (checkpointId: string) => void;
  readonly onDismissFeedback: () => void;
}

function splitPath(fullPath: string): { name: string; dir: string } {
  const normalized = fullPath.replace(/\\/g, '/');
  const idx = normalized.lastIndexOf('/');
  if (idx === -1) return { name: normalized, dir: '' };
  return { name: normalized.slice(idx + 1), dir: normalized.slice(0, idx) };
}

function renderSpan(span: DiffTextSpan): TemplateResult | string {
  if (span.syntax === 'plain') return span.text;
  return html`<span class=${`bdiff-tok-${span.syntax}`}>${span.text}</span>`;
}

function renderRowSpans(
  spans: readonly DiffTextSpan[],
  wordClass: 'bdiff-word-del' | 'bdiff-word-add' | null,
): TemplateResult[] {
  const out: TemplateResult[] = [];
  let i = 0;
  while (i < spans.length) {
    const span = spans[i];
    if (wordClass && span.changed) {
      const grouped: DiffTextSpan[] = [];
      while (i < spans.length && spans[i].changed) {
        grouped.push(spans[i]);
        i += 1;
      }
      out.push(html`<mark class=${wordClass}>${grouped.map(renderSpan)}</mark>`);
    } else {
      out.push(html`${renderSpan(span)}`);
      i += 1;
    }
  }
  return out;
}

function renderInlineCommentsUnderLine(
  filePath: string,
  lineNumber: number | null,
  side: 'old' | 'new',
  props: DiffReviewDrawerViewProps,
  ports: DiffReviewDrawerViewPorts,
  isZh: boolean,
): TemplateResult | typeof nothing {
  if (!lineNumber) return nothing;
  const matching = props.reviewComments.filter(
    (c) => c.path === filePath && c.lineNumber === lineNumber && c.side === side,
  );
  const isDraftingHere = Boolean(
    props.commentDraft
    && props.commentDraft.path === filePath
    && props.commentDraft.lineNumber === lineNumber
    && props.commentDraft.side === side,
  );
  if (matching.length === 0 && !isDraftingHere) return nothing;

  return html`
    <div class="drd-inline-comments">
      ${matching.map((c) => html`
        <div class="drd-inline-comment-card" data-comment-id=${c.id}>
          <span class="drd-inline-comment-loc">L${c.lineNumber}</span>
          <span class="drd-inline-comment-text">${c.comment}</span>
          <button
            type="button"
            class="drd-inline-comment-del"
            aria-label=${isZh ? '删除评论' : 'Remove comment'}
            @click=${() => ports.onRemoveReviewComment(c.id)}
          >×</button>
        </div>
      `)}
      ${isDraftingHere && props.commentDraft
        ? html`
            <div class="drd-comment-editor" data-drd-comment-editor>
              <textarea
                class="drd-comment-textarea"
                rows="2"
                .value=${props.commentDraft.text}
                placeholder=${isZh ? `针对 ${filePath}:L${lineNumber} 写下修改意见… (⌘↵ 添加)` : `Add review feedback for ${filePath}:L${lineNumber}… (⌘↵ to add)`}
                aria-label=${isZh ? '行内审查评论' : 'Inline review comment'}
                @input=${(e: Event) => ports.onCommentDraftInput((e.target as HTMLTextAreaElement).value)}
                @keydown=${(e: KeyboardEvent) => {
                  if (e.key === 'Enter' && (e.metaKey || e.ctrlKey)) {
                    e.preventDefault();
                    ports.onSubmitCommentDraft();
                  } else if (e.key === 'Escape') {
                    e.preventDefault();
                    e.stopPropagation();
                    ports.onCancelCommentDraft();
                  }
                }}
              ></textarea>
              <div class="drd-comment-editor-actions">
                <button type="button" class="drd-btn" @click=${() => ports.onCancelCommentDraft()}>
                  ${isZh ? '取消' : 'Cancel'}
                </button>
                <button
                  type="button"
                  class="drd-btn drd-btn--primary"
                  data-drd-action="submit-comment"
                  ?disabled=${!props.commentDraft.text.trim()}
                  @click=${() => ports.onSubmitCommentDraft()}
                >
                  ${isZh ? '添加评论' : 'Add comment'}
                </button>
              </div>
            </div>
          `
        : nothing}
    </div>
  `;
}

function renderDiffRow(
  row: DiffRowModel,
  filePath: string,
  props: DiffReviewDrawerViewProps,
  ports: DiffReviewDrawerViewPorts,
  isZh: boolean,
): TemplateResult {
  const sign = row.type === 'del' ? '-' : row.type === 'add' ? '+' : ' ';
  const wordClass = row.type === 'del'
    ? 'bdiff-word-del'
    : row.type === 'add' ? 'bdiff-word-add' : null;
  const lineNumber = row.type === 'del' ? row.oldLineNumber : (row.newLineNumber ?? row.oldLineNumber);
  const side: 'old' | 'new' = row.type === 'del' ? 'old' : 'new';

  return html`
    <div class=${`drd-diff-line drd-${row.type}`}>
      <span class="drd-gutter">${row.oldLineNumber ?? ''}</span>
      <span class="drd-gutter">${row.newLineNumber ?? ''}</span>
      <button
        type="button"
        class="drd-comment-trigger"
        data-drd-action="comment-line"
        data-line=${lineNumber ?? ''}
        title=${isZh ? '在此行添加审查意见' : 'Comment on this line'}
        aria-label=${isZh ? `在第 ${lineNumber ?? ''} 行添加评论` : `Comment on line ${lineNumber ?? ''}`}
        ?disabled=${!lineNumber}
        @click=${() => {
          if (!lineNumber) return;
          ports.onOpenCommentDraft({
            path: filePath,
            lineNumber,
            side,
            codeLine: row.rawText,
          });
        }}
      >+</button>
      <span class="drd-sign">${sign}</span>
      <code class="drd-code">${renderRowSpans(row.spans, wordClass)}</code>
    </div>
    ${renderInlineCommentsUnderLine(filePath, lineNumber, side, props, ports, isZh)}
  `;
}

function safeExternalHttpUrl(raw: string | null | undefined): string | null {
  const trimmed = String(raw ?? '').trim();
  if (!trimmed) return null;
  try {
    const parsed = new URL(trimmed);
    return parsed.protocol === 'https:' || parsed.protocol === 'http:' ? parsed.href : null;
  } catch {
    return null;
  }
}

function renderSplitDiffView(
  items: readonly DiffHunkItem[],
  filePath: string,
  props: DiffReviewDrawerViewProps,
  ports: DiffReviewDrawerViewPorts,
  isZh: boolean,
): TemplateResult {
  const pairs = buildSplitDiffPairs(items);
  return html`
    <div class="drd-split-table" data-drd-layout="split">
      ${pairs.map((pair) => {
        const left = pair.left;
        const right = pair.right;
        const leftLine = left ? (left.oldLineNumber ?? left.newLineNumber) : null;
        const rightLine = right ? (right.newLineNumber ?? right.oldLineNumber) : null;
        return html`
          <div class="drd-split-row">
            <div class=${`drd-split-cell ${left ? `drd-${left.type}` : 'drd-split-empty'}`}>
              <span class="drd-gutter">${left?.oldLineNumber ?? ''}</span>
              <button
                type="button"
                class="drd-comment-trigger"
                data-drd-action="comment-line"
                data-side="old"
                data-line=${leftLine ?? ''}
                title=${isZh ? '在此旧行添加审查意见' : 'Comment on this old line'}
                ?disabled=${!leftLine}
                @click=${() => {
                  if (!left || !leftLine) return;
                  ports.onOpenCommentDraft({
                    path: filePath,
                    lineNumber: leftLine,
                    side: 'old',
                    codeLine: left.rawText,
                  });
                }}
              >+</button>
              <span class="drd-sign">${left ? (left.type === 'del' ? '-' : ' ') : ''}</span>
              <code class="drd-code">
                ${left ? renderRowSpans(left.spans, left.type === 'del' ? 'bdiff-word-del' : null) : ''}
              </code>
            </div>
            <div class=${`drd-split-cell ${right ? `drd-${right.type}` : 'drd-split-empty'}`}>
              <span class="drd-gutter">${right?.newLineNumber ?? ''}</span>
              <button
                type="button"
                class="drd-comment-trigger"
                data-drd-action="comment-line"
                data-side="new"
                data-line=${rightLine ?? ''}
                title=${isZh ? '在此行添加审查意见' : 'Comment on this line'}
                ?disabled=${!rightLine}
                @click=${() => {
                  if (!right || !rightLine) return;
                  ports.onOpenCommentDraft({
                    path: filePath,
                    lineNumber: rightLine,
                    side: 'new',
                    codeLine: right.rawText,
                  });
                }}
              >+</button>
              <span class="drd-sign">${right ? (right.type === 'add' ? '+' : ' ') : ''}</span>
              <code class="drd-code">
                ${right ? renderRowSpans(right.spans, right.type === 'add' ? 'bdiff-word-add' : null) : ''}
              </code>
            </div>
          </div>
          ${leftLine ? renderInlineCommentsUnderLine(filePath, leftLine, 'old', props, ports, isZh) : nothing}
          ${rightLine ? renderInlineCommentsUnderLine(filePath, rightLine, 'new', props, ports, isZh) : nothing}
        `;
      })}
    </div>
  `;
}

function renderHunkItem(
  item: DiffHunkItem,
  filePath: string,
  props: DiffReviewDrawerViewProps,
  ports: DiffReviewDrawerViewPorts,
  isZh: boolean,
): TemplateResult {
  if (item.kind === 'line') return renderDiffRow(item.row, filePath, props, ports, isZh);
  const count = item.rows.length;
  const label = isZh
    ? `⋯ ${count} 行未更改代码`
    : `⋯ ${count} unchanged line${count === 1 ? '' : 's'}`;
  return html`
    <details class="bdiff-hunk-fold" ?open=${props.expandAllContext}>
      <summary class="ui-disclosure bdiff-hunk-toggle">${label}</summary>
      ${item.rows.map((r) => renderDiffRow(r, filePath, props, ports, isZh))}
    </details>
  `;
}

function renderGitWorkbenchBar(
  props: DiffReviewDrawerViewProps,
  ports: DiffReviewDrawerViewPorts,
  isZh: boolean,
): TemplateResult | typeof nothing {
  const gs = props.gitStatus;
  const showScopeBar = Boolean(gs?.isGitRepo);
  if (!showScopeBar) return nothing;

  const uncommittedCount = (gs?.staged.length ?? 0) + (gs?.unstaged.length ?? 0) + (gs?.untracked.length ?? 0);
  const selectedCommit = gs?.recentCommits.find((c) => c.sha === props.selectedCommitSha) ?? gs?.recentCommits[0] ?? null;

  return html`
    <section class="drd-git-bar" aria-label=${isZh ? 'Git 与分支工作流' : 'Git and PR workflow'}>
      <div class="drd-git-bar-left">
        <div class="drd-segmented" role="tablist" aria-label=${isZh ? '差异范围' : 'Diff scope'}>
          <button
            type="button"
            role="tab"
            class="drd-btn"
            data-drd-scope="snapshot"
            aria-selected=${props.diffScope === 'snapshot' ? 'true' : 'false'}
            aria-pressed=${props.diffScope === 'snapshot' ? 'true' : 'false'}
            @click=${() => ports.onChangeDiffScope('snapshot')}
          >
            ${isZh ? '快照' : 'Snapshots'}
          </button>
          <button
            type="button"
            role="tab"
            class="drd-btn"
            data-drd-scope="uncommitted"
            aria-selected=${props.diffScope === 'uncommitted' ? 'true' : 'false'}
            aria-pressed=${props.diffScope === 'uncommitted' ? 'true' : 'false'}
            @click=${() => ports.onChangeDiffScope('uncommitted')}
          >
            ${isZh ? '未提交' : 'Uncommitted'}
            ${uncommittedCount > 0 ? html`<span class="drd-count-chip">${uncommittedCount}</span>` : nothing}
          </button>
          <button
            type="button"
            role="tab"
            class="drd-btn"
            data-drd-scope="branch"
            aria-selected=${props.diffScope === 'branch' ? 'true' : 'false'}
            aria-pressed=${props.diffScope === 'branch' ? 'true' : 'false'}
            @click=${() => ports.onChangeDiffScope('branch')}
          >
            ${isZh ? '分支变更' : 'Branch'}
          </button>
          <button
            type="button"
            role="tab"
            class="drd-btn"
            data-drd-scope="commit"
            aria-selected=${props.diffScope === 'commit' ? 'true' : 'false'}
            aria-pressed=${props.diffScope === 'commit' ? 'true' : 'false'}
            @click=${() => ports.onChangeDiffScope('commit')}
          >
            ${isZh ? '提交历史' : 'Commits'}
          </button>
        </div>

        ${props.diffScope === 'branch' && gs && gs.branches.length > 0
          ? html`
              <select
                class="drd-select"
                aria-label=${isZh ? '对比基准分支' : 'Compare base branch'}
                @change=${(e: Event) => ports.onSelectBaseBranch((e.target as HTMLSelectElement).value)}
              >
                ${gs.branches.map((b) => html`
                  <option value=${b} ?selected=${b === (props.selectedBaseBranch || gs.baseBranch)}>
                    ${isZh ? `对比 ${b}` : `vs ${b}`}
                  </option>
                `)}
              </select>
            `
          : nothing}

        ${props.diffScope === 'commit' && gs && gs.recentCommits.length > 0
          ? html`
              <select
                class="drd-select drd-select--commit"
                aria-label=${isZh ? '选择提交' : 'Select commit'}
                @change=${(e: Event) => ports.onSelectCommitSha((e.target as HTMLSelectElement).value)}
              >
                ${gs.recentCommits.map((c) => html`
                  <option value=${c.sha} ?selected=${c.sha === selectedCommit?.sha}>
                    ${c.shortSha} · ${c.subject.slice(0, 56)}
                  </option>
                `)}
              </select>
            `
          : nothing}
      </div>

      <div class="drd-git-bar-right">
        ${gs?.branch
          ? html`
              <span class="drd-branch-pill" title=${gs.workspacePath || ''}>
                <span class="drd-branch-name">${gs.branch}</span>
                ${gs.isWorktree ? html`<span class="drd-wt-tag">Worktree</span>` : nothing}
                ${gs.ahead > 0 ? html`<span class="drd-stat-add">↑${gs.ahead}</span>` : nothing}
                ${gs.behind > 0 ? html`<span class="drd-stat-del">↓${gs.behind}</span>` : nothing}
              </span>
            `
          : nothing}
        ${safeExternalHttpUrl(gs?.openPr?.url)
          ? html`
              <a
                class="drd-btn drd-btn--primary"
                href=${safeExternalHttpUrl(gs?.openPr?.url)!}
                target="_blank"
                rel="noopener noreferrer"
              >
                PR #${gs!.openPr!.number}
              </a>
            `
          : nothing}
        <button
          type="button"
          class="drd-btn"
          data-drd-action="toggle-worktree"
          aria-expanded=${props.worktreePromptOpen ? 'true' : 'false'}
          ?disabled=${props.actionBusy}
          @click=${() => ports.onToggleWorktreePrompt()}
        >
          ${isZh ? '+ 隔离 Worktree' : '+ Worktree'}
        </button>
        <button
          type="button"
          class="drd-btn drd-btn--primary"
          data-drd-action="toggle-commit-panel"
          aria-expanded=${props.commitDraft.open ? 'true' : 'false'}
          ?disabled=${props.actionBusy}
          @click=${() => ports.onToggleCommitPanel()}
        >
          ${isZh ? '提交 / PR' : 'Commit / PR'}
        </button>
      </div>
    </section>

    ${props.worktreePromptOpen
      ? html`
          <div class="drd-inline-panel" data-drd-worktree-panel>
            <input
              type="text"
              class="drd-branch-input"
              .value=${props.worktreeBranchInput}
              placeholder=${isZh ? '新 Worktree 分支名（留空自动生成）…' : 'New worktree branch name (optional)…'}
              aria-label=${isZh ? '新 Worktree 分支名' : 'New worktree branch name'}
              @input=${(e: Event) => ports.onWorktreeBranchInput((e.target as HTMLInputElement).value)}
            />
            <button
              type="button"
              class="drd-btn drd-btn--primary"
              data-drd-action="confirm-create-worktree"
              ?disabled=${props.actionBusy}
              @click=${() => ports.onConfirmCreateWorktree()}
            >
              ${props.actionBusy
                ? (isZh ? '创建中…' : 'Creating…')
                : (isZh ? '创建并切换此对话到独立 Worktree' : 'Create & Bind Isolated Worktree')}
            </button>
            <button type="button" class="drd-btn" @click=${() => ports.onToggleWorktreePrompt()}>
              ${isZh ? '取消' : 'Cancel'}
            </button>
          </div>
        `
      : nothing}

    ${props.commitDraft.open
      ? html`
          <div class="drd-inline-panel drd-commit-panel" data-drd-commit-panel>
            <input
              type="text"
              class="drd-branch-input drd-commit-msg"
              .value=${props.commitDraft.message}
              placeholder=${isZh ? '提交信息（留空将根据变更自动生成 Conventional Commit）…' : 'Commit message (leave empty to auto-generate)…'}
              aria-label=${isZh ? '提交信息' : 'Commit message'}
              @input=${(e: Event) => ports.onCommitMessageInput((e.target as HTMLInputElement).value)}
            />
            <label class="drd-check-label">
              <input
                type="checkbox"
                .checked=${props.commitDraft.stageAll}
                @change=${() => ports.onToggleCommitStageAll()}
              />
              <span>${isZh ? '包含全部变更' : 'Stage all'}</span>
            </label>
            <label class="drd-check-label">
              <input
                type="checkbox"
                .checked=${props.commitDraft.prDraft}
                @change=${() => ports.onTogglePrDraft()}
              />
              <span>${isZh ? 'Draft PR' : 'Draft PR'}</span>
            </label>
            <div class="drd-commit-actions">
              <button
                type="button"
                class="drd-btn"
                data-drd-action="git-commit"
                ?disabled=${props.actionBusy}
                @click=${() => ports.onExecuteGitCommit('commit')}
              >
                ${isZh ? '仅提交' : 'Commit'}
              </button>
              <button
                type="button"
                class="drd-btn"
                data-drd-action="git-commit-push"
                ?disabled=${props.actionBusy}
                @click=${() => ports.onExecuteGitCommit('push')}
              >
                ${isZh ? '提交并 Push' : 'Commit & Push'}
              </button>
              <button
                type="button"
                class="drd-btn drd-btn--primary"
                data-drd-action="git-commit-pr"
                ?disabled=${props.actionBusy}
                @click=${() => ports.onExecuteGitCommit('pr')}
              >
                ${isZh ? '提交 + Push + 开 PR' : 'Commit, Push & PR'}
              </button>
            </div>
          </div>
        `
      : nothing}
  `;
}

function renderTimelineSection(
  props: DiffReviewDrawerViewProps,
  ports: DiffReviewDrawerViewPorts,
  isZh: boolean,
): TemplateResult | typeof nothing {
  if (props.diffScope !== 'snapshot') return nothing;
  if (!props.checkpointsEnabled && !props.checkpointsLoading) return nothing;
  if (!props.checkpointsLoading && props.checkpoints.length === 0) return nothing;

  const selected = props.checkpoints.find((c) => c.id === props.selectedCheckpointId) ?? null;
  const ordered = props.checkpoints.slice().reverse();
  const showChatFilesOption = !props.checkpointsLoading
    && (!props.selectedCheckpointId || props.hasChatFiles);
  const compareSummary = props.compareMode === 'workspace'
    ? (isZh ? '对比当前工作区' : 'vs live workspace')
    : (isZh ? '相对上一快照' : 'vs previous snapshot');

  return html`
    <section class="drd-timeline" aria-label=${isZh ? '快照选择' : 'Snapshot picker'}>
      <div class="drd-timeline-bar">
        <div class="drd-timeline-heading">
          <span class="drd-timeline-title">${isZh ? '查看' : 'View'}</span>
          <select
            class="drd-snapshot-select"
            aria-label=${isZh ? '选择要查看的快照' : 'Select snapshot to review'}
            title=${selected?.summary || selected?.label || ''}
            ?disabled=${props.checkpointsLoading || props.actionBusy}
            @change=${(e: Event) => ports.onSelectCheckpoint((e.target as HTMLSelectElement).value)}
          >
            ${props.checkpoints.length === 0
              ? html`<option value="">${isZh ? '加载中…' : 'Loading…'}</option>`
              : html`
                  ${showChatFilesOption
                    ? html`<option value="" ?selected=${!props.selectedCheckpointId}>${isZh ? '对话中的文件记录' : 'Files from this chat'}</option>`
                    : nothing}
                  ${ordered.map((cp) => {
                    const timeText = formatCheckpointTime(cp.timestampMs, props.lang);
                    const label = truncateLabel(checkpointDisplayLabel(cp, props.lang), 38);
                    const fileCount = `${cp.changedFiles} ${isZh ? '文件' : (cp.changedFiles === 1 ? 'file' : 'files')}`;
                    const text = [timeText, label, fileCount].filter(Boolean).join(' · ');
                    return html`
                      <option value=${cp.id} ?selected=${cp.id === props.selectedCheckpointId}>${text}</option>
                    `;
                  })}
                `}
          </select>
          ${selected
            ? html`<span class="drd-compare-range">${compareSummary}</span>`
            : nothing}
        </div>
        <div class="drd-timeline-controls">
          ${selected
            ? html`
                <div class="drd-segmented" role="group" aria-label=${isZh ? '差异对比范围' : 'Diff comparison mode'}>
                  <button
                    type="button"
                    class="drd-btn"
                    data-drd-compare="parent"
                    aria-pressed=${props.compareMode === 'parent' ? 'true' : 'false'}
                    ?disabled=${props.actionBusy}
                    @click=${() => ports.onChangeCompareMode('parent')}
                  >
                    ${isZh ? '快照改动' : 'Snapshot diff'}
                  </button>
                  <button
                    type="button"
                    class="drd-btn"
                    data-drd-compare="workspace"
                    aria-pressed=${props.compareMode === 'workspace' ? 'true' : 'false'}
                    ?disabled=${props.actionBusy}
                    @click=${() => ports.onChangeCompareMode('workspace')}
                  >
                    ${isZh ? '对比当前工作区' : 'vs Workspace'}
                  </button>
                </div>
                <details class="drd-more">
                  <summary class="ui-disclosure drd-btn drd-more-summary">${isZh ? '更多操作' : 'More'}</summary>
                  <div class="drd-more-menu" role="menu">
                    <button
                      type="button"
                      class="drd-btn"
                      data-drd-action="branch-rewind"
                      ?disabled=${props.actionBusy}
                      @click=${(e: Event) => {
                        (e.currentTarget as HTMLElement | null)?.closest('details')?.removeAttribute('open');
                        ports.onRequestRewind(true);
                      }}
                    >
                      ${isZh ? '保存分支并回退' : 'Branch & Rewind'}
                    </button>
                    <button
                      type="button"
                      class="drd-btn drd-btn--danger"
                      data-drd-action="rewind"
                      ?disabled=${props.actionBusy}
                      @click=${(e: Event) => {
                        (e.currentTarget as HTMLElement | null)?.closest('details')?.removeAttribute('open');
                        ports.onRequestRewind(false);
                      }}
                    >
                      ${isZh ? '回退工作区' : 'Rewind workspace'}
                    </button>
                    <button
                      type="button"
                      class="drd-btn"
                      data-drd-action="refresh-checkpoints"
                      ?disabled=${props.checkpointsLoading || props.actionBusy}
                      @click=${(e: Event) => {
                        (e.currentTarget as HTMLElement | null)?.closest('details')?.removeAttribute('open');
                        ports.onRefreshCheckpoints();
                      }}
                    >
                      ${isZh ? '刷新快照列表' : 'Refresh snapshots'}
                    </button>
                  </div>
                </details>
              `
            : html`
                <button
                  type="button"
                  class="drd-btn"
                  data-drd-action="refresh-checkpoints"
                  ?disabled=${props.checkpointsLoading || props.actionBusy}
                  @click=${() => ports.onRefreshCheckpoints()}
                >
                  ${isZh ? '刷新' : 'Refresh'}
                </button>
              `}
        </div>
      </div>
      ${!selected && !props.checkpointsLoading
        ? html`
            <p class="drd-timeline-hint">
              ${isZh
                ? '当前显示对话中记录的文件变更；可在上方选择其他工作区快照。'
                : 'Showing files recorded in this chat. Pick a workspace snapshot above to inspect it.'}
            </p>
          `
        : nothing}
    </section>
  `;
}

function renderConfirmationBar(
  pending: PendingCheckpointAction | null,
  actionBusy: boolean,
  ports: DiffReviewDrawerViewPorts,
  isZh: boolean,
): TemplateResult | typeof nothing {
  if (!pending) return nothing;

  const isRevert = pending.kind === 'revert-file';
  const isBranch = pending.kind === 'rewind' && pending.branch;
  const heading = isRevert
    ? (isZh
        ? `确认将文件 ${pending.path} 恢复至检查点 ${pending.checkpointLabel}？`
        : `Restore ${pending.path} to checkpoint ${pending.checkpointLabel}?`)
    : isBranch
      ? (isZh
          ? `确认分支保存当前状态并回退工作区至 ${pending.checkpointLabel}？`
          : `Branch current workspace and rewind to ${pending.checkpointLabel}?`)
      : (isZh
          ? `确认直接回退整个工作区至检查点 ${pending.checkpointLabel}？`
          : `Rewind entire workspace directly to ${pending.checkpointLabel}?`);

  const safetyNote = isRevert
    ? (isZh
        ? '系统会先自动保存一个安全快照，可随时一键撤销。'
        : 'A safety snapshot of the current workspace will be created first so you can undo in one click.')
    : isBranch
      ? (isZh
          ? '将先创建当前工作区的分支快照再执行回退，零工作丢失，可随时切回。'
          : 'Your current live workspace will be snapshotted as a branch checkpoint before rewinding — zero work lost.')
      : (isZh
          ? '直接回退不会先保存未提交快照；如需保留当前状态请使用“分支并回退”。'
          : 'Direct rewind will overwrite current working files without creating a branch snapshot first.');

  return html`
    <div class="drd-confirm-bar" data-tone=${isBranch || isRevert ? 'safe' : 'danger'} role="alertdialog" aria-label=${isZh ? '确认操作' : 'Confirm workspace action'}>
      <div class="drd-confirm-copy">
        <strong class="drd-confirm-title">${heading}</strong>
        <span class="drd-confirm-note">${safetyNote}</span>
        ${pending.kind === 'rewind' && pending.branch
          ? html`
              <input
                type="text"
                class="drd-branch-input"
                data-drd-branch-input
                .value=${pending.branchLabel}
                placeholder=${isZh ? '可选分支快照名称…' : 'Optional branch snapshot label…'}
                aria-label=${isZh ? '分支快照名称' : 'Branch snapshot label'}
                @input=${(e: Event) => ports.onBranchLabelInput((e.target as HTMLInputElement).value)}
              />
            `
          : nothing}
      </div>
      <div class="drd-confirm-actions">
        <button
          type="button"
          class="drd-btn"
          data-drd-action="cancel-action"
          ?disabled=${actionBusy}
          @click=${() => ports.onCancelPendingAction()}
        >
          ${isZh ? '取消' : 'Cancel'}
        </button>
        <button
          type="button"
          class=${isBranch || isRevert ? 'drd-btn drd-btn--primary' : 'drd-btn drd-btn--danger'}
          data-drd-action="confirm-action"
          ?disabled=${actionBusy}
          @click=${() => ports.onConfirmPendingAction()}
        >
          ${actionBusy
            ? (isZh ? '执行中…' : 'Applying…')
            : isRevert
              ? (isZh ? '确认恢复文件' : 'Confirm Revert File')
              : isBranch
                ? (isZh ? '确认分支并回退' : 'Confirm Branch & Rewind')
                : (isZh ? '确认直接回退' : 'Confirm Rewind')}
        </button>
      </div>
    </div>
  `;
}

function renderFeedbackBanner(
  feedback: DrawerFeedbackBanner | null,
  actionBusy: boolean,
  ports: DiffReviewDrawerViewPorts,
  isZh: boolean,
): TemplateResult | typeof nothing {
  if (!feedback) return nothing;
  const toneClass = feedback.tone === 'error' ? 'drd-banner--error' : 'drd-banner--success';
  return html`
    <div class=${`drd-banner ${toneClass}`} role="status">
      <span class="drd-banner-msg">${feedback.message}</span>
      <div class="drd-banner-actions">
        ${safeExternalHttpUrl(feedback.linkUrl)
          ? html`
              <a class="drd-btn drd-btn--primary" href=${safeExternalHttpUrl(feedback.linkUrl)!} target="_blank" rel="noopener noreferrer">
                ${feedback.linkLabel || (isZh ? '打开链接' : 'Open link')}
              </a>
            `
          : nothing}
        ${feedback.undoCheckpointId
          ? html`
              <button
                type="button"
                class="drd-btn drd-btn--primary"
                data-drd-action="undo-safety"
                data-undo-checkpoint-id=${feedback.undoCheckpointId}
                ?disabled=${actionBusy}
                @click=${() => ports.onUndoSafetyCheckpoint(feedback.undoCheckpointId!)}
              >
                ${isZh
                  ? `撤销（恢复 ${feedback.undoCheckpointLabel || feedback.undoCheckpointId}）`
                  : `Undo (Restore ${feedback.undoCheckpointLabel || feedback.undoCheckpointId})`}
              </button>
            `
          : nothing}
        ${feedback.retry === 'checkpoints'
          ? html`
              <button
                type="button"
                class="drd-btn drd-btn--primary"
                data-drd-action="retry-checkpoints"
                ?disabled=${actionBusy}
                @click=${() => ports.onRefreshCheckpoints()}
              >
                ${isZh ? '重试' : 'Retry'}
              </button>
            `
          : nothing}
        <button
          type="button"
          class="drd-btn"
          data-drd-action="dismiss-banner"
          @click=${() => ports.onDismissFeedback()}
        >
          ${isZh ? '知道了' : 'Dismiss'}
        </button>
      </div>
    </div>
  `;
}

function formatActionLabel(action: string, isZh: boolean): string {
  const key = action.trim().toLowerCase();
  switch (key) {
    case 'written':
    case 'modified':
      return isZh ? '修改' : 'Modified';
    case 'added':
    case 'created':
      return isZh ? '新增' : 'Added';
    case 'deleted':
    case 'removed':
      return isZh ? '删除' : 'Deleted';
    case 'renamed':
      return isZh ? '重命名' : 'Renamed';
    default:
      return action || (isZh ? '修改' : 'Modified');
  }
}

function renderProblemBlock(
  problem: DrawerProblem,
  isZh: boolean,
  retryAction: string,
  onRetry: () => void,
): TemplateResult {
  return html`
    <div class="drd-problem" role="alert">
      <p class="drd-problem-title">${problem.message}</p>
      ${problem.detail
        ? html`
            <details class="drd-problem-detail">
              <summary class="ui-disclosure">${isZh ? '技术细节' : 'Technical details'}</summary>
              <code>${problem.detail}</code>
            </details>
          `
        : nothing}
      <button
        type="button"
        class="drd-btn"
        data-drd-action=${retryAction}
        @click=${() => onRetry()}
      >
        ${isZh ? '重试' : 'Retry'}
      </button>
    </div>
  `;
}

export function renderDiffReviewDrawerView(
  props: DiffReviewDrawerViewProps,
  ports: DiffReviewDrawerViewPorts,
): TemplateResult {
  const isZh = props.lang === 'zh';
  const totalAdd = props.files.reduce((sum, f) => sum + f.additions, 0);
  const totalDel = props.files.reduce((sum, f) => sum + f.deletions, 0);
  const activeFile = props.filteredFiles.find((f) => f.id === props.activeFileId)
    ?? props.filteredFiles[0]
    ?? null;
  const displayPath = activeFile
    ? (activeFile.root ? `${activeFile.root}:${activeFile.path}` : activeFile.path)
    : '';
  const isCopied = Boolean(activeFile && props.copiedPath === displayPath);
  const canRevertFile = Boolean(
    activeFile
    && props.diffScope === 'snapshot'
    && props.checkpointsEnabled
    && props.selectedCheckpointId,
  );
  const hasFoldableContext = props.files.some((file) =>
    file.items.some((item) => item.kind === 'fold'),
  );
  const stagedSet = new Set((props.gitStatus?.staged ?? []).map((s) => s.path));
  const canStageFile = Boolean(
    activeFile
    && props.diffScope === 'uncommitted'
    && props.gitStatus?.isGitRepo,
  );
  const activeFileStaged = Boolean(activeFile && stagedSet.has(activeFile.path));

  return html`
    <div class="drd-shell">
      <header class="drd-header">
        <div class="drd-header-title-group">
          <h2 class="drd-title">${isZh ? '变更文件审查' : 'Files Changed Review'}</h2>
          <span class="drd-summary-pill">
            <span>${props.files.length} ${isZh ? '个文件' : (props.files.length === 1 ? 'file' : 'files')}</span>
            ${totalAdd > 0 ? html`<span class="drd-stat-add">+${totalAdd}</span>` : nothing}
            ${totalDel > 0 ? html`<span class="drd-stat-del">-${totalDel}</span>` : nothing}
          </span>
        </div>
        <div class="drd-header-actions">
          <div class="drd-segmented" role="group" aria-label=${isZh ? '差异视图模式' : 'Diff layout mode'}>
            <button
              type="button"
              class="drd-btn"
              data-drd-layout-btn="unified"
              aria-pressed=${props.layoutMode === 'unified' ? 'true' : 'false'}
              @click=${() => ports.onChangeLayoutMode('unified')}
            >
              ${isZh ? '单栏' : 'Unified'}
            </button>
            <button
              type="button"
              class="drd-btn"
              data-drd-layout-btn="split"
              aria-pressed=${props.layoutMode === 'split' ? 'true' : 'false'}
              @click=${() => ports.onChangeLayoutMode('split')}
            >
              ${isZh ? '分栏' : 'Split'}
            </button>
          </div>
          ${hasFoldableContext
            ? html`
                <button
                  type="button"
                  class="drd-btn"
                  aria-pressed=${props.expandAllContext ? 'true' : 'false'}
                  @click=${() => ports.onToggleExpandContext()}
                >
                  ${props.expandAllContext
                    ? (isZh ? '折叠上下文' : 'Fold context')
                    : (isZh ? '展开全部上下文' : 'Expand context')}
                </button>
              `
            : nothing}
          <button
            type="button"
            class="drd-btn"
            aria-label=${isZh ? '关闭审查抽屉' : 'Close review drawer'}
            @click=${() => ports.onClose()}
          >
            ${isZh ? '关闭' : 'Close'}
          </button>
        </div>
      </header>

      ${renderGitWorkbenchBar(props, ports, isZh)}
      ${renderTimelineSection(props, ports, isZh)}
      ${renderConfirmationBar(props.pendingAction, props.actionBusy, ports, isZh)}
      ${renderFeedbackBanner(props.feedback, props.actionBusy, ports, isZh)}

      <div class="drd-body">
        <aside class="drd-tree" aria-label=${isZh ? '变更文件树' : 'Changed files tree'}>
          <div class="drd-filter-bar">
            <input
              type="text"
              class="drd-filter-input"
              .value=${props.filterQuery}
              placeholder=${isZh ? '筛选文件路径… (/)' : 'Filter file paths… (/)'}
              aria-label=${isZh ? '筛选文件路径' : 'Filter file paths'}
              @input=${(e: Event) => ports.onFilterInput((e.target as HTMLInputElement).value)}
            />
          </div>
          <div class="drd-file-list" role="navigation">
            ${props.diffLoading
              ? html`<div class="drd-empty">${isZh ? '正在加载差异…' : 'Loading diff…'}</div>`
              : props.filteredFiles.length === 0
                ? html`
                    <div class="drd-empty drd-empty--compact">
                      <p class="drd-empty-title">
                        ${props.filterQuery.trim()
                          ? (isZh ? '没有匹配的变更文件' : 'No matching changed files')
                          : (isZh ? '暂无变更文件' : 'No changed files')}
                      </p>
                      ${props.filterQuery.trim() && props.files.length > 0
                        ? html`
                            <button
                              type="button"
                              class="drd-btn"
                              data-drd-action="clear-filter"
                              @click=${() => ports.onClearFilter()}
                            >
                              ${isZh ? '清除筛选' : 'Clear filter'}
                            </button>
                          `
                        : nothing}
                    </div>
                  `
                : props.filteredFiles.map((file) => {
                    const full = file.root ? `${file.root}:${file.path}` : file.path;
                    const { name, dir } = splitPath(full);
                    const selected = activeFile?.id === file.id;
                    const patchStatus = file.patchStatus ?? 'ready';
                    const commentCount = props.reviewComments.filter((c) => c.path === file.path).length;
                    const isStaged = props.diffScope === 'uncommitted' && stagedSet.has(file.path);
                    return html`
                      <button
                        type="button"
                        class="drd-file-item"
                        data-file-id=${file.id}
                        aria-current=${selected ? 'true' : 'false'}
                        @click=${() => ports.onSelectFile(file.id)}
                      >
                        <span class="drd-file-row-top">
                          <span class="drd-file-name" title=${full}>${name}</span>
                          <span class="drd-action-badge" title=${file.action}>${formatActionLabel(file.action, isZh)}</span>
                        </span>
                        ${dir ? html`<span class="drd-file-dir" title=${dir}>${dir}</span>` : nothing}
                        <span class="drd-file-meta">
                          ${file.additions > 0 ? html`<span class="drd-stat-add">+${file.additions}</span>` : nothing}
                          ${file.deletions > 0 ? html`<span class="drd-stat-del">-${file.deletions}</span>` : nothing}
                          ${patchStatus === 'recorded'
                            ? html`<span>${isZh ? '仅记录' : 'record only'}</span>`
                            : patchStatus === 'truncated'
                              ? html`<span>${isZh ? '差异过大' : 'too large'}</span>`
                              : nothing}
                          ${isStaged ? html`<span class="drd-staged-chip">${isZh ? '已暂存' : 'staged'}</span>` : nothing}
                          ${commentCount > 0 ? html`<span class="drd-count-chip">💬 ${commentCount}</span>` : nothing}
                        </span>
                      </button>
                    `;
                  })}
          </div>
        </aside>

        <section class="drd-stage" aria-label=${isZh ? '差异视图' : 'Diff view'}>
          ${props.diffLoading
            ? html`<div class="drd-empty">${isZh ? '正在加载差异…' : 'Loading diff…'}</div>`
            : activeFile
              ? html`
                  <div class="drd-stage-header">
                    <span class="drd-stage-path" title=${displayPath}>${displayPath}</span>
                    <div class="drd-stage-actions">
                      ${canStageFile
                        ? html`
                            <button
                              type="button"
                              class="drd-btn"
                              data-drd-action="stage-file"
                              ?disabled=${props.actionBusy}
                              @click=${() => ports.onToggleStageFile(activeFile.path, activeFileStaged)}
                            >
                              ${activeFileStaged
                                ? (isZh ? '取消暂存' : 'Unstage')
                                : (isZh ? '暂存文件' : 'Stage file')}
                            </button>
                          `
                        : nothing}
                      ${canRevertFile
                        ? html`
                            <button
                              type="button"
                              class="drd-btn drd-btn--danger"
                              data-drd-action="revert-file"
                              ?disabled=${props.actionBusy}
                              @click=${() => ports.onRequestRevertFile(activeFile.path)}
                            >
                              ${isZh ? '恢复此文件' : 'Revert file'}
                            </button>
                          `
                        : nothing}
                      <button
                        type="button"
                        class="drd-btn"
                        data-drd-action="copy-path"
                        @click=${() => ports.onCopyPath(displayPath)}
                      >
                        ${isCopied
                          ? (isZh ? '已复制路径' : 'Copied')
                          : (isZh ? '复制路径' : 'Copy path')}
                      </button>
                      ${activeFile.sourceEl?.isConnected
                        ? html`
                            <button
                              type="button"
                              class="drd-btn"
                              data-drd-action="jump-turn"
                              @click=${() => ports.onJumpToTurn(activeFile)}
                            >
                              ${isZh ? '定位到对话' : 'Reveal in chat'}
                            </button>
                          `
                        : nothing}
                    </div>
                  </div>
                  <div class="drd-diff-scroll">
                    ${props.diffError
                      ? renderProblemBlock(props.diffError, isZh, 'retry-diff', ports.onRetryDiff)
                      : nothing}
                    ${activeFile.items.length > 0
                      ? props.layoutMode === 'split'
                        ? renderSplitDiffView(activeFile.items, activeFile.path, props, ports, isZh)
                        : html`
                            <div class="drd-diff-table" data-drd-layout="unified">
                              ${activeFile.items.map((item) => renderHunkItem(item, activeFile.path, props, ports, isZh))}
                            </div>
                          `
                      : props.filePatchLoading
                        ? html`<div class="drd-empty">${isZh ? '正在加载此文件的差异…' : 'Loading file diff…'}</div>`
                        : props.filePatchError
                          ? renderProblemBlock(props.filePatchError, isZh, 'retry-file-patch', ports.onRetryFilePatch)
                          : (activeFile.patchStatus ?? 'ready') === 'truncated'
                            ? html`
                                <div class="drd-empty">
                                  ${isZh
                                    ? '这个文件的差异过大，无法内联显示。'
                                    : 'This file is too large to display inline.'}
                                </div>
                              `
                            : (activeFile.patchStatus ?? 'ready') === 'omitted'
                              ? html`<div class="drd-empty">${isZh ? '正在加载此文件的差异…' : 'Loading file diff…'}</div>`
                              : (activeFile.patchStatus ?? 'ready') === 'recorded'
                                ? html`
                                    <div class="drd-empty">
                                      ${isZh
                                        ? '这个文件只有变更记录，对话中没有内联差异。'
                                        : 'This file only has a change receipt; no inline diff was captured in the chat.'}
                                    </div>
                                  `
                                : html`
                                    <div class="drd-empty">
                                      ${isZh
                                        ? '这个文件没有可显示的文本差异（可能是二进制文件）。'
                                        : 'No text diff to display for this file (it may be binary).'}
                                    </div>
                                  `}
                  </div>
                `
              : props.diffError
                ? html`
                    <div class="drd-diff-scroll">
                      ${renderProblemBlock(props.diffError, isZh, 'retry-diff', ports.onRetryDiff)}
                    </div>
                  `
                : html`
                    <div class="drd-empty drd-empty--stage">
                      <p class="drd-empty-title">
                        ${props.filterQuery.trim() && props.files.length > 0
                          ? (isZh ? '当前筛选条件下没有匹配文件' : 'No files match the current filter')
                          : props.diffScope === 'uncommitted'
                            ? (isZh ? '当前工作区干净，没有未提交更改。' : 'Working tree is clean — no uncommitted changes.')
                            : props.checkpointsEnabled && props.selectedCheckpointId && props.compareMode === 'workspace'
                              ? (isZh ? '当前工作区与所选检查点一致，无文件差异。' : 'Live workspace matches the selected checkpoint — no differences.')
                              : props.checkpointsEnabled && props.selectedCheckpointId
                                ? (isZh ? '这个快照没有文件改动。' : 'This snapshot has no file changes.')
                                : (isZh ? '当前对话暂无可审查的文件变更。' : 'No file changes recorded in the active conversation yet.')}
                      </p>
                      ${props.filterQuery.trim() && props.files.length > 0
                        ? html`
                            <button
                              type="button"
                              class="drd-btn"
                              data-drd-action="clear-filter-stage"
                              @click=${() => ports.onClearFilter()}
                            >
                              ${isZh ? '清除筛选' : 'Clear filter'}
                            </button>
                          `
                        : nothing}
                    </div>
                  `}
        </section>
      </div>

      ${props.reviewComments.length > 0
        ? html`
            <div class="drd-review-tray" data-drd-review-tray>
              <span class="drd-review-tray-summary">
                ${isZh
                  ? `已收集 ${props.reviewComments.length} 条行内代码审查意见`
                  : `${props.reviewComments.length} inline review comment${props.reviewComments.length === 1 ? '' : 's'} ready`}
              </span>
              <div class="drd-review-tray-actions">
                <button
                  type="button"
                  class="drd-btn"
                  data-drd-action="clear-review-comments"
                  @click=${() => ports.onClearReviewComments()}
                >
                  ${isZh ? '清空' : 'Clear'}
                </button>
                <button
                  type="button"
                  class="drd-btn drd-btn--primary"
                  data-drd-action="send-review-comments"
                  @click=${() => ports.onSendReviewComments()}
                >
                  ${isZh ? `附带全部 ${props.reviewComments.length} 条意见发送给 Agent` : `Attach ${props.reviewComments.length} Comments to Composer`}
                </button>
              </div>
            </div>
          `
        : nothing}

      <footer class="drd-footer">
        <span>
          <kbd class="drd-kbd">/</kbd> ${isZh ? '筛选' : 'Filter'} ·
          <kbd class="drd-kbd">j</kbd>/<kbd class="drd-kbd">k</kbd> ${isZh ? '切换文件' : 'Files'} ·
          <kbd class="drd-kbd">s</kbd> ${isZh ? '单栏/分栏' : 'Split'} ·
          <kbd class="drd-kbd">c</kbd> ${isZh ? '复制路径' : 'Copy'} ·
          <kbd class="drd-kbd">Esc</kbd> ${isZh ? '关闭' : 'Close'}
        </span>
        <span>${isZh ? '点击任意代码行左侧 + 可添加多文件行内审查意见' : 'Click + on any diff line to collect inline review comments'}</span>
      </footer>
    </div>
  `;
}
