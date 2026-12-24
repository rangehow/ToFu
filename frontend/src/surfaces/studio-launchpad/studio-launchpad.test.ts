// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import { getMountedSurfaces } from '../runtime';
import { mountStudioLaunchpadSurface } from './index';

describe('StudioLaunchpadSurface', () => {
  afterEach(() => {
    document.body.innerHTML = '';
  });

  it('mounts 4 declarative launch cards with provenance, wires click actions, and disposes cleanly', () => {
    const host = document.createElement('div');
    document.body.appendChild(host);

    const onLaunchCard = vi.fn();
    const handle = mountStudioLaunchpadSurface(host, {
      t: key => `[${key}]`,
      onLaunchCard,
      language: 'zh',
    });

    expect(host.dataset.surface).toBe('studio-launchpad');
    expect(host.dataset.surfaceOwner).toBe('frontend/src/surfaces/studio-launchpad/index.ts');
    expect(getMountedSurfaces().some(entry => entry.id === 'studio-launchpad')).toBe(true);

    const cards = host.querySelectorAll<HTMLButtonElement>('.welcome-studio-card');
    expect(cards.length).toBe(4);
    expect(Array.from(cards).map(el => el.dataset.studioCard)).toEqual([
      'project', 'paper', 'knowledge', 'deliverables',
    ]);

    cards[1].click();
    expect(onLaunchCard).toHaveBeenCalledWith('paper');

    expect(cards[1].querySelector('.welcome-studio-card__title')?.textContent?.trim()).toBe('[welcome.intent.paperTitle]');
    expect(cards[1].querySelector('.welcome-studio-card__desc')?.textContent?.trim()).toBe('[welcome.intent.paperDesc]');

    // Re-mounting same host patches incrementally without rebuilding card DOM identity
    const firstCardNode = cards[0];
    mountStudioLaunchpadSurface(host, { language: 'en' });
    expect(host.querySelector('.welcome-studio-card')).toBe(firstCardNode);

    handle.dispose();
    expect(getMountedSurfaces().some(entry => entry.id === 'studio-launchpad')).toBe(false);
    expect(host.children.length).toBe(0);
  });
});
