import { describe, expect, it, vi } from 'vitest';

vi.mock('../../i18n', () => ({ t: (key: string) => key }));

import { buildVendorGroups } from './model';
import { buildParetoExclusions, buildParetoPoints, costAxisDomain, layoutFrontierLabels } from './pareto-chart';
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
  it('pairs each effort with its own AA task cost and recomputes the frontier for token pricing', () => {
    const aa: AaScore = {
      intelligence: 64,
      coding: 60,
      agentic: 55,
      math: 80,
      aa_name: 'GPT-6.3 Astra (Max)',
      aa_slug: 'gpt-6-3-astra',
      effort: 'max',
      cost_per_task: 8.06,
      variants: [
        { effort: 'low', intelligence: 43, cost_per_task: 0.41, aa_name: 'GPT-6.3 Astra (Low)', aa_slug: 'gpt-6-3-astra-low' },
        { effort: 'high', intelligence: 61, cost_per_task: 2.39, aa_name: 'GPT-6.3 Astra (High)', aa_slug: 'gpt-6-3-astra-high' },
        { effort: 'max', intelligence: 64, cost_per_task: 8.06, aa_name: 'GPT-6.3 Astra (Max)', aa_slug: 'gpt-6-3-astra' },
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
    expect(points.map((point) => point.rawCost)).toEqual([0.41, 2.39, 8.06]);
    expect(points.every((point) => point.onFrontier)).toBe(true);
    const blended = buildParetoPoints(groups, { metric: 'blended' });
    for (const point of blended) expect(point.rawCost).toBeCloseTo(5.88, 6);
    expect(blended.filter((point) => point.onFrontier).map((point) => point.quality)).toEqual([64]);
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
    expect(buildParetoPoints(groups)).toEqual([]);
    const points = buildParetoPoints(groups, { metric: 'blended' });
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
            { effort: 'high', intelligence: 40, cost_per_task: 0.0048, aa_name: 'Variant Only (High)', aa_slug: 'variant-only-high' },
          ],
        },
      },
    );
    const points = buildParetoPoints(groups);
    expect(points).toHaveLength(1);
    expect(points[0].label).toBe('Variant Only (High)');
    expect(points[0].quality).toBe(40);
    expect(points[0].effort).toBe('high');
    expect(points[0].rawCost).toBe(0.0048);
  });

  it('keeps a narrow strip of long frontier labels readable near the top edge', () => {
    const anchors = [180, 220, 260].map((x) => ({ x, y: 56, width: 120 }));
    const labels = layoutFrontierLabels(anchors, {
      minX: 0, maxX: 460, minY: 4, markers: [], segments: [],
    });
    expect(labels).not.toContain(null);
    for (const [i, label] of labels.entries()) {
      const chip = label!.chip;
      for (const next of labels.slice(i + 1)) {
        const other = next!.chip;
        expect(chip.x1 <= other.x0 || chip.x0 >= other.x1 || chip.y1 <= other.y0 || chip.y0 >= other.y1)
          .toBe(true);
      }
    }
  });

  it('keeps a reported zero but does not impute missing costs from headline, run total or price', () => {
    const groups = buildVendorGroups(catalog(model('example', { input: 1, output: 5 })), {
      'openai::example': {
        aa_name: 'Example (Max)', aa_slug: 'example', effort: 'max',
        intelligence: 60, coding: null, agentic: null, math: null, cost_per_task: 2,
        variants: [
          { aa_name: 'Low', aa_slug: 'example-low', effort: 'low', intelligence: 20, cost_per_task: 0 },
          { aa_name: 'Medium', aa_slug: 'example-medium', effort: 'medium', intelligence: 30, total_cost: 90 },
          { aa_name: 'High', aa_slug: 'example-high', effort: 'high', intelligence: 40, cost_per_task: null },
          { aa_name: 'Xhigh', aa_slug: 'example-xhigh', effort: 'xhigh', intelligence: 50, cost_per_task: -1 },
          { aa_name: 'Max', aa_slug: 'example', effort: 'max', intelligence: 60, cost_per_task: 2 },
          { aa_name: 'Other', aa_slug: 'other', effort: null, intelligence: null, cost_per_task: 1 },
        ],
      },
    });
    const toUsd = vi.fn(() => 99);
    const points = buildParetoPoints(groups, { toUsd });
    expect(toUsd).not.toHaveBeenCalled();
    expect(points.map((p) => [p.label, p.rawCost])).toEqual([['Low', 0], ['Max', 2]]);
    expect(costAxisDomain(points)).toEqual(costAxisDomain(points.slice(1)));
    expect(buildParetoExclusions(groups).map((p) => p.label)).toEqual(['Xhigh', 'High', 'Medium']);
    expect(buildParetoExclusions(groups, { metric: 'blended' })).toEqual([]);
    expect(buildParetoPoints(groups, { metric: 'blended' })).toHaveLength(5);
  });

  it('keeps tied optimal measurements and only converts catalog prices with a known rate', () => {
    const aa = { intelligence: 40, coding: null, agentic: null, math: null, cost_per_task: 0.7 };
    const groups = buildVendorGroups(catalog(
      model('left', { input: 2, output: 10, currency: 'CNY' }),
      model('right', { input: 1, output: 3 }),
    ), {
      'openai::left': { ...aa, aa_name: 'Left', aa_slug: 'left' },
      'openai::right': { ...aa, aa_name: 'Right', aa_slug: 'right' },
    });
    expect(buildParetoPoints(groups).filter((point) => point.onFrontier)).toHaveLength(2);
    expect(buildParetoExclusions(groups, { metric: 'blended' }).map((p) => p.label)).toEqual(['Left']);
    const toUsd = vi.fn((value: number) => value / 7);
    const blended = buildParetoPoints(groups, { metric: 'blended', toUsd });
    expect(blended.find((p) => p.label === 'Left')?.rawCost).toBeCloseTo(0.4);
    expect(toUsd).toHaveBeenCalledWith(2.8, 'CNY');
  });

  it('compares headline-only rows without a price card and preserves exact AA identities', () => {
    const score = (name: string, intelligence: number, cost: number): AaScore => ({
      aa_name: name, aa_slug: name.toLowerCase(), intelligence, cost_per_task: cost,
      coding: null, agentic: null, math: null,
    });
    const groups = buildVendorGroups(catalog(
      model('a', undefined), model('b', undefined), model('c', undefined), model('d', undefined),
    ), {
      'openai::a': score('A (Max)', 47, 1.08),
      'openai::b': score('B', 43, 1.54),
      'openai::c': score('A (Max)', 47, 1.08),
      'openai::d': score('D', 80, Infinity),
    });
    expect(buildParetoPoints(groups).map((p) => [p.label, p.onFrontier]).sort())
      .toEqual([['A (Max)', true], ['B', false]]);
    expect(buildParetoExclusions(groups).map((p) => p.label)).toEqual(['D']);
    expect(buildParetoPoints(groups, { metric: 'blended' })).toEqual([]);
  });
});
