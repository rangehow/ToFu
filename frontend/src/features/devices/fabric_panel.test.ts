// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from 'vitest';
import { createFabricPanelState, renderFabricPanel } from './fabric_panel';
import { renderResourceCatalog, resourceChatPrompt } from './resource_catalog';
import { prefillWorkUnitComposer } from '../../conversation/ui/work-unit/composer';
import { setLanguage, t } from '../../i18n';
import en from '../../i18n/generated/en.generated.json';
import type { DevicesStore } from './live';
import type { FabricSnapshot } from './model';

function sampleFabric(): FabricSnapshot {
  return {
    available: true,
    rev: 2,
    config: {
      home_roots: [],
      ssh_hosts: [],
      service_nodes: [],
      grants: [],
      workspaces: [],
      services: [],
      network_exports: [],
      task_network_grants: [],
      ssh_manifests: [],
    },
    graph: {
      schema: 'tofu.resource-graph/v1',
      home_id: 'home',
      generated_at: 1000,
      entities: [{ id: 'node:home', kind: 'node', label: 'ToFu Home' }],
      edges: [],
    },
    resource_center: {
      counts: {
        nodes: 3,
        nodes_online: 3,
        resources: 4,
        model_services: 1,
        workspaces: 1,
        services: 2,
        network_exports: 1,
        graph_entities: 9,
        graph_edges: 12,
      },
      nodes: [
        {
          id: 'home',
          name: 'ToFu Home',
          online: true,
          roles: ['home', 'control'],
          labels: ['home'],
          access: ['local'],
          resources: [],
          compute: { cpu_cores: 8, memory_gib: 32 },
          runtimes: ['python 3.12', 'git 2.45'],
          reachability: [],
          shared_resources: [],
          discovery_state: 'complete',
        },
        {
          id: 'gpu-01',
          name: 'GPU Server',
          online: true,
          roles: ['execution', 'model'],
          labels: ['gpu', 'linux'],
          access: ['native'],
          resources: [{
            id: 'gpu-01.llm',
            kind: 'model_service',
            name: 'local-llm',
            health: 'healthy',
            capabilities: ['model.invoke', 'model.serve'],
          }],
          compute: {
            cpu_cores: 32,
            memory_gib: 128,
            accelerators: [{ kind: 'gpu', model: 'A100', count: 2, memory_gib_per_device: 80 }],
          },
          runtimes: ['python 3.12', 'cuda 12.4', 'docker 27.0'],
          reachability: [
            { target: 'registered:internal-api', state: 'reachable', evidence_source: 'real_request', observed_at: 1000 },
            { target: 'public-site:https://docs.example.test/', state: 'unavailable', evidence_source: 'probe', observed_at: 1000 },
          ],
          shared_resources: [
            { export_id: 'exp-gh', provider_node_id: 'overseas-b', target: 'public-site:https://docs.example.test/', bridge_kind: 'service_relay', authorized: true },
          ],
          discovery_state: 'complete',
        },
        {
          id: 'backend-ssh',
          name: 'Backend SSH',
          online: true,
          roles: ['execution', 'storage'],
          labels: ['ssh'],
          access: ['ssh'],
          resources: [{
            id: 'backend',
            kind: 'workspace',
            name: 'backend',
            health: 'healthy',
            capabilities: ['workspace.read', 'workspace.write'],
            root: '/srv/backend',
            filesystem_id: 'fs-backend',
          }],
          discovery_state: 'basic',
        },
      ],
      workspaces: [{
        id: 'myproject',
        name: 'MyProject',
        bindings: [
          { alias: 'backend', node_id: 'backend-ssh', resource_id: 'backend', mode: 'read_write' },
        ],
      }],
      services: [
        { id: 'backend-api', node_id: 'backend-ssh', environment: 'development', health: 'healthy', revision: 'abc123', dependencies: ['inference-api'] },
        { id: 'inference-api', node_id: 'gpu-01', environment: 'development', health: 'healthy', dependencies: [] },
      ],
      reachability_matrix: {
        generated_at: 1000,
        targets: ['registered:internal-api', 'public-site:https://docs.example.test/'],
        rows: [
          {
            node_id: 'gpu-01',
            online: true,
            cells: [
              { target: 'registered:internal-api', state: 'reachable', evidence_source: 'real_request', observed_at: 1000 },
              { target: 'public-site:https://docs.example.test/', state: 'unavailable', evidence_source: 'probe', observed_at: 1000 },
            ],
          },
        ],
      },
      network_exports: [
        { export_id: 'exp-gh', provider_node_id: 'overseas-b', target: 'public-site:https://docs.example.test/', bridge_kind: 'service_relay', authorized: true },
      ],
    },
  };
}

it('opens exact discovery reviews and keeps real endpoint ambiguity in chat', () => {
  const center = sampleFabric().resource_center!;
  center.discovered = {
    workspaces: [{ name: 'Logs', node_id: 'gpu-01', directory_id: 'logs' }],
    services: [
      { id: 'queue', address: 'tofu://service/queue', reviewable: true,
        providers: [{ node_id: 'gpu-01', protocol: 'tcp' }] },
      { id: 'catalog', address: 'tofu://service/catalog', providers: [
        { node_id: 'gpu-01', protocol: 'https', reviewable: true },
        { node_id: 'archive', protocol: 'http', reviewable: true },
      ] },
      { id: 'multiple', address: 'tofu://service/multiple',
        providers: [{ node_id: 'gpu-01', protocol: 'https' }] },
    ],
  };
  const ask = vi.fn();
  const prepare = vi.fn();
  const element = renderResourceCatalog(center, { query: '', expanded: new Set() }, ask, prepare);
  const action = (key: string) => element.querySelector<HTMLButtonElement>(`[data-focus-key="${key}"]`)!;
  const workspaceKey = 'review-resource:offered-workspace/gpu-01/logs';
  const serviceKey = 'review-resource:network/service/queue';
  const providerKey = 'review-resource:network/service/catalog:gpu-01:https';
  action(workspaceKey).click();
  action(serviceKey).click();
  action(providerKey).click();
  expect(prepare.mock.calls).toEqual([
    [{ operation: 'register_workspace', paired_workspace: { node: 'gpu-01', directory_id: 'logs' } }, workspaceKey],
    [{ operation: 'share_named_service', service_id: 'tofu://service/queue' }, serviceKey],
    [{ operation: 'share_named_service', service_id: 'tofu://service/catalog',
      offer: { node_id: 'gpu-01', protocol: 'https' } }, providerKey],
  ]);
  expect(action('ask-resource:network/service/catalog')).toBeNull();
  action('ask-resource:network/service/multiple').click();
  expect(ask).toHaveBeenCalledWith(expect.objectContaining({ address: 'tofu://service/multiple' }));
});

afterEach(() => { document.body.replaceChildren(); });

describe('Resource Center 2.0 panel', () => {
  it('inspects node hardware, runtimes, reachability, tabs and triggers SSH discovery', async () => {
    const discoverSshHost = vi.fn(async () => ({ rev: 3, manifest: {} }));
    const saveFabricConfig = vi.fn(async () => sampleFabric());
    const refresh = vi.fn(async () => {});
    const store = {
      client: { discoverSshHost, saveFabricConfig },
      refresh,
    } as unknown as DevicesStore;

    const fabric = sampleFabric();
    const state = createFabricPanelState();
    const container = document.createElement('div');
    document.body.append(container);
    const mount = () => {
      const panel = renderFabricPanel(fabric, store, state, mount);
      container.replaceChildren(...(panel ? [panel] : []));
    };
    mount();

    // Metrics show nodes, models, workspaces, services and resource graph counts.
    expect(container.textContent).toContain('3/3');
    expect(container.textContent).toContain('9 / 12');

    // Click GPU Server to inspect hardware, runtimes, reachability and shared cluster resources.
    container.querySelector<HTMLButtonElement>('[data-fabric-node="gpu-01"]')!.click();
    expect(container.textContent).toContain('128 GiB');
    expect(container.textContent).toContain('2× A100');
    expect(container.textContent).toContain('cuda 12.4');
    expect(container.textContent).toContain('registered:internal-api');
    expect(container.textContent).toContain('overseas-b');

    // Click SSH host and trigger Discover.
    container.querySelector<HTMLButtonElement>('[data-fabric-node="backend-ssh"]')!.click();
    container.querySelector<HTMLButtonElement>('[data-fabric-action="discover:backend-ssh"]')!.click();
    await vi.waitFor(() => expect(discoverSshHost).toHaveBeenCalledWith('backend-ssh'));
    expect(refresh).toHaveBeenCalled();

    // Switch across Models, Workspaces, and Network & Services tabs.
    container.querySelector<HTMLButtonElement>('[data-fabric-tab="models"]')!.click();
    expect(container.textContent).toContain('local-llm');

    container.querySelector<HTMLButtonElement>('[data-fabric-tab="workspaces"]')!.click();
    expect(container.textContent).toContain('MyProject');
    expect(container.textContent).toContain('backend/ → backend-ssh:backend');

    container.querySelector<HTMLButtonElement>('[data-fabric-tab="network"]')!.click();
    expect(container.querySelector('.devices-fabric__matrix')).not.toBeNull();
    expect(container.textContent).toContain('https://docs.example.test/');
    expect(container.textContent).not.toContain('public-site:');
    expect(container.textContent).toContain('backend-api');
    expect(container.textContent).toContain('inference-api');
  });

  it('returns null when Resource Fabric binary is unavailable on an older Home', () => {
    const store = { client: {}, refresh: vi.fn() } as unknown as DevicesStore;
    const panel = renderFabricPanel(
      { ...sampleFabric(), available: false, resource_center: null },
      store,
      createFabricPanelState(),
      () => {},
    );
    expect(panel).toBeNull();
  });

  it('keeps the shared URL visible while waiting for a delegated provider', () => {
    const fabric = sampleFabric();
    const center = fabric.resource_center!;
    center.delegated_public_web = [{ target: 'public-site:https://later.example/', paired_nodes: true }];
    const state = { ...createFabricPanelState(), tab: 'network' as const };
    const store = { client: {}, refresh: vi.fn() } as unknown as DevicesStore;
    const view = () => renderFabricPanel(fabric, store, state, () => {})!.textContent;
    expect(view()).toContain('https://later.example/');
    expect(view()).toContain(t('devicesPage.fabric.waitingForDelegatedProvider'));
    center.network_exports!.push({
      export_id: 'delegated-later', provider_node_id: 'gpu-01', target: center.delegated_public_web[0].target,
      bridge_kind: 'service_relay', authorized: true,
    });
    expect(view()).toContain('https://later.example/ ← GPU Server');
    expect(view()).not.toContain(t('devicesPage.fabric.waitingForDelegatedProvider'));
  });
});

it('searches resources by node and passes the selected stable resource ID to chat', () => {
  const ask = vi.fn();
  const center = sampleFabric().resource_center!;
  const state = { query: '', expanded: new Set<string>() };
  const catalog = renderResourceCatalog(center, state, ask);
  document.body.append(catalog);
  const input = catalog.querySelector<HTMLInputElement>('input[type=search]')!;
  input.value = 'GPU Server';
  input.dispatchEvent(new Event('input'));
  const results = catalog.querySelectorAll('details');
  expect(results).toHaveLength(3);
  expect(catalog.textContent).toContain('A100');
  const model = [...results].find(row => row.textContent?.includes('local-llm'));
  model?.querySelector<HTMLButtonElement>('button')?.click();
  expect(ask.mock.calls[0]?.[0]).toMatchObject({ id: 'gpu-01.llm', name: 'local-llm' });
  expect(state.query).toBe('GPU Server');
  catalog.remove();
});

it('finds reviewed network assets by address or provider and sends the logical address to chat', () => {
  const ask = vi.fn();
  const center = sampleFabric().resource_center!;
  center.network_resources = [
    {
      id: 'public-site:https://later.example/', address: 'https://later.example/', name: 'https://later.example/',
      kind: 'public_site', follows_delegation: true, access: ['home_web_read', 'paired_web_read'],
    },
    {
      id: 'reports', address: 'tofu://service/reports', name: 'reports', kind: 'service',
      follows_delegation: false, access: ['home_web_read', 'paired_tcp'],
      providers: [
        { node_id: 'gpu-01', protocol: 'http', online: true, reachability: 'reachable', access: ['home_web_read'] },
        { node_id: 'backend-ssh', protocol: 'tcp', online: false, reachability: 'unavailable', access: ['paired_tcp'] },
        { node_id: 'gpu-01', protocol: 'tcp', online: true, reachability: 'unknown', access: ['paired_tcp'] },
      ],
    },
  ];
  const state = { query: 'tofu://service/reports', expanded: new Set<string>() };
  const catalog = renderResourceCatalog(center, state, ask);
  expect(catalog.querySelectorAll('details')).toHaveLength(1);
  expect(catalog.querySelector('code')?.textContent).toBe('tofu://service/reports');
  expect(catalog.querySelector('summary')?.textContent).toContain(t('devicesPage.resources.onlineProviders', { n: '1' }));
  const routes = catalog.querySelectorAll('li');
  expect(routes[0].textContent).toContain(t('devicesPage.fabric.reach.reachable'));
  expect(routes[0].textContent).toContain(t('devicesPage.resources.homeWebRead'));
  expect(routes[1].textContent).toContain(t('devicesPage.resources.pairedTcp'));
  expect(routes[1].textContent).toContain(t('devicesPage.resources.offline'));
  catalog.querySelector<HTMLButtonElement>('button')!.click();
  expect(ask).toHaveBeenLastCalledWith({ id: 'reports', name: 'reports', address: 'tofu://service/reports' });

  const input = catalog.querySelector<HTMLInputElement>('input[type=search]')!;
  input.value = 'GPU Server';
  input.dispatchEvent(new Event('input'));
  expect(catalog.querySelector('.resource-catalog__routes')).not.toBeNull();

  input.value = 'later.example';
  input.dispatchEvent(new Event('input'));
  expect(catalog.querySelectorAll('details')).toHaveLength(1);
  expect(catalog.textContent).toContain(t('devicesPage.fabric.waitingForDelegatedProvider'));
  expect(catalog.textContent).not.toContain('public-site:');
  catalog.querySelector<HTMLButtonElement>('button')!.click();
  expect(ask.mock.calls.at(-1)?.[0].address).toBe('https://later.example/');
});

it('prepares an exact page or whole-site review from a pasted address only after an explicit choice', () => {
  const center = sampleFabric().resource_center!;
  const state = { query: '', expanded: new Set<string>() };
  const review = vi.fn();
  const ask = vi.fn();
  const catalog = renderResourceCatalog(center, state, ask, review);
  const input = catalog.querySelector<HTMLInputElement>('input[type=search]')!;
  const search = (value: string) => {
    input.value = value;
    input.dispatchEvent(new Event('input'));
    return [...catalog.querySelectorAll<HTMLButtonElement>('.resource-catalog__web-review button')];
  };
  const [page, site] = search(' https://EU.example.test:443/Docs/start ');
  expect(review).not.toHaveBeenCalled();
  page!.click();
  site!.click();
  expect(review.mock.calls.map(([request]) => request)).toEqual([
    { operation: 'share_public_page', endpoint: 'https://eu.example.test/Docs/start',
      paired_nodes: true, follow_delegated_providers: true },
    { operation: 'share_public_site', endpoint: 'https://eu.example.test/',
      paired_nodes: true, follow_delegated_providers: true },
  ]);
  expect(search('https://eu.example.test')).toHaveLength(1);
  for (const input of ['look up https://eu.example.test', 'https://user@eu.example.test/path',
    'https://eu.example.test/?token=x', 'https://eu.example.test/#section', 'file:///etc/hosts']) {
    expect(search(input)).toHaveLength(0);
  }
  expect(review).toHaveBeenCalledTimes(2);
  expect(ask).not.toHaveBeenCalled();
  expect(renderResourceCatalog(center, { ...state, query: 'https://eu.example.test' }, ask)
    .querySelector('.resource-catalog__web-review')).toBeNull();
});

it('finds a covering site share and opens the exact searched page in chat', () => {
  const center = sampleFabric().resource_center!;
  center.network_resources = [{
    id: 'public-site:https://docs.example.test/', name: 'Documentation', address: 'https://docs.example.test/',
    kind: 'public_site', access: ['home_web_read', 'paired_web_read'], follows_delegation: true,
  }];
  const review = vi.fn();
  const ask = vi.fn();
  const check = vi.fn();
  const path = 'https://docs.example.test/Guide/GettingStarted';
  const catalog = renderResourceCatalog(center, { query: path, expanded: new Set() }, ask, review, undefined, check);
  expect(catalog.querySelector('summary')?.textContent).toContain('Documentation');
  expect(catalog.querySelector('.resource-catalog__web-review')).toBeNull();
  catalog.querySelector<HTMLButtonElement>('button')!.click();
  expect(ask).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ address: path }));
  const button = catalog.querySelector<HTMLButtonElement>('[data-focus-key^="check-resource-route:"]')!;
  button.click();
  expect(check).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ address: path }), button.dataset.focusKey);
  expect(review).not.toHaveBeenCalled();
});

it('reviews the stored audience and revocation scope for a page and its covering site', () => {
  const center = sampleFabric().resource_center!;
  const site = 'https://docs.example.test/';
  const page = site + 'Guide/GettingStarted';
  center.network_resources = [
    { id: 'site', name: 'Documentation', address: site, kind: 'public_site',
      access: ['home_web_read'], follows_delegation: true },
    { id: 'page', name: 'Getting Started', address: page, kind: 'public_page',
      access: ['home_web_read', 'paired_web_read'], follows_delegation: false },
  ];
  const review = vi.fn();
  const ask = vi.fn();
  const state = { query: page, expanded: new Set<string>() };
  const catalog = renderResourceCatalog(center, state, ask, review);
  const action = (key: string) => catalog.querySelector<HTMLButtonElement>(`[data-focus-key="review-resource:${key}"]`)!;
  expect(catalog.querySelector('.resource-catalog__web-review')).toBeNull();
  expect(review).not.toHaveBeenCalled();
  action('audience:network/public_site/site').click();
  action('audience:network/public_page/page').click();
  action('revoke:network/public_site/site').click();
  action('revoke:network/public_page/page').click();
  expect(review.mock.calls.map(([request]) => request)).toEqual([
    { operation: 'set_public_web_audience', endpoint: site, scope: 'site', paired_nodes: true },
    { operation: 'set_public_web_audience', endpoint: page, scope: 'page', paired_nodes: false },
    { operation: 'revoke_public_site', endpoint: site },
    { operation: 'revoke_public_page', endpoint: page },
  ]);
  expect(ask).not.toHaveBeenCalled();
  expect(renderResourceCatalog(center, state, ask)
    .querySelector('[data-focus-key^="review-resource:"]')).toBeNull();
});

it('opens discovery requests and existing workspace bindings in the same catalog', async () => {
  vi.stubGlobal('fetch', vi.fn(async () => ({ ok: true, json: async () => en })));
  try { await setLanguage('en'); } finally { vi.unstubAllGlobals(); }
  const center = sampleFabric().resource_center!;
  center.workspaces = [{
    id: 'reports-space', name: 'Reports workspace',
    bindings: [
      { alias: 'archive', node_id: 'gpu-01', resource_id: 'already-registered', mode: 'read_only',
        uri: 'tofu://workspace/reports-space/archive/' },
      { alias: 'files', node_id: 'gpu-01', resource_id: 'primary-root', mode: 'read_write',
        uri: 'tofu://workspace/reports-space/files/', primary: true },
    ],
  }];
  center.discovered = {
    workspaces: [{ node_id: 'gpu-01', directory_id: 'new-directory', name: 'New Reports' }],
    services: [
      { id: 'new-service', address: 'tofu://service/new-service', providers: [{ node_id: 'gpu-01', protocol: 'http' }] },
      { id: 'existing', address: 'tofu://service/existing', providers: [{ node_id: 'gpu-01', protocol: 'tcp' }] },
    ],
  };
  center.network_resources = [{
    id: 'existing', address: 'tofu://service/existing', name: 'existing', kind: 'service',
    access: ['home_web_read'], follows_delegation: false,
    providers: [{ node_id: 'gpu-01', protocol: 'http', online: true, reachability: 'reachable', access: ['home_web_read'] }],
  }];
  const ask = vi.fn();
  const catalog = renderResourceCatalog(center, { query: '', expanded: new Set() }, ask);
  const input = catalog.querySelector<HTMLInputElement>('input[type=search]')!;
  const find = (query: string) => {
    input.value = query;
    input.dispatchEvent(new Event('input'));
    expect(catalog.querySelectorAll('details')).toHaveLength(1);
    return catalog.querySelector('details')!;
  };
  const directory = find('New Reports');
  expect(directory.querySelector('summary')?.textContent).toContain(t('devicesPage.fabric.discovered'));
  directory.querySelector('button')!.click();
  let selection = ask.mock.lastCall?.[0];
  expect(selection.registration).toEqual({ kind: 'workspace', node: 'gpu-01' });
  expect(resourceChatPrompt(selection)).toContain('new-directory');
  expect(resourceChatPrompt(selection)).not.toContain('New Reports');
  const composer = document.createElement('textarea');
  composer.id = 'userInput';
  composer.value = 'Existing draft';
  document.body.append(composer);
  const prompt = resourceChatPrompt(selection);
  prefillWorkUnitComposer(document, prompt, vi.fn());
  prefillWorkUnitComposer(document, prompt, vi.fn());
  expect(composer.value).toBe(`Existing draft\n\n${prompt}`);
  composer.remove();

  const unreviewed = find('tofu://service/new-service');
  expect(unreviewed.querySelector('summary')?.textContent).toContain(t('devicesPage.fabric.discovered'));
  unreviewed.querySelector('button')!.click();
  selection = ask.mock.lastCall?.[0];
  expect(selection.registration).toEqual({ kind: 'service' });
  expect(resourceChatPrompt(selection)).toContain(t('devicesPage.resources.chatAdd').trim());

  const reviewed = find('tofu://service/existing');
  expect(reviewed.querySelectorAll('li')).toHaveLength(2);
  expect(reviewed.textContent).toContain(t('devicesPage.resources.homeWebRead'));
  reviewed.querySelector('button')!.click();
  expect(ask.mock.lastCall?.[0].registration).toBeUndefined();

  const workspace = find('Reports workspace');
  workspace.querySelector('button')!.click();
  selection = ask.mock.lastCall?.[0];
  expect(selection.address).toBe('tofu://workspace/reports-space/files/');
  expect(resourceChatPrompt(selection)).toContain(selection.address);
  const archive = find('tofu://workspace/reports-space/archive/');
  archive.querySelector('button')!.click();
  expect(ask.mock.lastCall?.[0].address).toBe('tofu://workspace/reports-space/archive/');
});

it('opens observations only for the exact selected workspace binding or node', () => {
  const fabric = sampleFabric();
  const center = fabric.resource_center!;
  const backup = 'tofu://workspace/backup/shared';
  center.workspaces = [{
    id: 'backup', name: 'Backup',
    bindings: [
      { alias: 'primary', node_id: 'gpu-01', resource_id: 'gpu', mode: 'read_write',
        primary: true, uri: 'tofu://workspace/backup/primary' },
      { alias: 'shared', node_id: 'backend-ssh', resource_id: 'data', mode: 'read_only', uri: backup },
    ],
  }];
  const observe = vi.fn();
  const catalog = renderResourceCatalog(center, { query: backup, expanded: new Set() }, vi.fn(), undefined, observe);
  const topology = renderFabricPanel(fabric, { client: {} } as DevicesStore, createFabricPanelState(),
    vi.fn(), undefined, observe)!;
  expect(observe).not.toHaveBeenCalled();
  const observationButtons = catalog.querySelectorAll<HTMLButtonElement>('button[data-focus-key^="observe:"]');
  expect(observationButtons).toHaveLength(1);
  observationButtons[0]!.click();
  expect(observe).toHaveBeenLastCalledWith({ workspace: backup }, expect.any(String));
  topology.querySelector<HTMLButtonElement>('button[data-focus-key^="observe:node:"]')?.click();
  expect(observe).toHaveBeenLastCalledWith({ node: center.nodes[0]!.id }, expect.any(String));
});

it('makes saved dependencies searchable and preflights the selected writable workspace binding', () => {
  const center = sampleFabric().resource_center!;
  const uri = 'tofu://workspace/reports/files/';
  const archive = 'tofu://workspace/reports/archive/';
  const workspace = {
    id: 'reports', name: 'Reports',
    requirements: { runtimes: ['git'], services: { REPORTS_DB: 'tofu://service/reporting' } },
    bindings: [
      { alias: 'files', node_id: 'gpu-01', resource_id: 'root', mode: 'read_write' as const, primary: true, uri },
      { alias: 'archive', node_id: 'home', resource_id: 'archive', mode: 'read_only' as const, uri: archive },
    ],
  };
  center.workspaces = [workspace];
  const check = vi.fn();
  const catalog = renderResourceCatalog(center, { query: 'REPORTS_DB', expanded: new Set() },
    vi.fn(), undefined, undefined, undefined, check);
  expect(catalog.querySelectorAll('details')).toHaveLength(1);
  expect(catalog.textContent).toContain('git');
  expect(catalog.textContent).toContain('REPORTS_DB → tofu://service/reporting');
  expect(check).not.toHaveBeenCalled();
  catalog.querySelector<HTMLButtonElement>('[data-focus-key^="check-workspace-move:"]')!.click();
  expect(check).toHaveBeenCalledExactlyOnceWith(workspace, uri, expect.any(String));
  expect(renderResourceCatalog(center, { query: archive, expanded: new Set() }, vi.fn(), undefined,
    undefined, undefined, check).querySelector('[data-focus-key^="check-workspace-move:"]')).toBeNull();
});
