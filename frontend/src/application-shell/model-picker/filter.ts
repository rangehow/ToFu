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
}
export interface SearchFold { element: HTMLElement; control: HTMLElement; rows: SearchRow[] }

function matchesQuickFilter(row: SearchRow, activeFilter: PickerQuickFilter): boolean {
  if (activeFilter === 'all') return true;
  if (activeFilter === 'direct') return Boolean(row.direct);
  if (activeFilter === 'free') return Boolean(row.free);
  if (activeFilter === 'thinking') return Boolean(row.thinking);
  return true;
}

export function createModelPickerFilter() {
  const rows: SearchRow[] = [], folds: SearchFold[] = [], labels = new Map<string, HTMLElement>();
  let lastKey: string | null = null;
  let lastVisibleCount = 0;
  return {
    addRow(row: SearchRow) { rows.push(row); },
    addFold(fold: SearchFold) { folds.push(fold); },
    addLabel(section: string, element: HTMLElement) { labels.set(section, element); },
    apply(value: string, activeFilter: PickerQuickFilter = 'all'): number {
      const query = String(value || '').trim().toLowerCase();
      const cacheKey = `${query}\0${activeFilter}`;
      if (cacheKey === lastKey) return 0;
      lastKey = cacheKey;
      const filtering = Boolean(query) || activeFilter !== 'all';
      const visibleSections = new Set<string>(), visibleRows = new Set<SearchRow>();
      let visits = 0;
      for (const row of rows) {
        visits++;
        const visible = (!query || row.haystack.includes(query)) && matchesQuickFilter(row, activeFilter);
        const display = visible ? '' : 'none';
        if (row.element.style.display !== display) row.element.style.display = display;
        if (visible) { visibleRows.add(row); visibleSections.add(row.section); }
      }
      lastVisibleCount = visibleRows.size;
      for (const fold of folds) {
        let visible = false; for (const row of fold.rows) { visits++; if (visibleRows.has(row)) visible = true; }
        fold.element.classList.toggle('search-open', filtering && visible);
        fold.control.setAttribute('aria-expanded', String(filtering ? visible : fold.element.classList.contains('open')));
        if (fold.control.classList.contains('ps-dd-expander')) fold.control.style.display = filtering ? 'none' : '';
      }
      for (const [section, label] of labels) label.style.display = !filtering || visibleSections.has(section) ? '' : 'none';
      return visits;
    },
    visibleCount() { return lastVisibleCount; },
    totalCount() { return rows.length; },
    firstVisible() { return rows.find(row => !row.disabled && row.element.style.display !== 'none')?.element; },
  };
}
export type ModelPickerFilter = ReturnType<typeof createModelPickerFilter>;
