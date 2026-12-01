// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import { getMountedSurfaces } from '../runtime';
import { mountWorldEmptySurface, type WorldEmptyProps } from './index';

function makeProps(overrides: Partial<WorldEmptyProps> = {}): WorldEmptyProps {
  return {
    visible: true,
    loadFailed: false,
    eyebrow: 'Tofu 办公室',
    title: '你的办公室',
    description: '还没有团队。',
    classicLabel: '在经典界面打开',
    retryLabel: '重试',
    ...overrides,
  };
}

describe('WorldEmptySurface', () => {
  it('stamps provenance, renders classic CTA, and toggles retry on load failure', () => {
    const host = document.createElement('div');
    host.className = 'w-empty';
    document.body.append(host);
    const onClassic = vi.fn();
    const onRetry = vi.fn();

    const handle = mountWorldEmptySurface(host, makeProps({ visible: false }), {
      onClassic,
      onRetry,
    });

    try {
      expect(host.dataset.surface).toBe('world-empty');
      expect(host.dataset.surfaceOwner).toBe('frontend/src/surfaces/world-empty/index.ts');
      expect(host.hidden).toBe(true);
      expect(getMountedSurfaces().some(entry => entry.id === 'world-empty')).toBe(true);

      handle.update(makeProps({ visible: true, loadFailed: false }));
      expect(host.hidden).toBe(false);
      expect(host.querySelector('[data-office-discovery-retry]')).toBeNull();
      const enterBtn = host.querySelector<HTMLButtonElement>('[data-world-enter-chat]')!;
      expect(enterBtn.textContent?.trim()).toBe('在经典界面打开');
      enterBtn.click();
      expect(onClassic).toHaveBeenCalledTimes(1);

      handle.update(
        makeProps({
          visible: true,
          loadFailed: true,
          title: '办公室暂不可读',
        }),
      );
      expect(host.textContent).toContain('办公室暂不可读');
      const retryBtn = host.querySelector<HTMLButtonElement>('[data-office-discovery-retry]')!;
      expect(retryBtn).not.toBeNull();
      retryBtn.click();
      expect(onRetry).toHaveBeenCalledTimes(1);
    } finally {
      handle.dispose();
      host.remove();
    }

    expect(getMountedSurfaces().some(entry => entry.id === 'world-empty')).toBe(false);
  });
});
