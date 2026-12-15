/** Composer model-picker composition. One DOM scope, render-local indices and provider popup; actions delegate to existing model/persistence authority. */
import { createLifecycleScope } from '../../lifecycle';
import { createButton, createMenuItem } from '../../ui';
import { createModelPickerFilter } from './filter';
import { planModelPicker } from './plan';
import { createProviderMenu } from './provider-menu';
import { renderModelRow, type ModelRowView } from './row';
import { renderModelUnit } from './unit';
import { isExternalCliOnlyModel, type ModelPickerPorts, type PickerModel } from './types';
export { projectExternalRuntimeCatalog, projectModelPickerCatalog } from './catalog';
export type {
  ExternalRuntimeCatalogEntry, ExternalRuntimeSelection,
  ModelPickerPorts, PickerModel, PickerSelection,
} from './types';

export interface PopulateModelPickerOptions {
  readonly loading?: boolean;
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
  let lastLoading = false;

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

  function refreshOnOpen() {
    const nextCoordinatorMode = Boolean(ports.isCoordinatorConversation?.());
    if (catalog && (JSON.stringify(ports.recentIds()) !== recentKey || nextCoordinatorMode !== coordinatorMode)) {
      populate(catalog, { loading: lastLoading });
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
  scope.add(() => { generation++; close(); views = []; catalog = null; filter = createModelPickerFilter(); });
  try {
    scope.listen(document, 'click', event => { if (wrapper?.classList.contains('open') && !wrapper.contains(event.target as Node)) close(); });
    scope.listen(document, 'keydown', event => {
      const key = event as KeyboardEvent;
      if (key.key === 'Escape' && !key.defaultPrevented && wrapper?.classList.contains('open')) { key.preventDefault(); closeFromKeyboard(); }
    });
    if (search) {
      scope.listen(search, 'input', () => filter.apply(search.value));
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
          if (search.value) { search.value = ''; filter.apply(''); } else closeFromKeyboard();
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

    lastLoading = Boolean(options.loading);
    catalog = models.slice(); recentKey = JSON.stringify(ports.recentIds());
    coordinatorMode = Boolean(ports.isCoordinatorConversation?.());
    providers.close(); generation++; selectionKey = null; views = []; filter = createModelPickerFilter(); root.replaceChildren();
    const version = generation, plan = planModelPicker(models, ports);
    const row = (model: PickerModel, section: string, rowOpts = {}) => renderModelRow(model, section, rowOpts, ports, filter, views,
      value => { if (version === generation) select(value); }, (chip, value) => { if (!scope.signal.aborted && version === generation) providers.toggle(chip, value); });
    const label = (name: string, section: string) => {
      const element = document.createElement('div'); element.className = 'ps-dd-section-label'; element.dataset.section = section;
      element.textContent = name; root.append(element); filter.addLabel(section, element);
    };
    if (!models.length || !plan.visible.length) {
      renderEmptyState(version, lastLoading);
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
    if (plan.recents.length) { label(ports.text('toolbar.recentModels'), JSON.stringify(['recent'])); for (const model of plan.recents) root.append(row(model, JSON.stringify(['recent'])).element); }
    for (const group of plan.groups) {
      if (plan.groups.length > 1) label(group.name, group.key);
      for (const unit of group.units) renderModelUnit(unit, group.key, root, ports, filter, row);
    }
    // Principle 5: no magic >10 threshold — show search & settings link whenever models exist.
    const searchWrap = document.getElementById('presetDropdownSearch');
    if (searchWrap) searchWrap.style.display = plan.visible.length > 0 ? '' : 'none';
    if (search) search.value = '';
    filter.apply(''); refreshSelection();
    if (plan.visible.length > 0) {
      const hint = createMenuItem({ id: 'settings', label: '' }, document);
      setInlineBoldContent(hint, ports.text('msg.tooManyModels'), document);
      hint.classList.add('ps-dd-hint'); hint.removeAttribute('role'); hint.tabIndex = 0;
      hint.onclick = event => { event.stopPropagation(); if (!scope.signal.aborted && version === generation) { close(); ports.openSettings('selection'); } }; root.append(hint);
    }
  }
  return { populate, refreshSelection, filter: (query: string) => scope.signal.aborted ? 0 : filter.apply(query),
    closeProvider: providers.close, close,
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
    destroy() { scope.destroy(); } };
}
