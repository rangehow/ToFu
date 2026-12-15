// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import {
  createModelPicker,
  projectExternalRuntimeCatalog,
  projectModelPickerCatalog,
  type ExternalRuntimeCatalogEntry,
  type PickerModel,
  type PickerSelection,
} from './index';
import type { ModelRoutingDocument } from '../../api/api-v1-model-routing.generated';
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

  it('skips external runtimes already reconciled into model-routing v2', () => {
    const covered = new Set(['local_cli:antigravity']);
    expect(projectExternalRuntimeCatalog([antigravityEntry], covered)).toEqual([]);
  });

  it('collapses native HTTP and local_cli offerings under one canonical model with API-first order', () => {
    const doc = {
      contract_version: 'tofu.model-routing/v2',
      creators: [{ creator_id: 'deepseek', name: 'DeepSeek' }, { creator_id: 'meta', name: 'Meta' }],
      models: [
        {
          creator_id: 'deepseek',
          model_id: 'deepseek-v4.1-flash',
          display_name: 'DeepSeek V4.1 Flash',
          capabilities: ['text', 'thinking'],
          context_window: 1_000_000,
          quality_rank: 1,
          registration_state: 'ready',
        },
        {
          creator_id: 'meta',
          model_id: 'muse-ember-1.1',
          display_name: 'Muse Ember 1.1',
          capabilities: ['text'],
          context_window: 128_000,
          quality_rank: 0.5,
          registration_state: 'pending_metadata',
        },
        {
          creator_id: 'meta',
          model_id: 'disabled-model',
          display_name: 'Disabled Model',
          capabilities: ['text'],
          context_window: 128_000,
          quality_rank: 0.5,
          registration_state: 'disabled',
        },
      ],
      providers: [
        { provider_id: 'deepseek_api', name: 'DeepSeek API', scope: 'public' },
        { provider_id: 'local_cli:opencode', name: 'OpenCode (CLI)', scope: 'public', brand: 'opencode' },
      ],
      provider_accesses: [
        { provider_access_id: 'pa_ds', provider_id: 'deepseek_api', enabled: true, quota_policy: {} },
        { provider_access_id: 'pa_oc', provider_id: 'local_cli:opencode', enabled: true, quota_policy: {} },
      ],
      connections: [
        { connection_id: 'c_ds', provider_access_id: 'pa_ds', base_url: 'https://api.deepseek.com/v1', protocol: 'openai', enabled: true, priority: 100, extra_headers: {} },
        { connection_id: 'c_oc', provider_access_id: 'pa_oc', base_url: 'local-cli://opencode', protocol: 'local_cli', external_runtime: { runtime: 'opencode_acp', subscription: 'opencode' }, enabled: true, priority: 100, extra_headers: {} },
      ],
      credentials: [],
      offerings: [
        { offering_id: 'off_ds', provider_access_id: 'pa_ds', identity_state: 'confirmed', model: { creator_id: 'deepseek', model_id: 'deepseek-v4.1-flash' }, enabled: true, capabilities: ['text', 'thinking'], context_window: 1_000_000, priority: 100 },
        { offering_id: 'off_oc_ds', provider_access_id: 'pa_oc', identity_state: 'confirmed', model: { creator_id: 'deepseek', model_id: 'deepseek-v4.1-flash' }, enabled: true, free_tier: true, capabilities: ['text'], context_window: 128_000, priority: 100 },
        { offering_id: 'off_oc_muse', provider_access_id: 'pa_oc', identity_state: 'confirmed', model: { creator_id: 'meta', model_id: 'muse-ember-1.1' }, enabled: true, free_tier: true, capabilities: ['text'], context_window: 128_000, priority: 100 },
        { offering_id: 'off_oc_disabled', provider_access_id: 'pa_oc', identity_state: 'confirmed', model: { creator_id: 'meta', model_id: 'disabled-model' }, enabled: true, capabilities: ['text'], context_window: 128_000, priority: 100 },
      ],
      deployments: [
        { deployment_id: 'd_ds', offering_id: 'off_ds', connection_id: 'c_ds', wire_model_id: 'deepseek-v4.1-flash', identity_confidence: 'high', probe_status: 'passed', priority: 100 },
        { deployment_id: 'd_oc_ds', offering_id: 'off_oc_ds', connection_id: 'c_oc', wire_model_id: 'opencode/deepseek-v4.1-flash-free', free_tier: true, identity_confidence: 'medium', probe_status: 'unprobed', priority: 10 },
        { deployment_id: 'd_oc_muse', offering_id: 'off_oc_muse', connection_id: 'c_oc', wire_model_id: 'opencode/muse-ember-1.1-free', free_tier: true, identity_confidence: 'medium', probe_status: 'unprobed', priority: 10 },
        { deployment_id: 'd_oc_disabled', offering_id: 'off_oc_disabled', connection_id: 'c_oc', wire_model_id: 'opencode/disabled-model', identity_confidence: 'medium', probe_status: 'unprobed', priority: 10 },
      ],
    } as unknown as ModelRoutingDocument;

    const rows = projectModelPickerCatalog(doc, []);
    expect(rows.map(r => r.model_id)).toEqual(['deepseek-v4.1-flash', 'muse-ember-1.1']);
    const ds = rows.find(r => r.model_id === 'deepseek-v4.1-flash')!;
    expect(ds.provider_options?.map(p => p.provider_id)).toEqual(['deepseek_api', 'local_cli:opencode']);
    expect(ds.provider_options?.[1]).toMatchObject({ free_tier: true, is_local_cli: true });
    expect(ds.free_tier).toBe(false);
    expect(ds.unregistered).toBe(false);

    const muse = rows.find(r => r.model_id === 'muse-ember-1.1')!;
    expect(muse.free_tier).toBe(true);
    expect(muse.is_local_cli).toBe(true);
    expect(muse.unregistered).toBe(true);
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

  it('disables local-CLI-only models on Coordinator conversations and re-enables them on standard chats', () => {
    document.body.innerHTML = `
      <div id="presetWrapper">
        <button id="presetToggle" aria-expanded="false"></button>
        <div id="presetDropdownSearch"><input id="presetDropdownSearchInput" /></div>
        <div id="presetDropdownList"></div>
      </div>
    `;
    const list = document.getElementById('presetDropdownList') as HTMLElement;
    const selected: PickerModel[] = [];
    let isCoordinator = true;
    const models: PickerModel[] = [
      ...projectExternalRuntimeCatalog([antigravityEntry]),
      {
        model_id: 'deepseek-v4.1-flash',
        display_name: 'DeepSeek V4.1 Flash',
        creator_id: 'deepseek',
        creator_name: 'DeepSeek',
        routing_v2: true,
        pending_identity: false,
        provider_options: [
          { provider_id: 'deepseek_api', provider_name: 'DeepSeek API', is_local_cli: false },
          { provider_id: 'local_cli:opencode', provider_name: 'OpenCode (CLI)', is_local_cli: true },
        ],
      },
      {
        model_id: 'opencode-free-only',
        display_name: 'OpenCode Free',
        creator_id: 'opencode',
        creator_name: 'OpenCode',
        routing_v2: true,
        pending_identity: false,
        provider_options: [
          { provider_id: 'local_cli:opencode', provider_name: 'OpenCode (CLI)', is_local_cli: true },
        ],
      },
    ];

    const picker = createModelPicker({
      document,
      window,
      list,
      selection: () => ({ modelId: '', preferredProviderId: '', modelRef: null, externalRuntime: null }),
      hiddenModels: () => new Set<string>(),
      isChatModel: () => true,
      groupKey: model => model.external_runtime?.subscription || model.creator_id || 'other',
      groupLabel: (_key, model) => model.provider_name || model.creator_name || 'Models',
      recentIds: () => [],
      shortName: id => id,
      brand: model => model.brand || 'generic',
      icon: () => '<svg></svg>',
      text: key => key,
      select: model => { selected.push(model); },
      openSettings: () => {},
      isCoordinatorConversation: () => isCoordinator,
    });

    picker.populate(models);
    expect(list.querySelector('.ps-dd-hint')?.textContent).toContain('Local CLI');

    const rowFor = (id: string) => list.querySelector<HTMLElement>(`.preset-dropdown-item[data-value="${id}"]`)!;
    const cliRow = rowFor('gemini-4-neon-high');
    const cliOnlyV2Row = rowFor('opencode-free-only');
    const hybridRow = rowFor('deepseek-v4.1-flash');

    expect(cliRow.querySelector<HTMLButtonElement>('button.ps-dd-model-choice')!.disabled).toBe(true);
    expect(cliOnlyV2Row.querySelector<HTMLButtonElement>('button.ps-dd-model-choice')!.disabled).toBe(true);
    expect(hybridRow.querySelector<HTMLButtonElement>('button.ps-dd-model-choice')!.disabled).toBe(false);

    cliRow.click();
    cliOnlyV2Row.click();
    expect(selected).toHaveLength(0);

    // Hybrid model's provider menu still opens, with the local_cli option disabled.
    const chip = hybridRow.querySelector<HTMLButtonElement>('button.ps-dd-provider-chip')!;
    chip.click();
    const menuItems = Array.from(document.querySelectorAll<HTMLButtonElement>('#psProviderMenu .ps-dd-provider-menu-item'));
    const cliMenuItem = menuItems.find(btn => btn.textContent?.includes('OpenCode (CLI)'))!;
    const apiMenuItem = menuItems.find(btn => btn.textContent?.includes('DeepSeek API'))!;
    expect(cliMenuItem.disabled).toBe(true);
    expect(apiMenuItem.disabled).toBe(false);
    cliMenuItem.click();
    expect(selected).toHaveLength(0);
    apiMenuItem.click();
    expect(selected).toHaveLength(1);
    expect(selected[0].provider_id).toBe('deepseek_api');

    // Switching to an ordinary chat and reopening refreshes the picker and unlocks CLI models.
    isCoordinator = false;
    picker.toggle(new MouseEvent('click'));
    expect(rowFor('gemini-4-neon-high').querySelector<HTMLButtonElement>('button.ps-dd-model-choice')!.disabled).toBe(false);
    rowFor('gemini-4-neon-high').click();
    expect(selected).toHaveLength(2);
    expect(selected[1].model_id).toBe('gemini-4-neon-high');
    picker.destroy();
  });

  it('hides non-current no_route models, disables unavailable provider options, and filters non-chat pending models', async () => {
    const { createModelCapabilityTaxonomy } = await import('../../core/model-capability-taxonomy');
    const taxonomy = createModelCapabilityTaxonomy();
    expect(taxonomy.isChatModel({ model_id: 'models/nano-banana-pro-preview', pending_identity: true, capabilities: ['text'] })).toBe(false);
    expect(taxonomy.isChatModel({ model_id: 'omni-moderation-latest', pending_identity: true, capabilities: ['text'] })).toBe(false);
    expect(taxonomy.isChatModel({ model_id: 'gpt-realtime-2.1', pending_identity: true, capabilities: ['text'] })).toBe(false);
    expect(taxonomy.isChatModel({ model_id: 'models/gemini-3.8-live', pending_identity: true, capabilities: ['text'] })).toBe(false);
    expect(taxonomy.isChatModel({ model_id: 'models/aqa', pending_identity: true, capabilities: ['text'] })).toBe(false);
    expect(taxonomy.isChatModel({ model_id: 'wan3.0-video', pending_identity: true, capabilities: ['text'] })).toBe(false);
    expect(taxonomy.isChatModel({ model_id: 'gpt-5.4', pending_identity: true, capabilities: ['text'] })).toBe(true);

    const models: PickerModel[] = [
      { model_id: 'healthy', creator_id: 'openai', creator_name: 'OpenAI', routing_v2: true, availability: 'available', capabilities: ['text'] },
      { model_id: 'dead-other', creator_id: 'openai', creator_name: 'OpenAI', routing_v2: true, availability: 'no_route', capabilities: ['text'] },
      { model_id: 'dead-current', creator_id: 'openai', creator_name: 'OpenAI', routing_v2: true, availability: 'no_route', capabilities: ['text'] },
    ];
    const plan = planModelPicker(models, {
      document,
      window,
      list: document.createElement('div'),
      selection: () => ({
        modelId: 'dead-current',
        preferredProviderId: '',
        modelRef: { creator_id: 'openai', model_id: 'dead-current' },
        externalRuntime: null,
      }),
      hiddenModels: () => new Set<string>(),
      isChatModel: m => taxonomy.isChatModel(m),
      groupKey: m => m.creator_id || 'other',
      groupLabel: (_k, m) => m.creator_name || 'Models',
      recentIds: () => [],
      shortName: id => id,
      brand: () => 'openai',
      icon: () => '',
      text: k => k,
      select: () => {},
      openSettings: () => {},
    });
    expect(plan.visible.map(m => m.model_id)).toEqual(['healthy', 'dead-current']);
  });

  it('distinguishes official, upstream-reported, and unverified models in picker badges', () => {
    const doc = {
      contract_version: 'tofu.model-routing/v2',
      creators: [
        { creator_id: 'openai', name: 'OpenAI' },
        { creator_id: 'nvidia', name: 'NVIDIA' },
      ],
      models: [
        {
          creator_id: 'openai',
          model_id: 'gpt-6.3-astra',
          display_name: 'GPT-6.3 Astra',
          capabilities: ['text', 'vision', 'thinking'],
          context_window: 1_050_000,
          quality_rank: 99,
          registration_state: 'ready',
          metadata_provenance: 'official_catalog',
        },
        {
          creator_id: 'nvidia',
          model_id: 'nemotron-3.5-super-vl',
          display_name: 'Nemotron 3.5 Super VL',
          capabilities: ['text', 'vision'],
          context_window: 1_048_576,
          quality_rank: 1,
          registration_state: 'pending_metadata',
          metadata_provenance: 'upstream_reported',
        },
      ],
      providers: [{ provider_id: 'openrouter', name: 'OpenRouter', scope: 'owner' }],
      provider_accesses: [{ provider_access_id: 'pa_or', provider_id: 'openrouter', enabled: true, quota_policy: {} }],
      connections: [{ connection_id: 'c_or', provider_access_id: 'pa_or', base_url: 'https://openrouter.ai/api/v1', protocol: 'openai', enabled: true, priority: 100, extra_headers: {} }],
      credentials: [],
      offerings: [
        { offering_id: 'off_astra', provider_access_id: 'pa_or', identity_state: 'confirmed', model: { creator_id: 'openai', model_id: 'gpt-6.3-astra' }, enabled: true, capabilities: ['text', 'vision', 'thinking'], context_window: 1_050_000, priority: 100 },
        { offering_id: 'off_nemo', provider_access_id: 'pa_or', identity_state: 'confirmed', model: { creator_id: 'nvidia', model_id: 'nemotron-3.5-super-vl' }, enabled: true, capabilities: ['text', 'vision'], context_window: 1_048_576, metadata_provenance: 'upstream_reported', priority: 100 },
        { offering_id: 'off_bare', provider_access_id: 'pa_or', identity_state: 'pending_identity', pending_model_id: 'custom/day0-bare', enabled: true, capabilities: ['text'], context_window: 128_000, metadata_provenance: 'unverified', priority: 100 },
      ],
      deployments: [
        { deployment_id: 'd1', offering_id: 'off_astra', connection_id: 'c_or', wire_model_id: 'openai/gpt-6.3-astra', identity_confidence: 'high', probe_status: 'passed', priority: 100 },
        { deployment_id: 'd2', offering_id: 'off_nemo', connection_id: 'c_or', wire_model_id: 'nvidia/nemotron-3.5-super-vl', identity_confidence: 'high', probe_status: 'passed', priority: 100 },
        { deployment_id: 'd3', offering_id: 'off_bare', connection_id: 'c_or', wire_model_id: 'custom/day0-bare', identity_confidence: 'low', probe_status: 'unprobed', priority: 100 },
      ],
    } as unknown as ModelRoutingDocument;

    const rows = projectModelPickerCatalog(doc, []);
    document.body.innerHTML = '<div id="presetWrapper"><button id="presetToggle"></button><div id="presetDropdown"><input id="presetDropdownSearchInput" /><div id="presetDropdownList"></div></div></div>';
    const list = document.getElementById('presetDropdownList')!;
    const picker = createModelPicker({
      document,
      window,
      list,
      selection: () => ({ modelId: 'gpt-6.3-astra', preferredProviderId: '', modelRef: null, externalRuntime: null }),
      hiddenModels: () => new Set<string>(),
      isChatModel: () => true,
      groupKey: m => m.creator_id || 'other',
      groupLabel: (_k, m) => m.creator_name || 'Models',
      recentIds: () => [],
      shortName: id => id,
      brand: () => 'openai',
      icon: () => '',
      text: key => ({
        'modelPicker.freeBadge': 'Free',
        'modelPicker.upstreamBadge': 'Upstream',
        'modelPicker.unregisteredBadge': 'Pending',
      }[key] ?? key),
      select: () => {},
      openSettings: () => {},
    });
    picker.populate(rows);

    const rowFor = (id: string) => list.querySelector<HTMLElement>(`.preset-dropdown-item[data-value="${id}"]`)!;
    expect(rowFor('gpt-6.3-astra').querySelector('.ps-dd-model-badge--upstream')).toBeNull();
    expect(rowFor('gpt-6.3-astra').querySelector('.ps-dd-model-badge--unreg')).toBeNull();

    expect(rowFor('nemotron-3.5-super-vl').querySelector('.ps-dd-model-badge--upstream')?.textContent).toBe('Upstream');
    expect(rowFor('nemotron-3.5-super-vl').querySelector('.ps-dd-model-badge--unreg')).toBeNull();

    expect(rowFor('custom/day0-bare').querySelector('.ps-dd-model-badge--unreg')?.textContent).toBe('Pending');
    expect(rowFor('custom/day0-bare').querySelector('.ps-dd-model-badge--upstream')).toBeNull();
    picker.destroy();
  });
});
