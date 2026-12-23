/**
 * Pure declarative lit-html view for the Interactive Files Changed Review Drawer
 * with Shadow-Git Checkpoint Timeline, per-file Revert, and Branch & Rewind controls.
 *
 * Zero innerHTML/unsafeHTML: every syntax span and word-diff mark is projected
 * via typed DiffTextSpan models.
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
  readonly undoCheckpointId?: string | null;
  readonly undoCheckpointLabel?: string | null;
}

export interface DiffReviewDrawerViewProps {
  readonly lang: string;
  readonly files: readonly DiffFileReviewEntry[];
  readonly filteredFiles: readonly DiffFileReviewEntry[];
  readonly filterQuery: string;
  readonly activeFileId: string;
  readonly expandAllContext: boolean;
  readonly copiedPath: string | null;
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

function renderDiffRow(row: DiffRowModel): TemplateResult {
  const sign = row.type === 'del' ? '-' : row.type === 'add' ? '+' : ' ';
  const wordClass = row.type === 'del'
    ? 'bdiff-word-del'
    : row.type === 'add' ? 'bdiff-word-add' : null;
  return html`
    <div class=${`drd-diff-line drd-${row.type}`}>
      <span class="drd-gutter">${row.oldLineNumber ?? ''}</span>
      <span class="drd-gutter">${row.newLineNumber ?? ''}</span>
      <span class="drd-sign">${sign}</span>
      <code class="drd-code">${renderRowSpans(row.spans, wordClass)}</code>
    </div>
  `;
}

function renderHunkItem(item: DiffHunkItem, expandAll: boolean, isZh: boolean): TemplateResult {
  if (item.kind === 'line') return renderDiffRow(item.row);
  const count = item.rows.length;
  const label = isZh
    ? `⋯ ${count} 行未更改代码`
    : `⋯ ${count} unchanged line${count === 1 ? '' : 's'}`;
  return html`
    <details class="bdiff-hunk-fold" ?open=${expandAll}>
      <summary class="ui-disclosure bdiff-hunk-toggle">${label}</summary>
      ${item.rows.map(renderDiffRow)}
    </details>
  `;
}

function renderTimelineSection(
  props: DiffReviewDrawerViewProps,
  ports: DiffReviewDrawerViewPorts,
  isZh: boolean,
): TemplateResult | typeof nothing {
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
                  <summary class="drd-btn drd-more-summary">${isZh ? '更多操作' : 'More'}</summary>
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
              <summary>${isZh ? '技术细节' : 'Technical details'}</summary>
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
    activeFile && props.checkpointsEnabled && props.selectedCheckpointId,
  );
  const hasFoldableContext = props.files.some((file) =>
    file.items.some((item) => item.kind === 'fold'),
  );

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
              ? html`<div class="drd-empty">${isZh ? '正在加载检查点差异…' : 'Loading checkpoint diff…'}</div>`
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
                      ? html`
                          <div class="drd-diff-table">
                            ${activeFile.items.map((item) => renderHunkItem(item, props.expandAllContext, isZh))}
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
    </div>
  `;
}
