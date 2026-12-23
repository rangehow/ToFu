/**
 * Pure declarative lit-html view for the Developer Workbench & Busy-Delivery
 * Action Bar (`turn-action-bar`) + `@file` Composer Mention Suggestions.
 *
 * Calm, evidence-driven, zero visual clutter:
 * - When streaming: surfaces the frictionless `Enter -> Queue / ⌘↵ -> Steer`
 *   toggle pill (zero modal dialogs).
 * - When a workspace is attached: surfaces live Git branch/worktree status,
 *   uncommitted diff count, and 1-click Files / Terminal / Preview / Scripts
 *   launchers.
 * - When typing `@query` in composer: renders keyboard-navigable `@file` matches.
 */
import { html, nothing, type TemplateResult } from '../runtime';
import type {
  WorkbenchFileEntry,
  WorkbenchGitStatusResponse,
} from '../../api/endpoint-registry/workbench';
import type { BusyDeliveryMode } from '../../core/composer-delivery-mode';

export interface TurnActionBarViewProps {
  readonly lang: string;
  readonly isMac: boolean;
  readonly isStreaming: boolean;
  readonly busyDeliveryMode: BusyDeliveryMode;
  readonly hasWorkspace: boolean;
  readonly gitStatus: WorkbenchGitStatusResponse | null;
  readonly scriptCount: number;
  // @file mention popover
  readonly mentionQuery: string | null;
  readonly mentionFiles: readonly WorkbenchFileEntry[];
  readonly mentionActiveIndex: number;
}

export interface TurnActionBarViewPorts {
  readonly onToggleBusyDeliveryMode: () => void;
  readonly onOpenDiff: (scope: 'snapshot' | 'uncommitted') => void;
  readonly onOpenFiles: () => void;
  readonly onOpenSearch: () => void;
  readonly onOpenScripts: () => void;
  readonly onToggleTerminal: () => void;
  readonly onTogglePreview: () => void;
  readonly onPickMentionFile: (path: string) => void;
  readonly onDismissMention: () => void;
}

export function renderTurnActionBarView(
  props: TurnActionBarViewProps,
  ports: TurnActionBarViewPorts,
): TemplateResult {
  const isZh = props.lang === 'zh';
  const modSymbol = props.isMac ? '⌘' : 'Ctrl+';
  const showMention = props.mentionQuery !== null && props.mentionFiles.length > 0;
  const showStrip = props.isStreaming || props.hasWorkspace;

  if (!showMention && !showStrip) return html`${nothing}`;

  const gs = props.gitStatus;
  const uncommittedCount = gs?.isGitRepo
    ? (gs.staged.length + gs.unstaged.length + gs.untracked.length)
    : 0;
  const defaultLabel = props.busyDeliveryMode === 'queue'
    ? (isZh ? '排队下轮' : 'Queue next')
    : (isZh ? '立即插话' : 'Steer now');
  const oppositeLabel = props.busyDeliveryMode === 'queue'
    ? (isZh ? '立即插话' : 'Steer now')
    : (isZh ? '排队下轮' : 'Queue next');

  return html`
    <div class="tab-bar-host">
      ${showMention
        ? html`
            <div
              class="tab-mention-popup"
              role="listbox"
              aria-label=${isZh ? '引用工作区文件' : 'Mention workspace file'}
            >
              <div class="tab-mention-head">
                <span>${isZh ? `引用文件 @${props.mentionQuery}` : `Mention file @${props.mentionQuery}`}</span>
                <button type="button" class="tab-mention-close" @click=${() => ports.onDismissMention()}>Esc</button>
              </div>
              ${props.mentionFiles.map((f, idx) => html`
                <button
                  type="button"
                  role="option"
                  class="tab-mention-item"
                  data-mention-path=${f.path}
                  aria-selected=${idx === props.mentionActiveIndex ? 'true' : 'false'}
                  @mousedown=${(e: MouseEvent) => {
                    e.preventDefault();
                    ports.onPickMentionFile(f.path);
                  }}
                >
                  <span class="tab-mention-name">${f.name}</span>
                  ${f.dir ? html`<span class="tab-mention-dir">${f.dir}</span>` : nothing}
                </button>
              `)}
            </div>
          `
        : nothing}

      ${showStrip
        ? html`
            <div class="tab-workbench-strip" role="toolbar" aria-label=${isZh ? '开发者工作台快捷栏' : 'Developer workbench bar'}>
              ${props.isStreaming
                ? html`
                    <button
                      type="button"
                      class="tab-delivery-pill"
                      data-tab-action="toggle-delivery"
                      data-mode=${props.busyDeliveryMode}
                      title=${isZh ? '点击切换流式生成期间按 Enter 的默认发送方式' : 'Click to toggle default Enter delivery while streaming'}
                      @click=${() => ports.onToggleBusyDeliveryMode()}
                    >
                      <span class="tab-live-dot" aria-hidden="true"></span>
                      <span>Enter → <strong>${defaultLabel}</strong></span>
                      <span class="tab-sep">·</span>
                      <span>${modSymbol}↵ → ${oppositeLabel}</span>
                    </button>
                  `
                : nothing}

              ${props.hasWorkspace
                ? html`
                    <div class="tab-ws-group">
                      ${gs?.isGitRepo && gs.branch
                        ? html`
                            <button
                              type="button"
                              class="tab-chip tab-chip--branch"
                              data-tab-action="open-diff-git"
                              title=${isZh ? '查看 Git 分支、Worktree 与提交/PR' : 'Inspect git branch, worktrees & PR'}
                              @click=${() => ports.onOpenDiff(uncommittedCount > 0 ? 'uncommitted' : 'snapshot')}
                            >
                              <span>⎇ ${gs.branch}</span>
                              ${gs.isWorktree ? html`<span class="tab-badge">WT</span>` : nothing}
                              ${uncommittedCount > 0
                                ? html`<span class="tab-badge tab-badge--warn">${uncommittedCount}</span>`
                                : nothing}
                            </button>
                          `
                        : html`
                            <button
                              type="button"
                              class="tab-chip"
                              data-tab-action="open-diff"
                              @click=${() => ports.onOpenDiff('snapshot')}
                            >${isZh ? '差异审查' : 'Diff'}</button>
                          `}
                      <button
                        type="button"
                        class="tab-chip"
                        data-tab-action="open-files"
                        title=${`${modSymbol}P`}
                        @click=${() => ports.onOpenFiles()}
                      >${isZh ? '文件' : 'Files'}</button>
                      <button
                        type="button"
                        class="tab-chip"
                        data-tab-action="open-search"
                        title=${`${modSymbol}⇧P`}
                        @click=${() => ports.onOpenSearch()}
                      >${isZh ? '搜代码' : 'Search'}</button>
                      <button
                        type="button"
                        class="tab-chip"
                        data-tab-action="toggle-terminal"
                        title=${`${modSymbol}J`}
                        @click=${() => ports.onToggleTerminal()}
                      >${isZh ? '终端' : 'Terminal'}</button>
                      <button
                        type="button"
                        class="tab-chip"
                        data-tab-action="toggle-preview"
                        title=${`${modSymbol}⇧J`}
                        @click=${() => ports.onTogglePreview()}
                      >${isZh ? '预览' : 'Preview'}</button>
                      ${props.scriptCount > 0
                        ? html`
                            <button
                              type="button"
                              class="tab-chip"
                              data-tab-action="open-scripts"
                              @click=${() => ports.onOpenScripts()}
                            >${isZh ? `脚本 (${props.scriptCount})` : `Scripts (${props.scriptCount})`}</button>
                          `
                        : nothing}
                    </div>
                  `
                : nothing}
            </div>
          `
        : nothing}
    </div>
  `;
}
