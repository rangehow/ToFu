/**
 * Pure declarative `lit-html` view for the Keyboard Shortcuts reference dialog.
 * Consumes `frontend/src/ui/lit.ts` design-system primitives directly.
 */
import { html, type TemplateResult } from 'lit-html';
import { formatShortcut } from '../../core/platform-shortcut';
import { uiBadgeTpl, uiButtonTpl } from '../../ui/lit';

export interface ShortcutItem {
  readonly label: string;
  readonly keys: readonly string[];
}

export interface ShortcutSection {
  readonly title: string;
  readonly items: readonly ShortcutItem[];
}

export interface ShortcutsHelpViewProps {
  readonly lang: string;
  readonly sections: readonly ShortcutSection[];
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
        ${uiButtonTpl({
          label: isZh ? '关闭' : 'Close',
          variant: 'ghost',
          size: 'sm',
          ariaLabel: isZh ? '关闭快捷键面板' : 'Close keyboard shortcuts',
          onClick: props.onClose,
        })}
      </header>
      <div class="sh-body" data-part="sections">
        ${props.sections.map(
          (section) => html`
            <section class="sh-section">
              <h3 class="sh-section-title">${section.title}</h3>
              <ul class="sh-list">
                ${section.items.map(
                  (item) => html`
                    <li class="sh-row">
                      <span class="sh-label">${item.label}</span>
                      <span class="sh-keys">
                        ${item.keys.map((k) => html`<kbd>${k}</kbd>`)}
                      </span>
                    </li>
                  `,
                )}
              </ul>
            </section>
          `,
        )}
      </div>
      <footer class="sh-footer" data-part="footer">
        <span>${isZh ? `提示：随时按 ${paletteShortcut} 搜索所有命令与设置` : `Tip: press ${paletteShortcut} anytime to search every command & setting`}</span>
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
