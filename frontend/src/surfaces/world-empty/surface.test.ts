// @vitest-environment jsdom
/**
 * Unit specs for the world-empty declarative surface.
 */
import { describe, expect, it, vi } from 'vitest';
import { mountWorldEmptySurface } from './index';

describe('world-empty surface', () => {
  it('mounts with visibility sync, activation CTA, classic switch, and retry state', () => {
    const host = document.createElement('div');
    document.body.appendChild(host);
    const onClassic = vi.fn();
    const onRetry = vi.fn();
    const onActivate = vi.fn();

    const handle = mountWorldEmptySurface(
      host,
      {
        visible: true,
        loadFailed: false,
        title: 'Your Office',
        classicLabel: 'Open Classic Chat',
        retryLabel: 'Retry',
        activateLabel: 'Activate Office',
      },
      { onClassic, onRetry, onActivate },
    );

    expect(host.hidden).toBe(false);
    expect(host.dataset.surface).toBe('world-empty');
    host.querySelector<HTMLButtonElement>('[data-office-activate]')?.click();
    expect(onActivate).toHaveBeenCalledTimes(1);
    host.querySelector<HTMLButtonElement>('[data-world-enter-chat]')?.click();
    expect(onClassic).toHaveBeenCalledTimes(1);

    handle.update({
      visible: false,
      loadFailed: true,
      title: 'Your Office',
      classicLabel: 'Open Classic Chat',
      retryLabel: 'Retry',
    });
    expect(host.hidden).toBe(true);
    handle.dispose();
    host.remove();
  });
});
