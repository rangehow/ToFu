// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const apiMocks = vi.hoisted(() => ({
  fetchAaScores: vi.fn(),
  refreshAaScores: vi.fn(),
  saveAaKey: vi.fn(),
  fetchCatalogSyncStatus: vi.fn(),
  syncCloudCatalog: vi.fn(),
}));

vi.mock('./api', () => apiMocks);
vi.mock('../../i18n', () => ({
  _i18nLang: 'en',
  t: (key: string, params?: Record<string, unknown>) => {
    if (!params) return key;
    return `${key}:${Object.entries(params).map(([k, v]) => `${k}=${v}`).join(',')}`;
  },
}));

import { featureRegistry } from '../../feature-registry';
import {
  destroyModelCatalogPanel,
  renderModelCatalogPanel,
  setModelCatalogSearch,
} from './panel';
import type { ModelCatalogDocument } from './types';

function sampleDoc(): ModelCatalogDocument {
  return {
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
        capabilities: ['text', 'vision', 'audio_chat', 'video', 'thinking'],
        context_window: 1_050_000,
        max_output_tokens: 128_000,
        quality_rank: 99,
        release_date: '2026-12-11',
        registration_state: 'ready',
        metadata_provenance: 'official_catalog',
        list_pricing: { input: 8, output: 40, currency: 'USD', unit: 'per_million_tokens' },
      },
      {
        creator_id: 'nvidia',
        model_id: 'nemotron-3.5-super-vl',
        display_name: 'Nemotron 3.5 Super VL',
        capabilities: ['text', 'vision'],
        context_window: 1_048_576,
        max_output_tokens: 32_768,
        quality_rank: 1,
        registration_state: 'pending_metadata',
        registration_issues: ['list_pricing'],
        metadata_provenance: 'upstream_reported',
      },
      {
        creator_id: 'nvidia',
        model_id: 'bare-unverified-day0',
        display_name: 'bare-unverified-day0',
        capabilities: ['text'],
        context_window: 128_000,
        quality_rank: 0.5,
        registration_state: 'pending_metadata',
        registration_issues: ['list_pricing', 'release_date'],
        metadata_provenance: 'unverified',
      },
    ],
  };
}

describe('model catalog cloud sync bar and 3-tier provenance rendering', () => {
  beforeEach(() => {
    document.body.innerHTML = '<input id="stgModelCatalogSearch" /><div id="stgModelCatalog"></div>';
    apiMocks.fetchAaScores.mockResolvedValue({ ok: true, aa: { status: 'no_key' } });
    apiMocks.fetchCatalogSyncStatus.mockResolvedValue({
      source: 'cloud_overlay',
      catalog_version: '2026.12.15.1',
      published_at: '2026-12-15T06:00:00Z',
      synced_at: 1797314400,
      etag: '"v2026-12-15-1"',
      feed_url: 'https://example.invalid/model-catalog-bundle.json',
      verified_key_id: 'ed25519:test-key',
      signature_verified: true,
      supported_schema_version: 1,
      model_count: 142,
      pricing_count: 158,
      last_error: null,
    });
    apiMocks.syncCloudCatalog.mockResolvedValue({
      sync_outcome: 'updated',
      changed: true,
      upgraded_models: 3,
      confirmed_offerings: 12,
      revision: 42,
      status: {
        source: 'cloud_overlay',
        catalog_version: '2026.12.15.2',
        published_at: '2026-12-15T08:00:00Z',
        synced_at: 1797321600,
        etag: '"v2026-12-15-2"',
        feed_url: 'https://example.invalid/model-catalog-bundle.json',
        verified_key_id: 'ed25519:test-key',
        signature_verified: true,
        supported_schema_version: 1,
        model_count: 145,
        pricing_count: 161,
        last_error: null,
      },
    });
  });

  afterEach(() => {
    destroyModelCatalogPanel();
    vi.restoreAllMocks();
    vi.clearAllMocks();
    const reg = featureRegistry as unknown as Record<string, unknown>;
    delete reg._loadModelRoutingAuthority;
    delete reg._renderModelRoutingTabs;
  });

  it('switches AA units, frontiers and missing rows together and keeps depth details precise', async () => {
    vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockReturnValue(null);
    apiMocks.fetchAaScores.mockResolvedValue({ ok: true, aa: {
      status: 'ok', index_version: 5.1, scores: {
        'openai::gpt-6.3-astra': {
          aa_name: 'Astra (Max)', aa_slug: 'astra', effort: 'max', intelligence: 61,
          cost_per_task: 8.06, pricing: { input: 8, output: 40, cache_read: 0.4 },
          variants: [
            { aa_name: 'Astra (Low)', aa_slug: 'astra-low', effort: 'low', intelligence: 39, cost_per_task: 0.0048 },
            { aa_name: 'Astra (High)', aa_slug: 'astra-high', effort: 'high', intelligence: 58 },
            { aa_name: 'Astra (Max)', aa_slug: 'astra', effort: 'max', intelligence: 61, cost_per_task: 8.06 },
          ],
        },
        'nvidia::nemotron-3.5-super-vl': {
          aa_name: 'Zero', aa_slug: 'zero', intelligence: 9, cost_per_task: 0,
        },
      },
    } });
    renderModelCatalogPanel(sampleDoc());
    await vi.waitFor(() => expect(document.querySelector('.stg-mc-pareto-entry')?.textContent).toContain('n=3'));
    const entry = document.querySelector<HTMLButtonElement>('.stg-mc-pareto-entry')!;
    entry.focus();
    entry.click();
    const dialog = document.querySelector<HTMLElement>('.stg-mc-pareto-dialog')!;
    const tabs = dialog.querySelectorAll<HTMLButtonElement>('[role=tab]');
    const active = () => dialog.querySelector<HTMLElement>('[role=tabpanel]:not([hidden])')!;
    expect(tabs[0].getAttribute('aria-selected')).toBe('true');
    expect(dialog.querySelector('strong')?.textContent).toContain('v5.1');
    expect(active().querySelectorAll('.is-frontier')).toHaveLength(3);
    expect(active().querySelector('.stg-mc-pareto-lane')).not.toBeNull();
    expect(active().querySelector('.stg-mc-pareto-axis-label')?.textContent).toContain('chartTask');
    expect(active().querySelector('.stg-mc-pareto-missing')?.textContent).toContain('Astra (High)');
    const rows = active().querySelectorAll('.stg-mc-pareto-values tbody tr');
    expect(rows).toHaveLength(3);
    expect(rows[0].textContent).toContain('Zero');
    expect(rows[1].textContent).toContain('$0.0048');
    const low = [...active().querySelectorAll<SVGGElement>('.stg-mc-pareto-point')]
      .find((point) => point.getAttribute('aria-label')?.includes('Astra (Low)'))!;
    low.focus();
    expect(active().querySelector('.stg-mc-pareto-readout')?.textContent).toContain('$0.0048');
    expect(active().querySelector('.stg-mc-pareto-depth')?.getAttribute('d')).toContain('L');
    tabs[1].click();
    expect(active().querySelectorAll('.stg-mc-pareto-point')).toHaveLength(3);
    expect(active().querySelectorAll('.is-frontier')).toHaveLength(1);
    expect(active().querySelector('.stg-mc-pareto-point title')?.textContent).toContain('$5.88');
    expect(active().querySelector('.stg-mc-pareto-axis-label')?.textContent).toContain('1M');
    expect(active().querySelector('.stg-mc-pareto-missing')?.textContent).toContain('Zero');
    expect(active().querySelectorAll('.stg-mc-pareto-values tbody tr')).toHaveLength(1);
    tabs[1].dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowLeft', bubbles: true }));
    expect(active().querySelectorAll('.is-frontier')).toHaveLength(3);
    document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape' }));
    expect(dialog.isConnected).toBe(false);
    expect(document.activeElement).toBe(entry);
    expect(apiMocks.fetchAaScores).toHaveBeenCalledTimes(1);
    setModelCatalogSearch('astra');
    const ladder = document.querySelector('.stg-mc-score-ladder')!;
    expect(ladder.textContent).toContain('Low · AA 39 · $0.0048');
    expect(ladder.textContent).toContain('High · AA 58 · —');
  });

  it('keeps the price tab accessible when AA publishes no task costs', async () => {
    vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockReturnValue(null);
    apiMocks.fetchAaScores.mockResolvedValue({ ok: true, aa: {
      status: 'ok', scores: {
        'openai::gpt-6.3-astra': { aa_name: 'Astra', aa_slug: 'astra', intelligence: 50 },
      },
    } });
    renderModelCatalogPanel(sampleDoc());
    await vi.waitFor(() => expect(document.querySelector('.stg-mc-pareto-entry')?.textContent).toContain('n=0'));
    document.querySelector<HTMLButtonElement>('.stg-mc-pareto-entry')!.click();
    const dialog = document.querySelector<HTMLElement>('.stg-mc-pareto-dialog')!;
    expect(dialog.querySelector('.stg-mc-pareto-chart')).toBeNull();
    expect(dialog.querySelector('details[open]')?.textContent).toContain('Astra');
    expect(dialog.querySelector('a')?.href).toBe('https://arena.ai/leaderboard/agent');
    dialog.querySelectorAll<HTMLButtonElement>('[role=tab]')[1].click();
    expect(dialog.querySelectorAll('.stg-mc-pareto-point')).toHaveLength(1);
    const ticks = [...dialog.querySelectorAll('.stg-mc-pareto-tick')].map((el) => el.textContent);
    expect(ticks).toContain('$11.2');
  });

  it('renders cloud catalog version, Ed25519 verified badge, one-click sync trigger, and 3-tier provenance pills', async () => {
    const reloadSpy = vi.fn().mockResolvedValue(true);
    const renderTabsSpy = vi.fn();
    const reg = featureRegistry as unknown as Record<string, unknown>;
    reg._loadModelRoutingAuthority = reloadSpy;
    reg._renderModelRoutingTabs = renderTabsSpy;

    renderModelCatalogPanel(sampleDoc());
    await vi.waitFor(() => {
      expect(document.querySelector('.stg-mc-cloud-pill.is-cloud')?.textContent).toContain('2026.12.15.1');
    });
    expect(document.querySelector('.stg-mc-cloud-pill.is-verified')).not.toBeNull();

    // Trigger one-click hot-update sync.
    const syncBtn = document.querySelector<HTMLButtonElement>('.stg-mc-cloud-sync-btn')!;
    expect(syncBtn).not.toBeNull();
    syncBtn.click();
    await vi.waitFor(() => {
      expect(apiMocks.syncCloudCatalog).toHaveBeenCalledTimes(1);
      expect(document.querySelector('.stg-mc-cloud-pill.is-cloud')?.textContent).toContain('2026.12.15.2');
    });
    expect(reloadSpy).toHaveBeenCalledWith(false);
    expect(renderTabsSpy).toHaveBeenCalledTimes(1);
    expect(document.querySelector('.stg-mc-cloud-notice')?.textContent).toContain('2026.12.15.2');

    // Search to expand all 3 models and verify distinct provenance rendering.
    setModelCatalogSearch('a');
    const cards = Array.from(document.querySelectorAll('.stg-mc-model'));
    expect(cards.length).toBeGreaterThanOrEqual(2);
    const astraCard = cards.find(c => c.textContent?.includes('GPT-6.3 Astra'))!;
    expect(astraCard.querySelector('.stg-mc-prov-pill--upstream')).toBeNull();
    expect(astraCard.querySelector('.stg-mc-prov-pill--pending')).toBeNull();
    expect(astraCard.textContent).toContain('128K');

    setModelCatalogSearch('nvidia');
    const nvidiaCards = Array.from(document.querySelectorAll('.stg-mc-model'));
    const upstreamCard = nvidiaCards.find(c => c.textContent?.includes('Nemotron 3.5 Super VL'))!;
    const pendingCard = nvidiaCards.find(c => c.textContent?.includes('bare-unverified-day0'))!;
    expect(upstreamCard.querySelector('.stg-mc-prov-pill--upstream')).not.toBeNull();
    expect(pendingCard.querySelector('.stg-mc-prov-pill--pending')).not.toBeNull();
  });

  it('renders builtin_with_live_registries cleanly with zero red error when default cloud feed is unpublished', async () => {
    apiMocks.fetchCatalogSyncStatus.mockResolvedValueOnce({
      source: 'builtin',
      feed_status: 'builtin_with_live_registries',
      feed_configured: false,
      catalog_version: null,
      published_at: null,
      synced_at: null,
      etag: null,
      feed_url: 'https://github.com/rangehow/ToFu/releases/latest/download/model-catalog-bundle.json',
      verified_key_id: null,
      signature_verified: false,
      supported_schema_version: 1,
      model_count: 359,
      pricing_count: 236,
      last_error: null,
    });
    apiMocks.syncCloudCatalog.mockResolvedValueOnce({
      sync_outcome: 'builtin_with_live_registries',
      changed: false,
      discovered_models: 0,
      upgraded_models: 0,
      confirmed_offerings: 0,
      revision: null,
      status: {
        source: 'builtin',
        feed_status: 'builtin_with_live_registries',
        feed_configured: false,
        catalog_version: null,
        published_at: null,
        synced_at: null,
        etag: null,
        feed_url: 'https://github.com/rangehow/ToFu/releases/latest/download/model-catalog-bundle.json',
        verified_key_id: null,
        signature_verified: false,
        supported_schema_version: 1,
        model_count: 359,
        pricing_count: 236,
        last_error: null,
      },
    });

    renderModelCatalogPanel(sampleDoc());
    await vi.waitFor(() => {
      expect(document.querySelector('.stg-mc-cloud-pill.is-builtin')?.textContent)
        .toBe('modelCatalog.cloud.sourceBuiltinLive');
    });
    expect(document.querySelector('.stg-mc-cloud-error')).toBeNull();

    const syncBtn = document.querySelector<HTMLButtonElement>('.stg-mc-cloud-sync-btn')!;
    syncBtn.click();
    await vi.waitFor(() => {
      expect(document.querySelector('.stg-mc-cloud-notice')?.textContent)
        .toBe('modelCatalog.cloud.builtinLiveNotice');
    });
    expect(document.querySelector('.stg-mc-cloud-error')).toBeNull();
  });
});
