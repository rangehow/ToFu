/** One render-local search index. Each query visits each row once and each fold/section member once; no selector scans or interpolated selectors. */
import type { PickerQuickFilter } from './types';

export interface SearchRow {
  element: HTMLElement;
  haystack: string;
  section: string;
  disabled?: boolean;
  direct?: boolean;
  free?: boolean;
  thinking?: boolean;
  vision?: boolean;
}
export interface SearchFold { element: HTMLElement; control: HTMLElement; rows: SearchRow[] }

function matchesQuickFilter(row: SearchRow, activeFilter: PickerQuickFilter): boolean {
  if (activeFilter === 'all') return true;
  if (activeFilter === 'direct') return Boolean(row.direct);
  if (activeFilter === 'free') return Boolean(row.free);
  if (activeFilter === 'thinking') return Boolean(row.thinking);
  if (activeFilter === 'vision') return Boolean(row.vision);
  return true;
}

export function createModelPickerFilter() {
  const rows: SearchRow[] = [], folds: SearchFold[] = [], labels = new Map<string, HTMLElement>();
  const sectionCounts = new Map<string, { element: HTMLElement; total: number }>();
  let lastKey: string | null = null;
  let lastVisibleCount = 0;
  let lastFiltering = false;
  return {
    addRow(row: SearchRow) { rows.push(row); },
    addFold(fold: SearchFold) { folds.push(fold); },
    addLabel(section: string, element: HTMLElement, count?: { element: HTMLElement; total: number }) {
      labels.set(section, element);
      if (count) sectionCounts.set(section, count);
    },
    apply(value: string, activeFilter: PickerQuickFilter = 'all'): number {
      const query = String(value || '').trim().toLowerCase();
      const cacheKey = `${query}\0${activeFilter}`;
      if (cacheKey === lastKey) return 0;
      lastKey = cacheKey;
      const tokens = query ? query.split(/\s+/) : [];
      const filtering = tokens.length > 0 || activeFilter !== 'all';
      lastFiltering = filtering;
      const visibleBySection = new Map<string, number>();
      const visibleRows = new Set<SearchRow>();
      let visits = 0;
      for (const row of rows) {
        visits++;
        let textMatch = true;
        for (let i = 0; i < tokens.length; i++) {
          if (!row.haystack.includes(tokens[i])) { textMatch = false; break; }
        }
        const visible = textMatch && matchesQuickFilter(row, activeFilter);
        const display = visible ? '' : 'none';
        if (row.element.style.display !== display) row.element.style.display = display;
        if (visible) {
          visibleRows.add(row);
          visibleBySection.set(row.section, (visibleBySection.get(row.section) || 0) + 1);
        }
      }
      lastVisibleCount = visibleRows.size;
      for (const fold of folds) {
        let visible = false;
        for (const row of fold.rows) { visits++; if (visibleRows.has(row)) visible = true; }
        fold.element.classList.toggle('search-open', filtering && visible);
        fold.control.setAttribute('aria-expanded', String(filtering ? visible : fold.element.classList.contains('open')));
        if (fold.control.classList.contains('ps-dd-expander')) fold.control.style.display = filtering ? 'none' : '';
      }
      for (const [section, label] of labels) {
        const count = visibleBySection.get(section) || 0;
        const display = !filtering || count > 0 ? '' : 'none';
        if (label.style.display !== display) label.style.display = display;
        const counter = sectionCounts.get(section);
        if (counter) {
          const nextText = ` (${filtering ? count : counter.total})`;
          if (counter.element.textContent !== nextText) counter.element.textContent = nextText;
        }
      }
      return visits;
    },
    visibleCount() { return lastVisibleCount; },
    totalCount() { return rows.length; },
    isFiltering() { return lastFiltering; },
    firstVisible() { return rows.find(row => !row.disabled && row.element.style.display !== 'none')?.element; },
  };
}
export type ModelPickerFilter = ReturnType<typeof createModelPickerFilter>;
