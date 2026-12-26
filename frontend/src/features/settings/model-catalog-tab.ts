/*
 * Models settings tab — Creator/Model facts and the shared reasoning baseline.
 *
 * Responsibility: own everything rendered into ``#settingsTab_models``
 * (static/settings_panels/models.html). The page answers exactly one
 * question: which official models exist and what reasoning they support,
 * grouped by Creator. Provider supply, credentials, offerings, deployments, aliases,
 * and routes never render here — the projection built below is a real data
 * boundary, not a view convention: the typed Model feature
 * (frontend/src/features/model-catalog/) receives only Creator/Model fields
 * even though the staged authority document holds the rest.
 *
 * The 服务商 (Providers) tab is the mirror image: the retained
 * settings/provider_render.js owns provider supply and never re-renders this
 * page. Flows that reload the v2 authority or mutate creators/models call
 * ``_renderModelRoutingTabs()`` so both pages repaint by name, not as a side
 * effect.
 */

import { request } from '../../api/transport';
import { featureRegistry } from '../../feature-registry';
import { escapeHtml } from '../../html-safety';
import { t } from '../../i18n';
import type {
  ModelRoutingInferenceProfile,
  ModelRoutingMediaPricing,
  ModelRoutingMediaProfile,
} from '../../api/api-v1-model-routing.generated';

const CATALOG_STATUS_PATH = '/api/v4/model-routing/catalog/status';
const CATALOG_SYNC_PATH = '/api/v4/model-routing/catalog/sync';

interface AutoDiscoverySummary {
  discovered_models?: number;
  upgraded_models?: number;
  confirmed_offerings?: number;
  surfaced_curated_offerings?: number;
  providers_scanned?: number;
  providers_failed?: number;
  catalog_version?: string | null;
  ran_at?: number | null;
}

interface AutoDiscoveryStatus {
  source?: string;
  feed_status?: string | null;
  feed_configured?: boolean;
  catalog_version?: string | null;
  catalog_digest?: string | null;
  synced_at?: number | null;
  signature_verified?: boolean;
  model_count?: number;
  pricing_count?: number;
  provider_template_count?: number;
  mcp_catalog_count?: number;
  skills_catalog_count?: number;
  last_error?: string | null;
  auto_discovery_enabled?: boolean;
  last_auto_sync_at?: number | null;
  last_live_discovery_at?: number | null;
  last_discovery_summary?: AutoDiscoverySummary | null;
}

interface AutoDiscoverySyncResponse {
  sync_outcome?: string;
  changed?: boolean;
  discovered_models?: number;
  upgraded_models?: number;
  confirmed_offerings?: number;
  surfaced_curated_offerings?: number;
  providers_scanned?: number;
  providers_failed?: number;
  revision?: number | null;
  status?: AutoDiscoveryStatus;
}

interface ModelCatalogPricing {
  input?: unknown;
  output?: unknown;
  currency?: unknown;
  unit?: unknown;
  cache_read?: unknown;
  cache_write?: unknown;
}

interface ModelCatalogModel {
  inference_profile?: ModelRoutingInferenceProfile;
  creator_id?: string;
  model_id?: string;
  display_name?: string;
  capabilities?: string[];
  context_window?: unknown;
  max_output_tokens?: unknown;
  quality_rank?: unknown;
  release_date?: string;
  registration_state?: 'pending_metadata' | 'pending_validation' | 'ready' | 'disabled';
  registration_issues?: string[];
  metadata_provenance?: string;
  list_pricing?: ModelCatalogPricing;
  official_pricing?: ModelCatalogPricing;
  media_pricing?: ModelRoutingMediaPricing;
  official_media_pricing?: ModelRoutingMediaPricing;
  media_profile?: ModelRoutingMediaProfile;
  official_media_profile?: ModelRoutingMediaProfile;
  lifecycle?: unknown;
}

interface ModelCatalogCreator {
  creator_id?: string;
  name?: string;
}

interface ModelCatalogRoutingDocument {
  contract_version?: string;
  creators?: ModelCatalogCreator[];
  models?: ModelCatalogModel[];
}

type ModelCatalogGlobals = Window & {
  _stgModelRouting?: ModelCatalogRoutingDocument | null;
  _stgModelRoutingLoadError?: string;
  _renderProvidersTab?: () => void;
  _renderModelCatalogPanel?: (documentValue: unknown, stageReasoning?:
    (creator: string, model: string, profile: ModelRoutingInferenceProfile) => void) => void;
  _setModelCatalogSearchOwner?: (value: unknown) => void;
  _brandSvg?: (brand: string, size: number) => string;
  _modelBrand?: (modelId: string, creatorId?: string) => string;
  _detectBrand?: (text: string) => string;
  _loadModelRoutingAuthority?: (preserveDraft?: boolean) => Promise<unknown>;
  _invalidateModelCatalogAaScores?: () => void;
  _renderModelRoutingTabs?: () => void;
  _renderModelCatalogTab?: () => void;
  _setModelCatalogSearch?: (value: unknown) => void;
  _refreshModelAutoDiscoveryBar?: () => void;
  _refreshOpenProviderTemplatePicker?: () => void;
};

function globals(): ModelCatalogGlobals {
  return featureRegistry as unknown as ModelCatalogGlobals;
}

function detach<T>(value: T | undefined): T | undefined {
  return value === undefined ? undefined : structuredClone(value);
}

/** Search text staged by the page's search box (data-tofu-action-input in
 *  static/settings_panels/models.html). Kept across re-renders so typing in
 *  either tab never drops the query. */
let _stgModelCatalogQuery = '';

let _autoDiscoveryStatus: AutoDiscoveryStatus | null = null;
let _autoDiscoveryLoaded = false;
let _autoDiscoveryLoadFailed = false;
let _autoDiscoveryBusy = false;
let _autoDiscoveryImporting = false;
let _autoDiscoveryToggleBusy = false;
let _autoDiscoveryNotice = '';
let _autoDiscoveryError = '';
let _autoDiscoveryGeneration = 0;
let _autoDiscoveryToggleFlight = 0;
let _autoDiscoverySyncFlight = 0;
let _autoDiscoveryImportFlight = 0;

function formatShortCatalogVersion(status: AutoDiscoveryStatus | null): string {
  if (!status) return t('modelCatalog.cloud.sourceBuiltin');
  if (status.source === 'cloud_overlay' && status.catalog_version) {
    return status.catalog_version;
  }
  const baseLabel = status.feed_status === 'builtin_with_live_registries'
    ? t('modelCatalog.cloud.sourceBuiltinLive')
    : t('modelCatalog.cloud.sourceBuiltin');
  const digest = typeof status.catalog_digest === 'string' ? status.catalog_digest.slice(0, 8) : '';
  return digest ? `${baseLabel} (${digest})` : baseLabel;
}

function formatDiscoveryCounts(
  counts: {
    discovered: number;
    upgraded: number;
    confirmed: number;
    surfaced: number;
    scanned: number;
    version: string;
  },
): string {
  const parts: string[] = [
    t('modelCatalog.autoDiscovery.summary', {
      discovered: counts.discovered,
      upgraded: counts.upgraded + counts.confirmed,
      version: counts.version,
    }),
  ];
  if (counts.surfaced > 0) {
    parts.push(t('modelCatalog.autoDiscovery.surfaced', { count: counts.surfaced }));
  }
  if (counts.scanned > 0) {
    parts.push(t('modelCatalog.autoDiscovery.scanned', { count: counts.scanned }));
  }
  return parts.join(' · ');
}

function formatEpochShort(epochSeconds: number | null | undefined): string {
  if (!epochSeconds || !Number.isFinite(epochSeconds)) return '';
  try {
    return new Date(epochSeconds * 1000).toLocaleString(document.documentElement.lang || undefined, {
      month: '2-digit',
      day: '2-digit',
      hour: '2-digit',
      minute: '2-digit',
    });
  } catch {
    return new Date(epochSeconds * 1000).toISOString().slice(5, 16).replace('T', ' ');
  }
}

async function fetchAutoDiscoveryStatus(): Promise<void> {
  const generation = ++_autoDiscoveryGeneration;
  _autoDiscoveryLoadFailed = false;
  try {
    const status = await request<AutoDiscoveryStatus>(CATALOG_STATUS_PATH);
    if (generation !== _autoDiscoveryGeneration) return;
    _autoDiscoveryStatus = status || null;
    _autoDiscoveryLoaded = true;
    _autoDiscoveryLoadFailed = false;
    renderAutoDiscoveryStrip();
  } catch {
    if (generation !== _autoDiscoveryGeneration) return;
    _autoDiscoveryLoaded = true;
    _autoDiscoveryLoadFailed = true;
    renderAutoDiscoveryStrip();
  }
}

async function toggleAutoDiscoveryPreference(enabled: boolean): Promise<void> {
  if (_autoDiscoveryToggleBusy) return;
  const statusGeneration = ++_autoDiscoveryGeneration;
  const flight = ++_autoDiscoveryToggleFlight;
  _autoDiscoveryToggleBusy = true;
  _autoDiscoveryError = '';
  renderAutoDiscoveryStrip();
  try {
    const result = await request<AutoDiscoverySyncResponse>(CATALOG_SYNC_PATH, {
      method: 'POST',
      json: { auto_discovery_enabled: enabled, settings_only: true },
    });
    if (statusGeneration === _autoDiscoveryGeneration && result?.status) {
      _autoDiscoveryStatus = result.status;
    }
    if (flight !== _autoDiscoveryToggleFlight) return;
    _autoDiscoveryLoadFailed = false;
    _autoDiscoveryNotice = enabled
      ? t('modelCatalog.autoDiscovery.enabledNotice')
      : t('modelCatalog.autoDiscovery.disabledNotice');
  } catch (error) {
    if (flight !== _autoDiscoveryToggleFlight) return;
    _autoDiscoveryError = error instanceof Error && error.message
      ? error.message
      : t('modelCatalog.autoDiscovery.toggleFailed');
  } finally {
    if (flight === _autoDiscoveryToggleFlight) {
      _autoDiscoveryToggleBusy = false;
      renderAutoDiscoveryStrip();
    }
  }
}

async function triggerOneClickDiscoverAndSync(): Promise<void> {
  if (_autoDiscoveryBusy) return;
  const statusGeneration = ++_autoDiscoveryGeneration;
  const flight = ++_autoDiscoverySyncFlight;
  _autoDiscoveryBusy = true;
  _autoDiscoveryError = '';
  _autoDiscoveryNotice = '';
  renderAutoDiscoveryStrip();
  try {
    const result = await request<AutoDiscoverySyncResponse>(CATALOG_SYNC_PATH, {
      method: 'POST',
      json: { discover_providers: true, force: true },
    });
    if (statusGeneration === _autoDiscoveryGeneration && result?.status) {
      _autoDiscoveryStatus = result.status;
    }
    if (flight !== _autoDiscoverySyncFlight) return;
    _autoDiscoveryLoaded = true;
    _autoDiscoveryLoadFailed = false;
    const version = formatShortCatalogVersion(result?.status ?? _autoDiscoveryStatus);
    _autoDiscoveryNotice = formatDiscoveryCounts({
      discovered: Number(result?.discovered_models ?? 0),
      upgraded: Number(result?.upgraded_models ?? 0),
      confirmed: Number(result?.confirmed_offerings ?? 0),
      surfaced: Number(result?.surfaced_curated_offerings ?? 0),
      scanned: Number(result?.providers_scanned ?? 0),
      version,
    });
    const bridge = globals();
    if (typeof bridge._loadModelRoutingAuthority === 'function') {
      await bridge._loadModelRoutingAuthority(false);
      bridge._invalidateModelCatalogAaScores?.();
      bridge._renderModelRoutingTabs?.();
    }
    bridge._refreshOpenProviderTemplatePicker?.();
  } catch (error) {
    if (flight !== _autoDiscoverySyncFlight) return;
    _autoDiscoveryError = error instanceof Error && error.message
      ? error.message
      : t('modelCatalog.autoDiscovery.syncFailed');
  } finally {
    if (flight === _autoDiscoverySyncFlight) {
      _autoDiscoveryBusy = false;
      renderAutoDiscoveryStrip();
    }
  }
}

async function triggerOfflineBundleImport(file: File): Promise<void> {
  if (_autoDiscoveryImporting || _autoDiscoveryBusy) return;
  const statusGeneration = ++_autoDiscoveryGeneration;
  const flight = ++_autoDiscoveryImportFlight;
  _autoDiscoveryImporting = true;
  _autoDiscoveryError = '';
  _autoDiscoveryNotice = '';
  renderAutoDiscoveryStrip();
  try {
    const rawText = await file.text();
    const parsed: unknown = JSON.parse(rawText);
    const result = await request<AutoDiscoverySyncResponse>(CATALOG_SYNC_PATH, {
      method: 'POST',
      json: { bundle_json: parsed },
    });
    if (statusGeneration === _autoDiscoveryGeneration && result?.status) {
      _autoDiscoveryStatus = result.status;
    }
    if (flight !== _autoDiscoveryImportFlight) return;
    _autoDiscoveryLoaded = true;
    _autoDiscoveryLoadFailed = false;
    const version = formatShortCatalogVersion(result?.status ?? _autoDiscoveryStatus);
    _autoDiscoveryNotice = t('modelCatalog.cloud.updatedNotice', {
      version,
      models: Number(result?.upgraded_models ?? 0),
      offerings: Number(result?.confirmed_offerings ?? 0),
    });
    const bridge = globals();
    if (typeof bridge._loadModelRoutingAuthority === 'function') {
      await bridge._loadModelRoutingAuthority(false);
      bridge._invalidateModelCatalogAaScores?.();
      bridge._renderModelRoutingTabs?.();
    }
    bridge._refreshOpenProviderTemplatePicker?.();
  } catch (error) {
    if (flight !== _autoDiscoveryImportFlight) return;
    _autoDiscoveryError = error instanceof Error && error.message
      ? error.message
      : t('modelCatalog.cloud.importFailed');
  } finally {
    if (flight === _autoDiscoveryImportFlight) {
      _autoDiscoveryImporting = false;
      renderAutoDiscoveryStrip();
    }
  }
}

function renderAutoDiscoveryStrip(): void {
  const panel = document.getElementById('settingsTab_models');
  const list = document.getElementById('stgModelCatalog');
  if (!panel || !list || !panel.classList.contains('active')) return;
  if (!_autoDiscoveryLoaded && _autoDiscoveryGeneration === 0) {
    void fetchAutoDiscoveryStatus();
  }

  let bar = document.getElementById('stgModelAutoDiscoveryBar');
  if (!bar) {
    bar = document.createElement('section');
    bar.id = 'stgModelAutoDiscoveryBar';
    bar.className = 'stg-mc-cloud-bar stg-mc-autodiscovery-bar';
    list.parentElement?.insertBefore(bar, list);
  }
  bar.replaceChildren();

  const status = _autoDiscoveryStatus;
  const enabled = status?.auto_discovery_enabled !== false;
  const isCloud = status?.source === 'cloud_overlay';
  bar.dataset.state = !_autoDiscoveryLoaded
    ? 'loading'
    : (_autoDiscoveryError || _autoDiscoveryLoadFailed || status?.last_error) ? 'error' : 'ready';

  const main = document.createElement('div');
  main.className = 'stg-mc-cloud-main';

  const titleRow = document.createElement('div');
  titleRow.className = 'stg-mc-cloud-title-row';

  const title = document.createElement('strong');
  title.className = 'stg-mc-cloud-title';
  title.textContent = t('modelCatalog.autoDiscovery.title');
  titleRow.appendChild(title);

  const toggleLabel = document.createElement('label');
  toggleLabel.className = 'stg-mc-auto-toggle';
  const toggleInput = document.createElement('input');
  toggleInput.type = 'checkbox';
  toggleInput.checked = enabled;
  toggleInput.disabled = _autoDiscoveryToggleBusy || _autoDiscoveryBusy;
  toggleInput.setAttribute('aria-label', t('modelCatalog.autoDiscovery.title'));
  toggleInput.addEventListener('change', () => {
    void toggleAutoDiscoveryPreference(toggleInput.checked);
  });
  const toggleText = document.createElement('span');
  toggleText.textContent = enabled
    ? t('modelCatalog.autoDiscovery.enabled')
    : t('modelCatalog.autoDiscovery.disabled');
  toggleLabel.append(toggleInput, toggleText);
  titleRow.appendChild(toggleLabel);

  const versionPill = document.createElement('span');
  versionPill.className = `stg-mc-cloud-pill ${isCloud ? 'is-cloud' : 'is-builtin'}`;
  versionPill.textContent = isCloud
    ? t('modelCatalog.cloud.sourceCloud', { version: status?.catalog_version || '—' })
    : formatShortCatalogVersion(status);
  titleRow.appendChild(versionPill);

  if (isCloud && status?.signature_verified) {
    const verified = document.createElement('span');
    verified.className = 'stg-mc-cloud-pill is-verified';
    verified.textContent = t('modelCatalog.cloud.verifiedBadge');
    titleRow.appendChild(verified);
  }

  main.appendChild(titleRow);

  const meta = document.createElement('span');
  meta.className = 'stg-mc-cloud-meta';
  const metaParts: string[] = [];
  if (!_autoDiscoveryLoaded) {
    metaParts.push(t('modelCatalog.autoDiscovery.loading'));
  } else if (status) {
    if (typeof status.model_count === 'number' && typeof status.pricing_count === 'number') {
      metaParts.push(t('modelCatalog.cloud.countsDetail', {
        models: status.model_count,
        pricing: status.pricing_count,
      }));
    }
    if (typeof status.provider_template_count === 'number' && status.provider_template_count > 0) {
      metaParts.push(t('modelCatalog.cloud.templatesCount', {
        count: status.provider_template_count,
      }));
    }
    const lastTime = formatEpochShort(status.last_live_discovery_at ?? status.synced_at);
    if (lastTime) {
      metaParts.push(t('modelCatalog.autoDiscovery.lastChecked', { time: lastTime }));
    }
    const sum = status.last_discovery_summary;
    if (sum?.ran_at && !_autoDiscoveryNotice) {
      metaParts.push(formatDiscoveryCounts({
        discovered: Number(sum.discovered_models ?? 0),
        upgraded: Number(sum.upgraded_models ?? 0),
        confirmed: Number(sum.confirmed_offerings ?? 0),
        surfaced: Number(sum.surfaced_curated_offerings ?? 0),
        scanned: Number(sum.providers_scanned ?? 0),
        version: sum.catalog_version || formatShortCatalogVersion(status),
      }));
    }
  } else {
    metaParts.push(t('modelCatalog.autoDiscovery.subtitle'));
  }
  meta.textContent = metaParts.join(' · ');
  main.appendChild(meta);

  if (_autoDiscoveryNotice) {
    const notice = document.createElement('span');
    notice.className = 'stg-mc-cloud-notice';
    notice.setAttribute('role', 'status');
    notice.textContent = _autoDiscoveryNotice;
    main.appendChild(notice);
  } else if (_autoDiscoveryError) {
    const err = document.createElement('span');
    err.className = 'stg-mc-cloud-error';
    err.setAttribute('role', 'alert');
    err.textContent = _autoDiscoveryError;
    main.appendChild(err);
  } else if (_autoDiscoveryLoadFailed) {
    const err = document.createElement('span');
    err.className = 'stg-mc-cloud-error';
    err.setAttribute('role', 'status');
    err.textContent = t('modelCatalog.autoDiscovery.statusFailed');
    main.appendChild(err);
  } else if (status?.last_error) {
    const err = document.createElement('span');
    err.className = 'stg-mc-cloud-error';
    err.textContent = status.last_error;
    main.appendChild(err);
  }

  const actions = document.createElement('div');
  actions.className = 'stg-mc-cloud-actions';

  const syncBtn = document.createElement('button');
  syncBtn.type = 'button';
  syncBtn.className = 'stg-mc-cloud-sync-btn';
  syncBtn.disabled = _autoDiscoveryBusy || _autoDiscoveryImporting;
  syncBtn.setAttribute('aria-busy', _autoDiscoveryBusy ? 'true' : 'false');
  syncBtn.textContent = _autoDiscoveryBusy
    ? t('modelCatalog.autoDiscovery.syncing')
    : t('modelCatalog.autoDiscovery.syncNow');
  syncBtn.addEventListener('click', () => {
    void triggerOneClickDiscoverAndSync();
  });

  const fileInput = document.createElement('input');
  fileInput.type = 'file';
  fileInput.accept = '.json,application/json';
  fileInput.hidden = true;
  fileInput.className = 'stg-mc-cloud-import-input';
  fileInput.addEventListener('change', () => {
    const selected = fileInput.files?.[0];
    fileInput.value = '';
    if (selected) void triggerOfflineBundleImport(selected);
  });

  const importBtn = document.createElement('button');
  importBtn.type = 'button';
  importBtn.className = 'stg-mc-cloud-import-btn';
  importBtn.disabled = _autoDiscoveryBusy || _autoDiscoveryImporting;
  importBtn.textContent = _autoDiscoveryImporting
    ? t('modelCatalog.cloud.importing')
    : t('modelCatalog.cloud.importBundle');
  importBtn.addEventListener('click', () => {
    fileInput.click();
  });

  actions.append(syncBtn, importBtn, fileInput);
  bar.append(main, actions);
}

if (typeof window !== 'undefined') {
  window.addEventListener('tofu:language-change', () => {
    renderAutoDiscoveryStrip();
  });
}

function refreshModelAutoDiscoveryBar(): void {
  void fetchAutoDiscoveryStatus();
}

/** Repaint both model-routing settings tabs. Use this after any flow that
 *  reloads the v2 authority or changes creators/models (settings open,
 *  subscription sync, template bundle add, provider delete). Pure
 *  provider-side edits (credentials, connections, offerings, matrix grants)
 *  call ``_renderProvidersTab()`` alone — the registry does not change. */
function renderModelRoutingTabs(): void {
  globals()._renderProvidersTab?.();
  renderModelCatalogTab();
}

function setModelCatalogSearch(value: unknown): unknown {
  const owner = globals()._setModelCatalogSearchOwner;
  if (typeof owner === 'function') return owner(value);
  _stgModelCatalogQuery = String(value || '');
  renderModelCatalogTab();
  return undefined;
}

function renderModelCatalogTab(): void {
  const list = document.getElementById('stgModelCatalog');
  if (!list) return;
  // switchSettingsTab('models') always repaints this read-only registry tab on
  // activation; skip building thousands of DOM nodes while the tab is hidden.
  const panel = document.getElementById('settingsTab_models');
  if (panel && !panel.classList.contains('active')) return;
  renderAutoDiscoveryStrip();
  const routing = globals()._stgModelRouting;
  if (!routing) {
    const loadError = globals()._stgModelRoutingLoadError;
    list.innerHTML = '<p class="stg-empty">' + escapeHtml(loadError
      ? '加载模型目录失败：' + loadError : '正在加载模型目录…') + '</p>';
    return;
  }
  // This is an actual data boundary, not just a view convention: the Model
  // feature receives a fresh Creator/Model-only projection, so provider-side
  // fields are unavailable to it even if the authority document contains them.
  const catalogDocument = {
    contract_version: routing.contract_version,
    creators: (routing.creators || []).map((creator) => ({
      creator_id: creator.creator_id,
      name: creator.name,
    })),
    // Include pending_metadata / pending_validation models with their
    // informational registration badge; only explicitly disabled models hide.
    models: (routing.models || []).filter((model) => model.registration_state !== 'disabled').map((model) => {
      // Derived vendor knowledge (release_date, official_pricing) is stamped
      // by the backend at the read boundary; forward both verbatim so the
      // typed feature can fall back to the official price table when the
      // row carries no registered list_pricing.
      const pricing = model.list_pricing;
      const official = model.official_pricing;
      const copyPricing = (source: ModelCatalogPricing | undefined) => (source ? {
        input: source.input,
        output: source.output,
        currency: source.currency,
        unit: source.unit,
        cache_read: source.cache_read,
        cache_write: source.cache_write,
      } : undefined);
      return {
        creator_id: model.creator_id,
        model_id: model.model_id,
        display_name: model.display_name,
        capabilities: (model.capabilities || []).slice(),
        context_window: model.context_window,
        max_output_tokens: model.max_output_tokens ?? undefined,
        inference_profile: model.inference_profile,
        quality_rank: model.quality_rank,
        release_date: model.release_date || undefined,
        registration_state: model.registration_state, registration_issues: model.registration_issues,
        metadata_provenance: model.metadata_provenance || undefined,
        list_pricing: copyPricing(pricing),
        official_pricing: copyPricing(official),
        // Media facts are Model facts (registered, else the maintained
        // read-only projection); detached so the feature cannot edit drafts.
        media_pricing: detach(model.media_pricing),
        official_media_pricing: detach(model.official_media_pricing),
        media_profile: detach(model.media_profile),
        official_media_profile: detach(model.official_media_profile),
        lifecycle: model.lifecycle,
      };
    }),
  };
  const owner = globals()._renderModelCatalogPanel;
  if (typeof owner === 'function') {
    owner(catalogDocument, (creator, modelId, profile) => {
      const model = globals()._stgModelRouting?.models?.find(row =>
        row.creator_id === creator && row.model_id === modelId);
      if (!model) throw new Error('Model no longer exists');
      model.inference_profile = profile;
    });
    return;
  }
  // The typed owner may be absent in an embedded/test shell. Its fallback is
  // still Model-only: never infer model facts from provider supply or aliases.
  const documentValue = catalogDocument;
  const query = _stgModelCatalogQuery.trim().toLowerCase();
  const rows = (documentValue.models || []).filter((model) => {
    const haystack = [model.display_name, model.model_id, model.creator_id].join(' ').toLowerCase();
    return !query || haystack.includes(query);
  }).sort((left, right) => String(left.display_name || left.model_id).localeCompare(
    String(right.display_name || right.model_id), undefined,
    { numeric: true, sensitivity: 'base' }));
  const visible = rows.slice(0, 120);
  const input = document.getElementById('stgModelCatalogSearch');
  if (input && (input as HTMLInputElement).value !== _stgModelCatalogQuery) {
    (input as HTMLInputElement).value = _stgModelCatalogQuery;
  }
  const bridge = globals();
  list.innerHTML = '<div class="stg-v2-catalog-count">' + rows.length + ' 个官方模型' +
    (query ? ' 匹配当前搜索' : '') + '</div><div class="stg-v2-catalog-list">' +
    visible.map((model) => '<article class="stg-v2-catalog-row"><div class="stg-v2-catalog-icon">' +
      (bridge._brandSvg ? bridge._brandSvg(typeof bridge._modelBrand === 'function'
        ? bridge._modelBrand(model.model_id || '', model.creator_id)
        : (bridge._detectBrand ? bridge._detectBrand((model.creator_id || '') + ' ' + (model.model_id || '')) : ''), 18) : '') + '</div>' +
      '<div class="stg-v2-catalog-identity"><strong>' + escapeHtml(String(model.display_name || model.model_id)) +
      '</strong><span>' + escapeHtml(String(model.creator_id) + '/' + String(model.model_id)) + '</span></div></article>').join('') + '</div>';
}

const bridge = globals();
bridge._renderModelRoutingTabs = renderModelRoutingTabs;
bridge._renderModelCatalogTab = renderModelCatalogTab;
bridge._setModelCatalogSearch = setModelCatalogSearch;
bridge._refreshModelAutoDiscoveryBar = refreshModelAutoDiscoveryBar;
