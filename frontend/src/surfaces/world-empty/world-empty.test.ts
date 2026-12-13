// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import { getMountedSurfaces } from '../runtime';
import { mountWorldEmptySurface, type WorldEmptyProps } from './index';

function makeProps(overrides: Partial<WorldEmptyProps> = {}): WorldEmptyProps {
  return {
    visible: true,
    loadFailed: false,
    activating: false,
    title: '你的办公室',
    subtitle: '数据不出本地，在微信 / 企微 / 飞书随时派活，交付物逐项可溯源。',
    classicLabel: '对话',
    retryLabel: '重试',
    activateLabel: '激活办公室',
    activatingLabel: '正在激活…',
    openPaperLabel: '论文阅读',
    connectSubsLabel: '连接订阅',
    ...overrides,
  };
}

describe('WorldEmptySurface', () => {
  it('stamps provenance, renders launchpad + classic CTAs, and toggles retry on load failure', () => {
    const host = document.createElement('div');
    host.className = 'w-empty';
    document.body.append(host);
    const onClassic = vi.fn();
    const onRetry = vi.fn();
    const onActivate = vi.fn();
    const onOpenPaper = vi.fn();
    const onConnectSubs = vi.fn();

    const handle = mountWorldEmptySurface(host, makeProps({ visible: false }), {
      onClassic,
      onRetry,
      onActivate,
      onOpenPaper,
      onConnectSubs,
    });

    try {
      expect(host.dataset.surface).toBe('world-empty');
      expect(host.dataset.surfaceOwner).toBe('frontend/src/surfaces/world-empty/index.ts');
      expect(host.hidden).toBe(true);
      expect(getMountedSurfaces().some(entry => entry.id === 'world-empty')).toBe(true);

      handle.update(makeProps({ visible: true, loadFailed: false }));
      expect(host.hidden).toBe(false);
      expect(host.querySelector('[data-part="subtitle"]')?.textContent).toContain('数据不出本地');
      expect(host.querySelector<HTMLElement>('.w-empty-actions')!.hidden).toBe(false);
      expect(host.querySelector<HTMLButtonElement>('[data-office-discovery-retry]')!.hidden).toBe(true);

      host.querySelector<HTMLButtonElement>('[data-office-activate]')!.click();
      host.querySelector<HTMLButtonElement>('[data-world-enter-chat]')!.click();
      host.querySelector<HTMLButtonElement>('[data-office-open-paper]')!.click();
      host.querySelector<HTMLButtonElement>('[data-office-connect-subs]')!.click();
      expect(onActivate).toHaveBeenCalledTimes(1);
      expect(onClassic).toHaveBeenCalledTimes(1);
      expect(onOpenPaper).toHaveBeenCalledTimes(1);
      expect(onConnectSubs).toHaveBeenCalledTimes(1);

      handle.update(
        makeProps({
          visible: true,
          loadFailed: true,
          title: '办公室暂不可读',
        }),
      );
      expect(host.textContent).toContain('办公室暂不可读');
      expect(host.querySelector('[data-part="subtitle"]')).toBeNull();
      expect(host.querySelector('[data-office-activate]')).toBeNull();
      host.querySelector<HTMLButtonElement>('[data-world-enter-chat]')!.click();
      expect(onClassic).toHaveBeenCalledTimes(2);
      const retryBtn = host.querySelector<HTMLButtonElement>('[data-office-discovery-retry]')!;
      expect(retryBtn.hidden).toBe(false);
      retryBtn.click();
      expect(onRetry).toHaveBeenCalledTimes(1);
    } finally {
      handle.dispose();
      host.remove();
    }

    expect(getMountedSurfaces().some(entry => entry.id === 'world-empty')).toBe(false);
  });
});
