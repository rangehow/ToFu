// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import { getMountedSurfaces } from '../runtime';
import { renderConvRefChipsInto } from './index';

describe('ConvRefsSurface', () => {
  afterEach(() => {
    document.body.innerHTML = '';
  });

  it('escapes untrusted titles, wires remove buttons, patches incrementally, and disposes on empty list', () => {
    const host = document.createElement('div');
    document.body.appendChild(host);
    const onRemove = vi.fn();

    renderConvRefChipsInto(
      host,
      [
        { id: 'c1', title: '<img onerror=x> Conversation title that is well over forty five characters long', subtitle: '4 messages' },
        { id: 'c2', title: 'Short', subtitle: 'Conversation ref' },
      ],
      'Remove reference',
      onRemove,
    );

    expect(host.dataset.surface).toBe('conv-refs');
    expect(host.dataset.surfaceOwner).toBe('frontend/src/surfaces/conv-refs/index.ts');
    expect(host.querySelectorAll('img').length).toBe(0);
    expect(host.querySelectorAll('.conv-ref-chip').length).toBe(2);
    expect(host.querySelector('.conv-ref-chip-title')!.textContent!.endsWith('…')).toBe(true);
    expect(getMountedSurfaces().some(entry => entry.id === 'conv-refs')).toBe(true);

    host.querySelectorAll<HTMLButtonElement>('.conv-ref-chip-remove')[1].click();
    expect(onRemove).toHaveBeenCalledWith(1);

    renderConvRefChipsInto(host, [], 'Remove reference', onRemove);
    expect(host.querySelectorAll('.conv-ref-chip').length).toBe(0);
    expect(getMountedSurfaces().some(entry => entry.id === 'conv-refs')).toBe(false);
  });
});
