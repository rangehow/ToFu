// @vitest-environment jsdom
import { beforeEach, describe, expect, it } from 'vitest';
import type { ModelRoutingDocument } from '../../api/api-v1-model-routing.generated';
import {
  enableProviderDisabledOfferings,
  toggleProviderOfferingEnabled,
} from '../../features/settings/provider-model-staging';
import { summarizeProviderSupply } from '../../features/settings/provider-settings-projection';
import {
  createModelPicker,
  projectDisabledProviderSummaries,
  projectModelPickerCatalog,
  summarizeProviderHealth,
  type ModelPickerPorts,
  type PickerModel,
  type PickerSelection,
} from './index';
import { planModelPicker } from './plan';
import {
  computePopoverPlacement,
  computeSubmenuPlacement,
  isPointInSafeTriangle,
} from './position';
import { createProviderMenu } from './provider-menu';

const TRANSLATIONS: Record<string, string> = {
  'modelPicker.groupByCreator': '按模型厂商',
  'modelPicker.groupByProvider': '按服务商',
  'modelPicker.filterAll': '全部',
  'modelPicker.filterDirect': '直连 API·订阅',
  'modelPicker.filterFree': '免费',
  'modelPicker.filterThinking': '推理',
  'modelCapability.vision': '视觉',
  'modelCapability.thinking': '思考',
  'pm.clear': '清空',
  'modelPicker.autoProvider': '自动服务商',
  'modelPicker.autoProviderSummary': '自动 · {provider} +{more}',
  'modelPicker.channelApi': 'API直连',
  'modelPicker.channelSubscription': '订阅',
  'modelPicker.channelCli': '本机CLI',
  'modelPicker.freeBadge': '免费',
  'modelPicker.paidBadge': '付费',
  'modelPicker.disabledOfferingsSummary': '{provider} 另有 {count} 个已授权模型未启用 → 前往启用',
  'modelPicker.disabledOfferingsMulti': '{provider} 等 {providers} 个服务商共有 {count} 个已授权模型未启用 → 前往启用',
  'modelPicker.providerDisabledCount': '+{count} 未启用',
  'modelPicker.filterEmpty': '当前筛选条件下无匹配模型',
  'modelPicker.filterReset': '显示全部',
  'msg.tooManyModels': '模型太多？去设置中管理',
  'toolbar.recentModels': '最近使用',
};

function translate(key: string, params?: Record<string, unknown>): string {
  const tpl = TRANSLATIONS[key];
  if (!tpl) return key;
  return tpl.replace(/\{(\w+)\}/g, (_, k: string) => String(params?.[k] ?? ''));
}

function buildRealisticRoutingDoc(): ModelRoutingDocument {
  return {
    contract_version: 'tofu.model-routing/v2',
    revision: 12,
    creators: [
      { creator_id: 'meta', name: 'Meta' },
      { creator_id: 'deepseek', name: 'DeepSeek' },
      { creator_id: 'opencode', name: 'OpenCode' },
      { creator_id: 'google', name: 'Google' },
      { creator_id: 'openai', name: 'OpenAI' },
    ],
    models: [
      {
        creator_id: 'meta',
        model_id: 'muse-ember-1.1',
        display_name: 'Muse Ember 1.1',
        model_kind: 'chat',
        capabilities: ['text', 'thinking'],
        context_window: 1_048_576,
        quality_rank: 88,
        registration_state: 'ready',
      },
      {
        creator_id: 'deepseek',
        model_id: 'deepseek-v4.1-flash',
        display_name: 'DeepSeek V4.1 Flash',
        model_kind: 'chat',
        capabilities: ['text', 'vision', 'thinking'],
        context_window: 1_048_576,
        quality_rank: 92,
        registration_state: 'ready',
      },
      {
        creator_id: 'opencode',
        model_id: 'minimax-m2.5',
        display_name: 'MiniMax M2.5 Free',
        model_kind: 'chat',
        capabilities: ['text'],
        context_window: 200_000,
        quality_rank: 70,
        registration_state: 'ready',
      },
      {
        creator_id: 'google',
        model_id: 'nano-banana-pro-preview',
        display_name: 'Nano Banana Pro Preview',
        model_kind: 'image_generation',
        capabilities: ['image_gen'],
        context_window: 32_768,
        quality_rank: 0.5,
        registration_state: 'pending_metadata',
      },
      {
        creator_id: 'openai',
        model_id: 'gpt-realtime-mini',
        display_name: 'GPT Realtime Mini',
        model_kind: 'realtime',
        capabilities: ['text'],
        context_window: 128_000,
        quality_rank: 0.5,
        registration_state: 'pending_metadata',
      },
      {
        creator_id: 'deepseek',
        model_id: 'deepseek-disabled-chat',
        display_name: 'DeepSeek Disabled Chat',
        model_kind: 'chat',
        capabilities: ['text', 'thinking'],
        context_window: 1_048_576,
        quality_rank: 85,
        registration_state: 'ready',
      },
      {
        creator_id: 'deepseek',
        model_id: 'deepseek-revoked-chat',
        display_name: 'DeepSeek Revoked Chat',
        model_kind: 'chat',
        capabilities: ['text'],
        context_window: 1_048_576,
        quality_rank: 80,
        registration_state: 'ready',
      },
    ],
    providers: [
      { provider_id: 'opencode_go', name: 'OpenCode Go', scope: 'public', brand: 'opencode' },
      { provider_id: 'local_cli:opencode', name: 'OpenCode (CLI)', scope: 'public', brand: 'opencode' },
      { provider_id: 'openai', name: 'OpenAI Direct', scope: 'owner', brand: 'openai' },
    ],
    provider_accesses: [
      { provider_access_id: 'pa_ocgo', provider_id: 'opencode_go', enabled: true, quota_policy: {} },
      { provider_access_id: 'pa_cli', provider_id: 'local_cli:opencode', enabled: true, quota_policy: {} },
      { provider_access_id: 'pa_oa', provider_id: 'openai', enabled: true, quota_policy: {} },
    ],
    connections: [
      {
        connection_id: 'c_ocgo', provider_access_id: 'pa_ocgo',
        base_url: 'https://opencode.ai/zen/go/v1', protocol: 'openai', enabled: true, priority: 100, extra_headers: {},
      },
      {
        connection_id: 'c_cli', provider_access_id: 'pa_cli',
        base_url: 'local-cli://opencode', protocol: 'local_cli', enabled: true, priority: 100, extra_headers: {},
      },
      {
        connection_id: 'c_oa', provider_access_id: 'pa_oa',
        base_url: 'https://api.openai.com/v1', protocol: 'openai', enabled: true, priority: 100, extra_headers: {},
      },
    ],
    credentials: [
      {
        credential_id: 'k_ocgo', provider_access_id: 'pa_ocgo', kind: 'api_key',
        secret_reference: 'sec_ocgo', key_hint: 'sk-go', enabled: true,
        authorization: {
          connection_ids: ['c_ocgo'],
          models: [
            { creator_id: 'meta', model_id: 'muse-ember-1.1' },
            { creator_id: 'deepseek', model_id: 'deepseek-v4.1-flash' },
          ],
        },
        quota_policy: {},
      },
      {
        credential_id: 'k_cli', provider_access_id: 'pa_cli', kind: 'local_identity',
        secret_reference: '', key_hint: 'Local CLI', enabled: true,
        authorization: {
          connection_ids: ['c_cli'],
          models: [
            { creator_id: 'meta', model_id: 'muse-ember-1.1' },
            { creator_id: 'opencode', model_id: 'minimax-m2.5' },
          ],
        },
        quota_policy: {},
      },
      {
        credential_id: 'k_oa', provider_access_id: 'pa_oa', kind: 'api_key',
        secret_reference: 'sec_oa', key_hint: 'sk-oa', enabled: true,
        authorization: {
          connection_ids: ['c_oa'],
          models: [{ creator_id: 'openai', model_id: 'gpt-realtime-mini' }],
        },
        quota_policy: {},
      },
    ],
    offerings: [
      {
        offering_id: 'off_ocgo_muse', provider_access_id: 'pa_ocgo', identity_state: 'confirmed',
        model: { creator_id: 'meta', model_id: 'muse-ember-1.1' },
        enabled: true, service_tier: 'subscription', model_kind: 'chat',
        capabilities: ['text', 'thinking'], context_window: 1_048_576, priority: 100,
      },
      {
        offering_id: 'off_cli_muse_free', provider_access_id: 'pa_cli', identity_state: 'confirmed',
        model: { creator_id: 'meta', model_id: 'muse-ember-1.1' },
        enabled: true, free_tier: true, service_tier: 'free', model_kind: 'chat',
        capabilities: ['text', 'thinking'], context_window: 1_048_576, priority: 10,
      },
      {
        offering_id: 'off_cli_muse_sub', provider_access_id: 'pa_cli', identity_state: 'confirmed',
        model: { creator_id: 'meta', model_id: 'muse-ember-1.1' },
        enabled: true, service_tier: 'subscription', model_kind: 'chat',
        capabilities: ['text', 'thinking'], context_window: 1_048_576, priority: 50,
      },
      {
        offering_id: 'off_ocgo_ds', provider_access_id: 'pa_ocgo', identity_state: 'confirmed',
        model: { creator_id: 'deepseek', model_id: 'deepseek-v4.1-flash' },
        enabled: true, service_tier: 'subscription', model_kind: 'chat',
        capabilities: ['text', 'vision', 'thinking'], context_window: 1_048_576, priority: 100,
      },
      {
        offering_id: 'off_cli_m25_free', provider_access_id: 'pa_cli', identity_state: 'confirmed',
        model: { creator_id: 'opencode', model_id: 'minimax-m2.5' },
        enabled: true, free_tier: true, service_tier: 'free', model_kind: 'chat',
        capabilities: ['text'], context_window: 200_000, priority: 10,
      },
      {
        offering_id: 'off_ocgo_banana', provider_access_id: 'pa_ocgo', identity_state: 'confirmed',
        model: { creator_id: 'google', model_id: 'nano-banana-pro-preview' },
        enabled: true, service_tier: 'subscription', model_kind: 'image_generation',
        capabilities: ['image_gen'], context_window: 32_768, priority: 100,
      },
      {
        offering_id: 'off_oa_rt', provider_access_id: 'pa_oa', identity_state: 'confirmed',
        model: { creator_id: 'openai', model_id: 'gpt-realtime-mini' },
        enabled: true, service_tier: 'paid', model_kind: 'realtime',
        capabilities: ['text'], context_window: 128_000, priority: 100,
      },
      {
        offering_id: 'off_ocgo_disabled', provider_access_id: 'pa_ocgo', identity_state: 'confirmed',
        model: { creator_id: 'deepseek', model_id: 'deepseek-disabled-chat' },
        enabled: false, enablement_source: 'catalog_default', service_tier: 'subscription', model_kind: 'chat',
        capabilities: ['text', 'thinking'], context_window: 1_048_576, priority: 100,
      },
      {
        offering_id: 'off_ocgo_revoked', provider_access_id: 'pa_ocgo', identity_state: 'confirmed',
        model: { creator_id: 'deepseek', model_id: 'deepseek-revoked-chat' },
        enabled: false, enablement_source: 'owner_explicit', service_tier: 'subscription', model_kind: 'chat',
        capabilities: ['text'], context_window: 1_048_576, priority: 100,
      },
    ],
    deployments: [
      { deployment_id: 'd1', offering_id: 'off_ocgo_muse', connection_id: 'c_ocgo', wire_model_id: 'muse-ember-1.1', service_tier: 'subscription', identity_confidence: 'high', probe_status: 'passed', priority: 100 },
      { deployment_id: 'd2', offering_id: 'off_cli_muse_free', connection_id: 'c_cli', wire_model_id: 'opencode/muse-ember-1.1-free', free_tier: true, service_tier: 'free', identity_confidence: 'high', probe_status: 'passed', priority: 10 },
      { deployment_id: 'd3', offering_id: 'off_cli_muse_sub', connection_id: 'c_cli', wire_model_id: 'opencode-go/muse-ember-1.1', service_tier: 'subscription', identity_confidence: 'high', probe_status: 'passed', priority: 50 },
      { deployment_id: 'd4', offering_id: 'off_ocgo_ds', connection_id: 'c_ocgo', wire_model_id: 'deepseek-v4.1-flash', service_tier: 'subscription', identity_confidence: 'high', probe_status: 'passed', priority: 100 },
      { deployment_id: 'd5', offering_id: 'off_cli_m25_free', connection_id: 'c_cli', wire_model_id: 'opencode/minimax-m2.5-free', free_tier: true, service_tier: 'free', identity_confidence: 'high', probe_status: 'passed', priority: 10 },
      { deployment_id: 'd6', offering_id: 'off_ocgo_banana', connection_id: 'c_ocgo', wire_model_id: 'models/nano-banana-pro-preview', service_tier: 'subscription', identity_confidence: 'medium', probe_status: 'unprobed', priority: 100 },
      { deployment_id: 'd7', offering_id: 'off_oa_rt', connection_id: 'c_oa', wire_model_id: 'gpt-realtime-mini', service_tier: 'paid', identity_confidence: 'medium', probe_status: 'unprobed', priority: 100 },
      { deployment_id: 'd8', offering_id: 'off_ocgo_disabled', connection_id: 'c_ocgo', wire_model_id: 'deepseek-disabled-chat', service_tier: 'subscription', identity_confidence: 'high', probe_status: 'unprobed', priority: 100 },
      { deployment_id: 'd9', offering_id: 'off_ocgo_revoked', connection_id: 'c_ocgo', wire_model_id: 'deepseek-revoked-chat', service_tier: 'subscription', identity_confidence: 'high', probe_status: 'unprobed', priority: 100 },
    ],
    revocation_history: [
      {
        credential_id: 'k_ocgo',
        creator_id: 'deepseek',
        model_id: 'deepseek-revoked-chat',
        model_revoked: true,
        excluded_wire_model_ids: [],
      },
    ],
  };
}

describe('Model-routing protocol projection, By-Creator/By-Provider picker & Settings supply controls', () => {
  beforeEach(() => {
    window.localStorage.clear();
  });

  it('keeps paid/subscription routes untainted by free deployments and filters non-chat model_kind in chat planner', () => {
    const doc = buildRealisticRoutingDoc();
    // Simulate a legacy offering that has BOTH a paid deployment and a free deployment without service_tier.
    const legacyDoc: ModelRoutingDocument = structuredClone(doc);
    (legacyDoc.offerings[0] as { service_tier?: unknown }).service_tier = undefined;
    (legacyDoc.deployments as unknown as Array<Record<string, unknown>>).push({
      deployment_id: 'd_legacy_free',
      offering_id: 'off_ocgo_muse',
      connection_id: 'c_ocgo',
      wire_model_id: 'muse-ember-1.1-free',
      free_tier: true,
      identity_confidence: 'high',
      probe_status: 'passed',
      priority: 100,
    });

    const rows = projectModelPickerCatalog(legacyDoc, []);
    const muse = rows.find(r => r.model_id === 'muse-ember-1.1')!;
    expect(muse).toBeTruthy();
    expect(muse.free_tier).toBe(false);
    expect(muse.has_direct_option).toBe(true);
    expect(muse.has_free_option).toBe(true);
    const ocgoOpt = muse.provider_options?.find(o => o.provider_id === 'opencode_go')!;
    expect(ocgoOpt.free_tier).toBe(false);
    expect(ocgoOpt.channel_kind).toBe('subscription');

    // projectModelPickerCatalog retains image_gen for _hasImageGenModel(), while planModelPicker excludes non-chat kinds!
    expect(rows.some(r => r.model_id === 'nano-banana-pro-preview')).toBe(true);
    expect(rows.some(r => r.model_id === 'gpt-realtime-mini')).toBe(true);

    const ports: ModelPickerPorts = {
      document,
      window,
      list: document.createElement('div'),
      selection: () => ({ modelId: '', preferredProviderId: '', modelRef: null, externalRuntime: null }),
      hiddenModels: () => new Set(),
      isChatModel: m => !(m.capabilities || []).includes('image_gen'),
      groupKey: m => m.creator_id || 'other',
      groupLabel: (_k, m) => m.creator_name || 'Other',
      recentIds: () => [],
      shortName: id => id,
      brand: m => m.brand || 'generic',
      icon: () => '<svg></svg>',
      text: translate,
      select: () => {},
      openSettings: () => {},
    };
    const plan = planModelPicker(rows, ports, 'by_creator');
    const visibleIds = plan.visible.map(m => m.model_id);
    expect(visibleIds).toContain('muse-ember-1.1');
    expect(visibleIds).toContain('deepseek-v4.1-flash');
    expect(visibleIds).not.toContain('nano-banana-pro-preview');
    expect(visibleIds).not.toContain('gpt-realtime-mini');
  });

  it('supports By-Creator informative Auto chip, By-Provider grouping, quick filter pills, search disambiguation, and disabled-offering footer', () => {
    document.body.innerHTML = `
      <div id="presetWrapper">
        <button id="presetToggle" aria-expanded="false"></button>
        <div id="presetDropdown">
          <div id="presetDropdownSearch"><input id="presetDropdownSearchInput" /></div>
          <div id="presetDropdownList"></div>
        </div>
      </div>
    `;
    const list = document.getElementById('presetDropdownList') as HTMLElement;
    const selected: PickerModel[] = [];
    const openedSettings: Array<string | undefined> = [];
    const selection: PickerSelection = { modelId: '', preferredProviderId: '', modelRef: null, externalRuntime: null };

    const doc = buildRealisticRoutingDoc();
    const models = projectModelPickerCatalog(doc, []);
    const disabledSummaries = projectDisabledProviderSummaries(doc);
    expect(disabledSummaries).toHaveLength(1);
    expect(disabledSummaries[0].provider_id).toBe('opencode_go');
    expect(disabledSummaries[0].disabled_count).toBe(2);

    const picker = createModelPicker({
      document,
      window,
      list,
      selection: () => selection,
      hiddenModels: () => new Set(),
      isChatModel: m => !(m.capabilities || []).includes('image_gen'),
      groupKey: m => m.creator_id || 'other',
      groupLabel: (_k, m) => m.creator_name || 'Other',
      recentIds: () => [],
      shortName: id => id,
      brand: m => m.brand || 'generic',
      icon: () => '<svg></svg>',
      text: translate,
      select: m => { selected.push(m); },
      openSettings: target => { openedSettings.push(target); },
    });

    picker.populate(models, { routingDocument: doc });
    picker.toggle(new MouseEvent('click'));

    // 1. Default By-Creator view shows informative Auto summary on multi-provider `Muse Ember 1.1`!
    const museRow = list.querySelector<HTMLElement>('.preset-dropdown-item[data-value="muse-ember-1.1"]')!;
    expect(museRow.querySelector('.ps-dd-provider-chip-label')?.textContent).toContain('自动 · OpenCode Go +1');

    // Clicking chip opens rich Provider Menu with protocol & tier badges (`订阅` vs `本机CLI` + `免费`)!
    museRow.querySelector<HTMLButtonElement>('button.ps-dd-provider-chip')!.click();
    const menuItems = Array.from(document.querySelectorAll<HTMLElement>('#psProviderMenu .ps-dd-provider-menu-item'));
    expect(menuItems.some(el => el.textContent?.includes('OpenCode Go') && el.textContent?.includes('订阅'))).toBe(true);
    expect(menuItems.some(el => el.textContent?.includes('OpenCode (CLI)') && el.textContent?.includes('本机CLI') && el.textContent?.includes('免费'))).toBe(true);
    picker.closeProvider();

    // 2. Searching "opencode" in By-Creator view surfaces `Meta · Muse Ember 1.1` (not only Free models)!
    picker.filter('opencode');
    const visibleAfterSearch = Array.from(list.querySelectorAll<HTMLElement>('.preset-dropdown-item'))
      .filter(el => el.style.display !== 'none')
      .map(el => el.dataset.value);
    expect(visibleAfterSearch).toContain('muse-ember-1.1');
    expect(visibleAfterSearch).toContain('deepseek-v4.1-flash');
    expect(visibleAfterSearch).toContain('minimax-m2.5');
    picker.filter('');

    // 3. Quick filter pills work cleanly (`免费` vs `直连 API·订阅` vs `推理`).
    const freePill = document.querySelector<HTMLButtonElement>('.ps-dd-filter-pill[data-quick-filter="free"]')!;
    freePill.click();
    const freeVisible = Array.from(list.querySelectorAll<HTMLElement>('.preset-dropdown-item'))
      .filter(el => el.style.display !== 'none')
      .map(el => el.dataset.value);
    expect(freeVisible).toContain('muse-ember-1.1');
    expect(freeVisible).toContain('minimax-m2.5');
    expect(freeVisible).not.toContain('deepseek-v4.1-flash');

    const directPill = document.querySelector<HTMLButtonElement>('.ps-dd-filter-pill[data-quick-filter="direct"]')!;
    directPill.click();
    const directVisible = Array.from(list.querySelectorAll<HTMLElement>('.preset-dropdown-item'))
      .filter(el => el.style.display !== 'none')
      .map(el => el.dataset.value);
    expect(directVisible).toContain('muse-ember-1.1');
    expect(directVisible).toContain('deepseek-v4.1-flash');
    expect(directVisible).not.toContain('minimax-m2.5');

    document.querySelector<HTMLButtonElement>('.ps-dd-filter-pill[data-quick-filter="all"]')!.click();

    // 4. Disabled offerings footer banner appears and opens Settings -> Providers!
    const disabledBanner = list.querySelector<HTMLButtonElement>('.ps-dd-disabled-notice')!;
    expect(disabledBanner).not.toBeNull();
    expect(disabledBanner.textContent).toContain('OpenCode Go');
    expect(disabledBanner.textContent).toContain('2');
    disabledBanner.click();
    expect(openedSettings).toEqual(['providers']);

    // 5. Switching to By-Provider mode groups directly under `OpenCode Go (2)` and persists in localStorage!
    picker.toggle(new MouseEvent('click'));
    const byProviderBtn = document.querySelector<HTMLButtonElement>('.ps-dd-mode-btn[data-group-mode="by_provider"]')!;
    byProviderBtn.click();
    expect(window.localStorage.getItem('tofu_model_picker_group_mode')).toBe('by_provider');
    const sections = Array.from(list.querySelectorAll<HTMLElement>('.ps-dd-section-label'))
      .map(el => el.textContent || '');
    expect(sections[0]).toContain('OpenCode Go (2)');
    expect(sections[0]).toContain('+2 未启用');

    // Selecting `Muse Ember 1.1` under `OpenCode Go` pins `provider_id: 'opencode_go'` and displays Meta creator chip!
    const ocgoSectionKey = JSON.stringify(['provider', 'opencode_go']);
    const ocgoMuse = Array.from(list.querySelectorAll<HTMLElement>('.preset-dropdown-item'))
      .find(el => el.dataset.section === ocgoSectionKey && el.dataset.value === 'muse-ember-1.1')!;
    expect(ocgoMuse.querySelector('.ps-dd-provider-chip--creator')?.textContent).toBe('Meta');
    ocgoMuse.click();
    expect(selected[0].provider_id).toBe('opencode_go');
    expect(selected[0].model_id).toBe('muse-ember-1.1');

    picker.destroy();
  });

  it('summarizes provider supply accurately and bulk-enables disabled chat models while honoring revocation tombstones', () => {
    const doc = buildRealisticRoutingDoc();
    const summary = summarizeProviderSupply(doc, 'opencode_go')!;
    expect(summary.total).toBe(5); // 2 enabled chat + 1 image_gen + 2 disabled chat
    expect(summary.enabled).toBe(3);
    expect(summary.disabled).toBe(2);
    expect(summary.chatTotal).toBe(4);
    expect(summary.nonChatCount).toBe(1);
    // Only `off_ocgo_disabled` is eligible for bulk enable — `off_ocgo_revoked` is blocked by revocation_history!
    expect(summary.enableableDisabledIds).toEqual(['off_ocgo_disabled']);

    const outcome = enableProviderDisabledOfferings(doc, 'opencode_go');
    expect(outcome.enabledCount).toBe(1);
    expect(outcome.offeringIds).toEqual(['off_ocgo_disabled']);

    const enabledOff = doc.offerings.find(o => o.offering_id === 'off_ocgo_disabled')!;
    expect(enabledOff.enabled).toBe(true);
    expect(enabledOff.enablement_source).toBe('owner_explicit');
    const revokedOff = doc.offerings.find(o => o.offering_id === 'off_ocgo_revoked')!;
    expect(revokedOff.enabled).toBe(false);

    // Enabled credential received the newly enabled model grant, never the revoked model!
    const cred = doc.credentials.find(c => c.credential_id === 'k_ocgo')!;
    expect(cred.authorization.models.some(m => m.model_id === 'deepseek-disabled-chat')).toBe(true);
    expect(cred.authorization.models.some(m => m.model_id === 'deepseek-revoked-chat')).toBe(false);

    // Individual toggle stamps owner_explicit cleanly.
    expect(toggleProviderOfferingEnabled(doc, 'opencode_go', 'off_ocgo_disabled', false)).toBe(true);
    expect(doc.offerings.find(o => o.offering_id === 'off_ocgo_disabled')?.enabled).toBe(false);
    expect(doc.offerings.find(o => o.offering_id === 'off_ocgo_disabled')?.enablement_source).toBe('owner_explicit');
  });

  it('supports keyboard ArrowRight/ArrowLeft provider submenu, multi-token search, clear button, vision toggle, active checkmark and narrow inline accordion', () => {
    document.body.innerHTML = `
      <div id="presetWrapper">
        <button id="presetToggle" aria-expanded="false">
          <span class="ps-icon"></span>
          <span class="ps-label">Model</span>
          <span class="ps-arrow"></span>
        </button>
        <div id="presetDropdown">
          <div id="presetDropdownSearch"><input id="presetDropdownSearchInput" /></div>
          <div id="presetDropdownList"></div>
        </div>
      </div>
    `;
    const list = document.getElementById('presetDropdownList') as HTMLElement;
    const dropdown = document.getElementById('presetDropdown') as HTMLElement;
    const wrapper = document.getElementById('presetWrapper') as HTMLElement;
    const trigger = document.getElementById('presetToggle') as HTMLButtonElement;
    const search = document.getElementById('presetDropdownSearchInput') as HTMLInputElement;
    let selection: PickerSelection = {
      modelId: 'muse-ember-1.1',
      preferredProviderId: 'opencode_go',
      modelRef: { creator_id: 'meta', model_id: 'muse-ember-1.1' },
      externalRuntime: null,
    };
    const doc = buildRealisticRoutingDoc();
    const models = projectModelPickerCatalog(doc, []);
    const picker = createModelPicker({
      document,
      window,
      list,
      selection: () => selection,
      hiddenModels: () => new Set(),
      isChatModel: m => !(m.capabilities || []).includes('image_gen'),
      groupKey: m => m.creator_id || 'other',
      groupLabel: (_k, m) => m.creator_name || 'Other',
      recentIds: () => [],
      shortName: id => id,
      brand: m => m.brand || 'generic',
      icon: () => '<svg></svg>',
      text: translate,
      select: m => {
        selection = {
          modelId: m.model_id,
          preferredProviderId: m.provider_id || '',
          modelRef: { creator_id: m.creator_id, model_id: m.model_id, offering_id: m.offering_id },
          externalRuntime: null,
        };
      },
      openSettings: () => {},
    });

    picker.populate(models, { routingDocument: doc });
    expect(trigger.getAttribute('aria-haspopup')).toBe('listbox');
    expect(list.getAttribute('role')).toBe('listbox');
    expect(trigger.title).toContain('Muse Ember 1.1');
    expect(trigger.title).toContain('OpenCode Go');
    expect(list.querySelectorAll('.preset-dropdown-item')).toHaveLength(0);

    // Open and verify only the active row renders the checkmark, aria-selected="true", and 1M context window.
    picker.toggle(new MouseEvent('click'));
    expect(wrapper.classList.contains('open')).toBe(true);
    const activeRows = list.querySelectorAll('.preset-dropdown-item.active');
    expect(activeRows).toHaveLength(1);
    expect(activeRows[0].getAttribute('aria-selected')).toBe('true');
    expect(activeRows[0].querySelector('.ps-dd-row-check svg')).not.toBeNull();
    expect(activeRows[0].querySelector('.ps-dd-ctx')?.textContent).toBe('1M');
    expect(activeRows[0].querySelector('button.ps-dd-provider-chip')?.getAttribute('data-pinned')).toBe('true');

    // Clicking a section header never dismisses the picker.
    const header = list.querySelector<HTMLElement>('.ps-dd-section-label')!;
    header.click();
    expect(wrapper.classList.contains('open')).toBe(true);
    expect(header.textContent).toContain('(1)');

    // Multi-token + punctuation-normalized search updates count and clear button, and survives mode toggle.
    search.value = 'deepseek opencode';
    search.dispatchEvent(new Event('input', { bubbles: true }));
    const countEl = document.querySelector<HTMLElement>('.ps-dd-search-count')!;
    const clearBtn = document.querySelector<HTMLButtonElement>('.ps-dd-search-clear')!;
    expect(countEl.hidden).toBe(false);
    expect(countEl.textContent).toBe('1/3');
    expect(clearBtn.hidden).toBe(false);

    document.querySelector<HTMLButtonElement>('.ps-dd-mode-btn[data-group-mode="by_provider"]')!.click();
    expect(search.value).toBe('deepseek opencode');
    expect(document.querySelector<HTMLElement>('.ps-dd-search-count')?.textContent).toBe('1/4');
    document.querySelector<HTMLButtonElement>('.ps-dd-mode-btn[data-group-mode="by_creator"]')!.click();

    clearBtn.click();
    expect(search.value).toBe('');
    expect(clearBtn.hidden).toBe(true);
    expect(countEl.hidden).toBe(true);
    expect(document.activeElement).toBe(search);

    // Vision quick filter toggles on and toggles back to all when clicked again.
    const visionPill = document.querySelector<HTMLButtonElement>('.ps-dd-filter-pill[data-quick-filter="vision"]')!;
    visionPill.click();
    const visVision = Array.from(list.querySelectorAll<HTMLElement>('.preset-dropdown-item'))
      .filter(el => el.style.display !== 'none')
      .map(el => el.dataset.value);
    expect(visVision).toEqual(['deepseek-v4.1-flash']);
    visionPill.click();
    expect(document.querySelector('.ps-dd-filter-pill[data-quick-filter="all"]')?.classList.contains('active')).toBe(true);

    // Keyboard navigation sets keyboard modality & aria-activedescendant, skipping headers.
    search.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true, cancelable: true }));
    expect(dropdown.classList.contains('is-keyboard-nav')).toBe(true);
    const museChoice = list.querySelector<HTMLButtonElement>('.preset-dropdown-item[data-value="muse-ember-1.1"] .ps-dd-model-choice')!;
    museChoice.focus();
    expect(list.getAttribute('aria-activedescendant')).toBe(museChoice.closest('.preset-dropdown-item')?.id);

    // ArrowRight opens provider submenu; ArrowLeft closes it and returns focus to the choice button without closing picker.
    museChoice.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowRight', bubbles: true, cancelable: true }));
    const submenu = document.getElementById('psProviderMenu')!;
    expect(submenu).not.toBeNull();
    expect(submenu.classList.contains('ps-dd-provider-menu--inline')).toBe(false);
    expect(submenu.textContent).toContain('1M');
    const focusedOption = document.activeElement as HTMLElement;
    expect(submenu.contains(focusedOption)).toBe(true);
    focusedOption.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowLeft', bubbles: true, cancelable: true }));
    expect(document.getElementById('psProviderMenu')).toBeNull();
    expect(document.activeElement).toBe(museChoice);
    expect(wrapper.classList.contains('open')).toBe(true);

    // Escape closes picker and returns focus to trigger.
    museChoice.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true }));
    expect(wrapper.classList.contains('open')).toBe(false);
    expect(document.activeElement).toBe(trigger);

    // Narrow viewport opens the provider submenu as an inline accordion right beneath the row.
    const origWidth = window.innerWidth;
    Object.defineProperty(window, 'innerWidth', { configurable: true, value: 390 });
    try {
      picker.toggle(new MouseEvent('click'));
      const chip = list.querySelector<HTMLButtonElement>('.preset-dropdown-item[data-value="muse-ember-1.1"] button.ps-dd-provider-chip')!;
      chip.click();
      const inlineMenu = document.getElementById('psProviderMenu')!;
      expect(inlineMenu).not.toBeNull();
      expect(inlineMenu.classList.contains('ps-dd-provider-menu--inline')).toBe(true);
      expect(list.contains(inlineMenu)).toBe(true);
      expect(inlineMenu.previousElementSibling).toBe(chip.closest('.preset-dropdown-item'));
    } finally {
      Object.defineProperty(window, 'innerWidth', { configurable: true, value: origWidth });
    }

    picker.destroy();
  });

  it('clamps popover and submenu inside viewport bounds and keeps diagonal pointer travel in the safe triangle', () => {
    // 1280x720 composer at bottom-left opens above and stays within safeTop below a 48px topbar.
    const above = computePopoverPlacement({
      anchor: { top: 660, left: 40, right: 180, bottom: 688, width: 140, height: 28 },
      viewport: { width: 1280, height: 720 },
      preferredWidth: 448,
      preferredMaxHeight: 580,
      minHeight: 260,
      gap: 6,
      edge: 8,
      safeTop: 56,
    });
    expect(above.placement).toBe('above');
    expect(above.bottom).toBe(66);
    expect(above.maxHeight).toBeLessThanOrEqual(720 - 66 - 56);
    expect(above.left).toBe(40);

    // Near top of viewport flips below automatically.
    const below = computePopoverPlacement({
      anchor: { top: 90, left: 1000, right: 1240, bottom: 118, width: 240, height: 28 },
      viewport: { width: 1280, height: 720 },
      preferredWidth: 448,
      preferredMaxHeight: 580,
      minHeight: 260,
      gap: 6,
      edge: 8,
      safeTop: 56,
    });
    expect(below.placement).toBe('below');
    expect(below.top).toBe(124);
    expect(below.left + below.width).toBeLessThanOrEqual(1280 - 8);
    expect(below.top! + below.maxHeight).toBeLessThanOrEqual(720 - 8);

    // Submenu flips left when near right edge of viewport.
    const panelRect = { top: 200, left: 820, right: 1268, bottom: 650, width: 448, height: 450 };
    const anchor = { top: 300, left: 1120, right: 1240, bottom: 322, width: 120, height: 22 };
    const subLeft = computeSubmenuPlacement({
      anchor,
      panelRect,
      menuSize: { width: 240, height: 140 },
      viewport: { width: 1280, height: 720 },
      gap: 4,
      edge: 8,
    });
    expect(subLeft.side).toBe('left');
    expect(subLeft.left).toBe(576);
    expect(subLeft.left).toBeGreaterThanOrEqual(8);

    // Safe triangle accepts diagonal travel toward submenu and rejects backtracking left.
    const target = { top: 260, left: 600, right: 840, bottom: 420, width: 240, height: 160 };
    const apex = { x: 540, y: 310 };
    expect(isPointInSafeTriangle({ x: 575, y: 350 }, apex, target, 'right', 8)).toBe(true);
    expect(isPointInSafeTriangle({ x: 520, y: 310 }, apex, target, 'right', 8)).toBe(false);
    expect(isPointInSafeTriangle({ x: 550, y: 450 }, apex, target, 'right', 8)).toBe(false);
  });

  it('manages failure state via explicit showFailure API for keepCatalog false/true, open/closed, and populate recovery', () => {
    document.body.innerHTML = `
      <div id="presetWrapper">
        <button id="presetToggle" aria-expanded="false">
          <span class="ps-label">Model</span>
          <span class="ps-arrow"></span>
        </button>
        <div id="presetDropdown">
          <div id="presetDropdownSearch"><input id="presetDropdownSearchInput" /></div>
          <div id="presetDropdownList"></div>
        </div>
      </div>
    `;
    const list = document.getElementById('presetDropdownList') as HTMLElement;
    const searchWrap = document.getElementById('presetDropdownSearch') as HTMLElement;
    const trigger = document.getElementById('presetToggle') as HTMLButtonElement;
    const doc = buildRealisticRoutingDoc();
    const models = projectModelPickerCatalog(doc, []);
    const selected: PickerModel[] = [];
    const selection: PickerSelection = {
      modelId: 'muse-ember-1.1',
      preferredProviderId: 'opencode_go',
      modelRef: { creator_id: 'meta', model_id: 'muse-ember-1.1' },
      externalRuntime: null,
    };
    const picker = createModelPicker({
      document,
      window,
      list,
      selection: () => selection,
      hiddenModels: () => new Set(),
      isChatModel: m => !(m.capabilities || []).includes('image_gen'),
      groupKey: m => m.creator_id || 'other',
      groupLabel: (_k, m) => m.creator_name || 'Other',
      recentIds: () => [],
      shortName: id => id,
      brand: m => m.brand || 'generic',
      icon: () => '<svg></svg>',
      text: translate,
      select: m => { selected.push(m); },
      openSettings: () => {},
    });

    // 1. keepCatalog: false while closed clears revoked catalog, defers DOM, and drops stale pin.
    picker.populate(models, { routingDocument: doc });
    expect(trigger.dataset.providerPinned).toBe('true');
    let retries = 0;
    picker.showFailure({ keepCatalog: false, label: 'Retry loading', onRetry: () => { retries += 1; } });
    expect(list.childElementCount).toBe(0);
    expect(trigger.dataset.providerPinned).toBeUndefined();
    expect(searchWrap.style.display).toBe('none');

    // Group mode toggle after clearing must not resurrect revoked catalog.
    picker.setGroupMode('by_provider');
    picker.toggle(new MouseEvent('click'));
    expect(list.querySelectorAll('.preset-dropdown-item')).toHaveLength(0);
    const retryBtn = list.querySelector<HTMLButtonElement>('button.ps-dd-loading[data-i18n="toolbar.retryLoadingModels"]');
    expect(retryBtn?.textContent).toBe('Retry loading');
    retryBtn!.click();
    retryBtn!.click();
    expect(retries).toBe(1);

    // 2. populate() clears failure state cleanly (while open) and restores rows + search.
    picker.setGroupMode('by_creator');
    picker.populate(models, { routingDocument: doc });
    expect(list.querySelector('button.ps-dd-loading')).toBeNull();
    const existingRow = list.querySelector<HTMLElement>('.preset-dropdown-item')!;
    expect(existingRow).not.toBeNull();
    expect(searchWrap.style.display).toBe('');

    // 3. keepCatalog: true while open preserves existing row nodes alongside a single retry CTA.
    let transientRetries = 0;
    picker.showFailure({ keepCatalog: true, label: 'Retry sync', onRetry: () => { transientRetries += 1; } });
    expect(list.querySelector('.preset-dropdown-item')).toBe(existingRow);
    const staleTransientBtn = list.querySelector<HTMLButtonElement>('button.ps-dd-loading')!;
    expect(staleTransientBtn.textContent).toBe('Retry sync');
    picker.showFailure({ keepCatalog: true, label: 'Retry again', onRetry: () => { transientRetries += 10; } });
    expect(list.querySelectorAll('button.ps-dd-loading')).toHaveLength(1);
    staleTransientBtn.click();
    expect(transientRetries).toBe(0);
    list.querySelector<HTMLButtonElement>('button.ps-dd-loading')!.click();
    expect(transientRetries).toBe(10);

    // 4. keepCatalog: false while open clears rows immediately and fences stale row clicks.
    const staleChoice = existingRow.querySelector<HTMLButtonElement>('.ps-dd-model-choice')!;
    picker.showFailure({ keepCatalog: false, label: 'Auth expired', onRetry: () => { retries += 1; } });
    expect(list.querySelectorAll('.preset-dropdown-item')).toHaveLength(0);
    expect(list.querySelector('button.ps-dd-loading')?.textContent).toBe('Auth expired');
    staleChoice.click();
    expect(selected).toHaveLength(0);

    // 5. keepCatalog: true while closed (dirty) defers both rows and retry button until open.
    picker.close();
    picker.populate(models, { routingDocument: doc });
    expect(list.childElementCount).toBe(0);
    picker.showFailure({ keepCatalog: true, label: 'Deferred retry', onRetry: () => { retries += 1; } });
    expect(list.childElementCount).toBe(0);
    picker.toggle(new MouseEvent('click'));
    expect(list.querySelectorAll('.preset-dropdown-item').length).toBeGreaterThan(0);
    expect(list.querySelector('button.ps-dd-loading')?.textContent).toBe('Deferred retry');

    // 6. populate() while closed clears failure state so reopening shows only rows.
    picker.close();
    picker.populate(models, { routingDocument: doc });
    expect(list.childElementCount).toBe(0);
    picker.toggle(new MouseEvent('click'));
    expect(list.querySelectorAll('.preset-dropdown-item').length).toBeGreaterThan(0);
    expect(list.querySelector('button.ps-dd-loading')).toBeNull();

    // 7. destroy() fences previously rendered retry button.
    let postDestroy = 0;
    picker.showFailure({ keepCatalog: false, onRetry: () => { postDestroy += 1; } });
    const btnBeforeDestroy = list.querySelector<HTMLButtonElement>('button.ps-dd-loading')!;
    picker.destroy();
    btnBeforeDestroy.click();
    expect(postDestroy).toBe(0);
  });

  function spyStyleWrites(style: CSSStyleDeclaration, props: readonly string[], events: string[]) {
    const proto = Object.getPrototypeOf(style);
    for (const prop of props) {
      const desc = Object.getOwnPropertyDescriptor(style, prop) ?? Object.getOwnPropertyDescriptor(proto, prop);
      Object.defineProperty(style, prop, {
        configurable: true,
        get() { return desc?.get?.call(style) ?? ''; },
        set(value: string) {
          events.push(`write:${prop}=${value}`);
          desc?.set?.call(style, value);
        },
      });
    }
  }

  function makePickerPorts(list: HTMLElement, win: Window = window): ModelPickerPorts {
    return {
      document,
      window: win,
      list,
      selection: () => ({ modelId: 'muse-ember-1.1', preferredProviderId: '', modelRef: null, externalRuntime: null }),
      hiddenModels: () => new Set(),
      isChatModel: () => true,
      groupKey: m => m.creator_id || 'other',
      groupLabel: (_k, m) => m.creator_name || 'Other',
      recentIds: () => [],
      shortName: id => id,
      brand: m => m.brand || 'generic',
      icon: () => '<svg></svg>',
      text: translate,
      select: () => {},
      openSettings: () => {},
    };
  }

  it('reads chip/panel rects and configures detached max-size before appending provider menu or setting aria-expanded', () => {
    document.body.innerHTML = `<div id="panel"><div class="preset-dropdown-item"><button id="chip"></button></div><div id="list"></div></div>`;
    const panel = document.getElementById('panel')!;
    const chip = document.getElementById('chip')!;
    const list = document.getElementById('list')!;
    const origWidth = window.innerWidth;
    const origHeight = window.innerHeight;
    const origAppend = document.body.append.bind(document.body);
    const origSetAttribute = chip.setAttribute.bind(chip);
    const origGetComputedStyle = window.getComputedStyle.bind(window);
    Object.defineProperty(window, 'innerWidth', { configurable: true, value: 1280 });
    Object.defineProperty(window, 'innerHeight', { configurable: true, value: 720 });

    const events: string[] = [];
    let maxHeightAtAppend = '';
    let maxWidthAtAppend = '';
    window.getComputedStyle = (el => {
      if (el === document.documentElement) events.push('read:tokens');
      return origGetComputedStyle(el);
    }) as typeof window.getComputedStyle;
    chip.getBoundingClientRect = () => {
      events.push('read:chip');
      return { top: 200, left: 260, right: 380, bottom: 224, width: 120, height: 24 } as DOMRect;
    };
    panel.getBoundingClientRect = () => {
      events.push('read:panel');
      return { top: 100, left: 40, right: 488, bottom: 600, width: 448, height: 500 } as DOMRect;
    };
    document.body.append = ((...nodes: Array<Node | string>) => {
      const first = nodes[0];
      if (first instanceof HTMLElement && first.id === 'psProviderMenu') {
        events.push('write:append');
        maxHeightAtAppend = first.style.maxHeight;
        maxWidthAtAppend = first.style.maxWidth;
      }
      return origAppend(...nodes);
    }) as typeof document.body.append;
    chip.setAttribute = ((name: string, value: string) => {
      if (name === 'aria-expanded') events.push(`write:aria-expanded=${value}`);
      return origSetAttribute(name, value);
    }) as typeof chip.setAttribute;

    const menuCtrl = createProviderMenu(makePickerPorts(list), () => {}, { getPanel: () => panel });
    const model = projectModelPickerCatalog(buildRealisticRoutingDoc(), []).find(m => m.model_id === 'muse-ember-1.1')!;
    try {
      menuCtrl.open(chip, model, 'click');
      const appendIdx = events.indexOf('write:append');
      const expandedIdx = events.indexOf('write:aria-expanded=true');
      expect(appendIdx).toBeGreaterThan(-1);
      expect(expandedIdx).toBeGreaterThan(-1);
      const firstMutation = Math.min(appendIdx, expandedIdx);
      expect(events.indexOf('read:tokens')).toBeGreaterThan(-1);
      expect(events.indexOf('read:tokens')).toBeLessThan(firstMutation);
      expect(events.indexOf('read:chip')).toBeGreaterThan(-1);
      expect(events.indexOf('read:chip')).toBeLessThan(firstMutation);
      expect(events.indexOf('read:panel')).toBeGreaterThan(-1);
      expect(events.indexOf('read:panel')).toBeLessThan(firstMutation);
      expect(maxHeightAtAppend).toBe('704px');
      expect(maxWidthAtAppend).toBe('1264px');

      const menu = document.getElementById('psProviderMenu')!;
      expect(menu.dataset.side).toBe('right');
      expect(menu.style.left).toBe('492px');
      expect(menu.style.top).toBe('196px');
    } finally {
      menuCtrl.close();
      Object.defineProperty(window, 'innerWidth', { configurable: true, value: origWidth });
      Object.defineProperty(window, 'innerHeight', { configurable: true, value: origHeight });
      document.body.append = origAppend;
      window.getComputedStyle = origGetComputedStyle;
    }
  });

  it('skips post-write dropdown read without a containing-block ancestor, skips unchanged writes, and compensates parent/grandparent transforms', () => {
    const origWidth = window.innerWidth;
    const origHeight = window.innerHeight;
    const origRaf = window.requestAnimationFrame;
    const origCaf = window.cancelAnimationFrame;
    const origGetComputedStyle = window.getComputedStyle.bind(window);
    Object.defineProperty(window, 'innerWidth', { configurable: true, value: 1280 });
    Object.defineProperty(window, 'innerHeight', { configurable: true, value: 720 });
    window.requestAnimationFrame = cb => { cb(0); return 1; };
    window.cancelAnimationFrame = () => {};

    const mount = () => {
      document.body.style.transform = '';
      document.body.innerHTML = `
        <div id="grandparent">
          <div id="presetWrapper">
            <button id="presetToggle" aria-expanded="false"></button>
            <div id="presetDropdown">
              <div id="presetDropdownSearch"><input id="presetDropdownSearchInput" /></div>
              <div id="presetDropdownList"></div>
            </div>
          </div>
        </div>
      `;
      return {
        grandparent: document.getElementById('grandparent')!,
        wrapper: document.getElementById('presetWrapper')!,
        trigger: document.getElementById('presetToggle')!,
        dropdown: document.getElementById('presetDropdown')!,
        list: document.getElementById('presetDropdownList')!,
      };
    };

    try {
      // 1. No containing-block ancestor (document.body transform is excluded): 0 dropdown reads & 0 repeat writes.
      const plain = mount();
      document.body.style.transform = 'translate(99px, 99px)';
      plain.trigger.getBoundingClientRect = () => ({ top: 90, left: 40, right: 180, bottom: 118, width: 140, height: 28 }) as DOMRect;
      let dropdownReads = 0;
      plain.dropdown.getBoundingClientRect = () => {
        dropdownReads += 1;
        return { top: 124, left: 40, right: 488, bottom: 424, width: 448, height: 300 } as DOMRect;
      };
      const events: string[] = [];
      spyStyleWrites(plain.dropdown.style, ['width', 'maxHeight', 'left', 'top', 'bottom'], events);
      const plainPicker = createModelPicker(makePickerPorts(plain.list));
      plainPicker.toggle(new MouseEvent('click'));
      expect(dropdownReads).toBe(0);
      expect(plain.dropdown.dataset.placement).toBe('below');
      expect(plain.dropdown.style.left).toBe('40px');
      expect(plain.dropdown.style.top).toBe('124px');

      events.length = 0;
      window.dispatchEvent(new Event('resize'));
      expect(events).toEqual([]);
      expect(dropdownReads).toBe(0);
      plainPicker.destroy();

      // 2. Parent transform: checks computed style before writing, compensates offset, and skips repeat writes/reads.
      const parentCase = mount();
      parentCase.wrapper.style.transform = 'translate(40px, 25px)';
      parentCase.trigger.getBoundingClientRect = () => ({ top: 90, left: 100, right: 240, bottom: 118, width: 140, height: 28 }) as DOMRect;
      const parentEvents: string[] = [];
      window.getComputedStyle = (el => {
        if (el === parentCase.wrapper) parentEvents.push('read:wrapperStyle');
        return origGetComputedStyle(el);
      }) as typeof window.getComputedStyle;
      spyStyleWrites(parentCase.dropdown.style, ['width', 'maxHeight', 'left', 'top', 'bottom'], parentEvents);
      parentCase.dropdown.getBoundingClientRect = () => {
        parentEvents.push('read:dropdownRect');
        const left = parseFloat(parentCase.dropdown.style.left) + 40;
        const top = parseFloat(parentCase.dropdown.style.top) + 25;
        return { top, left, right: left + 448, bottom: top + 300, width: 448, height: 300 } as DOMRect;
      };
      const parentPicker = createModelPicker(makePickerPorts(parentCase.list));
      parentPicker.toggle(new MouseEvent('click'));
      expect(parentEvents.indexOf('read:wrapperStyle')).toBeGreaterThan(-1);
      expect(parentEvents.indexOf('read:wrapperStyle')).toBeLessThan(parentEvents.findIndex(e => e.startsWith('write:')));
      expect(parentEvents.filter(e => e === 'read:dropdownRect')).toHaveLength(1);
      expect(parentCase.dropdown.style.left).toBe('60px');
      expect(parentCase.dropdown.style.top).toBe('99px');

      parentEvents.length = 0;
      window.dispatchEvent(new Event('resize'));
      expect(parentEvents.filter(e => e.startsWith('write:'))).toEqual([]);
      expect(parentEvents.filter(e => e === 'read:dropdownRect')).toEqual([]);
      expect(parentCase.dropdown.style.left).toBe('60px');
      expect(parentCase.dropdown.style.top).toBe('99px');
      parentPicker.destroy();
      window.getComputedStyle = origGetComputedStyle;

      // 3. Grandparent transform (above placement): compensates both left and bottom.
      const grandCase = mount();
      grandCase.grandparent.style.transform = 'translate(60px, -20px)';
      grandCase.trigger.getBoundingClientRect = () => ({ top: 660, left: 100, right: 240, bottom: 688, width: 140, height: 28 }) as DOMRect;
      let grandReads = 0;
      grandCase.dropdown.getBoundingClientRect = () => {
        grandReads += 1;
        const left = parseFloat(grandCase.dropdown.style.left) + 60;
        const bottom = (720 - parseFloat(grandCase.dropdown.style.bottom)) - 20;
        return { top: bottom - 300, left, right: left + 448, bottom, width: 448, height: 300 } as DOMRect;
      };
      const grandPicker = createModelPicker(makePickerPorts(grandCase.list));
      grandPicker.toggle(new MouseEvent('click'));
      expect(grandReads).toBe(1);
      expect(grandCase.dropdown.dataset.placement).toBe('above');
      // Uncompensated left=100, bottom=66; dy=-20 -> bottom=46.
      expect(grandCase.dropdown.style.left).toBe('40px');
      expect(grandCase.dropdown.style.bottom).toBe('46px');
      grandPicker.destroy();

      // 4. Stubbed minimal getComputedStyle and grandparent contain/will-change behave cleanly.
      const stubCase = mount();
      stubCase.trigger.getBoundingClientRect = () => ({ top: 90, left: 40, right: 180, bottom: 118, width: 140, height: 28 }) as DOMRect;
      let stubReads = 0;
      stubCase.dropdown.getBoundingClientRect = () => {
        stubReads += 1;
        return { top: 124, left: 40, right: 488, bottom: 424, width: 448, height: 300 } as DOMRect;
      };
      window.getComputedStyle = (() => ({ getPropertyValue: () => '' })) as unknown as typeof window.getComputedStyle;
      const stubPicker = createModelPicker(makePickerPorts(stubCase.list));
      stubPicker.toggle(new MouseEvent('click'));
      expect(stubReads).toBe(0);
      stubPicker.destroy();

      stubCase.grandparent.style.contain = 'layout';
      window.getComputedStyle = origGetComputedStyle;
      const containPicker = createModelPicker(makePickerPorts(stubCase.list));
      containPicker.toggle(new MouseEvent('click'));
      expect(stubReads).toBe(1);
      containPicker.destroy();
    } finally {
      document.body.style.transform = '';
      Object.defineProperty(window, 'innerWidth', { configurable: true, value: origWidth });
      Object.defineProperty(window, 'innerHeight', { configurable: true, value: origHeight });
      window.requestAnimationFrame = origRaf;
      window.cancelAnimationFrame = origCaf;
      window.getComputedStyle = origGetComputedStyle;
    }
  });

  it('surfaces live provider quota health accurately across single-credential and multi-account pools', () => {
    const nowMs = 1_800_000_000_000;
    const resetMs = nowMs + 3_600_000;
    const doc: ModelRoutingDocument = {
      contract_version: 'tofu.model-routing/v2',
      revision: 9,
      creators: [
        { creator_id: 'google', name: 'Google' },
        { creator_id: 'deepseek', name: 'DeepSeek' },
      ],
      models: [
        { creator_id: 'google', model_id: 'gemini-4-neon', display_name: 'Gemini Neon', capabilities: ['text', 'thinking'], context_window: 1_048_576, quality_rank: 90 },
        { creator_id: 'google', model_id: 'gemini-api-only', display_name: 'Gemini API Only', capabilities: ['text'], context_window: 1_048_576, quality_rank: 50 },
        { creator_id: 'deepseek', model_id: 'deepseek-v4.1-flash', display_name: 'DeepSeek V4.1 Flash', capabilities: ['text', 'thinking'], context_window: 1_048_576, quality_rank: 50 },
      ],
      providers: [
        { provider_id: 'sub_credit_antigravity', name: 'Antigravity (Google) · API', scope: 'owner', brand: 'antigravity' },
        { provider_id: 'local_cli:antigravity', name: 'Antigravity (CLI)', scope: 'public', brand: 'antigravity' },
        { provider_id: 'opencode_go', name: 'OpenCode Go', scope: 'owner', brand: 'opencode' },
      ],
      provider_accesses: [
        { provider_access_id: 'pa_ag_api', provider_id: 'sub_credit_antigravity', enabled: true, quota_policy: {} },
        { provider_access_id: 'pa_ag_cli', provider_id: 'local_cli:antigravity', enabled: true, quota_policy: {} },
        { provider_access_id: 'pa_ocgo', provider_id: 'opencode_go', enabled: true, quota_policy: {} },
      ],
      connections: [
        { connection_id: 'c_ag_api', provider_access_id: 'pa_ag_api', protocol: 'openai', base_url: 'https://generativelanguage.googleapis.com/v1beta/openai', enabled: true, priority: 100, extra_headers: {} },
        { connection_id: 'c_ag_cli', provider_access_id: 'pa_ag_cli', protocol: 'local_cli', base_url: 'local-cli://antigravity', enabled: true, priority: 100, extra_headers: {} },
        { connection_id: 'c_ocgo', provider_access_id: 'pa_ocgo', protocol: 'openai', base_url: 'https://opencode.ai/inference/go/openai/v1', enabled: true, priority: 100, extra_headers: {} },
      ],
      credentials: [
        { credential_id: 'cred_ag_1', provider_access_id: 'pa_ag_api', kind: 'api_key', secret_reference: '', key_hint: 'ag***1', enabled: true, authorization: { connection_ids: ['c_ag_api'], models: [{ creator_id: 'google', model_id: 'gemini-4-neon' }, { creator_id: 'google', model_id: 'gemini-api-only' }] }, quota_policy: {} },
        { credential_id: 'cred_ag_cli', provider_access_id: 'pa_ag_cli', kind: 'local_identity', secret_reference: '', key_hint: 'Local CLI', enabled: true, authorization: { connection_ids: ['c_ag_cli'], models: [{ creator_id: 'google', model_id: 'gemini-4-neon' }] }, quota_policy: {} },
        { credential_id: 'cred_oc_healthy', provider_access_id: 'pa_ocgo', kind: 'api_key', secret_reference: '', key_hint: 'oc***1', enabled: true, authorization: { connection_ids: ['c_ocgo'], models: [{ creator_id: 'deepseek', model_id: 'deepseek-v4.1-flash' }] }, quota_policy: {} },
        { credential_id: 'cred_oc_exhausted', provider_access_id: 'pa_ocgo', kind: 'api_key', secret_reference: '', key_hint: 'oc***2', enabled: true, authorization: { connection_ids: ['c_ocgo'], models: [{ creator_id: 'deepseek', model_id: 'deepseek-v4.1-flash' }] }, quota_policy: {} },
      ],
      offerings: [
        { offering_id: 'off_neon_api', provider_access_id: 'pa_ag_api', identity_state: 'confirmed', model: { creator_id: 'google', model_id: 'gemini-4-neon' }, capabilities: ['text', 'thinking'], context_window: 1_048_576, enabled: true, priority: 100 },
        { offering_id: 'off_neon_cli', provider_access_id: 'pa_ag_cli', identity_state: 'confirmed', model: { creator_id: 'google', model_id: 'gemini-4-neon' }, capabilities: ['text', 'thinking'], context_window: 1_048_576, enabled: true, priority: 100 },
        { offering_id: 'off_only_api', provider_access_id: 'pa_ag_api', identity_state: 'confirmed', model: { creator_id: 'google', model_id: 'gemini-api-only' }, capabilities: ['text'], context_window: 1_048_576, enabled: true, priority: 100 },
        { offering_id: 'off_ds_ocgo', provider_access_id: 'pa_ocgo', identity_state: 'confirmed', model: { creator_id: 'deepseek', model_id: 'deepseek-v4.1-flash' }, capabilities: ['text', 'thinking'], context_window: 1_048_576, enabled: true, priority: 100 },
      ],
      deployments: [
        { deployment_id: 'd1', offering_id: 'off_neon_api', connection_id: 'c_ag_api', wire_model_id: 'models/gemini-4-neon', identity_confidence: 'high', probe_status: 'passed', priority: 100 },
        { deployment_id: 'd2', offering_id: 'off_neon_cli', connection_id: 'c_ag_cli', wire_model_id: 'gemini-4-neon-high', identity_confidence: 'high', probe_status: 'passed', priority: 50 },
        { deployment_id: 'd3', offering_id: 'off_only_api', connection_id: 'c_ag_api', wire_model_id: 'models/gemini-api-only', identity_confidence: 'high', probe_status: 'passed', priority: 100 },
        { deployment_id: 'd4', offering_id: 'off_ds_ocgo', connection_id: 'c_ocgo', wire_model_id: 'deepseek-v4.1-flash', identity_confidence: 'high', probe_status: 'passed', priority: 100 },
      ],
      revocation_history: [],
    };
    const health = {
      providers: {
        sub_credit_antigravity: {
          'cred:sub_credit_antigravity:cred_ag_1:': {
            activeIncident: true,
            admissible: false,
            cooledUntilMs: resetMs,
            detail: 'Your project has exceeded its monthly spending cap.',
            failureClass: 'quota_exhausted',
            status: 'exhausted',
          },
        },
        opencode_go: {
          'cred:opencode_go:cred_oc_exhausted:oa_2': {
            activeIncident: true,
            admissible: false,
            cooledUntilMs: resetMs,
            detail: 'Account 2 exhausted',
            failureClass: 'quota_exhausted',
            status: 'exhausted',
          },
        },
      },
    };

    const summary = summarizeProviderHealth(doc, health, nowMs);
    expect(summary.get('sub_credit_antigravity')?.status).toBe('exhausted');
    expect(summary.get('sub_credit_antigravity')?.admissible).toBe(false);
    // Multi-credential pool with one healthy credential must NOT be flagged exhausted.
    expect(summary.has('opencode_go')).toBe(false);
    expect(summary.has('local_cli:antigravity')).toBe(false);

    const origNow = Date.now;
    Date.now = () => nowMs;
    try {
      const models = projectModelPickerCatalog(doc, [], health);
      const neon = models.find(m => m.model_id === 'gemini-4-neon')!;
      const apiOnly = models.find(m => m.model_id === 'gemini-api-only')!;
      const ds = models.find(m => m.model_id === 'deepseek-v4.1-flash')!;

      // Dual-route model keeps row healthy (CLI backup available), marks API option exhausted.
      expect(neon.health).toBeUndefined();
      expect(neon.provider_options?.find(o => o.provider_id === 'sub_credit_antigravity')?.health?.status).toBe('exhausted');
      expect(neon.provider_options?.find(o => o.provider_id === 'local_cli:antigravity')?.health).toBeUndefined();
      // Single-route model on exhausted provider surfaces outage directly on the model row.
      expect(apiOnly.health?.status).toBe('exhausted');
      // Multi-account pool with healthy credential stays clean.
      expect(ds.health).toBeUndefined();

      // Provider menu shows exhausted dot + badge + auto-failover hint on Auto.
      document.body.innerHTML = '<div id="panel"><div id="list"></div><button id="chip"></button></div>';
      const list = document.getElementById('list')!;
      const panel = document.getElementById('panel')!;
      const chip = document.getElementById('chip')!;
      const menuCtrl = createProviderMenu(makePickerPorts(list), () => {}, { getPanel: () => panel });
      try {
        menuCtrl.open(chip, neon, 'click');
        const menu = document.getElementById('psProviderMenu')!;
        expect(menu.querySelector('.ps-dd-provider-dot--exhausted')).not.toBeNull();
        expect(menu.querySelector('.ps-dd-model-badge--exhausted')).not.toBeNull();
        const warnSubs = [...menu.querySelectorAll('.ps-dd-provider-menu-sub--warn')].map(el => el.textContent || '');
        expect(warnSubs.some(text => text.includes('Antigravity (CLI)'))).toBe(true);
        expect(warnSubs.some(text => text.includes('monthly spending cap'))).toBe(true);
      } finally {
        menuCtrl.close();
      }
    } finally {
      Date.now = origNow;
    }
  });
});
