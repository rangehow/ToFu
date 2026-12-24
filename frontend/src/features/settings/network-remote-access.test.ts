// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { DevicesSnapshot } from '../devices/live';

const mockRequest = vi.fn();

vi.mock('../../api/transport', () => ({
  request: (...args: unknown[]) => mockRequest(...args),
}));

vi.mock('../../i18n', () => ({
  t: (key: string) => key,
}));

vi.mock('../../ui', () => ({
  toast: vi.fn(),
}));

vi.mock('../devices/shell', () => ({
  getDevicesStore: () => ({
    snapshot: () => ({}) as DevicesSnapshot,
    subscribe: () => () => {},
  }),
}));

import {
  mountNetworkRemoteAccessCard,
  resetNetworkOwnerAuthCacheForTest,
  syncNetworkOwnerAuthCard,
  syncNetworkRemoteAccessCard,
} from './network-remote-access';

async function settle() {
  for (let i = 0; i < 6; i += 1) await new Promise((r) => setTimeout(r, 0));
}

describe('Settings → Network Remote Access summary card & owner credentials', () => {
  afterEach(() => {
    document.body.innerHTML = '';
    resetNetworkOwnerAuthCacheForTest();
    mockRequest.mockReset();
    vi.restoreAllMocks();
  });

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

  it('mints and copies a 1-click passwordless magic login link as primary action', async () => {
    const writeText = vi.fn(async () => {});
    Object.defineProperty(navigator, 'clipboard', {
      configurable: true,
      value: { writeText },
    });
    mockRequest.mockImplementation(async (path: string) => {
      if (path === '/api/v4/auth/mode') {
        return {
          mode: 'open',
          owner_email: 'owner@example.com',
          owner_password_configured: true,
          owner_password_invalid: false,
        };
      }
      if (path === '/api/v4/resources/remote-access/mobile-link') {
        return {
          credential_id: 'k_magic1',
          credential_name: 'Mobile / Remote Access · Quick Login Link',
          credential_prefix: 'tofu_admin_magic',
          expires_at: 2_000_000_000,
          url: 'https://campus-demo.trycloudflare.com',
          login_url: 'https://campus-demo.trycloudflare.com/?token=tofu_admin_magic123',
          app_deep_link: 'tofu://connect?url=https%3A%2F%2Fcampus-demo.trycloudflare.com',
        };
      }
      throw new Error(`unexpected request: ${path}`);
    });

    document.documentElement.lang = 'zh-CN';
    document.body.innerHTML =
      '<div id="settingsNetworkRemoteAccessCard" data-active="true">' +
      '<p id="settingsNetworkRemoteStatus"></p>' +
      '<div id="settingsNetworkRemoteUrlRow">' +
      '<button id="settingsNetworkRemoteMagicBtn" type="button"></button>' +
      '<code id="settingsNetworkRemoteUrl">https://campus-demo.trycloudflare.com</code>' +
      '<button id="settingsNetworkRemoteCopyBtn" type="button"></button>' +
      '</div>' +
      '<button id="settingsNetworkRemoteOpenBtn" type="button"></button>' +
      '</div>' +
      '<div id="settingsNetworkOwnerAuthCard">' +
      '<p id="settingsNetworkOwnerAuthSummary"></p>' +
      '<button id="settingsNetworkOwnerAuthToggleBtn" type="button"></button>' +
      '<form id="settingsNetworkOwnerAuthForm" hidden>' +
      '<input id="settingsNetworkOwnerEmail" type="email">' +
      '<input id="settingsNetworkOwnerPassword" type="password">' +
      '<input id="settingsNetworkOwnerConfirm" type="password">' +
      '<button id="settingsNetworkOwnerAuthSaveBtn" type="submit"></button>' +
      '<button id="settingsNetworkOwnerAuthCancelBtn" type="button"></button>' +
      '<span id="settingsNetworkOwnerAuthMsg"></span>' +
      '</form>' +
      '</div>';

    mountNetworkRemoteAccessCard(document);
    await settle();

    // Owner email is displayed directly without leaking any password hash.
    expect(document.getElementById('settingsNetworkOwnerAuthSummary')!.textContent).toContain('owner@example.com');
    expect(document.getElementById('settingsNetworkOwnerAuthSummary')!.textContent)
      .toContain('settings.networkRemote.statusConfiguredSuffix');

    // Clicking primary magic-link button mints & copies ?token=... link instead of bare URL.
    document.getElementById('settingsNetworkRemoteMagicBtn')!.click();
    await settle();
    expect(mockRequest).toHaveBeenCalledWith(
      '/api/v4/resources/remote-access/mobile-link',
      expect.objectContaining({
        method: 'POST',
        json: expect.objectContaining({ url: 'https://campus-demo.trycloudflare.com' }),
      }),
    );
    expect(writeText).toHaveBeenCalledWith(
      'https://campus-demo.trycloudflare.com/?token=tofu_admin_magic123',
    );
  });

  it('displays unconfigured prompt and submits owner credentials reset inline', async () => {
    mockRequest.mockImplementation(async (path: string, opts?: { json?: Record<string, unknown> }) => {
      if (path === '/api/v4/auth/mode') {
        return {
          mode: 'open',
          owner_email: null,
          owner_password_configured: false,
          owner_password_invalid: false,
        };
      }
      if (path === '/api/v4/auth/owner-credentials') {
        return {
          owner_email: String(opts?.json?.email || '').toLowerCase(),
          owner_password_configured: true,
          owner_password_invalid: false,
        };
      }
      throw new Error(`unexpected request: ${path}`);
    });

    document.documentElement.lang = 'zh-CN';
    document.body.innerHTML =
      '<div id="settingsNetworkRemoteAccessCard" data-active="false">' +
      '<div id="settingsNetworkRemoteUrlRow" hidden><code id="settingsNetworkRemoteUrl"></code></div>' +
      '</div>' +
      '<div id="settingsNetworkOwnerAuthCard">' +
      '<p id="settingsNetworkOwnerAuthSummary"></p>' +
      '<button id="settingsNetworkOwnerAuthToggleBtn" type="button"></button>' +
      '<form id="settingsNetworkOwnerAuthForm" hidden>' +
      '<input id="settingsNetworkOwnerEmail" type="email">' +
      '<input id="settingsNetworkOwnerPassword" type="password">' +
      '<input id="settingsNetworkOwnerConfirm" type="password">' +
      '<button id="settingsNetworkOwnerAuthSaveBtn" type="submit"></button>' +
      '<button id="settingsNetworkOwnerAuthCancelBtn" type="button"></button>' +
      '<span id="settingsNetworkOwnerAuthMsg"></span>' +
      '</form>' +
      '</div>';

    syncNetworkOwnerAuthCard({ owner_password_configured: false, owner_email: null });
    expect(document.getElementById('settingsNetworkOwnerAuthSummary')!.textContent)
      .toContain('settings.networkRemote.statusUnconfigured');
    expect(document.getElementById('settingsNetworkOwnerAuthToggleBtn')!.textContent)
      .toContain('settings.networkRemote.setCredentials');

    mountNetworkRemoteAccessCard(document);
    await settle();

    document.getElementById('settingsNetworkOwnerAuthToggleBtn')!.click();
    const form = document.getElementById('settingsNetworkOwnerAuthForm') as HTMLFormElement;
    expect(form.hidden).toBe(false);

    (document.getElementById('settingsNetworkOwnerEmail') as HTMLInputElement).value = 'new@tofu.local';
    (document.getElementById('settingsNetworkOwnerPassword') as HTMLInputElement).value = 'secret-pass-99';
    (document.getElementById('settingsNetworkOwnerConfirm') as HTMLInputElement).value = 'secret-pass-99';
    form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }));
    await settle();

    expect(mockRequest).toHaveBeenCalledWith(
      '/api/v4/auth/owner-credentials',
      expect.objectContaining({
        method: 'POST',
        json: { email: 'new@tofu.local', password: 'secret-pass-99' },
      }),
    );
    expect(form.hidden).toBe(true);
    expect(document.getElementById('settingsNetworkOwnerAuthSummary')!.textContent).toContain('new@tofu.local');
  });

  it('surfaces a clean recoverable error state when /api/v4/auth/mode fails instead of hanging on loading', async () => {
    mockRequest.mockRejectedValueOnce(new Error('network offline'));
    document.documentElement.lang = 'en';
    document.body.innerHTML =
      '<div id="settingsNetworkRemoteAccessCard" data-active="false">' +
      '<div id="settingsNetworkRemoteUrlRow" hidden><code id="settingsNetworkRemoteUrl"></code></div>' +
      '</div>' +
      '<div id="settingsNetworkOwnerAuthCard">' +
      '<p id="settingsNetworkOwnerAuthSummary"></p>' +
      '<button id="settingsNetworkOwnerAuthToggleBtn" type="button"></button>' +
      '<form id="settingsNetworkOwnerAuthForm" hidden></form>' +
      '</div>';

    mountNetworkRemoteAccessCard(document);
    await settle();

    const card = document.getElementById('settingsNetworkOwnerAuthCard')!;
    expect(card.dataset.authState).toBe('error');
    expect(document.getElementById('settingsNetworkOwnerAuthSummary')!.textContent)
      .toContain('settings.networkRemote.statusError');
  });
});
