/**
 * Pure declarative `lit-html` view for the Keyboard Shortcuts reference &
 * live keybinding customizer dialog.
 */
import { html, nothing, type TemplateResult } from 'lit-html';
import { formatShortcut } from '../../core/platform-shortcut';
import type { KeybindingActionId } from '../../core/keybindings';
import { uiBadgeTpl, uiButtonTpl } from '../../ui/lit';

export interface ShortcutItem {
  readonly actionId?: KeybindingActionId;
  readonly label: string;
  readonly keys: readonly string[];
  readonly customized?: boolean;
}

export interface ShortcutSection {
  readonly title: string;
  readonly items: readonly ShortcutItem[];
}

export interface ShortcutsHelpViewProps {
  readonly lang: string;
  readonly sections: readonly ShortcutSection[];
  readonly recordingActionId?: KeybindingActionId | null;
  readonly conflictMessage?: string | null;
  readonly hasCustomBindings?: boolean;
  readonly onStartRecording?: (actionId: KeybindingActionId) => void;
  readonly onCancelRecording?: () => void;
  readonly onResetAll?: () => void;
  readonly onClose: () => void;
  readonly onOpenCommandPalette?: () => void;
}

export function renderShortcutsHelpView(props: ShortcutsHelpViewProps): TemplateResult {
  const isZh = props.lang === 'zh';
  const helpShortcut = formatShortcut(['Mod', '/']);
  const paletteShortcut = formatShortcut(['Mod', 'K']);
  return html`
    <div class="sh-shell" data-part="frame">
      <header class="sh-header" data-part="header">
        <div class="sh-title-group">
          <h2 class="sh-title">${isZh ? '键盘快捷键' : 'Keyboard Shortcuts'}</h2>
          ${uiBadgeTpl({ label: helpShortcut, variant: 'neutral' })}
          ${uiBadgeTpl({ label: '?', variant: 'neutral' })}
        </div>
        <div class="sh-header-actions">
          ${props.hasCustomBindings && props.onResetAll
            ? uiButtonTpl({
                label: isZh ? '恢复默认' : 'Reset defaults',
                variant: 'ghost',
                size: 'sm',
                onClick: props.onResetAll,
              })
            : nothing}
          ${uiButtonTpl({
            label: isZh ? '关闭' : 'Close',
            variant: 'ghost',
            size: 'sm',
            ariaLabel: isZh ? '关闭快捷键面板' : 'Close keyboard shortcuts',
            onClick: props.onClose,
          })}
        </div>
      </header>
      ${props.conflictMessage
        ? html`<div class="sh-conflict" role="alert">${props.conflictMessage}</div>`
        : nothing}
      <div class="sh-body" data-part="sections">
        ${props.sections.map(
          (section) => html`
            <section class="sh-section">
              <h3 class="sh-section-title">${section.title}</h3>
              <ul class="sh-list">
                ${section.items.map((item) => {
                  const isRecording = Boolean(item.actionId && props.recordingActionId === item.actionId);
                  return html`
                    <li class="sh-row" data-customized=${item.customized ? 'true' : 'false'}>
                      <span class="sh-label">${item.label}</span>
                      ${item.actionId && props.onStartRecording
                        ? html`
                            <button
                              type="button"
                              class="sh-keys sh-keys--editable"
                              data-sh-action-id=${item.actionId}
                              aria-pressed=${isRecording ? 'true' : 'false'}
                              title=${isZh ? '点击录制自定义快捷键' : 'Click to record custom shortcut'}
                              @click=${() => {
                                if (isRecording) props.onCancelRecording?.();
                                else props.onStartRecording?.(item.actionId!);
                              }}
                            >
                              ${isRecording
                                ? html`<span class="sh-recording">${isZh ? '请按下新组合键…' : 'Press new combo…'}</span>`
                                : item.keys.map((k) => html`<kbd>${k}</kbd>`)}
                            </button>
                          `
                        : html`
                            <span class="sh-keys">
                              ${item.keys.map((k) => html`<kbd>${k}</kbd>`)}
                            </span>
                          `}
                    </li>
                  `;
                })}
              </ul>
            </section>
          `,
        )}
      </div>
      <footer class="sh-footer" data-part="footer">
        <span>${isZh ? `提示：点击导航快捷键可自定义按键；按 ${paletteShortcut} 搜索所有命令` : `Tip: click any global shortcut to customize; press ${paletteShortcut} for Command Palette`}</span>
        ${props.onOpenCommandPalette
          ? uiButtonTpl({
              label: isZh ? '打开命令面板' : 'Open Command Palette',
              variant: 'secondary',
              size: 'sm',
              onClick: () => {
                props.onClose();
                props.onOpenCommandPalette?.();
              },
            })
          : ''}
      </footer>
    </div>
  `;
}
