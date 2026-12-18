// @vitest-environment node
/**
 * Structural layout contract for the welcome studio quick-action cards.
 * The card is a horizontal flex row of a fixed control-height icon tile and a
 * variable-height copy block (title + up to 2-line clamped description). Both
 * must share the card's vertical center; `align-items: flex-start` pinned the
 * tile to the top of the copy (offset -7.83px when the description wraps to
 * two lines and -2px against the 64px min-block-size card).
 */
import { describe, expect, it, vi } from 'vitest';

const { readFileSync } = await vi.importActual<{
  readFileSync(path: URL, encoding: 'utf8'): string;
}>('node:fs');

const css = readFileSync(
  new URL('../../styles/application/40-welcome-studio-launchpad.css', import.meta.url),
  'utf8',
);

describe('welcome studio launchpad card layout', () => {
  it('centers the icon tile against the variable-height copy block', () => {
    const cardRule = css.match(/\.welcome-studio-card\s*\{([^}]*)\}/)?.[1] ?? '';
    expect(cardRule).not.toBe('');
    expect(cardRule).toMatch(/align-items:\s*center;/);
    expect(cardRule).not.toMatch(/align-items:\s*(flex-start|start|baseline|self-end)\b/);
  });
});
