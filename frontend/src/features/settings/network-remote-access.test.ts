// @vitest-environment jsdom
import { describe, expect, it, vi } from 'vitest';
import type { DevicesSnapshot } from '../devices/live';

vi.mock('../../i18n', () => ({
  t: (key: string) => key,
}));

vi.mock('../devices/shell', () => ({
  getDevicesStore: () => ({
    snapshot: () => ({}) as DevicesSnapshot,
    subscribe: () => () => {},
  }),
}));

import { syncNetworkRemoteAccessCard } from './network-remote-access';

describe('Settings → Network Remote Access summary card', () => {
  it('shows active public URL and live state when tunnel is running and resets when stopped', () => {
    document.body.innerHTML =
      '<div id="settingsNetworkRemoteAccessCard" data-active="false">' +
      '<p id="settingsNetworkRemoteStatus"></p>' +
      '<div id="settingsNetworkRemoteUrlRow" hidden><code id="settingsNetworkRemoteUrl"></code></div>' +
      '<button id="settingsNetworkRemoteOpenBtn"></button>' +
      '</div>';

    const activeSnap = {
      sources: {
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

    syncNetworkRemoteAccessCard(activeSnap);
    expect(document.getElementById('settingsNetworkRemoteAccessCard')!.dataset.active).toBe('true');
    expect(document.getElementById('settingsNetworkRemoteStatus')!.textContent).toBe('devicesPage.remote.liveBannerTitle');
    expect(document.getElementById('settingsNetworkRemoteUrlRow')!.hidden).toBe(false);
    expect(document.getElementById('settingsNetworkRemoteUrl')!.textContent).toBe('https://campus-demo.trycloudflare.com');
    expect(document.getElementById('settingsNetworkRemoteOpenBtn')!.textContent).toBe('devicesPage.hub.mobileConnectLive');

    const idleSnap = { sources: {} } as unknown as DevicesSnapshot;
    syncNetworkRemoteAccessCard(idleSnap);
    expect(document.getElementById('settingsNetworkRemoteAccessCard')!.dataset.active).toBe('false');
    expect(document.getElementById('settingsNetworkRemoteUrlRow')!.hidden).toBe(true);
    expect(document.getElementById('settingsNetworkRemoteOpenBtn')!.textContent).toBe('devicesPage.hub.mobileConnectBtn');
  });
});
