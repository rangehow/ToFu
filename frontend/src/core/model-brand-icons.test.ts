import { describe, expect, it } from 'vitest';

import { MODEL_BRAND_COLORS, MODEL_BRAND_ICONS, brandIconHtml } from './model-brand-icons';

/** Every registry entry is one inline SVG string; the root tag decides paint. */
function rootTag(svg: string): string {
  return /^<svg\b[^>]*>/.exec(svg)?.[0] ?? '';
}

function fillOf(tag: string): string | undefined {
  return /\bfill="([^"]*)"/.exec(tag)?.[1];
}

function drawables(svg: string): string[] {
  return svg.match(/<(?:path|rect|circle|ellipse|polygon|polyline|line)\b[^>]*>/g) ?? [];
}

describe('model brand icons', () => {
  it('paints each badge from the registry alone, whatever stylesheets loaded', () => {
    // A mono mark without a fill attribute inherits SVG's black default, so it
    // stayed black until a sheet happened to declare `.stg-brand-icon svg
    // { fill: currentColor }` (2026-12-14: demand-loaded Settings sheet).
    for (const [brand, svg] of Object.entries(MODEL_BRAND_ICONS)) {
      expect(rootTag(svg), `${brand} must open with an <svg> root tag`).not.toBe('');
      expect(fillOf(rootTag(svg)), `${brand} root <svg> must declare fill`).toBeDefined();
    }
  });

  it('keeps stroke icons hollow when a shared fill rule applies', () => {
    // A root fill="none" is overridden by any `svg { fill: currentColor }`
    // rule, and fill inherits: without per-child fills the icon paints as one
    // solid blob. Child presentation attributes win over the inherited value.
    for (const [brand, svg] of Object.entries(MODEL_BRAND_ICONS)) {
      if (fillOf(rootTag(svg)) !== 'none') continue;
      for (const element of drawables(svg)) {
        expect(element, `${brand} stroke child must declare fill`).toContain('fill=');
      }
    }
  });

  it('renders the brand color inline and falls back to the generic mark', () => {
    const known = brandIconHtml('claude', 22);
    expect(known).toContain(`color:${MODEL_BRAND_COLORS.claude}`);
    expect(known).toContain('fill="currentColor"');

    const unknown = brandIconHtml('not-a-brand', 20);
    expect(unknown).toContain(`color:${MODEL_BRAND_COLORS.generic}`);
    expect(unknown).toContain(MODEL_BRAND_ICONS.generic);

    expect(brandIconHtml('claude', Number.NaN)).toContain('width:20px');
  });
});
