// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { featureRegistry } from '../../feature-registry';
import clientsPanel from '../../settings-panels/clients.html?raw';
import { captureWebInstallPrompt } from '../../web-install';
import type { DevicesSnapshot, DevicesStore } from '../devices/live';

const { mockGetDevicesStore, mockToast } = vi.hoisted(() => ({
  mockGetDevicesStore: vi.fn(),
  mockToast: vi.fn(),
}));

vi.mock('../../i18n', () => ({
  t: (key: string, args: Record<string, string> = {}) =>
    Object.keys(args).length ? `${key}:${JSON.stringify(args)}` : key,
}));

vi.mock('../../ui', async (orig) => ({
  ...await orig<typeof import('../../ui')>(),
  toast: mockToast,
}));

vi.mock('../devices/shell', () => ({
  getDevicesStore: () => mockGetDevicesStore(),
}));

import {
  destroyClientsTab,
  populateClientsTab,
  resetClientsCenterForTests,
} from './clients-center';

function makeStore(overrides: {
  remoteStatus?: unknown;
  mintMobileLink?: ReturnType<typeof vi.fn>;
} = {}) {
  const listeners = new Set<(snap: DevicesSnapshot) => void>();
  const snapshot: DevicesSnapshot = {
    fleet: {
      rows: [
        {
          key: 'node:desk-1',
          nodeId: 'desk-1',
          credentialId: 'c1',
          kind: 'computer',
          name: 'Studio Mac',
          state: 'online',
          lastSeenMs: Date.now(),
          rttMs: 10,
          version: '0.20.0',
          outdated: false,
          system: 'macOS',
          route: 'direct',
          fingerprint: '',
          shareRoots: [],
          running: 0,
          waiting: 0,
          declared: {},
          permissions: null,
          isDefault: false,
          capabilities: [],
          inProcess: false,
        },
      ],
      groups: [],
      livenessWindowS: 60,
      defaults: {},
    },
    sources: {
      nodes: { state: 'ok', value: [] },
      permissions: { state: 'ok', value: { permissions: {}, rev: 1 } },
      defaults: { state: 'ok', value: { defaults: {} } },
      browsers: { state: 'ok', value: [] },
      waits: { state: 'ok', value: [] },
      home: { state: 'ok', value: { host: 'localhost:15000' } },
    },
    loading: false,
    disconnected: false,
    syncedAt: Date.now(),
    restartedAt: null,
    staleSources: [],
    ceilingReviews: new Map(),
  };

  const store = {
    snapshot: () => snapshot,
    subscribe: vi.fn((fn: (snap: DevicesSnapshot) => void) => {
      listeners.add(fn);
      fn(snapshot);
      return () => { listeners.delete(fn); };
    }),
    refresh: vi.fn(async () => {}),
    client: {
      remoteAccessStatus: vi.fn(async () => overrides.remoteStatus ?? {}),
      mintMobileLink: overrides.mintMobileLink ?? vi.fn(async () => ({
        credential_id: 'k-mob',
        credential_name: 'Mobile',
        credential_prefix: 'tofu_mob',
        expires_at: 1800000000,
        url: 'https://demo.trycloudflare.com',
        login_url: 'https://demo.trycloudflare.com/?token=magic123',
        login_qr: 'data:image/png;base64,MAGICQR',
        app_deep_link: 'tofu://connect',
      })),
    },
    _listeners: listeners,
  } as unknown as DevicesStore & { _listeners: Set<(snap: DevicesSnapshot) => void> };
  return store;
}

const releaseUrl = 'https://github.com/rangehow/ToFu/releases/latest';
const sha = 'abcdef12'.repeat(8);

beforeEach(() => {
  document.body.innerHTML = clientsPanel;
  mockToast.mockClear();
  vi.stubGlobal('apiUrl', (path: string) => path);
  Object.assign(featureRegistry, {
    Api: {
      desktop: {
        status: vi.fn(async () => ({
          visitor_os: 'windows',
          distribution_status: 'ready',
          download_url: releaseUrl,
          downloads: [{
            os: 'windows',
            arch: 'x86_64',
            format: 'zip',
            filename: 'Tofu-0.20.0-windows-x86_64.zip',
            url: '/api/v4/desktop/download/Tofu-0.20.0-windows-x86_64.zip',
            version: '0.20.0',
            runtime_kind: 'rust-native',
            sha256: sha,
          }],
        })),
      },
      health: {
        info: vi.fn(async () => ({ version: '0.20.0' })),
      },
      browser: {
        status: vi.fn(async () => ({
          connected: true,
          servedExtVersion: '2.1.0',
          clients: [{
            client_id: 'ext-1',
            ext_version: '2.1.0',
            protocol_version: 2,
            capabilities: ['read', 'devtools_console', 'js_debugger'],
          }],
        })),
      },
    },
    closeSettings: vi.fn(),
    switchSettingsTab: vi.fn(),
    openBrowserExtensionModal: vi.fn(),
  });
});

afterEach(() => {
  resetClientsCenterForTests();
  vi.unstubAllGlobals();
  for (const k of ['Api', 'closeSettings', 'switchSettingsTab', 'openBrowserExtensionModal']) {
    delete featureRegistry[k];
  }
  document.body.innerHTML = '';
  history.replaceState(null, '', '/');
  vi.restoreAllMocks();
});

describe('Multi-Client Center (clients-center)', () => {
  it('renders desktop portable ZIP, CLI commands, localhost mobile empty state, browser badges, SDK, and cleans up on destroy', async () => {
    const store = makeStore({ remoteStatus: {} });
    mockGetDevicesStore.mockReturnValue(store);

    await populateClientsTab(document);

    // Desktop card renders connected node count, Windows portable .zip link, and CLI one-liners
    const desktopCard = document.getElementById('clientsDesktopCard')!;
    expect(desktopCard.textContent).toContain('settings.clients.desktopNodesCount:{"online":"1","total":"1"}');
    const zipLink = desktopCard.querySelector<HTMLAnchorElement>('a.stg-desktop-row');
    expect(zipLink?.getAttribute('href')).toBe('/api/v4/desktop/download/Tofu-0.20.0-windows-x86_64.zip');
    expect(zipLink?.textContent).toContain('settings.desktopPortableZip');

    // Localhost empty state appears instead of silent blank
    const mobileCard = document.getElementById('clientsMobileCard')!;
    expect(mobileCard.querySelector('[data-clients-local-only="true"]')).not.toBeNull();
    expect(mobileCard.textContent).toContain('settings.clientLocalOnlyHint');

    // Browser extension card shows live count, protocol v2, and DevTools Bridge
    const browserCard = document.getElementById('clientsBrowserCard')!;
    expect(browserCard.textContent).toContain('v2.1.0');
    expect(browserCard.textContent).toContain('settings.browserDevtoolsReady');

    // Developer card includes tofu node --join and @rangehow/tofu-sdk
    const devCard = document.getElementById('clientsDevCard')!;
    expect(devCard.textContent).toContain('tofu node --join');
    expect(devCard.textContent).toContain('@rangehow/tofu-sdk');

    // Cleanup unsubscribes from store
    expect(store._listeners.size).toBe(1);
    destroyClientsTab();
    expect(store._listeners.size).toBe(0);
  });

  it('renders GitHub Releases fallback when local desktop downloads are empty, toggles Chat/Resources destination, mints Magic Link/QR, and wires PWA install', async () => {
    (featureRegistry.Api as { desktop: { status: ReturnType<typeof vi.fn> } }).desktop.status
      .mockResolvedValueOnce({
        visitor_os: 'macos',
        distribution_status: 'unavailable',
        downloads: [],
        download_url: releaseUrl,
      });

    const prompt = vi.fn().mockResolvedValue(undefined);
    captureWebInstallPrompt(Object.assign(new Event('beforeinstallprompt'), { prompt }));

    const store = makeStore({
      remoteStatus: {
        runtime: { state: 'running' },
        connect: {
          url: 'https://demo.trycloudflare.com',
          web_qr: 'data:image/png;base64,WEBQR',
        },
      },
    });
    mockGetDevicesStore.mockReturnValue(store);

    await populateClientsTab(document);

    // GitHub Releases fallback renders
    const releaseLink = document.querySelector<HTMLAnchorElement>('#clientsDesktopDownloads a.stg-desktop-release-link');
    expect(releaseLink?.getAttribute('href')).toBe(releaseUrl);

    // Destination toggles between / and #/resources
    expect(document.getElementById('clientsMobileUrlCode')?.textContent).toBe('https://demo.trycloudflare.com/');
    document.querySelector<HTMLButtonElement>('button[data-clients-dest="resources"]')!.click();
    expect(document.getElementById('clientsMobileUrlCode')?.textContent).toBe('https://demo.trycloudflare.com/#/resources');

    // Mint passwordless Magic Login Link & QR
    document.getElementById('clientsMintMagicBtn')!.click();
    await vi.waitFor(() => expect(document.getElementById('clientsMagicResultBanner')).not.toBeNull());
    expect(document.getElementById('clientsMagicResultBanner')?.textContent)
      .toContain('https://demo.trycloudflare.com/?token=magic123');
    expect(document.querySelector('#clientsMagicResultBanner img')?.getAttribute('src'))
      .toBe('data:image/png;base64,MAGICQR');

    // PWA install button fires captured prompt
    document.getElementById('clientsWebInstallBtn')!.click();
    expect(prompt).toHaveBeenCalledOnce();
  });
});
