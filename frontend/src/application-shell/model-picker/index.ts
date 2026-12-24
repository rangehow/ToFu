/** Composer model-picker composition. One DOM scope, render-local indices, viewport-clamped popover and one provider popup; actions delegate to existing model/persistence authority. */
import type { ModelRoutingDocument } from '../../api/api-v1-model-routing.generated';
import { createLifecycleScope } from '../../lifecycle';
import { createButton, createMenuItem } from '../../ui';
import { projectDisabledProviderSummaries } from './catalog';
import { createModelPickerFilter } from './filter';
import { SEARCH_CLEAR } from './glyphs';
import { planModelPicker } from './plan';
import { computePopoverPlacement, type BoxRect, type PopoverPlacement } from './position';
import { createProviderMenu } from './provider-menu';
import { renderModelRow, type ModelRowView, type RowProviderHandlers } from './row';
import { renderModelUnit, type DeferredFoldHost } from './unit';
import {
  isCurrentModel,
  isExternalCliOnlyModel,
  type DisabledProviderSummary,
  type ModelPickerPorts,
  type PickerGroupMode,
  type PickerModel,
  type PickerQuickFilter,
} from './types';
export {
  projectDisabledProviderSummaries,
  projectExternalRuntimeCatalog,
  projectModelPickerCatalog,
  summarizeProviderHealth,
} from './catalog';
export type {
  ChannelKind,
  DisabledProviderSummary,
  ExternalRuntimeCatalogEntry,
  ExternalRuntimeSelection,
  ModelHealthEntry,
  ModelHealthPayload,
  ModelPickerPorts,
  PickerGroupMode,
  PickerModel,
  PickerPricing,
  PickerQuickFilter,
  PickerSelection,
  ProviderHealthStatus,
  ProviderHealthSummary,
  ServiceTier,
} from './types';

export interface PopulateModelPickerOptions {
  readonly loading?: boolean;
  readonly routingDocument?: ModelRoutingDocument | null;
  readonly disabledProviders?: readonly DisabledProviderSummary[];
}

export interface ModelPickerFailureOptions {
  readonly keepCatalog?: boolean;
  readonly onRetry: () => void;
  readonly label?: string;
}

const GROUP_MODE_STORAGE_KEY = 'tofu_model_picker_group_mode';
const PREFERRED_POPOVER_WIDTH = 448;
const PREFERRED_POPOVER_MAX_HEIGHT = 580;
const MIN_POPOVER_ABOVE_HEIGHT = 260;

function readStoredGroupMode(win: Window): PickerGroupMode {
  try {
    const raw = win.localStorage?.getItem(GROUP_MODE_STORAGE_KEY);
    if (raw === 'by_provider' || raw === 'by_creator') return raw;
  } catch { /* ignore storage restrictions */ }
  return 'by_creator';
}

function writeStoredGroupMode(win: Window, mode: PickerGroupMode): void {
  try {
    win.localStorage?.setItem(GROUP_MODE_STORAGE_KEY, mode);
  } catch { /* ignore storage restrictions */ }
}

function setInlineBoldContent(target: HTMLElement, raw: string, ownerDocument: Document): void {
  target.replaceChildren();
  const re = /<b>([^<]*)<\/b>/gi;
  let lastIndex = 0;
  let match: RegExpExecArray | null;
  while ((match = re.exec(raw)) !== null) {
    if (match.index > lastIndex) {
      target.append(ownerDocument.createTextNode(raw.slice(lastIndex, match.index)));
    }
    const strong = ownerDocument.createElement('strong');
    strong.textContent = match[1];
    target.append(strong);
    lastIndex = re.lastIndex;
  }
  if (lastIndex < raw.length) {
    target.append(ownerDocument.createTextNode(raw.slice(lastIndex)));
  }
}

function toBoxRect(rect: DOMRect | DOMRectReadOnly): BoxRect {
  return {
    top: rect.top,
    left: rect.left,
    right: rect.right,
    bottom: rect.bottom,
    width: rect.width,
    height: rect.height,
  };
}

type DropdownStyleProp = 'top' | 'bottom' | 'left' | 'width' | 'maxHeight';
type AppliedPopoverPlacement = PopoverPlacement & {
  readonly vh: number;
  readonly containingBlockKey: string;
};

const FIXED_CONTAINING_BLOCK_PROPS: ReadonlyArray<readonly [string, string]> = [
  ['transform', 'transform'],
  ['perspective', 'perspective'],
  ['filter', 'filter'],
  ['backdropFilter', 'backdrop-filter'],
  ['translate', 'translate'],
  ['scale', 'scale'],
  ['rotate', 'rotate'],
];
const CONTAIN_FIXED_BLOCK_RE = /(?:^|\s)(?:layout|paint|strict|content)(?:\s|$)/i;
const WILL_CHANGE_FIXED_BLOCK_RE = /(?:^|[\s,])(?:transform|perspective|filter|backdrop-filter|translate|scale|rotate)(?:[\s,]|$)/i;

function setDropdownStyle(style: CSSStyleDeclaration, prop: DropdownStyleProp, value: string): boolean {
  if (style[prop] === value) return false;
  style[prop] = value;
  return true;
}

function readComputedProperty(style: CSSStyleDeclaration, camel: string, kebab: string): string {
  const direct = (style as unknown as Record<string, unknown>)[camel];
  if (typeof direct === 'string') {
    const trimmed = direct.trim();
    if (trimmed) return trimmed;
  }
  if (typeof style.getPropertyValue === 'function') {
    return style.getPropertyValue(kebab).trim();
  }
  return '';
}

/** Returns a non-empty signature when any ancestor strictly between `element` and `body`/`documentElement`
 * establishes a containing block for `position: fixed` descendants; empty string otherwise. */
function fixedContainingBlockKey(element: HTMLElement, win: Window): string {
  if (typeof win.getComputedStyle !== 'function') return '';
  const doc = element.ownerDocument;
  const body = doc?.body ?? null;
  const rootEl = doc?.documentElement ?? null;
  let key = '';
  let depth = 0;
  let cur = element.parentElement;
  while (cur && cur !== body && cur !== rootEl) {
    depth += 1;
    const cs = win.getComputedStyle(cur);
    if (cs) {
      for (const [camel, kebab] of FIXED_CONTAINING_BLOCK_PROPS) {
        const value = readComputedProperty(cs, camel, kebab);
        if (value && value.toLowerCase() !== 'none') {
          key += `${depth}:${kebab}=${value};`;
        }
      }
      const contain = readComputedProperty(cs, 'contain', 'contain');
      if (contain && CONTAIN_FIXED_BLOCK_RE.test(contain)) {
        key += `${depth}:contain=${contain};`;
      }
      const willChange = readComputedProperty(cs, 'willChange', 'will-change');
      if (willChange && WILL_CHANGE_FIXED_BLOCK_RE.test(willChange)) {
        key += `${depth}:will-change=${willChange};`;
      }
    }
    cur = cur.parentElement;
  }
  return key;
}

export function createModelPicker(ports: ModelPickerPorts) {
  const document = ports.document, scope = createLifecycleScope(ports.window);
  const wrapper = document.getElementById('presetWrapper');
  const trigger = document.getElementById('presetToggle');
  const dropdown = document.getElementById('presetDropdown');
  const root = ports.list;
  const search = document.getElementById('presetDropdownSearchInput') as HTMLInputElement | null;

  if (trigger && !trigger.getAttribute('aria-haspopup')) {
    trigger.setAttribute('aria-haspopup', 'listbox');
  }
  if (root) {
    root.setAttribute('role', 'listbox');
    if (!root.getAttribute('aria-label')) {
      root.setAttribute('aria-label', trigger?.getAttribute('title') || 'Select model');
    }
  }
  if (search) {
    search.setAttribute('aria-autocomplete', 'list');
    if (root?.id) search.setAttribute('aria-controls', root.id);
  }

  let filter = createModelPickerFilter(), views: ModelRowView[] = [], generation = 0, selectionKey: string | null = null;
  let rowViewByElement = new WeakMap<HTMLElement, ModelRowView>();
  let deferredFolds: Array<() => void> = [];

  let catalog: PickerModel[] | null = null, recentKey: string | null = null, coordinatorMode: boolean | null = null;
  let dirty = false;
  let lastOptions: PopulateModelPickerOptions = {};
  let failureState: { readonly keepCatalog: boolean; readonly onRetry: () => void; readonly label?: string } | null = null;
  let failureGeneration = 0;
  let failureRendered = false;
  let groupMode: PickerGroupMode = readStoredGroupMode(ports.window);
  let activeFilter: PickerQuickFilter = 'all';
  let controlsEl: HTMLElement | null = null;
  let filterEmptyEl: HTMLElement | null = null;
  let searchCountEl: HTMLElement | null = null;
  let searchClearBtn: HTMLButtonElement | null = null;
  let triggerProviderBadge: HTMLElement | null = null;
  let highlightedRow: HTMLElement | null = null;
  let openScope: ReturnType<typeof createLifecycleScope> | null = null;
  let repositionRaf: number | null = null;
  let lastPlaced: AppliedPopoverPlacement | null = null;
  let badgeMeasureRaf: number | null = null;
  let lastPointerX = Number.NaN;
  let lastPointerY = Number.NaN;
  let closingInternally = false;

  const labelText = (key: string, fallback: string, params?: Record<string, unknown>): string => {
    const value = ports.text(key, params);
    return value && value !== key ? value : fallback;
  };

  function isFineHoverPointer(): boolean {
    try {
      return Boolean(ports.window.matchMedia?.('(hover: hover) and (pointer: fine)').matches);
    } catch {
      return false;
    }
  }

  function isBottomSheetViewport(): boolean {
    const w = ports.window.innerWidth;
    if (w <= 768) return true;
    try {
      return w <= 1024 && Boolean(ports.window.matchMedia?.('(pointer: coarse)').matches);
    } catch {
      return false;
    }
  }

  function setInputModality(mode: 'keyboard' | 'pointer'): void {
    dropdown?.classList.toggle('is-keyboard-nav', mode === 'keyboard');
  }

  function setHighlightedRow(row: HTMLElement | null): void {
    if (highlightedRow === row) return;
    highlightedRow?.classList.remove('is-highlighted');
    highlightedRow = row;
    if (row) {
      row.classList.add('is-highlighted');
      if (row.id) {
        root?.setAttribute('aria-activedescendant', row.id);
        search?.setAttribute('aria-activedescendant', row.id);
      }
    } else {
      root?.removeAttribute('aria-activedescendant');
      search?.removeAttribute('aria-activedescendant');
    }
  }

  function clearDropdownGeometry(): void {
    lastPlaced = null;
    if (!dropdown) return;
    setDropdownStyle(dropdown.style, 'top', '');
    setDropdownStyle(dropdown.style, 'bottom', '');
    setDropdownStyle(dropdown.style, 'left', '');
    setDropdownStyle(dropdown.style, 'width', '');
    setDropdownStyle(dropdown.style, 'maxHeight', '');
    if ('placement' in dropdown.dataset) delete dropdown.dataset.placement;
  }

  function positionDropdown(): void {
    if (!dropdown || !trigger || !wrapper?.classList.contains('open')) return;
    if (isBottomSheetViewport()) {
      clearDropdownGeometry();
      return;
    }
    const anchor = toBoxRect(trigger.getBoundingClientRect());
    const vw = ports.window.visualViewport?.width || ports.window.innerWidth;
    const vh = ports.window.visualViewport?.height || ports.window.innerHeight;
    if (!vw || !vh) return;
    // Skip writing pixel coordinates in zero-layout environments (e.g. jsdom without mocked rects).
    if (anchor.width === 0 && anchor.height === 0 && anchor.top === 0 && anchor.left === 0) return;

    const tokens = ports.window.getComputedStyle?.(document.documentElement);
    const gap = parseFloat(tokens?.getPropertyValue?.('--space-1-5') ?? '') || 6;
    const edge = parseFloat(tokens?.getPropertyValue?.('--space-2') ?? '') || 8;
    const topbar = document.querySelector<HTMLElement>('.topbar');
    const topbarRect = topbar ? topbar.getBoundingClientRect() : null;
    const safeTop = topbarRect && topbarRect.height > 0 && topbarRect.bottom > 0 && topbarRect.bottom < vh * 0.5
      ? topbarRect.bottom + edge
      : edge;
    const containingBlockKey = fixedContainingBlockKey(dropdown, ports.window);
    const hasContainingBlock = containingBlockKey.length > 0;

    const placed = computePopoverPlacement({
      anchor,
      viewport: { width: vw, height: vh },
      preferredWidth: PREFERRED_POPOVER_WIDTH,
      preferredMaxHeight: Math.min(PREFERRED_POPOVER_MAX_HEIGHT, Math.floor(vh * 0.78)),
      minHeight: MIN_POPOVER_ABOVE_HEIGHT,
      gap,
      edge,
      safeTop,
    });

    const samePlacement = Boolean(
      lastPlaced
      && lastPlaced.placement === placed.placement
      && lastPlaced.left === placed.left
      && lastPlaced.top === placed.top
      && lastPlaced.bottom === placed.bottom
      && lastPlaced.width === placed.width
      && lastPlaced.maxHeight === placed.maxHeight
      && lastPlaced.vh === vh
      && lastPlaced.containingBlockKey === containingBlockKey,
    );
    // Preserve already-compensated inline coordinates without triggering a rewrite-read cycle.
    if (samePlacement && hasContainingBlock) return;

    if (dropdown.dataset.placement !== placed.placement) dropdown.dataset.placement = placed.placement;
    let changed = setDropdownStyle(dropdown.style, 'width', `${placed.width}px`);
    changed = setDropdownStyle(dropdown.style, 'maxHeight', `${placed.maxHeight}px`) || changed;
    changed = setDropdownStyle(dropdown.style, 'left', `${placed.left}px`) || changed;
    if (placed.placement === 'below') {
      changed = setDropdownStyle(dropdown.style, 'top', `${placed.top ?? edge}px`) || changed;
      changed = setDropdownStyle(dropdown.style, 'bottom', 'auto') || changed;
    } else {
      changed = setDropdownStyle(dropdown.style, 'top', 'auto') || changed;
      changed = setDropdownStyle(dropdown.style, 'bottom', `${placed.bottom ?? edge}px`) || changed;
    }

    // Compensate only when an ancestor creates a non-viewport fixed containing block
    // and placement/coordinates changed, avoiding an unconditional layout flush otherwise.
    if (hasContainingBlock && (!samePlacement || changed)) {
      const actual = dropdown.getBoundingClientRect();
      if (actual.width > 0) {
        const dx = actual.left - placed.left;
        if (Math.abs(dx) > 1) setDropdownStyle(dropdown.style, 'left', `${Math.round(placed.left - dx)}px`);
        if (placed.placement === 'below' && placed.top !== undefined) {
          const dy = actual.top - placed.top;
          if (Math.abs(dy) > 1) setDropdownStyle(dropdown.style, 'top', `${Math.round(placed.top - dy)}px`);
        } else if (placed.placement === 'above' && placed.bottom !== undefined) {
          const expectedBottom = vh - placed.bottom;
          const dy = actual.bottom - expectedBottom;
          if (Math.abs(dy) > 1) setDropdownStyle(dropdown.style, 'bottom', `${Math.round(placed.bottom + dy)}px`);
        }
        lastPlaced = { ...placed, vh, containingBlockKey };
      } else {
        lastPlaced = null;
      }
    } else {
      lastPlaced = { ...placed, vh, containingBlockKey };
    }
  }

  function scheduleReposition(): void {
    if (repositionRaf !== null) return;
    if (typeof ports.window.requestAnimationFrame === 'function') {
      repositionRaf = ports.window.requestAnimationFrame(() => {
        repositionRaf = null;
        positionDropdown();
      });
    } else {
      positionDropdown();
    }
  }

  function detachOpenLifecycle(): void {
    if (repositionRaf !== null && typeof ports.window.cancelAnimationFrame === 'function') {
      ports.window.cancelAnimationFrame(repositionRaf);
      repositionRaf = null;
    }
    openScope?.destroy();
    openScope = null;
    clearDropdownGeometry();
    setHighlightedRow(null);
    setInputModality('pointer');
  }

  function attachOpenLifecycle(): void {
    detachOpenLifecycle();
    const s = createLifecycleScope(ports.window);
    openScope = s;
    positionDropdown();
    s.listen(ports.window, 'resize', scheduleReposition, { passive: true });
    if (ports.window.visualViewport) {
      s.listen(ports.window.visualViewport as unknown as EventTarget, 'resize', scheduleReposition, { passive: true });
    }
    s.listen(document, 'scroll', event => {
      const target = event.target as Node | null;
      if (target && dropdown?.contains(target)) return;
      if (target && document.getElementById('psProviderMenu')?.contains(target)) return;
      scheduleReposition();
    }, { capture: true, passive: true });
    // Reposition if async content above the composer (e.g. project showcase) shifts the trigger while open.
    const RO = (ports.window as Window & typeof globalThis).ResizeObserver;
    if (RO && trigger) {
      const ro = new RO(() => scheduleReposition());
      ro.observe(trigger);
      const area = trigger.closest<HTMLElement>('.chat-inner, .chat-area, .main-content');
      if (area) ro.observe(area);
      const welcome = document.querySelector<HTMLElement>('.welcome-screen, #welcomeScreen, .paper-project-showcase');
      if (welcome) ro.observe(welcome);
      s.add(() => ro.disconnect());
    }
  }

  function scrollActiveRowIntoView(): void {
    if (!root || !root.clientHeight) return;
    if ((search?.value || '').trim() || activeFilter !== 'all') return;
    const activeRow = root.querySelector<HTMLElement>('.preset-dropdown-item.active');
    if (!activeRow || activeRow.style.display === 'none') {
      root.scrollTop = 0;
      return;
    }
    const rootRect = root.getBoundingClientRect();
    const rowRect = activeRow.getBoundingClientRect();
    const relativeTop = rowRect.height > 0 && rootRect.height > 0
      ? (rowRect.top - rootRect.top) + root.scrollTop
      : activeRow.offsetTop;
    const rowHeight = rowRect.height || activeRow.offsetHeight;
    const targetTop = relativeTop - Math.round((root.clientHeight - rowHeight) / 2);
    root.scrollTop = Math.max(0, targetTop);
  }

  function ensureSearchChrome(): void {
    const searchWrap = document.getElementById('presetDropdownSearch');
    if (!searchWrap || !search) return;
    if (!searchCountEl) {
      const count = document.createElement('span');
      count.className = 'ps-dd-search-count';
      count.setAttribute('aria-live', 'polite');
      count.hidden = true;
      searchWrap.append(count);
      searchCountEl = count;
    }
    if (!searchClearBtn) {
      const clear = document.createElement('button');
      clear.type = 'button';
      clear.className = 'ps-dd-search-clear';
      clear.hidden = true;
      clear.innerHTML = SEARCH_CLEAR;
      clear.onclick = event => {
        event.stopPropagation();
        if (!search) return;
        search.value = '';
        applyCurrentFilter('');
        search.focus();
      };
      searchWrap.append(clear);
      searchClearBtn = clear;
    }
    const clearLabel = labelText('pm.clear', labelText('common.close', 'Clear'));
    searchClearBtn.setAttribute('aria-label', clearLabel);
    searchClearBtn.title = clearLabel;
  }

  function updateSearchChrome(): void {
    const hasQuery = Boolean(search?.value);
    if (searchClearBtn) searchClearBtn.hidden = !hasQuery;
    if (searchCountEl) {
      const total = filter.totalCount();
      if (filter.isFiltering() && total > 0) {
        searchCountEl.textContent = `${filter.visibleCount()}/${total}`;
        searchCountEl.hidden = false;
      } else {
        searchCountEl.textContent = '';
        searchCountEl.hidden = true;
      }
    }
  }

  function isSearchVisible(): boolean {
    const searchWrap = document.getElementById('presetDropdownSearch');
    return Boolean(search && (!searchWrap || searchWrap.style.display !== 'none'));
  }

  function isElementVisible(el: HTMLElement): boolean {
    let cur: HTMLElement | null = el;
    while (cur && cur !== root) {
      if (cur.style.display === 'none' || cur.hidden) return false;
      if (cur.classList.contains('ps-dd-sub') && !cur.classList.contains('open') && !cur.classList.contains('search-open')) {
        return false;
      }
      cur = cur.parentElement;
    }
    return true;
  }

  function visibleFocusables(): HTMLElement[] {
    if (!root) return [];
    const candidates = Array.from(
      root.querySelectorAll<HTMLElement>(
        '.ps-dd-model-choice:not(:disabled), button.ps-dd-hint, .ps-dd-disabled-notice, .ps-dd-filter-reset, .ps-dd-empty button, button.ps-dd-loading:not(:disabled)',
      ),
    );
    return candidates.filter(el => isElementVisible(el));
  }

  function focusIndex(list: HTMLElement[], idx: number): void {
    if (!list.length) return;
    setInputModality('keyboard');
    const bounded = (idx + list.length) % list.length;
    const target = list[bounded];
    target?.focus();
    const row = target?.closest<HTMLElement>('.preset-dropdown-item') || null;
    setHighlightedRow(row);
    target?.scrollIntoView?.({ block: 'nearest' });
  }

  function focusOnOpen(): void {
    if (isSearchVisible() && search) {
      search.focus({ preventScroll: true });
      return;
    }
    const items = visibleFocusables();
    items[0]?.focus({ preventScroll: true });
  }

  function updateFilterEmptyBanner(): void {
    if (!filterEmptyEl) return;
    const isEmpty = filter.totalCount() > 0 && filter.visibleCount() === 0;
    filterEmptyEl.style.display = isEmpty ? '' : 'none';
  }

  const isDeferredClosed = (): boolean => Boolean(wrapper && !wrapper.classList.contains('open'));

  function cancelBadgeMeasure(): void {
    if (badgeMeasureRaf !== null && typeof ports.window.cancelAnimationFrame === 'function') {
      ports.window.cancelAnimationFrame(badgeMeasureRaf);
    }
    badgeMeasureRaf = null;
  }

  function scheduleBadgeOverflowCheck(labelEl: HTMLElement, badge: HTMLElement): void {
    cancelBadgeMeasure();
    if (document.hidden || !trigger?.isConnected) return;
    const measure = () => {
      badgeMeasureRaf = null;
      if (
        scope.signal.aborted
        || document.hidden
        || triggerProviderBadge !== badge
        || trigger?.dataset.providerPinned !== 'true'
      ) {
        return;
      }
      // Yield immediately to the model name if showing the pinned provider truncates the label.
      if (labelEl.clientWidth > 0 && labelEl.scrollWidth > labelEl.clientWidth + 1) {
        badge.hidden = true;
      }
    };
    if (typeof ports.window.requestAnimationFrame === 'function') {
      badgeMeasureRaf = ports.window.requestAnimationFrame(measure);
    } else {
      measure();
    }
  }

  function resetRenderedState(): void {
    providers.close();
    setHighlightedRow(null);
    generation++;
    selectionKey = null;
    views = [];
    rowViewByElement = new WeakMap();
    deferredFolds = [];
    filter = createModelPickerFilter();
    filterEmptyEl = null;
    failureRendered = false;
  }

  function applyCurrentFilter(query = search?.value || ''): number {
    if (scope.signal.aborted) return 0;
    if (isDeferredClosed() && dirty) return 0;
    const filtering = Boolean(String(query || '').trim()) || activeFilter !== 'all';
    if (filtering && deferredFolds.length > 0) {
      const pending = deferredFolds;
      deferredFolds = [];
      for (const materialize of pending) materialize();
    }
    const visits = filter.apply(query, activeFilter);
    updateFilterEmptyBanner();
    updateSearchChrome();
    if (providers.isOpen()) {
      const chip = providers.openChip();
      const row = chip?.closest<HTMLElement>('.preset-dropdown-item');
      if (!row || !isElementVisible(row)) providers.close();
    }
    return visits;
  }

  function syncControlsBar(visibleCount: number): void {
    ensureSearchChrome();
    const searchWrap = document.getElementById('presetDropdownSearch');
    if (!searchWrap || !searchWrap.parentElement) return;
    if (visibleCount <= 0) {
      if (controlsEl) controlsEl.style.display = 'none';
      return;
    }
    if (!controlsEl) {
      const bar = document.createElement('div');
      bar.className = 'ps-dd-controls';
      bar.onclick = event => event.stopPropagation();

      const modeGroup = document.createElement('div');
      modeGroup.className = 'ps-dd-mode-toggle';
      modeGroup.setAttribute('role', 'tablist');
      const modes: ReadonlyArray<{ id: PickerGroupMode; key: string; fallback: string }> = [
        { id: 'by_creator', key: 'modelPicker.groupByCreator', fallback: 'By Creator' },
        { id: 'by_provider', key: 'modelPicker.groupByProvider', fallback: 'By Provider' },
      ];
      for (const m of modes) {
        const btn = document.createElement('button');
        btn.type = 'button';
        btn.className = 'ps-dd-mode-btn';
        btn.dataset.groupMode = m.id;
        btn.setAttribute('role', 'tab');
        btn.textContent = labelText(m.key, m.fallback);
        btn.onclick = event => {
          event.stopPropagation();
          setGroupMode(m.id);
        };
        modeGroup.append(btn);
      }
      modeGroup.onkeydown = event => {
        if (event.key === 'ArrowLeft' || event.key === 'ArrowRight') {
          event.preventDefault();
          event.stopPropagation();
          const next: PickerGroupMode = groupMode === 'by_creator' ? 'by_provider' : 'by_creator';
          setGroupMode(next);
          modeGroup.querySelector<HTMLButtonElement>(`.ps-dd-mode-btn[data-group-mode="${next}"]`)?.focus();
        }
      };

      const pillGroup = document.createElement('div');
      pillGroup.className = 'ps-dd-filter-pills';
      const pills: ReadonlyArray<{ id: PickerQuickFilter; key: string; fallback: string }> = [
        { id: 'all', key: 'modelPicker.filterAll', fallback: 'All' },
        { id: 'direct', key: 'modelPicker.filterDirect', fallback: 'Direct API · Plan' },
        { id: 'free', key: 'modelPicker.filterFree', fallback: 'Free' },
        { id: 'thinking', key: 'modelPicker.filterThinking', fallback: 'Reasoning' },
        { id: 'vision', key: 'modelCapability.vision', fallback: 'Vision' },
      ];
      for (const pill of pills) {
        const btn = document.createElement('button');
        btn.type = 'button';
        btn.className = 'ps-dd-filter-pill';
        btn.dataset.quickFilter = pill.id;
        btn.textContent = labelText(pill.key, pill.fallback);
        btn.onclick = event => {
          event.stopPropagation();
          setQuickFilter(pill.id !== 'all' && activeFilter === pill.id ? 'all' : pill.id);
        };
        pillGroup.append(btn);
      }

      bar.append(modeGroup, pillGroup);
      searchWrap.insertAdjacentElement('afterend', bar);
      controlsEl = bar;
    }
    controlsEl.style.display = '';
    for (const btn of controlsEl.querySelectorAll<HTMLButtonElement>('.ps-dd-mode-btn')) {
      const isActive = btn.dataset.groupMode === groupMode;
      btn.classList.toggle('active', isActive);
      btn.setAttribute('aria-selected', String(isActive));
      btn.tabIndex = isActive ? 0 : -1;
      const key = btn.dataset.groupMode === 'by_provider'
        ? 'modelPicker.groupByProvider' : 'modelPicker.groupByCreator';
      btn.textContent = labelText(key, btn.dataset.groupMode === 'by_provider' ? 'By Provider' : 'By Creator');
    }
    for (const btn of controlsEl.querySelectorAll<HTMLButtonElement>('.ps-dd-filter-pill')) {
      const id = btn.dataset.quickFilter as PickerQuickFilter;
      const isActive = id === activeFilter;
      btn.classList.toggle('active', isActive);
      btn.setAttribute('aria-pressed', String(isActive));
      if (id === 'all') btn.textContent = labelText('modelPicker.filterAll', 'All');
      else if (id === 'direct') btn.textContent = labelText('modelPicker.filterDirect', 'Direct API · Plan');
      else if (id === 'free') btn.textContent = labelText('modelPicker.filterFree', 'Free');
      else if (id === 'thinking') btn.textContent = labelText('modelPicker.filterThinking', 'Reasoning');
      else if (id === 'vision') btn.textContent = labelText('modelCapability.vision', 'Vision');
    }
  }

  function setGroupMode(nextMode: PickerGroupMode): void {
    if (scope.signal.aborted || nextMode === groupMode) return;
    groupMode = nextMode;
    writeStoredGroupMode(ports.window, nextMode);
    if (!catalog) return;
    if (isDeferredClosed()) {
      dirty = true;
      return;
    }
    const savedQuery = search?.value || '';
    populateInternal(catalog, lastOptions, savedQuery);
    if (wrapper?.classList.contains('open')) scheduleReposition();
  }

  function setQuickFilter(nextFilter: PickerQuickFilter): void {
    if (scope.signal.aborted) return;
    activeFilter = nextFilter;
    if (isDeferredClosed()) {
      if (catalog) dirty = true;
      return;
    }
    syncControlsBar(filter.totalCount());
    applyCurrentFilter(search?.value || '');
    if (root) root.scrollTop = 0;
  }

  function syncTriggerChrome(selection: ReturnType<ModelPickerPorts['selection']>): void {
    if (!trigger) return;
    const model = catalog?.find(entry => isCurrentModel(entry, selection));
    const pinnedId = selection.preferredProviderId || '';
    const pinnedOpt = pinnedId ? model?.provider_options?.find(o => o.provider_id === pinnedId) : undefined;
    const providerLabel = pinnedOpt?.provider_name
      || (model?.external_runtime ? model.provider_name : '')
      || '';
    if (model) {
      const declared = model.display_name && model.display_name !== model.model_id ? model.display_name : '';
      const modelLabel = declared || ports.shortName(model.model_id);
      trigger.title = providerLabel ? `${modelLabel} · ${providerLabel}` : modelLabel;
    }
    const labelEl = trigger.querySelector<HTMLElement>('.ps-label');
    const arrowEl = trigger.querySelector<HTMLElement>('.ps-arrow');
    if (pinnedOpt && labelEl && arrowEl) {
      if (!triggerProviderBadge) {
        const badge = document.createElement('span');
        badge.className = 'ps-provider';
        const anchor = trigger.querySelector('#presetEffortBadge') || arrowEl;
        trigger.insertBefore(badge, anchor);
        triggerProviderBadge = badge;
      }
      triggerProviderBadge.textContent = pinnedOpt.provider_name;
      triggerProviderBadge.hidden = false;
      trigger.dataset.providerPinned = 'true';
      scheduleBadgeOverflowCheck(labelEl, triggerProviderBadge);
    } else {
      cancelBadgeMeasure();
      if (triggerProviderBadge) triggerProviderBadge.hidden = true;
      delete trigger.dataset.providerPinned;
    }
  }

  function createRetryButton(
    state: { readonly onRetry: () => void; readonly label?: string },
    version: number,
  ): HTMLButtonElement {
    const retry = document.createElement('button');
    retry.type = 'button';
    retry.className = 'ps-dd-loading';
    retry.dataset.i18n = 'toolbar.retryLoadingModels';
    retry.textContent = state.label ?? ports.text('toolbar.retryLoadingModels');
    retry.addEventListener('click', event => {
      event.stopPropagation();
      if (scope.signal.aborted || version !== failureGeneration) return;
      state.onRetry();
    }, { once: true });
    return retry;
  }

  function appendFailureButton(
    target: ParentNode,
    state: { readonly onRetry: () => void; readonly label?: string },
  ): void {
    target.querySelectorAll('.ps-dd-loading').forEach(row => row.remove());
    target.append(createRetryButton(state, failureGeneration));
    failureRendered = true;
  }

  function refreshOnOpen() {
    const nextCoordinatorMode = Boolean(ports.isCoordinatorConversation?.());
    if (
      catalog
      && (dirty || JSON.stringify(ports.recentIds()) !== recentKey || nextCoordinatorMode !== coordinatorMode)
    ) {
      populateInternal(catalog, lastOptions, '');
    } else if (failureState && !failureRendered && root) {
      if (catalog && failureState.keepCatalog) {
        appendFailureButton(root, failureState);
      } else {
        const searchWrap = document.getElementById('presetDropdownSearch');
        if (searchWrap) searchWrap.style.display = 'none';
        if (controlsEl) controlsEl.style.display = 'none';
        root.replaceChildren(createRetryButton(failureState, failureGeneration));
        failureRendered = true;
      }
    }
    refreshSelection();
  }

  function refreshSelection() {
    if (scope.signal.aborted) return;
    const selection = ports.selection(), key = JSON.stringify(selection);
    if (key === selectionKey) return;
    selectionKey = key;
    for (const view of views) view.refresh(selection);
    syncTriggerChrome(selection);
  }

  function select(model: PickerModel) {
    if (!scope.signal.aborted) {
      ports.select(model);
      refreshSelection();
    }
  }

  const providers = createProviderMenu(ports, select, { getPanel: () => dropdown });
  scope.add(() => providers.close());

  function close() {
    closingInternally = true;
    try {
      wrapper?.classList.remove('open');
      trigger?.setAttribute('aria-expanded', 'false');
      providers.close();
      detachOpenLifecycle();
    } finally {
      closingInternally = false;
    }
  }

  function closeFromKeyboard() {
    close();
    trigger?.focus();
  }

  // Sync cleanup if retained shell code removes `.open` directly (e.g. `_applyModelUI`).
  const Observer = (ports.window as Window & typeof globalThis).MutationObserver;
  const openObserver = wrapper && Observer
    ? new Observer(() => {
      if (closingInternally || scope.signal.aborted) return;
      if (!wrapper.classList.contains('open')) {
        trigger?.setAttribute('aria-expanded', 'false');
        providers.close();
        detachOpenLifecycle();
      }
    })
    : null;
  openObserver?.observe(wrapper!, { attributes: true, attributeFilter: ['class'] });

  scope.add(() => {
    openObserver?.disconnect();
    cancelBadgeMeasure();
    generation++;
    failureState = null;
    failureGeneration++;
    failureRendered = false;
    dirty = false;
    close();
    views = [];
    rowViewByElement = new WeakMap();
    deferredFolds = [];
    catalog = null;
    recentKey = null;
    coordinatorMode = null;
    filter = createModelPickerFilter();
    controlsEl?.remove(); controlsEl = null;
    filterEmptyEl = null;
    searchCountEl?.remove(); searchCountEl = null;
    searchClearBtn?.remove(); searchClearBtn = null;
    triggerProviderBadge?.remove(); triggerProviderBadge = null;
  });

  try {
    scope.listen(document, 'click', event => {
      const target = event.target as Node | null;
      if (!wrapper?.classList.contains('open') || !target) return;
      if (wrapper.contains(target)) return;
      if (document.getElementById('psProviderMenu')?.contains(target)) return;
      close();
    });
    if (dropdown) {
      // Clicking whitespace, section headers or the scrollbar inside the popover must not dismiss it.
      scope.listen(dropdown, 'click', event => event.stopPropagation());
      scope.listen(dropdown, 'pointermove', event => {
        const pointer = event as PointerEvent;
        if (!Number.isFinite(lastPointerX) || !Number.isFinite(lastPointerY)) {
          lastPointerX = pointer.clientX;
          lastPointerY = pointer.clientY;
        } else if (Math.abs(pointer.clientX - lastPointerX) > 1 || Math.abs(pointer.clientY - lastPointerY) > 1) {
          lastPointerX = pointer.clientX;
          lastPointerY = pointer.clientY;
          setInputModality('pointer');
        }
      }, { passive: true });
    }
    scope.listen(document, 'keydown', event => {
      const key = event as KeyboardEvent;
      if (key.key === 'Escape' && !key.defaultPrevented && wrapper?.classList.contains('open')) {
        key.preventDefault();
        closeFromKeyboard();
      }
    });
    if (search) {
      scope.listen(search, 'input', () => {
        const visits = applyCurrentFilter(search.value);
        if (visits > 0 && root) root.scrollTop = 0;
      });
      scope.listen(search, 'click', event => event.stopPropagation());
      scope.listen(search, 'keydown', event => {
        const key = event as KeyboardEvent; key.stopPropagation();
        if (key.key === 'ArrowDown') {
          key.preventDefault();
          const items = visibleFocusables();
          if (items.length) focusIndex(items, 0);
        } else if (key.key === 'ArrowUp') {
          key.preventDefault();
          const items = visibleFocusables();
          if (items.length) focusIndex(items, items.length - 1);
        } else if (key.key === 'Enter') {
          key.preventDefault();
          filter.firstVisible()?.click();
        } else if (key.key === 'Escape') {
          key.preventDefault();
          if (providers.isOpen()) {
            providers.close();
          } else if (search.value || activeFilter !== 'all') {
            search.value = '';
            activeFilter = 'all';
            syncControlsBar(filter.totalCount());
            applyCurrentFilter('');
          } else {
            closeFromKeyboard();
          }
        }
      });
    }
    if (root) {
      scope.listen(root, 'focusin', event => {
        const target = event.target as HTMLElement | null;
        const row = target?.closest<HTMLElement>('.preset-dropdown-item') || null;
        setHighlightedRow(row);
      });
      scope.listen(root, 'focusout', event => {
        const next = (event as FocusEvent).relatedTarget as Node | null;
        if (!next || !root.contains(next)) setHighlightedRow(null);
      });
      scope.listen(root, 'keydown', event => {
        const key = event as KeyboardEvent;
        if (!wrapper?.classList.contains('open')) return;
        const active = document.activeElement as HTMLElement | null;
        const activeRow = active?.closest<HTMLElement>('.preset-dropdown-item') || null;

        if (key.key === 'ArrowRight' && activeRow) {
          const view = rowViewByElement.get(activeRow);
          if (view?.chip && active !== view.chip) {
            key.preventDefault();
            key.stopPropagation();
            providers.open(view.chip, view.model, 'keyboard', view.choose);
            return;
          }
        }
        if (key.key === 'Escape') {
          key.preventDefault();
          key.stopPropagation();
          closeFromKeyboard();
          return;
        }
        const items = visibleFocusables();
        if (!items.length) return;
        const idx = active
          ? (items.indexOf(active) !== -1
            ? items.indexOf(active)
            : (activeRow ? items.indexOf(rowViewByElement.get(activeRow)?.choose as HTMLElement) : -1))
          : -1;
        if (key.key === 'ArrowDown') {
          key.preventDefault();
          key.stopPropagation();
          if (idx === items.length - 1 && isSearchVisible() && search) {
            setHighlightedRow(null);
            search.focus();
            return;
          }
          focusIndex(items, idx + 1);
        } else if (key.key === 'ArrowUp') {
          key.preventDefault();
          key.stopPropagation();
          if (idx <= 0 && isSearchVisible() && search) {
            setHighlightedRow(null);
            search.focus();
            return;
          }
          focusIndex(items, idx > 0 ? idx - 1 : items.length - 1);
        } else if (key.key === 'Home') {
          key.preventDefault();
          key.stopPropagation();
          focusIndex(items, 0);
        } else if (key.key === 'End') {
          key.preventDefault();
          key.stopPropagation();
          focusIndex(items, items.length - 1);
        } else if (key.key === 'Backspace' && isSearchVisible() && search && active !== search) {
          setHighlightedRow(null);
          search.focus();
        } else if (
          key.key.length === 1 && !key.ctrlKey && !key.metaKey && !key.altKey
          && isSearchVisible() && search
        ) {
          setHighlightedRow(null);
          search.focus();
        }
      });
    }
  } catch (error) { scope.destroy(); throw error; }

  function renderEmptyState(target: ParentNode, version: number, loading: boolean) {
    if (loading) {
      const el = document.createElement('div');
      el.className = 'ps-dd-loading';
      el.dataset.i18n = 'toolbar.loadingModels';
      el.textContent = ports.text('toolbar.loadingModels');
      target.append(el);
      return;
    }
    const empty = document.createElement('div');
    empty.className = 'ps-dd-empty';
    const title = document.createElement('div');
    title.className = 'ps-dd-empty-title';
    title.textContent = ports.text('modelPicker.emptyTitle');
    const desc = document.createElement('div');
    desc.className = 'ps-dd-empty-desc';
    desc.textContent = ports.text('modelPicker.emptyDesc');
    const cta = createButton({
      label: ports.text('modelPicker.connectCta'),
      variant: 'primary',
      size: 'sm',
    }, document);
    cta.classList.add('ps-dd-empty-cta');
    cta.onclick = event => {
      event.stopPropagation();
      if (!scope.signal.aborted && version === generation) {
        close();
        ports.openSettings('providers');
      }
    };
    empty.append(title, desc, cta);
    target.append(empty);
  }

  function populateInternal(
    models: PickerModel[],
    options: PopulateModelPickerOptions,
    initialQuery: string,
  ) {
    if (scope.signal.aborted || !root || !Array.isArray(models)) return;

    lastOptions = options;
    const loading = Boolean(options.loading);
    const disabledProviders = options.disabledProviders
      ?? (options.routingDocument ? projectDisabledProviderSummaries(options.routingDocument) : []);
    const disabledByProvider = new Map(disabledProviders.map(item => [item.provider_id, item]));

    catalog = models.slice(); recentKey = JSON.stringify(ports.recentIds());
    coordinatorMode = Boolean(ports.isCoordinatorConversation?.());
    dirty = false;
    resetRenderedState();

    const version = generation;
    const plan = planModelPicker(models, ports, groupMode);
    const frag = document.createDocumentFragment();
    let rowSeq = 0;

    const providerHandlers: RowProviderHandlers = {
      toggle: (chip, value) => {
        if (!scope.signal.aborted && version === generation) providers.toggle(chip, value, 'click');
      },
      hover: (chip, value) => {
        if (!scope.signal.aborted && version === generation && isFineHoverPointer() && !dropdown?.classList.contains('is-keyboard-nav')) {
          providers.open(chip, value, 'hover');
        }
      },
      leave: (chip, event) => {
        if (!scope.signal.aborted && version === generation) providers.handleChipLeave(chip, event);
      },
    };

    const row = (model: PickerModel, section: string, rowOpts: { sub?: boolean; rawId?: boolean; extraSearch?: string } = {}) => {
      const id = `ps-dd-opt-${version}-${rowSeq++}`;
      const before = views.length;
      const searchRow = renderModelRow(
        model,
        section,
        { ...rowOpts, id, groupMode },
        ports,
        filter,
        views,
        value => { if (version === generation) select(value); },
        providerHandlers,
      );
      if (views.length > before) {
        rowViewByElement.set(searchRow.element, views[views.length - 1]);
      }
      return searchRow;
    };

    const label = (
      container: ParentNode,
      name: string,
      section: string,
      meta?: { count?: number; disabledCount?: number },
    ) => {
      const element = document.createElement('div');
      element.className = 'ps-dd-section-label';
      element.setAttribute('role', 'presentation');
      element.dataset.section = section;
      let counter: { element: HTMLElement; total: number } | undefined;
      if (meta && (meta.count !== undefined || meta.disabledCount)) {
        element.classList.add('ps-dd-section-label--rich');
        const title = document.createElement('span');
        title.className = 'ps-dd-section-title';
        title.append(document.createTextNode(name));
        if (meta.count !== undefined) {
          const countEl = document.createElement('span');
          countEl.className = 'ps-dd-section-count';
          countEl.textContent = ` (${meta.count})`;
          title.append(countEl);
          counter = { element: countEl, total: meta.count };
        }
        element.append(title);
        if (meta.disabledCount && meta.disabledCount > 0) {
          const disabledBtn = document.createElement('button');
          disabledBtn.type = 'button';
          disabledBtn.className = 'ps-dd-section-disabled-link';
          disabledBtn.textContent = labelText(
            'modelPicker.providerDisabledCount',
            `+${meta.disabledCount} disabled`,
            { count: meta.disabledCount },
          );
          disabledBtn.onclick = event => {
            event.stopPropagation();
            if (!scope.signal.aborted && version === generation) {
              close();
              ports.openSettings('providers');
            }
          };
          element.append(disabledBtn);
        }
      } else {
        element.textContent = name;
      }
      container.append(element);
      filter.addLabel(section, element, counter);
    };

    const appendGroup = (build: (groupEl: HTMLElement) => void) => {
      const groupEl = document.createElement('div');
      groupEl.className = 'ps-dd-group';
      groupEl.setAttribute('role', 'group');
      build(groupEl);
      frag.append(groupEl);
    };

    if (!models.length || !plan.visible.length) {
      renderEmptyState(frag, version, loading);
    }
    // A CLI runtime the resident engine predates is disabled row-by-row;
    // one banner with the fix beats N identical dead rows.
    if (models.some(model => model.external_runtime && model.availability === 'no_route')) {
      const banner = document.createElement('div'); banner.className = 'ps-dd-hint ps-dd-banner';
      const text = document.createElement('span');
      text.textContent = ports.text('modelPicker.runtimeOutdated');
      const update = createButton({ label: ports.text('modelPicker.runtimeUpdateAction'), variant: 'primary', size: 'sm', wrap: true }, document);
      update.onclick = event => {
        event.stopPropagation();
        if (!scope.signal.aborted && version === generation) { close(); ports.restartRuntime?.(); }
      };
      banner.append(text, update); frag.append(banner);
    }
    if (coordinatorMode && models.some(isExternalCliOnlyModel)) {
      const banner = document.createElement('div'); banner.className = 'ps-dd-hint ps-dd-banner';
      const rawNotice = ports.text('modelPicker.coordinatorCliNotice');
      banner.textContent = rawNotice && rawNotice !== 'modelPicker.coordinatorCliNotice'
        ? rawNotice
        : 'Local CLI models (OpenCode / Antigravity) cannot run in Coordinator conversations; pick a native model.';
      frag.append(banner);
    }
    if (plan.recents.length && groupMode === 'by_creator') {
      const recentSection = JSON.stringify(['recent']);
      appendGroup(groupEl => {
        label(groupEl, ports.text('toolbar.recentModels'), recentSection, { count: plan.recents.length });
        for (const model of plan.recents) groupEl.append(row(model, recentSection).element);
      });
    }
    const deferFold: DeferredFoldHost = {
      isCurrent: () => !scope.signal.aborted && version === generation,
      register: materialize => { deferredFolds.push(materialize); },
    };
    for (const group of plan.groups) {
      appendGroup(groupEl => {
        if (plan.groups.length > 1 || groupMode === 'by_provider') {
          const provDisabled = group.providerId ? disabledByProvider.get(group.providerId)?.disabled_count : undefined;
          label(
            groupEl,
            group.name,
            group.key,
            { count: group.models.length, disabledCount: groupMode === 'by_provider' ? provDisabled : undefined },
          );
        }
        for (const unit of group.units) renderModelUnit(unit, group.key, groupEl, ports, filter, row, deferFold);
      });
    }

    if (plan.visible.length > 0) {
      const emptyFilter = document.createElement('div');
      emptyFilter.className = 'ps-dd-filter-empty';
      emptyFilter.style.display = 'none';
      const msg = document.createElement('span');
      msg.textContent = labelText('modelPicker.filterEmpty', 'No models match the active filter');
      const reset = createButton({
        label: labelText('modelPicker.filterReset', 'Show all'),
        variant: 'secondary',
        size: 'sm',
      }, document);
      reset.classList.add('ps-dd-filter-reset');
      reset.onclick = event => {
        event.stopPropagation();
        if (search) search.value = '';
        activeFilter = 'all';
        syncControlsBar(plan.visible.length);
        applyCurrentFilter('');
        search?.focus();
      };
      emptyFilter.append(msg, reset);
      frag.append(emptyFilter);
      filterEmptyEl = emptyFilter;
    }

    if (plan.visible.length > 0) {
      const hint = createMenuItem({ id: 'settings', label: '' }, document);
      setInlineBoldContent(hint, ports.text('msg.tooManyModels'), document);
      hint.classList.add('ps-dd-hint'); hint.removeAttribute('role'); hint.tabIndex = 0;
      hint.onclick = event => {
        event.stopPropagation();
        if (!scope.signal.aborted && version === generation) { close(); ports.openSettings('selection'); }
      };
      frag.append(hint);
    }
    if (disabledProviders.length > 0) {
      const totalDisabled = disabledProviders.reduce((sum, item) => sum + item.disabled_count, 0);
      const top = disabledProviders[0];
      const notice = document.createElement('button');
      notice.type = 'button';
      notice.className = 'ps-dd-disabled-notice';
      notice.textContent = disabledProviders.length === 1
        ? labelText(
          'modelPicker.disabledOfferingsSummary',
          `${top.provider_name} has ${top.disabled_count} disabled authorized models → Enable`,
          { provider: top.provider_name, count: top.disabled_count },
        )
        : labelText(
          'modelPicker.disabledOfferingsMulti',
          `${totalDisabled} disabled authorized models across ${disabledProviders.length} providers (${top.provider_name}, …) → Enable`,
          { provider: top.provider_name, providers: disabledProviders.length, count: totalDisabled },
        );
      notice.onclick = event => {
        event.stopPropagation();
        if (!scope.signal.aborted && version === generation) {
          close();
          ports.openSettings('providers');
        }
      };
      frag.append(notice);
    }

    if (failureState) appendFailureButton(frag, failureState);
    root.replaceChildren(frag);

    // Principle 5: no magic >10 threshold — show search, mode toggle, filter pills & settings link whenever models exist.
    const searchWrap = document.getElementById('presetDropdownSearch');
    if (searchWrap) searchWrap.style.display = plan.visible.length > 0 ? '' : 'none';
    if (search) search.value = initialQuery;
    syncControlsBar(plan.visible.length);
    applyCurrentFilter(initialQuery);
    refreshSelection();
  }

  function showFailure(options: ModelPickerFailureOptions) {
    if (scope.signal.aborted || !root) return;
    const keepCatalog = Boolean(options.keepCatalog && catalog !== null);
    failureState = { keepCatalog, onRetry: options.onRetry, label: options.label };
    failureGeneration++;
    failureRendered = false;
    if (!keepCatalog) {
      catalog = null;
      lastOptions = {};
      dirty = false;
      recentKey = null;
      coordinatorMode = null;
      resetRenderedState();
      if (root.hasChildNodes()) root.replaceChildren();
      const searchWrap = document.getElementById('presetDropdownSearch');
      if (searchWrap) searchWrap.style.display = 'none';
      if (controlsEl) controlsEl.style.display = 'none';
      refreshSelection();
      if (!isDeferredClosed()) {
        root.replaceChildren(createRetryButton(failureState, failureGeneration));
        failureRendered = true;
        if (wrapper?.classList.contains('open')) scheduleReposition();
      }
      return;
    }
    if (isDeferredClosed()) {
      root.querySelectorAll('.ps-dd-loading').forEach(row => row.remove());
      return;
    }
    if (dirty && catalog) {
      populateInternal(catalog, lastOptions, search?.value || '');
    } else {
      appendFailureButton(root, failureState);
    }
    if (wrapper?.classList.contains('open')) scheduleReposition();
  }

  function populate(models: PickerModel[], options: PopulateModelPickerOptions = {}) {
    if (scope.signal.aborted || !root || !Array.isArray(models)) return;
    failureState = null;
    failureGeneration++;
    failureRendered = false;
    if (isDeferredClosed()) {
      catalog = models.slice();
      lastOptions = options;
      dirty = true;
      recentKey = null;
      coordinatorMode = null;
      resetRenderedState();
      if (root.hasChildNodes()) root.replaceChildren();
      const searchWrap = document.getElementById('presetDropdownSearch');
      if (searchWrap) searchWrap.style.display = 'none';
      if (controlsEl) controlsEl.style.display = 'none';
      refreshSelection();
      return;
    }
    populateInternal(models, options, '');
  }

  return {
    populate,
    showFailure,
    refreshSelection,
    filter: (query: string) => applyCurrentFilter(query),
    groupMode: () => groupMode,
    setGroupMode,
    setQuickFilter,
    closeProvider: () => providers.close(),
    close,
    toggle(event: Event) {
      event.stopPropagation();
      if (scope.signal.aborted || !wrapper) return;
      if (wrapper.classList.contains('open')) {
        close();
      } else {
        refreshOnOpen();
        wrapper.classList.add('open');
        trigger?.setAttribute('aria-expanded', 'true');
        attachOpenLifecycle();
        scrollActiveRowIntoView();
        focusOnOpen();
      }
    },
    destroy() { scope.destroy(); },
  };
}
