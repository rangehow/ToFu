// @vitest-environment jsdom
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest';
import type { DevicesSnapshot, DevicesStore } from '../../features/devices/live';
import type { HubSnapshot } from '../../features/devices/hub-model';
import { consumePendingResourceHubIntent, publishResourceHubIntent } from '../../features/devices/navigation';
import { mountDevicesPage } from '../../features/devices/page';
import { openGdrive } from '../../features/devices/gdrive';
import { openRemoteAccess } from '../../features/devices/remote_access';
import type { DevicesClient } from '../../features/devices/client';
import { mountResourceHubSurface } from './index';
import { buildHighlightLines, humanSummaryLine, resolveHubStats } from './stats';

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
  consumePendingResourceHubIntent();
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
        storage: { total: 1, online: 1, attention: 0 },
        knowledge: { total: 0, online: 0, attention: 0 },
        network: { total: 1, online: 0, attention: 1 },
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
    saveResourceCharter: vi.fn(async (payload: Record<string, unknown>) => ({
      charter: {
        schema: 'tofu.resource-charter/v1',
        scope: 'global',
        strategy: (payload.strategy as 'free_first') || hub.charter?.strategy || 'free_first',
        allow_free_external_workers: (payload.allow_free_external_workers as boolean | undefined) ?? true,
        auto_fallback_on_free_failure: (payload.auto_fallback_on_free_failure as boolean | undefined) ?? true,
        worker_grants: {
          compute: true,
          storage: true,
          network: true,
          isolated_browser: true,
          desktop_nodes: [],
          personal_browser_domains: [],
          ...(hub.charter?.worker_grants || {}),
          ...((payload.worker_grants as Record<string, unknown>) || {}),
        },
        updated_at_ms: Date.now(),
      },
      inherited_from_global: false,
    })),
    resetSupplyHealth: vi.fn(async () => ({ cleared: 1, entries: [] })),
    probeAllHubItems: vi.fn(async () => ({
      probed: 1,
      online: 1,
      attention: 0,
      offline: 0,
      results: [],
    })),
    discoverHubResources: vi.fn(async () => ({
      candidates: [
        {
          id: 'discover:ollama',
          category: 'compute' as const,
          subtype: 'ollama',
          name: 'Ollama Local Runtime',
          provider: 'Ollama',
          detail: 'Local inference server detected on 127.0.0.1:11434',
          endpoint: 'http://127.0.0.1:11434/v1',
          already_registered: false,
          tags: ['local', 'ollama'],
        },
      ],
    })),
    listHubItemFiles: vi.fn(async () => ({
      item_id: 'baidu-main',
      name: '百度网盘 · 论文',
      driver: 'baidu_pan',
      path: '/',
      query: '',
      writable: true,
      files: [
        { id: '101', name: 'Papers', path: '/Papers', is_folder: true },
        { id: '102', name: 'notes.md', path: '/notes.md', is_folder: false, size_bytes: 42 },
      ],
    })),
    readHubItemFile: vi.fn(async () => ({
      file: { id: '102', name: 'notes.md', path: '/notes.md', is_folder: false, size_bytes: 42 },
      binary: false,
      size_bytes: 42,
      content: '# 百度网盘研究笔记\n原生直连读取成功',
    })),
    writeHubItemFile: vi.fn(async () => ({
      path: '/summary.md',
      bytes_written: 12,
      is_folder: false,
      ok: true,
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
  it('renders executive KPI summary, 4 human category pills, filters by health/group/search, opens Colab, probes drives, and moves verbose details to Inspector', async () => {
    const host = document.createElement('div');
    document.body.append(host);
    const hub = sampleHub();
    (hub as HubSnapshot & { stats?: unknown }).stats = {
      total: 4,
      by_health: { online: 3, healthy: 3, attention: 1, degraded: 1, offline: 0, unconfigured: 0 },
      by_category: {
        compute_gpu: { total: 1, online: 1, attention: 0, offline: 0 },
        hosts_ssh: { total: 1, online: 1, attention: 0, offline: 0 },
        storage_drives: { total: 1, online: 1, attention: 0, offline: 0 },
        services_tools: { total: 1, online: 0, attention: 1, offline: 0 },
        devices_remote: { total: 0, online: 0, attention: 0, offline: 0 },
      },
      highlights: {
        gpu_count: 2,
        gpu_vram_total_gib: 48,
        mounted_drives: 1,
        connected_hosts: 1,
        running_services: 0,
        paired_devices: 0,
        remote_access_active: false,
        free_models: 0,
        knowledge_sources: 0,
      },
    };
    const { store, client } = fakeStore(hub);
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
      // Executive KPI strip + health distribution bar + quiet capacity highlights
      expect(host.querySelector('[data-hub-summary="true"]')).not.toBeNull();
      expect(host.querySelector('[data-hub-kpi="all"] .rh-kpi__value')?.textContent).toBe('4');
      expect(host.querySelector('[data-hub-kpi="online"] .rh-kpi__value')?.textContent).toBe('3');
      expect(host.querySelector('[data-hub-kpi="attention"] .rh-kpi__value')?.textContent).toBe('1');
      expect(host.querySelector('[data-hub-kpi="offline"] .rh-kpi__value')?.textContent).toBe('0');
      expect(host.querySelector('[data-hub-health-bar="true"]')).not.toBeNull();
      const highlightText = host.querySelector('[data-hub-highlights="true"]')?.textContent ?? '';
      expect(highlightText).toContain('devicesPage.hub.hlGpuVram');
      expect(highlightText).toContain('devicesPage.hub.hlConnectedHosts');
      expect(highlightText).toContain('devicesPage.hub.hlMountedDrives');

      // 4 human-first category group pills + 4 calm 3-line cards (no raw path dumps on cards!)
      expect(host.querySelectorAll('[data-hub-group]')).toHaveLength(4);
      expect(host.querySelectorAll('article.rh-card')).toHaveLength(4);
      expect(host.querySelectorAll('article.rh-card code.rh-card__path')).toHaveLength(0);

      // Click Attention KPI -> instant health filter down to degraded proxy card
      host.querySelector<HTMLButtonElement>('[data-hub-kpi="attention"]')!.click();
      expect(host.querySelectorAll('article.rh-card')).toHaveLength(1);
      expect(host.querySelector('article.rh-card')?.getAttribute('data-resource-id')).toBe('proxy:main');
      // Clicking Attention KPI again toggles back to all
      host.querySelector<HTMLButtonElement>('[data-hub-kpi="attention"]')!.click();
      expect(host.querySelectorAll('article.rh-card')).toHaveLength(4);

      // Click Compute & Hosts pill -> shows Home host + Google Colab
      host.querySelector<HTMLButtonElement>('[data-hub-group="compute_hosts"]')!.click();
      expect(host.querySelectorAll('article.rh-card')).toHaveLength(2);
      expect(host.querySelector('article[data-resource-id="colab:managed"]')).not.toBeNull();

      // Primary action on Colab card triggers openColab port
      host.querySelector<HTMLButtonElement>('article[data-resource-id="colab:managed"] .ui-btn--primary')!.click();
      expect(openColab).toHaveBeenCalledOnce();

      // Switch to Storage & Drives pill -> probe Google Drive item and inspect verbose details in drawer
      host.querySelector<HTMLButtonElement>('[data-hub-group="storage_drives"]')!.click();
      const driveCard = host.querySelector('article[data-resource-id="custom:gdrive-work"]')!;
      expect(driveCard).not.toBeNull();
      const probeBtn = [...driveCard.querySelectorAll<HTMLButtonElement>('button')]
        .find(b => b.textContent?.includes('Probe') || b.textContent?.includes('探测'));
      expect(probeBtn).toBeTruthy();
      probeBtn!.click();
      await vi.waitFor(() => expect(client.probeHubItem).toHaveBeenCalledWith('gdrive-work'));

      // Clicking Details chevron opens slide-over Inspector containing full mount path, endpoint, and raw ID
      driveCard.querySelector<HTMLButtonElement>('[data-hub-inspect="true"]')!.click();
      const inspector = document.querySelector<HTMLDialogElement>('dialog.rh-inspector-shell[open]')!;
      expect(inspector).not.toBeNull();
      expect(inspector.textContent).toContain('/mnt/gdrive');
      expect(inspector.textContent).toContain('gdrive://research');
      expect(inspector.textContent).toContain('custom:gdrive-work');
      inspector.close();

      // Reset group filter via clicking active pill -> search for "proxy" -> click Configure -> jumps to network tab
      host.querySelector<HTMLButtonElement>('[data-hub-group="storage_drives"]')!.click();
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

  it('applies a pending intent published before mount and does not replay it on remount', () => {
    publishResourceHubIntent({ category: 'storage', openAdd: true });

    const host = document.createElement('div');
    document.body.append(host);
    const { store } = fakeStore(sampleHub());
    const ctrl = mountResourceHubSurface(host, {
      store,
      backToChat: vi.fn(),
      openDevice: vi.fn(),
      openWizard: vi.fn(),
    });
    try {
      expect(host.querySelectorAll('article.rh-card')).toHaveLength(1);
      expect(host.querySelector('article.rh-card')?.getAttribute('data-resource-id')).toBe('custom:gdrive-work');
      expect(document.querySelector<HTMLDialogElement>('dialog.rh-modal-shell[open]')).not.toBeNull();
    } finally {
      ctrl.dispose();
    }

    const host2 = document.createElement('div');
    document.body.append(host2);
    const ctrl2 = mountResourceHubSurface(host2, {
      store,
      backToChat: vi.fn(),
      openDevice: vi.fn(),
      openWizard: vi.fn(),
    });
    try {
      expect(host2.querySelectorAll('article.rh-card')).toHaveLength(4);
      expect(document.querySelector<HTMLDialogElement>('dialog.rh-modal-shell[open]')).toBeNull();
    } finally {
      ctrl2.dispose();
    }
  });

  it('clears the pending slot when a live mounted surface handles a published intent', () => {
    const host = document.createElement('div');
    document.body.append(host);
    const { store } = fakeStore(sampleHub());
    const ctrl = mountResourceHubSurface(host, {
      store,
      backToChat: vi.fn(),
      openDevice: vi.fn(),
      openWizard: vi.fn(),
    });
    try {
      publishResourceHubIntent({ category: 'compute', openAdd: false });
      expect(host.querySelectorAll('article.rh-card')).toHaveLength(1);
      expect(host.querySelector('article.rh-card')?.getAttribute('data-resource-id')).toBe('colab:managed');
      expect(consumePendingResourceHubIntent()).toBeNull();
    } finally {
      ctrl.dispose();
    }
  });

  it('preserves user form inputs and re-enables submit when add-modal submission fails', async () => {
    const host = document.createElement('div');
    document.body.append(host);
    const hub = sampleHub();
    const { store, client } = fakeStore(hub);
    client.createHubItem
      .mockRejectedValueOnce(new Error('Endpoint URL is unreachable'))
      .mockResolvedValueOnce({ item: hub.items[2] });

    const ctrl = mountResourceHubSurface(host, {
      store,
      backToChat: vi.fn(),
      openDevice: vi.fn(),
      openWizard: vi.fn(),
    });

    try {
      ctrl.openConnectModal();
      const dialog = document.querySelector<HTMLDialogElement>('dialog.rh-modal-shell[open]')!;
      expect(dialog).not.toBeNull();
      dialog.querySelector<HTMLButtonElement>('[data-blueprint-id="webdav"]')!.click();

      const form = dialog.querySelector<HTMLFormElement>('form.rh-form')!;
      const inputs = [...form.querySelectorAll<HTMLInputElement>('input.rh-form__input')];
      const selects = [...form.querySelectorAll<HTMLSelectElement>('select.rh-form__select')];
      const notes = form.querySelector<HTMLTextAreaElement>('textarea.rh-form__textarea')!;
      const probeCheck = form.querySelector<HTMLInputElement>('input[type="checkbox"]')!;
      const submitBtn = form.querySelector<HTMLButtonElement>('button[type="submit"]')!;

      // name, provider, endpoint, mount_path, subscription, secret
      const [nameInput, providerInput, endpointInput, mountInput, subInput, secretInput] = inputs;
      const [categorySelect, accessSelect] = selects;

      nameInput.value = 'Lab WebDAV Vault';
      providerInput.value = 'Nextcloud Lab';
      categorySelect.value = 'storage';
      accessSelect.value = 'read_only';
      endpointInput.value = 'https://bad-dav.example.invalid/dav';
      mountInput.value = '/mnt/lab-dav';
      subInput.value = 'Team Plan';
      secretInput.value = 's3cr3t-token';
      notes.value = 'Dataset mirror for experiments';
      probeCheck.checked = false;

      form.dispatchEvent(new Event('submit', { cancelable: true }));

      await vi.waitFor(() => {
        const banner = dialog.querySelector<HTMLElement>('.rh-modal-error');
        expect(banner).not.toBeNull();
        expect(banner!.textContent).toContain('Endpoint URL is unreachable');
      });

      // Exact same form node and every typed value must be preserved after error
      expect(dialog.querySelector('form.rh-form')).toBe(form);
      expect(submitBtn.disabled).toBe(false);
      expect(nameInput.value).toBe('Lab WebDAV Vault');
      expect(providerInput.value).toBe('Nextcloud Lab');
      expect(categorySelect.value).toBe('storage');
      expect(accessSelect.value).toBe('read_only');
      expect(endpointInput.value).toBe('https://bad-dav.example.invalid/dav');
      expect(mountInput.value).toBe('/mnt/lab-dav');
      expect(subInput.value).toBe('Team Plan');
      expect(secretInput.value).toBe('s3cr3t-token');
      expect(notes.value).toBe('Dataset mirror for experiments');
      expect(probeCheck.checked).toBe(false);

      // Fix only the endpoint and resubmit cleanly
      endpointInput.value = 'https://dav.example.com/dav';
      form.dispatchEvent(new Event('submit', { cancelable: true }));

      await vi.waitFor(() => expect(client.createHubItem).toHaveBeenCalledTimes(2));
      expect(client.createHubItem).toHaveBeenLastCalledWith(expect.objectContaining({
        name: 'Lab WebDAV Vault',
        provider: 'Nextcloud Lab',
        endpoint: 'https://dav.example.com/dav',
        mount_path: '/mnt/lab-dav',
        access_mode: 'read_only',
        linked_subscription: 'Team Plan',
        notes: 'Dataset mirror for experiments',
        secret: 's3cr3t-token',
      }));
      await vi.waitFor(() => expect(dialog.open).toBe(false));
    } finally {
      ctrl.dispose();
    }
  });

  it('keeps #devicesPageContainer scrollable and isolated, and keeps .rh-topbar non-sticky with modal/advanced styles', async () => {
    const { readFileSync } = await vi.importActual<{
      readFileSync(path: string, encoding: 'utf8'): string;
    }>('node:fs');
    const { fileURLToPath } = await vi.importActual<{ fileURLToPath(url: string): string }>('node:url');
    const { dirname } = await vi.importActual<{ dirname(path: string): string }>('node:path');
    const here = dirname(fileURLToPath(import.meta.url)) + '/';
    const pillCss = readFileSync(`${here}../../styles/application/38-devices-pill.css`, 'utf8');
    const hubCss = readFileSync(`${here}surface.css`, 'utf8');

    expect(pillCss).toMatch(/body\[data-workspace="devices"\]\s+#devicesPageContainer\s*\{[^}]*flex:\s*1/s);
    expect(pillCss).toMatch(/body\[data-workspace="devices"\]\s+#devicesPageContainer\s*\{[^}]*min-height:\s*0/s);
    expect(pillCss).toMatch(/body\[data-workspace="devices"\]\s+#devicesPageContainer\s*\{[^}]*overflow:\s*auto/s);
    expect(pillCss).toMatch(/body\[data-workspace="devices"\]\s+#devicesPageContainer\s*\{[^}]*isolation:\s*isolate/s);

    const topbarBlock = hubCss.match(/\.rh-topbar\s*\{[^}]*\}/s)?.[0] ?? '';
    expect(topbarBlock).not.toBe('');
    expect(topbarBlock).not.toMatch(/position:\s*sticky/);
    expect(topbarBlock).not.toMatch(/z-index:/);

    expect(hubCss).toContain('.rh-blueprints');
    expect(hubCss).toContain('.rh-form__grid');
    expect(hubCss).toContain('.rh-form__input');
    expect(hubCss).toContain('.rh-advanced__summary');
  });

  it('omits redundant legacy fleet disclosures in Resource Hub mode', () => {
    const root = document.createElement('div');
    document.body.append(root);
    const { store } = fakeStore(sampleHub());
    const page = mountDevicesPage(root, store, {
      backToChat: vi.fn(),
      openDevice: vi.fn(),
      openWizard: vi.fn(),
      ensureRelay: vi.fn(),
    });
    try {
      expect(root.querySelector('.rh-shell')).not.toBeNull();
      expect(root.querySelector('.resource-connections')).toBeNull();
      expect(root.querySelector('.devices-fleet')).toBeNull();
      expect(root.querySelectorAll('.rh-workbench details')).toHaveLength(0);
    } finally {
      page.dispose();
    }
  });

  it('wires Phone Connect topbar CTA, Google Drive card, and Remote Access card actions', () => {
    const host = document.createElement('div');
    document.body.append(host);
    const hub = sampleHub();
    hub.summary.highlights.gdrive_connected = true;
    hub.summary.highlights.remote_access_active = true;
    hub.items.push(
      {
        id: 'gdrive:managed',
        category: 'storage',
        subtype: 'google_drive',
        name: 'Google Drive',
        provider: 'Google One / Drive API v3',
        status: 'online',
        summary: 'alice@example.edu · 10 GiB / 100 GiB',
        source: 'google_drive',
        managed: false,
        enabled: true,
        action: { kind: 'open_gdrive' },
      },
      {
        id: 'network:remote-access',
        category: 'network',
        subtype: 'remote_access',
        name: 'Public Link & Mobile QR',
        provider: 'Cloudflare Quick Tunnel',
        status: 'online',
        summary: 'https://campus.trycloudflare.com',
        endpoint: 'https://campus.trycloudflare.com',
        source: 'remote_access',
        managed: false,
        enabled: true,
        action: { kind: 'open_remote_access' },
      },
    );
    const { store } = fakeStore(hub);
    const openGdrivePort = vi.fn();
    const openRemotePort = vi.fn();
    const ctrl = mountResourceHubSurface(host, {
      store,
      backToChat: vi.fn(),
      openDevice: vi.fn(),
      openGdrive: openGdrivePort,
      openRemoteAccess: openRemotePort,
      openWizard: vi.fn(),
    });
    try {
      const topRemoteBtn = host.querySelector<HTMLButtonElement>('[data-focus-key="remote"]');
      expect(topRemoteBtn).not.toBeNull();
      topRemoteBtn!.click();
      expect(openRemotePort).toHaveBeenCalledTimes(1);

      const driveBtn = host.querySelector<HTMLButtonElement>('article[data-resource-id="gdrive:managed"] .ui-btn--primary');
      expect(driveBtn).not.toBeNull();
      driveBtn!.click();
      expect(openGdrivePort).toHaveBeenCalledTimes(1);

      const remoteCardBtn = host.querySelector<HTMLButtonElement>('article[data-resource-id="network:remote-access"] .ui-btn--primary');
      expect(remoteCardBtn).not.toBeNull();
      remoteCardBtn!.click();
      expect(openRemotePort).toHaveBeenCalledTimes(2);
    } finally {
      ctrl.dispose();
    }
  });

  it('opens Remote Access console and mints a mobile login QR code', async () => {
    const client = {
      remoteAccessStatus: vi.fn(async () => ({
        config: {
          provider: 'custom_url' as const,
          auto_start: false,
          cloudflare_protocol: 'http2' as const,
          custom_public_url: 'https://campus.trycloudflare.com',
          has_cloudflare_token: false,
          has_frp_token: false,
          updated_at_ms: Date.now(),
        },
        runtime: {
          state: 'running' as const,
          provider: 'custom_url' as const,
          public_url: 'https://campus.trycloudflare.com',
          public_host: 'campus.trycloudflare.com',
          recent_logs: [],
        },
        binaries: {
          cloudflared: { installed: true, path: '/usr/bin/cloudflared', auto_install_supported: true },
          frpc: { installed: false, auto_install_supported: false },
        },
        tailscale: { installed: false, running: false },
        local_port: 15000,
        auth_mode: 'open',
        tunnel_auth_enforced: true,
        mobile_tokens: [],
        connect: {
          url: 'https://campus.trycloudflare.com',
          name: 'ToFu',
          deep_link: 'tofu://connect?url=https%3A%2F%2Fcampus.trycloudflare.com',
          app_qr: 'data:image/png;base64,AAAA',
          web_qr: 'data:image/png;base64,BBBB',
        },
      })),
      mintMobileLink: vi.fn(async () => ({
        credential_id: 'k_mob1',
        credential_name: 'Mobile · My Phone',
        credential_prefix: 'tofu_admin_1234',
        expires_at: Math.floor(Date.now() / 1000) + 86400 * 30,
        url: 'https://campus.trycloudflare.com',
        login_url: 'https://campus.trycloudflare.com/?token=tofu_admin_123456',
        login_qr: 'data:image/png;base64,CCCC',
        app_deep_link: 'tofu://connect?url=https%3A%2F%2Fcampus.trycloudflare.com',
        app_qr: 'data:image/png;base64,AAAA',
      })),
    } as unknown as DevicesClient;

    const close = openRemoteAccess(client, vi.fn());
    try {
      await vi.waitFor(() => {
        expect(document.querySelector('dialog.rh-remote-dialog[open]')).not.toBeNull();
        expect(document.querySelector('.rh-remote__qr-card')).not.toBeNull();
      });
      const mintBtn = document.querySelector<HTMLButtonElement>('.rh-remote__mint-row .ui-btn--primary')!;
      mintBtn.click();
      await vi.waitFor(() => {
        expect(client.mintMobileLink).toHaveBeenCalledOnce();
        const qrImg = document.querySelector<HTMLImageElement>('.rh-remote__qr-img');
        expect(qrImg?.src).toContain('data:image/png;base64,CCCC');
      });
    } finally {
      close();
    }
  });

  it('opens Google Drive dialog, browses cloud files, and previews a document', async () => {
    const client = {
      gdriveStatus: vi.fn(async () => ({
        configured: true,
        connected: true,
        account_email: 'alice@example.edu',
        storage_usage_bytes: 5 * 1024 ** 3,
        storage_limit_bytes: 100 * 1024 ** 3,
      })),
      gdriveFiles: vi.fn(async () => ({
        folder_id: 'root',
        query: '',
        files: [
          { id: 'doc-1', name: 'Research Plan', mime_type: 'application/vnd.google-apps.document', is_folder: false, size_bytes: 0 },
        ],
      })),
      gdriveReadFile: vi.fn(async () => ({
        file: { id: 'doc-1', name: 'Research Plan', mime_type: 'application/vnd.google-apps.document', is_folder: false },
        exported_mime: 'text/markdown',
        binary: false,
        size_bytes: 28,
        content: '# Research Plan\nReady to go.',
      })),
    } as unknown as DevicesClient;

    const close = openGdrive(client, false, vi.fn());
    try {
      await vi.waitFor(() => {
        expect(document.querySelector('.rh-gdrive__list')).not.toBeNull();
      });
      expect(document.querySelector('.rh-meter')?.getAttribute('aria-valuenow')).toBe('5');
      expect(document.querySelector('.rh-gdrive__row')?.textContent).toContain('0 B');
      const previewBtn = document.querySelector<HTMLButtonElement>('.rh-gdrive__row button')!;
      previewBtn.click();
      await vi.waitFor(() => {
        const pre = document.querySelector<HTMLElement>('.rh-gdrive__preview-code');
        expect(pre?.textContent).toContain('Ready to go.');
      });
      document.querySelector<HTMLButtonElement>('.rh-gdrive__preview-head button')!.click();
      await vi.waitFor(() => {
        expect(document.querySelector('.rh-gdrive__preview')).toBeNull();
      });
    } finally {
      close();
    }
  });

  it('renders Supply Waterfall, Charter policy controls, Opportunities radar, and resets cooled supplies', async () => {
    const hub = sampleHub();
    hub.summary.highlights.free_models = 5;
    hub.summary.highlights.companion_credits = 1;
    hub.summary.highlights.cooled_supplies = 1;
    hub.items[0].supply_tier = 'free';
    hub.items[0].free_quota = true;
    hub.supply_waterfall = [
      { tier: 'free', total: 5, healthy: 4, cooled: 1, sources: ['OpenCode Free'] },
      { tier: 'companion_credit', total: 1, healthy: 1, cooled: 0, sources: ['Bonus Credit'] },
      { tier: 'paid_byo', total: 2, healthy: 2, cooled: 0, sources: ['OpenAI'] },
    ];
    hub.charter = {
      schema: 'tofu.resource-charter/v1',
      scope: 'global',
      strategy: 'free_first',
      allow_free_external_workers: true,
      auto_fallback_on_free_failure: true,
      worker_grants: {
        compute: true,
        storage: true,
        network: true,
        isolated_browser: true,
        desktop_nodes: [],
        personal_browser_domains: [],
      },
      updated_at_ms: Date.now(),
    };
    hub.resilience = [
      {
        supply_id: 'opencode:opencode/minimax-m2.5-free',
        status: 'cooled',
        failure_class: 'rate_limit',
        detail: 'HTTP 429',
        consecutive_failures: 2,
        last_failure_at_ms: Date.now() - 5_000,
        cooled_until_ms: Date.now() + 60_000,
        updated_at_ms: Date.now(),
      },
    ];
    hub.opportunities = [
      {
        id: 'opp:cooled_supplies',
        kind: 'failover_active',
        tone: 'warn',
        title: '1 free supply cooling down',
        detail: 'Auto failover active.',
        action_kind: 'reset_supply_health',
      },
      {
        id: 'opp:free_api_hub',
        kind: 'unconfigured_free',
        tone: 'info',
        title: 'Connect OpenRouter :free models',
        detail: 'Add zero-cost API backup.',
        action_kind: 'open_settings_tab',
        action_target: 'api',
      },
    ];

    const host = document.createElement('div');
    document.body.append(host);
    const { store, client, refresh } = fakeStore(hub);
    const openSettingsTab = vi.fn();

    const ctrl = mountResourceHubSurface(host, {
      store,
      backToChat: vi.fn(),
      openDevice: vi.fn(),
      openColab: vi.fn(),
      openWizard: vi.fn(),
      openSettingsTab,
      askResources: vi.fn(),
    });

    try {
      // Auto-expanded because resilience has an active cooled supply
      expect(host.querySelector('[data-hub-waterfall="true"]')).not.toBeNull();
      expect(host.querySelectorAll('[data-supply-tier]')).toHaveLength(3);
      expect(host.querySelector('[data-hub-resilience-list="true"]')).not.toBeNull();
      const incident = host.querySelector('[data-resilience-supply-id="opencode:opencode/minimax-m2.5-free"]');
      expect(incident?.textContent).toContain('cooled');
      expect(incident?.textContent).toContain('rate_limit');
      expect(incident?.textContent).toContain('HTTP 429');
      expect(host.querySelectorAll('[data-opportunity-id]')).toHaveLength(2);

      // Change strategy pill to balanced
      host.querySelector<HTMLButtonElement>('[data-charter-strategy="balanced"]')!.click();
      await vi.waitFor(() => {
        expect(client.saveResourceCharter).toHaveBeenCalledWith({ strategy: 'balanced' });
        expect(refresh).toHaveBeenCalled();
      });

      // Toggle compute worker grant off
      host.querySelector<HTMLButtonElement>('[data-charter-toggle="compute"]')!.click();
      await vi.waitFor(() => {
        expect(client.saveResourceCharter).toHaveBeenCalledWith({
          worker_grants: {
            compute: false,
            storage: true,
            network: true,
            isolated_browser: true,
            desktop_nodes: [],
            personal_browser_domains: [],
          },
        });
      });

      // Click opportunity to reset cooled supplies
      host.querySelector<HTMLButtonElement>('[data-opportunity-id="opp:cooled_supplies"] button')!.click();
      await vi.waitFor(() => {
        expect(client.resetSupplyHealth).toHaveBeenCalledOnce();
      });

      // Click opportunity to open API settings tab
      host.querySelector<HTMLButtonElement>('[data-opportunity-id="opp:free_api_hub"] button')!.click();
      expect(openSettingsTab).toHaveBeenCalledWith('api');
    } finally {
      ctrl.dispose();
    }
  });

  it('browses domestic Baidu Netdisk natively, previews files, runs Probe All, and discovers local resources', async () => {
    const hub = sampleHub();
    hub.summary.total = 5;
    hub.summary.online = 4;
    hub.summary.by_category.storage.total = 2;
    hub.summary.by_category.storage.online = 2;
    hub.summary.highlights.domestic_drives = 1;
    hub.items.push({
      id: 'custom:baidu-main',
      category: 'storage',
      subtype: 'baidu_pan',
      name: '百度网盘 · 论文',
      provider: 'Baidu Pan Open API',
      status: 'online',
      summary: 'tofu_user (SVIP) · 200 GiB / 5.00 TiB',
      endpoint: 'https://pan.baidu.com',
      access_mode: 'read_write',
      source: 'cloud_registry',
      managed: true,
      enabled: true,
      has_secret: true,
      version: 1,
      last_probe: {
        status: 'online',
        probed_at_ms: Date.now(),
        latency_ms: 48,
        account_label: 'tofu_user (SVIP)',
        storage_used_bytes: 200 * 1024 ** 3,
        storage_total_bytes: 5 * 1024 ** 4,
      },
      action: { kind: 'browse_drive', target: 'baidu-main' },
      meta: { custom_id: 'baidu-main', cloud_driver: 'baidu_pan' },
    });
    hub.presets.push({
      id: 'baidu_pan',
      category: 'storage',
      subtype: 'baidu_pan',
      name: '百度网盘 (Baidu Netdisk)',
      provider: 'Baidu Pan Open API',
      action_kind: 'custom_form',
      supports_endpoint: true,
      supports_mount: true,
      supports_secret: true,
      region_group: 'cn',
      protocol: 'Baidu Open API / BDUSS',
      setup_guide: '填入开放平台 access_token 或网页版 BDUSS Cookie。',
      console_url: 'https://pan.baidu.com/union/console/applist',
      native_browse: true,
    });

    const host = document.createElement('div');
    document.body.append(host);
    const { store, client } = fakeStore(hub);
    const askResources = vi.fn();

    const ctrl = mountResourceHubSurface(host, {
      store,
      backToChat: vi.fn(),
      openDevice: vi.fn(),
      openWizard: vi.fn(),
      askResources,
    });

    try {
      // Clean 3-line Baidu card renders Browse Files primary action + Details chevron without badge sprawl
      const baiduCard = host.querySelector('article[data-resource-id="custom:baidu-main"]')!;
      expect(baiduCard).not.toBeNull();
      expect(baiduCard.querySelector('[data-hub-inspect="true"]')).not.toBeNull();
      expect(baiduCard.querySelector('.rh-card__path')).toBeNull();

      // Open unified Cloud Drive Browser modal -> list & preview notes.md
      const browseBtn = baiduCard.querySelector<HTMLButtonElement>('.ui-btn--primary')!;
      browseBtn.click();
      await vi.waitFor(() => {
        expect(client.listHubItemFiles).toHaveBeenCalledWith('baidu-main', { path: '/', limit: 100 }, expect.anything());
        expect(document.querySelectorAll('.rh-gdrive__row')).toHaveLength(2);
      });

      const fileRow = [...document.querySelectorAll<HTMLElement>('.rh-gdrive__row')]
        .find(r => r.textContent?.includes('notes.md'))!;
      fileRow.querySelector<HTMLButtonElement>('button.ui-btn--secondary')!.click();
      await vi.waitFor(() => {
        expect(client.readHubItemFile).toHaveBeenCalled();
        expect(document.querySelector('.rh-gdrive__preview-code')?.textContent).toContain('原生直连读取成功');
      });

      // Handoff file to chat carries customPrompt
      fileRow.querySelector<HTMLButtonElement>('button.ui-btn--ghost')!.click();
      expect(askResources).toHaveBeenCalledWith(expect.objectContaining({
        id: 'custom:baidu-main',
        name: '百度网盘 · 论文',
        customPrompt: expect.any(String),
      }));
      expect(askResources.mock.calls[0][0].customPrompt.length).toBeGreaterThan(0);

      // Probe All topbar button triggers concurrent batch probe
      host.querySelector<HTMLButtonElement>('[data-focus-key="probe-all"]')!.click();
      await vi.waitFor(() => expect(client.probeAllHubItems).toHaveBeenCalledOnce());

      // Auto-Discover modal scans & adds discovered Ollama in 1 click
      host.querySelector<HTMLButtonElement>('[data-focus-key="discover"]')!.click();
      await vi.waitFor(() => {
        expect(client.discoverHubResources).toHaveBeenCalledOnce();
        expect(document.querySelector('.rh-discover-row')?.textContent).toContain('Ollama Local Runtime');
      });
      document.querySelector<HTMLButtonElement>('.rh-discover-row__act button')!.click();
      await vi.waitFor(() => expect(client.createHubItem).toHaveBeenCalledWith(expect.objectContaining({
        subtype: 'ollama',
        endpoint: 'http://127.0.0.1:11434/v1',
      })));

      // Resource Store CN tab filters to domestic templates & displays setup guide
      ctrl.openConnectModal(undefined, 'cn');
      const modal = document.querySelector<HTMLDialogElement>('dialog.rh-modal-shell[open]')!;
      expect(modal.querySelector('[data-blueprint-id="baidu_pan"]')).not.toBeNull();
      expect(modal.querySelector('[data-blueprint-id="webdav"]')).toBeNull();
      modal.querySelector<HTMLButtonElement>('[data-blueprint-id="baidu_pan"]')!.click();
      expect(modal.querySelector('.rh-setup-guide')?.textContent).toContain('BDUSS');
    } finally {
      ctrl.dispose();
    }
  });

  it('prefers server stats, formats GPU VRAM/drive/host highlights, and keeps card summaries free of raw paths or URLs', () => {
    const hub = sampleHub();
    (hub as HubSnapshot & { stats?: unknown }).stats = {
      total: 4,
      by_health: { online: 3, healthy: 3, attention: 1, degraded: 1, offline: 0, unconfigured: 0 },
      by_category: {
        compute_gpu: { total: 1, online: 1, attention: 0, offline: 0 },
        hosts_ssh: { total: 1, online: 1, attention: 0, offline: 0 },
        storage_drives: { total: 1, online: 1, attention: 0, offline: 0 },
        services_tools: { total: 1, online: 0, attention: 1, offline: 0 },
        devices_remote: { total: 0, online: 0, attention: 0, offline: 0 },
      },
      highlights: {
        gpu_count: 2,
        gpu_vram_free_gib: 32,
        gpu_vram_total_gib: 48,
        mounted_drives: 3,
        connected_hosts: 2,
        running_services: 4,
        paired_devices: 1,
        remote_access_active: true,
        free_models: 0,
        knowledge_sources: 0,
      },
    };
    const stats = resolveHubStats(hub);
    expect(stats.total).toBe(4);
    expect(stats.by_health.online).toBe(3);

    const highlights = buildHighlightLines(stats, hub.summary.highlights);
    expect(highlights[0]).toBe('devicesPage.hub.hlGpuVramFree');
    expect(highlights).toContain('devicesPage.hub.hlMountedDrives');
    expect(highlights).toContain('devicesPage.hub.hlConnectedHosts');
    expect(highlights).toContain('devicesPage.hub.hlRunningServices');
    expect(highlights).toContain('devicesPage.hub.hlPairedDevices');
    expect(highlights).toContain('devicesPage.remote.highlightLive');

    // Legacy fallback when hub.stats is absent still partitions health and categories accurately
    const legacyStats = resolveHubStats(sampleHub());
    expect(legacyStats.total).toBe(4);
    expect(legacyStats.by_health.online + legacyStats.by_health.attention + legacyStats.by_health.offline).toBe(4);

    const driveItem = hub.items.find((i) => i.id === 'custom:gdrive-work')!;
    const summary = humanSummaryLine(driveItem);
    expect(summary).not.toContain('/mnt/gdrive');
    expect(summary).not.toContain('https://');
  });

  it('auto-reuses matching shared credentials across resources and manages credentials centrally', async () => {
    const host = document.createElement('div');
    document.body.append(host);
    const hub = sampleHub();
    hub.credentials = [
      {
        id: 'google:oauth',
        name: 'Google OAuth (Colab & Drive)',
        provider_family: 'google',
        kind: 'google_oauth',
        account_hint: 'alice@example.edu · 6808123890…ontent.com',
        managed: false,
        linked_resource_ids: ['colab:managed', 'gdrive:managed'],
        linked_resource_names: ['Google Colab', 'Google Drive'],
        scopes: ['colab', 'drive'],
        created_at_ms: 0,
        updated_at_ms: 0,
      },
      {
        id: 'cred-nas-main',
        name: 'Lab NAS Account',
        provider_family: 'webdav',
        kind: 'shared_secret',
        account_hint: 'lab-user',
        managed: true,
        linked_resource_ids: ['custom:nas-papers'],
        linked_resource_names: ['NAS Papers'],
        version: 1,
        created_at_ms: 1000,
        updated_at_ms: 1000,
      },
    ];
    const { store, client } = fakeStore(hub);
    const createResourceCredential = vi.fn(async (payload: Record<string, unknown>) => ({
      credential: {
        id: 'cred-oss-1',
        name: String(payload.name),
        provider_family: String(payload.provider_family),
        kind: 'shared_secret',
        account_hint: 'LTAI5tKey',
        managed: true,
        linked_resource_ids: [],
        linked_resource_names: [],
        version: 1,
        created_at_ms: 2000,
        updated_at_ms: 2000,
      },
    }));
    const updateResourceCredential = vi.fn(async (id: string, payload: Record<string, unknown>) => ({
      credential: {
        ...hub.credentials![1],
        id,
        name: String(payload.name || hub.credentials![1].name),
        version: 2,
      },
    }));
    Object.assign(client, { createResourceCredential, updateResourceCredential });

    const ctrl = mountResourceHubSurface(host, {
      store,
      backToChat: vi.fn(),
      openDevice: vi.fn(),
      openColab: vi.fn(),
      openGdrive: vi.fn(),
      openWizard: vi.fn(),
    });
    try {
      // 1. Connecting a second WebDAV folder auto-selects the matching shared credential without re-entering secrets!
      ctrl.openConnectModal();
      const modal = document.querySelector<HTMLDialogElement>('dialog.rh-modal-shell[open]')!;
      modal.querySelector<HTMLButtonElement>('[data-blueprint-id="webdav"]')!.click();
      const credSelect = modal.querySelector<HTMLSelectElement>('[data-hub-credential-select="true"]')!;
      expect(credSelect).not.toBeNull();
      expect(credSelect.value).toBe('cred-nas-main');

      const form = modal.querySelector<HTMLFormElement>('form.rh-form')!;
      const inputs = [...form.querySelectorAll<HTMLInputElement>('input.rh-form__input')];
      inputs[0].value = 'NAS Datasets';
      inputs[2].value = 'https://nas.local:5006/datasets';
      form.dispatchEvent(new Event('submit', { cancelable: true }));

      await vi.waitFor(() => expect(client.createHubItem).toHaveBeenCalledWith(expect.objectContaining({
        name: 'NAS Datasets',
        credential_id: 'cred-nas-main',
      })));
      const firstCreatePayload = (client.createHubItem.mock.calls as unknown[][])[0]?.[0] as Record<string, unknown> | undefined;
      expect(firstCreatePayload?.secret).toBeUndefined();
      await vi.waitFor(() => expect(modal.open).toBe(false));

      // 2. Open Shared Credentials Manager from topbar and rotate the shared credential once
      const credBtn = host.querySelector<HTMLButtonElement>('[data-focus-key="credentials"]')!;
      expect(credBtn).not.toBeNull();
      credBtn.click();
      const credModal = document.querySelector<HTMLDialogElement>('dialog.rh-modal-shell[open]')!;
      expect(credModal.textContent).toContain('Google OAuth (Colab & Drive)');
      expect(credModal.textContent).toContain('Lab NAS Account');

      const nasCard = credModal.querySelector<HTMLElement>('[data-credential-id="cred-nas-main"]')!;
      const rotateBtn = [...nasCard.querySelectorAll<HTMLButtonElement>('button')][0]!;
      rotateBtn.click();
      const editForm = credModal.querySelector<HTMLFormElement>('form.rh-cred-edit-form')!;
      const editInputs = [...editForm.querySelectorAll<HTMLInputElement>('input.rh-form__input')];
      editInputs[2].value = 'lab-user:rotated-password-999';
      editForm.dispatchEvent(new Event('submit', { cancelable: true }));

      await vi.waitFor(() => expect(updateResourceCredential).toHaveBeenCalledWith(
        'cred-nas-main',
        expect.objectContaining({
          secret: 'lab-user:rotated-password-999',
          expected_version: 1,
        }),
      ));
    } finally {
      ctrl.dispose();
    }
  });

  it('Google Drive reuses shared Google OAuth client directly and requests combined Colab scope in 1 click', async () => {
    const authorizeGdrive = vi.fn(async () => ({
      authorization_url: 'https://accounts.google.com/o/oauth2/v2/auth?scope=drive+colab',
    }));
    const client = {
      gdriveStatus: vi.fn(async () => ({
        configured: true,
        connected: false,
        shared_google_client: true,
        client_source: 'colab',
        colab_connected: false,
        client_id_preview: '6808123890…ontent.com',
        redirect_uri: 'http://localhost:15000/api/v4/resources/colab/oauth/callback',
      })),
      authorizeGdrive,
    } as unknown as DevicesClient;

    const assignSpy = vi.spyOn(window, 'location', 'get').mockReturnValue({
      ...window.location,
      assign: vi.fn(),
    } as unknown as Location);
    const close = openGdrive(client, false, vi.fn());
    try {
      await vi.waitFor(() => {
        expect(document.body.textContent).toContain('6808123890…ontent.com');
      });
      // Must NOT show raw JSON credential form when shared Google OAuth is already configured
      expect(document.querySelector('textarea')).toBeNull();
      const connectBtn = document.querySelector<HTMLButtonElement>('dialog .ui-btn--primary')!;
      connectBtn.click();
      await vi.waitFor(() => expect(authorizeGdrive).toHaveBeenCalledWith('read_write', true));
    } finally {
      assignSpy.mockRestore();
      close();
    }
  });
});
