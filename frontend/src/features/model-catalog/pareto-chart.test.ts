import { describe, expect, it, vi } from 'vitest';

vi.mock('../../i18n', () => ({ t: (key: string) => key }));

import { buildVendorGroups } from './model';
import { buildParetoPoints } from './pareto-chart';
import type { AaScore, ModelCatalogDocument, OfficialModel } from './types';

function model(modelId: string, pricing: OfficialModel['list_pricing']): OfficialModel {
  return {
    creator_id: 'openai',
    model_id: modelId,
    display_name: modelId,
    capabilities: ['text', 'thinking'],
    context_window: 1_000_000,
    quality_rank: 50,
    list_pricing: pricing,
  };
}

function catalog(...models: OfficialModel[]): ModelCatalogDocument {
  return {
    contract_version: 'tofu.model-routing/v2',
    creators: [{ creator_id: 'openai', name: 'OpenAI' }],
    models,
  };
}

describe('AA cost × index chart', () => {
  it('plots every scored reasoning-depth variant at the model price', () => {
    const aa: AaScore = {
      intelligence: 64,
      coding: 60,
      agentic: 55,
      math: 80,
      aa_name: 'GPT-6.3 Astra (Max)',
      aa_slug: 'gpt-6-3-astra',
      effort: 'max',
      variants: [
        { effort: 'low', intelligence: 43, aa_name: 'GPT-6.3 Astra (Low)', aa_slug: 'gpt-6-3-astra-low' },
        { effort: 'high', intelligence: 61, aa_name: 'GPT-6.3 Astra (High)', aa_slug: 'gpt-6-3-astra-high' },
        { effort: 'max', intelligence: 64, aa_name: 'GPT-6.3 Astra (Max)', aa_slug: 'gpt-6-3-astra' },
      ],
      pricing: { input: 8, output: 40, cache_read: 0.4 },
    };
    const groups = buildVendorGroups(
      catalog(model('gpt-6.3-astra', { input: 8, output: 40, cache_read: 0.4, currency: 'USD' })),
      { 'openai::gpt-6.3-astra': aa },
    );
    const points = buildParetoPoints(groups);
    expect(points.map((point) => [point.label, point.quality, point.effort])).toEqual([
      ['GPT-6.3 Astra (Low)', 43, 'low'],
      ['GPT-6.3 Astra (High)', 61, 'high'],
      ['GPT-6.3 Astra (Max)', 64, 'max'],
    ]);
    for (const point of points) expect(point.rawCost).toBeCloseTo(5.88, 6);
    expect(points.filter((point) => point.onFrontier).map((point) => point.quality)).toEqual([64]);
  });

  it('prefers AA official pricing for the chart and falls back to catalog list price', () => {
    const groups = buildVendorGroups(
      catalog(
        model('with-aa-price', { input: 1, output: 1, currency: 'USD' }),
        model('catalog-price-only', { input: 2, output: 10, currency: 'USD' }),
      ),
      {
        'openai::with-aa-price': {
          intelligence: 70,
          coding: null,
          agentic: null,
          math: null,
          aa_name: 'With AA Price',
          aa_slug: 'with-aa-price',
          pricing: { input: 10, output: 50, cache_read: 1 },
        },
        'openai::catalog-price-only': {
          intelligence: 60,
          coding: null,
          agentic: null,
          math: null,
          aa_name: 'Catalog Price Only',
          aa_slug: 'catalog-price-only',
        },
      },
    );
    const points = buildParetoPoints(groups);
    const byId = new Map(points.map((point) => [point.modelId, point]));
    expect(byId.get('openai/with-aa-price')?.rawCost).toBeCloseTo(7.7, 6);
    expect(byId.get('openai/catalog-price-only')?.rawCost).toBeCloseTo(2.8, 6);
  });

  it('plots a scored reasoning-depth variant even when the base row has no headline score', () => {
    const groups = buildVendorGroups(
      catalog(model('variant-only', { input: 1, output: 4, currency: 'USD' })),
      {
        'openai::variant-only': {
          intelligence: null,
          coding: null,
          agentic: null,
          math: null,
          aa_name: 'Variant Only (Max)',
          aa_slug: 'variant-only',
          variants: [
            { effort: 'high', intelligence: 40, aa_name: 'Variant Only (High)', aa_slug: 'variant-only-high' },
          ],
        },
      },
    );
    const points = buildParetoPoints(groups);
    expect(points).toHaveLength(1);
    expect(points[0].label).toBe('Variant Only (High)');
    expect(points[0].quality).toBe(40);
    expect(points[0].effort).toBe('high');
  });
});
