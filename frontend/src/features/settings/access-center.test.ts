// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { featureRegistry } from '../../feature-registry';
import accessPanel from '../../settings-panels/access.html?raw';
import type { DevicesSnapshot, DevicesStore } from '../devices/live';
import { PRESETS, type DeviceRow } from '../devices/model';

const {
  mockGetDevicesStore,
  mockOpenDeviceDrawer,
  mockToast,
} = vi.hoisted(() => ({
  mockGetDevicesStore: vi.fn(),
  mockOpenDeviceDrawer: vi.fn((..._args: unknown[]) => vi.fn()),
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

vi.mock('../devices/drawer', () => ({
  openDeviceDrawer: (...args: unknown[]) => mockOpenDeviceDrawer(...args),
}));

vi.mock('../devices/relay', () => ({
  ensureRelay: vi.fn(),
}));

import {
  destroyAccessTab,
  normalizeDomainChip,
  populateAccessTab,
  resetAccessCenterForTests,
} from './access-center';

function makeNodeRow(overrides: Partial<DeviceRow> = {}): DeviceRow {
  return {
    key: 'node:macbook',
    nodeId: 'macbook',
    credentialId: 'cred-1',
    kind: 'computer',
    name: 'MacBook Pro',
    state: 'online',
    lastSeenMs: Date.now(),
    rttMs: 12,
    version: '0.20.0',
    outdated: false,
    system: 'macOS · arm64',
    route: 'direct',
    fingerprint: 'abcd',
    shareRoots: ['/Users/dev/code', '/Users/dev/docs'],
    running: 0,
    waiting: 0,
    declared: { read: true, write: true, exec: true, gui: true, egress: false, codex_login: false },
    permissions: {
      node_id: 'macbook',
      home: { read: true, write: true, exec: false, gui: true, egress: false, codex_login: false },
      device: { read: true, write: true, exec: true, gui: true, egress: false, codex_login: false },
      effective: { read: true, write: true, exec: false, gui: true, egress: false, codex_login: false },
      rev: 7,
    },
    isDefault: true,
    capabilities: [],
    inProcess: false,
    ...overrides,
  };
}

function makeStore(snapshot: DevicesSnapshot, overrides: Partial<DevicesStore> = {}) {
  let current = snapshot;
  const listeners = new Set<(snap: DevicesSnapshot) => void>();
  const getResourceCharter = vi.fn(async () => ({
    charter: {
      schema: 'tofu.resource-charter/v1',
      scope: 'global',
      strategy: 'free_first' as const,
      allow_free_external_workers: true,
      auto_fallback_on_free_failure: true,
      worker_grants: {
        compute: true,
        storage: false,
        network: false,
        isolated_browser: true,
        desktop_nodes: ['macbook'],
        personal_browser_domains: ['github.com'],
      },
      updated_at_ms: 1700000000000,
    },
    inherited_from_global: false,
  }));
  const saveResourceCharter = vi.fn(async (patch: Record<string, unknown>) => ({
    charter: {
      schema: 'tofu.resource-charter/v1',
      scope: 'global',
      strategy: (patch.strategy as 'free_first' | 'balanced') ?? 'free_first',
      allow_free_external_workers: (patch.allow_free_external_workers as boolean) ?? true,
      auto_fallback_on_free_failure: (patch.auto_fallback_on_free_failure as boolean) ?? true,
      worker_grants: {
        compute: true,
        storage: false,
        network: false,
        isolated_browser: true,
        desktop_nodes: ['macbook'],
        personal_browser_domains: ['github.com'],
        ...(patch.worker_grants as Record<string, unknown> | undefined),
      },
      updated_at_ms: 1700000000100,
    },
    inherited_from_global: false,
  }));

  const store = {
    snapshot: () => current,
    subscribe: vi.fn((listener: (snap: DevicesSnapshot) => void) => {
      listeners.add(listener);
      listener(current);
      return () => { listeners.delete(listener); };
    }),
    refresh: vi.fn(async () => {}),
    setCeilingTier: vi.fn(async () => {}),
    setCeiling: vi.fn(async () => {}),
    confirmCeilingReview: vi.fn(async () => {}),
    discardCeilingReview: vi.fn(),
    client: {
      getResourceCharter,
      saveResourceCharter,
    },
    ...overrides,
  } as unknown as DevicesStore & {
    _emit(next: DevicesSnapshot): void;
    _listeners: Set<(snap: DevicesSnapshot) => void>;
  };

  (store as { _emit: (next: DevicesSnapshot) => void })._emit = (next: DevicesSnapshot) => {
    current = next;
    for (const fn of [...listeners]) fn(next);
  };
  (store as { _listeners: Set<(snap: DevicesSnapshot) => void> })._listeners = listeners;
  return store;
}

function baseSnapshot(overrides: Partial<DevicesSnapshot> = {}): DevicesSnapshot {
  const row = makeNodeRow();
  return {
    fleet: {
      rows: [row],
      groups: [{ kind: 'computer', rows: [row] }],
      livenessWindowS: 60,
      defaults: { computer: 'macbook' },
    },
    sources: {
      nodes: { state: 'ok', value: [] },
      permissions: { state: 'ok', value: { permissions: {}, rev: 7 } },
      defaults: { state: 'ok', value: { defaults: { computer: 'macbook' } } },
      browsers: { state: 'ok', value: [] },
      waits: { state: 'ok', value: [] },
      home: { state: 'ok', value: { host: 'localhost:15000' } },
      fabric: {
        state: 'ok',
        value: {
          available: true,
          rev: 1,
          config: {
            home_roots: [], ssh_hosts: [], service_nodes: [], grants: [],
            workspaces: [], services: [], network_exports: [], task_network_grants: [], ssh_manifests: [],
          },
          resource_center: {
            counts: { nodes: 1, nodes_online: 1, resources: 1, model_services: 0, workspaces: 0, services: 0 },
            nodes: [],
            workspaces: [],
            services: [],
            network_exports: [{
              export_id: 'exp-1',
              provider_node_id: 'macbook',
              target: 'http://internal.corp:8080',
              bridge_kind: 'service_relay',
              authorized: true,
            }],
            delegated_public_web: [{ target: 'https://docs.example.com', paired_nodes: true }],
          },
          graph: null,
        },
      },
    },
    loading: false,
    disconnected: false,
    syncedAt: Date.now(),
    restartedAt: null,
    staleSources: [],
    ceilingReviews: new Map(),
    ...overrides,
  };
}

let apiMocks: {
  browserStatus: ReturnType<typeof vi.fn>;
  browserAdapters: ReturnType<typeof vi.fn>;
  browserAccess: ReturnType<typeof vi.fn>;
  browserUpdateAccess: ReturnType<typeof vi.fn>;
  serverConfigGet: ReturnType<typeof vi.fn>;
  toolsInventory: ReturnType<typeof vi.fn>;
  keysList: ReturnType<typeof vi.fn>;
  keysRevoke: ReturnType<typeof vi.fn>;
};

beforeEach(() => {
  document.body.innerHTML = accessPanel;
  mockToast.mockClear();
  mockOpenDeviceDrawer.mockClear();
  apiMocks = {
    browserStatus: vi.fn(async () => ({
      connected: true,
      clients: [{
        client_id: 'ext-1',
        name: 'Chrome',
        profile: 'Default',
        protocol_version: 2,
        capabilities: ['read', 'devtools_console', 'js_debugger'],
      }],
    })),
    browserAdapters: vi.fn(async () => ({ available_count: 3, count: 4 })),
    browserAccess: vi.fn(async () => ({
      read_denied_domains: ['mail.example.com'],
      write_grants: [{ domain: 'notes.example.com', client_id: 'ext-1', profile: 'Default' }],
    })),
    browserUpdateAccess: vi.fn(async (body: Record<string, unknown>) => ({
      read_denied_domains: (body.read_denied_domains as string[]) ?? ['mail.example.com'],
      write_grants: body.revoke ? [] : [{ domain: 'notes.example.com', client_id: 'ext-1', profile: 'Default' }],
    })),
    serverConfigGet: vi.fn(async () => ({
      sandbox: { mode: 'workspace-write', mechanism: 'bubblewrap', active: true },
    })),
    toolsInventory: vi.fn(async () => ({
      totals: { tools: 12 },
      groups: [{
        id: 'project',
        families: [{
          key: 'fs',
          tools: [
            { name: 'read_file', write: false },
            { name: 'write_file', write: true },
          ],
          mcp_tools: [
            { name: 'mcp_query', write: false, server: 'linear' },
          ],
        }],
      }],
    })),
    keysList: vi.fn(async () => ({
      keys: [
        {
          id: 'k-1',
          name: 'Mobile Phone Login',
          prefix: 'tofu_mob',
          scopes: ['chat', 'devices:read'],
          disabled: false,
          created_at: 1700000000,
          expires_at: 1710000000,
          last_used_at: 1700005000,
        },
      ],
    })),
    keysRevoke: vi.fn(async () => ({ revoked: 'k-1' })),
  };

  Object.assign(featureRegistry, {
    Api: {
      browser: {
        status: apiMocks.browserStatus,
        adapters: apiMocks.browserAdapters,
        access: apiMocks.browserAccess,
        updateAccess: apiMocks.browserUpdateAccess,
      },
      serverConfig: { get: apiMocks.serverConfigGet },
      tools: { inventory: apiMocks.toolsInventory },
      keys: { list: apiMocks.keysList, revoke: apiMocks.keysRevoke },
    },
    closeSettings: vi.fn(),
    switchSettingsTab: vi.fn(),
    jumpToSetting: vi.fn(),
    showConfirm: vi.fn(async () => true),
  });
});

afterEach(() => {
  resetAccessCenterForTests();
  for (const k of ['Api', 'closeSettings', 'switchSettingsTab', 'jumpToSetting', 'showConfirm']) {
    delete featureRegistry[k];
  }
  document.body.innerHTML = '';
  vi.restoreAllMocks();
});

describe('Capability & Authorization Center (access-center)', () => {
  it('renders fleet matrix, toggles Home Ceiling with owner rev CAS, supports presets, and renders review banners', async () => {
    const snap = baseSnapshot({
      ceilingReviews: new Map([
        ['macbook', { message: 'revision mismatch', unsent: { exec: true } }],
      ]),
    });
    const store = makeStore(snap);
    mockGetDevicesStore.mockReturnValue(store);

    await populateAccessTab(document);

    // Review banner appears when ceilingReviews has an entry for the node
    const banner = document.querySelector('[data-ceiling-review-node="macbook"]');
    expect(banner).not.toBeNull();
    expect(banner?.textContent).toContain('revision mismatch');
    const confirmBtn = banner!.querySelectorAll('button')[0];
    confirmBtn.click();
    await vi.waitFor(() => expect(store.confirmCeilingReview).toHaveBeenCalledWith(
      'macbook',
      { message: 'revision mismatch', unsent: { exec: true } },
      7,
    ));

    // Clear review so switches & presets become interactive
    store._emit(baseSnapshot({ ceilingReviews: new Map() }));

    const execSwitch = document.querySelector<HTMLInputElement>(
      'input[data-access-ceiling-node="macbook"][data-access-ceiling-tier="exec"]',
    )!;
    expect(execSwitch.checked).toBe(false);
    execSwitch.checked = true;
    execSwitch.dispatchEvent(new Event('change', { bubbles: true }));
    await vi.waitFor(() => expect(store.setCeilingTier).toHaveBeenCalledWith('macbook', 'exec', true, 7));

    // 1-click Full Trust & Read-Only presets
    const fullBtn = document.querySelector<HTMLButtonElement>('button[data-access-preset="full"]')!;
    fullBtn.click();
    await vi.waitFor(() => expect(store.setCeiling).toHaveBeenCalledWith('macbook', PRESETS.full, 7));

    const roBtn = document.querySelector<HTMLButtonElement>('button[data-access-preset="read"]')!;
    roBtn.click();
    await vi.waitFor(() => expect(store.setCeiling).toHaveBeenCalledWith('macbook', PRESETS.read, 7));

    // Details opens openDeviceDrawer
    const detailsBtn = document.querySelector<HTMLButtonElement>('button[data-access-details="node:macbook"]')!;
    detailsBtn.click();
    expect(mockOpenDeviceDrawer).toHaveBeenCalledOnce();
  });

  it('edits charter strategy, boolean grants, desktop_nodes, and personal_browser_domains chips', async () => {
    const store = makeStore(baseSnapshot());
    mockGetDevicesStore.mockReturnValue(store);

    await populateAccessTab(document);

    // Add a desktop node chip
    const nodeInput = document.getElementById('accessCharterDesktopNodesInput') as HTMLInputElement;
    nodeInput.value = 'lab-gpu-01';
    document.getElementById('accessCharterDesktopNodesAddBtn')!.click();
    await vi.waitFor(() => expect(store.client.saveResourceCharter).toHaveBeenCalledWith({
      worker_grants: expect.objectContaining({
        desktop_nodes: ['macbook', 'lab-gpu-01'],
      }),
    }));

    // Add a personal browser domain chip (normalized from full URL)
    expect(normalizeDomainChip('https://www.Docs.Example.com/guide')).toBe('www.docs.example.com');
    const domainInput = document.getElementById('accessCharterBrowserDomainsInput') as HTMLInputElement;
    domainInput.value = 'https://docs.internal.corp/handbook';
    domainInput.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
    await vi.waitFor(() => expect(store.client.saveResourceCharter).toHaveBeenCalledWith({
      worker_grants: expect.objectContaining({
        personal_browser_domains: ['github.com', 'docs.internal.corp'],
      }),
    }));

    // Remove an existing personal browser domain chip
    const removeGithub = document.querySelector<HTMLButtonElement>(
      '[data-charter-chip-editor="accessCharterBrowserDomains"] button[data-remove-chip="github.com"]',
    )!;
    removeGithub.click();
    await vi.waitFor(() => expect(store.client.saveResourceCharter).toHaveBeenCalledWith({
      worker_grants: expect.objectContaining({
        personal_browser_domains: ['docs.internal.corp'],
      }),
    }));
  });

  it('manages browser boundaries, surfaces Fabric exports, posture, sandbox, tokens table & revoke, and cleans up on destroy', async () => {
    const store = makeStore(baseSnapshot());
    mockGetDevicesStore.mockReturnValue(store);

    await populateAccessTab(document);

    // Sandbox posture rendered when present
    const sandboxTile = document.querySelector('[data-posture-sandbox="true"]');
    expect(sandboxTile?.textContent).toContain('workspace-write · bubblewrap');

    // Desktop Control readiness is true (online computer node with effective gui=true)
    expect(document.querySelector('[data-desktop-gui-ready="true"]')).not.toBeNull();

    // Fabric exports & delegated public web shown
    const boundaries = document.getElementById('accessBoundariesCard')!;
    expect(boundaries.textContent).toContain('http://internal.corp:8080');
    expect(boundaries.textContent).toContain('https://docs.example.com');

    // Deny a new browser domain
    const denyInput = document.getElementById('accessBrowserDenyInput') as HTMLInputElement;
    denyInput.value = 'bank.example.com';
    document.getElementById('accessBrowserDenyBtn')!.click();
    await vi.waitFor(() => expect(apiMocks.browserUpdateAccess).toHaveBeenCalledWith({
      read_denied_domains: ['mail.example.com', 'bank.example.com'],
    }));

    // Unified token table displays row and revokes via Api.keys.revoke
    const tokenRow = document.querySelector('tr[data-token-id="k-1"]');
    expect(tokenRow?.textContent).toContain('Mobile Phone Login');
    expect(tokenRow?.textContent).toContain('tofu_mob…');
    document.querySelector<HTMLButtonElement>('button[data-revoke-token-id="k-1"]')!.click();
    await vi.waitFor(() => expect(apiMocks.keysRevoke).toHaveBeenCalledWith('k-1'));
    expect(document.querySelector('tr[data-token-id="k-1"]')).toBeNull();

    // Verify cleanup unsubscribes from store
    expect(store._listeners.size).toBe(1);
    destroyAccessTab();
    expect(store._listeners.size).toBe(0);
  });

  it('gracefully omits sandbox tile on older servers without sandbox config and reads sandbox.available', async () => {
    apiMocks.serverConfigGet.mockResolvedValueOnce({
      sandbox: { mode: 'workspace', mechanism: 'landlock', available: true },
    });
    const store = makeStore(baseSnapshot());
    mockGetDevicesStore.mockReturnValue(store);

    await populateAccessTab(document);
    const tile = document.querySelector('[data-posture-sandbox="true"]');
    expect(tile?.textContent).toContain('workspace · landlock');
    expect(tile?.textContent).toContain('settings.access.sandboxActive');

    resetAccessCenterForTests();
    apiMocks.serverConfigGet.mockResolvedValueOnce({ presets: {} });
    await populateAccessTab(document);
    expect(document.querySelector('[data-posture-sandbox="true"]')).toBeNull();
  });
});
