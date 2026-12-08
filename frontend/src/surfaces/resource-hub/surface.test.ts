// @vitest-environment jsdom
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest';
import type { DevicesSnapshot, DevicesStore } from '../../features/devices/live';
import type { HubSnapshot } from '../../features/devices/hub-model';
import { mountResourceHubSurface } from './index';

beforeAll(() => {
  HTMLDialogElement.prototype.showModal = function showModal(this: HTMLDialogElement) { this.open = true; };
  HTMLDialogElement.prototype.close = function close(this: HTMLDialogElement) {
    if (!this.open) return;
    this.open = false;
    this.dispatchEvent(new Event('close'));
  };
  const scope = globalThis as unknown as { CSS?: { escape?: (value: string) => string } };
  scope.CSS = { ...(scope.CSS || {}), escape: scope.CSS?.escape || ((value: string) => value) };
});

afterEach(() => {
  document.body.replaceChildren();
  vi.restoreAllMocks();
});

function sampleHub(): HubSnapshot {
  return {
    schema: 'tofu.resource-hub/v1',
    generated_at_ms: Date.UTC(2026, 11, 8, 8, 30),
    rev: 4,
    can_manage: true,
    sources: { fabric: 'ok', colab: 'ok', cloud_registry: 'ok', database: 'ok' },
    summary: {
      total: 4,
      online: 3,
      attention: 1,
      by_category: {
        nodes: { total: 1, online: 1, attention: 0 },
        compute: { total: 1, online: 1, attention: 0 },
        network: { total: 1, online: 0, attention: 1 },
        storage: { total: 1, online: 1, attention: 0 },
        subscriptions: { total: 0, online: 0, attention: 0 },
      },
      highlights: {
        gpu_count: 1,
        colab_configured: true,
        colab_connected: true,
        cloud_drives: 1,
        workspaces: 0,
        proxies: 1,
        browsers: 0,
        mcp_servers: 0,
        subscriptions: 1,
        model_providers: 1,
      },
    },
    presets: [
      {
        id: 'google_colab', category: 'compute', subtype: 'google_colab',
        name: 'Google Colab (Gemini)', provider: 'Google / Gemini', action_kind: 'open_colab',
        supports_endpoint: false, supports_mount: false, supports_secret: false,
      },
      {
        id: 'webdav', category: 'storage', subtype: 'webdav',
        name: 'WebDAV Cloud Drive', provider: 'WebDAV', action_kind: 'custom_form',
        supports_endpoint: true, supports_mount: true, supports_secret: true,
      },
    ],
    items: [
      {
        id: 'node:home',
        category: 'nodes',
        subtype: 'home_host',
        name: 'Tofu Home',
        provider: 'Local Host',
        status: 'online',
        summary: 'local · 16C · 64 GiB RAM',
        metrics: [{ label: 'CPU', value: '16C' }],
        tags: ['local'],
        source: 'fabric',
        managed: false,
        enabled: true,
        action: { kind: 'open_device', target: 'self' },
      },
      {
        id: 'colab:managed',
        category: 'compute',
        subtype: 'google_colab',
        name: 'Google Colab',
        provider: 'Google / Gemini',
        linked_subscription: 'Gemini / Colab',
        status: 'online',
        summary: 'Google Colab authorized · Ready for managed GPU/TPU runtimes',
        endpoint: 'https://colaboratory.googleapis.com',
        metrics: [{ label: 'Compute', value: 'GPU / TPU' }],
        tags: ['colab', 'gemini', 'gpu'],
        source: 'colab',
        managed: false,
        enabled: true,
        action: { kind: 'open_colab' },
      },
      {
        id: 'custom:gdrive-work',
        category: 'storage',
        subtype: 'google_drive',
        name: 'Google Drive · Research',
        provider: 'Google One',
        linked_subscription: 'Gemini AI Pro',
        status: 'online',
        summary: 'Google One · RW',
        endpoint: 'gdrive://research',
        mount_path: '/mnt/gdrive',
        access_mode: 'read_write',
        metrics: [{ label: 'Latency', value: '28 ms' }],
        tags: ['cloud', 'drive'],
        source: 'cloud_registry',
        managed: true,
        enabled: true,
        has_secret: true,
        version: 2,
        meta: { custom_id: 'gdrive-work' },
      },
      {
        id: 'proxy:main',
        category: 'network',
        subtype: 'proxy_pool',
        name: 'HK Edge Proxy',
        provider: 'Outbound Proxy',
        status: 'degraded',
        summary: 'Proxy · global',
        endpoint: 'http://hk-proxy.internal:7890',
        tags: ['proxy'],
        source: 'network_config',
        managed: false,
        enabled: true,
        action: { kind: 'open_settings_tab', target: 'network' },
      },
    ],
  };
}

function fakeStore(hub: HubSnapshot) {
  const snapshot: DevicesSnapshot = {
    fleet: null,
    sources: {
      nodes: { state: 'ok', value: [] },
      permissions: { state: 'absent' },
      defaults: { state: 'absent' },
      browsers: { state: 'ok', value: [] },
      waits: { state: 'ok', value: [] },
      home: { state: 'ok', value: { host: 'tofu-home' } },
      hub: { state: 'ok', value: hub },
    },
    loading: false,
    disconnected: false,
    syncedAt: hub.generated_at_ms,
    restartedAt: null,
    staleSources: [],
    ceilingReviews: new Map(),
  };
  const listeners = new Set<(s: DevicesSnapshot) => void>();
  const client = {
    createHubItem: vi.fn(async () => ({ item: hub.items[2] })),
    updateHubItem: vi.fn(async () => ({ item: hub.items[2] })),
    deleteHubItem: vi.fn(async () => ({ deleted: true, id: 'gdrive-work' })),
    probeHubItem: vi.fn(async () => ({
      item: hub.items[2],
      probe: { status: 'online' as const, probed_at_ms: Date.now(), latency_ms: 19, detail: 'Mounted directory reachable' },
    })),
  };
  const store = {
    client,
    snapshot: () => snapshot,
    subscribe(listener: (s: DevicesSnapshot) => void) {
      listeners.add(listener);
      listener(snapshot);
      return () => listeners.delete(listener);
    },
    refresh: vi.fn(async () => { listeners.forEach(l => l(snapshot)); }),
  };
  return { store: store as unknown as DevicesStore, client, refresh: store.refresh };
}

describe('resource-hub surface', () => {
  it('renders 5 pillars, filters by category/search, opens Colab, and probes custom cloud drives', async () => {
    const host = document.createElement('div');
    document.body.append(host);
    const { store, client } = fakeStore(sampleHub());
    const openColab = vi.fn();
    const openDevice = vi.fn();
    const openSettingsTab = vi.fn();
    const askResources = vi.fn();

    const ctrl = mountResourceHubSurface(host, {
      store,
      backToChat: vi.fn(),
      openDevice,
      openColab,
      openWizard: vi.fn(),
      openSettingsTab,
      askResources,
    });

    try {
      expect(host.getAttribute('data-surface')).toBe('resource-hub');
      expect(host.querySelectorAll('[data-hub-pillar]')).toHaveLength(5);
      expect(host.querySelectorAll('article.rh-card')).toHaveLength(4);

      // Click Compute pillar -> filters down to Google Colab card
      host.querySelector<HTMLButtonElement>('[data-hub-pillar="compute"]')!.click();
      expect(host.querySelectorAll('article.rh-card')).toHaveLength(1);
      expect(host.querySelector('article.rh-card')?.getAttribute('data-resource-id')).toBe('colab:managed');

      // Primary action on Colab card triggers openColab port
      host.querySelector<HTMLButtonElement>('article[data-resource-id="colab:managed"] .ui-btn--primary')!.click();
      expect(openColab).toHaveBeenCalledOnce();

      // Switch to Storage pillar -> probe Google Drive item
      host.querySelector<HTMLButtonElement>('[data-hub-pillar="storage"]')!.click();
      const driveCard = host.querySelector('article[data-resource-id="custom:gdrive-work"]')!;
      expect(driveCard).not.toBeNull();
      const probeBtn = [...driveCard.querySelectorAll<HTMLButtonElement>('button')]
        .find(b => b.textContent?.includes('Probe') || b.textContent?.includes('探测'));
      expect(probeBtn).toBeTruthy();
      probeBtn!.click();
      await vi.waitFor(() => expect(client.probeHubItem).toHaveBeenCalledWith('gdrive-work'));

      // Reset filter via search for "proxy" -> click Configure -> jumps to network tab
      host.querySelector<HTMLButtonElement>('[data-hub-pillar="storage"]')!.click();
      const search = host.querySelector<HTMLInputElement>('[data-focus-key="hub-search"]')!;
      search.value = 'proxy';
      search.dispatchEvent(new Event('input'));
      expect(host.querySelectorAll('article.rh-card')).toHaveLength(1);
      const cfgBtn = host.querySelector<HTMLButtonElement>('article[data-resource-id="proxy:main"] .ui-btn--secondary')!;
      cfgBtn.click();
      expect(openSettingsTab).toHaveBeenCalledWith('network');

      // Open Connect modal -> click Google Colab blueprint launches openColab
      ctrl.openConnectModal();
      const dialog = document.querySelector<HTMLDialogElement>('dialog.rh-modal-shell[open]')!;
      expect(dialog).not.toBeNull();
      dialog.querySelector<HTMLButtonElement>('[data-blueprint-id="google_colab"]')!.click();
      expect(openColab).toHaveBeenCalledTimes(2);
    } finally {
      ctrl.dispose();
    }
  });
});
