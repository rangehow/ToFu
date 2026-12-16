/** Composer model-picker composition. One DOM scope, render-local indices and provider popup; actions delegate to existing model/persistence authority. */
import type { ModelRoutingDocument } from '../../api/api-v1-model-routing.generated';
import { createLifecycleScope } from '../../lifecycle';
import { createButton, createMenuItem } from '../../ui';
import { projectDisabledProviderSummaries } from './catalog';
import { createModelPickerFilter } from './filter';
import { planModelPicker } from './plan';
import { createProviderMenu } from './provider-menu';
import { renderModelRow, type ModelRowView } from './row';
import { renderModelUnit } from './unit';
import {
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
} from './catalog';
export type {
  ChannelKind,
  DisabledProviderSummary,
  ExternalRuntimeCatalogEntry,
  ExternalRuntimeSelection,
  ModelPickerPorts,
  PickerGroupMode,
  PickerModel,
  PickerQuickFilter,
  PickerSelection,
  ServiceTier,
} from './types';

export interface PopulateModelPickerOptions {
  readonly loading?: boolean;
  readonly routingDocument?: ModelRoutingDocument | null;
  readonly disabledProviders?: readonly DisabledProviderSummary[];
}

const GROUP_MODE_STORAGE_KEY = 'tofu_model_picker_group_mode';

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

export function createModelPicker(ports: ModelPickerPorts) {
  const document = ports.document, scope = createLifecycleScope(ports.window);
  const wrapper = document.getElementById('presetWrapper');
  const trigger = document.getElementById('presetToggle');
  const root = ports.list;
  const search = document.getElementById('presetDropdownSearchInput') as HTMLInputElement | null;
  let filter = createModelPickerFilter(), views: ModelRowView[] = [], generation = 0, selectionKey: string | null = null;

  let catalog: PickerModel[] | null = null, recentKey: string | null = null, coordinatorMode: boolean | null = null;
  let lastOptions: PopulateModelPickerOptions = {};
  let groupMode: PickerGroupMode = readStoredGroupMode(ports.window);
  let activeFilter: PickerQuickFilter = 'all';
  let controlsEl: HTMLElement | null = null;
  let filterEmptyEl: HTMLElement | null = null;

  const labelText = (key: string, fallback: string, params?: Record<string, unknown>): string => {
    const value = ports.text(key, params);
    return value && value !== key ? value : fallback;
  };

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
      root.querySelectorAll<HTMLElement>('.ps-dd-model-choice:not(:disabled), .ps-dd-hint, .ps-dd-empty button'),
    );
    return candidates.filter((el) => isElementVisible(el));
  }

  function focusIndex(list: HTMLElement[], idx: number): void {
    if (!list.length) return;
    const bounded = (idx + list.length) % list.length;
    const target = list[bounded];
    target?.focus();
    target?.scrollIntoView?.({ block: 'nearest' });
  }

  function focusOnOpen(): void {
    if (isSearchVisible() && search) {
      search.focus();
      return;
    }
    const items = visibleFocusables();
    items[0]?.focus();
  }

  function updateFilterEmptyBanner(): void {
    if (!filterEmptyEl) return;
    const isEmpty = filter.totalCount() > 0 && filter.visibleCount() === 0;
    filterEmptyEl.style.display = isEmpty ? '' : 'none';
  }

  function applyCurrentFilter(query = search?.value || ''): number {
    if (scope.signal.aborted) return 0;
    const visits = filter.apply(query, activeFilter);
    updateFilterEmptyBanner();
    return visits;
  }

  function syncControlsBar(visibleCount: number): void {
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

      const pillGroup = document.createElement('div');
      pillGroup.className = 'ps-dd-filter-pills';
      const pills: ReadonlyArray<{ id: PickerQuickFilter; key: string; fallback: string }> = [
        { id: 'all', key: 'modelPicker.filterAll', fallback: 'All' },
        { id: 'direct', key: 'modelPicker.filterDirect', fallback: 'Direct API · Plan' },
        { id: 'free', key: 'modelPicker.filterFree', fallback: 'Free' },
        { id: 'thinking', key: 'modelPicker.filterThinking', fallback: 'Reasoning' },
      ];
      for (const pill of pills) {
        const btn = document.createElement('button');
        btn.type = 'button';
        btn.className = 'ps-dd-filter-pill';
        btn.dataset.quickFilter = pill.id;
        btn.textContent = labelText(pill.key, pill.fallback);
        btn.onclick = event => {
          event.stopPropagation();
          setQuickFilter(pill.id);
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
    }
  }

  function setGroupMode(nextMode: PickerGroupMode): void {
    if (scope.signal.aborted || nextMode === groupMode) return;
    const savedQuery = search?.value || '';
    groupMode = nextMode;
    writeStoredGroupMode(ports.window, nextMode);
    if (catalog) {
      populate(catalog, lastOptions);
      if (savedQuery && search) {
        search.value = savedQuery;
        applyCurrentFilter(savedQuery);
      }
    }
  }

  function setQuickFilter(nextFilter: PickerQuickFilter): void {
    if (scope.signal.aborted) return;
    activeFilter = nextFilter;
    syncControlsBar(filter.totalCount());
    applyCurrentFilter(search?.value || '');
  }

  function refreshOnOpen() {
    const nextCoordinatorMode = Boolean(ports.isCoordinatorConversation?.());
    if (catalog && (JSON.stringify(ports.recentIds()) !== recentKey || nextCoordinatorMode !== coordinatorMode)) {
      populate(catalog, lastOptions);
    }
    refreshSelection();
  }
  function refreshSelection() {
    if (scope.signal.aborted) return;
    const selection = ports.selection(), key = JSON.stringify(selection);
    if (key === selectionKey) return;
    selectionKey = key; for (const view of views) view.refresh(selection);
  }
  function select(model: PickerModel) { if (!scope.signal.aborted) { ports.select(model); refreshSelection(); } }
  const providers = createProviderMenu(ports, select); scope.add(providers.close);
  function close() {
    wrapper?.classList.remove('open');
    trigger?.setAttribute('aria-expanded', 'false');
    providers.close();
  }
  function closeFromKeyboard() {
    close();
    trigger?.focus();
  }
  scope.add(() => {
    generation++; close(); views = []; catalog = null; filter = createModelPickerFilter();
    controlsEl?.remove(); controlsEl = null; filterEmptyEl = null;
  });
  try {
    scope.listen(document, 'click', event => { if (wrapper?.classList.contains('open') && !wrapper.contains(event.target as Node)) close(); });
    scope.listen(document, 'keydown', event => {
      const key = event as KeyboardEvent;
      if (key.key === 'Escape' && !key.defaultPrevented && wrapper?.classList.contains('open')) { key.preventDefault(); closeFromKeyboard(); }
    });
    if (search) {
      scope.listen(search, 'input', () => applyCurrentFilter(search.value));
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
          if (search.value || activeFilter !== 'all') {
            search.value = '';
            activeFilter = 'all';
            syncControlsBar(filter.totalCount());
            applyCurrentFilter('');
          } else closeFromKeyboard();
        }
      });
    }
    if (root) {
      scope.listen(root, 'keydown', event => {
        const key = event as KeyboardEvent;
        if (!wrapper?.classList.contains('open')) return;
        const items = visibleFocusables();
        if (!items.length) return;
        const active = document.activeElement as HTMLElement | null;
        const idx = active ? items.indexOf(active) : -1;
        if (key.key === 'ArrowDown') {
          key.preventDefault();
          key.stopPropagation();
          if (idx === items.length - 1 && isSearchVisible() && search) { search.focus(); return; }
          focusIndex(items, idx + 1);
        } else if (key.key === 'ArrowUp') {
          key.preventDefault();
          key.stopPropagation();
          if (idx <= 0 && isSearchVisible() && search) { search.focus(); return; }
          focusIndex(items, idx > 0 ? idx - 1 : items.length - 1);
        } else if (key.key === 'Home') {
          key.preventDefault();
          key.stopPropagation();
          focusIndex(items, 0);
        } else if (key.key === 'End') {
          key.preventDefault();
          key.stopPropagation();
          focusIndex(items, items.length - 1);
        } else if (key.key === 'Escape') {
          key.preventDefault();
          key.stopPropagation();
          closeFromKeyboard();
        } else if (
          key.key.length === 1 && !key.ctrlKey && !key.metaKey && !key.altKey
          && isSearchVisible() && search
        ) {
          search.focus();
        }
      });
    }
  } catch (error) { scope.destroy(); throw error; }

  function renderEmptyState(version: number, loading: boolean) {
    if (!root) return;
    if (loading) {
      const el = document.createElement('div');
      el.className = 'ps-dd-loading';
      el.dataset.i18n = 'toolbar.loadingModels';
      el.textContent = ports.text('toolbar.loadingModels');
      root.append(el);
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
    root.append(empty);
  }

  function populate(models: PickerModel[], options: PopulateModelPickerOptions = {}) {
    if (scope.signal.aborted || !root || !Array.isArray(models)) return;

    lastOptions = options;
    const loading = Boolean(options.loading);
    const disabledProviders = options.disabledProviders
      ?? (options.routingDocument ? projectDisabledProviderSummaries(options.routingDocument) : []);
    const disabledByProvider = new Map(disabledProviders.map(item => [item.provider_id, item]));

    catalog = models.slice(); recentKey = JSON.stringify(ports.recentIds());
    coordinatorMode = Boolean(ports.isCoordinatorConversation?.());
    providers.close(); generation++; selectionKey = null; views = []; filter = createModelPickerFilter(); filterEmptyEl = null; root.replaceChildren();
    const version = generation, plan = planModelPicker(models, ports, groupMode);
    const row = (model: PickerModel, section: string, rowOpts: { sub?: boolean; rawId?: boolean; extraSearch?: string } = {}) =>
      renderModelRow(
        model,
        section,
        { ...rowOpts, groupMode },
        ports,
        filter,
        views,
        value => { if (version === generation) select(value); },
        (chip, value) => { if (!scope.signal.aborted && version === generation) providers.toggle(chip, value); },
      );
    const label = (name: string, section: string, meta?: { count?: number; disabledCount?: number }) => {
      const element = document.createElement('div');
      element.className = 'ps-dd-section-label';
      element.dataset.section = section;
      if (meta && (meta.count !== undefined || meta.disabledCount)) {
        element.classList.add('ps-dd-section-label--rich');
        const title = document.createElement('span');
        title.className = 'ps-dd-section-title';
        title.textContent = meta.count !== undefined ? `${name} (${meta.count})` : name;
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
      root.append(element);
      filter.addLabel(section, element);
    };
    if (!models.length || !plan.visible.length) {
      renderEmptyState(version, loading);
    }
    // A CLI runtime the resident engine predates is disabled row-by-row;
    // one banner with the fix beats N identical dead rows.
    if (models.some(model => model.external_runtime && model.availability === 'no_route')) {
      const banner = document.createElement('div'); banner.className = 'ps-dd-hint';
      const text = document.createElement('span');
      text.textContent = ports.text('modelPicker.runtimeOutdated');
      const update = createButton({ label: ports.text('modelPicker.runtimeUpdateAction'), variant: 'primary', size: 'sm', wrap: true }, document);
      update.onclick = event => {
        event.stopPropagation();
        if (!scope.signal.aborted && version === generation) { close(); ports.restartRuntime?.(); }
      };
      banner.append(text, update); root.append(banner);
    }
    if (coordinatorMode && models.some(isExternalCliOnlyModel)) {
      const banner = document.createElement('div'); banner.className = 'ps-dd-hint';
      const rawNotice = ports.text('modelPicker.coordinatorCliNotice');
      banner.textContent = rawNotice && rawNotice !== 'modelPicker.coordinatorCliNotice'
        ? rawNotice
        : 'Local CLI models (OpenCode / Antigravity) cannot run in Coordinator conversations; pick a native model.';
      root.append(banner);
    }
    if (plan.recents.length && groupMode === 'by_creator') {
      label(ports.text('toolbar.recentModels'), JSON.stringify(['recent']));
      for (const model of plan.recents) root.append(row(model, JSON.stringify(['recent'])).element);
    }
    for (const group of plan.groups) {
      if (plan.groups.length > 1 || groupMode === 'by_provider') {
        const provDisabled = group.providerId ? disabledByProvider.get(group.providerId)?.disabled_count : undefined;
        label(
          group.name,
          group.key,
          groupMode === 'by_provider'
            ? { count: group.models.length, disabledCount: provDisabled }
            : undefined,
        );
      }
      for (const unit of group.units) renderModelUnit(unit, group.key, root, ports, filter, row);
    }

    if (plan.visible.length > 0) {
      const emptyFilter = document.createElement('div');
      emptyFilter.className = 'ps-dd-filter-empty';
      emptyFilter.style.display = 'none';
      const msg = document.createElement('span');
      msg.textContent = labelText('modelPicker.filterEmpty', 'No models match the active filter');
      const reset = createButton({
        label: labelText('modelPicker.filterReset', 'Show all'),
        variant: 'ghost',
        size: 'sm',
      }, document);
      reset.classList.add('ps-dd-filter-reset');
      reset.onclick = event => {
        event.stopPropagation();
        if (search) search.value = '';
        activeFilter = 'all';
        syncControlsBar(plan.visible.length);
        applyCurrentFilter('');
      };
      emptyFilter.append(msg, reset);
      root.append(emptyFilter);
      filterEmptyEl = emptyFilter;
    }

    // Principle 5: no magic >10 threshold — show search, mode toggle, filter pills & settings link whenever models exist.
    const searchWrap = document.getElementById('presetDropdownSearch');
    if (searchWrap) searchWrap.style.display = plan.visible.length > 0 ? '' : 'none';
    if (search) search.value = '';
    syncControlsBar(plan.visible.length);
    applyCurrentFilter(''); refreshSelection();
    if (plan.visible.length > 0) {
      const hint = createMenuItem({ id: 'settings', label: '' }, document);
      setInlineBoldContent(hint, ports.text('msg.tooManyModels'), document);
      hint.classList.add('ps-dd-hint'); hint.removeAttribute('role'); hint.tabIndex = 0;
      hint.onclick = event => { event.stopPropagation(); if (!scope.signal.aborted && version === generation) { close(); ports.openSettings('selection'); } }; root.append(hint);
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
      root.append(notice);
    }
  }
  return {
    populate,
    refreshSelection,
    filter: (query: string) => applyCurrentFilter(query),
    groupMode: () => groupMode,
    setGroupMode,
    setQuickFilter,
    closeProvider: providers.close,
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
        focusOnOpen();
      }
    },
    destroy() { scope.destroy(); },
  };
}
