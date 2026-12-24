/** Pure declarative lit-html view for the Tofu Command Palette (⌘K / Ctrl+K). */
import { html, nothing, type TemplateResult } from 'lit-html';
import { formatShortcut } from '../../core/platform-shortcut';
import { t, type Translator } from '../../i18n';

export type CommandGroup = 'actions' | 'models' | 'modes' | 'conversations' | 'projects' | 'settings';

export interface CommandEntry {
  readonly id: string;
  readonly group: CommandGroup;
  readonly title: string;
  readonly subtitle?: string;
  readonly keywords?: string;
  readonly shortcut?: string;
  readonly run: () => void;
}

export interface CommandPaletteViewProps {
  readonly query: string;
  readonly items: readonly CommandEntry[];
  readonly activeIndex: number;
  readonly activeGroup?: 'all' | CommandGroup;
  readonly availableGroups?: readonly ('all' | CommandGroup)[];
  readonly totalCount?: number;
  readonly lang: string;
  readonly translate?: Translator;
  readonly isMac?: boolean;
  readonly onSelectGroup?: (group: 'all' | CommandGroup) => void;
  readonly onQueryInput: (value: string) => void;
  readonly onKeyDown: (event: KeyboardEvent) => void;
  readonly onSelectIndex: (index: number) => void;
  readonly onHoverIndex: (index: number) => void;
}

function renderHighlightedTitle(title: string, rawQuery: string): TemplateResult | string {
  const q = rawQuery.trim();
  if (!q) return title;
  const idx = title.toLowerCase().indexOf(q.toLowerCase());
  if (idx === -1) return title;
  return html`${title.slice(0, idx)}<mark class="cp-match">${title.slice(idx, idx + q.length)}</mark>${title.slice(idx + q.length)}`;
}

function groupLabel(tr: Translator, group: 'all' | CommandGroup): string {
  switch (group) {
    case 'all': return tr('cp.groupAll');
    case 'actions': return tr('cp.groupActions');
    case 'models': return tr('cp.groupModels');
    case 'modes': return tr('cp.groupModes');
    case 'conversations': return tr('cp.groupConversations');
    case 'projects': return tr('cp.groupProjects');
    case 'settings': return tr('cp.groupSettings');
    default: return tr('cp.groupAll');
  }
}

export function renderCommandPaletteView(props: CommandPaletteViewProps): TemplateResult {
  const tr = props.translate ?? t;
  const placeholder = tr('cp.placeholder');
  const emptyText = tr('cp.empty');
  const countLabel = tr('cp.count', { n: props.items.length });
  const activeGroup = props.activeGroup ?? 'all';
  const availableGroups = props.availableGroups ?? ['all'];
  const diffShortcut = formatShortcut(['Mod', 'Shift', 'D'], props.isMac);

  let lastGroup: CommandGroup | null = null;
  const rows: TemplateResult[] = [];
  props.items.forEach((item, index) => {
    if (item.group !== lastGroup) {
      lastGroup = item.group;
      rows.push(html`<div class="cp-group-label" role="presentation">${groupLabel(tr, item.group)}</div>`);
    }
    const selected = index === props.activeIndex;
    rows.push(html`
      <button
        type="button"
        class="cp-item"
        role="option"
        id=${`cp-opt-${index}`}
        aria-selected=${selected ? 'true' : 'false'}
        data-cp-index=${index}
        @mouseenter=${() => props.onHoverIndex(index)}
        @click=${() => props.onSelectIndex(index)}
      >
        <span class="cp-item-main">
          <span class="cp-item-title">${renderHighlightedTitle(item.title, props.query)}</span>
          ${item.subtitle ? html`<span class="cp-item-sub">${item.subtitle}</span>` : nothing}
        </span>
        ${item.shortcut ? html`<kbd class="cp-item-kbd">${item.shortcut}</kbd>` : nothing}
      </button>
    `);
  });

  return html`
    <div class="cp-shell" data-part="shell">
      <div class="cp-input-row" data-part="search">
        <span class="cp-search-icon" aria-hidden="true">
          <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><circle cx="11" cy="11" r="7"/><line x1="16.5" y1="16.5" x2="21" y2="21"/></svg>
        </span>
        <input
          type="text"
          class="cp-input"
          id="commandPaletteInput"
          role="combobox"
          aria-expanded="true"
          aria-controls="commandPaletteList"
          aria-activedescendant=${props.items.length > 0 ? `cp-opt-${props.activeIndex}` : nothing}
          autocomplete="off"
          spellcheck="false"
          placeholder=${placeholder}
          .value=${props.query}
          @input=${(e: Event) => props.onQueryInput((e.target as HTMLInputElement).value)}
          @keydown=${props.onKeyDown}
        />
        <kbd class="cp-esc-hint">Esc</kbd>
      </div>
      ${availableGroups.length > 1
        ? html`
            <div class="cp-tabs" role="tablist" aria-label=${tr('cp.categoriesAria')}>
              ${availableGroups.map((group) => {
                const isCurrent = activeGroup === group;
                return html`
                  <button
                    type="button"
                    class="cp-tab"
                    role="tab"
                    data-cp-group=${group}
                    aria-selected=${isCurrent ? 'true' : 'false'}
                    @click=${() => props.onSelectGroup?.(group)}
                  >
                    ${groupLabel(tr, group)}
                  </button>
                `;
              })}
            </div>
          `
        : nothing}
      <div class="cp-list" id="commandPaletteList" role="listbox" data-part="list">
        ${rows.length > 0 ? rows : html`<div class="cp-empty">${emptyText}</div>`}
      </div>
      <div class="cp-footer" data-part="footer">
        <span class="cp-footer-hints">
          <span><kbd>↑</kbd><kbd>↓</kbd> ${tr('cp.footerNav')}</span>
          <span><kbd>Tab</kbd> ${tr('cp.footerCategory')}</span>
          <span><kbd>↵</kbd> ${tr('cp.footerRun')}</span>
          <span><kbd>${diffShortcut}</kbd> ${tr('cp.footerDiffs')}</span>
        </span>
        <span>${countLabel}</span>
      </div>
    </div>
  `;
}
