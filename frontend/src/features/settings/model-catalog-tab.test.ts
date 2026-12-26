// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const mockRequest = vi.fn();

vi.mock('../../api/transport', () => ({
  request: (...args: unknown[]) => mockRequest(...args),
}));

vi.mock('../../i18n', () => ({
  t: (key: string, params?: Record<string, unknown>) =>
    params ? `${key}:${JSON.stringify(params)}` : key,
}));

import { featureRegistry } from '../../feature-registry';
import './model-catalog-tab';

async function settle(): Promise<void> {
  for (let i = 0; i < 6; i += 1) {
    await new Promise((resolve) => setTimeout(resolve, 0));
  }
}

describe('Settings -> Models Auto-Discovery strip', () => {
  beforeEach(() => {
    document.body.innerHTML =
      '<div id="settingsTab_models" class="active">' +
      '<div class="stg-models-wrap"><div id="stgModelCatalog"></div></div>' +
      '</div>';
    const reg = featureRegistry as unknown as Record<string, unknown>;
    reg._stgModelRouting = { contract_version: 'v2', creators: [], models: [] };
    reg._renderModelCatalogPanel = vi.fn();
    reg._loadModelRoutingAuthority = vi.fn(async () => undefined);
    reg._invalidateModelCatalogAaScores = vi.fn();
    reg._renderModelRoutingTabs = vi.fn();
  });

  afterEach(() => {
    document.body.innerHTML = '';
    mockRequest.mockReset();
    vi.restoreAllMocks();
  });

  it('renders localized auto-discovery bar, toggles preference, and triggers 1-click sync', async () => {
    mockRequest.mockImplementation(async (path: string, opts?: { method?: string; json?: Record<string, unknown> }) => {
      if (path === '/api/v4/model-routing/catalog/status') {
        return {
          source: 'cloud_overlay',
          catalog_version: '2026.12.16',
          signature_verified: true,
          model_count: 142,
          pricing_count: 120,
          auto_discovery_enabled: true,
        };
      }
      if (path === '/api/v4/model-routing/catalog/sync' && opts?.json?.settings_only) {
        return {
          status: {
            source: 'cloud_overlay',
            catalog_version: '2026.12.16',
            signature_verified: true,
            model_count: 142,
            pricing_count: 120,
            auto_discovery_enabled: Boolean(opts.json.auto_discovery_enabled),
          },
        };
      }
      if (path === '/api/v4/model-routing/catalog/sync' && opts?.json?.discover_providers) {
        return {
          discovered_models: 3,
          upgraded_models: 1,
          confirmed_offerings: 2,
          surfaced_curated_offerings: 1,
          providers_scanned: 4,
          status: {
            source: 'cloud_overlay',
            catalog_version: '2026.12.17',
            signature_verified: true,
            model_count: 145,
            pricing_count: 123,
            auto_discovery_enabled: false,
          },
        };
      }
      throw new Error(`unexpected request: ${path}`);
    });

    const reg = featureRegistry as unknown as {
      _renderModelCatalogTab?: () => void;
      _refreshModelAutoDiscoveryBar?: () => void;
    };
    reg._renderModelCatalogTab?.();
    await settle();

    const bar = document.getElementById('stgModelAutoDiscoveryBar')!;
    expect(bar).toBeTruthy();
    expect(bar.dataset.state).toBe('ready');
    expect(bar.querySelector('.stg-mc-cloud-title')?.textContent).toBe('modelCatalog.autoDiscovery.title');
    expect(bar.querySelector('.stg-mc-cloud-pill.is-verified')?.textContent).toBe('modelCatalog.cloud.verifiedBadge');

    // Toggle auto-discovery off
    const toggle = bar.querySelector<HTMLInputElement>('.stg-mc-auto-toggle input[type="checkbox"]')!;
    expect(toggle.checked).toBe(true);
    toggle.checked = false;
    toggle.dispatchEvent(new Event('change', { bubbles: true }));
    await settle();
    expect(mockRequest).toHaveBeenCalledWith(
      '/api/v4/model-routing/catalog/sync',
      expect.objectContaining({
        method: 'POST',
        json: { auto_discovery_enabled: false, settings_only: true },
      }),
    );
    expect(bar.querySelector('.stg-mc-cloud-notice')?.textContent).toBe('modelCatalog.autoDiscovery.disabledNotice');

    // Click 1-click Discover & Sync
    const syncBtn = bar.querySelector<HTMLButtonElement>('.stg-mc-cloud-sync-btn')!;
    syncBtn.click();
    await settle();
    expect(mockRequest).toHaveBeenCalledWith(
      '/api/v4/model-routing/catalog/sync',
      expect.objectContaining({
        method: 'POST',
        json: { discover_providers: true, force: true },
      }),
    );
    expect(bar.querySelector('.stg-mc-cloud-notice')?.textContent).toContain('modelCatalog.autoDiscovery.summary');

    // Refresh with a failing status fetch transitions cleanly to error state
    mockRequest.mockRejectedValueOnce(new Error('offline'));
    reg._refreshModelAutoDiscoveryBar?.();
    await settle();
    expect(bar.dataset.state).toBe('error');

    // Refresh with builtin_with_live_registries + last_error: null renders ready with zero error
    mockRequest.mockResolvedValueOnce({
      source: 'builtin',
      feed_status: 'builtin_with_live_registries',
      feed_configured: false,
      catalog_version: null,
      catalog_digest: '802c6b40d7215c66',
      signature_verified: false,
      model_count: 359,
      pricing_count: 236,
      last_error: null,
      auto_discovery_enabled: true,
    });
    reg._refreshModelAutoDiscoveryBar?.();
    await settle();
    expect(bar.dataset.state).toBe('ready');
    expect(bar.querySelector('.stg-mc-cloud-error')).toBeNull();
    expect(bar.querySelector('.stg-mc-cloud-pill.is-builtin')?.textContent)
      .toContain('modelCatalog.cloud.sourceBuiltinLive');
  });

  it('displays provider template count and imports signed offline catalog bundles', async () => {
    mockRequest.mockImplementation(async (path: string, opts?: { method?: string; json?: Record<string, unknown> }) => {
      if (path === '/api/v4/model-routing/catalog/status') {
        return {
          source: 'builtin',
          feed_status: 'builtin_with_live_registries',
          model_count: 350,
          pricing_count: 230,
          provider_template_count: 58,
          auto_discovery_enabled: true,
        };
      }
      if (path === '/api/v4/model-routing/catalog/sync' && opts?.json?.bundle_json) {
        return {
          sync_outcome: 'updated',
          upgraded_models: 2,
          confirmed_offerings: 3,
          status: {
            source: 'cloud_overlay',
            catalog_version: '2026.12.24.1',
            signature_verified: true,
            model_count: 352,
            pricing_count: 232,
            provider_template_count: 60,
            auto_discovery_enabled: true,
          },
        };
      }
      throw new Error(`unexpected request: ${path}`);
    });

    const reg = featureRegistry as unknown as {
      _renderModelCatalogTab?: () => void;
      _refreshModelAutoDiscoveryBar?: () => void;
      _refreshOpenProviderTemplatePicker?: ReturnType<typeof vi.fn>;
    };
    reg._refreshOpenProviderTemplatePicker = vi.fn();
    reg._renderModelCatalogTab?.();
    reg._refreshModelAutoDiscoveryBar?.();
    await settle();

    const bar = document.getElementById('stgModelAutoDiscoveryBar')!;
    expect(bar.querySelector('.stg-mc-cloud-meta')?.textContent).toContain(
      'modelCatalog.cloud.templatesCount:{"count":58}',
    );

    const fileInput = bar.querySelector<HTMLInputElement>('.stg-mc-cloud-import-input')!;
    expect(fileInput).toBeTruthy();
    const fakeBundle = { contract_version: 'tofu.model-catalog-bundle/v1', catalog_version: '2026.12.24.1' };
    const fakeFile = {
      name: 'model-catalog-bundle.json',
      text: async () => JSON.stringify(fakeBundle),
    } as unknown as File;
    Object.defineProperty(fileInput, 'files', { value: [fakeFile], configurable: true });
    fileInput.dispatchEvent(new Event('change'));
    await settle();

    expect(mockRequest).toHaveBeenCalledWith(
      '/api/v4/model-routing/catalog/sync',
      expect.objectContaining({
        method: 'POST',
        json: { bundle_json: fakeBundle },
      }),
    );
    expect(bar.querySelector('.stg-mc-cloud-pill.is-cloud')?.textContent).toContain('2026.12.24.1');
    expect(bar.querySelector('.stg-mc-cloud-meta')?.textContent).toContain(
      'modelCatalog.cloud.templatesCount:{"count":60}',
    );
    expect(reg._refreshOpenProviderTemplatePicker).toHaveBeenCalledTimes(1);
  });

  it('clears sync busy state even when a background status refresh overlaps mid-flight', async () => {
    let resolveSync!: (v: unknown) => void;
    mockRequest.mockImplementation(async (path: string, opts?: { method?: string }) => {
      if (path === '/api/v4/model-routing/catalog/status') {
        return { source: 'builtin', model_count: 100, pricing_count: 80, auto_discovery_enabled: true };
      }
      if (path === '/api/v4/model-routing/catalog/sync' && opts?.method === 'POST') {
        return new Promise((resolve) => { resolveSync = resolve; });
      }
      throw new Error(`unexpected ${path}`);
    });
    const reg = featureRegistry as unknown as {
      _renderModelCatalogTab?: () => void;
      _refreshModelAutoDiscoveryBar?: () => void;
    };
    reg._renderModelCatalogTab?.();
    await settle();

    const bar = document.getElementById('stgModelAutoDiscoveryBar')!;
    const syncBtn = bar.querySelector<HTMLButtonElement>('.stg-mc-cloud-sync-btn')!;
    syncBtn.click();
    expect(bar.querySelector<HTMLButtonElement>('.stg-mc-cloud-sync-btn')!.disabled).toBe(true);

    // Overlapping status refresh increments status generation while sync is still in flight
    reg._refreshModelAutoDiscoveryBar?.();
    await settle();

    // When sync settles, its busy flag MUST clear instead of deadlocking forever
    resolveSync({
      discovered_models: 1,
      upgraded_models: 0,
      confirmed_offerings: 1,
      status: { source: 'builtin', model_count: 101, pricing_count: 80, auto_discovery_enabled: true },
    });
    await settle();
    expect(bar.querySelector<HTMLButtonElement>('.stg-mc-cloud-sync-btn')!.disabled).toBe(false);
  });
});
