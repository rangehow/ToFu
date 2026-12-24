// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import type { DevicesSnapshot } from './devices/live';
import { pillStatus, syncRemoteAccessTopbar, welcomeInstallVisible } from './devices-pill';

const connected = vi.hoisted(() => ({
  fleet: { rows: [], groups: [], livenessWindowS: null, defaults: null },
  sources: { browsers: { state: 'ok', value: [{ client_id: 'c1' }] } },
  loading: false, disconnected: false, syncedAt: 1, restartedAt: null,
  staleSources: [], ceilingReviews: new Map(),
})) as unknown as DevicesSnapshot;

vi.mock('./devices/shell', () => ({
  getDevicesStore: () => ({
    snapshot: () => connected,
    subscribe: (listener: (value: DevicesSnapshot) => void) => {
      listener(connected);
      return () => {};
    },
  }),
}));

const withBrowsers = (browsers: unknown): DevicesSnapshot =>
  ({ sources: { browsers } }) as unknown as DevicesSnapshot;

describe('welcomeInstallVisible', () => {
  it('keeps the recommendation while the browser status is unknown, failed or empty', () => {
    expect(welcomeInstallVisible({} as DevicesSnapshot)).toBe(true);
    expect(welcomeInstallVisible(withBrowsers({ state: 'failed', message: 'offline' }))).toBe(true);
    expect(welcomeInstallVisible(withBrowsers({ state: 'absent' }))).toBe(true);
    expect(welcomeInstallVisible(withBrowsers({ state: 'ok', value: [] }))).toBe(true);
  });

  it('retires the recommendation once a browser client is connected', () => {
    expect(welcomeInstallVisible(connected)).toBe(false);
    expect(welcomeInstallVisible({ ...connected, disconnected: true } as DevicesSnapshot)).toBe(false);
  });
});

describe('mountDevicesPill', () => {
  it('hides the CTA and keeps it hidden when newChat rebuilds the welcome screen', async () => {
    const { mountDevicesPill } = await import('./devices-pill');
    document.body.innerHTML =
      '<a id="sidebarDevicesPill" href="#/devices"><span data-devices-pill-status></span></a>' +
      '<div id="chatInner"><div class="welcome" id="welcome">' +
      '<div id="welcomeBrowserInstall"></div></div></div>';
    mountDevicesPill();
    const cta = () => document.getElementById('welcomeBrowserInstall') as HTMLElement;
    await vi.waitFor(() => expect(cta().hidden).toBe(true));

    document.getElementById('chatInner')!.innerHTML =
      '<div class="welcome" id="welcome"><div id="welcomeBrowserInstall"></div></div>';
    await vi.waitFor(() => expect(cta().hidden).toBe(true));
  });

  it('degrades cleanly when a stubbed server returns an empty {} resource hub payload', () => {
    const malformed = {
      ...connected,
      sources: { ...connected.sources, hub: { state: 'ok', value: {} } },
    } as unknown as DevicesSnapshot;
    const status = pillStatus(malformed);
    expect(status.tone).toBe('idle');
    expect(typeof status.text).toBe('string');
  });

  it('stores a pending resource-hub intent when Quick-Peek triggers navigation before the surface mounts', async () => {
    vi.resetModules();
    Object.defineProperty(window, 'matchMedia', {
      configurable: true,
      value: () => ({ matches: false }),
    });
    const { mountDevicesPill } = await import('./devices-pill');
    const { consumePendingResourceHubIntent } = await import('./devices/navigation');
    consumePendingResourceHubIntent();
    document.body.innerHTML =
      '<div id="sidebarResourceDock">' +
      '<a id="sidebarDevicesPill" href="#/resources"><span data-devices-pill-status></span></a>' +
      '<button id="resourceDockPeekBtn" type="button"></button>' +
      '<div id="resourceDockPeek" hidden></div>' +
      '</div>';
    mountDevicesPill();
    document.getElementById('resourceDockPeekBtn')!.click();
    const addBtn = document.querySelector<HTMLButtonElement>('.resource-dock__peek-action--primary')!;
    expect(addBtn).not.toBeNull();
    addBtn.click();
    expect(consumePendingResourceHubIntent()).toEqual({ category: 'all', openAdd: true });

    document.getElementById('resourceDockPeekBtn')!.click();
    const firstRow = document.querySelector<HTMLButtonElement>('.resource-dock__peek-row')!;
    firstRow.click();
    expect(consumePendingResourceHubIntent()).toEqual({ category: 'nodes', openAdd: false });
  });

  it('syncs the topbar remote access button state and URL tooltip from hub highlights', () => {
    document.body.innerHTML =
      '<button id="remoteAccessTopbarBtn" data-active="false">' +
      '<span data-remote-topbar-label>Phone Connect</span></button>';
    const live = {
      ...connected,
      sources: {
        ...connected.sources,
        hub: {
          state: 'ok',
          value: {
            summary: {
              total: 1,
              online: 1,
              attention: 0,
              by_category: {},
              highlights: {
                remote_access_active: true,
                remote_access_url: 'https://campus-demo.trycloudflare.com',
                cloud_drives: 0,
                gpu_count: 0,
              },
            },
            items: [],
          },
        },
      },
    } as unknown as DevicesSnapshot;

    syncRemoteAccessTopbar(live);
    const btn = document.getElementById('remoteAccessTopbarBtn')!;
    expect(btn.dataset.active).toBe('true');
    expect(btn.title).toContain('https://campus-demo.trycloudflare.com');

    syncRemoteAccessTopbar(connected);
    expect(btn.dataset.active).toBe('false');
    expect(btn.title).not.toContain('trycloudflare.com');
  });
});
