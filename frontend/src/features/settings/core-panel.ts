/* ═══════════════════════════════════════════════════════════════════
   settings/core-panel.ts — settings panel core: switchSettingsTab,
   openSettings and _getAllModels. Routing load/CAS lives
   in model-routing-authority.ts; this entry publishes its retained bindings.

   Ported from retained settings/core_panel.js. Shared staged state stays in
   the retained settings.js owner and is reached through live registry
   accessors; tab populators owned by still-retained sections are invoked
   through the same registry.
   ═══════════════════════════════════════════════════════════════════ */

import { safeDeepClone } from '../../core/value-guards';
import { providerMayCarryFreeTier } from '../../core/model-free-policy';
import { featureRegistry } from '../../feature-registry';
import {activateIndependentSettingsTab} from './tab-activation';
import {syncAntigravityAccountTab} from './antigravity-card';
import {syncOpencodeAccountTab} from './opencode-card';
import {syncSubscriptionTab} from './subscription-navigation';
import {isMessagingPlatform, openMessagingPlatform} from './messaging-platforms';
import {repaintActiveHubSubtabs, resolveSettingsHub, syncSettingsHubSubtabs} from './hub-tabs';
import {goToWorkspace} from '../../application-shell/page-host';
import {notifyMcpSettingsVisibility} from './mcp-settings-reads';
import { loadModelRoutingAuthority, refreshCommittedModelRouting, persistModelRoutingNow } from './model-routing-authority';
import type { ModelRoutingAuthorityPorts, ModelRoutingModelRow } from './model-routing-authority';
import {beginSettingsReadSession, currentSettingsReadSession, type SettingsReadSession} from './panel-read-session';
import {loadServerConfig, type CoreServerConfig} from './server-config-reader';
import {renderSettingsDesktopCard, renderSettingsClientInfo} from './client-downloads';
import { _i18nLang, t } from '../../i18n';
import { resolveProviderIdentity, providerIdentityLabel } from '../../core/provider-identity';
import { ensureSettingsModalMounted } from './modal-mount';

interface ProjectedModelEntry {
  model: ModelRoutingModelRow & {
    creator_id?: string;
    offering_id?: string;
    pending_identity?: boolean;
    unregistered?: boolean;
    free_tier?: boolean;
    is_local_cli?: boolean;
  };
  provider: {
    id: string;
    provider_id: string;
    name: string;
    brand: string;
    enabled: boolean;
    free_tier?: boolean;
    is_local_cli?: boolean;
  };
  provIdx: number;
  modelIdx: number;
}

type CorePanelGlobals = Window & ModelRoutingAuthorityPorts & {
  Api?: {oauth?: {status(options: {signal?: AbortSignal; query?: Record<string, unknown>}): Promise<unknown>}};
  config?: Record<string, unknown>;
  _featureFlags?: {
    trading_enabled?: boolean;
    pptx_translate_enabled?: boolean;
    debug_mode?: boolean;
  };
  _getCurrentTheme?: () => string;
  _renderSettingsDesktopCard?: () => void;
  _refreshSystemPromptSummary?: () => void;
  _renderModelCatalogTab?: () => void;
  _renderModelRoutingTabs?: () => void;
  _renderPresetsTab?: (cfg?: unknown) => void;
  _populatePreferencesTab?: () => void;
  _refreshSttStatus?: () => void;
  _deactivateKnowledgeSettingsTab?: (tabId: string) => void;
  _preloadKnowledgeTab?: () => void;
  _populateDatabaseTab?: () => void;
  _populateSpeechTab?: (cfg?: unknown) => void;
  _beginSpeechTabLoad?: () => {complete(cfg?: unknown): void; fail(): void};
  _openCatpawSettings?: () => Promise<void>;
  _populateSkillsTab?: () => void;
  applySectionRequirements?: () => void;
  populateToolsInventory?: () => void;
  _loadOAuthStatus?: () => void;
  _populateSearchTab?: (cfg: unknown) => void;
  _populateNetworkTab?: (cfg: unknown) => void;
  _populateAdvancedTab?: (cfg: unknown) => void;
  _populateMtProviderSection?: (cfg: unknown) => void;
  _populateMcpTab?: () => void;
  // Shared staged settings state (retained settings.js owner).
  _stgPresets?: Record<string, unknown>;
  // Published bindings.
  closeSettings?: () => void;
  _setVal?: (id: string, value: unknown, prop?: string) => void;
  _getAllModels?: () => ProjectedModelEntry[];
  _loadModelRoutingAuthority?: (preserveDraft?: boolean) => Promise<unknown>;
  _persistModelRoutingNow?: () => Promise<unknown>;
  _refreshSubscriptionModelCatalog?: () => Promise<CoreServerConfig | null>;
  switchSettingsTab?: (tabId: string) => void;
  openSettings?: () => void;
};

function globals(): CorePanelGlobals {
  return featureRegistry as unknown as CorePanelGlobals;
}

// One assembly map owns both initial edit protection and config projection.
const configSections = [
  ['preset', '_renderPresetsTab'], ['search', '_populateSearchTab'],
  ['network', '_populateNetworkTab'], ['advanced', '_populateAdvancedTab'],
  ['translate', '_populateMtProviderSection'],
] as const;

// ══════════════════════════════════════════════════════
//  Helpers
// ══════════════════════════════════════════════════════

/** Project available v2 Offerings into the legacy-shaped rows still consumed
 * by visibility/default selectors. No provider configuration is reconstructed. */
function getAllModels(): ProjectedModelEntry[] {
  const result: ProjectedModelEntry[] = [];
  const routing = globals()._stgModelRouting;
  if (!routing) return result;
  const providers = new Map((routing.providers || []).map((row) => [row.provider_id, row] as const));
  const accesses = new Map((routing.provider_accesses || []).map((row) => [row.provider_access_id, row] as const));
  const baseUrls = new Map<string, string[]>();
  const localCliAccessIds = new Set<string>();
  for (const connection of routing.connections || []) {
    if (!connection.provider_access_id) continue;
    if (connection.protocol === 'local_cli' && connection.enabled !== false) {
      localCliAccessIds.add(connection.provider_access_id);
    }
    if (!connection.base_url) continue;
    const urls = baseUrls.get(connection.provider_access_id) || [];
    urls.push(connection.base_url);
    baseUrls.set(connection.provider_access_id, urls);
  }
  const models = new Map((routing.models || []).map((row) => [
    (row.creator_id || '') + '\0' + (row.model_id || ''), row,
  ] as const));
  const suppliedOfferingIds = new Set<string>();
  const freeDeploymentOfferingIds = new Set<string>();
  for (const dep of routing.deployments || []) {
    suppliedOfferingIds.add(dep.offering_id);
    if (dep.free_tier) freeDeploymentOfferingIds.add(dep.offering_id);
  }
  (routing.offerings || []).forEach((offering, offeringIndex) => {
    const access = accesses.get(offering.provider_access_id);
    const provider = access && providers.get(access.provider_id);
    if (!access || !provider || access.enabled === false || offering.stale ||
        offering.enabled === false || !suppliedOfferingIds.has(offering.offering_id)) return;
    const isLocalCli = localCliAccessIds.has(access.provider_access_id)
      || provider.provider_id.startsWith('local_cli:');
    const isFree = providerMayCarryFreeTier(provider.provider_id, isLocalCli)
      && (Boolean(offering.free_tier || offering.service_tier === 'free')
        || freeDeploymentOfferingIds.has(offering.offering_id));
    const ref = offering.model || {};
    const official = offering.identity_state !== 'pending_identity'
      ? models.get((ref.creator_id || '') + '\0' + (ref.model_id || ''))
      : undefined;
    if (official && official.registration_state === 'disabled') return;
    const pendingModelId = String(offering.pending_model_id || '').trim();
    if (!official && !pendingModelId) return;
    const projectedModel = official
      ? Object.assign({}, official, {
          model_id: official.model_id,
          creator_id: official.creator_id,
          capabilities: offering.capabilities || [],
          offering_id: offering.offering_id,
          pending_identity: false,
          unregistered: Boolean(official.registration_state && official.registration_state !== 'ready'),
          free_tier: isFree,
          is_local_cli: isLocalCli,
        })
      : {
          model_id: pendingModelId,
          display_name: pendingModelId,
          creator_id: '',
          capabilities: offering.capabilities || ['text'],
          offering_id: offering.offering_id,
          pending_identity: true,
          unregistered: true,
          free_tier: isFree,
          is_local_cli: isLocalCli,
        };
    const identity = resolveProviderIdentity({
      providerId: provider.provider_id, name: provider.name,
      displayName: access.display_name, brand: provider.brand,
      baseUrls: baseUrls.get(access.provider_access_id) || [],
    });
    const projectedProvider = {
      id: provider.provider_id,
      provider_id: provider.provider_id,
      name: providerIdentityLabel(identity, t),
      brand: identity.brand,
      enabled: (access.enabled as boolean | undefined) !== false,
      free_tier: isFree,
      is_local_cli: isLocalCli,
    };
    result.push({
      model: projectedModel,
      provider: projectedProvider,
      provIdx: 0,
      modelIdx: offeringIndex,
    });
  });
  return result;
}

function setVal(id: string, value: unknown, prop?: string): void {
  const el = document.getElementById(id);
  if (!el) return;
  if (prop === 'checked') {
    if (el instanceof HTMLInputElement) el.checked = !!value;
  } else if (el instanceof HTMLInputElement
      || el instanceof HTMLSelectElement
      || el instanceof HTMLTextAreaElement) {
    el.value = value as string;
  }
}

// ══════════════════════════════════════════════════════
//  Tab switching & config loading
// ══════════════════════════════════════════════════════

function syncSettingsTabPicker(): void {
  const picker = document.querySelector<HTMLSelectElement>('#settingsTabSelect');
  if (!picker?.parentElement) return;

  const options = document.createDocumentFragment();
  let group: HTMLOptGroupElement | null = null;
  let selected = '';
  for (const item of picker.parentElement.querySelectorAll<HTMLElement>('.settings-tab-group, .settings-tab[data-tab]')) {
    const label = item.textContent?.trim() ?? '';
    if (item.classList.contains('settings-tab-group')) {
      group = document.createElement('optgroup');
      group.label = label;
      options.append(group);
      continue;
    }
    const tab = item.dataset.tab;
    if (!tab || item.hidden) continue;
    (group ?? options).append(new Option(label, tab));
    if (item.classList.contains('active')) selected = tab;
  }
  picker.replaceChildren(options);
  picker.value = selected;
}

function switchSettingsTab(tabId: string): void {
  // Knowledge Studio is a top-level workspace (`#/knowledge`); legacy deep links redirect cleanly.
  if (tabId === 'knowledge') {
    const bridge = globals();
    bridge.closeSettings?.();
    goToWorkspace('knowledge');
    return;
  }
  ensureSettingsModalMounted();
  // Chat platforms are sections of the 消息平台 tab; their old tab ids (deep links) open it there.
  if (isMessagingPlatform(tabId)) {
    switchSettingsTab('messaging');
    openMessagingPlatform(tabId);
    return;
  }
  const { navTab, panelTab, hub } = resolveSettingsHub(tabId);
  const bridge = globals();
  bridge._deactivateKnowledgeSettingsTab?.(panelTab);
  document.querySelectorAll<HTMLElement>('.settings-tab').forEach((tab) => {
    const active = tab.dataset.tab === navTab;
    tab.classList.toggle('active', active);
    if (active) tab.setAttribute('aria-current', 'true');
    else tab.removeAttribute('aria-current');
  });
  setVal('settingsTabSelect', navTab);
  syncSettingsHubSubtabs(hub, panelTab, switchSettingsTab);
  document.querySelectorAll('.settings-tab-panel').forEach((panel) => {
    panel.classList.toggle('active', panel.id === 'settingsTab_' + panelTab);
  });
  notifyMcpSettingsVisibility();
  syncAntigravityAccountTab(panelTab);
  syncOpencodeAccountTab(panelTab);
  syncSubscriptionTab(panelTab);
  activateIndependentSettingsTab(panelTab);
  if (panelTab === 'speech' && typeof bridge._refreshSttStatus === 'function') {
    bridge._refreshSttStatus();
  }

  /* The 模型 tab is a read-only registry view: repaint on activation so it
   * always reflects the current staged authority, even if a future flow
   * mutates creators/models and forgets ``_renderModelRoutingTabs()``. The
   * Providers tab must NOT do this — its cards hold unsaved credential input
   * that a repaint would drop. */
  if (panelTab === 'models' && typeof bridge._renderModelCatalogTab === 'function') {
    bridge._renderModelCatalogTab();
  }
}

async function refreshSubscriptionCatalogs(session: SettingsReadSession): Promise<void> {
  const bridge = globals();
  try {
    // One explicit owner-initiated status read settles every connected
    // subscription's /models supply before the authority is read.
    await bridge.Api?.oauth?.status({
      signal: session.scope.signal,
      query: {provider: 'codex'},
    });
  } catch (error) {
    bridge.debugLog?.('[Settings] Subscription catalog refresh failed: ' + String(error), 'warning');
  }
}

// Track which #settingsModal elements already have hover/focus chunk preloading bound.
const preloadedModals = new WeakSet<HTMLElement>();

function bindSettingsTabIntentPreload(): void {
  const modal = document.getElementById('settingsModal');
  if (!(modal instanceof HTMLElement) || preloadedModals.has(modal)) return;
  preloadedModals.add(modal);
  const onIntent = (event: Event) => {
    const raw = event.target as { closest?: (selector: string) => Element | null } | null;
    const target = typeof raw?.closest === 'function' ? raw.closest('.settings-tab[data-tab]') : null;
    if (target instanceof HTMLElement && target.dataset.tab === 'knowledge') {
      globals()._preloadKnowledgeTab?.();
    }
  };
  modal.addEventListener('pointerover', onIntent, {passive: true});
  modal.addEventListener('focusin', onIntent, {passive: true});
}

function refreshSubscriptionModelCatalog(session = currentSettingsReadSession()): Promise<CoreServerConfig | null> {
  const bridge = globals();
  return Promise.all([
    loadServerConfig(session, {force: true}),
    refreshCommittedModelRouting(),
  ]).then((results) => {
    const cfg = results[0];
    if (!cfg || session && !session.isCurrent()) return null;
    if (typeof bridge._renderModelRoutingTabs === 'function') bridge._renderModelRoutingTabs();
    if ((!session || session.isCurrent()) && typeof bridge._renderPresetsTab === 'function') {
      bridge._renderPresetsTab(cfg);
    }
    return cfg;
  });
}

function openSettings(): void {
  ensureSettingsModalMounted();
  // These fields are populated by this opening's miscellaneous-config read.
  // Keep prior-opening values inert until they represent the loaded config.
  const session = beginSettingsReadSession(configSections
    .map(([tab]) => document.getElementById('settingsTab_' + tab))
    .filter((panel): panel is HTMLElement => panel instanceof HTMLElement));
  const bridge = globals();
  const config = (bridge.config || {}) as Record<string, unknown>;
  // ── General tab: populate from local config ──
  setVal('settingSystem', config.systemPrompt || '');
  if (document.getElementById('settingSystemPromptMode')) {
    setVal('settingSystemPromptMode', (config.systemPromptMode === 'replace') ? 'replace' : 'append');
  }
  const spbEl = document.getElementById('settingSystemDisabledBlocks');
  if (spbEl) {
    const blocks = config.systemPromptBlocks as { disabled?: unknown[] } | undefined;
    const disabled = (blocks && Array.isArray(blocks.disabled)) ? blocks.disabled : [];
    setVal('settingSystemDisabledBlocks', JSON.stringify(disabled));
  }
  if (typeof bridge._refreshSystemPromptSummary === 'function') bridge._refreshSystemPromptSummary();

  // Default thinking depth
  setVal('settingDefaultThinkingDepth', config.defaultThinkingDepth || 'off');

  // Language selector sync
  setVal('settingLanguage', _i18nLang || 'zh');

  // Trading module toggle. No restart hint: the flag is enforced live by the
  // plugin (request-time guard + per-pass check in its background workers), so
  // a flip takes effect immediately — see tofu_trading/gate.py.
  setVal('settingTradingEnabled', !!bridge._featureFlags?.trading_enabled, 'checked');

  // PPTX translate module toggle
  setVal('settingPptxTranslateEnabled', !!bridge._featureFlags?.pptx_translate_enabled, 'checked');

  // Debug mode toggle
  setVal('settingDebugMode', !!bridge._featureFlags?.debug_mode, 'checked');

  // Auto-generate conversation title toggle — defaults to false (manual)
  setVal('settingAutoGenerateTitle', !!config.autoGenerateTitle, 'checked');

  // Input send mode — defaults to 'enter'
  if (document.getElementById('settingInputSendMode')) {
    setVal('settingInputSendMode', (config.inputSendMode === 'ctrl_enter') ? 'ctrl_enter' : 'enter');
  }

  // Theme picker sync
  const ct = bridge._getCurrentTheme ? bridge._getCurrentTheme() : '';
  document.querySelectorAll('.theme-option').forEach((el) => {
    el.classList.toggle('active', (el as HTMLElement).dataset.theme === ct);
  });

  switchSettingsTab('general');
  syncSettingsTabPicker();
  const tabPicker = document.querySelector<HTMLSelectElement>('#settingsTabSelect');
  if (tabPicker) {
    const options = {signal: session.scope.signal};
    tabPicker.addEventListener('change', () => switchSettingsTab(tabPicker.value), options);
    window.addEventListener('tofu:language-change', () => {
      syncSettingsTabPicker();
      repaintActiveHubSubtabs(switchSettingsTab);
    }, options);
  }
  /* Degraded-section contract: hide the controls of any block whose JS
   * dependency is absent (stale bundle) and show its "needs restart" notice,
   * so no section can look usable while being dead. Runs AFTER the pickers
   * above so a block that DID render is not wrongly degraded. */
  if (typeof bridge.applySectionRequirements === 'function') bridge.applySectionRequirements();
  const speechLoad = bridge._beginSpeechTabLoad?.();
  document.getElementById('settingsModal')?.classList.add('open');
  bindSettingsTabIntentPreload();
  const statusHint = document.getElementById('settingsStatusHint');
  if (statusHint) statusHint.textContent = t('settings.loadingConfig');

  // Show loading states only on cold first load (when no prior routing authority
  // has been staged yet). On reopen, immediately repaint cached routing views
  // while the fresh authoritative read reconciles in place.
  const provList = document.getElementById('stgProviderList');
  const modelCatalog = document.getElementById('stgModelCatalog');
  const presetTable = document.getElementById('stgPresetTable');
  if (bridge._stgModelRouting && typeof bridge._renderModelRoutingTabs === 'function') {
    bridge._renderModelRoutingTabs();
  } else {
    if (provList) provList.innerHTML = '<p class="stg-loading">' + t('settings.loadingConfig') + '</p>';
    if (modelCatalog) modelCatalog.innerHTML = '<p class="stg-loading">' + t('settings.loadingConfig') + '</p>';
  }
  if (presetTable && (!bridge._stgModelRouting || !presetTable.children.length || presetTable.querySelector('.stg-loading, .stg-empty'))) {
    presetTable.innerHTML = '<p class="stg-loading">' + t('settings.loading') + '</p>';
  }

  // Prioritize critical-path config and routing reads ahead of secondary OAuth
  // usage/quota and client-download reads so HTTP/1.1 connection slots serve
  // interactive editor tabs first. Deferring secondary panel loads by one
  // microtask lets loadServerConfig's own microtask dispatch its fetch first.
  const serverConfigPromise = loadServerConfig(session);
  let modelRoutingSettled = false;
  const modelRoutingLoad = refreshSubscriptionCatalogs(session)
    .then(() => loadModelRoutingAuthority())
    .finally(() => { modelRoutingSettled = true; });

  renderSettingsClientInfo(session);
  renderSettingsDesktopCard(session);
  void Promise.resolve().then(() => {
    if (!session.isCurrent()) return;
    bridge._loadOAuthStatus?.();
    void bridge._openCatpawSettings?.();
  });

  void serverConfigPromise.then(async (cfg) => {
    if (!session.isCurrent()) return;
    if (!cfg) {
      await modelRoutingLoad;
      if (!session.isCurrent()) return;
      session.completeLoading(false);
      speechLoad?.fail();
      const hint = document.getElementById('settingsStatusHint');
      if (hint) hint.textContent = t('settings.serverConfigFailed');
      if (provList) provList.innerHTML = '<p class="stg-empty">' + t('settings.loadingFailed') + '</p>';
      if (modelCatalog) modelCatalog.innerHTML = '<p class="stg-empty">' + t('settings.loadingFailed') + '</p>';
      if (presetTable) presetTable.innerHTML = '<p class="stg-empty">加载模型预设失败。</p>';
      bridge.debugLog?.('[Settings] Config load failed — provider list and preset table set to error state', 'warning');
      return;
    }
    bridge._stgPresets = safeDeepClone(cfg.presets || {});
    // Non-routing config tabs (Search, Network, Advanced, Feishu, Translate)
    // depend only on server config. Populate and unlock them as soon as server
    // config arrives rather than blocking on upstream subscription discovery.
    let populatedNonRouting = false;
    if (!modelRoutingSettled) {
      for (const [tab, populate] of configSections) {
        if (tab === 'preset') continue;
        if (!session.isCurrent()) return;
        bridge[populate]?.(cfg);
        const panel = document.getElementById('settingsTab_' + tab);
        if (panel) {
          panel.setAttribute('aria-busy', 'false');
          panel.removeAttribute('inert');
        }
      }
      populatedNonRouting = true;
    }
    await modelRoutingLoad;
    if (!session.isCurrent()) return;
    if (typeof bridge._renderModelRoutingTabs === 'function') bridge._renderModelRoutingTabs();
    for (const [tab, populate] of configSections) {
      if (populatedNonRouting && tab !== 'preset') continue;
      if (!session.isCurrent()) return;
      bridge[populate]?.(cfg);
    }
    if (speechLoad) {
      if (bridge._stgModelRouting) speechLoad.complete(cfg);
      else speechLoad.fail();
    } else bridge._populateSpeechTab?.(cfg);
    const ready = !!bridge._stgModelRouting;
    const hint = document.getElementById('settingsStatusHint');
    if (hint && !ready) hint.textContent = bridge._stgModelRoutingLoadError || t('settings.loadingFailed');
    else if (hint?.textContent === t('settings.loadingConfig')) hint.textContent = '';
    session.completeLoading(ready);
  }).catch(error => {
    if (!session.isCurrent()) return;
    session.completeLoading(false);
    speechLoad?.fail();
    const hint = document.getElementById('settingsStatusHint');
    if (hint) hint.textContent = t('settings.serverConfigFailed');
    bridge.debugLog?.('[Settings] Initial presentation failed: ' + String(error), 'error');
  });
}

const bridge = globals();
bridge._setVal = setVal;
bridge._getAllModels = getAllModels;
bridge._loadModelRoutingAuthority = loadModelRoutingAuthority;
bridge._persistModelRoutingNow = persistModelRoutingNow;
bridge._refreshSubscriptionModelCatalog = refreshSubscriptionModelCatalog;
bridge.switchSettingsTab = switchSettingsTab;
bridge.openSettings = openSettings;
bridge._renderSettingsDesktopCard = renderSettingsDesktopCard;
