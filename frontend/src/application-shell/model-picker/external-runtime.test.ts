// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import {
  createModelPicker,
  projectExternalRuntimeCatalog,
  type ExternalRuntimeCatalogEntry,
  type PickerModel,
  type PickerSelection,
} from './index';
import { planModelPicker } from './plan';
import { isCurrentModel } from './types';

describe('external runtime model picker projection', () => {
  const antigravityEntry: ExternalRuntimeCatalogEntry = {
    runtime: 'acp',
    subscription: 'antigravity',
    label: 'Antigravity (CLI)',
    brand: 'antigravity',
    connected: true,
    availability: 'available',
    refreshing: false,
    models: [
      { id: 'gemini-4-neon-high', name: 'Gemini 4 Neon (High)' },
      { id: 'claude-opus-5-5-high', name: 'Claude Opus 5.5 (High)' },
    ],
  };

  it('projects connected external runtimes into chat-eligible picker rows', () => {
    const rows = projectExternalRuntimeCatalog([
      antigravityEntry,
      { ...antigravityEntry, subscription: 'disconnected', connected: false },
    ]);
    expect(rows).toHaveLength(2);
    expect(rows[0]).toMatchObject({
      model_id: 'gemini-4-neon-high',
      display_name: 'Gemini 4 Neon (High)',
      brand: 'antigravity',
      external_runtime: { runtime: 'acp', subscription: 'antigravity' },
      capabilities: ['text', 'thinking'],
    });
    expect(rows[0].routing_v2).toBeFalsy();
  });

  it('keeps the server execution refusal on bound external models', () => {
    const rows = projectExternalRuntimeCatalog([
      { ...antigravityEntry, availability: 'no_route' },
    ]);
    expect(rows).toHaveLength(2);
    expect(rows.every(row => row.availability === 'no_route')).toBe(true);
  });

  it('distinguishes external runtime models from API models sharing an ID', () => {
    const cliRow = projectExternalRuntimeCatalog([antigravityEntry])[0];
    const apiRow: PickerModel = {
      model_id: 'gemini-4-neon-high',
      creator_id: 'google',
      routing_v2: true,
      pending_identity: false,
    };

    const cliSelection: PickerSelection = {
      modelId: 'gemini-4-neon-high',
      preferredProviderId: '',
      modelRef: null,
      externalRuntime: { runtime: 'acp', subscription: 'antigravity' },
    };
    expect(isCurrentModel(cliRow, cliSelection)).toBe(true);
    expect(isCurrentModel(apiRow, cliSelection)).toBe(false);

    const apiSelection: PickerSelection = {
      modelId: 'gemini-4-neon-high',
      preferredProviderId: '',
      modelRef: { creator_id: 'google', model_id: 'gemini-4-neon-high' },
      externalRuntime: null,
    };
    expect(isCurrentModel(cliRow, apiSelection)).toBe(false);
    expect(isCurrentModel(apiRow, apiSelection)).toBe(true);
  });

  it('renders Antigravity group without folding and selects with external_runtime', () => {
    document.body.innerHTML = `
      <div id="presetWrapper">
        <div id="presetDropdownSearch"><input id="presetDropdownSearchInput" /></div>
        <div id="presetDropdownList"></div>
      </div>
    `;
    const list = document.getElementById('presetDropdownList') as HTMLElement;
    const selected: PickerModel[] = [];
    const models = projectExternalRuntimeCatalog([antigravityEntry]);

    const ports = {
      document,
      window,
      list,
      selection: () => ({
        modelId: '',
        preferredProviderId: '',
        modelRef: null,
        externalRuntime: null,
      }),
      hiddenModels: () => new Set<string>(),
      isChatModel: () => true,
      groupKey: (model: PickerModel) => model.external_runtime?.subscription || 'other',
      groupLabel: (_key: string, model: PickerModel) => model.provider_name || 'Antigravity (CLI)',
      fold: vi.fn((groupModels: PickerModel[]) => groupModels.map(m => ({ kind: 'single' as const, face: m, members: [m] }))),
      recentIds: () => [],
      shortName: (id: string) => id,
      brand: (model: PickerModel) => model.brand || 'antigravity',
      icon: () => '<svg></svg>',
      text: (key: string) => key,
      select: (model: PickerModel) => { selected.push(model); },
      openSettings: () => {},
    };

    const plan = planModelPicker(models, ports);
    expect(plan.groups).toHaveLength(1);
    expect(plan.groups[0].name).toBe('Antigravity (CLI)');
    expect(plan.groups[0].units).toHaveLength(2);
    expect(ports.fold).not.toHaveBeenCalled();

    const picker = createModelPicker(ports);
    picker.populate(models);

    const items = list.querySelectorAll<HTMLElement>('.preset-dropdown-item');
    expect(items).toHaveLength(2);
    expect(items[0].querySelector('.ps-dd-provider-chip-label')?.textContent).toBe('Antigravity (CLI)');
    expect(items[0].querySelector('.ps-dd-provider-chip--static')).not.toBeNull();
    expect(items[0].querySelector('button.ps-dd-provider-chip')).toBeNull();
    const visibleItems = () => Array.from(items).filter(el => el.style.display !== 'none');
    picker.filter('antigravity');
    expect(visibleItems()).toHaveLength(2);
    picker.filter('opus');
    expect(visibleItems()).toHaveLength(1);
    expect(visibleItems()[0].dataset.value).toBe('claude-opus-5-5-high');

    items[1].click();
    expect(selected).toHaveLength(1);
    expect(selected[0].model_id).toBe('claude-opus-5-5-high');
    expect(selected[0].external_runtime).toEqual({ runtime: 'acp', subscription: 'antigravity' });

    picker.populate(projectExternalRuntimeCatalog([{ ...antigravityEntry, availability: 'no_route' }]));
    const unavailable = list.querySelector<HTMLElement>('.preset-dropdown-item')!;
    const button = unavailable.querySelector<HTMLButtonElement>('button.ps-dd-model-choice')!;
    expect(button.disabled).toBe(true);
    unavailable.click();
    document.getElementById('presetDropdownSearchInput')!.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
    expect(selected).toHaveLength(1);
    picker.destroy();
  });
});
