// @vitest-environment jsdom
/**
 * Unit specs for the conv-refs declarative surface (`@`-mention conversation chips).
 */
import { describe, expect, it, vi } from 'vitest';
import { renderConvRefChipsInto } from './index';

describe('conv-refs surface', () => {
  it('mounts chips with provenance, truncates long titles, handles remove, and disposes when empty', () => {
    const host = document.createElement('div');
    document.body.appendChild(host);
    const onRemove = vi.fn();

    renderConvRefChipsInto(
      host,
      [
        { id: 'c1', title: 'Short Title', subtitle: 'conv_1' },
        { id: 'c2', title: 'A'.repeat(60), subtitle: 'conv_2' },
      ],
      'Remove reference',
      onRemove,
    );

    expect(host.dataset.surface).toBe('conv-refs');
    const chips = host.querySelectorAll('.conv-ref-chip');
    expect(chips).toHaveLength(2);
    expect(chips[1].querySelector('.conv-ref-chip-title')?.textContent).toHaveLength(43);

    chips[0].querySelector<HTMLButtonElement>('.conv-ref-chip-remove')?.click();
    expect(onRemove).toHaveBeenCalledWith(0);

    // Passing empty list cleanly disposes surface and clears host.
    renderConvRefChipsInto(host, [], 'Remove reference', onRemove);
    expect(host.querySelectorAll('.conv-ref-chip')).toHaveLength(0);
    host.remove();
  });
});
