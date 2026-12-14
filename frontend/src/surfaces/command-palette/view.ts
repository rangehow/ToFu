/** Pure declarative lit-html view for the Tofu Command Palette (⌘K). */
import { html, nothing, type TemplateResult } from 'lit-html';

export type CommandGroup = 'actions' | 'modes' | 'conversations' | 'projects' | 'settings';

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
  readonly onSelectGroup?: (group: 'all' | CommandGroup) => void;
  readonly onQueryInput: (value: string) => void;
  readonly onKeyDown: (event: KeyboardEvent) => void;
  readonly onSelectIndex: (index: number) => void;
  readonly onHoverIndex: (index: number) => void;
}

const GROUP_LABELS: Record<'all' | CommandGroup, { zh: string; en: string }> = {
  all: { zh: '全部', en: 'All' },
  actions: { zh: '快捷操作', en: 'Actions' },
  modes: { zh: 'Agent 模式', en: 'Modes' },
  conversations: { zh: '最近对话', en: 'Conversations' },
  projects: { zh: '项目工作区', en: 'Projects' },
  settings: { zh: '设置直达', en: 'Settings' },
};

function renderHighlightedTitle(title: string, rawQuery: string): TemplateResult | string {
  const q = rawQuery.trim();
  if (!q) return title;
  const idx = title.toLowerCase().indexOf(q.toLowerCase());
  if (idx === -1) return title;
  return html`${title.slice(0, idx)}<mark class="cp-match">${title.slice(idx, idx + q.length)}</mark>${title.slice(idx + q.length)}`;
}

export function renderCommandPaletteView(props: CommandPaletteViewProps): TemplateResult {
  const isZh = props.lang === 'zh';
  const placeholder = isZh
    ? '输入命令、对话、项目、模式或设置项…'
    : 'Type a command, conversation, project, mode, or setting…';
  const emptyText = isZh ? '未找到匹配项' : 'No matching commands';
  const countLabel = isZh ? `${props.items.length} 项` : `${props.items.length} results`;
  const activeGroup = props.activeGroup ?? 'all';
  const availableGroups = props.availableGroups ?? ['all'];

  let lastGroup: CommandGroup | null = null;
  const rows: TemplateResult[] = [];
  props.items.forEach((item, index) => {
    if (item.group !== lastGroup) {
      lastGroup = item.group;
      const g = GROUP_LABELS[item.group];
      rows.push(html`<div class="cp-group-label" role="presentation">${isZh ? g.zh : g.en}</div>`);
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
            <div class="cp-tabs" role="tablist" aria-label=${isZh ? '命令分类筛选' : 'Command categories'}>
              ${availableGroups.map((group) => {
                const label = GROUP_LABELS[group];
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
                    ${isZh ? label.zh : label.en}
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
          <span><kbd>↑</kbd><kbd>↓</kbd> ${isZh ? '选择' : 'Navigate'}</span>
          <span><kbd>Tab</kbd> ${isZh ? '分类' : 'Category'}</span>
          <span><kbd>↵</kbd> ${isZh ? '执行' : 'Run'}</span>
          <span><kbd>⌘⇧D</kbd> ${isZh ? '变更审查' : 'Diffs'}</span>
        </span>
        <span>${countLabel}</span>
      </div>
    </div>
  `;
}
