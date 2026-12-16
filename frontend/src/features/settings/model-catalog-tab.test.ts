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
});
