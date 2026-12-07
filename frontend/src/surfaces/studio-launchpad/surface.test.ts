// @vitest-environment jsdom
/**
 * Unit specs for the studio-launchpad declarative surface.
 */
import { describe, expect, it, vi } from 'vitest';
import { mountStudioLaunchpadSurface } from './index';

describe('studio-launchpad surface', () => {
  it('mounts launchpad cards with provenance and forwards click launches cleanly', () => {
    const host = document.createElement('div');
    document.body.appendChild(host);
    const launched: string[] = [];

    const handle = mountStudioLaunchpadSurface(host, {
      language: 'en',
      t: (key) => key,
      onLaunchCard: (cardId) => { launched.push(cardId); },
    });

    expect(host.dataset.surface).toBe('studio-launchpad');
    const buttons = host.querySelectorAll<HTMLButtonElement>('button');
    expect(buttons.length).toBeGreaterThan(0);
    buttons[0].click();
    expect(launched).toHaveLength(1);

    handle.dispose();
    host.remove();
  });
});
