// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import {
  createModelPicker,
  type ModelPickerFailureOptions,
  type PopulateModelPickerOptions,
} from './index';
import {
  createLazyModelPicker,
  type ModelPickerController,
  type ModelPickerModule,
} from './lazy';
import type { ModelPickerPorts, PickerModel } from './types';

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

async function flushMicrotasks(): Promise<void> {
  for (let i = 0; i < 6; i += 1) {
    await Promise.resolve();
  }
}

function createFixture() {
  document.body.innerHTML = `
    <div id="presetWrapper">
      <button id="presetToggle" aria-expanded="false">
        <span class="ps-label">Model</span>
        <span class="ps-arrow"></span>
      </button>
      <div id="presetDropdown">
        <div id="presetDropdownSearch" style="display:none"><input id="presetDropdownSearchInput" /></div>
        <div id="presetDropdownList"></div>
      </div>
    </div>
  `;
  const wrapper = document.getElementById('presetWrapper') as HTMLElement;
  const trigger = document.getElementById('presetToggle') as HTMLButtonElement;
  const list = document.getElementById('presetDropdownList') as HTMLElement;
  const ports: ModelPickerPorts = {
    window,
    document,
    list,
    selection: () => ({ modelId: 'm-1', preferredProviderId: '', modelRef: null, externalRuntime: null }),
    hiddenModels: () => new Set(),
    isChatModel: () => true,
    groupKey: model => model.creator_id || 'other',
    groupLabel: (_key, model) => model.creator_name || 'Other',
    recentIds: () => [],
    shortName: id => id,
    brand: () => 'generic',
    icon: () => '',
    text: key => key,
    select: () => {},
    openSettings: () => {},
  };
  return { wrapper, trigger, list, ports };
}

function createMockController(wrapper: HTMLElement) {
  const calls: string[] = [];
  let mode: 'by_creator' | 'by_provider' = 'by_creator';
  const populate = vi.fn((models: PickerModel[], options?: PopulateModelPickerOptions) => {
    calls.push(`populate:${models.map(m => m.model_id).join(',')}:${Boolean(options?.loading)}`);
  });
  const showFailure = vi.fn((options: ModelPickerFailureOptions) => {
    calls.push(`showFailure:${Boolean(options.keepCatalog)}:${options.label ?? ''}`);
  });
  const refreshSelection = vi.fn(() => { calls.push('refreshSelection'); });
  const filter = vi.fn((_query: string) => 1);
  const setGroupMode = vi.fn((next: 'by_creator' | 'by_provider') => {
    mode = next;
    calls.push(`setGroupMode:${next}`);
  });
  const setQuickFilter = vi.fn((next: string) => { calls.push(`setQuickFilter:${next}`); });
  const closeProvider = vi.fn(() => { calls.push('closeProvider'); });
  const close = vi.fn(() => {
    wrapper.classList.remove('open');
    calls.push('close');
  });
  const toggle = vi.fn((event: Event) => {
    event.stopPropagation();
    wrapper.classList.toggle('open');
    calls.push(`toggle:${wrapper.classList.contains('open') ? 'open' : 'closed'}`);
  });
  const destroy = vi.fn(() => {
    wrapper.classList.remove('open');
    calls.push('destroy');
  });
  const controller: ModelPickerController = {
    populate,
    showFailure,
    refreshSelection,
    filter,
    groupMode: () => mode,
    setGroupMode,
    setQuickFilter,
    closeProvider,
    close,
    toggle,
    destroy,
  };
  return {
    controller,
    calls,
    populate,
    showFailure,
    refreshSelection,
    filter,
    setGroupMode,
    setQuickFilter,
    closeProvider,
    close,
    toggle,
    destroy,
  };
}

describe('createLazyModelPicker', () => {
  beforeEach(() => {
    document.body.innerHTML = '';
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('keeps state updates, isOpen(), close(), and refresh() synchronous and safe before load', () => {
    const { ports, list } = createFixture();
    const loader = vi.fn<() => Promise<ModelPickerModule>>();
    const picker = createLazyModelPicker(ports, loader);

    expect(picker.isOpen()).toBe(false);
    expect(picker.groupMode()).toBe('by_creator');
    expect(picker.filter('abc')).toBe(0);

    picker.populate([{ model_id: 'm-1' }], { loading: false });
    picker.refreshSelection();
    picker.refresh();
    picker.closeProvider();
    picker.close();

    expect(loader).not.toHaveBeenCalled();
    expect(list.childElementCount).toBe(0);
    expect(picker.isOpen()).toBe(false);
  });

  it('calls stopPropagation synchronously and replays buffered populate + keepCatalog failure on first toggle', async () => {
    const { ports, wrapper } = createFixture();
    const mock = createMockController(wrapper);
    const gate = deferred<ModelPickerModule>();
    const loader = vi.fn(() => gate.promise);
    const picker = createLazyModelPicker(ports, loader);

    const initialModels: PickerModel[] = [{ model_id: 'stale' }];
    const latestModels: PickerModel[] = [{ model_id: 'm-1' }];
    const onRetry = vi.fn();
    picker.populate(initialModels, { loading: true });
    picker.populate(latestModels, { loading: false });
    // Mutating caller array after populate must not alter the buffered snapshot.
    latestModels.push({ model_id: 'mutated' });
    picker.showFailure({ keepCatalog: true, label: 'Retry', onRetry });
    picker.refresh();

    const event = new MouseEvent('click', { bubbles: true });
    const stopSpy = vi.spyOn(event, 'stopPropagation');
    picker.toggle(event);

    expect(stopSpy).toHaveBeenCalledTimes(1);
    expect(loader).toHaveBeenCalledTimes(1);
    expect(picker.isOpen()).toBe(false);

    gate.resolve({ createModelPicker: () => mock.controller });
    await flushMicrotasks();

    expect(mock.calls).toEqual([
      'populate:m-1:false',
      'showFailure:true:Retry',
      'refreshSelection',
      'toggle:open',
    ]);
    expect(picker.isOpen()).toBe(true);

    picker.close();
    expect(picker.isOpen()).toBe(false);
    expect(mock.close).toHaveBeenCalledTimes(1);
  });

  it('drops buffered catalog on showFailure({ keepCatalog: false }) and clears failure on later populate', async () => {
    const { ports, wrapper } = createFixture();

    const mockRevoked = createMockController(wrapper);
    const revokedPicker = createLazyModelPicker(ports, async () => ({
      createModelPicker: () => mockRevoked.controller,
    }));
    revokedPicker.populate([{ model_id: 'secret' }]);
    revokedPicker.showFailure({ keepCatalog: false, label: 'Auth failed', onRetry: () => {} });
    revokedPicker.toggle(new MouseEvent('click'));
    await flushMicrotasks();
    expect(mockRevoked.populate).not.toHaveBeenCalled();
    expect(mockRevoked.showFailure).toHaveBeenCalledTimes(1);
    revokedPicker.destroy();

    const mockRecovered = createMockController(wrapper);
    const recoveredPicker = createLazyModelPicker(ports, async () => ({
      createModelPicker: () => mockRecovered.controller,
    }));
    recoveredPicker.showFailure({ keepCatalog: false, label: 'Temporary error', onRetry: () => {} });
    recoveredPicker.populate([{ model_id: 'fresh' }]);
    recoveredPicker.toggle(new MouseEvent('click'));
    await flushMicrotasks();
    expect(mockRecovered.showFailure).not.toHaveBeenCalled();
    expect(mockRecovered.calls).toEqual(['populate:fresh:false', 'toggle:open']);
    recoveredPicker.destroy();
  });

  it('deduplicates concurrent imports and cancels open when toggled twice while pending', async () => {
    const { ports, wrapper } = createFixture();
    const mock = createMockController(wrapper);
    const gate = deferred<ModelPickerModule>();
    const loader = vi.fn(() => gate.promise);
    const picker = createLazyModelPicker(ports, loader);

    picker.populate([{ model_id: 'm-1' }]);
    picker.toggle(new MouseEvent('click'));
    picker.toggle(new MouseEvent('click'));
    expect(loader).toHaveBeenCalledTimes(1);

    gate.resolve({ createModelPicker: () => mock.controller });
    await flushMicrotasks();

    expect(mock.populate).toHaveBeenCalledTimes(1);
    expect(mock.toggle).not.toHaveBeenCalled();
    expect(picker.isOpen()).toBe(false);

    // Subsequent toggle after cancellation opens synchronously without reloading.
    picker.toggle(new MouseEvent('click'));
    expect(loader).toHaveBeenCalledTimes(1);
    expect(mock.toggle).toHaveBeenCalledTimes(1);
    expect(picker.isOpen()).toBe(true);
  });

  it('cancels opening when close() is called while import is pending', async () => {
    const { ports, wrapper } = createFixture();
    const mock = createMockController(wrapper);
    const gate = deferred<ModelPickerModule>();
    const picker = createLazyModelPicker(ports, () => gate.promise);

    picker.toggle(new MouseEvent('click'));
    picker.close();

    gate.resolve({ createModelPicker: () => mock.controller });
    await flushMicrotasks();

    expect(mock.toggle).not.toHaveBeenCalled();
    expect(picker.isOpen()).toBe(false);
  });

  it('does not instantiate or open when destroy() is called while import is pending', async () => {
    const { ports } = createFixture();
    const gate = deferred<ModelPickerModule>();
    const factory = vi.fn();
    const picker = createLazyModelPicker(ports, () => gate.promise);

    picker.populate([{ model_id: 'm-1' }]);
    picker.toggle(new MouseEvent('click'));
    picker.destroy();

    gate.resolve({ createModelPicker: factory });
    await flushMicrotasks();

    expect(factory).not.toHaveBeenCalled();
    expect(picker.isOpen()).toBe(false);
  });

  it('recovers cleanly from import failure without unhandled rejection and retries on next toggle', async () => {
    const { ports, wrapper } = createFixture();
    const warnSpy = vi.spyOn(console, 'warn').mockImplementation(() => {});
    const mock = createMockController(wrapper);
    let attempt = 0;
    const loader = vi.fn<() => Promise<ModelPickerModule>>(() => {
      attempt += 1;
      if (attempt === 1) return Promise.reject(new Error('network blip'));
      return Promise.resolve({ createModelPicker: () => mock.controller });
    });
    const picker = createLazyModelPicker(ports, loader);
    picker.populate([{ model_id: 'm-1' }]);

    picker.toggle(new MouseEvent('click'));
    await flushMicrotasks();

    expect(loader).toHaveBeenCalledTimes(1);
    expect(warnSpy).toHaveBeenCalledTimes(1);
    expect(picker.isOpen()).toBe(false);

    picker.toggle(new MouseEvent('click'));
    await flushMicrotasks();

    expect(loader).toHaveBeenCalledTimes(2);
    expect(mock.calls).toEqual(['populate:m-1:false', 'toggle:open']);
    expect(picker.isOpen()).toBe(true);
  });

  it('integrates with the real createModelPicker controller on first toggle', async () => {
    const { ports, list } = createFixture();
    const picker = createLazyModelPicker(ports, async () => ({ createModelPicker }));

    picker.populate([
      { model_id: 'm-1', display_name: 'Model One', creator_id: 'c1', creator_name: 'Creator 1' },
    ]);
    expect(list.childElementCount).toBe(0);
    expect(picker.isOpen()).toBe(false);

    picker.toggle(new MouseEvent('click'));
    await flushMicrotasks();

    expect(picker.isOpen()).toBe(true);
    expect(list.querySelectorAll('.preset-dropdown-item')).toHaveLength(1);

    picker.destroy();
    expect(picker.isOpen()).toBe(false);
  });
});
