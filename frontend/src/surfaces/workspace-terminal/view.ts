/**
 * Pure declarative lit-html view for the Server-Attached Multi-Tab Interactive
 * Workspace Terminal Drawer (`⌘J`).
 */
import { html, nothing, type TemplateResult } from '../runtime';
import type { WorkbenchScriptEntry } from '../../api/endpoint-registry/workbench';
import type { AnsiLine, AnsiSpan } from './ansi';

export type TerminalTabState = 'connecting' | 'ready' | 'exited' | 'error';

export interface TerminalTabViewModel {
  readonly id: string;
  readonly title: string;
  readonly state: TerminalTabState;
  readonly cwd: string;
  readonly exitCode: number | null;
  readonly errorMessage: string | null;
  readonly lines: readonly AnsiLine[];
}

export interface WorkspaceTerminalViewProps {
  readonly lang: string;
  readonly open: boolean;
  readonly heightPx: number;
  readonly tabs: readonly TerminalTabViewModel[];
  readonly activeTabId: string;
  readonly commandInput: string;
  readonly scripts: readonly WorkbenchScriptEntry[];
  readonly copiedToast: boolean;
}

export interface WorkspaceTerminalViewPorts {
  readonly onSelectTab: (id: string) => void;
  readonly onNewTab: () => void;
  readonly onCloseTab: (id: string) => void;
  readonly onCommandInput: (value: string) => void;
  readonly onSubmitCommand: () => void;
  readonly onSendInterrupt: () => void;
  readonly onClearActive: () => void;
  readonly onRunScript: (script: WorkbenchScriptEntry) => void;
  readonly onCopyOutput: () => void;
  readonly onAttachOutputToComposer: () => void;
  readonly onStartResize: (e: PointerEvent) => void;
  readonly onCloseDrawer: () => void;
}

function spanClasses(span: AnsiSpan): string {
  const cls: string[] = [];
  if (span.style.fg) cls.push(`wt-fg-${span.style.fg}`);
  if (span.style.bold) cls.push('wt-bold');
  if (span.style.dim) cls.push('wt-dim');
  if (span.style.italic) cls.push('wt-italic');
  if (span.style.underline) cls.push('wt-underline');
  return cls.join(' ');
}

export function renderWorkspaceTerminalView(
  props: WorkspaceTerminalViewProps,
  ports: WorkspaceTerminalViewPorts,
): TemplateResult {
  const isZh = props.lang === 'zh';
  const activeTab = props.tabs.find((t) => t.id === props.activeTabId) ?? props.tabs[0] ?? null;

  return html`
    <div class="wt-drawer" style=${`height:${props.heightPx}px`} ?hidden=${!props.open}>
      <div
        class="wt-resize-handle"
        role="separator"
        aria-orientation="horizontal"
        aria-label=${isZh ? '拖动调整终端高度' : 'Resize terminal height'}
        @pointerdown=${(e: PointerEvent) => ports.onStartResize(e)}
      ></div>
      <header class="wt-header">
        <div class="wt-tabs" role="tablist" aria-label=${isZh ? '终端标签页' : 'Terminal tabs'}>
          ${props.tabs.map((tab) => html`
            <div
              class="wt-tab"
              role="tab"
              data-wt-tab-id=${tab.id}
              aria-selected=${tab.id === activeTab?.id ? 'true' : 'false'}
            >
              <button
                type="button"
                class="wt-tab-select"
                @click=${() => ports.onSelectTab(tab.id)}
              >
                <span class="wt-status-dot" data-state=${tab.state}></span>
                <span class="wt-tab-title">${tab.title}</span>
                ${tab.state === 'exited' && tab.exitCode !== null
                  ? html`<span class="wt-exit-pill" data-ok=${tab.exitCode === 0 ? 'true' : 'false'}>${tab.exitCode}</span>`
                  : nothing}
              </button>
              ${props.tabs.length > 1
                ? html`
                    <button
                      type="button"
                      class="wt-tab-close"
                      aria-label=${isZh ? '关闭此终端' : 'Close terminal tab'}
                      @click=${() => ports.onCloseTab(tab.id)}
                    >×</button>
                  `
                : nothing}
            </div>
          `)}
          <button
            type="button"
            class="wt-btn"
            data-wt-action="new-tab"
            title=${isZh ? '新建终端' : 'New terminal'}
            @click=${() => ports.onNewTab()}
          >+ ${isZh ? '终端' : 'Shell'}</button>
        </div>

        <div class="wt-actions">
          ${props.scripts.length > 0
            ? html`
                <select
                  class="wt-script-select"
                  aria-label=${isZh ? '快捷运行项目脚本' : 'Run project script'}
                  @change=${(e: Event) => {
                    const sel = e.target as HTMLSelectElement;
                    const found = props.scripts.find((s) => s.id === sel.value);
                    sel.value = '';
                    if (found) ports.onRunScript(found);
                  }}
                >
                  <option value="">${isZh ? '运行脚本…' : 'Run script…'}</option>
                  ${props.scripts.map((s) => html`
                    <option value=${s.id}>${s.name} (${s.source})</option>
                  `)}
                </select>
              `
            : nothing}
          <button
            type="button"
            class="wt-btn wt-btn--warn"
            data-wt-action="interrupt"
            title="Ctrl+C"
            @click=${() => ports.onSendInterrupt()}
          >Ctrl+C</button>
          <button
            type="button"
            class="wt-btn"
            data-wt-action="clear"
            @click=${() => ports.onClearActive()}
          >${isZh ? '清屏' : 'Clear'}</button>
          <button
            type="button"
            class="wt-btn"
            data-wt-action="copy-output"
            @click=${() => ports.onCopyOutput()}
          >${props.copiedToast ? (isZh ? '已复制' : 'Copied') : (isZh ? '复制输出' : 'Copy')}</button>
          <button
            type="button"
            class="wt-btn wt-btn--primary"
            data-wt-action="attach-output"
            @click=${() => ports.onAttachOutputToComposer()}
          >${isZh ? '将输出发给 Agent' : 'Attach to Agent'}</button>
          <button
            type="button"
            class="wt-btn"
            data-wt-action="close"
            aria-label=${isZh ? '隐藏终端面板' : 'Hide terminal panel'}
            @click=${() => ports.onCloseDrawer()}
          >${isZh ? '收起' : 'Hide'}</button>
        </div>
      </header>

      <div class="wt-output" data-wt-output role="log" aria-live="off" tabindex="0">
        ${activeTab
          ? html`
              ${activeTab.errorMessage
                ? html`<div class="wt-error-banner">${activeTab.errorMessage}</div>`
                : nothing}
              ${activeTab.lines.map((line) => html`
                <div class="wt-line">
                  ${line.spans.length === 0
                    ? '\u00a0'
                    : line.spans.map((span) => {
                        const cls = spanClasses(span);
                        return cls
                          ? html`<span class=${cls}>${span.text}</span>`
                          : span.text;
                      })}
                </div>
              `)}
            `
          : nothing}
      </div>

      <form
        class="wt-input-bar"
        @submit=${(e: Event) => {
          e.preventDefault();
          ports.onSubmitCommand();
        }}
      >
        <span class="wt-prompt-cwd" title=${activeTab?.cwd || ''}>
          ${activeTab?.cwd ? activeTab.cwd.split('/').filter(Boolean).pop() : '$'}
        </span>
        <span class="wt-prompt-glyph" aria-hidden="true">❯</span>
        <input
          type="text"
          class="wt-cmd-input"
          data-wt-cmd-input
          autocomplete="off"
          spellcheck="false"
          .value=${props.commandInput}
          placeholder=${isZh ? '输入 Shell 命令并回车执行（Ctrl+C 中断）…' : 'Type a shell command and press Enter (Ctrl+C to interrupt)…'}
          aria-label=${isZh ? '终端命令输入' : 'Terminal command input'}
          @input=${(e: Event) => ports.onCommandInput((e.target as HTMLInputElement).value)}
          @keydown=${(e: KeyboardEvent) => {
            if (e.ctrlKey && e.key.toLowerCase() === 'c' && !props.commandInput) {
              e.preventDefault();
              ports.onSendInterrupt();
            }
          }}
        />
        <button type="submit" class="wt-btn wt-btn--primary" data-wt-action="send-cmd">
          ${isZh ? '运行' : 'Run'}
        </button>
      </form>
    </div>
  `;
}
