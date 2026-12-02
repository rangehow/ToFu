import { describe, expect, it } from 'vitest';

import type { Translator } from '../../i18n';
import { createTurnProvenancePresentation } from './turn-provenance';

describe('turn-provenance toolCatalogDelta chip', () => {
  it('renders added/removed tool names and prefix-preserved note', () => {
    const translate = ((key: string, vars?: Record<string, unknown>) => {
      if (key === 'toolCatalogDelta.addedOne') return '+1 enabled';
      if (key === 'toolCatalogDelta.removedOne') return '-1 disabled';
      if (key === 'toolCatalogDelta.addedTag') return 'enabled';
      if (key === 'toolCatalogDelta.removedTag') return 'disabled';
      if (key === 'toolCatalogDelta.tag') return 'Tools';
      if (key === 'toolCatalogDelta.prefixPreservedSub') return 'Prefix preserved';
      if (vars && 'n' in vars) return `${key}:${vars.n}`;
      return key;
    }) as Translator;
    const presenter = createTurnProvenancePresentation({
      translate,
      iconHtml: (name) => `<svg data-icon="${name}"></svg>`,
    });

    const facts = presenter.contextProvenanceFacts({
      toolCatalogDelta: {
        added: ['web_search'],
        removed: ['edit_file'],
        addedCount: 1,
        removedCount: 1,
        prefixPreserved: true,
      },
    });
    expect(facts).toHaveLength(1);
    expect(facts[0].field).toBe('toolCatalogDelta');
    expect(facts[0].glyph).toBe('wrench');
    expect(facts[0].headline).toBe('+1 enabled · -1 disabled');
    expect(facts[0].detail).toBe('Prefix preserved');
    expect(facts[0].bodyHtml).toContain('web_search');
    expect(facts[0].bodyHtml).toContain('edit_file');
  });

  it('omits chip when delta has neither additions nor removals', () => {
    const presenter = createTurnProvenancePresentation({
      translate: ((key: string) => key) as Translator,
      iconHtml: (name) => `<svg data-icon="${name}"></svg>`,
    });
    expect(presenter.contextProvenanceFacts({
      toolCatalogDelta: { added: [], removed: [], addedCount: 0, removedCount: 0 },
    })).toEqual([]);
  });
});
