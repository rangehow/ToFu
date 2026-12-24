import '../styles/settings/settings.generated.css';
import '../styles/application/06-settings-modal-shell.css';
import '../styles/application/07-settings-providers-onboarding.css';
import { invokeFeatureEntry, type FeatureCallable } from '../runtime-bridge';
import './settings/tools-inventory.css';
import './settings/settings-comfort.css';
import { getRuntimeService, setRuntimeService } from '../runtime/app-runtime.js';
import { attachLazyEndpoints } from '../api/endpoint-registry/attach';
import { createChannelsEndpoints } from '../api/endpoint-registry/channels';
import { createDatabasePanelEndpoints } from '../api/endpoint-registry/database-panel';
import { createKeysEndpoints } from '../api/endpoint-registry/keys';
import { createMcpEndpoints } from '../api/endpoint-registry/mcp';
import { createOauthEndpoints } from '../api/endpoint-registry/oauth';
import { createWebhooksEndpoints } from '../api/endpoint-registry/webhooks';
import { featureRegistry } from '../feature-registry';
import { modelPricePresentation } from './settings/model-price-localization';

import { manualMatrixProbe } from './settings/manual-matrix-probe';
import { jumpToSetting } from './settings/setting-jump';

import { mountRequestNameEditors, planRequestNameFaces, suggestedRequestNames } from './settings/provider-request-names';
import { openRequestNamePanel, requestNameDraftFrom } from './settings/provider-request-name-panel';
import { syncCloudCatalog } from './model-catalog/api';
import { createProviderTemplatePicker } from './settings/provider-template-picker';
import { openCustomProviderDialog } from './settings/provider-custom-dialog';
import { classifyProviderSource } from './settings/provider-source';
import { openSubscriptionDetail } from './settings/subscription-navigation';
import { mountProviderReasoningEditors } from './settings/reasoning-editor';
import { brandIconHtml } from '../core/model-brand-icons';
import type {
  CompiledProviderBundle,
  ModelRoutingMediaPricing,
  ProviderProbeResponse,
  ProviderTemplateCompileResponse,
} from '../api/api-v1-model-routing.generated';
import { _i18nLang, t } from '../i18n';
import { capabilityLabel, mediaPriceSummary } from './model-catalog/kinds';
import type { I18nKey } from '../i18n';
import './settings/section-requires';
import './settings/private-hosts';
import './settings/site-packs';
import './settings/search-gateway';
import './settings/browser-access';
import './settings/devices-defaults';
import './settings/network-remote-access';
import './settings/speech';
import './settings/catpaw-settings';
import './settings/kimi-code-login';
import './settings/subscription-plans';
import './settings/credentials-vault';
import './settings/auth-sources';
import './settings/model-catalog-tab';
import './settings/model-routing-sync';
import './settings/system-prompt-editor';
import './settings/visibility-defaults';
import './settings/save-export';
import './settings/local-deploy';
import './settings/database';
import './settings/edition';
import './settings/github-channel';
import './settings/bot-channel';
import './settings/messaging-platforms';
import './settings/core-panel';
import './settings/tools-inventory';
import './settings/developer-integrations';
import './settings/knowledge-tab';
import '../runtime/settings-presenters.generated.js';

const settingsApiRoot = getRuntimeService('Api');
attachLazyEndpoints(settingsApiRoot, 'oauth', createOauthEndpoints);
attachLazyEndpoints(settingsApiRoot, 'channels', createChannelsEndpoints);
attachLazyEndpoints(settingsApiRoot, 'mcp', createMcpEndpoints);
attachLazyEndpoints(settingsApiRoot, 'keys', createKeysEndpoints);
attachLazyEndpoints(settingsApiRoot, 'webhooks', createWebhooksEndpoints);
attachLazyEndpoints(settingsApiRoot, 'databasePanel', createDatabasePanelEndpoints);

const settingsCompatibility = featureRegistry;
setRuntimeService('modelPricePresentation', modelPricePresentation);

function priceDisplayRates(): Record<string, unknown> {
  const policy = (featureRegistry as unknown as {
    _modelPriceDisplayPolicy?: { usd_rates?: unknown };
  })._modelPriceDisplayPolicy;
  return policy?.usd_rates && typeof policy.usd_rates === 'object'
    ? policy.usd_rates as Record<string, unknown> : { USD: 1 };
}

// The retained supply matrix labels capability chips and media reference
// prices with the Models tab's presentation owner instead of its own copy.
setRuntimeService('modelCapabilityLabel', capabilityLabel);
setRuntimeService('modelMediaPriceSummary', (pricing: ModelRoutingMediaPricing | null | undefined) => (
  mediaPriceSummary(pricing, (value) => modelPricePresentation.formatForUi(
    value, pricing?.currency ?? 'USD', _i18nLang, priceDisplayRates()))));

setRuntimeService('manualMatrixProbe', manualMatrixProbe);
setRuntimeService('jumpToSetting', jumpToSetting);
setRuntimeService('mountProviderReasoningEditors', mountProviderReasoningEditors);
setRuntimeService('mountRequestNameEditors', mountRequestNameEditors);
// Request-name panel: edits the wire id AND the headers that select its
// route. A plain prompt cannot express a per-request-name selector header,
// which is what a gateway needing x-context-provider requires.
setRuntimeService('openRequestNamePanel', openRequestNamePanel);
setRuntimeService('requestNameDraftFrom', requestNameDraftFrom);
setRuntimeService('planProviderRequestNames', async (models: Array<{model_id: string}>, urls: string[]) => {
  const response = await providerTemplateApi().templates();
  const templates = (Array.isArray(response) ? response : (response as {items?: unknown})?.items) as import('./settings/provider-template-picker').ProviderTemplate[] | undefined;
  return Object.fromEntries(models.map(model => [model.model_id, suggestedRequestNames(model.model_id, urls, templates ?? [])]));
});
// Which Connection each request name must be sent over. A wire id pinned by a
// template face (aigc kunlun) answers only on that face, so this is what keeps
// a newly added request name routable instead of merely present in the matrix.
setRuntimeService('planProviderRequestNameFaces', async (names: string[], urls: string[]) => {
  const response = await providerTemplateApi().templates();
  const templates = (Array.isArray(response) ? response : (response as {items?: unknown})?.items) as import('./settings/provider-template-picker').ProviderTemplate[] | undefined;
  return planRequestNameFaces(names, urls, templates ?? []);
});

let selectProviderTemplate: (key: string) => void = () => undefined;
let stageProviderTemplate: (bundle: CompiledProviderBundle, key: string,
  listing?: {listed: number; imported: number}) => Promise<boolean> = async () => false;
const providerTemplateApi = () => (featureRegistry.Api as { providers: {
  templates(): Promise<unknown>;
  compileTemplate(key: string): Promise<ProviderTemplateCompileResponse>;
  probe(baseUrl: string, apiKey: string, path: string): Promise<ProviderProbeResponse>;
} }).providers;
const providerTemplatePicker = createProviderTemplatePicker({
  document,
  translate: (key) => t(key as I18nKey, {} as never),
  load: () => providerTemplateApi().templates(),
  select: (key) => { selectProviderTemplate(key); },
  iconHtml: (brand) => brandIconHtml(brand, 22),
  syncTemplates: () => syncCloudCatalog({ force: true }),
  discover: async (key, apiKey, current) => {
    const compiled = (await providerTemplateApi().compileTemplate(key))?.provider_bundle;
    if (!current()) return;
    const baseUrl = compiled?.connections?.[0]?.base_url;
    if (!compiled || !baseUrl) throw new Error('Provider template has no connection endpoint');
    const result = await providerTemplateApi().probe(baseUrl, apiKey, '');
    if (!current()) return;
    if (!result?.provider_bundle || !result.model_count) throw new Error('Discovery unavailable');
    const bundle = result.provider_bundle;
    // Preserve the chosen operator's presentation, not an inferred model vendor.
    if (bundle.provider && compiled.provider) {
      bundle.provider.name = compiled.provider.name;
      bundle.provider.brand = compiled.provider.brand;
    }
    if (bundle.provider_access && compiled.provider_access) {
      bundle.provider_access.display_name = compiled.provider_access.display_name;
    }
    const listing = {listed: result.listed_model_count ?? result.model_count, imported: result.model_count};
    if (!await stageProviderTemplate(bundle, apiKey, listing)) throw new Error('Provider not saved');
  },
});
setRuntimeService('_toggleProviderTemplatePicker', (trigger: HTMLElement, select: (key: string) => void,
  stage: typeof stageProviderTemplate) => {
  selectProviderTemplate = select;
  stageProviderTemplate = stage;
  providerTemplatePicker.toggle(trigger);
});
setRuntimeService('_destroyProviderTemplatePicker', providerTemplatePicker.destroy);
setRuntimeService('_refreshOpenProviderTemplatePicker', providerTemplatePicker.refreshIfOpen);
setRuntimeService('_openCustomProviderDialog', openCustomProviderDialog);
setRuntimeService('_classifyProviderSource', classifyProviderSource);
setRuntimeService('_openSubscriptionFromProvider', (subscriptionId: string) => {
  const switcher = (featureRegistry as unknown as { switchSettingsTab?: (tabId: string) => void }).switchSettingsTab;
  switcher?.('oauth');
  openSubscriptionDetail(subscriptionId);
});
setRuntimeService('_openProviderFromSubscription', (providerId: string) => {
  const registry = featureRegistry as unknown as {
    switchSettingsTab?: (tabId: string) => void;
    _setProviderSourceFilter?: (role: string) => void;
    _hydrateModelRoutingProviderCard?: (card: HTMLElement) => void;
  };
  registry.switchSettingsTab?.('api');
  registry._setProviderSourceFilter?.('all');
  const cards = Array.from(document.querySelectorAll<HTMLDetailsElement>('.stg-provider-card-v2'));
  const target = cards.find(card => card.dataset.providerId === providerId);
  if (target) {
    target.open = true;
    registry._hydrateModelRoutingProviderCard?.(target);
    target.scrollIntoView({behavior: 'smooth', block: 'start'});
  }
});

// Creator/Model is a lazy, typed, read-only Settings owner. The retained
// adapter passes only the v2 document; the feature's public type intentionally
// omits every Provider/Offering/Deployment field.
let modelCatalogPanel: Promise<typeof import('./model-catalog/panel')> | null = null;

function ensureModelCatalogPanel() {
  if (!modelCatalogPanel) {
    modelCatalogPanel = import('./model-catalog/panel').catch((err) => {
      modelCatalogPanel = null;
      throw err;
    });
  }
  return modelCatalogPanel;
}

function renderModelCatalogPanel(documentValue: unknown,
  stageReasoning?: Parameters<typeof import('./model-catalog/panel').renderModelCatalogPanel>[1]): void {
  void ensureModelCatalogPanel().then((owner) => {
    owner.renderModelCatalogPanel(documentValue as Parameters<typeof owner.renderModelCatalogPanel>[0], stageReasoning);
  }).catch((err) => {
    console.warn('[Settings] failed to load model catalog panel', err);
  });
}

function setModelCatalogSearch(value: unknown): void {
  void ensureModelCatalogPanel().then((owner) => owner.setModelCatalogSearch(value)).catch(() => {});
}

function destroyModelCatalogPanel(): void {
  if (!modelCatalogPanel) return;
  void modelCatalogPanel.then((owner) => owner.destroyModelCatalogPanel()).catch(() => {});
}

/* Live-sync hook: drop the panel's cached AA block so the repaint after a
 * model_routing.changed hint refetches scores once. No-op until the panel
 * chunk has loaded. */
function invalidateModelCatalogAaScores(): void {
  if (!modelCatalogPanel) return;
  void modelCatalogPanel.then((owner) => owner.invalidateModelCatalogAaScores()).catch(() => {});
}

setRuntimeService('_renderModelCatalogPanel', renderModelCatalogPanel);
setRuntimeService('_setModelCatalogSearchOwner', setModelCatalogSearch);
setRuntimeService('_destroyModelCatalogPanel', destroyModelCatalogPanel);
setRuntimeService('_invalidateModelCatalogAaScores', invalidateModelCatalogAaScores);

// Capability & Authorization Center and Multi-Client Center stay lazily loaded
// behind dynamic imports so startup bundle cost remains unaffected.
let accessCenterModule: Promise<typeof import('./settings/access-center')> | null = null;
let accessCenterGeneration = 0;

function ensureAccessCenter() {
  if (!accessCenterModule) {
    accessCenterModule = import('./settings/access-center').catch((err) => {
      accessCenterModule = null;
      throw err;
    });
  }
  return accessCenterModule;
}

const populateAccessTabLazy = (): void => {
  const gen = ++accessCenterGeneration;
  void ensureAccessCenter().then((owner) => {
    if (gen !== accessCenterGeneration) return;
    return owner.populateAccessTab();
  }).catch((err) => {
    console.warn('[Settings] failed to load access center', err);
  });
};

const destroyAccessTabLazy = (): void => {
  accessCenterGeneration += 1;
  if (!accessCenterModule) return;
  void accessCenterModule.then((owner) => owner.destroyAccessTab()).catch(() => {});
};

featureRegistry._populateAccessTab = populateAccessTabLazy;
featureRegistry._destroyAccessTab = destroyAccessTabLazy;
setRuntimeService('_populateAccessTab', populateAccessTabLazy);
setRuntimeService('_destroyAccessTab', destroyAccessTabLazy);

let clientsCenterModule: Promise<typeof import('./settings/clients-center')> | null = null;
let clientsCenterGeneration = 0;

function ensureClientsCenter() {
  if (!clientsCenterModule) {
    clientsCenterModule = import('./settings/clients-center').catch((err) => {
      clientsCenterModule = null;
      throw err;
    });
  }
  return clientsCenterModule;
}

const populateClientsTabLazy = (): void => {
  const gen = ++clientsCenterGeneration;
  void ensureClientsCenter().then((owner) => {
    if (gen !== clientsCenterGeneration) return;
    return owner.populateClientsTab();
  }).catch((err) => {
    console.warn('[Settings] failed to load clients center', err);
  });
};

const destroyClientsTabLazy = (): void => {
  clientsCenterGeneration += 1;
  if (!clientsCenterModule) return;
  void clientsCenterModule.then((owner) => owner.destroyClientsTab()).catch(() => {});
};

featureRegistry._populateClientsTab = populateClientsTabLazy;
featureRegistry._destroyClientsTab = destroyClientsTabLazy;
setRuntimeService('_populateClientsTab', populateClientsTabLazy);
setRuntimeService('_destroyClientsTab', destroyClientsTabLazy);

for (const name of [
  '_destroyPrivateHosts', '_destroyBrowserAccess',
  '_destroySpeechTab',
  '_destroyCredentialsVault', '_destroyAuthSources',
] as const) {
  const service = settingsCompatibility[name];
  if (typeof service === 'function') setRuntimeService(name, service);
}

window.addEventListener('tofu:language-change', () => {
  const modal = document.getElementById('settingsModal');
  if (!modal?.classList.contains('open')) return;
  for (const name of ['_renderMcpCatalog', '_renderProvidersTab'] as const) {
    const repaint = settingsCompatibility[name];
    if (typeof repaint === 'function') {
      try { repaint(); } catch { /* panel state may not be initialized yet */ }
    }
  }
  if (modelCatalogPanel) {
    void modelCatalogPanel.then((owner) => owner.repaintModelCatalogPanel()).catch(() => {});
  }
});

export async function invoke(name: string, args: readonly unknown[], stub: FeatureCallable): Promise<unknown> {
  return invokeFeatureEntry('settings', name, args, stub);
}
