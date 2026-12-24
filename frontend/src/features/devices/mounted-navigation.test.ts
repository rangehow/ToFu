// @vitest-environment jsdom
import { afterEach, beforeAll, expect, it, vi } from 'vitest';
import { featureRegistry } from '../../feature-registry';
import { t } from '../../i18n';
import { installWorkspaceNavigation, showWorkspace } from '../../application-shell/page-host';
import { jumpToSetting } from '../settings/setting-jump';
import {
  projectFleet, type FabricSnapshot, type FleetSources, type ResourceChange, type ResourceWorkspaceMoveAdvice,
  type ResourceWorkspaceMoveScope,
} from './model';
import type { DevicesSnapshot, DevicesStore } from './live';

const fixture = vi.hoisted(() => ({ store: null as DevicesStore | null }));
vi.mock('./shell', () => ({ getDevicesStore: () => fixture.store }));
vi.mock('../../runtime-bridge', () => ({ invokeFeatureEntry: vi.fn() }));
vi.mock('./relay', () => ({ ensureRelay: vi.fn(), subscribeRelay: () => () => {} }));
import { _mountDevicesPage } from '../devices';

beforeAll(() => {
  HTMLDialogElement.prototype.showModal = function () { this.open = true; };
  HTMLDialogElement.prototype.close = function () {
    if (!this.open) return;
    this.open = false;
    this.dispatchEvent(new Event('close'));
  };
  HTMLElement.prototype.scrollIntoView = () => {};
  Object.defineProperty(globalThis, 'CSS', { configurable: true, value: { escape: (value: string) => value.replaceAll(':', '\\:') } });
});

let uninstall: (() => void) | undefined;
afterEach(() => {
  uninstall?.();
  uninstall = undefined;
  showWorkspace('chat', false);
  document.body.replaceChildren();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

function mountedFixture(catalog?: {
  fabric: FabricSnapshot; create: NonNullable<DevicesStore['client']['createResourceChange']>;
  confirm?: NonNullable<DevicesStore['client']['confirmResourceChange']>;
  preflight?: NonNullable<DevicesStore['client']['resourceWorkspaceMove']>;
}, nodes: FleetSources['nodes'] = { state: 'ok', value: [] }) {
  const sources: FleetSources = {
    nodes, permissions: { state: 'absent' }, defaults: { state: 'absent' },
    waits: { state: 'ok', value: [] }, home: { state: 'ok', value: { host: 'synthetic-home' } },
    browsers: { state: 'ok', value: [
      { client_id: 'owner-work', name: 'Chrome', profile: 'Work', capabilities: ['read'], last_poll: 1 },
      { client_id: 'owner-personal', name: 'Chrome', profile: 'Personal', capabilities: ['read', 'click'], last_poll: 99 },
    ] },
  };
  if (catalog) sources.fabric = { state: 'ok', value: catalog.fabric };
  const snapshot = { sources, fleet: projectFleet(sources), loading: false, disconnected: false,
    syncedAt: 1, restartedAt: null, staleSources: [], ceilingReviews: new Map() };
  const mutation = vi.fn(() => { throw new Error('No mutations or commands'); });
  let publish: ((value: DevicesSnapshot) => void) | undefined;
  fixture.store = { snapshot: () => snapshot, subscribe: (listener: (value: DevicesSnapshot) => void) => {
    publish = listener;
    listener(snapshot);
    return () => { publish = undefined; };
  },
    refresh: catalog?.confirm ? async () => publish?.(snapshot) : mutation,
    setCeilingTier: mutation, setCeiling: mutation, confirmCeilingReview: mutation,
    discardCeilingReview: mutation, client: new Proxy({
      createResourceChange: catalog?.create, confirmResourceChange: catalog?.confirm, resourceWorkspaceMove: catalog?.preflight,
    }, {
      get: (target, key) => Reflect.get(target, key) ?? mutation,
    }) } as unknown as DevicesStore;
  document.body.innerHTML = '<div id="devicesPageContainer"></div><div id="settingsModal" class="open"><input value="unsaved"><details><summary>Access</summary><div id="browserAccessList">Work grant · Personal grant</div></details></div>';
  history.replaceState(null, '', '/proxy/fixture/?scope=owner#/devices');
  const openSettings = vi.fn();
  const activate = vi.fn();
  const bridge = featureRegistry as unknown as Record<string, unknown>;
  const oldOpen = bridge.openSettings, oldSwitch = bridge.switchSettingsTab;
  bridge.openSettings = openSettings;
  bridge.switchSettingsTab = activate;
  vi.stubGlobal('fetch', mutation);
  vi.stubGlobal('TofuModules', { resolveAction: () => jumpToSetting,
    invokeFeature: async (_name: string, args: readonly unknown[]) => jumpToSetting(args[0]) });
  showWorkspace('devices', false);
  uninstall = installWorkspaceNavigation(async () => _mountDevicesPage(), error => { throw error; });
  _mountDevicesPage();
  const back = vi.spyOn(history, 'back').mockImplementation(() => {});
  return { mutation, openSettings, activate, back, restore: () => {
    bridge.openSettings = oldOpen; bridge.switchSettingsTab = oldSwitch;
  }, deliverBack: () => {
    history.replaceState(null, '', '#/devices');
    window.dispatchEvent(new PopStateEvent('popstate'));
    window.dispatchEvent(new HashChangeEvent('hashchange'));
  } };
}

it('replaces a paired device drawer with its exact confirmation route and returns to the list', async () => {
  const fixture = mountedFixture(undefined, { state: 'ok', value: [{
    node_id: 'pending-fixture', name: 'Pending fixture', online: false,
    state: 'pending', kind: 'server', fingerprint: 'F1F2-1234', tiers: {}, credential: null,
  }] });
  try {
    window.location.hash = '#/devices/node%3Apending-fixture';
    await vi.waitFor(() => expect(document.querySelector('dialog.devices-drawer-shell[open]')).not.toBeNull());
    document.querySelector<HTMLButtonElement>('[data-device-recovery-action]')!.click();
    expect(window.location.hash).toBe('#/devices/add/pending-fixture');
    await vi.waitFor(() => {
      expect(document.querySelector('dialog.devices-drawer-shell[open]')).toBeNull();
      expect(document.querySelector('dialog[open]')?.textContent).toContain('F1F2-1234');
    });
    document.querySelector<HTMLDialogElement>('dialog[open]')!.close();
    await vi.waitFor(() => expect(window.location.hash).toBe('#/devices'));
    expect(fixture.mutation).not.toHaveBeenCalled();
  } finally {
    fixture.restore();
  }
});

it('creates one catalog draft, opens it without reading it again, and retires late drafts', async () => {
  const review: ResourceChange = { id: 'rch-' + 'a'.repeat(32), state: 'awaiting_confirmation',
    base_revision: 1, revision: null, can_confirm: true,
    preview: { address: 'tofu://workspace/logs/files/', intent: {
      operation: 'register_workspace', name: 'Logs', workspace_root: '/var/log/reviewed',
    } } };
  let deliver!: (draft: ResourceChange) => void;
  const create = vi.fn(() => new Promise<ResourceChange>(accept => { deliver = accept; }));
  const mounted = mountedFixture({ create, fabric: {
    available: true, can_manage: true, change_drafts: true, rev: 1, graph: null,
    config: { home_roots: [], ssh_hosts: [], service_nodes: [], grants: [], workspaces: [], services: [],
      network_exports: [], task_network_grants: [], ssh_manifests: [] },
    resource_center: {
      counts: { nodes: 0, nodes_online: 0, resources: 0, model_services: 0, workspaces: 0, services: 0 },
      nodes: [], workspaces: [], services: [],
      discovered: { workspaces: [{ node_id: 'host', directory_id: 'logs', name: 'Logs' }] },
    },
  } });
  const button = () => document.querySelector<HTMLButtonElement>(
    '[data-focus-key="review-resource:offered-workspace/host/logs"]',
  )!;
  try {
    const details = button().closest('details')!;
    details.open = true;
    details.dispatchEvent(new Event('toggle'));
    button().focus();
    button().click();
    expect(button().getAttribute('aria-busy')).toBe('true');
    button().click();
    expect(create).toHaveBeenCalledExactlyOnceWith({
      operation: 'register_workspace', paired_workspace: { node: 'host', directory_id: 'logs' },
    });
    expect(document.querySelector('dialog[open]')).toBeNull();
    deliver(review);
    await vi.waitFor(() => expect(location.hash).toBe('#/devices/changes/' + review.id));
    window.dispatchEvent(new HashChangeEvent('hashchange'));
    const dialog = document.querySelector<HTMLDialogElement>('dialog[open]')!;
    expect(dialog.textContent).toContain('/var/log/reviewed');
    expect(mounted.mutation).not.toHaveBeenCalled();
    dialog.querySelector<HTMLButtonElement>('.ui-dialog__footer button')!.click();
    await vi.waitFor(() => expect(mounted.back).toHaveBeenCalledOnce());
    mounted.deliverBack();
    expect(document.activeElement).toBe(button());
    button().click();
    showWorkspace('chat');
    deliver(review);
    await Promise.resolve();
    await Promise.resolve();
    expect(document.querySelector('dialog[open]')).toBeNull();
    expect(location.hash).toBe('#/chat');
  } finally { mounted.restore(); }
});

it('reviews a pasted site through the owner dialog and returns focus to search after approval', async () => {
  const endpoint = 'https://web.example.test/';
  const intent = { operation: 'share_public_site', endpoint,
    paired_nodes: true, follow_delegated_providers: true } as const;
  const review: ResourceChange = { id: 'rch-' + 'b'.repeat(32), state: 'awaiting_confirmation',
    base_revision: 1, revision: null, can_confirm: true, preview: { intent } };
  const fabric: FabricSnapshot = {
    available: true, can_manage: true, change_drafts: true, rev: 1, graph: null,
    config: { home_roots: [], ssh_hosts: [], service_nodes: [], grants: [], workspaces: [], services: [],
      network_exports: [], task_network_grants: [], ssh_manifests: [] },
    resource_center: { counts: { nodes: 0, nodes_online: 0, resources: 0, model_services: 0,
      workspaces: 0, services: 0 }, nodes: [], workspaces: [], services: [] },
  };
  const create = vi.fn(async () => review);
  const confirm = vi.fn(async (): Promise<ResourceChange> => {
    fabric.resource_center!.network_resources = [{
      id: 'public-site:' + endpoint, kind: 'public_site', address: endpoint, name: endpoint,
      access: ['home_web_read', 'paired_web_read'], follows_delegation: true,
    }];
    return { ...review, state: 'applied', revision: 2, can_confirm: false };
  });
  const mounted = mountedFixture({ fabric, create, confirm });
  const search = () => document.querySelector<HTMLInputElement>('input[type="search"]')!;
  try {
    search().value = endpoint;
    search().dispatchEvent(new Event('input'));
    expect(create).not.toHaveBeenCalled();
    const action = document.querySelector<HTMLButtonElement>('.resource-catalog__web-review button')!;
    action.focus();
    action.click();
    await vi.waitFor(() => expect(location.hash).toBe('#/devices/changes/' + review.id));
    window.dispatchEvent(new HashChangeEvent('hashchange'));
    expect(create).toHaveBeenCalledExactlyOnceWith(intent);
    expect(confirm).not.toHaveBeenCalled();
    const dialog = document.querySelector<HTMLDialogElement>('dialog[open]')!;
    expect(dialog.textContent).toContain(endpoint);
    expect(dialog.textContent).toContain(t('devicesPage.change.shareWithPairedNodes'));
    [...dialog.querySelectorAll('button')].find(button => button.textContent === t('devicesPage.wizard.confirm'))!.click();
    await vi.waitFor(() => expect(document.querySelector('.resource-catalog__web-review')).toBeNull());
    expect(confirm).toHaveBeenCalledExactlyOnceWith(review.id, true);
    dialog.querySelector<HTMLButtonElement>('.ui-dialog__footer button')!.click();
    await vi.waitFor(() => expect(mounted.back).toHaveBeenCalledOnce());
    mounted.deliverBack();
    expect(document.activeElement).toBe(search());
    expect(search().value).toBe(endpoint);
    expect(document.querySelector('.resource-catalog summary')?.textContent).toContain(endpoint);
  } finally { mounted.restore(); }
});

it.each([false, true])('resumes the exact move only if its approval route is still active (left early: %s)', async leftEarly => {
  const workspace = 'tofu://workspace/reports/files/';
  const archive = 'tofu://workspace/reports/archive/';
  const service = 'tofu://service/reporting';
  const draft: ResourceChange = {
    id: 'rch-' + 'd'.repeat(32), state: 'awaiting_confirmation', base_revision: 1, revision: null,
    can_confirm: true, preview: { intent: {
      operation: 'share_http_service', service_id: 'reporting', endpoint: 'http://reports.example.test/',
      paired_nodes: true,
    } },
  };
  const create = vi.fn(async () => draft);
  let settle!: (receipt: ResourceChange) => void;
  const confirm = vi.fn(() => new Promise<ResourceChange>(resolve => { settle = resolve; }));
  const pinnedMove = { operation: 'move_workspace', selection: {
    workspace: archive, destination_node: 'compute', destination_directory: 'target',
    placement_digest: 'a'.repeat(64), workspace_exec: true,
  } };
  const preflight = vi.fn(async (scope: ResourceWorkspaceMoveScope, _signal: AbortSignal): Promise<ResourceWorkspaceMoveAdvice> => ({
    evidence: 'proposed_workspace_move',
    workspace_move: {
      address: scope.workspace, workspace_name: 'Reports',
      source: { node: 'office', name: 'Office', path: '/reports' },
      destination: { node: 'compute', name: 'Compute', path: '/jobs/reports' },
      execution: { state: 'approval_required' },
      network: scope.destination_node ? { state: 'authorized' } : { state: 'approval_required', service_reviews: [{
        state: 'approval_required', target: service, consumer: 'compute', reason: 'share_missing',
        review_request: { operation: 'share_named_service', service_id: service, paired_nodes: true },
      }] },
      ...(scope.destination_node ? { review_request: pinnedMove } : {}),
    },
  }));
  const fabric: FabricSnapshot = {
    available: true, can_manage: true, change_drafts: true, rev: 1, graph: null,
    config: { home_roots: [], ssh_hosts: [], service_nodes: [], grants: [], workspaces: [], services: [],
      network_exports: [], task_network_grants: [], ssh_manifests: [] },
    resource_center: {
      counts: { nodes: 2, nodes_online: 2, resources: 2, model_services: 0, workspaces: 1, services: 0 },
      services: [],
      nodes: ['office', 'compute'].map(id => ({ id, name: id, online: true, roles: [], labels: [],
        access: ['native'], resources: [] })),
      workspaces: [{
        id: 'reports', name: 'Reports', bindings: [
          { alias: 'files', node_id: 'office', resource_id: 'files', mode: 'read_write', uri: workspace, primary: true },
          { alias: 'archive', node_id: 'office', resource_id: 'archive', mode: 'read_write', uri: archive },
        ],
      }],
    },
  };
  const mounted = mountedFixture({ fabric, create, confirm, preflight });
  const button = (label: string) => [...document.querySelectorAll<HTMLButtonElement>('dialog[open] button')]
    .find(item => item.textContent === label);
  const clickWhenReady = async (label: string) => {
    await vi.waitFor(() => expect(button(label)).toBeDefined());
    button(label)!.click();
  };
  try {
    document.querySelector<HTMLButtonElement>('[data-focus-key^="check-workspace-move:"]')!.click();
    const binding = document.querySelector<HTMLSelectElement>('dialog[open] select')!;
    binding.value = archive;
    binding.dispatchEvent(new Event('change'));
    await clickWhenReady(t('devicesPage.resources.moveIncludeExecution'));
    await clickWhenReady(t('devicesPage.change.review'));
    await vi.waitFor(() => expect(location.hash).toBe('#/devices/changes/' + draft.id));
    window.dispatchEvent(new HashChangeEvent('hashchange'));
    await clickWhenReady(t('devicesPage.wizard.confirm'));
    expect(confirm).toHaveBeenCalledExactlyOnceWith(draft.id);
    expect(preflight.mock.calls.map(([scope]) => scope)).toEqual([
      { workspace }, { workspace: archive }, { workspace: archive, workspace_exec: true },
    ]);
    if (leftEarly) mounted.deliverBack();
    settle({ ...draft, state: 'applied', can_confirm: false, revision: 2 });
    if (leftEarly) {
      await Promise.resolve();
      expect(mounted.back).not.toHaveBeenCalled();
      expect(preflight).toHaveBeenCalledTimes(3);
      expect(document.querySelector('dialog[open]')).toBeNull();
    } else {
      await vi.waitFor(() => expect(mounted.back).toHaveBeenCalledOnce());
      expect(preflight).toHaveBeenCalledTimes(3);
      mounted.deliverBack();
      await vi.waitFor(() => expect(button(t('devicesPage.change.moveWorkspace'))).toBeDefined());
      expect(preflight.mock.calls[3][0]).toEqual({ workspace: archive, destination_node: 'compute', workspace_exec: true });
      expect(preflight).toHaveBeenCalledTimes(4);
    }
    expect(create).toHaveBeenCalledExactlyOnceWith({ operation: 'share_named_service', service_id: service, paired_nodes: true });
  } finally { mounted.restore(); }
});

it.each([1360, 390])('keeps warm Settings focus after delayed mounted drawer history traversal (%i synthetic width)', async width => {
  vi.stubGlobal('innerWidth', width);
  const fixture = mountedFixture();
  try {
    const opener = document.querySelector<HTMLButtonElement>('[data-focus-key="open:browser:owner-work"]')!;
    opener.focus();
    opener.click();
    window.dispatchEvent(new HashChangeEvent('hashchange'));
    const drawer = document.querySelector<HTMLDialogElement>('dialog.devices-drawer-shell')!;
    expect(drawer.open).toBe(true);
    expect(drawer.textContent).toContain('Chrome · Work · owner-work · Work');
    [...drawer.querySelectorAll<HTMLButtonElement>('button')]
      .find(button => button.textContent === t('settings.browserConnection'))!.click();
    await vi.waitFor(() => expect(fixture.back).toHaveBeenCalledOnce());
    await vi.waitFor(() => expect(document.activeElement?.id).toBe('browserAccessList'));
    expect(fixture.activate).toHaveBeenCalledWith('search');
    fixture.deliverBack();
    await Promise.resolve();
    expect(document.activeElement?.id).toBe('browserAccessList');
    expect(document.querySelector('.ui-toast')?.textContent).toContain('owner-work');
    expect(document.querySelector('.ui-toast')?.textContent).not.toContain('Personal');
    expect(document.querySelector<HTMLDetailsElement>('#settingsModal details')?.open).toBe(true);
    expect(document.getElementById('browserAccessList')?.textContent).toContain('Personal grant');
    expect(document.querySelector<HTMLInputElement>('#settingsModal input')?.value).toBe('unsaved');
    expect(fixture.openSettings).not.toHaveBeenCalled();
    expect(fixture.mutation).not.toHaveBeenCalled();
    expect(location.pathname + location.search).toBe('/proxy/fixture/?scope=owner');
    expect(location.hash).toBe('#/devices');
    // Focus ownership resets for the next mounted drawer, not the whole Devices page.
    opener.focus(); opener.click();
    window.dispatchEvent(new HashChangeEvent('hashchange'));
    const next = document.querySelector<HTMLDialogElement>('dialog.devices-drawer-shell')!;
    next.querySelector<HTMLButtonElement>('.ui-dialog__header button')!.focus();
    next.querySelector<HTMLButtonElement>('.ui-dialog__header button')!.click();
    await vi.waitFor(() => expect(fixture.back).toHaveBeenCalledTimes(2));
    fixture.deliverBack();
    expect(document.activeElement).toBe(opener);
  } finally { fixture.restore(); }
});

it('restores the exact list opener after ordinary drawer dismissal and delayed history traversal', async () => {
  const fixture = mountedFixture();
  try {
    const opener = document.querySelector<HTMLButtonElement>('[data-focus-key="open:browser:owner-work"]')!;
    opener.focus(); opener.click();
    window.dispatchEvent(new HashChangeEvent('hashchange'));
    const drawer = document.querySelector<HTMLDialogElement>('dialog.devices-drawer-shell')!;
    drawer.querySelector<HTMLButtonElement>('.ui-dialog__header button')!.focus();
    drawer.querySelector<HTMLButtonElement>('.ui-dialog__header button')!.click();
    await vi.waitFor(() => expect(fixture.back).toHaveBeenCalledOnce());
    fixture.deliverBack();
    expect(document.activeElement).toBe(opener);
    expect(fixture.activate).not.toHaveBeenCalled();
    expect(fixture.mutation).not.toHaveBeenCalled();
  } finally { fixture.restore(); }
});

it('keeps Settings focus when mounted history traversal settles before its async navigation', async () => {
  const fixture = mountedFixture();
  let ready!: () => void;
  const loaded = new Promise<void>(resolve => { ready = resolve; });
  vi.stubGlobal('TofuModules', { resolveAction: () => jumpToSetting,
    invokeFeature: async (_name: string, args: readonly unknown[]) => { await loaded; jumpToSetting(args[0]); } });
  try {
    const opener = document.querySelector<HTMLButtonElement>('[data-focus-key="open:browser:owner-work"]')!;
    opener.focus(); opener.click();
    window.dispatchEvent(new HashChangeEvent('hashchange'));
    const drawer = document.querySelector<HTMLDialogElement>('dialog.devices-drawer-shell')!;
    [...drawer.querySelectorAll<HTMLButtonElement>('button')]
      .find(button => button.textContent === t('settings.browserConnection'))!.click();
    await vi.waitFor(() => expect(fixture.back).toHaveBeenCalledOnce());
    fixture.deliverBack();
    ready();
    await vi.waitFor(() => expect(document.activeElement?.id).toBe('browserAccessList'));
    expect(fixture.mutation).not.toHaveBeenCalled();
  } finally { ready(); fixture.restore(); }
});
